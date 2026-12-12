//! Error type for `rushy-config`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Errors produced by `rushy-config`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An underlying I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A TOML file is malformed or holds unknown or mistyped keys.
    #[error(
        "{}",
        format_invalid(
            path,
            *line,
            *column,
            message,
            source_line.as_deref(),
            suggestion.as_deref()
        )
    )]
    Invalid {
        /// File that failed to parse.
        path: PathBuf,
        /// 1-based line of the error.
        line: usize,
        /// 1-based column of the error.
        column: usize,
        /// Parser message.
        message: String,
        /// Source line where the error occurred, if available.
        source_line: Option<String>,
        /// Suggested valid key when an unknown key is encountered.
        suggestion: Option<String>,
    },
    /// The merged layers (including `XSH_*` variables) do not form a valid config.
    #[error("invalid configuration: {0}")]
    Extract(String),
    /// A platform directory could not be found.
    #[error("cannot find the {0} directory; set XSH_CONFIG_DIR and XSH_DATA_DIR")]
    NoDir(&'static str),
}

fn format_invalid(
    path: &Path,
    line: usize,
    column: usize,
    message: &str,
    source_line: Option<&str>,
    suggestion: Option<&str>,
) -> String {
    let mut out = format!("{}:{line}:{column}: {message}", path.display());
    if let Some(src) = source_line {
        let num = line.to_string();
        let pad = " ".repeat(num.len());
        let caret_pad = " ".repeat(column.saturating_sub(1));
        let _ = write!(out, "\n{pad} |\n{num} | {src}\n{pad} | {caret_pad}^");
    }
    if let Some(hint) = suggestion {
        let _ = write!(out, "\nhelp: did you mean `{hint}`?");
    }
    out
}

/// Convenience alias for results in `rushy-config`.
pub type Result<T> = std::result::Result<T, Error>;
