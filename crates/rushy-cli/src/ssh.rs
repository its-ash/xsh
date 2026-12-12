//! Zero-install SSH integration: preserves xsh theme colors, colored remote
//! tools (`ls`, `grep`, `diff`), OSC 7 / OSC 133 prompt marks, and live local
//! syntax highlighting over interactive SSH sessions without installing
//! anything on the remote host.

use std::fmt::Write as _;
use std::io::{self, Read as _, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};
use base64::Engine as _;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use ratatui::style::Color as TuiColor;
use ratatui::text::Span;
use rushy_core::BUILTINS;
use rushy_tui::Theme;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::app::App;
use crate::highlight::{Colors, is_keyword};

/// OpenSSH flags that consume the next argument.
const FLAGS_WITH_ARG: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// OpenSSH flags that indicate a non-interactive, control, or info-only session.
const NON_INTERACTIVE_FLAGS: &str = "NfTVGOWQs";

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Parses an OpenSSH `-o` option (`Key=Value` or `Key Value`) and returns
/// `true` if it disables interactive shell wrapping (e.g. `RequestTTY=no` or
/// `RemoteCommand=...`).
fn is_non_interactive_ssh_option(opt: &str) -> bool {
    let trimmed = opt.trim();
    let split = trimmed
        .find(|c: char| c == '=' || c.is_ascii_whitespace())
        .map(|pos| (&trimmed[..pos], trimmed[pos + 1..].trim()));
    let Some((key, raw_val)) = split else {
        return false;
    };
    let val = raw_val
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            raw_val
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(raw_val)
        .trim();

    if key.eq_ignore_ascii_case("RequestTTY") {
        return val.eq_ignore_ascii_case("no");
    }
    if key.eq_ignore_ascii_case("RemoteCommand") {
        return !val.is_empty() && !val.eq_ignore_ascii_case("none");
    }
    if key.eq_ignore_ascii_case("SessionType") {
        return !val.is_empty() && !val.eq_ignore_ascii_case("default");
    }
    if key.eq_ignore_ascii_case("BatchMode") || key.eq_ignore_ascii_case("StdinNull") {
        return val.eq_ignore_ascii_case("yes");
    }
    false
}

/// Returns the single destination argument (`[user@]host`) if `args` (everything
/// after `ssh`) is an interactive login session suitable for integration.
#[must_use]
pub fn target_host(args: &[String]) -> Option<&str> {
    let mut target: Option<&str> = None;
    let mut positional = 0usize;
    let mut i = 0;
    let mut after_double_dash = false;
    while i < args.len() {
        let arg = &args[i];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg.len() > 1 {
            for (idx, c) in arg[1..].char_indices() {
                if NON_INTERACTIVE_FLAGS.contains(c) {
                    return None;
                }
                if FLAGS_WITH_ARG.contains(c) {
                    let rest = &arg[1 + idx + c.len_utf8()..];
                    let opt_val = if rest.is_empty() {
                        i += 1;
                        args.get(i).map(String::as_str)
                    } else {
                        Some(rest)
                    };
                    if c == 'o' && opt_val.is_some_and(is_non_interactive_ssh_option) {
                        return None;
                    }
                    break;
                }
            }
            i += 1;
            continue;
        }
        positional += 1;
        target = Some(arg.as_str());
        i += 1;
    }
    (positional == 1).then_some(target).flatten()
}

/// Whether `args` (everything after `ssh`) is an interactive login session
/// suitable for color/highlighting integration.
#[must_use]
pub fn should_wrap(args: &[String]) -> bool {
    target_host(args).is_some()
}

/// Converts a `ratatui` theme color to an ANSI foreground SGR code (without ESC).
fn ansi_fg(c: TuiColor) -> String {
    match c {
        TuiColor::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
        TuiColor::Black => "30".to_owned(),
        TuiColor::Red => "31".to_owned(),
        TuiColor::Green => "32".to_owned(),
        TuiColor::Yellow => "33".to_owned(),
        TuiColor::Blue => "34".to_owned(),
        TuiColor::Magenta => "35".to_owned(),
        TuiColor::Cyan => "36".to_owned(),
        TuiColor::Gray => "37".to_owned(),
        TuiColor::DarkGray => "90".to_owned(),
        TuiColor::LightRed => "91".to_owned(),
        TuiColor::LightGreen => "92".to_owned(),
        TuiColor::LightYellow => "93".to_owned(),
        TuiColor::LightBlue => "94".to_owned(),
        TuiColor::LightMagenta => "95".to_owned(),
        TuiColor::LightCyan => "96".to_owned(),
        TuiColor::White => "97".to_owned(),
        TuiColor::Indexed(n) => format!("38;5;{n}"),
        TuiColor::Reset => "39".to_owned(),
    }
}

const REMOTE_SCRIPT_TEMPLATE: &str = r#"case "${TERM:-}" in ""|dumb|unknown) export TERM=xterm-256color ;; esac
export COLORTERM="${COLORTERM:-truecolor}"
export CLICOLOR=1
export LS_COLORS="${LS_COLORS:-__LS_COLORS__}"

__xsh_common='
if ls --color=auto / >/dev/null 2>&1; then
  alias ls="ls --color=auto"
elif ls -G / >/dev/null 2>&1; then
  alias ls="ls -G"
fi
if grep --color=auto "" /dev/null >/dev/null 2>&1; then
  alias grep="grep --color=auto"
  alias egrep="egrep --color=auto"
  alias fgrep="fgrep --color=auto"
fi
if diff --color=auto /dev/null /dev/null >/dev/null 2>&1; then
  alias diff="diff --color=auto"
fi
'

__xsh_shell="${SHELL:-/bin/sh}"
case "$__xsh_shell" in
  */zsh)
    if command -v zsh >/dev/null 2>&1; then
      _zd=$(mktemp -d /tmp/.xsh-ssh-XXXXXX 2>/dev/null) || _zd=""
      if [ -n "$_zd" ]; then
        _orig_zdot="${ZDOTDIR:-$HOME}"
        cat > "$_zd/.zshenv" <<'XSH_ZENV'
[ -f "${__XSH_ORIG_ZDOT:-$HOME}/.zshenv" ] && . "${__XSH_ORIG_ZDOT:-$HOME}/.zshenv"
XSH_ZENV
        cat > "$_zd/.zprofile" <<'XSH_ZPROF'
[ -f "${__XSH_ORIG_ZDOT:-$HOME}/.zprofile" ] && . "${__XSH_ORIG_ZDOT:-$HOME}/.zprofile"
XSH_ZPROF
        cat > "$_zd/.zshrc" <<'XSH_ZRC'
ZDOTDIR="${__XSH_ORIG_ZDOT:-$HOME}"
[ -f "$ZDOTDIR/.zshrc" ] && . "$ZDOTDIR/.zshrc"
rm -rf "$__XSH_TMP_ZDOT" "$__XSH_TMP_DIR" 2>/dev/null
unset __XSH_TMP_ZDOT __XSH_TMP_DIR __XSH_ORIG_ZDOT
eval "$__XSH_COMMON"
unset __XSH_COMMON
autoload -Uz add-zsh-hook 2>/dev/null
__xsh_urlencode() {
  emulate -L zsh
  local LC_ALL=C _s="$1" _i _c
  for (( _i = 1; _i <= ${#_s}; _i++ )); do
    _c="${_s[_i]}"
    case "$_c" in
      [a-zA-Z0-9._~/-]) printf '%s' "$_c" ;;
      *) printf '%%%02X' "$(( #_c & 255 ))" ;;
    esac
  done
}
__xsh_in_cmd=0
__xsh_preexec() {
  __xsh_in_cmd=1
  printf '\033]133;C\007'
}
__xsh_precmd() {
  local _s=$?
  if [ "$__xsh_in_cmd" = 1 ]; then
    printf '\033]133;D;%s\007' "$_s"
    __xsh_in_cmd=0
  fi
  local _epwd
  _epwd=$(__xsh_urlencode "$PWD")
  printf '\033]7;file://%s%s\007\033]0;ssh:%s %s\007\033]133;A\007' "${HOST:-$(hostname)}" "$_epwd" "${HOST:-$(hostname)}" "${PWD##*/}"
  local _arr_c="$__XSH_C_OK"
  [ "$_s" -ne 0 ] && _arr_c="$__XSH_C_ERR"
  PROMPT="%{\033[${__XSH_C_BADGE}m%}[ssh]%{\033[0m%} %{\033[${__XSH_C_USER}m%}%n@%m%{\033[0m%} %{\033[${__XSH_C_PATH}m%}%~%{\033[0m%} %{\033[${_arr_c}m%}❯%{\033[0m%} %{\033]133;B\007%}"
}
if typeset -f add-zsh-hook >/dev/null 2>&1; then
  add-zsh-hook precmd __xsh_precmd
  add-zsh-hook preexec __xsh_preexec
fi
XSH_ZRC
        export __XSH_ORIG_ZDOT="$_orig_zdot" __XSH_TMP_ZDOT="$_zd" __XSH_COMMON="$__xsh_common"
        export __XSH_C_BADGE="__C_BADGE__" __XSH_C_USER="__C_USER__" __XSH_C_PATH="__C_PATH__" __XSH_C_OK="__C_OK__" __XSH_C_ERR="__C_ERR__"
        export ZDOTDIR="$_zd"
        rm -rf "$__XSH_TMP_DIR" 2>/dev/null
        exec "$__xsh_shell" -l
      fi
    fi
    ;;
  */bash)
    if command -v bash >/dev/null 2>&1; then
      _bd=$(mktemp -d /tmp/.xsh-ssh-XXXXXX 2>/dev/null) || _bd=""
      if [ -n "$_bd" ]; then
        _brc="$_bd/bashrc"
        cat > "$_brc" <<'XSH_BRC'
rm -rf "$__XSH_TMP_BASH" "$__XSH_TMP_DIR" 2>/dev/null
unset __XSH_TMP_BASH __XSH_TMP_DIR
[ -f /etc/profile ] && . /etc/profile
__xsh_need_bashrc=1
if [ -f "$HOME/.bash_profile" ]; then
  grep -qE '^[^#]*\.bashrc' "$HOME/.bash_profile" 2>/dev/null && __xsh_need_bashrc=0
  . "$HOME/.bash_profile"
elif [ -f "$HOME/.bash_login" ]; then
  grep -qE '^[^#]*\.bashrc' "$HOME/.bash_login" 2>/dev/null && __xsh_need_bashrc=0
  . "$HOME/.bash_login"
elif [ -f "$HOME/.profile" ]; then
  grep -qE '^[^#]*\.bashrc' "$HOME/.profile" 2>/dev/null && __xsh_need_bashrc=0
  . "$HOME/.profile"
fi
[ "$__xsh_need_bashrc" = 1 ] && [ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc"
unset __xsh_need_bashrc
eval "$__XSH_COMMON"
unset __XSH_COMMON
__xsh_urlencode() {
  local LC_ALL=C _s="$1" _i _c _h
  for (( _i = 0; _i < ${#_s}; _i++ )); do
    _c="${_s:_i:1}"
    case "$_c" in
      [a-zA-Z0-9._~/-]) printf '%s' "$_c" ;;
      *) printf -v _h '%02X' "'$_c"; printf '%%%s' "${_h:${#_h}-2}" ;;
    esac
  done
}
__xsh_in_cmd=0
__xsh_preexec() {
  case "$BASH_COMMAND" in
    __xsh_precmd*) return ;;
  esac
  if [ "$__xsh_in_cmd" = 0 ]; then
    __xsh_in_cmd=1
    printf '\033]133;C\007'
  fi
}
__xsh_precmd() {
  local _s=$?
  if [ "$__xsh_in_cmd" = 1 ]; then
    printf '\033]133;D;%s\007' "$_s"
    __xsh_in_cmd=0
  fi
  local _epwd
  _epwd=$(__xsh_urlencode "$PWD")
  printf '\033]7;file://%s%s\007\033]0;ssh:%s %s\007\033]133;A\007' "${HOSTNAME:-$(hostname)}" "$_epwd" "${HOSTNAME:-$(hostname)}" "${PWD##*/}"
  local _arr_c="$__XSH_C_OK"
  [ "$_s" -ne 0 ] && _arr_c="$__XSH_C_ERR"
  PS1="\[\033[${__XSH_C_BADGE}m\][ssh]\[\033[0m\] \[\033[${__XSH_C_USER}m\]\u@\h\[\033[0m\] \[\033[${__XSH_C_PATH}m\]\w\[\033[0m\] \[\033[${_arr_c}m\]❯\[\033[0m\] \[\033]133;B\007\]"
}
trap '__xsh_preexec' DEBUG
case "$(declare -p PROMPT_COMMAND 2>/dev/null)" in
  "declare -a"*)
    PROMPT_COMMAND+=(__xsh_precmd)
    ;;
  *)
    if [ -n "${PROMPT_COMMAND:-}" ]; then
      PROMPT_COMMAND="${PROMPT_COMMAND%;};__xsh_precmd"
    else
      PROMPT_COMMAND="__xsh_precmd"
    fi
    ;;
esac
XSH_BRC
        export __XSH_TMP_BASH="$_bd" __XSH_COMMON="$__xsh_common"
        export __XSH_C_BADGE="__C_BADGE__" __XSH_C_USER="__C_USER__" __XSH_C_PATH="__C_PATH__" __XSH_C_OK="__C_OK__" __XSH_C_ERR="__C_ERR__"
        rm -rf "$__XSH_TMP_DIR" 2>/dev/null
        exec "$__xsh_shell" --rcfile "$_brc" -i
      fi
    fi
    ;;
esac
rm -rf "$__XSH_TMP_DIR" 2>/dev/null
exec "$__xsh_shell" -l
"#;

/// Builds the remote shell bootstrap script tailored to `theme`.
fn build_remote_script(theme: &Theme, plain: bool) -> String {
    let (c_badge, c_user, c_path, c_ok, c_err) = if plain || theme.plain {
        (
            "1".to_owned(),
            "1".to_owned(),
            "1".to_owned(),
            "1".to_owned(),
            "1".to_owned(),
        )
    } else {
        (
            ansi_fg(theme.accent),
            ansi_fg(theme.prompt_user),
            ansi_fg(theme.prompt_path),
            ansi_fg(theme.success),
            ansi_fg(theme.error),
        )
    };
    let dir_col = if plain || theme.plain {
        "1".to_owned()
    } else {
        format!("1;{}", ansi_fg(theme.prompt_path))
    };
    let lnk_col = if plain || theme.plain {
        "1".to_owned()
    } else {
        format!("1;{}", ansi_fg(theme.accent))
    };
    let exe_col = if plain || theme.plain {
        "1".to_owned()
    } else {
        format!("1;{}", ansi_fg(theme.success))
    };
    let ls_colors = format!(
        "di={dir_col}:ln={lnk_col}:ex={exe_col}:pi=33:so=35:bd=1;33:cd=1;33:or=1;31:mi=1;31"
    );

    REMOTE_SCRIPT_TEMPLATE
        .replace("__LS_COLORS__", &ls_colors)
        .replace("__C_BADGE__", &c_badge)
        .replace("__C_USER__", &c_user)
        .replace("__C_PATH__", &c_path)
        .replace("__C_OK__", &c_ok)
        .replace("__C_ERR__", &c_err)
}

/// Builds the single-line bootstrap command passed to `ssh -t`.
///
/// Wrapped inside `sh -c '...'` with no inner single quotes, backslashes, or
/// bangs so remote `fish`, `csh`, and `tcsh` login shells execute it cleanly
/// without syntax errors.
#[must_use]
pub fn build_bootstrap(theme: &Theme, plain: bool) -> String {
    let script = build_remote_script(theme, plain);
    let b64 = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    format!(
        "sh -c 'case \"${{TERM:-}}\" in \"\"|dumb|unknown) export TERM=xterm-256color ;; esac; \
         export COLORTERM=\"${{COLORTERM:-truecolor}}\" CLICOLOR=1; \
         if command -v base64 >/dev/null 2>&1; then \
           _x=$(printf \"%s\" \"{b64}\" | base64 -d 2>/dev/null || printf \"%s\" \"{b64}\" | base64 -D 2>/dev/null); \
           if [ -n \"$_x\" ]; then \
             _d=$(mktemp -d /tmp/.xsh-ssh-XXXXXX 2>/dev/null); \
             if [ -n \"$_d\" ]; then \
               export __XSH_TMP_DIR=\"$_d\"; \
               printf \"%s\" \"$_x\" > \"$_d/init.sh\" && . \"$_d/init.sh\"; \
               rm -rf \"$_d\" 2>/dev/null; \
             fi; \
           fi; \
         fi; \
         exec \"${{SHELL:-/bin/sh}}\" -l'"
    )
}

/// Events detected while scanning remote PTY output bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanEvent {
    PromptReady,
    CommandStarted,
}

/// Streaming ANSI/OSC parser that tracks alternate-screen state, OSC 133 marks,
/// and the visible width of the last prompt line (`133;A`..`133;B`) across
/// arbitrary byte-chunk boundaries.
#[derive(Debug, Default)]
struct OutputScanner {
    alt_screen: bool,
    state: ScanState,
    buf: Vec<u8>,
    in_prompt: bool,
    saw_prompt_start: bool,
    prompt_line: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Normal,
    Esc,
    Osc,
    OscEsc,
    Csi,
}

impl OutputScanner {
    fn feed(&mut self, bytes: &[u8]) -> (Vec<ScanEvent>, bool) {
        let mut events = Vec::new();
        let mut saw_newline = false;
        for &b in bytes {
            match self.state {
                ScanState::Normal => {
                    if b == 0x1b {
                        self.state = ScanState::Esc;
                    } else {
                        if b == b'\n' {
                            saw_newline = true;
                        }
                        if self.in_prompt {
                            if b == b'\r' || b == b'\n' {
                                self.prompt_line.clear();
                            } else if b >= 0x20 && b != 0x7f && self.prompt_line.len() < 1024 {
                                self.prompt_line.push(b);
                            }
                        }
                    }
                }
                ScanState::Esc => match b {
                    b']' => {
                        self.buf.clear();
                        self.state = ScanState::Osc;
                    }
                    b'[' => {
                        self.buf.clear();
                        self.state = ScanState::Csi;
                    }
                    _ => self.state = ScanState::Normal,
                },
                ScanState::Osc => {
                    if b == 0x07 {
                        if let Some(ev) = self.finish_osc() {
                            events.push(ev);
                        }
                        self.buf.clear();
                        self.state = ScanState::Normal;
                    } else if b == 0x1b {
                        self.state = ScanState::OscEsc;
                    } else if self.buf.len() < 128 {
                        self.buf.push(b);
                    }
                }
                ScanState::OscEsc => {
                    if b == b'\\' {
                        if let Some(ev) = self.finish_osc() {
                            events.push(ev);
                        }
                        self.buf.clear();
                        self.state = ScanState::Normal;
                    } else {
                        self.buf.clear();
                        self.state = if b == b']' {
                            ScanState::Osc
                        } else if b == b'[' {
                            ScanState::Csi
                        } else {
                            ScanState::Normal
                        };
                    }
                }
                ScanState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.finish_csi(b);
                        self.buf.clear();
                        self.state = ScanState::Normal;
                    } else if self.buf.len() < 64 {
                        self.buf.push(b);
                    }
                }
            }
        }
        (events, saw_newline)
    }

    fn finish_osc(&mut self) -> Option<ScanEvent> {
        if self.buf == b"133;A" || self.buf.starts_with(b"133;A;") {
            self.in_prompt = true;
            self.saw_prompt_start = true;
            self.prompt_line.clear();
            None
        } else if self.buf == b"133;B" {
            self.in_prompt = false;
            Some(ScanEvent::PromptReady)
        } else if self.buf == b"133;C" || self.buf.starts_with(b"133;C;") {
            self.in_prompt = false;
            Some(ScanEvent::CommandStarted)
        } else {
            None
        }
    }

    fn finish_csi(&mut self, final_byte: u8) {
        if (final_byte == b'h' || final_byte == b'l') && self.buf.starts_with(b"?") {
            let enter = final_byte == b'h';
            for part in self.buf[1..].split(|&c| c == b';') {
                if matches!(part, b"1049" | b"47" | b"1047") {
                    self.alt_screen = enter;
                }
            }
        }
    }

    /// Cursor column at the end of the prompt (`None` if no `OSC 133;A` was seen).
    fn prompt_col(&self, cols: usize) -> Option<usize> {
        if !self.saw_prompt_start {
            return None;
        }
        let text = String::from_utf8_lossy(&self.prompt_line);
        let (_, col) = advance_cursor(0, &text, cols.max(1));
        Some(col)
    }
}

/// Models terminal cursor `(row_offset, col)` after writing `text` starting at
/// `(0, start_col)` on a terminal of width `cols` (handling wide CJK/emoji
/// glyphs and VT100 autowrap).
fn advance_cursor(start_col: usize, text: &str, cols: usize) -> (usize, usize) {
    let cols = cols.max(1);
    let mut row = 0usize;
    let mut col = start_col % cols;
    let mut pending_wrap = false;
    let mut tmp = [0u8; 4];

    for ch in text.chars() {
        let w = display_width(ch.encode_utf8(&mut tmp));
        if w == 0 {
            continue;
        }
        if pending_wrap {
            row += 1;
            col = 0;
            pending_wrap = false;
        }
        if col + w > cols && w <= cols {
            row += 1;
            col = 0;
        }
        col += w;
        if col >= cols {
            col = cols.saturating_sub(1);
            pending_wrap = true;
        }
    }
    (row, if pending_wrap { cols } else { col })
}

const OP_CHARS: &[char] = &['|', '&', ';', '<', '>', '(', ')'];

fn token_len(text: &str) -> usize {
    if text.starts_with(['(', ')']) {
        return 1;
    }
    if text.starts_with(OP_CHARS) {
        return text
            .find(|c: char| !"|&;<>".contains(c))
            .unwrap_or(text.len());
    }
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() || OP_CHARS.contains(&c) => return i,
            Some(_) | None => {}
        }
    }
    text.len()
}

/// Syntax-highlights `line` into ANSI-escaped text using xsh's active theme
/// colors (without touching the local filesystem).
#[must_use]
pub fn highlight_line(line: &str, colors: &Colors) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut rest = line;
    let mut expect_cmd = true;
    while !rest.is_empty() {
        if let Some(c) = rest.chars().next()
            && c.is_whitespace()
        {
            let n = rest
                .find(|ch: char| !ch.is_whitespace())
                .unwrap_or(rest.len());
            out.push_str(&rest[..n]);
            rest = &rest[n..];
            continue;
        }
        if rest.starts_with('#') {
            let _ = write!(out, "{}", colors.comment.paint(rest));
            break;
        }
        let n = token_len(rest);
        let tok = &rest[..n];
        rest = &rest[n..];

        if tok.starts_with(OP_CHARS) {
            let _ = write!(out, "{}", colors.operator.paint(tok));
            expect_cmd = !matches!(tok, "<" | ">" | ">>" | "<<" | "<<<" | "2>" | "2>>" | "&>");
            continue;
        }
        let is_assign = expect_cmd
            && tok.contains('=')
            && !tok.starts_with(['=', '\'', '"'])
            && tok.split('=').next().is_some_and(|k| {
                !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_')
            });
        if is_assign {
            let _ = write!(out, "{}", colors.var.paint(tok));
            continue;
        }
        if expect_cmd {
            expect_cmd = false;
            let style = if is_keyword(tok) {
                if matches!(tok, "then" | "do" | "else" | "elif" | "!" | "{") {
                    expect_cmd = true;
                }
                colors.keyword
            } else if BUILTINS.iter().any(|(b, _)| *b == tok) {
                colors.builtin
            } else {
                colors.command
            };
            let _ = write!(out, "{}", style.paint(tok));
            continue;
        }
        let style = if tok.starts_with(['\'', '"']) {
            colors.string
        } else if tok.starts_with('$') {
            colors.var
        } else if tok.starts_with('-') {
            colors.flag
        } else if is_keyword(tok) {
            colors.keyword
        } else {
            nu_ansi_term::Style::new()
        };
        let _ = write!(out, "{}", style.paint(tok));
    }
    out
}

/// Outcome of feeding local stdin bytes into [`LocalEditor`].
#[derive(Debug, PartialEq, Eq)]
enum EditAction {
    /// No visible change yet (waiting for the remainder of a UTF-8 char or paste).
    Noop,
    /// Redraw the locally highlighted line (bytes to write to local stdout).
    Redraw(Vec<u8>),
    /// Clear local preview and send these bytes to the remote PTY, then leave local edit mode.
    ForwardAndPassThrough(Vec<u8>),
}

enum StepOutcome {
    Continue,
    Changed,
    NeedMore,
    Forward(Vec<u8>),
}

/// Minimal local line editor that renders live xsh syntax highlighting at a
/// remote shell prompt and falls back cleanly to pass-through for Tab/history.
#[derive(Debug, Default)]
struct LocalEditor {
    buf: String,
    /// Cursor position in `buf` as a byte index (always on a UTF-8 char boundary).
    cursor: usize,
    /// Known prompt starting column (0-based), when `OSC 133;A` was observed.
    prompt_col: Option<usize>,
    /// Row offset (relative to the prompt start row) where the terminal cursor
    /// was left by the last `render()`.
    drawn_cursor_row: usize,
    /// Buffered incomplete UTF-8 bytes or multi-byte escape sequences across reads.
    pending: Vec<u8>,
    /// Whether we are currently buffering inside `\x1b[200~`..`\x1b[201~`.
    in_paste: bool,
    paste_buf: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_partial_escape_prefix(bytes: &[u8]) -> bool {
    const KNOWN: &[&[u8]] = &[
        b"\x1b[D",
        b"\x1b[C",
        b"\x1b[H",
        b"\x1b[F",
        b"\x1bOH",
        b"\x1bOF",
        b"\x1b[3~",
        b"\x1b[1;3D",
        b"\x1b[1;3C",
        b"\x1b[1;5D",
        b"\x1b[1;5C",
        PASTE_START,
    ];
    if bytes.len() < 2 || bytes[0] != 0x1b {
        return false;
    }
    KNOWN
        .iter()
        .any(|seq| seq.len() > bytes.len() && seq.starts_with(bytes))
}

impl LocalEditor {
    fn reset(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.pending.clear();
        self.in_paste = false;
        self.paste_buf.clear();
    }

    fn reset_all(&mut self) {
        self.reset();
        self.drawn_cursor_row = 0;
    }

    fn set_prompt_col(&mut self, col: Option<usize>) {
        self.prompt_col = col;
        self.drawn_cursor_row = 0;
    }

    /// Emits escape sequences that move the cursor back to the prompt start
    /// and erase any locally-rendered preview without relying on DECSC/DECRC
    /// when `prompt_col` is known.
    fn clear_preview(&mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        if let Some(pcol) = self.prompt_col {
            if self.drawn_cursor_row > 0 {
                let _ = write!(out, "\x1b[{}A", self.drawn_cursor_row);
            }
            let _ = write!(out, "\x1b[{}G\x1b[J", pcol + 1);
        } else {
            out.extend_from_slice(b"\x1b8\x1b[J");
        }
        self.drawn_cursor_row = 0;
        out
    }

    fn render(&mut self, colors: &Colors, cols: usize) -> Vec<u8> {
        let cols = cols.max(1);
        let mut out = self.clear_preview();
        let styled = highlight_line(&self.buf, colors);
        out.extend_from_slice(styled.as_bytes());

        if let Some(pcol) = self.prompt_col {
            let (end_row, end_col) = advance_cursor(pcol, &self.buf, cols);
            let (cur_row, cur_col) = if self.cursor == self.buf.len() {
                (end_row, end_col)
            } else {
                let (r, c) = advance_cursor(pcol, &self.buf[..self.cursor], cols);
                if c >= cols { (r + 1, 0) } else { (r, c) }
            };
            if end_row > cur_row {
                let _ = write!(out, "\x1b[{}A", end_row - cur_row);
            }
            if self.cursor < self.buf.len() || end_row != cur_row {
                let target_col = cur_col.min(cols.saturating_sub(1));
                let _ = write!(out, "\x1b[{}G", target_col + 1);
            }
            self.drawn_cursor_row = cur_row;
        } else {
            let tail_width = display_width(&self.buf[self.cursor..]);
            if tail_width > 0 {
                let _ = write!(out, "\x1b[{tail_width}D");
            }
            self.drawn_cursor_row = 0;
        }
        out
    }

    fn step_paste(&mut self) -> StepOutcome {
        if let Some(end) = find_subslice(&self.pending, PASTE_END) {
            self.paste_buf.extend_from_slice(&self.pending[..end]);
            self.pending.drain(..end + PASTE_END.len());
            self.in_paste = false;
            let pasted = std::mem::take(&mut self.paste_buf);
            if let Ok(s) = std::str::from_utf8(&pasted)
                && s.chars().all(|c| !c.is_control())
            {
                self.buf.insert_str(self.cursor, s);
                self.cursor += s.len();
                return StepOutcome::Changed;
            }
            let mut send = self.buf.as_bytes().to_vec();
            send.extend_from_slice(PASTE_START);
            send.extend_from_slice(&pasted);
            send.extend_from_slice(PASTE_END);
            send.extend_from_slice(&self.pending);
            self.reset();
            return StepOutcome::Forward(send);
        }
        let keep = PASTE_END.len() - 1;
        if self.pending.len() > keep {
            let move_len = self.pending.len() - keep;
            self.paste_buf.extend_from_slice(&self.pending[..move_len]);
            self.pending.drain(..move_len);
        }
        StepOutcome::NeedMore
    }

    fn step_escape(&mut self) -> StepOutcome {
        if self.pending.starts_with(PASTE_START) {
            self.pending.drain(..PASTE_START.len());
            self.in_paste = true;
            self.paste_buf.clear();
            return StepOutcome::Continue;
        }
        if self.pending.starts_with(b"\x1b\x7f") || self.pending.starts_with(b"\x1b\x08") {
            self.pending.drain(..2);
            self.delete_word_back();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1bb")
            || self.pending.starts_with(b"\x1b[1;3D")
            || self.pending.starts_with(b"\x1b[1;5D")
        {
            let n = if self.pending.starts_with(b"\x1bb") {
                2
            } else {
                6
            };
            self.pending.drain(..n);
            self.move_word_left();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1bf")
            || self.pending.starts_with(b"\x1b[1;3C")
            || self.pending.starts_with(b"\x1b[1;5C")
        {
            let n = if self.pending.starts_with(b"\x1bf") {
                2
            } else {
                6
            };
            self.pending.drain(..n);
            self.move_word_right();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1b[D") {
            self.pending.drain(..3);
            self.move_left();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1b[C") {
            self.pending.drain(..3);
            self.move_right();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1b[H") || self.pending.starts_with(b"\x1bOH") {
            self.pending.drain(..3);
            self.cursor = 0;
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1b[F") || self.pending.starts_with(b"\x1bOF") {
            self.pending.drain(..3);
            self.cursor = self.buf.len();
            return StepOutcome::Changed;
        }
        if self.pending.starts_with(b"\x1b[3~") {
            self.pending.drain(..4);
            self.delete_at_cursor();
            return StepOutcome::Changed;
        }
        if is_partial_escape_prefix(&self.pending) {
            return StepOutcome::NeedMore;
        }
        let mut send = self.buf.as_bytes().to_vec();
        send.extend_from_slice(&self.pending);
        self.reset();
        StepOutcome::Forward(send)
    }

    fn step_control(&mut self, b0: u8) -> StepOutcome {
        match b0 {
            b'\r' | b'\n' => {
                self.pending.remove(0);
                let mut send = self.buf.as_bytes().to_vec();
                send.push(b'\r');
                send.extend_from_slice(&self.pending);
                self.reset();
                StepOutcome::Forward(send)
            }
            0x03 => {
                let rest = std::mem::take(&mut self.pending);
                self.reset();
                StepOutcome::Forward(rest)
            }
            0x04 => {
                if self.buf.is_empty() {
                    let rest = std::mem::take(&mut self.pending);
                    self.reset();
                    StepOutcome::Forward(rest)
                } else {
                    self.pending.remove(0);
                    self.delete_at_cursor();
                    StepOutcome::Changed
                }
            }
            0x7f | 0x08 => {
                self.pending.remove(0);
                self.backspace();
                StepOutcome::Changed
            }
            0x01 => {
                self.pending.remove(0);
                self.cursor = 0;
                StepOutcome::Changed
            }
            0x05 => {
                self.pending.remove(0);
                self.cursor = self.buf.len();
                StepOutcome::Changed
            }
            0x15 => {
                self.pending.remove(0);
                self.buf.drain(..self.cursor);
                self.cursor = 0;
                StepOutcome::Changed
            }
            0x0b => {
                self.pending.remove(0);
                self.buf.truncate(self.cursor);
                StepOutcome::Changed
            }
            0x17 => {
                self.pending.remove(0);
                self.delete_word_back();
                StepOutcome::Changed
            }
            _ => {
                let mut send = self.buf.as_bytes().to_vec();
                send.extend_from_slice(&self.pending);
                self.reset();
                StepOutcome::Forward(send)
            }
        }
    }

    fn step_utf8(&mut self) -> StepOutcome {
        match std::str::from_utf8(&self.pending) {
            Ok(s) => {
                let take = s.find(char::is_control).unwrap_or(s.len());
                if take == 0 {
                    let mut send = self.buf.as_bytes().to_vec();
                    send.extend_from_slice(&self.pending);
                    self.reset();
                    return StepOutcome::Forward(send);
                }
                self.buf.insert_str(self.cursor, &s[..take]);
                self.cursor += take;
                self.pending.drain(..take);
                StepOutcome::Changed
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid > 0 {
                    let prefix = std::str::from_utf8(&self.pending[..valid]).unwrap_or("");
                    let take = prefix.find(char::is_control).unwrap_or(prefix.len());
                    if take > 0 {
                        self.buf.insert_str(self.cursor, &prefix[..take]);
                        self.cursor += take;
                        self.pending.drain(..take);
                        return StepOutcome::Changed;
                    }
                }
                if e.error_len().is_none() {
                    return StepOutcome::NeedMore;
                }
                let mut send = self.buf.as_bytes().to_vec();
                send.extend_from_slice(&self.pending);
                self.reset();
                StepOutcome::Forward(send)
            }
        }
    }

    fn handle_input(&mut self, bytes: &[u8], colors: &Colors, cols: usize) -> EditAction {
        self.pending.extend_from_slice(bytes);
        let mut changed = false;

        while !self.pending.is_empty() {
            let step = if self.in_paste {
                self.step_paste()
            } else {
                match self.pending[0] {
                    0x1b => self.step_escape(),
                    b if b < 0x20 || b == 0x7f => self.step_control(b),
                    _ => self.step_utf8(),
                }
            };
            match step {
                StepOutcome::Continue => {}
                StepOutcome::Changed => changed = true,
                StepOutcome::NeedMore => break,
                StepOutcome::Forward(send) => return EditAction::ForwardAndPassThrough(send),
            }
        }

        // If prompt_col is unknown (non-xsh prompt without OSC 133;A) and the
        // line would wrap, fall back to pass-through before DECRC could drift.
        if changed
            && self.prompt_col.is_none()
            && display_width(&self.buf) >= cols.saturating_sub(1).max(1)
        {
            let send = self.buf.as_bytes().to_vec();
            self.reset();
            return EditAction::ForwardAndPassThrough(send);
        }

        if changed {
            EditAction::Redraw(self.render(colors, cols))
        } else {
            EditAction::Noop
        }
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            let prev = self.buf[..self.cursor]
                .char_indices()
                .last()
                .map_or(0, |(idx, _)| idx);
            self.buf.drain(prev..self.cursor);
            self.cursor = prev;
        }
    }

    fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = self.buf[..self.cursor]
                .char_indices()
                .last()
                .map_or(0, |(idx, _)| idx);
        }
    }

    fn move_right(&mut self) {
        if self.cursor < self.buf.len()
            && let Some(c) = self.buf[self.cursor..].chars().next()
        {
            self.cursor += c.len_utf8();
        }
    }

    fn move_word_left(&mut self) {
        let before = &self.buf[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        self.cursor = trimmed.rfind(char::is_whitespace).map_or(0, |i| {
            i + trimmed[i..].chars().next().map_or(1, char::len_utf8)
        });
    }

    fn move_word_right(&mut self) {
        let after = &self.buf[self.cursor..];
        let ws = after
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(after.len());
        let word = after[ws..]
            .find(char::is_whitespace)
            .unwrap_or(after.len() - ws);
        self.cursor += ws + word;
    }

    fn delete_word_back(&mut self) {
        let before = &self.buf[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        let new_cur = trimmed.rfind(char::is_whitespace).map_or(0, |i| {
            i + trimmed[i..].chars().next().map_or(1, char::len_utf8)
        });
        self.buf.drain(new_cur..self.cursor);
        self.cursor = new_cur;
    }

    fn delete_at_cursor(&mut self) {
        if self.cursor < self.buf.len()
            && let Some(c) = self.buf[self.cursor..].chars().next()
        {
            self.buf.drain(self.cursor..self.cursor + c.len_utf8());
        }
    }
}

struct RawGuard;

impl RawGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("cannot enable raw terminal mode")?;
        Ok(Self)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Output signatures indicating the remote host rejected the bootstrap
/// (e.g. Windows OpenSSH, `cmd.exe`, PowerShell, `fish`, `csh`/`tcsh`, or
/// restricted shells).
fn looks_like_bootstrap_rejected(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "exec request failed",
        "'export' is not recognized",
        "the term 'export' is not recognized",
        "'sh' is not recognized",
        "the term 'sh' is not recognized",
        "the syntax of the command is incorrect",
        "unrecognized command",
        "invalid input detected",
        // fish
        "fish: unknown command",
        "unsupported use of '='",
        "missing end to balance",
        "expected a string, but found",
        "illegal command name",
        // csh / tcsh
        "export: command not found",
        "sh: command not found",
        "illegal variable name",
        "if: expression syntax",
        "badly placed ()",
        "variable syntax",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

fn plain_hosts_file(app: &App) -> std::path::PathBuf {
    app.paths.data_dir().join("ssh-plain-hosts")
}

fn is_plain_host(path: &std::path::Path, host: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.lines().any(|line| line.trim() == host))
}

fn remember_plain_host(path: &std::path::Path, host: &str) {
    if host.is_empty() || host.contains(['\n', '\r']) || is_plain_host(path, host) {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{host}");
    }
}

/// Runs an interactive SSH session with zero-install color/prompt bootstrap
/// and live local syntax highlighting at the remote prompt. Automatically
/// falls back to a plain `shell` channel on Windows, unsupported login shells,
/// or restricted SSH servers.
pub async fn run(app: &App, args: &[String]) -> Result<i32> {
    let plain = app.cfg.ui.no_color || app.theme.plain || std::env::var_os("NO_COLOR").is_some();
    let colors = Colors::new(&app.theme, plain);
    let enable_local_highlight = app.cfg.ui.highlight && !plain;
    let cache = plain_hosts_file(app);
    let host = target_host(args);

    let _raw = RawGuard::enter()?;
    let mut stdin = spawn_stdin_reader();

    if host.is_some_and(|h| is_plain_host(&cache, h)) {
        let (status, _, _) = run_session(app, args, None, &colors, false, &mut stdin.rx).await?;
        return Ok(status);
    }

    let bootstrap = build_bootstrap(&app.theme, plain);
    let (status, saw_prompt, head) = run_session(
        app,
        args,
        Some(&bootstrap),
        &colors,
        enable_local_highlight,
        &mut stdin.rx,
    )
    .await?;
    if !saw_prompt && status != 0 && looks_like_bootstrap_rejected(&head) {
        if let Some(h) = host {
            remember_plain_host(&cache, h);
        }
        let (fallback_status, _, _) =
            run_session(app, args, None, &colors, false, &mut stdin.rx).await?;
        return Ok(fallback_status);
    }
    Ok(status)
}

async fn run_session(
    app: &App,
    args: &[String],
    bootstrap: Option<&str>,
    colors: &Colors,
    enable_local_highlight: bool,
    stdin_rx: &mut mpsc::Receiver<Option<Vec<u8>>>,
) -> Result<(i32, bool, String)> {
    let (cols, rows) = size().unwrap_or((80, 24));
    let pty_sys = native_pty_system();
    let pair = pty_sys
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("cannot open local PTY for ssh")?;

    let mut cmd = CommandBuilder::new("ssh");
    cmd.cwd(app.shell.state().cwd());
    cmd.env_clear();
    for (k, v) in app.shell.state().env_vars() {
        cmd.env(k, v);
    }
    let term = app
        .shell
        .state()
        .var("TERM")
        .filter(|t| !t.is_empty())
        .unwrap_or("xterm-256color");
    cmd.env("TERM", term);
    if app.shell.state().var("COLORTERM").is_none_or(str::is_empty) {
        cmd.env("COLORTERM", "truecolor");
    }

    if bootstrap.is_some() {
        cmd.arg("-t");
    }
    for a in args {
        cmd.arg(a);
    }
    if let Some(script) = bootstrap {
        cmd.arg(script);
    }

    let mut child = pair.slave.spawn_command(cmd).context("cannot start ssh")?;
    drop(pair.slave);

    let pty_reader = pair
        .master
        .try_clone_reader()
        .context("cannot read ssh PTY")?;
    let pty_writer = pair.master.take_writer().context("cannot write ssh PTY")?;

    let mut pty_rx = spawn_pty_reader(pty_reader);
    let (saw_prompt, head) = proxy_loop(
        &*pair.master,
        pty_writer,
        &mut pty_rx,
        stdin_rx,
        colors,
        enable_local_highlight,
        usize::from(cols.max(1)),
    )
    .await;
    drop(pair.master);

    let status = tokio::task::spawn_blocking(move || {
        child
            .wait()
            .map_or(1, |s| i32::try_from(s.exit_code()).unwrap_or(1))
    })
    .await
    .unwrap_or(1);
    Ok((status, saw_prompt, head))
}

struct StdinReader {
    rx: mpsc::Receiver<Option<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StdinReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.rx.close();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_stdin_reader() -> StdinReader {
    let (tx, rx) = mpsc::channel(64);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 1024];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 50_000_000,
        };
        while !flag.load(Ordering::Relaxed) {
            let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Ok(_) => {
                    let rev = fds[0].revents();
                    if !rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                        continue;
                    }
                }
                Err(_) => {
                    let _ = tx.blocking_send(None);
                    break;
                }
            }
            if flag.load(Ordering::Relaxed) {
                break;
            }
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = tx.blocking_send(None);
                    break;
                }
                Ok(n) => {
                    if tx.blocking_send(Some(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
    StdinReader {
        rx,
        stop,
        handle: Some(handle),
    }
}

fn spawn_pty_reader(mut pty_reader: Box<dyn io::Read + Send>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(128);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

struct ProxyState<'a> {
    stdout: io::Stdout,
    scanner: OutputScanner,
    editor: LocalEditor,
    colors: &'a Colors,
    enable_local_highlight: bool,
    cols: usize,
    local_edit: bool,
    saw_prompt: bool,
    head: Vec<u8>,
}

impl<'a> ProxyState<'a> {
    fn new(colors: &'a Colors, enable_local_highlight: bool, cols: usize) -> Self {
        Self {
            stdout: io::stdout(),
            scanner: OutputScanner::default(),
            editor: LocalEditor::default(),
            colors,
            enable_local_highlight,
            cols: cols.max(1),
            local_edit: false,
            saw_prompt: false,
            head: Vec::new(),
        }
    }

    fn on_pty_bytes(&mut self, bytes: &[u8]) {
        if !self.saw_prompt && self.head.len() < 4096 {
            let take = (4096 - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
        }
        let had_local_preview = self.local_edit && !self.editor.buf.is_empty();
        if had_local_preview {
            let clear = self.editor.clear_preview();
            let _ = self.stdout.write_all(&clear);
        }
        let (events, saw_newline) = self.scanner.feed(bytes);
        let _ = self.stdout.write_all(bytes);
        let mut re_rendered = false;
        for ev in events {
            match ev {
                ScanEvent::PromptReady => {
                    self.saw_prompt = true;
                    if self.enable_local_highlight && !self.scanner.alt_screen {
                        let pcol = self.scanner.prompt_col(self.cols);
                        self.editor.set_prompt_col(pcol);
                        self.local_edit = true;
                        if pcol.is_none() {
                            let _ = self.stdout.write_all(b"\x1b7");
                        }
                        if !self.editor.buf.is_empty() {
                            let seq = self.editor.render(self.colors, self.cols);
                            let _ = self.stdout.write_all(&seq);
                            re_rendered = true;
                        }
                    }
                }
                ScanEvent::CommandStarted => {
                    self.editor.reset_all();
                    self.local_edit = false;
                }
            }
        }
        if self.scanner.alt_screen {
            self.editor.reset_all();
            self.local_edit = false;
        } else if had_local_preview && self.local_edit && !re_rendered {
            // Async remote output arrived while user was typing at prompt:
            // preserve unsent local buffer and re-render it cleanly.
            if saw_newline {
                self.editor.set_prompt_col(Some(0));
            }
            let seq = self.editor.render(self.colors, self.cols);
            let _ = self.stdout.write_all(&seq);
        }
        let _ = self.stdout.flush();
    }

    fn on_stdin_bytes(&mut self, bytes: &[u8], pty_writer: &mut dyn io::Write) {
        if self.local_edit && !self.scanner.alt_screen {
            match self.editor.handle_input(bytes, self.colors, self.cols) {
                EditAction::Noop => {}
                EditAction::Redraw(seq) => {
                    let _ = self.stdout.write_all(&seq);
                    let _ = self.stdout.flush();
                }
                EditAction::ForwardAndPassThrough(send) => {
                    let clear = self.editor.clear_preview();
                    let _ = self.stdout.write_all(&clear);
                    let _ = self.stdout.flush();
                    self.local_edit = false;
                    let _ = pty_writer.write_all(&send);
                    let _ = pty_writer.flush();
                }
            }
        } else {
            let _ = pty_writer.write_all(bytes);
            let _ = pty_writer.flush();
        }
    }

    fn on_stdin_eof(&mut self, pty_writer: &mut dyn io::Write) {
        if self.local_edit && !self.editor.buf.is_empty() {
            let clear = self.editor.clear_preview();
            let _ = self.stdout.write_all(&clear);
            let _ = self.stdout.flush();
            let mut send = self.editor.buf.as_bytes().to_vec();
            send.push(0x04);
            self.editor.reset_all();
            self.local_edit = false;
            let _ = pty_writer.write_all(&send);
            let _ = pty_writer.flush();
        } else {
            self.local_edit = false;
            let _ = pty_writer.write_all(&[0x04]);
            let _ = pty_writer.flush();
        }
    }
}

async fn proxy_loop(
    master: &dyn portable_pty::MasterPty,
    mut pty_writer: Box<dyn io::Write + Send>,
    pty_rx: &mut mpsc::Receiver<Vec<u8>>,
    stdin_rx: &mut mpsc::Receiver<Option<Vec<u8>>>,
    colors: &Colors,
    enable_local_highlight: bool,
    initial_cols: usize,
) -> (bool, String) {
    let mut winch = signal(SignalKind::window_change()).ok();
    let mut state = ProxyState::new(colors, enable_local_highlight, initial_cols);
    let mut stdin_closed = false;

    loop {
        tokio::select! {
            () = async {
                match winch.as_mut() {
                    Some(sig) => { let _ = sig.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Ok((c, r)) = size() {
                    state.cols = usize::from(c.max(1));
                    let _ = master.resize(PtySize {
                        rows: r,
                        cols: c,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
            out = pty_rx.recv() => {
                let Some(bytes) = out else { break };
                state.on_pty_bytes(&bytes);
            }
            inp = stdin_rx.recv(), if !stdin_closed => {
                if let Some(Some(bytes)) = inp {
                    state.on_stdin_bytes(&bytes, &mut *pty_writer);
                } else {
                    stdin_closed = true;
                    state.on_stdin_eof(&mut *pty_writer);
                }
            }
        }
    }
    (
        state.saw_prompt,
        String::from_utf8_lossy(&state.head).into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn wraps_only_interactive_login_ssh() {
        assert!(should_wrap(&s(&["user@host"])));
        assert!(should_wrap(&s(&["-p", "2222", "-i", "~/.ssh/id", "host"])));
        assert!(should_wrap(&s(&["-p2222", "-A", "prod"])));
        assert!(should_wrap(&s(&["-o", "ServerAliveInterval=60", "host"])));
        assert!(should_wrap(&s(&["-o", "RequestTTY=yes", "host"])));
        assert!(should_wrap(&s(&["-o", "RemoteCommand=none", "host"])));
        assert!(!should_wrap(&s(&[])));
        assert!(!should_wrap(&s(&["host", "ls", "-la"])));
        assert!(!should_wrap(&s(&["-N", "-L", "8080:localhost:80", "host"])));
        assert!(!should_wrap(&s(&["-T", "host"])));
        assert!(!should_wrap(&s(&["-V"])));
        assert!(!should_wrap(&s(&["-G", "host"])));
        assert!(!should_wrap(&s(&["-W", "h:22", "bastion"])));
        assert!(!should_wrap(&s(&["-o", "RequestTTY=no", "host"])));
        assert!(!should_wrap(&s(&["-oRequestTTY=no", "host"])));
        assert!(!should_wrap(&s(&["-o", "RequestTTY no", "host"])));
        assert!(!should_wrap(&s(&["-o", "RemoteCommand=htop", "host"])));
        assert!(!should_wrap(&s(&["-oRemoteCommand=tmux", "host"])));
    }

    #[test]
    fn scanner_tracks_osc133_prompt_col_and_alt_screen_across_chunks() {
        let mut sc = OutputScanner::default();
        let (ev, _) = sc.feed(b"\x1b]133;A\x07\x1b[32m[ssh] host \x1b[0m> \x1b]133");
        assert!(ev.is_empty());
        let (ev, _) = sc.feed(b";B\x07");
        assert_eq!(ev, vec![ScanEvent::PromptReady]);
        assert_eq!(sc.prompt_col(80), Some(display_width("[ssh] host > ")));
        let (ev, _) = sc.feed(b"\x1b]133;C\x1b\\");
        assert_eq!(ev, vec![ScanEvent::CommandStarted]);
        assert!(!sc.alt_screen);
        sc.feed(b"\x1b[?1049h");
        assert!(sc.alt_screen);
        sc.feed(b"\x1b[?1049l");
        assert!(!sc.alt_screen);
    }

    #[test]
    fn local_editor_highlights_cjk_width_option_bs_coalesced_and_paste() {
        let theme = Theme::builtin("neon").expect("builtin neon theme");
        let colors = Colors::new(&theme, false);
        let mut ed = LocalEditor::default();
        ed.set_prompt_col(Some(10));

        // Coalesced input with CJK split across chunks (中 = E4 B8 AD, width 2).
        assert!(matches!(
            ed.handle_input(b"echo \xe4\xb8", &colors, 80),
            EditAction::Redraw(_)
        ));
        assert_eq!(ed.buf, "echo ");
        assert!(matches!(
            ed.handle_input(b"\xad!", &colors, 80),
            EditAction::Redraw(_)
        ));
        assert_eq!(ed.buf, "echo 中!");

        // Moving left past '!' then '中' uses display width (not char count).
        let EditAction::Redraw(seq) = ed.handle_input(b"\x1b[D\x1b[D", &colors, 80) else {
            panic!("expected Redraw");
        };
        let rendered = String::from_utf8_lossy(&seq);
        // prompt_col=10 + "echo "(5) = col 15 -> 1-based CHA `\x1b[16G` (never DECRC `\x1b8`).
        assert!(!rendered.contains("\x1b8"), "{rendered:?}");
        assert!(rendered.contains("\x1b[16G"), "{rendered:?}");

        // Move to end, then Option-Backspace deletes "中!".
        let _ = ed.handle_input(b"\x05\x1b\x7f", &colors, 80);
        assert_eq!(ed.buf, "echo ");

        // Single-line bracketed paste inserts into local buffer cleanly.
        assert!(matches!(
            ed.handle_input(b"\x1b[200~hello world\x1b[201~", &colors, 80),
            EditAction::Redraw(_)
        ));
        assert_eq!(ed.buf, "echo hello world");

        // Multi-line bracketed paste flushes cleanly to remote shell.
        assert_eq!(
            ed.handle_input(b"\x1b[200~a\nb\x1b[201~", &colors, 80),
            EditAction::ForwardAndPassThrough(b"echo hello world\x1b[200~a\nb\x1b[201~".to_vec())
        );
        assert!(ed.buf.is_empty());
    }

    #[test]
    fn local_editor_handles_wrapped_lines_and_tab_fallback() {
        let theme = Theme::builtin("neon").expect("builtin neon theme");
        let colors = Colors::new(&theme, false);
        let mut ed = LocalEditor::default();
        ed.set_prompt_col(Some(10));

        // 15 chars on a 20-col terminal wraps to row 1 (col 5).
        let EditAction::Redraw(_) = ed.handle_input(b"123456789012345", &colors, 20) else {
            panic!("expected Redraw");
        };
        assert_eq!(ed.drawn_cursor_row, 1);

        // Moving home moves cursor to row 0 without using DECRC.
        let EditAction::Redraw(seq) = ed.handle_input(b"\x01", &colors, 20) else {
            panic!("expected Redraw");
        };
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("\x1b[1A"), "{s:?}");
        assert!(s.contains("\x1b[11G"), "{s:?}");
        assert_eq!(ed.drawn_cursor_row, 0);

        // Tab flushes typed prefix + tab and drops to pass-through; clear_preview
        // still remembers the wrapped row when cursor is on row 1.
        let EditAction::Redraw(_) = ed.handle_input(b"\x05", &colors, 20) else {
            panic!("expected Redraw");
        };
        assert_eq!(ed.drawn_cursor_row, 1);
        assert_eq!(
            ed.handle_input(b"\t", &colors, 20),
            EditAction::ForwardAndPassThrough(b"123456789012345\t".to_vec())
        );
        assert!(ed.buf.is_empty());
        let clear = String::from_utf8_lossy(&ed.clear_preview()).into_owned();
        assert!(clear.contains("\x1b[1A"), "{clear:?}");
        assert_eq!(ed.drawn_cursor_row, 0);
    }

    #[test]
    fn bootstrap_uses_sh_wrapper_mktemp_urlencode_and_safe_prompt_command() {
        let theme = Theme::builtin("neon").expect("builtin neon theme");
        let cmd = build_bootstrap(&theme, false);
        assert!(cmd.starts_with("sh -c '"));
        assert!(cmd.contains("COLORTERM"));
        assert!(cmd.contains("base64"));
        assert!(cmd.contains("mktemp -d /tmp/.xsh-ssh-XXXXXX"));
        // Inside sh -c '...' there must be no inner single quotes or backslashes (fish/csh safe).
        let inner = cmd
            .strip_prefix("sh -c '")
            .and_then(|s| s.strip_suffix('\''))
            .expect("wrapped in single quotes");
        assert!(!inner.contains('\''));
        assert!(!inner.contains('\\'));

        let script = build_remote_script(&theme, false);
        assert!(script.contains("133;B"));
        assert!(script.contains("LS_COLORS"));
        assert!(script.contains("__xsh_urlencode"));
        assert!(script.contains("PROMPT_COMMAND+=(__xsh_precmd)"));
        assert!(!script.contains("/tmp/.xsh-zdot-$$"));
        assert!(!script.contains("/tmp/.xsh-brc-$$"));
    }

    #[test]
    fn detects_windows_fish_csh_and_restricted_exec_rejection() {
        for sample in [
            "exec request failed on channel 0\r\n",
            "'export' is not recognized as an internal or external command",
            "The term 'export' is not recognized",
            "'sh' is not recognized as an internal or external command",
            "fish: Unknown command: export",
            "export: Command not found.",
            "Illegal variable name.",
            "if: Expression Syntax.",
        ] {
            assert!(looks_like_bootstrap_rejected(sample), "{sample}");
        }
        assert!(!looks_like_bootstrap_rejected(
            "Permission denied (publickey)."
        ));
        assert!(!looks_like_bootstrap_rejected("Connection refused"));
    }
}
