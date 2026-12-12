//! Running a command line: built-ins that live in the `rushy` binary
//! (`bundle`, `ai`, `theme`, `history`, `help`) next to the shell core.

use std::io::IsTerminal as _;
use std::time::Instant;

use clap::Parser as _;
use rushy_core::parser::{self, Word, WordPart};
use rushy_core::{BUILTINS, Error, Flow, Result};

use crate::app::{App, EXTRA_BUILTINS};
use crate::cli::Cli;

/// Commands handled here instead of by the core.
const OWN: &[&str] = &[
    "bundle",
    "ai",
    "theme",
    "config",
    "history",
    "help",
    "adb-find",
    "adb-connect",
    "z",
];

/// Splits `line` at `;` and newlines outside quotes, parentheses, and
/// backquotes. A `#` comment is dropped up to the end of its line. A line
/// with a here-document (`<<`) is not split, since its body is data.
pub fn split_top_level(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut single, mut double, mut escaped, mut back) = (false, false, false, false);
    let mut depth = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if escaped {
            escaped = false;
            cur.push(c);
            continue;
        }
        let quoted = single || double || back;
        match c {
            '\\' if !single => {
                escaped = true;
                cur.push(c);
            }
            '\'' if !double && !back => {
                single = !single;
                cur.push(c);
            }
            '"' if !single && !back => {
                double = !double;
                cur.push(c);
            }
            '`' if !single => {
                back = !back;
                cur.push(c);
            }
            '(' if !quoted => {
                depth += 1;
                cur.push(c);
            }
            ')' if !quoted => {
                depth = depth.saturating_sub(1);
                cur.push(c);
            }
            '<' if !quoted && chars.peek() == Some(&'<') => return vec![line.to_owned()],
            '#' if !quoted
                && cur
                    .chars()
                    .last()
                    .is_none_or(|p| p.is_whitespace() || "|&;()".contains(p)) =>
            {
                while chars.next_if(|&n| n != '\n').is_some() {}
            }
            ';' | '\n' if !quoted && depth == 0 => {
                if cur.trim().is_empty() {
                    cur.clear();
                } else {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn expand(word: &Word, app: &App) -> String {
    let s = app.shell.state();
    word.parts
        .iter()
        .map(|p| match p {
            WordPart::Literal(t) => t.clone(),
            WordPart::Var(n) => s.lookup(n).unwrap_or_default(),
            WordPart::Tilde => s.home().unwrap_or_else(|| "~".into()),
        })
        .collect()
}

/// The expanded words of `segment` if it is one plain command that the
/// `rushy` binary handles itself.
pub fn intercept(segment: &str, app: &App) -> Option<Vec<String>> {
    let pipelines = parser::parse(segment, app.shell.state().aliases()).ok()?;
    let [p] = pipelines.as_slice() else {
        return None;
    };
    let [cmd] = p.commands.as_slice() else {
        return None;
    };
    if p.background || !cmd.redirects.is_empty() {
        return None;
    }
    let words: Vec<String> = cmd.words.iter().map(|w| expand(w, app)).collect();
    let first = words.first()?;
    if first == "ssh"
        && app.cfg.shell.ssh_integration
        && !segment.trim_start().starts_with('\\')
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && crate::ssh::should_wrap(&words[1..])
    {
        return Some(words);
    }
    if !OWN.contains(&first.as_str()) {
        return None;
    }
    // Without the encrypted store, `history` stays the core's in-memory list.
    if first == "history" && app.history.is_none() {
        return None;
    }
    Some(words)
}

fn print_help(app: &App, filter: &[String]) {
    let all: Vec<(&str, &str)> = BUILTINS.iter().chain(EXTRA_BUILTINS).copied().collect();
    if !filter.is_empty() {
        let mut missing = false;
        for name in filter {
            if let Some((n, desc)) = all.iter().find(|(k, _)| *k == name.as_str()) {
                println!("{n}: {desc}");
            } else {
                crate::look::print_error(
                    &app.theme,
                    app.cfg.ui.screen_reader,
                    &format!("help: no built-in named `{name}`"),
                );
                missing = true;
            }
        }
        if missing {
            return;
        }
        return;
    }
    let pad = all.iter().map(|(n, _)| n.len()).max().unwrap_or(10) + 2;
    println!("xsh built-in commands:");
    for (name, desc) in &all {
        println!("  {name:<pad$}{desc}");
    }
    println!("\nKeys: Ctrl-R history search, Ctrl-K palette, Ctrl-Space command from description,");
    println!(
        "      Ctrl-Shift-Space (or Alt-G) agent mode, Alt-A agent on autopilot, Alt-X fix last error"
    );
}

/// Runs one built-in implemented in the binary; returns its status.
async fn run_own(app: &mut App, words: Vec<String>, text: &str) -> i32 {
    if words.first().is_some_and(|w| w == "help") {
        let args = &words[1..];
        let mut missing = false;
        if !args.is_empty() {
            let all: Vec<(&str, &str)> = BUILTINS.iter().chain(EXTRA_BUILTINS).copied().collect();
            missing = args
                .iter()
                .any(|name| !all.iter().any(|(k, _)| *k == name.as_str()));
        }
        print_help(app, args);
        let status = i32::from(missing);
        app.shell.record_external(text, status, "");
        return status;
    }
    if words.first().is_some_and(|w| w == "ssh") {
        let status = match crate::ssh::run(app, &words[1..]).await {
            Ok(code) => code,
            Err(e) => {
                crate::look::print_error(&app.theme, app.cfg.ui.screen_reader, &format!("{e:#}"));
                1
            }
        };
        app.shell.record_external(text, status, "");
        return status;
    }
    let args = std::iter::once("xsh".to_owned()).chain(words);
    let (status, stderr) = match Cli::try_parse_from(args) {
        Err(e) => {
            let _ = e.print();
            (e.exit_code(), e.to_string())
        }
        Ok(cli) => match cli.sub {
            None => (0, String::new()),
            Some(sub) => match crate::dispatch(app, sub).await {
                Ok(code) => (code, String::new()),
                Err(e) => {
                    crate::look::print_error(
                        &app.theme,
                        app.cfg.ui.screen_reader,
                        &format!("{e:#}"),
                    );
                    (1, format!("xsh: {e:#}"))
                }
            },
        },
    };
    app.shell.record_external(text, status, &stderr);
    status
}

/// First command token of a raw segment (skipping leading whitespace and
/// simple `VAR=val` prefixes), without invoking the full shell parser.
fn first_command_word(seg: &str) -> Option<&str> {
    for tok in seg.split_whitespace() {
        if tok.starts_with('#') {
            return None;
        }
        if tok.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_')
        }) {
            continue;
        }
        return Some(tok);
    }
    None
}

fn may_intercept(line: &str, app: &App) -> bool {
    let aliases = app.shell.state().aliases();
    let ssh_on = app.cfg.shell.ssh_integration;
    for seg in split_top_level(line) {
        let Some(head) = first_command_word(&seg) else {
            continue;
        };
        if head.starts_with('$') || head.starts_with(['\'', '"']) {
            return true;
        }
        if OWN.contains(&head) || (ssh_on && head == "ssh") {
            return true;
        }
        if let Some(target) = aliases.get(head) {
            let first = target.split_whitespace().next().unwrap_or_default();
            if OWN.contains(&first) || (ssh_on && first == "ssh") {
                return true;
            }
        }
    }
    false
}

/// Runs a command line: built-ins of the binary and everything else through
/// the shell core. Records the line in the encrypted history.
///
/// # Errors
///
/// Returns [`Error::Incomplete`] (before running anything) when the line
/// needs more input, and the core's errors otherwise.
pub async fn execute(app: &mut App, line: &str) -> Result<Flow> {
    if !may_intercept(line, app) {
        let started = Instant::now();
        let res = app.shell.run_line(line).await;
        if matches!(res, Err(Error::Incomplete)) {
            return res;
        }
        let status = match &res {
            Ok(Flow::Exit(c)) => *c,
            _ => app.shell.last_status(),
        };
        app.record_history(line, status, started.elapsed());
        return res;
    }
    if let Err(Error::Incomplete) = parser::parse_program(line, app.shell.state().aliases()) {
        return Err(Error::Incomplete);
    }
    let started = Instant::now();
    let mut pending: Vec<String> = Vec::new();
    let mut flow = Flow::Continue;
    let mut result = Ok(());
    // A compound command is not split at `;`, so the core sees it whole. A
    // line without a built-in of the binary also goes to the core unchanged.
    let segs: Vec<(String, Option<Vec<String>>)> = if crate::hist::is_compound(line) {
        vec![(line.to_owned(), intercept(line, app))]
    } else {
        let parsed: Vec<(String, Option<Vec<String>>)> = split_top_level(line)
            .into_iter()
            .map(|s| {
                let own = intercept(&s, app);
                (s, own)
            })
            .collect();
        if parsed.iter().any(|(_, own)| own.is_some()) {
            parsed
        } else {
            vec![(line.to_owned(), None)]
        }
    };
    'segments: {
        for (seg, own) in segs {
            if let Some(words) = own {
                if !pending.is_empty() {
                    match app.shell.run_line(&pending.join("\n")).await {
                        Ok(Flow::Exit(c)) => {
                            flow = Flow::Exit(c);
                            break 'segments;
                        }
                        Ok(Flow::Continue) => {}
                        Err(e) => {
                            result = Err(e);
                            break 'segments;
                        }
                    }
                    pending.clear();
                }
                run_own(app, words, seg.trim()).await;
            } else {
                pending.push(seg);
            }
        }
        if !pending.is_empty() {
            match app.shell.run_line(&pending.join("\n")).await {
                Ok(f) => flow = f,
                Err(e) => result = Err(e),
            }
        }
    }
    let status = match flow {
        Flow::Exit(c) => c,
        Flow::Continue => app.shell.last_status(),
    };
    app.record_history(line, status, started.elapsed());
    result.map(|()| flow)
}

#[cfg(test)]
mod tests {
    use super::split_top_level;

    #[test]
    fn splits_outside_quotes_only() {
        assert_eq!(split_top_level("a; b\nc"), ["a", " b", "c"]);
        assert_eq!(
            split_top_level(r#"echo 'a;b' ; echo "c;d" ; echo e\;f"#),
            ["echo 'a;b' ", " echo \"c;d\" ", " echo e\\;f"]
        );
        assert_eq!(split_top_level(" ;; "), Vec::<String>::new());
        assert_eq!(split_top_level("bundle list"), ["bundle list"]);
    }

    #[test]
    fn comments_are_dropped_and_do_not_hide_a_split() {
        assert_eq!(
            split_top_level("bundle list # a; rm x\necho b"),
            ["bundle list ", "echo b"]
        );
        assert_eq!(
            split_top_level("echo a#b; echo ${#x}"),
            ["echo a#b", " echo ${#x}"]
        );
        assert_eq!(split_top_level("# only a comment"), Vec::<String>::new());
    }

    #[test]
    fn substitutions_and_heredocs_stay_whole() {
        assert_eq!(
            split_top_level("echo $(date; ls); bundle list"),
            ["echo $(date; ls)", " bundle list"]
        );
        assert_eq!(split_top_level("echo `a;b`"), ["echo `a;b`"]);
        let doc = "cat <<EOF\na;b\nEOF";
        assert_eq!(split_top_level(doc), [doc]);
        assert_eq!(split_top_level("échо 'ü;' ; ß"), ["échо 'ü;' ", " ß"]);
    }
}
