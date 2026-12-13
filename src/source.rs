//! The machine whose keyboard and mouse are in use. It dials the receiving
//! peer, keeps the session alive, and runs the focus state machine:
//! Local -> (edge hit) -> Remote(unacked) -> Ack -> Remote -> (return edge,
//! hotkey, timeout, peer loss) -> Local.

use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{Config, Peer};
use crate::features::{self, Ctx, Env};
use crate::layout::{MonitorLayout, read_layout};
use crate::link::{self, Router, Tasks};
use crate::net::{self, Identity};
use crate::proto::{Motion, Msg, PROTO_VERSION, dgram, read_msg, stream, write_msg};
use crate::state::Daemon;

const ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// A connected receiving peer.
pub struct Session {
    pub conn: quinn::Connection,
    pub tx: quinn::SendStream,
    pub incoming: mpsc::UnboundedReceiver<Msg>,
    pub width: f64,
    pub height: f64,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub layout: watch::Receiver<MonitorLayout>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    layout_tx: watch::Sender<MonitorLayout>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    detailed_monitors: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub name: String,
    /// The peer's name in this machine's config. Focus state is keyed by
    /// this, never by the name the peer announces.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub peer_name: String,
    /// Channel readers and channel tasks for this connection.
    _tasks: Tasks,
}

/// The peer's screen size as the focus code uses it. A zero side from a buggy
/// or hostile peer would make `clamp(0.0, side - 1.0)` panic, so each side is
/// at least 1.
fn screen_dims(width: u32, height: u32) -> (f64, f64) {
    (f64::from(width.max(1)), f64::from(height.max(1)))
}

pub fn the_peer(cfg: &Config) -> Result<Peer> {
    cfg.peers
        .iter()
        .find(|p| p.addr.is_some())
        .cloned()
        .context("no peer with an `addr` in the config; the source needs one to dial")
}

/// Waits until the config has a peer to dial. A pairing done while the
/// daemon runs adds one, so the source needs no restart for it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub async fn wait_for_peer(daemon: &Daemon) -> Peer {
    let mut told = false;
    loop {
        if let Some(p) = daemon.dial_peer() {
            return p;
        }
        if !told {
            info!("no peer with an `addr` yet; run `seam pair <addr>` to add one");
            told = true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Whether the key that was dialled is still a paired peer. Checked after
/// `Daemon::connected`, so a `peer_remove` during a slow connect either cuts
/// the registered connection or is caught here. Compared by key, not name:
/// a rename is harmless, a different key is not.
fn still_paired(daemon: &Daemon, peer: &Peer) -> bool {
    daemon.peer_name(&peer.fingerprint).is_some()
}

/// Connects and starts the channels. `env` is None for tools that only move
/// the pointer, such as `send-test`.
pub async fn connect(ep: &quinn::Endpoint, cfg: &Config, peer: &Peer, env: Option<&Env>) -> Result<Session> {
    tokio::time::timeout(Duration::from_secs(5), connect_inner(ep, cfg, peer, env))
        .await
        .with_context(|| format!("timed out connecting to {}", peer.name))?
}

async fn connect_inner(ep: &quinn::Endpoint, cfg: &Config, peer: &Peer, env: Option<&Env>) -> Result<Session> {
    let addr = peer.addr.unwrap();
    let conn = ep.connect(addr, "seam")?.await.with_context(|| format!("connecting to {} at {addr}", peer.name))?;
    // The pin lets any paired key in; make sure it is the peer we dialled.
    if net::peer_fingerprint(&conn).is_none_or(|fp| !fp.eq_ignore_ascii_case(&peer.fingerprint)) {
        conn.close(2u32.into(), b"unexpected peer");
        bail!("the machine at {addr} is not {}: its key does not match the paired one", peer.name);
    }
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: cfg.name.clone() }).await?;
    let name = match read_msg(&mut rx).await? {
        // The announced name is only a label for logs; strip what could forge a log line.
        Some(Msg::Hello { proto, name }) if proto == PROTO_VERSION => crate::pair::clean_name(&name),
        Some(Msg::Hello { proto, .. }) => {
            bail!("peer speaks protocol {proto}, this build speaks {PROTO_VERSION}; update both")
        }
        other => bail!("expected Hello, got {other:?}"),
    };
    let (width_u32, height_u32) = match read_msg(&mut rx).await? {
        Some(Msg::Screen { width, height }) => (width.max(1), height.max(1)),
        other => bail!("expected Screen, got {other:?}"),
    };
    let (width, height) = screen_dims(width_u32, height_u32);
    let (layout_tx, layout) = watch::channel(MonitorLayout::single(&name, width_u32, height_u32));
    let detailed_monitors = Arc::new(AtomicBool::new(false));
    let (in_tx, incoming) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            match read_msg(&mut rx).await {
                Ok(Some(m)) => {
                    if in_tx.send(m).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("control stream error: {e:#}");
                    break;
                }
            }
        }
    });
    let mut router = Router::new();
    let mut monitor_streams = router.streams(stream::MONITORS);
    let mut tasks = match env {
        Some(env) => features::start(&Ctx { conn: conn.clone(), peer: name.clone(), env: env.clone() }, &mut router),
        None => Tasks::default(),
    };
    {
        let layout_tx = layout_tx.clone();
        let detailed = detailed_monitors.clone();
        tasks.0.push(tokio::spawn(async move {
            while let Some(mut s) = monitor_streams.recv().await {
                match tokio::time::timeout(Duration::from_secs(3), read_layout(&mut s)).await {
                    Ok(Ok(l)) => {
                        detailed.store(true, AtomicOrdering::SeqCst);
                        layout_tx.send_replace(l);
                    }
                    Ok(Err(e)) => warn!("ignored bad monitor layout from peer: {e:#}"),
                    Err(_) => warn!("timed out reading monitor layout from peer"),
                }
            }
        }));
    }
    tasks.0.append(&mut router.start(&conn).0);
    info!(peer = %name, width, height, "connected");
    Ok(Session {
        conn,
        tx,
        incoming,
        width,
        height,
        layout,
        layout_tx,
        detailed_monitors,
        name,
        peer_name: peer.name.clone(),
        _tasks: tasks,
    })
}

pub(crate) fn send_motion(conn: &quinn::Connection, m: &Motion) -> Result<()> {
    // Two u64 varints (at most ten bytes each) and two f64 coordinates.
    // Only the tagged datagram needs a heap allocation.
    let mut buf = [0; 2 * 10 + 2 * 8];
    link::send_datagram(conn, dgram::MOTION, postcard::to_slice(m, &mut buf)?)
}

impl Session {
    pub fn motion(&self, m: &Motion) {
        let _ = send_motion(&self.conn, m);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn apply_legacy_screen(&mut self, width: u32, height: u32) {
        (self.width, self.height) = screen_dims(width, height);
        if !self.detailed_monitors.load(AtomicOrdering::SeqCst) {
            self.layout_tx.send_replace(MonitorLayout::single(&self.name, width, height));
        }
    }
}

/// Runs the channels with no keyboard or mouse capture: `seam run --no-input`.
/// Focus never moves, so `remote_active` stays false.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub async fn run_headless(cfg: Config, id: Identity, daemon: std::sync::Arc<Daemon>) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let d = daemon.clone();
        d.set_local_displays(crate::macos::monitors());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tick.tick().await;
                if let Ok(mons) = tokio::task::spawn_blocking(crate::macos::monitors).await {
                    d.set_local_displays(mons);
                }
            }
        });
    }
    wait_for_peer(&daemon).await;
    let ep = net::endpoint_live(&id, &cfg, false, daemon.allowed())?;
    let env = daemon.env();
    let mut routing_rx = daemon.routing_changes();
    let mut backoff = Duration::from_millis(500);
    loop {
        // A control client or a pairing may have added, removed or moved the peer.
        let Some(peer) = daemon.dial_peer() else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let _ = routing_rx.borrow_and_update();
        match connect(&ep, &cfg, &peer, Some(&env)).await {
            Ok(mut s) => {
                let _live = daemon.connected(&peer.fingerprint, s.conn.clone());
                if !still_paired(&daemon, &peer) {
                    s.conn.close(2u32.into(), b"peer removed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
                daemon.set_peer_monitors(&peer.fingerprint, s.layout.borrow_and_update().clone());
                backoff = Duration::from_millis(500);
                info!("running without input");
                let mut beat = tokio::time::interval(Duration::from_millis(250));
                let why = loop {
                    tokio::select! {
                        m = s.incoming.recv() => match m {
                            Some(Msg::Screen { width, height }) => {
                                s.apply_legacy_screen(width, height);
                                daemon.set_peer_monitors(&peer.fingerprint, s.layout.borrow().clone());
                            }
                            Some(_) => {}
                            None => break "control stream closed".to_string(),
                        },
                        r = s.layout.changed() => {
                            if r.is_ok() {
                                let l = s.layout.borrow_and_update().clone();
                                (s.width, s.height) = screen_dims(l.width, l.height);
                                daemon.set_peer_monitors(&peer.fingerprint, l);
                            }
                        }
                        r = routing_rx.changed() => {
                            if r.is_ok() {
                                let _ = routing_rx.borrow_and_update();
                                if dial_target_changed(&daemon, &peer) {
                                    s.conn.close(0u32.into(), b"dial target changed");
                                    break "dial target changed".to_string();
                                }
                            }
                        }
                        _ = beat.tick() => if let Err(e) = write_msg(&mut s.tx, &Msg::Heartbeat).await { break format!("{e:#}") },
                        e = s.conn.closed() => break format!("connection closed: {e}"),
                    }
                };
                warn!(why, "session ended");
            }
            Err(e) => warn!("{e:#}"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// True when the active dial target changed (different peer, different addr,
/// or cleared), so the current session should reconnect immediately.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn dial_target_changed(daemon: &Daemon, current: &Peer) -> bool {
    match daemon.dial_peer() {
        Some(next) => !next.fingerprint.eq_ignore_ascii_case(&current.fingerprint) || next.addr != current.addr,
        None => true,
    }
}

/// Synthetic test: enter the peer, draw a circle, leave. No capture needed.
pub async fn send_test(cfg: Config, id: Identity, hold: Vec<u16>, hold_secs: u64) -> Result<()> {
    let peer = the_peer(&cfg)?;
    let ep = net::endpoint(&id, &cfg, false)?;
    let mut s = connect(&ep, &cfg, &peer, None).await?;
    let (cx, cy) = (s.width / 2.0, s.height / 2.0);
    let r = s.height / 4.0;
    write_msg(&mut s.tx, &Msg::Enter { epoch: 1, x: cx + r, y: cy }).await?;
    let ack = tokio::time::timeout(ACK_TIMEOUT * 4, async {
        while let Some(m) = s.incoming.recv().await {
            if matches!(m, Msg::Ack { .. }) {
                return Some(m);
            }
        }
        None
    })
    .await;
    info!(?ack, "enter answered");
    if !hold.is_empty() {
        return hold_keys(s, &hold, hold_secs).await;
    }
    let start = Instant::now();
    let mut seq = 0;
    while start.elapsed() < Duration::from_secs(2) {
        let t = start.elapsed().as_secs_f64() * std::f64::consts::TAU / 2.0;
        seq += 1;
        s.motion(&Motion { epoch: 1, seq, x: cx + r * t.cos(), y: cy + r * t.sin() });
        if seq % 25 == 0 {
            write_msg(&mut s.tx, &Msg::Heartbeat).await?;
        }
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    write_msg(&mut s.tx, &Msg::Leave { epoch: 1 }).await?;
    s.tx.finish()?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.conn.close(0u32.into(), b"test done");
    info!(motions = seq, "send-test finished");
    Ok(())
}

/// Test aid for `send-test --hold`: presses keys on the peer and keeps the
/// session alive, so a test can kill either side while they are held.
async fn hold_keys(mut s: Session, keys: &[u16], secs: u64) -> Result<()> {
    for &code in keys {
        write_msg(&mut s.tx, &Msg::Key { code, down: true }).await?;
        info!(code, "key down sent");
    }
    let deadline = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    let mut beat = tokio::time::interval(Duration::from_millis(250));
    let mut took_back = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = beat.tick() => write_msg(&mut s.tx, &Msg::Heartbeat).await?,
            m = s.incoming.recv() => match m {
                Some(Msg::Heartbeat) => {}
                Some(m @ Msg::TakeBack { .. }) => { info!(?m, "peer took focus back"); took_back = true; break }
                Some(m) => info!(?m, "received"),
                None => { warn!("control stream closed"); break }
            },
        }
    }
    if !took_back {
        for &code in keys {
            let _ = write_msg(&mut s.tx, &Msg::Key { code, down: false }).await;
        }
    }
    let _ = write_msg(&mut s.tx, &Msg::Leave { epoch: 1 }).await;
    let _ = s.tx.finish();
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.conn.close(0u32.into(), b"test done");
    Ok(())
}

#[cfg(target_os = "macos")]
pub use mac::run;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::layout::{Crossing, detect_return, entry_point, fallback_return_point};
    use crate::macos::lifecycle::{Away, Reason};
    use crate::macos::{CapEvent, Capture};
    use crate::secure_input::{self, Holder, Monitor, Probe};
    const HEARTBEAT: Duration = Duration::from_millis(250);
    /// Focus returns to the Mac if the peer is silent this long.
    const PEER_SILENT: Duration = Duration::from_secs(2);
    use core_graphics::display::CGPoint;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    struct Remote {
        epoch: u64,
        x: f64,
        y: f64,
        acked: bool,
        since: Instant,
        entry: Crossing,
        seq: u64,
    }

    pub async fn run(cfg: Config, id: Identity, daemon: Arc<Daemon>) -> Result<()> {
        daemon.set_local_displays(crate::macos::monitors());
        // Wait until a peer has a dialable address and either a legacy edge or
        // an explicit seam rule before installing the event tap.
        let mut told = false;
        loop {
            let peer = wait_for_peer(&daemon).await;
            let (_, seams) = daemon.routing_snapshot();
            if peer.edge.is_some() || seams.iter().any(|s| s.peer == peer.name) {
                break;
            }
            if !told {
                warn!(
                    "the peer to dial has no `edge` or `[[seams]]`; configure one in Displays, Peers, or `seam peer-add`"
                );
                told = true;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let (init_peers, init_seams) = daemon.routing_snapshot();
        let d_disp = daemon.clone();
        let (cap, mut events) = Capture::start(init_peers, init_seams, move |mons| d_disp.set_local_displays(mons))?;
        let mut routing_rx = daemon.routing_changes();
        let secure = Arc::new(SecureWatch::new(secure_input::SystemProbe));
        tokio::spawn(watch_secure_input(cap.clone(), daemon.clone(), secure.clone()));
        let ep = net::endpoint_live(&id, &cfg, false, daemon.allowed())?;
        let env = daemon.env();
        let mut epoch = 0u64;
        let mut backoff = Duration::from_millis(500);
        loop {
            if routing_rx.has_changed().unwrap_or(false) {
                let (peers, seams) = routing_rx.borrow_and_update().clone();
                cap.set_routing(peers, seams);
            }
            // A control client or a pairing may have added, removed or moved the peer.
            let Some(peer) = daemon.dial_peer() else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            match connect(&ep, &cfg, &peer, Some(&env)).await {
                Ok(mut s) => {
                    let _live = daemon.connected(&peer.fingerprint, s.conn.clone());
                    if !still_paired(&daemon, &peer) {
                        s.conn.close(2u32.into(), b"peer removed");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                        continue;
                    }
                    let initial_layout = s.layout.borrow_and_update().clone();
                    daemon.set_peer_monitors(&peer.fingerprint, initial_layout.clone());
                    // Sync latest routing before arming the edge.
                    {
                        let (peers, seams) = routing_rx.borrow_and_update().clone();
                        cap.set_routing(peers, seams);
                    }
                    // Drop anything the tap queued while there was no session.
                    while events.try_recv().is_ok() {}
                    if cap.is_remote() {
                        cap.go_local(None);
                    }
                    backoff = Duration::from_millis(500);
                    // Fresh check-in first, so a stale one cannot make the
                    // watchdog cancel the first Enter of this session.
                    cap.checkin();
                    cap.set_ready_peer(Some((peer.name.clone(), initial_layout)));
                    cap.peer_ready.store(true, Ordering::SeqCst);
                    let reason =
                        session(&cap, &mut events, s, &peer, &mut routing_rx, &mut epoch, (&daemon, &secure)).await;
                    daemon.set_focus(&peer.name, false);
                    cap.peer_ready.store(false, Ordering::SeqCst);
                    cap.set_ready_peer(None);
                    cap.go_local(None);
                    warn!(?reason, "session ended");
                }
                Err(e) => {
                    warn!("{e:#}");
                    // Drain events so an edge hit while offline does not linger.
                    while events.try_recv().is_ok() {}
                    if cap.is_remote() {
                        cap.go_local(None);
                    }
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
    }

    /// Maps a Secure Event Input change onto the away state (which gives
    /// remote focus back and stops the edge) and the status.
    pub(super) fn apply_secure_input(away: &Away, state: Option<Holder>, publish: impl FnOnce(Option<Holder>)) {
        match secure_input::notice(state.as_ref()) {
            Some(text) => warn!("{text}; focus stays on this Mac until it ends"),
            None => info!("secure input ended"),
        }
        away.set(Reason::SecureInput, state.is_some());
        publish(state);
    }

    /// The one reader of Secure Event Input. The poll and the crossing-time
    /// check share it, so both see the same last reading and a change is
    /// applied (and logged) once.
    pub(super) struct SecureWatch<P> {
        mon: std::sync::Mutex<Monitor<P>>,
    }

    impl<P: Probe> SecureWatch<P> {
        pub(super) fn new(probe: P) -> Self {
            Self { mon: std::sync::Mutex::new(Monitor::new(probe)) }
        }

        /// Reads the probe now, applies a change, and says whether it is on.
        pub(super) fn check(&self, away: &Away, publish: impl FnOnce(Option<Holder>)) -> bool {
            let mut m = self.mon.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(state) = m.poll() {
                apply_secure_input(away, state, publish);
            }
            m.current().is_some()
        }
    }

    /// Polls Secure Event Input: often while focus is on the peer (keys
    /// typed into the wrong place are the harm), slowly otherwise. Also
    /// reports edge hits the tap refused.
    async fn watch_secure_input(cap: Arc<Capture>, daemon: Arc<Daemon>, watch: Arc<SecureWatch<impl Probe>>) {
        let mut refused = cap.away.subscribe_refused();
        loop {
            watch.check(&cap.away, |h| daemon.set_secure_input(h));
            let wait = if cap.is_remote() { secure_input::POLL_REMOTE } else { secure_input::POLL_LOCAL };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = refused.changed() => daemon.note_secure_blocked(),
            }
        }
    }

    async fn leave(
        cap: &Arc<Capture>,
        s: &mut Session,
        remote: &mut Option<Remote>,
        at: Option<CGPoint>,
        why: &str,
        daemon: &Daemon,
    ) -> Result<()> {
        if let Some(r) = remote.take() {
            let point = at.unwrap_or_else(|| {
                let layout = s.layout.borrow().clone();
                let (rx, ry) =
                    cap.with_displays(|displays| fallback_return_point(displays, &layout, &r.entry, (r.x, r.y)));
                CGPoint::new(rx, ry)
            });
            daemon.set_focus(&s.peer_name, false);
            cap.go_local(Some(point));
            info!(epoch = r.epoch, why, "focus back on this Mac");
            write_msg(&mut s.tx, &Msg::Leave { epoch: r.epoch }).await?;
        }
        Ok(())
    }

    async fn session(
        cap: &Arc<Capture>,
        events: &mut mpsc::UnboundedReceiver<CapEvent>,
        mut s: Session,
        peer: &Peer,
        routing_rx: &mut watch::Receiver<(Vec<Peer>, Vec<crate::layout::SeamRule>)>,
        epoch: &mut u64,
        (daemon, secure): (&Daemon, &SecureWatch<secure_input::SystemProbe>),
    ) -> Result<()> {
        let mut remote: Option<Remote> = None;
        let mut force_local = daemon.force_local_requests();
        let mut away = cap.away.subscribe();
        let mut beat = tokio::time::interval(HEARTBEAT);
        let mut last_rx = Instant::now();
        loop {
            tokio::select! {
                ev = events.recv() => {
                    let Some(ev) = ev else { bail!("capture stopped") };
                    match ev {
                        CapEvent::Enter(crossing) => {
                            if !cap.is_remote() {
                                continue; // stale: the tap was reset since it queued this
                            }
                            if crossing.peer != s.peer_name {
                                cap.go_local(None);
                                continue;
                            }
                            if cap.away.is_away() {
                                // The Mac locked or slept just as the edge was hit.
                                cap.go_local(None);
                                continue;
                            }
                            // Read it now rather than wait for the poll.
                            if secure.check(&cap.away, |h| daemon.set_secure_input(h)) {
                                cap.away.note_refused();
                                cap.go_local(None);
                                continue;
                            }
                            let layout = s.layout.borrow().clone();
                            let Some((x, y)) = entry_point(&crossing, &layout) else {
                                warn!(
                                    peer = %s.name,
                                    target = ?crossing.target_monitor,
                                    "seam target monitor is disconnected; keeping focus local"
                                );
                                cap.go_local(None);
                                continue;
                            };
                            *epoch += 1;
                            cap.park();
                            remote = Some(Remote {
                                epoch: *epoch,
                                x,
                                y,
                                acked: false,
                                since: Instant::now(),
                                entry: crossing,
                                seq: 0,
                            });
                            write_msg(&mut s.tx, &Msg::Enter { epoch: *epoch, x, y }).await?;
                            info!(epoch = *epoch, peer = %s.name, "focus moving to peer");
                        }
                        CapEvent::Motion { dx, dy } => {
                            let Some(r) = remote.as_mut() else { continue };
                            // Borrow the current snapshots for this event only. Release
                            // both watches and the display lock before awaiting a leave.
                            let back = cap.with_displays(|displays| {
                                let routing = routing_rx.borrow();
                                detect_return(
                                    &s.peer_name,
                                    &s.layout.borrow(),
                                    displays,
                                    &routing.0,
                                    &routing.1,
                                    &r.entry,
                                    (r.x, r.y),
                                    (dx, dy),
                                )
                            });
                            if let Some((ret_x, ret_y)) = back {
                                leave(cap, &mut s, &mut remote, Some(CGPoint::new(ret_x, ret_y)), "return edge", daemon).await?;
                                continue;
                            }
                            r.x = (r.x + dx).clamp(0.0, s.width - 1.0);
                            r.y = (r.y + dy).clamp(0.0, s.height - 1.0);
                            r.seq += 1;
                            s.motion(&Motion { epoch: r.epoch, seq: r.seq, x: r.x, y: r.y });
                        }
                        CapEvent::Button { code, down } => {
                            if let Some(r) = &remote {
                                let (x, y) = (r.x, r.y);
                                write_msg(&mut s.tx, &Msg::Button { code, down, x, y }).await?;
                            }
                        }
                        CapEvent::Key { code, down } => {
                            if remote.is_some() { write_msg(&mut s.tx, &Msg::Key { code, down }).await?; }
                        }
                        CapEvent::Scroll { dx, dy, discrete_x, discrete_y } => {
                            if remote.is_some() { write_msg(&mut s.tx, &Msg::Scroll { dx, dy, discrete_x, discrete_y }).await?; }
                        }
                        CapEvent::ScrollStop => {
                            if remote.is_some() { write_msg(&mut s.tx, &Msg::ScrollStop).await?; }
                        }
                        CapEvent::ForceLocal => leave(cap, &mut s, &mut remote, None, "hotkey", daemon).await?,
                    }
                }
                r = routing_rx.changed() => {
                    if r.is_ok() {
                        let (peers, seams) = routing_rx.borrow_and_update().clone();
                        cap.set_routing(peers, seams);
                        if dial_target_changed(daemon, peer) {
                            leave(cap, &mut s, &mut remote, None, "dial target changed", daemon).await?;
                            s.conn.close(0u32.into(), b"dial target changed");
                            return Ok(());
                        }
                    }
                }
                r = s.layout.changed() => {
                    if r.is_ok() {
                        let layout = s.layout.borrow_and_update().clone();
                        (s.width, s.height) = screen_dims(layout.width, layout.height);
                        cap.set_ready_peer(Some((s.peer_name.clone(), layout.clone())));
                        daemon.set_peer_monitors(&peer.fingerprint, layout);
                    }
                }
                _ = force_local.changed() => leave(cap, &mut s, &mut remote, None, "control API", daemon).await?,
                // Fires when a lock, sleep or similar starts, even if it has
                // already ended again by the time this loop runs.
                _ = away.changed() => {
                    let why = cap.away.last_started().map_or("Mac away", Reason::label);
                    leave(cap, &mut s, &mut remote, None, why, daemon).await?
                }
                m = s.incoming.recv() => { last_rx = Instant::now(); match m {
                    Some(Msg::Ack { epoch: e }) => {
                        if let Some(r) = remote.as_mut().filter(|r| r.epoch == e) {
                            r.acked = true;
                            // Same meaning as on the receiver: focus is there once it accepted.
                            daemon.set_focus(&s.peer_name, true);
                            info!(epoch = e, latency_ms = r.since.elapsed().as_secs_f64() * 1000.0, "peer accepted focus");
                        }
                    }
                    Some(Msg::Screen { width, height }) => {
                        s.apply_legacy_screen(width, height);
                        let layout = s.layout.borrow().clone();
                        cap.set_ready_peer(Some((s.peer_name.clone(), layout.clone())));
                        daemon.set_peer_monitors(&peer.fingerprint, layout);
                    }
                    Some(Msg::Heartbeat) => {}
                    Some(Msg::TakeBack { epoch: e }) => {
                        if remote.as_ref().is_some_and(|r| r.epoch == e) {
                            leave(cap, &mut s, &mut remote, None, "peer asked for focus back", daemon).await?;
                        }
                    }
                    Some(other) => warn!(?other, "unexpected message"),
                    None => bail!("control stream closed"),
                }},
                _ = beat.tick() => {
                    cap.checkin();
                    if remote.is_some() && !cap.is_remote() {
                        // The watchdog gave input back while this loop was stuck.
                        leave(cap, &mut s, &mut remote, None, "watchdog restored input", daemon).await?;
                    }
                    let silent = last_rx.elapsed() > PEER_SILENT;
                    // A silent peer cannot take focus, so the edge stays usable.
                    cap.peer_ready.store(!silent, Ordering::SeqCst);
                    if remote.is_some() && silent {
                        leave(cap, &mut s, &mut remote, None, "peer went silent", daemon).await?;
                    }
                    if let Some(r) = &remote
                        && !r.acked
                        && r.since.elapsed() > ACK_TIMEOUT
                    {
                        leave(cap, &mut s, &mut remote, None, "peer did not accept", daemon).await?;
                    }
                    write_msg(&mut s.tx, &Msg::Heartbeat).await?;
                }
                e = s.conn.closed() => {
                    // Leave without the network: just restore the Mac.
                    if remote.take().is_some() { cap.go_local(None); }
                    daemon.set_focus(&s.peer_name, false);
                    bail!("connection closed: {e}");
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_tests {
    use super::mac::{SecureWatch, apply_secure_input};
    use crate::macos::lifecycle::{Away, Reason};
    use crate::secure_input::{Holder, Monitor, Probe};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Fake(VecDeque<Option<Holder>>);
    impl Probe for Fake {
        fn read(&mut self) -> Option<Holder> {
            self.0.pop_front().unwrap_or(None)
        }
    }

    #[test]
    fn secure_input_gives_focus_back_and_blocks_the_edge_until_it_ends() {
        let on = Some(Holder { app: Some("Terminal".into()) });
        let mut mon = Monitor::new(Fake([None, on.clone(), on.clone(), None].into()));
        let away = Away::new();
        let rx = away.subscribe();
        let published = RefCell::new(Vec::new());
        let mut tick = || {
            if let Some(state) = mon.poll() {
                apply_secure_input(&away, state, |h| published.borrow_mut().push(h));
            }
        };
        tick();
        assert!(!away.is_away());
        tick();
        assert!(away.is_away(), "the edge must not cross");
        assert!(away.has(Reason::SecureInput));
        assert_eq!(*rx.borrow(), 1, "the session loop is told once, so it leaves");
        tick();
        assert_eq!(*rx.borrow(), 1);
        tick();
        assert!(!away.is_away());
        assert_eq!(*published.borrow(), vec![on, None]);
    }

    #[test]
    fn the_crossing_check_applies_it_at_once_and_only_once() {
        let on = Some(Holder { app: Some("Terminal".into()) });
        // The poll has not run; the crossing-time check reads the probe.
        let watch = SecureWatch::new(Fake([on.clone(), on.clone(), None].into()));
        let away = Away::new();
        let published = RefCell::new(Vec::new());
        assert!(watch.check(&away, |h| published.borrow_mut().push(h)));
        assert!(away.has(Reason::SecureInput), "set without waiting for the poll");
        assert_eq!(*published.borrow(), vec![on.clone()], "status is published");
        // A second look (the poll, or another refused hit) changes nothing.
        assert!(watch.check(&away, |h| published.borrow_mut().push(h)));
        assert_eq!(published.borrow().len(), 1, "no second publish or log");
        assert!(!watch.check(&away, |h| published.borrow_mut().push(h)));
        assert!(!away.is_away());
    }

    #[test]
    fn the_away_state_names_the_reason_that_started_last() {
        let away = Away::new();
        away.set(Reason::SecureInput, true);
        away.set(Reason::Locked, true);
        assert_eq!(away.last_started(), Some(Reason::Locked));
        let rx = away.subscribe_refused();
        away.note_refused();
        assert_eq!(*rx.borrow(), 1);
    }

    #[test]
    fn secure_input_does_not_clear_a_lock() {
        let away = Away::new();
        away.set(Reason::Locked, true);
        apply_secure_input(&away, Some(Holder::default()), |_| {});
        apply_secure_input(&away, None, |_| {});
        assert!(away.is_away(), "still locked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Features;
    use crate::net::testing::ident;

    #[test]
    fn a_zero_screen_size_cannot_break_the_clamps() {
        let (w, h) = screen_dims(0, 0);
        assert_eq!((w, h), (1.0, 1.0));
        // What the focus code does with each side.
        assert_eq!(5.0f64.clamp(0.0, w - 1.0), 0.0);
        assert_eq!(5.0f64.clamp(0.0, h - 1.0), 0.0);
        assert_eq!(screen_dims(1920, 1080), (1920.0, 1080.0));
    }

    #[tokio::test]
    async fn dialling_checks_that_the_key_is_the_peer_we_meant() {
        // Both b and c are paired, but the config says the address is c's.
        let (a, b, c) = (ident(), ident(), ident());
        let mk = |peers: &[(&str, &net::Identity)]| Config {
            name: "x".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: peers
                .iter()
                .map(|(n, i)| Peer { name: (*n).into(), fingerprint: i.fingerprint(), addr: None, edge: None })
                .collect(),
            seams: vec![],
        };
        let server = net::endpoint(&b, &mk(&[("a", &a)]), true).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(i) = server.accept().await {
                {
                    tokio::spawn(async move {
                        if let Ok(c) = i.await {
                            c.closed().await;
                        }
                    });
                }
            }
        });
        let cfg = mk(&[("b", &b), ("c", &c)]);
        let ep = net::endpoint(&a, &cfg, false).unwrap();
        let wrong = Peer { name: "c".into(), fingerprint: c.fingerprint(), addr: Some(addr), edge: None };
        let err = connect(&ep, &cfg, &wrong, None).await.err().expect("must refuse").to_string();
        assert!(err.contains("does not match"), "{err}");
    }

    #[tokio::test]
    async fn receives_monitor_layout_stream_and_falls_back_for_legacy_sinks() {
        use crate::layout::{Monitor, MonitorLayout, write_layout};
        let (mac, linux) = (ident(), ident());
        let mk = |peers: &[(&str, &net::Identity)]| Config {
            name: "x".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: peers
                .iter()
                .map(|(n, i)| Peer { name: (*n).into(), fingerprint: i.fingerprint(), addr: None, edge: None })
                .collect(),
            seams: vec![],
        };
        let server = net::endpoint(&linux, &mk(&[("mac", &mac)]), true).unwrap();
        let addr = server.local_addr().unwrap();

        let detailed = MonitorLayout {
            width: 3840,
            height: 1080,
            monitors: vec![
                Monitor {
                    id: "HDMI-A-1".into(),
                    name: "Portable 15\"".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: true,
                },
                Monitor {
                    id: "DP-1".into(),
                    name: "Side Display".into(),
                    x: 1920.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: false,
                },
            ],
        };
        let detailed_send = detailed.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let _ = read_msg(&mut rx).await.unwrap();
            write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: "linux-box".into() }).await.unwrap();
            write_msg(&mut tx, &Msg::Screen { width: 3840, height: 1080 }).await.unwrap();
            let mut s = link::open_stream(&conn, stream::MONITORS).await.unwrap();
            write_layout(&mut s, &detailed_send).await.unwrap();
            s.finish().unwrap();
            conn.closed().await;
        });

        let cfg = mk(&[("linux-box", &linux)]);
        let ep = net::endpoint(&mac, &cfg, false).unwrap();
        let peer = Peer { name: "linux-box".into(), fingerprint: linux.fingerprint(), addr: Some(addr), edge: None };
        let mut sess = connect(&ep, &cfg, &peer, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), sess.layout.wait_for(|l| l.monitors.len() == 2))
            .await
            .expect("detailed layout arrived")
            .unwrap();
        assert_eq!(*sess.layout.borrow(), detailed);
        sess.conn.close(0u32.into(), b"done");
    }
}
