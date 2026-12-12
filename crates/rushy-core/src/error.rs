//! Error type and spanned diagnostics for `rushy-core`.

use std::fmt::Write as _;

/// Source location of a syntax error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// Byte offset from the start of the source text.
    pub offset: usize,
    /// Length in bytes of the offending token.
    pub len: usize,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (in Unicode scalar values).
    pub col: usize,
}

/// Errors produced by `rushy-core`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An underlying I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The command line is malformed.
    #[error("syntax error: {0}")]
    Parse(String),
    /// The command line is malformed at a known source location.
    #[error("syntax error: {msg}")]
    ParseAt {
        /// Human-readable description of the syntax error.
        msg: String,
        /// Location in the source text where the error occurred.
        span: Span,
        /// Optional hint suggesting how to fix the error.
        hint: Option<String>,
    },
    /// The command line needs more input (unclosed quote or trailing `\`).
    #[error("syntax error: unexpected end of input")]
    Incomplete,
}

impl Error {
    /// Source span associated with this error, if available.
    #[must_use]
    pub const fn span(&self) -> Option<Span> {
        match self {
            Self::ParseAt { span, .. } => Some(*span),
            Self::Io(_) | Self::Parse(_) | Self::Incomplete => None,
        }
    }

    /// Optional hint associated with this error.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        match self {
            Self::ParseAt { hint, .. } => hint.as_deref(),
            Self::Io(_) | Self::Parse(_) | Self::Incomplete => None,
        }
    }

    /// Whether this error is a syntax error ([`Self::Parse`] or [`Self::ParseAt`]).
    #[must_use]
    pub const fn is_parse(&self) -> bool {
        matches!(self, Self::Parse(_) | Self::ParseAt { .. })
    }

    /// Renders a multi-line diagnostic showing the offending source line,
    /// a `^~~~` marker under the span, and any hint.
    #[must_use]
    pub fn format_diagnostic(&self, src: &str, filename: Option<&str>) -> String {
        let Self::ParseAt { msg, span, hint } = self else {
            return format!("error: {self}");
        };
        let line_no = span.line.max(1);
        let col_no = span.col.max(1);
        let mut out = String::new();
        let _ = writeln!(out, "error: syntax error: {msg}");
        match filename {
            Some(name) => {
                let _ = writeln!(out, "  --> {name}:{line_no}:{col_no}");
            }
            None => {
                let _ = writeln!(out, "  --> line {line_no}:{col_no}");
            }
        }
        if let Some(src_line) = src.lines().nth(line_no - 1) {
            let gutter = line_no.to_string();
            let pad = " ".repeat(gutter.len());
            let _ = writeln!(out, "{pad} |");
            let _ = writeln!(out, "{gutter} | {src_line}");
            let caret_pad = " ".repeat(col_no.saturating_sub(1));
            let tok_chars = src
                .get(span.offset..span.offset.saturating_add(span.len))
                .map_or(1, |s| s.chars().take_while(|c| *c != '\n').count())
                .max(1);
            let tildes = "~".repeat(tok_chars.saturating_sub(1));
            let _ = writeln!(out, "{pad} | {caret_pad}^{tildes}");
            if let Some(h) = hint {
                let _ = writeln!(out, "{pad} | hint: {h}");
            }
        } else if let Some(h) = hint {
            let _ = writeln!(out, "  = hint: {h}");
        }
        out
    }
}

/// Convenience alias for results in `rushy-core`.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_spanned_diagnostic() {
        let err = Error::ParseAt {
            msg: "unexpected `)`".to_owned(),
            span: Span {
                offset: 9,
                len: 1,
                line: 1,
                col: 10,
            },
            hint: Some("quote `)` or add a matching `(`".to_owned()),
        };
        assert!(err.is_parse());
        assert_eq!(err.to_string(), "syntax error: unexpected `)`");
        let rendered = err.format_diagnostic("echo foo )", Some("test.xsh"));
        assert!(rendered.contains("test.xsh:1:10"), "{rendered}");
        assert!(rendered.contains("1 | echo foo )"), "{rendered}");
        assert!(rendered.contains("         ^"), "{rendered}");
        assert!(rendered.contains("hint:"), "{rendered}");
    }
}
