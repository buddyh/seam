//! The receiving machine. It listens for paired peers and replays their input
//! while it holds focus. It releases every key and button it pressed when
//! focus leaves, when the peer goes quiet, or when the connection drops.

use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};

use crate::config::Config;
use crate::features::{self, Ctx, Env};
use crate::layout::{MonitorLayout, write_layout};
use crate::link::{self, Router};
use crate::linux::{Cmd, Emulator, screen_layout, watch_monitors};
use crate::net::{self, Identity};
use crate::proto::{Motion, Msg, PROTO_VERSION, decode, dgram, read_msg, stream, write_msg};
use crate::state::Daemon;

/// Held keys are released if the source sends nothing for this long.
const QUIET: Duration = Duration::from_secs(1);
const HEARTBEAT: Duration = Duration::from_millis(250);
/// Failed handshakes logged per minute; a stranger can fail as often as it likes.
static REJECTED: net::Throttle = net::Throttle::new(5, Duration::from_secs(60));

// Linux evdev codes of the escape combo: both Shift keys held, then Escape.
const KEY_ESC: u16 = 1;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;

/// True when `code` going down completes the escape combo.
fn is_escape_combo(held: &HashSet<u16>, code: u16, down: bool) -> bool {
    // `!held.contains(Esc)`: an autorepeat of Esc never completes the combo.
    down && code == KEY_ESC
        && !held.contains(&KEY_ESC)
        && held.contains(&KEY_LEFTSHIFT)
        && held.contains(&KEY_RIGHTSHIFT)
}

/// Where `seam release` reaches the running receiver.
fn release_socket() -> Result<std::path::PathBuf> {
    Ok(crate::config::dir()?.join("release.sock"))
}

/// `seam release`: asks the running receiver to release every key and button
/// and hand focus back. Needs no network and no control API.
pub fn request_release() -> Result<()> {
    use anyhow::Context;
    let path = release_socket()?;
    let sock = std::os::unix::net::UnixDatagram::unbound()?;
    sock.send_to(b"release", &path)
        .with_context(|| format!("no receiver is listening at {} (is `seam run` up?)", path.display()))?;
    Ok(())
}

/// Listens on the release socket. Releases directly, so it works even if a
/// session is wedged, and tells every session to hand focus back.
fn listen_for_release(emu: Emulator, tx: broadcast::Sender<()>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = release_socket()?;
    // Bind inside a private (0700) directory, then rename into place, so the
    // socket is never reachable with looser permissions.
    let tmp_dir = path.with_file_name("release.tmp");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir(&tmp_dir)?;
    std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700))?;
    let bound = std::os::unix::net::UnixDatagram::bind(tmp_dir.join("s"));
    let moved = bound.and_then(|sock| {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(tmp_dir.join("s"), &path).map(|()| sock)
    });
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let sock = moved?;
    sock.set_nonblocking(true)?;
    let sock = tokio::net::UnixDatagram::from_std(sock)?;
    tokio::spawn(async move {
        let mut buf = [0u8; 16];
        while sock.recv(&mut buf).await.is_ok() {
            warn!("release requested (seam release)");
            emu.send(Cmd::ReleaseAll);
            let _ = tx.send(());
        }
    });
    Ok(())
}

/// Releases held input before the process exits on a signal, so a restart or
/// stop never leaves a key held in the compositor. Registered with the shared
/// shutdown handler, ahead of the audio hooks, so it runs first and no other
/// handler can exit before it.
fn release_on_exit(emu: Emulator) {
    crate::shutdown::on_signal(move || {
        info!("shutting down; releasing held keys and buttons");
        emu.release_and_sync(Duration::from_millis(500));
    });
}

/// Which connection holds focus. Only that connection may release input, so
/// a stale connection can never let go of keys held through a newer one.
#[derive(Default)]
struct Focus {
    conn: u64,
    epoch: Option<u64>,
    last_seq: u64,
}

type Shared = Arc<Mutex<Focus>>;

fn lock(f: &Shared) -> std::sync::MutexGuard<'_, Focus> {
    f.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `input` false is `run --no-input`: other channels run, but focus is never
/// accepted and nothing is replayed.
pub async fn run(cfg: Config, id: Identity, daemon: Arc<Daemon>) -> Result<()> {
    let input = daemon.input;
    let initial = screen_layout()?;
    let (w, h) = (initial.width, initial.height);
    daemon.set_local_displays(initial.monitors.clone());
    let emu = if input { Emulator::start(w, h)? } else { Emulator::disabled() };
    let ep = net::endpoint_live(&id, &cfg, true, daemon.allowed())?;
    if input {
        release_on_exit(emu.clone());
    }
    crate::mic::startup();
    info!(listen = %cfg.listen, width = w, height = h, monitors = initial.monitors.len(), input, fingerprint = %id.fingerprint(), "waiting for peers");
    let focus: Shared = Arc::default();
    let (screen_tx, screen) = watch::channel(initial);
    tokio::spawn(watch_monitors(emu.clone(), screen_tx, daemon.clone()));
    let (release_tx, _) = broadcast::channel::<()>(4);
    if input && let Err(e) = listen_for_release(emu.clone(), release_tx.clone()) {
        // Not fatal: the combo and the Mac hotkey still work.
        warn!("`seam release` is unavailable, cannot bind the release socket: {e:#}");
    }
    let next_id = Arc::new(AtomicU64::new(1));
    // Newest connection per peer fingerprint, by arrival order. A newer one
    // closes the older; a late-finishing older one closes itself.
    let live: Arc<Mutex<HashMap<String, (u64, quinn::Connection)>>> = Arc::default();
    while let Some(incoming) = ep.accept().await {
        let Some(incoming) = net::validated(incoming) else { continue };
        let from = incoming.remote_address();
        let (emu, cfg, focus, live, daemon) = (emu.clone(), cfg.clone(), focus.clone(), live.clone(), daemon.clone());
        let release = release_tx.subscribe();
        let screen = screen.clone();
        let conn_id = next_id.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    if REJECTED.allow() {
                        warn!(%from, "rejected connection: {e}");
                    }
                    return;
                }
            };
            let fp = net::peer_fingerprint(&conn).unwrap_or_default();
            // Register first, then check the peer still exists: a removal
            // either cuts this connection or is seen by the check.
            let _live = daemon.connected(&fp, conn.clone());
            let Some(who) = daemon.peer_name(&fp) else {
                conn.close(2u32.into(), b"peer removed");
                return;
            };
            {
                let mut live = live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                match live.get(&fp) {
                    Some((id, _)) if *id > conn_id => {
                        conn.close(1u32.into(), b"a newer connection exists");
                        return;
                    }
                    _ => {
                        if let Some((_, old)) = live.insert(fp.clone(), (conn_id, conn.clone())) {
                            old.close(1u32.into(), b"replaced by a newer connection");
                        }
                    }
                }
            }
            info!(peer = %who, addr = %conn.remote_address(), "peer connected");
            let sess = Sess {
                conn: &conn,
                conn_id,
                cfg: &cfg,
                emu: &emu,
                focus: &focus,
                screen,
                input,
                daemon: &daemon,
                who: &who,
                release,
            };
            if let Err(e) = serve(sess).await {
                warn!(peer = %who, "session ended: {e:#}");
            }
            {
                let mut f = lock(&focus);
                if f.conn == conn_id && f.epoch.is_some() {
                    f.epoch = None;
                    emu.send(Cmd::ReleaseAll);
                    daemon.set_focus(&who, false);
                }
            }
            let mut live = live.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if live.get(&fp).is_some_and(|(id, _)| *id == conn_id) {
                live.remove(&fp);
            }
        });
    }
    Ok(())
}

struct Sess<'a> {
    conn: &'a quinn::Connection,
    conn_id: u64,
    cfg: &'a Config,
    emu: &'a Emulator,
    focus: &'a Shared,
    /// This machine's monitor layout, updated on hotplug.
    screen: watch::Receiver<MonitorLayout>,
    input: bool,
    daemon: &'a Arc<Daemon>,
    /// The peer's name in this machine's config; focus state is keyed by it.
    who: &'a str,
    release: broadcast::Receiver<()>,
}

/// Releases everything and, if this connection holds focus, asks the source
/// to take input back.
async fn take_back(
    focus: &Shared,
    conn_id: u64,
    emu: &Emulator,
    remote_tx: &watch::Sender<bool>,
    (daemon, who): (&Daemon, &str),
    tx: &mut quinn::SendStream,
    why: &str,
) -> Result<()> {
    let epoch = {
        let mut f = lock(focus);
        if f.conn == conn_id { f.epoch.take() } else { None }
    };
    emu.send(Cmd::ReleaseAll);
    if let Some(epoch) = epoch {
        remote_tx.send_replace(false);
        daemon.set_focus(who, false);
        info!(epoch, why, "handing focus back to the source");
        write_msg(tx, &Msg::TakeBack { epoch }).await?;
    }
    Ok(())
}

/// Sends the detailed monitor layout on a background task with a short timeout
/// so a stalled uni-stream open/write never delays input or release handling.
fn spawn_monitor_layout(conn: &quinn::Connection, layout: MonitorLayout) {
    let conn = conn.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            if let Ok(mut s) = link::open_stream(&conn, stream::MONITORS).await
                && write_layout(&mut s, &layout).await.is_ok()
            {
                let _ = s.finish();
            }
        })
        .await;
    });
}

async fn serve(sess: Sess<'_>) -> Result<()> {
    let Sess { conn, conn_id, cfg, emu, focus, mut screen, input, daemon, who, mut release } = sess;
    let (mut tx, mut rx) = conn.accept_bi().await?;
    let peer = match tokio::time::timeout(Duration::from_secs(3), read_msg(&mut rx)).await?? {
        // The announced name is only a label; strip what could forge a log line.
        Some(Msg::Hello { proto, name }) if proto == PROTO_VERSION => crate::pair::clean_name(&name),
        other => bail!("bad hello: {other:?}"),
    };
    write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: cfg.name.clone() }).await?;
    let initial = screen.borrow_and_update().clone();
    write_msg(&mut tx, &Msg::Screen { width: initial.width, height: initial.height }).await?;
    spawn_monitor_layout(conn, initial);

    // Reading happens in its own task: read_msg is not cancel-safe, so it
    // must never sit in a select! next to a timer.
    let (msg_tx, mut msgs) = mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        loop {
            let r = read_msg(&mut rx).await;
            let end = !matches!(r, Ok(Some(_)));
            if msg_tx.send(r).is_err() || end {
                break;
            }
        }
    });
    let (remote_tx, remote_active) = watch::channel(false);
    let mut router = Router::new();
    let mut motions = router.datagrams(dgram::MOTION, 256);
    let ctx = Ctx {
        conn: conn.clone(),
        peer: peer.clone(),
        env: Env {
            features: daemon.features(),
            remote_active,
            clips: daemon.clips.clone(),
            audio: daemon.audio_env(),
            calls: daemon.calls.clone(),
        },
    };
    let mut force_local = daemon.force_local_requests();
    let mut tasks = features::start(&ctx, &mut router);
    tasks.0.append(&mut router.start(conn).0);
    {
        let (focus, emu) = (focus.clone(), emu.clone());
        tasks.push(tokio::spawn(async move {
            while let Some(b) = motions.recv().await {
                let Ok(m) = decode::<Motion>(&b) else { continue };
                let mut f = lock(&focus);
                if f.conn == conn_id && f.epoch == Some(m.epoch) && m.seq > f.last_seq {
                    f.last_seq = m.seq;
                    emu.send(Cmd::Motion { x: m.x, y: m.y });
                }
            }
        }));
    }

    let mut screen_live = true;
    let mut last_rx = Instant::now();
    let mut released_for_quiet = false;
    let mut tick = tokio::time::interval(HEARTBEAT);
    // Keys held by the source, to spot the escape combo.
    let mut held: HashSet<u16> = HashSet::new();
    let mine = |f: &Focus| f.conn == conn_id && f.epoch.is_some();
    let result = loop {
        tokio::select! {
            m = msgs.recv() => {
                let m = match m {
                    Some(Ok(Some(m))) => m,
                    Some(Ok(None)) | None => break Ok(()),
                    Some(Err(e)) => break Err(e),
                };
                last_rx = Instant::now();
                released_for_quiet = false;
                let active = mine(&lock(focus));
                match m {
                    Msg::Enter { epoch, .. } if !input => {
                        // No Ack: the source gives up and keeps input local.
                        warn!(epoch, "focus refused: running with --no-input");
                    }
                    Msg::Enter { epoch, x, y } => {
                        // Reset and place the cursor before accepting motion
                        // for the new epoch, so no datagram lands in between.
                        held.clear();
                        emu.send(Cmd::ReleaseAll);
                        emu.send(Cmd::Motion { x, y });
                        *lock(focus) = Focus { conn: conn_id, epoch: Some(epoch), last_seq: 0 };
                        remote_tx.send_replace(true);
                        daemon.set_focus(who, true);
                        write_msg(&mut tx, &Msg::Ack { epoch }).await?;
                        info!(epoch, "focus here");
                    }
                    Msg::Leave { epoch } => {
                        let mut f = lock(focus);
                        if f.conn == conn_id && f.epoch == Some(epoch) {
                            f.epoch = None;
                            held.clear();
                            emu.send(Cmd::ReleaseAll);
                            remote_tx.send_replace(false);
                            daemon.set_focus(who, false);
                            info!(epoch, "focus left");
                        }
                    }
                    Msg::Key { code, down } if active => {
                        if is_escape_combo(&held, code, down) {
                            held.clear();
                            take_back(focus, conn_id, emu, &remote_tx, (daemon, who), &mut tx, "escape combo").await?;
                        } else {
                            if down { held.insert(code); } else { held.remove(&code); }
                            emu.send(Cmd::Key { code, down });
                        }
                    }
                    Msg::Button { code, down, x, y } if active => {
                        emu.send(Cmd::Motion { x, y });
                        emu.send(Cmd::Button { code, down });
                    }
                    Msg::Scroll { dx, dy, discrete_x, discrete_y } if active => {
                        emu.send(Cmd::Scroll { dx, dy, discrete_x, discrete_y })
                    }
                    Msg::ScrollStop if active => emu.send(Cmd::ScrollStop),
                    Msg::ReleaseAll if active => {
                        held.clear();
                        emu.send(Cmd::ReleaseAll);
                    }
                    Msg::Heartbeat => {}
                    Msg::Key { .. } | Msg::Button { .. } | Msg::Scroll { .. } | Msg::ScrollStop | Msg::ReleaseAll => {}
                    other => warn!(?other, "ignored message"),
                }
            }
            r = screen.changed(), if screen_live => {
                if r.is_ok() {
                    let layout = screen.borrow_and_update().clone();
                    write_msg(&mut tx, &Msg::Screen { width: layout.width, height: layout.height }).await?;
                    spawn_monitor_layout(conn, layout);
                } else {
                    screen_live = false; // the monitor watcher ended
                }
            }
            _ = force_local.changed() => {
                // Only the source can hand its keyboard and mouse back.
                if mine(&lock(focus)) {
                    held.clear();
                    take_back(focus, conn_id, emu, &remote_tx, (daemon, who), &mut tx, "control API").await?;
                }
            }
            r = release.recv() => {
                // A closed channel cannot happen while `run` holds the sender.
                if !matches!(r, Err(broadcast::error::RecvError::Closed)) {
                    held.clear();
                    take_back(focus, conn_id, emu, &remote_tx, (daemon, who), &mut tx, "seam release").await?;
                }
            }
            _ = tick.tick() => {
                // Lets the source notice within a second if this machine vanishes.
                write_msg(&mut tx, &Msg::Heartbeat).await?;
                if mine(&lock(focus)) && !released_for_quiet && last_rx.elapsed() > QUIET {
                    warn!("source went quiet; releasing held keys and buttons");
                    held.clear();
                    emu.send(Cmd::ReleaseAll);
                    released_for_quiet = true;
                }
            }
        }
    };
    reader.abort();
    remote_tx.send_replace(false);
    drop(tasks);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_needs_both_shifts_and_escape_down() {
        let mut held = HashSet::new();
        assert!(!is_escape_combo(&held, KEY_ESC, true));
        held.insert(KEY_LEFTSHIFT);
        assert!(!is_escape_combo(&held, KEY_ESC, true));
        held.insert(KEY_RIGHTSHIFT);
        assert!(is_escape_combo(&held, KEY_ESC, true));
        assert!(!is_escape_combo(&held, KEY_ESC, false));
        assert!(!is_escape_combo(&held, 30, true));
        // A repeat of an Esc that is already down is not a fresh press.
        held.insert(KEY_ESC);
        assert!(!is_escape_combo(&held, KEY_ESC, true));
    }
}
