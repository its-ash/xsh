//! Syntax colors for the command line, derived from the active theme via [`crate::look::Look`].

use nu_ansi_term::Style;
use rushy_tui::Theme;

use crate::look::Look;

/// Styles for each kind of shell token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Colors {
    /// A valid external command.
    pub command: Style,
    /// A shell built-in command.
    pub builtin: Style,
    /// An unknown or invalid command.
    pub unknown: Style,
    /// A recognized subcommand (e.g. `git commit`, `cargo test`).
    pub subcommand: Style,
    /// An option flag (`-v`, `--verbose`).
    pub flag: Style,
    /// A quoted string literal.
    pub string: Style,
    /// A shell variable (`$HOME`, `FOO=bar`).
    pub var: Style,
    /// A variable expanded inside a double-quoted string (`"$HOME"`).
    pub var_in_string: Style,
    /// Control and redirection operators (`|`, `&&`, `;`, `>`).
    pub operator: Style,
    /// Reserved shell keywords (`if`, `for`, `time`, `select`, `declare`, `local`).
    pub keyword: Style,
    /// Comments starting with `#`.
    pub comment: Style,
    /// Existing filesystem paths.
    pub path: Style,
    /// Unclosed quotes or syntax errors.
    pub unclosed: Style,
}

impl Colors {
    /// Plain monochrome styles (no color escapes).
    #[must_use]
    pub fn plain() -> Self {
        Self::from_look(&Look::plain(false))
    }

    /// Theme-aware styles derived from `look`.
    #[must_use]
    pub const fn from_look(look: &Look) -> Self {
        Self {
            command: look.command,
            builtin: look.builtin,
            unknown: look.invalid.bold(),
            subcommand: look.sub,
            flag: look.flag,
            string: look.string,
            var: look.var,
            var_in_string: look.var_in_string,
            operator: look.op,
            keyword: look.keyword,
            comment: look.comment,
            path: look.path,
            unclosed: look.unclosed,
        }
    }

    /// Light/dark-aware syntax colors derived from `theme` via [`Look`].
    #[must_use]
    pub fn from_theme(theme: &Theme) -> Self {
        Self::from_look(&Look::from_theme(theme, false))
    }

    /// Colors from `theme`; monochrome when `plain` or `theme.plain` is set.
    #[must_use]
    pub fn new(theme: &Theme, plain: bool) -> Self {
        if plain || theme.plain {
            Self::plain()
        } else {
            Self::from_theme(theme)
        }
    }
}

/// Reserved words and declaration keywords recognized by the highlighter.
pub const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "for", "in", "do", "done", "while", "until", "case",
    "esac", "function", "!", "{", "}", "[[", "]]", "select", "time", "declare", "local",
];

/// Host names from `~/.ssh/config` (`Host` lines without wildcards) and
/// `~/.ssh/known_hosts` (plain, unhashed entries).
#[must_use]
pub fn ssh_hosts(home: Option<&str>) -> Vec<String> {
    let Some(home) = home else {
        return Vec::new();
    };
    let dir = std::path::Path::new(home).join(".ssh");
    let mut out = std::collections::BTreeSet::new();
    if let Ok(text) = std::fs::read_to_string(dir.join("config")) {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if it.next().is_some_and(|k| k.eq_ignore_ascii_case("host")) {
                out.extend(
                    it.filter(|h| !h.contains(['*', '?', '!']))
                        .map(str::to_owned),
                );
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("known_hosts")) {
        for line in text.lines().filter(|l| !l.starts_with(['|', '#', '@'])) {
            if let Some(field) = line.split_whitespace().next() {
                out.extend(
                    field
                        .split(',')
                        .map(|h| h.trim_start_matches('[').split(']').next().unwrap_or(h))
                        .filter(|h| !h.is_empty())
                        .map(str::to_owned),
                );
            }
        }
    }
    out.into_iter().collect()
}

/// Whether `word` is a reserved shell keyword.
#[must_use]
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

#[cfg(test)]
mod tests {
    use nu_ansi_term::Color;

    use super::*;

    #[test]
    fn theme_colors_adapt_to_light_dark_and_plain() -> anyhow::Result<()> {
        let dark = Theme::builtin("tokyo-night")?;
        let dc = Colors::from_look(&Look::from_theme_with_color(&dark, false, true));
        assert_ne!(dc.string.foreground, Some(Color::Yellow));
        assert_ne!(dc.comment.foreground, Some(Color::DarkGray));
        assert!(dc.unclosed.is_underline && dc.unclosed.is_bold);
        assert!(dc.subcommand.is_bold);
        assert!(dc.var_in_string.is_bold);

        let light = Theme::builtin("solarized-light")?;
        let lc = Colors::from_look(&Look::from_theme_with_color(&light, false, true));
        assert_ne!(lc.string.foreground, Some(Color::Yellow));
        assert_ne!(lc.comment.foreground, Some(Color::DarkGray));
        assert_ne!(dc.string, lc.string);

        let plain = Colors::plain();
        assert!(plain.command.is_bold && plain.command.foreground.is_none());
        assert_eq!(Colors::new(&dark, true), plain);
        let mono = Theme::mono()?;
        assert_eq!(Colors::from_theme(&mono), plain);
        Ok(())
    }

    #[test]
    fn keywords_include_extended_shell_words() {
        for kw in ["time", "select", "]]", "declare", "local", "if", "for"] {
            assert!(is_keyword(kw), "missing keyword: {kw}");
        }
        assert!(!is_keyword("ls"));
    }
}
