//! Command-line definitions, shared by the process arguments and the
//! built-in commands typed at the prompt.

use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand};

/// AI-native shell and terminal multiplexer.
#[derive(Debug, Parser)]
#[command(
    name = "xsh",
    version,
    about,
    propagate_version = true,
    args_conflicts_with_subcommands = true
)]
#[allow(clippy::struct_excessive_bools, reason = "independent CLI switches")]
pub struct Cli {
    /// Run COMMAND and exit with its status.
    #[arg(short = 'c', value_name = "COMMAND")]
    pub command: Option<String>,

    /// Start as a login shell (runs rc/profile import and `init.xsh`).
    #[arg(short = 'l', long)]
    pub login: bool,

    /// Start in interactive mode.
    #[arg(short = 'i', long)]
    pub interactive: bool,

    /// Print each command before it runs (`set -x`).
    #[arg(short = 'x')]
    pub xtrace: bool,

    /// Exit when a command fails (`set -e`).
    #[arg(short = 'e')]
    pub errexit: bool,

    /// Read commands and check syntax, but do not run them.
    #[arg(short = 'n')]
    pub noexec: bool,

    /// Do not run the start-up file (`init.xsh`).
    #[arg(long)]
    pub norc: bool,

    /// Script file to run, then its arguments (`$1`, `$2`, ...).
    #[arg(value_name = "SCRIPT")]
    pub script: Option<PathBuf>,

    /// Arguments for SCRIPT or for `-c`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        requires = "script"
    )]
    pub args: Vec<String>,

    /// Theme: a built-in name, or a file in the themes directory. `mono` has no colors.
    #[arg(long, global = true, value_name = "NAME")]
    pub theme: Option<String>,

    /// Screen-reader friendly mode: plain ASCII borders and symbols, no animations.
    #[arg(long, global = true)]
    pub screen_reader: bool,

    /// Turn colors off (the `NO_COLOR` variable does the same).
    #[arg(long, global = true)]
    pub no_color: bool,

    #[command(subcommand)]
    pub sub: Option<Sub>,
}

/// Subcommands.
#[derive(Debug, Subcommand)]
pub enum Sub {
    /// Install, remove, and inspect bundles.
    #[command(subcommand)]
    Bundle(BundleCmd),
    /// AI helpers: `ai <prompt>` lets you pick Ask agent or Agent auto; also explain, fix, suggest, agent, claude.
    Ai(AiArgs),
    /// Show, search, export, and manage the encrypted command history.
    History(HistoryArgs),
    /// List themes, or switch to one and save the choice.
    Theme {
        /// Theme to switch to.
        name: Option<String>,
    },
    /// Attach to a running multiplexer session (default: `main`).
    Attach {
        /// Session name.
        session: Option<String>,
    },
    /// Create a multiplexer session and attach to it (default name: `main`).
    New {
        /// Session name.
        name: Option<String>,
    },
    /// Scan the local network for ADB devices on Wi-Fi.
    AdbFind,
    /// Connect to an ADB device found by `adb-find`.
    AdbConnect {
        /// Optional arguments (`--rescan`, index, `ip:port`, or `pair <ip:port> <code>`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Jump to a frequent or recent directory from history.
    Z {
        /// Substrings to match against visited directories (or `-l` to list).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        query: Vec<String>,
    },
    /// List multiplexer sessions.
    Ls,
    /// Kill a multiplexer session and its panes.
    KillSession {
        /// Session name.
        name: String,
    },
    /// Show and change settings in `config.toml`.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Run the multiplexer server (started automatically).
    #[command(hide = true)]
    Server,
    /// Bridge for the macOS app.
    #[command(hide = true, subcommand)]
    App(AppCmd),
    /// MCP server for `ai claude`: passes each tool call to the xsh session
    /// that started Claude Code.
    #[command(hide = true)]
    Mcp {
        /// Socket of that session.
        #[arg(long)]
        socket: PathBuf,
    },
}

/// `xsh app ...`: what the macOS app uses to read and change settings.
#[derive(Debug, Subcommand)]
pub enum AppCmd {
    /// Print all settings, themes, and bundles as JSON.
    State,
    /// Print the bundle registry as JSON.
    Registry,
    /// Replace the profiles with a JSON list from standard input.
    SetProfiles,
    /// Change a value in `ai.toml`, such as `default.provider`.
    AiSet {
        /// Dotted setting name.
        key: String,
        /// New value as TOML or plain text.
        value: String,
    },
    /// Remove a value from `ai.toml`.
    AiUnset {
        /// Dotted setting name.
        key: String,
    },
    /// Store the API key from standard input in the Keychain (empty removes it).
    AiKey {
        /// Provider name.
        provider: String,
    },
    /// Print the models of a custom provider endpoint as JSON.
    AiModels {
        /// Endpoint, such as `http://127.0.0.1:9694/v1`.
        endpoint: String,
    },
    /// Write a commit subject for the diff on standard input with a model.
    CommitMessage {
        /// OpenAI-compatible endpoint.
        #[arg(long)]
        endpoint: String,
        /// Model name.
        #[arg(long)]
        model: String,
    },
    /// Print whether GitHub has a newer release, as JSON.
    UpdateCheck,
    /// Download and check a release, and print the path of the new app as JSON.
    UpdateDownload {
        /// Version, such as `1.2.3`.
        #[arg(value_name = "VERSION")]
        release: String,
    },
    /// Run the commands of an agent in this pane, then a normal shell.
    AgentRunner {
        /// Socket of the agent.
        socket: PathBuf,
    },
}

/// `xsh config ...`
#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// List every setting with its current value.
    List,
    /// Print one setting, such as `shell.edit_mode`.
    Get {
        /// Setting name: `section.key`.
        key: String,
    },
    /// Change one setting and save it.
    Set {
        /// Setting name: `section.key`.
        key: String,
        /// New value as TOML (`true`, `10`, `["a"]`) or plain text.
        value: String,
    },
    /// Remove a setting so that the default applies again.
    Unset {
        /// Setting name: `section.key`.
        key: String,
    },
    /// Open `config.toml` in `$VISUAL` or `$EDITOR`.
    Edit,
    /// Print the paths of the config file, the start-up file, and the data directory.
    Path,
    /// Check the config files and report errors.
    Check,
}

/// `xsh bundle ...`
#[derive(Debug, Subcommand)]
pub enum BundleCmd {
    /// Install a bundle from the registry (or from a local directory path).
    Install {
        /// Bundle name, or a path that starts with `.` or `/`.
        name: String,
    },
    /// Remove an installed bundle.
    Remove {
        /// Bundle name.
        name: String,
    },
    /// List installed bundles.
    List,
    /// Search the registry.
    Search {
        /// Text to look for in names and descriptions.
        query: String,
    },
    /// Update one bundle or all of them.
    Update(UpdateArgs),
    /// Show details of a bundle.
    Info {
        /// Bundle name.
        name: String,
    },
}

/// Arguments of `bundle update`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).args(["name", "all"])))]
pub struct UpdateArgs {
    /// Bundle to update.
    pub name: Option<String>,
    /// Update every installed bundle.
    #[arg(long)]
    pub all: bool,
}

/// `xsh ai [--model MODEL] ...`
#[derive(Debug, Args)]
pub struct AiArgs {
    /// Model for this command only, such as `gpt-4o` (default: the one in `ai.toml`).
    /// With `ai claude`, a Claude Code model such as `sonnet`.
    #[arg(long, global = true, value_name = "MODEL")]
    pub model: Option<String>,
    /// What to do.
    #[command(subcommand)]
    pub cmd: AiCmd,
}

/// `xsh ai ...`
#[derive(Debug, Subcommand)]
pub enum AiCmd {
    /// Explain a command in plain English.
    Explain {
        /// The command to explain.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Suggest a fix for the last failed command (use it at the xsh prompt).
    Fix,
    /// Turn a description into a command, then ask before running it.
    Suggest {
        /// What you want to do.
        #[arg(required = true, trailing_var_arg = true)]
        description: Vec<String>,
    },
    /// Let the agent work towards a goal, one approved command at a time.
    Agent {
        /// Autopilot: run each command without a question. The safety checks stay on.
        #[arg(long)]
        auto: bool,
        /// The goal.
        #[arg(required = true, trailing_var_arg = true)]
        goal: Vec<String>,
    },
    /// Let Claude Code work towards a goal. Its own tools are off: it can only
    /// use the xsh tools, so every command passes the safety guard and your approval.
    Claude {
        /// Autopilot: run each command and edit without a question. The safety checks stay on.
        #[arg(long)]
        auto: bool,
        /// Continue the most recent Claude Code session in this directory.
        #[arg(long = "continue")]
        continue_session: bool,
        /// Resume a specific Claude Code session by id.
        #[arg(long, value_name = "SESSION_ID")]
        resume: Option<String>,
        /// The goal.
        #[arg(required = true, trailing_var_arg = true)]
        goal: Vec<String>,
    },
    /// Interactive multi-turn AI chat in the terminal.
    Chat {
        /// Optional opening message.
        #[arg(trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Show which provider and model are configured.
    Status,
    /// `ai <prompt>`: asks whether to run Ask agent or Agent auto, then performs the task.
    #[command(external_subcommand)]
    Ask(Vec<String>),
}

/// `xsh history ...`
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct HistoryArgs {
    #[command(subcommand)]
    pub cmd: Option<HistoryCmd>,
    /// Show only the last COUNT entries.
    pub count: Option<usize>,
    /// Delete all history.
    #[arg(short = 'c')]
    pub clear: bool,
}

/// History subcommands.
#[derive(Debug, Subcommand)]
pub enum HistoryCmd {
    /// Fuzzy-search the history.
    Search {
        /// Search text.
        #[arg(required = true, trailing_var_arg = true)]
        query: Vec<String>,
        /// Maximum results.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Only show commands run in the current directory.
        #[arg(long)]
        cwd: bool,
        /// Only show commands that exited with status 0.
        #[arg(long)]
        ok: bool,
    },
    /// Write the history as JSON.
    Export {
        /// Output format.
        #[arg(long, default_value = "json")]
        format: String,
        /// Output file (default: standard output).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Read history from a JSON export (`-` for standard input).
    Import {
        /// File to read.
        file: PathBuf,
    },
    /// Stop recording until `resume` (privacy mode).
    Pause,
    /// Start recording again.
    Resume,
    /// Delete all history.
    Clear,
    /// Show whether recording is on.
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_spec_examples() {
        for args in [
            &["xsh", "bundle", "install", "git"][..],
            &["xsh", "bundle", "remove", "git"],
            &["xsh", "bundle", "list"],
            &["xsh", "bundle", "search", "docker"],
            &["xsh", "bundle", "update", "git"],
            &["xsh", "bundle", "update", "--all"],
            &["xsh", "bundle", "info", "git"],
            &["xsh", "ai", "explain", "tar", "-xzf", "a.tgz"],
            &["xsh", "ai", "fix"],
            &["xsh", "history", "search", "cargo", "test"],
            &["xsh", "history", "export", "--format", "json"],
            &["xsh", "history", "30"],
            &["xsh", "history", "-c"],
            &["xsh", "attach", "work"],
            &["xsh", "--theme", "mono", "-c", "ls"],
            &["xsh", "config", "set", "shell.edit_mode", "vi"],
            &["xsh", "config", "list"],
            &["xsh", "-x", "script.xsh", "a", "-b"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(Cli::try_parse_from(["xsh", "bundle", "update"]).is_err());
    }

    #[test]
    fn ai_text_without_subcommand_parses_as_ask() -> Result<(), clap::Error> {
        let cli = Cli::try_parse_from(["xsh", "ai", "what does", "tar", "-xzf", "do?"])?;
        let Some(Sub::Ai(AiArgs {
            cmd: AiCmd::Ask(words),
            model: None,
        })) = cli.sub
        else {
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
        };
        assert_eq!(words, ["what does", "tar", "-xzf", "do?"]);
        let cli = Cli::try_parse_from(["xsh", "ai", "agent", "find", "big", "files"])?;
        assert!(matches!(
            cli.sub,
            Some(Sub::Ai(AiArgs {
                cmd: AiCmd::Agent { .. },
                ..
            }))
        ));
        Ok(())
    }

    #[test]
    fn ai_model_goes_before_or_after_the_mode() -> Result<(), clap::Error> {
        for args in [
            &["xsh", "ai", "--model", "gpt-4o", "explain", "ls"][..],
            &["xsh", "ai", "explain", "--model", "gpt-4o", "ls"],
            &["xsh", "ai", "--model", "gpt-4o", "what", "is", "ls"],
        ] {
            let cli = Cli::try_parse_from(args)?;
            let Some(Sub::Ai(a)) = cli.sub else {
                return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
            };
            assert_eq!(a.model.as_deref(), Some("gpt-4o"), "{args:?}");
        }
        let cli = Cli::try_parse_from(["xsh", "ai", "claude", "--auto", "fix", "the", "tests"])?;
        let Some(Sub::Ai(AiArgs {
            cmd: AiCmd::Claude { auto, goal, .. },
            ..
        })) = cli.sub
        else {
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidSubcommand));
        };
        assert!(auto);
        assert_eq!(goal, ["fix", "the", "tests"]);
        Ok(())
    }
}
