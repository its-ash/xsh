//! Inline shell command logging for agent runs, plus the legacy
//! `xsh app agent-runner` entry point.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use rushy_ai::agent::CommandOutput;
use rushy_core::Shell;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;

use crate::app::App;
use crate::mcp::{MAX_LINE_BYTES, read_line_capped};

const TOKEN_VAR: &str = "XSH_APP_TOKEN";

async fn send(writer: &mut OwnedWriteHalf, v: &Value) -> std::io::Result<()> {
    writer.write_all(format!("{v}\n").as_bytes()).await?;
    writer.flush().await
}

/// Runs `command` in `shell`. The output shows on the terminal and also comes back.
pub async fn run_logged(shell: &mut Shell, command: &str) -> CommandOutput {
    shell.state_mut().set_log(true);
    let ran = shell.run_line(command).await;
    let (stdout, mut stderr) = shell.state_mut().take_log();
    shell.state_mut().set_log(false);
    if let Err(e) = ran {
        let _ = writeln!(stderr, "xsh: {e}");
    }
    CommandOutput {
        status: shell.last_status(),
        stdout,
        stderr,
    }
}

async fn serve_link(shell: &mut Shell, stream: UnixStream, token: &str) -> Result<()> {
    let (read, mut writer) = stream.into_split();
    send(&mut writer, &json!({ "auth": token }))
        .await
        .context("agent connection")?;
    let mut reader = BufReader::new(read);
    let fg = shell.state().foreground();
    loop {
        // Ctrl-C here, between commands, also stops the agent: it sees the
        // connection close at its next command.
        let next = tokio::select! {
            line = read_line_capped(&mut reader, MAX_LINE_BYTES) => line.context("agent connection")?,
            Ok(()) = tokio::signal::ctrl_c() => None,
        };
        let Some(line) = next else {
            return Ok(());
        };
        let v: Value = serde_json::from_str(&line).context("agent message")?;
        if let Some(cwd) = v["cwd"].as_str().map(PathBuf::from) {
            if cwd.is_dir() {
                shell.state_mut().set_cwd(cwd);
            }
        } else if let Some(command) = v["command"].as_str() {
            let safe_cmd: String = command.chars().filter(|c| !c.is_control()).collect();
            println!("\x1b[2m$ {safe_cmd}\x1b[0m");
            let work = run_logged(shell, command);
            tokio::pin!(work);
            let (mut interrupted, mut gone) = (false, false);
            let out = loop {
                tokio::select! {
                    out = &mut work => break out,
                    Ok(()) = tokio::signal::ctrl_c(), if !interrupted => interrupted = true,
                    line = read_line_capped(&mut reader, MAX_LINE_BYTES), if !gone => {
                        // The agent stopped, so its command stops too.
                        if matches!(line, Ok(None) | Err(_)) {
                            gone = true;
                            let _ = fg.signal("INT");
                        }
                    }
                }
            };
            if gone {
                return Ok(());
            }
            let reply = json!({
                "status": out.status,
                "stdout": out.stdout,
                "stderr": out.stderr,
                "interrupted": interrupted,
            });
            send(&mut writer, &reply)
                .await
                .context("agent connection")?;
        }
    }
}

/// `xsh app agent-runner`: runs the commands of the agent, and exits when the
/// agent stops (the app then closes the pane).
pub async fn serve(app: &mut App, socket: &Path) -> Result<i32> {
    let token = std::env::var(TOKEN_VAR)
        .ok()
        .filter(|t| !t.is_empty())
        .context("missing XSH_APP_TOKEN")?;
    crate::repl::forward_signals(&app.shell.state().foreground());
    crate::term::set_title("xsh agent");
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("no agent at {}", socket.display()))?;
    serve_link(&mut app.shell, stream, &token).await?;
    Ok(0)
}
