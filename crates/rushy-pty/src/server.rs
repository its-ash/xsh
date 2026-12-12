//! The multiplexer server: owns a [`SessionManager`] and serves clients over a
//! Unix socket.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixListener;
/// A connection to a multiplexer server. Use `into_split` to read and write
/// it from different tasks.
pub use tokio::net::UnixStream as Connection;
use tokio::sync::mpsc::{self, Sender, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::pane::{PaneCommand, PaneEvent};
use crate::proto::{ClientMsg, ServerMsg, read_frame, write_frame};
use crate::session::{MuxCommand, SessionManager};
use crate::{Error, Result};

const CLIENT_QUEUE: usize = 256;
const PANE_QUEUE: usize = 1_024;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Socket file path.
#[must_use]
pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("default.sock")
}

/// Connects to a running server.
///
/// # Errors
///
/// Fails if no server is listening.
pub async fn connect(dir: &Path) -> Result<Connection> {
    Ok(Connection::connect(socket_path(dir)).await?)
}

struct ClientHandle {
    tx: Sender<ServerMsg>,
    writer: JoinHandle<()>,
    needs_resync: bool,
}

enum Event {
    Connected(u64, ClientHandle),
    Msg(u64, ClientMsg),
    Gone(u64),
}

async fn bind_socket(dir: &Path) -> Result<(PathBuf, UnixListener)> {
    std::fs::create_dir_all(dir)?;
    restrict_dir(dir)?;
    let path = socket_path(dir);
    if path.exists() {
        if Connection::connect(&path).await.is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("multiplexer server already running at {}", path.display()),
            )
            .into());
        }
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
    }
    let listener = UnixListener::bind(&path)?;
    restrict_socket(&path)?;
    Ok((path, listener))
}

/// Runs the server until the last session ends or a termination signal arrives.
///
/// # Errors
///
/// Fails if another server is already listening on the socket or if the socket
/// cannot be created.
pub async fn serve(dir: &Path, command: PaneCommand) -> Result<()> {
    let (path, listener) = bind_socket(dir).await?;
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();
    let (pane_tx, mut pane_rx) = mpsc::channel::<PaneEvent>(PANE_QUEUE);
    let accept_tx = ev_tx.clone();
    let accept_task = tokio::spawn(async move {
        let mut next = 0u64;
        loop {
            match listener.accept().await {
                Ok((conn, _)) => {
                    next += 1;
                    spawn_client(next, conn, &accept_tx);
                }
                // Transient failures (e.g. EMFILE) must not stop the server
                // from accepting clients for the rest of its life.
                Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
            }
        }
    });

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    let mut mgr = SessionManager::new(command, pane_tx, (80, 24));
    let mut clients: HashMap<u64, ClientHandle> = HashMap::new();
    let mut attached: Option<u64> = None;
    let mut had_session = false;
    loop {
        let resync_wait = attached.and_then(|cid| {
            let c = clients.get(&cid)?;
            if c.needs_resync && !c.tx.is_closed() {
                let needed = (1 + mgr.visible_panes().len()).clamp(1, CLIENT_QUEUE);
                Some((cid, c.tx.clone(), needed))
            } else {
                None
            }
        });
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            has_space = wait_for_resync_space(resync_wait.as_ref()) => {
                if let Some((cid, _, _)) = resync_wait
                    && let Some(client) = clients.get_mut(&cid)
                    && client.needs_resync
                {
                    client.needs_resync = false;
                    if has_space && attached == Some(cid) {
                        send_view(&mgr, client, true);
                    }
                }
            }
            Some(ev) = ev_rx.recv() => match ev {
                Event::Connected(id, handle) => { clients.insert(id, handle); }
                Event::Gone(id) => {
                    clients.remove(&id);
                    if attached == Some(id) {
                        attached = None;
                        let _ = mgr.detach();
                    }
                }
                Event::Msg(id, msg) => {
                    handle(&mut mgr, &mut clients, &mut attached, id, msg);
                    if !mgr.is_empty() {
                        had_session = true;
                    }
                }
            },
            Some(ev) = pane_rx.recv() => {
                handle_pane_event(&mut mgr, &mut clients, &mut attached, ev);
            }
            else => break,
        }
        if had_session && mgr.is_empty() {
            break;
        }
    }
    accept_task.abort();
    // Drop client senders so writer tasks finish flushing queued replies before
    // the server exits.
    let writers: Vec<JoinHandle<()>> = clients.into_values().map(|c| c.writer).collect();
    let _ = tokio::time::timeout(FLUSH_TIMEOUT, async {
        for w in writers {
            let _ = w.await;
        }
    })
    .await;
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn wait_for_resync_space(wait: Option<&(u64, Sender<ServerMsg>, usize)>) -> bool {
    match wait {
        Some((_, tx, needed)) => tx.reserve_many(*needed).await.is_ok(),
        None => std::future::pending().await,
    }
}

fn handle_pane_event(
    mgr: &mut SessionManager,
    clients: &mut HashMap<u64, ClientHandle>,
    attached: &mut Option<u64>,
    ev: PaneEvent,
) {
    match ev {
        PaneEvent::Output(pane, bytes) => {
            if let Some(cid) = *attached
                && mgr.is_visible(pane)
                && let Some(client) = clients.get_mut(&cid)
                && !client.needs_resync
            {
                try_send_or_mark(client, ServerMsg::Output(pane, bytes));
            }
        }
        PaneEvent::Exited(pane) => {
            if mgr.pane(pane).is_none() {
                return;
            }
            let ours = mgr.session_of(pane) == mgr.attached();
            mgr.remove_pane(pane);
            if ours
                && let Some(cid) = *attached
                && let Some(client) = clients.get_mut(&cid)
            {
                client.needs_resync = false;
                send_view(mgr, client, true);
            }
            if mgr.attached().is_none() {
                // `send_view` told the client its session exited.
                *attached = None;
            }
        }
    }
}

fn restrict_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

fn restrict_socket(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

fn spawn_client(id: u64, conn: Connection, events: &UnboundedSender<Event>) {
    let (mut rx, mut tx) = conn.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMsg>(CLIENT_QUEUE);
    let reader_events = events.clone();
    let writer_events = events.clone();
    // The reader waits until `Connected` is queued, so the server never sees a
    // message from a client it does not know yet.
    let (start_tx, start_rx) = oneshot::channel::<()>();
    let reader = tokio::spawn(async move {
        if start_rx.await.is_err() {
            return;
        }
        while let Ok(Some(msg)) = read_frame::<_, ClientMsg>(&mut rx).await {
            if reader_events.send(Event::Msg(id, msg)).is_err() {
                return;
            }
        }
        let _ = reader_events.send(Event::Gone(id));
    });
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let last = matches!(msg, ServerMsg::Detached | ServerMsg::Exited);
            if write_frame(&mut tx, &msg).await.is_err() || last {
                break;
            }
        }
        reader.abort();
        let _ = writer_events.send(Event::Gone(id));
    });
    let _ = events.send(Event::Connected(
        id,
        ClientHandle {
            tx: out_tx,
            writer,
            needs_resync: false,
        },
    ));
    let _ = start_tx.send(());
}

fn try_send_or_mark(client: &mut ClientHandle, msg: ServerMsg) -> bool {
    match client.tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            client.needs_resync = true;
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

fn send_view(mgr: &SessionManager, client: &mut ClientHandle, snapshots: bool) {
    let Some(view) = mgr.view() else {
        let _ = client.tx.try_send(ServerMsg::Exited);
        return;
    };
    let ids: Vec<_> = view.panes.iter().map(|p| p.id).collect();
    if !try_send_or_mark(client, ServerMsg::View(view)) {
        return;
    }
    if snapshots {
        for id in ids {
            if let Some(p) = mgr.pane(id)
                && !try_send_or_mark(client, ServerMsg::Snapshot(id, p.snapshot()))
            {
                return;
            }
        }
    }
}

fn command_needs_snapshots(cmd: &MuxCommand) -> bool {
    !matches!(
        cmd,
        MuxCommand::Focus(_) | MuxCommand::RenameWindow(_) | MuxCommand::ZoomPane
    )
}

fn handle(
    mgr: &mut SessionManager,
    clients: &mut HashMap<u64, ClientHandle>,
    attached: &mut Option<u64>,
    id: u64,
    msg: ClientMsg,
) {
    if !clients.contains_key(&id) {
        return;
    }
    let mine = *attached == Some(id);
    match msg {
        ClientMsg::List => {
            if let Some(c) = clients.get_mut(&id) {
                let _ = c.tx.try_send(ServerMsg::Sessions(mgr.list_sessions()));
            }
        }
        ClientMsg::Kill(name) => handle_kill(mgr, clients, attached, id, name),
        ClientMsg::Attach {
            session,
            create,
            cols,
            rows,
            cwd,
        } => handle_attach(mgr, clients, attached, id, session, create, cols, rows, cwd),
        ClientMsg::Input(bytes) if mine => {
            let _ = mgr.write_input(&bytes);
        }
        ClientMsg::Resize { cols, rows } if mine => {
            if mgr.resize(cols, rows).is_ok()
                && let Some(c) = clients.get_mut(&id)
            {
                send_view(mgr, c, false);
            }
        }
        ClientMsg::Command(cmd) if mine => handle_command(mgr, clients, attached, id, cmd),
        ClientMsg::Input(_) | ClientMsg::Resize { .. } | ClientMsg::Command(_) => {
            if let Some(c) = clients.get(&id) {
                let _ =
                    c.tx.try_send(ServerMsg::Error(Error::NotAttached.to_string()));
            }
        }
    }
}

fn handle_kill(
    mgr: &mut SessionManager,
    clients: &mut HashMap<u64, ClientHandle>,
    attached: &mut Option<u64>,
    id: u64,
    name: String,
) {
    let killed = mgr
        .find(&name)
        .ok_or(Error::NoSession(name))
        .and_then(|s| mgr.kill_session(s));
    if let Some(c) = clients.get_mut(&id) {
        let _ = c.tx.try_send(match killed {
            Ok(()) => ServerMsg::Ok,
            Err(e) => ServerMsg::Error(e.to_string()),
        });
    }
    // The attached session is gone: tell its client instead of
    // leaving it attached to nothing.
    if mgr.attached().is_none()
        && let Some(cid) = attached.take()
        && let Some(c) = clients.get(&cid)
    {
        let _ = c.tx.try_send(ServerMsg::Exited);
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "unpacks ClientMsg::Attach fields"
)]
fn handle_attach(
    mgr: &mut SessionManager,
    clients: &mut HashMap<u64, ClientHandle>,
    attached: &mut Option<u64>,
    id: u64,
    session: String,
    create: bool,
    cols: u16,
    rows: u16,
    cwd: Option<String>,
) {
    let sid = match mgr.find(&session) {
        Some(s) => Ok(s),
        None if create => mgr.create_session_in(&session, cwd.map(PathBuf::from)),
        None => Err(Error::NoSession(session)),
    };
    let sid = match sid {
        Ok(s) => s,
        Err(e) => {
            if let Some(c) = clients.get(&id) {
                let _ = c.tx.try_send(ServerMsg::Error(e.to_string()));
            }
            return;
        }
    };
    if let Some(prev_id) = attached.filter(|p| *p != id)
        && let Some(prev) = clients.get(&prev_id)
    {
        let _ = prev.tx.try_send(ServerMsg::Detached);
    }
    let _ = mgr.resize(cols, rows);
    match mgr.attach(sid) {
        Ok(()) => {
            *attached = Some(id);
            if let Some(c) = clients.get_mut(&id) {
                c.needs_resync = false;
                send_view(mgr, c, true);
            }
        }
        Err(e) => {
            if let Some(c) = clients.get(&id) {
                let _ = c.tx.try_send(ServerMsg::Error(e.to_string()));
            }
        }
    }
}

fn handle_command(
    mgr: &mut SessionManager,
    clients: &mut HashMap<u64, ClientHandle>,
    attached: &mut Option<u64>,
    id: u64,
    cmd: MuxCommand,
) {
    if let MuxCommand::GetScrollback(pane_id) = cmd {
        let reply = if mgr.session_of(pane_id) == mgr.attached() {
            mgr.scrollback(pane_id).map_or_else(
                || ServerMsg::Error(format!("no such pane: {pane_id}")),
                |lines| ServerMsg::Scrollback(pane_id, lines),
            )
        } else {
            ServerMsg::Error(format!("no such pane: {pane_id}"))
        };
        if let Some(c) = clients.get_mut(&id) {
            try_send_or_mark(c, reply);
        }
        return;
    }
    let is_detach = matches!(cmd, MuxCommand::Detach);
    let snapshots = command_needs_snapshots(&cmd);
    match mgr.apply(cmd) {
        Ok(()) if mgr.attached().is_none() => {
            *attached = None;
            if let Some(c) = clients.get(&id) {
                let _ = c.tx.try_send(if is_detach {
                    ServerMsg::Detached
                } else {
                    ServerMsg::Exited
                });
            }
        }
        Ok(()) => {
            if let Some(c) = clients.get_mut(&id) {
                send_view(mgr, c, snapshots);
            }
        }
        Err(e) => {
            if let Some(c) = clients.get(&id) {
                let _ = c.tx.try_send(ServerMsg::Error(e.to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Dir, PaneId};

    #[tokio::test]
    async fn full_client_queue_marks_needs_resync_and_waits_for_space() {
        let (tx, mut rx) = mpsc::channel::<ServerMsg>(2);
        let writer = tokio::spawn(async {});
        let mut client = ClientHandle {
            tx,
            writer,
            needs_resync: false,
        };
        assert!(try_send_or_mark(&mut client, ServerMsg::Ok));
        assert!(try_send_or_mark(&mut client, ServerMsg::Ok));
        assert!(!client.needs_resync);
        // Third send overflows the bounded queue and marks needs_resync.
        assert!(!try_send_or_mark(
            &mut client,
            ServerMsg::Output(PaneId(1), b"overflow".to_vec())
        ));
        assert!(client.needs_resync);

        // Draining frees capacity so reserve_many completes immediately.
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_some());
        let wait = (1u64, client.tx.clone(), 2usize);
        assert!(wait_for_resync_space(Some(&wait)).await);
    }

    #[test]
    fn focus_rename_and_zoom_do_not_trigger_snapshot_storms() {
        assert!(!command_needs_snapshots(&MuxCommand::Focus(Dir::Left)));
        assert!(!command_needs_snapshots(&MuxCommand::RenameWindow(
            "logs".into()
        )));
        assert!(!command_needs_snapshots(&MuxCommand::ZoomPane));
        assert!(command_needs_snapshots(&MuxCommand::SplitHorizontal));
        assert!(command_needs_snapshots(&MuxCommand::NewWindow));
        assert!(command_needs_snapshots(&MuxCommand::SelectWindow(0)));
        assert!(command_needs_snapshots(&MuxCommand::SwapPane(Dir::Right)));
    }
}
