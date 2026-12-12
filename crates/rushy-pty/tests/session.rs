use std::error::Error;
use std::time::Duration;

use rushy_pty::{Dir, MuxCommand, PaneCommand, PaneEvent, SessionManager};
use tokio::sync::mpsc::Receiver;

type TestResult = Result<(), Box<dyn Error>>;

async fn wait_for(rx: &mut Receiver<PaneEvent>, mgr: &SessionManager, needle: &str) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(id) = mgr.focused() {
            if mgr.pane(id).is_some_and(|p| p.contents().contains(needle)) {
                return Ok(());
            }
        }
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Err(format!("never saw {needle:?}").into()),
        }
    }
}

#[tokio::test]
async fn sessions_split_navigate_and_kill() -> TestResult {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut mgr = SessionManager::new(PaneCommand::new("/bin/sh"), tx, (80, 24));
    let id = match mgr.create_session("work") {
        Err(rushy_pty::Error::Pty(e)) if e.contains("Operation not permitted") => {
            eprintln!("skipped: this environment does not allow PTYs ({e})");
            return Ok(());
        }
        other => other?,
    };
    mgr.attach(id)?;
    mgr.write_input(b"echo first-$((40+2))\r")?;
    wait_for(&mut rx, &mgr, "first-42").await?;

    let first = mgr.focused();
    mgr.apply(MuxCommand::SplitHorizontal)?;
    let second = mgr.focused();
    assert_ne!(first, second);
    let view = mgr.view().ok_or("no view")?;
    assert_eq!(view.panes.len(), 2);
    assert_eq!(view.panes[1].rect.x, 40);
    if let Some(p) = second.and_then(|id| mgr.pane(id)) {
        assert_eq!(p.size(), (38, 22));
    }
    mgr.write_input(b"echo second-$((1+1))\r")?;
    wait_for(&mut rx, &mgr, "second-2").await?;

    mgr.apply(MuxCommand::Focus(Dir::Left))?;
    assert_eq!(mgr.focused(), first);
    mgr.apply(MuxCommand::NewWindow)?;
    assert_eq!(mgr.view().ok_or("no view")?.windows.len(), 2);
    mgr.apply(MuxCommand::PrevWindow)?;
    assert_eq!(mgr.focused(), first);

    mgr.apply(MuxCommand::KillPane)?;
    assert_eq!(mgr.focused(), second);
    mgr.detach()?;
    assert!(!mgr.list_sessions()[0].attached);
    mgr.kill_session(id)?;
    assert!(mgr.is_empty());
    Ok(())
}

#[tokio::test]
async fn closing_an_earlier_window_keeps_the_active_one() -> TestResult {
    let (tx, _rx) = tokio::sync::mpsc::channel(1024);
    let mut mgr = SessionManager::new(PaneCommand::new("/bin/sh"), tx, (80, 24));
    let id = match mgr.create_session("w") {
        Err(rushy_pty::Error::Pty(e)) if e.contains("Operation not permitted") => {
            eprintln!("skipped: this environment does not allow PTYs ({e})");
            return Ok(());
        }
        other => other?,
    };
    mgr.attach(id)?;
    let w0 = mgr.focused().ok_or("no pane")?;
    mgr.apply(MuxCommand::NewWindow)?;
    let w1 = mgr.focused().ok_or("no pane")?;
    mgr.apply(MuxCommand::NewWindow)?;
    mgr.apply(MuxCommand::PrevWindow)?;
    assert_eq!(mgr.focused(), Some(w1));
    // The only pane of window 0 exits while window 1 is active.
    mgr.remove_pane(w0);
    let view = mgr.view().ok_or("no view")?;
    assert_eq!(view.windows.len(), 2);
    assert_eq!(mgr.focused(), Some(w1), "still showing the same window");
    assert!(view.windows[0].active);

    // A huge client size is clamped instead of allocating a giant screen.
    mgr.resize(u16::MAX, u16::MAX)?;
    let size = mgr.pane(w1).ok_or("no pane")?.size();
    assert!(size.0 <= 2_000 && size.1 <= 1_000, "{size:?}");
    mgr.resize(0, 0)?;
    assert!(mgr.view().is_some());
    Ok(())
}

#[tokio::test]
async fn modern_mux_commands_zoom_rename_select_swap_kill_window_and_metadata() -> TestResult {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut cmd = PaneCommand::new("/bin/sh");
    cmd.cwd = Some("/tmp".into());
    let mut mgr = SessionManager::new(cmd, tx, (80, 24));
    let id = match mgr.create_session("dev") {
        Err(rushy_pty::Error::Pty(e)) if e.contains("Operation not permitted") => {
            eprintln!("skipped: this environment does not allow PTYs ({e})");
            return Ok(());
        }
        other => other?,
    };
    mgr.attach(id)?;
    let p1 = mgr.focused().ok_or("no pane")?;

    // Metadata: initial cwd, OSC 2 title, OSC 7 cwd update, and scrollback.
    mgr.write_input(
        b"printf '\\033]2;build-pane\\007\\033]7;file://localhost/var/tmp\\007'; echo sb-marker-$((90+9))\r",
    )?;
    wait_for(&mut rx, &mgr, "sb-marker-99").await?;
    let view = mgr.view().ok_or("no view")?;
    assert_eq!(view.panes[0].title.as_deref(), Some("build-pane"));
    assert_eq!(view.panes[0].cwd.as_deref(), Some("/var/tmp"));
    let sb = mgr.scrollback(p1).ok_or("no scrollback")?;
    assert!(sb.iter().any(|l| l.contains("sb-marker-99")), "{sb:?}");

    // RenameWindow & ZoomPane.
    mgr.apply(MuxCommand::RenameWindow("editor".into()))?;
    mgr.apply(MuxCommand::SplitHorizontal)?;
    let p2 = mgr.focused().ok_or("no pane")?;
    assert_ne!(p1, p2);
    let v = mgr.view().ok_or("no view")?;
    assert_eq!(v.windows[0].title, "editor");
    assert!(!v.windows[0].zoomed);
    assert_eq!(v.panes.len(), 2);

    mgr.apply(MuxCommand::ZoomPane)?;
    let vz = mgr.view().ok_or("no view")?;
    assert!(vz.windows[0].zoomed);
    assert_eq!(vz.panes.len(), 1);
    assert_eq!(vz.panes[0].id, p2);
    assert_eq!(vz.panes[0].rect.width, 80);
    assert!(mgr.is_visible(p2));
    assert!(!mgr.is_visible(p1));

    // Unzoom and swap p2 (right) with p1 (left).
    mgr.apply(MuxCommand::ZoomPane)?;
    let vu = mgr.view().ok_or("no view")?;
    assert!(!vu.windows[0].zoomed);
    assert_eq!(vu.panes.len(), 2);
    assert_eq!(vu.panes[0].id, p1);
    assert_eq!(vu.panes[1].id, p2);

    mgr.apply(MuxCommand::SwapPane(Dir::Left))?;
    let vs = mgr.view().ok_or("no view")?;
    assert_eq!(vs.panes[0].id, p2);
    assert_eq!(vs.panes[1].id, p1);
    assert_eq!(mgr.focused(), Some(p2));

    // NewWindow, SelectWindow, KillWindow.
    mgr.apply(MuxCommand::NewWindow)?;
    mgr.apply(MuxCommand::RenameWindow("logs".into()))?;
    assert_eq!(mgr.view().ok_or("no view")?.windows.len(), 2);
    mgr.apply(MuxCommand::SelectWindow(0))?;
    let v0 = mgr.view().ok_or("no view")?;
    assert!(v0.windows[0].active);
    assert_eq!(v0.windows[0].title, "editor");

    mgr.apply(MuxCommand::KillWindow)?;
    let v_after = mgr.view().ok_or("no view")?;
    assert_eq!(v_after.windows.len(), 1);
    assert_eq!(v_after.windows[0].title, "logs");

    // Killing the last window ends the session cleanly.
    mgr.apply(MuxCommand::KillWindow)?;
    assert!(mgr.is_empty());
    assert!(mgr.attached().is_none());
    Ok(())
}
