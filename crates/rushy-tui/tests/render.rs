use std::collections::BTreeMap;
use std::error::Error;
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier};
use rushy_bundles::Segment;
use rushy_pty::{PaneId, PaneView, Rect, SessionId, SessionInfo, View, WindowInfo};
use rushy_tui::mux::{self, Options, Screens};
use rushy_tui::palette::{self, Action, PaletteOutcome};
use rushy_tui::{
    AiState, ConfigWatcher, Palette, PromptInput, RenderOpts, StatusInfo, Theme, Values, plain,
    render_prompt, render_status, segment_values_with_path,
};

type TestResult = Result<(), Box<dyn Error>>;

fn text(buf: &Buffer) -> String {
    let w = usize::from(buf.area.width);
    buf.content()
        .chunks(w)
        .map(|row| {
            row.iter()
                .map(|c| c.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn draw(w: u16, h: u16, f: impl FnOnce(&mut ratatui::Frame<'_>)) -> Result<Buffer, Box<dyn Error>> {
    let mut t = Terminal::new(TestBackend::new(w, h))?;
    t.draw(f)?;
    Ok(t.backend().buffer().clone())
}

fn segment(name: &str, format: &str, priority: u8, max: Option<u16>) -> Segment {
    Segment {
        segment: name.into(),
        color: "cyan".into(),
        format: format.into(),
        priority,
        max_width: max,
    }
}

fn vals(pairs: &[(&str, &[(&str, &str)])]) -> Values {
    pairs
        .iter()
        .map(|(k, v)| {
            (
                (*k).to_owned(),
                v.iter()
                    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                    .collect(),
            )
        })
        .collect()
}

#[test]
fn themes_parse_and_report_errors() -> TestResult {
    let t = Theme::builtin("tokyo-night")?;
    assert_eq!(t.prompt_format, "{user} {path} {git}{node}{python}❯ ");
    assert!(Theme::mono()?.plain);
    assert!(Theme::builtin("nope").is_err());
    let bad = "name = \"x\"\n[colors]\nbackground = \"#zzzzzz\"\n";
    assert!(Theme::parse("x.toml".as_ref(), bad).is_err());
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("mine.toml"),
        "name = \"mine\"\n[colors]\nbackground=\"black\"\nforeground=\"white\"\naccent=\"red\"\nerror=\"red\"\nsuccess=\"green\"\nprompt_user=\"blue\"\nprompt_path=\"cyan\"\n[prompt]\nformat=\"{path}> \"\n",
    )?;
    assert_eq!(Theme::load(dir.path(), "mine")?.prompt_format, "{path}> ");
    assert!(
        Theme::load(dir.path(), "../etc/passwd").is_err(),
        "names cannot escape the directory"
    );
    Ok(())
}

#[test]
fn prompt_segments_resolve_and_truncate() -> TestResult {
    let theme = Theme::builtin("tokyo-night")?;
    let input = PromptInput {
        user: "ash",
        host: "box",
        path: "~/code/rushy",
        status: 0,
    };
    let mut segs = BTreeMap::new();
    segs.insert(
        "git".to_owned(),
        segment("git", " {branch}{dirty} ", 80, Some(10)),
    );
    segs.insert(
        "node".to_owned(),
        segment("node", " node {version} ", 40, None),
    );
    let v = vals(&[
        (
            "git",
            &[("branch", "feature/very-long-branch"), ("dirty", "*")],
        ),
        ("node", &[("version", "22.1.0")]),
    ]);
    let wide = RenderOpts {
        width: 80,
        ascii: true,
    };
    assert_eq!(
        plain(&render_prompt(&theme, &input, &segs, &v, wide)),
        "ash ~/code/rushy feature/~ node 22.1.0 ❯ "
    );
    // Too narrow: the low-priority node segment goes first.
    let narrow = RenderOpts {
        width: 38,
        ascii: true,
    };
    let p = plain(&render_prompt(&theme, &input, &segs, &v, narrow));
    assert!(!p.contains("node") && p.contains("feature"), "{p}");
    // Segments with no values are omitted; failed status is shown.
    let failed = PromptInput { status: 2, ..input };
    let theme_status = Theme::parse(
        "t.toml".as_ref(),
        "name=\"t\"\n[colors]\nbackground=\"reset\"\nforeground=\"reset\"\naccent=\"reset\"\nerror=\"red\"\nsuccess=\"reset\"\nprompt_user=\"reset\"\nprompt_path=\"reset\"\n[prompt]\nformat=\"{status}{git}$ \"\n",
    )?;
    assert_eq!(
        plain(&render_prompt(
            &theme_status,
            &failed,
            &segs,
            &Values::new(),
            wide
        )),
        "[2] $ "
    );
    // Very narrow: the path is cut from the left.
    let tiny = RenderOpts {
        width: 15,
        ascii: true,
    };
    let cut = plain(&render_prompt(
        &theme,
        &input,
        &BTreeMap::new(),
        &Values::new(),
        tiny,
    ));
    assert_eq!(cut.chars().count(), 15, "{cut}");
    assert!(cut.contains('~') && cut.ends_with("❯ "));
    Ok(())
}

#[test]
fn status_bar_screenshot() -> TestResult {
    let theme = Theme::mono()?;
    let info = StatusInfo {
        session: "work".into(),
        window: 1,
        windows: vec![(1, "main".into(), true), (2, "logs".into(), false)],
        pane: "%3".into(),
        bundles: 4,
        ai: AiState::Ready("anthropic".into()),
        prefix_armed: false,
        clock: "14:05".into(),
    };
    let buf = draw(68, 1, |f| {
        f.render_widget(
            ratatui::widgets::Paragraph::new(render_status(&theme, &info, 68, true)),
            f.area(),
        );
    })?;
    assert_eq!(
        text(&buf),
        "[work] 1:main 2:logs pane %3 | bundles 4 | ai: anthropic      14:05"
    );
    let narrow = draw(20, 1, |f| {
        f.render_widget(
            ratatui::widgets::Paragraph::new(render_status(&theme, &info, 20, true)),
            f.area(),
        );
    })?;
    assert_eq!(render_status(&theme, &info, 20, true).width(), 20);
    let line = text(&narrow);
    assert!(line.ends_with(" 14:05"), "{line}");

    // Colored status bar with prefix pill and failed AI indicator.
    let color_theme = Theme::builtin("tokyo-night")?;
    let armed = StatusInfo {
        prefix_armed: true,
        ai: AiState::Failed("openai".into()),
        ..info
    };
    let styled = render_status(&color_theme, &armed, 80, false);
    assert_eq!(styled.width(), 80);
    let rendered: String = styled.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(rendered.contains("[PREFIX]"), "{rendered}");
    assert!(rendered.contains("1:main 2:logs"), "{rendered}");
    assert!(
        styled.spans.iter().any(
            |s| s.content.contains("ai: openai error") && s.style.fg == Some(color_theme.error)
        ),
        "failed AI span should use theme.error"
    );
    Ok(())
}

fn view() -> View {
    View {
        session: SessionInfo {
            id: SessionId(1),
            name: "work".into(),
            windows: 1,
            panes: 2,
            attached: true,
        },
        windows: vec![WindowInfo {
            index: 0,
            active: true,
            panes: 2,
            title: "main".into(),
            zoomed: false,
        }],
        panes: vec![
            PaneView {
                id: PaneId(1),
                rect: Rect::new(0, 0, 20, 5),
                focused: false,
                title: None,
                cwd: None,
            },
            PaneView {
                id: PaneId(2),
                rect: Rect::new(20, 0, 20, 5),
                focused: true,
                title: None,
                cwd: None,
            },
        ],
    }
}

#[test]
fn mux_screenshot_ascii_with_focus_and_content() -> TestResult {
    let theme = Theme::mono()?;
    let v = view();
    let mut screens = Screens::new();
    screens.sync(&v);
    screens.output(PaneId(1), b"left$ ls");
    screens.snapshot(PaneId(2), b"\x1b[1mright\x1b[0m> pwd");
    assert_eq!(screens.contents(PaneId(2)).as_deref(), Some("right> pwd"));
    let info = StatusInfo {
        session: "work".into(),
        window: 1,
        windows: vec![(1, "main".into(), true)],
        pane: "%2".into(),
        bundles: 0,
        ai: AiState::Off,
        prefix_armed: false,
        clock: "09:00".into(),
    };
    let opts = Options {
        ascii: true,
        status_bar: true,
    };
    assert_eq!(mux::pane_area((40, 6), true), (40, 5));
    let buf = draw(40, 6, |f| {
        mux::draw(f, &v, &screens, &theme, Some(&info), opts);
    })?;
    let expected = "\
+ %1 --------------++ %2 [active] -----+
|left$ ls          ||right> pwd        |
|                  ||                  |
|                  ||                  |
+------------------++------------------+";
    let got = text(&buf);
    assert_eq!(got.lines().take(5).collect::<Vec<_>>().join("\n"), expected);
    assert!(
        got.lines()
            .nth(5)
            .is_some_and(|l| l.starts_with("[work] 1:main pane %2") && l.ends_with("09:00")),
        "{got}"
    );
    Ok(())
}

#[test]
fn mux_view_larger_than_frame_is_clipped() -> TestResult {
    // The client shrank and the server's smaller layout has not arrived yet.
    let theme = Theme::mono()?;
    let v = view();
    let mut screens = Screens::new();
    screens.sync(&v);
    screens.output(PaneId(2), b"right side");
    // A three-row pane has a one-row inside; wrapping output must not
    // panic the emulator.
    let mut tiny = view();
    tiny.panes[0].rect = Rect::new(0, 0, 3, 3);
    screens.sync(&tiny);
    screens.output(
        PaneId(1),
        "a long line that wraps 日本語\r\n".repeat(10).as_bytes(),
    );
    screens.snapshot(PaneId(1), b"abcdefgh\r\nijkl");
    for (w, h) in [(10, 3), (1, 1), (25, 2)] {
        let buf = draw(w, h, |f| {
            mux::draw(
                f,
                &v,
                &screens,
                &theme,
                None,
                Options {
                    ascii: true,
                    status_bar: true,
                },
            );
        })?;
        assert_eq!(buf.area.width, w);
    }
    Ok(())
}

#[test]
fn wide_characters_respect_widths() -> TestResult {
    // CJK characters are two columns wide.
    assert_eq!(rushy_tui::truncate("日本語ブランチ", 7, true), "日本語~");
    assert_eq!(rushy_tui::truncate("日本", 4, true), "日本");
    assert_eq!(rushy_tui::truncate("日本", 3, true), "日~");
    assert_eq!(rushy_tui::truncate("日本", 1, true), "~");
    assert_eq!(rushy_tui::truncate("abc", 0, true), "");

    let theme = Theme::mono()?;
    let info = StatusInfo {
        session: "仕事のセッション名前".into(),
        window: 1,
        windows: vec![(1, "メイン".into(), true)],
        pane: "%1".into(),
        bundles: 0,
        ai: AiState::Off,
        prefix_armed: false,
        clock: "09:00".into(),
    };
    for w in [0, 1, 5, 8, 20, 33, 60] {
        let line = render_status(&theme, &info, w, false);
        assert!(
            line.width() == usize::from(w) || usize::from(w) < 7,
            "width {w}: {}",
            line.width()
        );
    }

    let input = PromptInput {
        user: "ユーザー",
        host: "box",
        path: "~/プロジェクト/日本語のディレクトリ",
        status: 0,
    };
    let theme = Theme::builtin("tokyo-night")?;
    // 12 columns of fixed text (user, spaces, `❯ `) plus a shortened path.
    for width in [16, 20, 30, 40] {
        let p = plain(&render_prompt(
            &theme,
            &input,
            &BTreeMap::new(),
            &Values::new(),
            RenderOpts { width, ascii: true },
        ));
        let cols = ratatui::text::Span::raw(p.as_str()).width();
        assert!(cols <= usize::from(width), "{width}: {p} is {cols} wide");
        assert!(p.contains('~') && p.ends_with("❯ "), "{p}");
    }
    Ok(())
}

#[test]
fn mux_unicode_borders_without_ascii_flag() -> TestResult {
    let theme = Theme::mono()?;
    let v = view();
    let mut screens = Screens::new();
    screens.sync(&v);
    let buf = draw(40, 5, |f| {
        mux::draw(
            f,
            &v,
            &screens,
            &theme,
            None,
            Options {
                ascii: false,
                status_bar: false,
            },
        )
    })?;
    let first = text(&buf).lines().next().unwrap_or_default().to_owned();
    assert!(first.starts_with('┌') && first.contains('●'), "{first}");
    Ok(())
}

#[test]
fn palette_filters_navigates_and_chooses() -> TestResult {
    let mut aliases = BTreeMap::new();
    aliases.insert("gs".to_owned(), "git status --short".to_owned());
    let items = palette::items(
        &[("cd", "change directory"), ("history", "list history")],
        &["git".to_owned()],
        &aliases,
        &["tokyo-night".to_owned(), "mono".to_owned()],
        &["cargo test".to_owned(), "ls".to_owned()],
    );
    let mut p = Palette::new(items);
    assert_eq!(
        p.visible().len(),
        2 + 1 + 1 + 2 + palette::AI_ACTIONS.len() + 2
    );
    for c in "tokyo".chars() {
        p.on_key(KeyEvent::from(KeyCode::Char(c)));
    }
    assert_eq!(
        p.current().map(|i| i.insert.as_str()),
        Some("theme tokyo-night")
    );
    let theme = Theme::mono()?;
    let buf = draw(50, 10, |f| p.render(f, f.area(), &theme))?;
    let shot = text(&buf);
    assert!(
        shot.contains("Command palette") && shot.contains("> tokyo") && shot.contains("theme"),
        "{shot}"
    );

    let mut p = Palette::new(palette::items(
        &[],
        &[],
        &BTreeMap::new(),
        &[],
        &["cargo test".into()],
    ));
    for c in "cargo".chars() {
        p.on_key(KeyEvent::from(KeyCode::Char(c)));
    }
    p.on_key(KeyEvent::from(KeyCode::Backspace));
    assert_eq!(p.query(), "carg");
    let Action::Choose(item) = p.on_key(KeyEvent::from(KeyCode::Enter)) else {
        return Err("expected a choice".into());
    };
    assert_eq!(item.insert, "cargo test");
    assert_eq!(p.on_key(KeyEvent::from(KeyCode::Esc)), Action::Close);
    Ok(())
}

#[test]
fn only_config_files_count_as_config_changes() {
    use std::path::Path;
    for yes in [
        "config.toml",
        "init.xsh",
        ".xsh.toml",
        "proj/.xsh.toml",
        "themes/mine.toml",
        "bundles/git/init.rushy",
        "bundles/git/README.md",
    ] {
        assert!(rushy_tui::is_config_path(Path::new(yes)), "{yes}");
    }
    for no in [
        "bundles/git",
        "LOCK",
        "history.db",
        "history.db-wal",
        "mux/default.sock",
        "registry.json",
        "ai/17-agent.bin",
        ".DS_Store",
        "themes/.DS_Store",
        "themes/.mine.toml.swp",
    ] {
        assert!(!rushy_tui::is_config_path(Path::new(no)), "{no}");
    }
}

#[tokio::test]
async fn watcher_ignores_database_writes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut w = ConfigWatcher::new(dir.path())?;
    let db = dir.path().join("history.db");
    tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(db, "row")
    });
    let changed = tokio::time::timeout(Duration::from_millis(2500), w.changed()).await;
    assert!(
        changed.is_err(),
        "a database write must not look like a config change"
    );
    Ok(())
}

#[tokio::test]
async fn watcher_reports_theme_changes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let themes = dir.path().join("themes");
    let mut w = ConfigWatcher::new(&themes)?;
    let path = themes.join("new.toml");
    tokio::task::spawn_blocking({
        let path = path.clone();
        move || {
            std::thread::sleep(Duration::from_millis(100));
            std::fs::write(path, "name = \"new\"")
        }
    });
    let changed = tokio::time::timeout(Duration::from_secs(10), w.changed()).await;
    assert_eq!(changed.ok(), Some(true));
    Ok(())
}

#[tokio::test]
async fn watcher_watches_project_xsh_toml_only() -> TestResult {
    let cfg = tempfile::tempdir()?;
    let proj = tempfile::tempdir()?;
    let mut w = ConfigWatcher::new(cfg.path())?;
    w.watch_project(Some(proj.path()))?;
    assert!(w.watched_project().is_some());

    // Unrelated files in the project dir (even .toml/.md) must NOT trigger reload.
    let cargo_toml = proj.path().join("Cargo.toml");
    tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(cargo_toml, "[package]")
    });
    let ignored = tokio::time::timeout(Duration::from_millis(1200), w.changed()).await;
    assert!(
        ignored.is_err(),
        "Cargo.toml in project dir must be ignored"
    );

    // Editing `.xsh.toml` in the watched project dir MUST trigger reload.
    let proj_cfg = proj.path().join(".xsh.toml");
    tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(proj_cfg, "[ui]\ntheme = \"nord\"\n")
    });
    let changed = tokio::time::timeout(Duration::from_secs(10), w.changed()).await;
    assert_eq!(changed.ok(), Some(true));

    w.watch_project(None)?;
    assert!(w.watched_project().is_none());
    Ok(())
}

#[test]
fn prompt_colors_error_chevron_and_collapses_spaces() -> TestResult {
    let theme = Theme::builtin("tokyo-night")?;
    let input = PromptInput {
        user: "ash",
        host: "box",
        path: "~/code/xsh",
        status: 1,
    };
    let mut segs = BTreeMap::new();
    segs.insert(
        "git".to_owned(),
        segment("git", " {branch}{dirty} ", 80, None),
    );
    segs.insert(
        "node".to_owned(),
        segment("node", " node {version} ", 40, None),
    );
    let v = vals(&[
        ("git", &[("branch", "main"), ("dirty", "*")]),
        ("node", &[("version", "22.0.0")]),
    ]);
    let pieces = render_prompt(
        &theme,
        &input,
        &segs,
        &v,
        RenderOpts {
            width: 80,
            ascii: false,
        },
    );
    let rendered = plain(&pieces);
    assert_eq!(rendered, "ash ~/code/xsh main* node 22.0.0 ❯ ");
    assert!(!rendered.contains("  "), "double space found: {rendered:?}");
    let chevron = pieces
        .iter()
        .find(|p| p.text == "❯")
        .ok_or("missing chevron piece")?;
    assert_eq!(chevron.color, theme.error);

    let ok_pieces = render_prompt(
        &theme,
        &PromptInput { status: 0, ..input },
        &segs,
        &v,
        RenderOpts {
            width: 80,
            ascii: false,
        },
    );
    assert!(ok_pieces.iter().all(|p| p.color != theme.error));
    Ok(())
}

#[test]
fn segment_values_with_path_caches_tool_versions() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin)?;
    let count_file = tmp.path().join("count");
    let fake_node = bin.join("node");
    let script = format!(
        "#!/bin/sh\necho x >> {}\necho v22.9.9\n",
        count_file.display()
    );
    std::fs::write(&fake_node, script)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755))?;
    }
    let path_str = bin.to_string_lossy().into_owned();
    let first = segment_values_with_path("node", tmp.path(), &path_str)
        .ok_or("expected fake node version")?;
    let second = segment_values_with_path("node", tmp.path(), &path_str)
        .ok_or("expected cached fake node version")?;
    assert_eq!(first.get("version").map(String::as_str), Some("22.9.9"));
    assert_eq!(second.get("version").map(String::as_str), Some("22.9.9"));
    let runs = std::fs::read_to_string(&count_file)?.lines().count();
    assert_eq!(runs, 1, "expected node --version to be cached");
    Ok(())
}

#[test]
fn palette_editing_scrolling_highlighting_and_outcomes() -> TestResult {
    let items: Vec<palette::Item> = (0..15)
        .map(|i| palette::Item {
            kind: palette::Kind::History,
            label: format!("cargo test --package crate_{i:02}"),
            detail: format!("run suite {i:02}"),
            insert: format!("cargo test --package crate_{i:02}"),
        })
        .collect();
    let mut p = Palette::new(items)
        .with_title("History search")
        .with_history_mode(true)
        .with_initial_query("cargo");
    assert_eq!(p.query(), "cargo");
    assert_eq!(p.cursor(), 5);

    // Line editing: Left, Home, End, Ctrl-W, Ctrl-U, Delete.
    p.on_key(KeyEvent::from(KeyCode::Left));
    assert_eq!(p.cursor(), 4);
    p.on_key(KeyEvent::from(KeyCode::Delete));
    assert_eq!(p.query(), "carg");
    p.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(p.cursor(), 0);
    p.on_key(KeyEvent::from(KeyCode::Char(' ')));
    p.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(p.cursor(), p.query().len());
    p.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(p.query(), " ");
    p.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(p.query(), "");

    // Smooth scrolling & Ctrl-R cycling.
    let theme = Theme::builtin("tokyo-night")?;
    let _ = draw(60, 8, |f| p.render(f, f.area(), &theme))?;
    // In height 8 with borders + query row, list height is 5 rows.
    for _ in 0..6 {
        p.on_key(KeyEvent::from(KeyCode::Down));
    }
    assert_eq!(p.selected_index(), 6);
    assert_eq!(p.scroll_offset(), 2);
    // Moving up inside the viewport must NOT jump scroll_offset.
    p.on_key(KeyEvent::from(KeyCode::Up));
    assert_eq!(p.selected_index(), 5);
    assert_eq!(p.scroll_offset(), 2);

    // Ctrl-R cycles to next match.
    p.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(p.selected_index(), 6);

    // Tab -> Edit, Enter -> Run.
    let edit = p.on_key(KeyEvent::from(KeyCode::Tab)).into_outcome();
    assert!(matches!(edit, Some(PaletteOutcome::Edit(_))));
    let run = p.on_key(KeyEvent::from(KeyCode::Enter)).into_outcome();
    assert!(matches!(run, Some(PaletteOutcome::Run(_))));

    // Render with query: match counter, footer hints, dimmed detail, highlighted match chars, no "history " col.
    let p_hi = Palette::new(vec![palette::Item {
        kind: palette::Kind::History,
        label: "git status".into(),
        detail: "show working tree".into(),
        insert: "git status".into(),
    }])
    .with_history_mode(true)
    .with_initial_query("gst");
    let buf = draw(60, 8, |f| p_hi.render(f, f.area(), &theme))?;
    let shot = text(&buf);
    assert!(shot.contains("1 / 1"), "{shot}");
    assert!(shot.contains("Enter: run"), "{shot}");
    assert!(
        !shot.contains("history "),
        "history mode hides kind col: {shot}"
    );
    // At least one cell in the matched row should be BOLD + theme.accent.
    let has_accent_bold = buf
        .content()
        .iter()
        .any(|c| c.fg == theme.accent && c.modifier.contains(Modifier::BOLD) && c.symbol() == "g");
    assert!(has_accent_bold, "matched glyph should be highlighted");
    let has_dim_detail = buf.content().iter().any(|c| {
        c.fg == Color::DarkGray && c.modifier.contains(Modifier::DIM) && c.symbol() == "w"
    });
    assert!(has_dim_detail, "detail text should be dimmed");

    // Empty state message.
    let p_empty = Palette::new(vec![]).with_initial_query("zzz");
    let empty_buf = draw(50, 8, |f| p_empty.render(f, f.area(), &theme))?;
    assert!(text(&empty_buf).contains("No matches"));
    Ok(())
}

#[test]
fn mux_borderless_zoom_scrollback_metadata_and_help_overlay() -> TestResult {
    let theme = Theme::builtin("tokyo-night")?;
    let single = View {
        session: SessionInfo {
            id: SessionId(1),
            name: "work".into(),
            windows: 1,
            panes: 1,
            attached: true,
        },
        windows: vec![WindowInfo {
            index: 0,
            active: true,
            panes: 1,
            title: "main".into(),
            zoomed: false,
        }],
        panes: vec![PaneView {
            id: PaneId(1),
            rect: Rect::new(0, 0, 30, 5),
            focused: true,
            title: Some("shell".into()),
            cwd: Some("/tmp/xsh".into()),
        }],
    };
    let mut screens = Screens::new();
    screens.sync(&single);
    screens.output(PaneId(1), b"hello world");

    // Single unsplit pane with ascii=false renders borderless starting at (0, 0).
    let buf = draw(30, 5, |f| {
        mux::draw(
            f,
            &single,
            &screens,
            &theme,
            None,
            Options {
                ascii: false,
                status_bar: false,
            },
        );
    })?;
    let first_line = text(&buf).lines().next().unwrap_or_default().to_owned();
    assert!(first_line.starts_with("hello world"), "{first_line}");
    // Default background cells use theme.background instead of Color::Reset.
    let cell0 = buf.cell((0, 0)).ok_or("missing cell")?;
    assert_eq!(cell0.bg, theme.background);

    // Zoomed pane draws border with `[ZOOM]` and pane title/cwd.
    let mut zoomed = single.clone();
    zoomed.windows[0].zoomed = true;
    let zbuf = draw(40, 5, |f| {
        mux::draw(
            f,
            &zoomed,
            &screens,
            &theme,
            None,
            Options {
                ascii: false,
                status_bar: false,
            },
        );
    })?;
    let ztop = text(&zbuf).lines().next().unwrap_or_default().to_owned();
    assert!(
        ztop.contains("%1") && ztop.contains("shell") && ztop.contains("[ZOOM]"),
        "{ztop}"
    );

    // Scrollback tracking and `[SCROLL +N]` indicator.
    for i in 0..10 {
        screens.output(PaneId(1), format!("line {i}\r\n").as_bytes());
    }
    let off = screens.scroll_up(PaneId(1), 3);
    assert_eq!(off, 3);
    assert!(screens.is_scrolled(PaneId(1)));
    let sbuf = draw(40, 5, |f| {
        mux::draw(
            f,
            &single,
            &screens,
            &theme,
            None,
            Options {
                ascii: false,
                status_bar: false,
            },
        );
    })?;
    let stop = text(&sbuf).lines().next().unwrap_or_default().to_owned();
    assert!(stop.contains("[SCROLL +3]"), "{stop}");
    assert_eq!(screens.scroll_down(PaneId(1), 2), 1);
    screens.reset_scroll(PaneId(1));
    assert_eq!(screens.scroll_offset(PaneId(1)), 0);

    // Help overlay renders cleanly.
    let hbuf = draw(70, 22, |f| {
        mux::render_help_overlay(f, "C-b", &theme, false);
    })?;
    let hshot = text(&hbuf);
    assert!(
        hshot.contains("Mux keybindings (prefix: C-b)")
            && hshot.contains("Toggle pane zoom")
            && hshot.contains("Detach from session"),
        "{hshot}"
    );
    Ok(())
}
