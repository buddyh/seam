//! Sink role: while the Mac wants speakers, a null sink named "Seam: Mac
//! speakers" is the default, and its monitor is captured with `parec` and sent
//! to the Mac. `sysaudio` does the audio server changes; this file decides
//! when they apply and runs the capture.
//!
//! Routing is on only while all of these hold:
//!
//! - `features.speakers` is on here, and
//! - the Mac said it wants the speakers (`dgram::SPEAKERS_WANT`, sent on every
//!   change and every second) within the last 3 seconds. No word means off, so
//!   a Mac that switched the feature off, or went quiet, never leaves this
//!   machine's audio going nowhere.
//!
//! Restores happen when routing turns off, the connection ends, the process
//! gets SIGTERM/SIGINT/SIGHUP (`crate::shutdown`), and at the next start after
//! a crash. If the user changes the default sink by hand we do not fight it
//! (see `sysaudio::restore`).

use std::sync::Mutex;
use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use bytes::Bytes;
use tokio::io::AsyncReadExt;
use tokio::sync::{MutexGuard, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::sysaudio::{self, Lock, State};
use super::{CHUNK_BYTES, encode};
use crate::config;
use crate::features::Ctx;
use crate::link::send_datagram;
use crate::mic::route::{Pactl, Pulse};
use crate::proto::dgram;

/// How long a "want" from the Mac stays valid.
const WANT_FRESH: Duration = Duration::from_secs(3);
/// After a failed setup, how long before the next try.
const RETRY: Duration = Duration::from_secs(5);
/// How long to wait for an earlier session to let go of the sink.
const GATE_WAIT: Duration = Duration::from_secs(5);

/// One session at a time owns the sink. A new connection waits here until the
/// old one has finished restoring, so the old restore never touches the new
/// sink.
static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a live session restores, for the signal hook.
static LIVE: Mutex<Option<(std::path::PathBuf, State)>> = Mutex::new(None);

/// Chunk counter, kept across sessions so the Mac never sees it go backwards.
static SEQ: AtomicU32 = AtomicU32::new(0);

/// Startup recovery. Call once before any connection.
pub fn recover_stale() {
    if let Ok(dir) = config::dir() {
        sysaudio::recover_stale(&mut Pactl, &dir, &own_sink());
    }
}

/// This instance's sink name, from its listen port.
fn own_sink() -> String {
    let port = config::Config::load().map_or(config::DEFAULT_PORT, |c| c.listen.port());
    sysaudio::sink_name(port)
}

/// Whether audio should be routed now.
fn routing_wanted(feature: bool, want: Option<(Instant, bool)>, now: Instant) -> bool {
    feature && want.is_some_and(|(at, on)| on && now.saturating_duration_since(at) < WANT_FRESH)
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

/// A routed session. Dropping it restores the audio server.
struct Active {
    dir: std::path::PathBuf,
    state: State,
    capture: JoinHandle<()>,
    /// Keeps Lan Mic streams off the Seam sink for the whole session.
    guard: JoinHandle<()>,
    restored: bool,
    held: Option<Held>,
}

/// Ownership of the sink: the in-process gate and the cross-process lock.
/// They are released only after the restore has finished.
struct Held {
    _lock: Lock,
    _gate: MutexGuard<'static, ()>,
}

/// A finished setup on its way to `Active::start`.
struct Setup {
    dir: std::path::PathBuf,
    state: State,
    held: Held,
}

/// Takes the gate and the lock and sets the sink up, in a task of its own. If
/// the caller goes away first (the connection dropped and the run task was
/// aborted), that task still finishes and then restores, so nothing is left
/// behind and the gate and lock are released only afterwards.
async fn setup_session<P: Pulse + Clone + Send + 'static>(
    gate: &'static tokio::sync::Mutex<()>,
    dir: std::path::PathBuf,
    sink: String,
    pulse: P,
) -> Result<Setup> {
    let gate = tokio::time::timeout(GATE_WAIT, gate.lock()).await.context("an earlier session still holds the sink")?;
    let (tx, rx) = oneshot::channel::<Result<Setup>>();
    tokio::spawn(async move {
        let d = dir.clone();
        let mut p = pulse.clone();
        let made = tokio::task::spawn_blocking(move || -> Result<(Lock, State)> {
            let lock = sysaudio::try_lock(&d)?.context("another seam instance owns the speakers sink")?;
            let state = sysaudio::claim(&mut p, &d, &sink)?;
            Ok((lock, state))
        })
        .await;
        let res = match made {
            Ok(Ok((lock, state))) => Ok(Setup { dir: dir.clone(), state, held: Held { _lock: lock, _gate: gate } }),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow::anyhow!("setup task failed: {e}")),
        };
        if let Err(Ok(orphan)) = tx.send(res) {
            // Nobody is waiting any more: undo it, then let go.
            let mut p = pulse;
            let _ = tokio::task::spawn_blocking(move || {
                finish_with(&mut p, &orphan.dir, &orphan.state);
                drop(orphan.held);
            })
            .await;
        }
    });
    rx.await.context("setup was dropped")?
}

impl Active {
    async fn start(conn: quinn::Connection) -> Result<Self> {
        let Setup { dir, state, held } = setup_session(&GATE, config::dir()?, own_sink(), Pactl).await?;
        *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some((dir.clone(), state.clone()));
        install_signal_restore();
        info!(sink = %state.sink, prev = ?state.prev_default, moved = state.moved.len(), "speakers: Seam sink is now the default");
        let capture = tokio::spawn(capture_and_send(conn, state.sink.clone()));
        let guard = tokio::spawn(guard_loop(state.clone()));
        Ok(Self { dir, state, capture, guard, restored: false, held: Some(held) })
    }

    /// Restores without blocking the async workers. The gate and the lock move
    /// into the blocking job, so an abort while this awaits cannot release
    /// them before the restore is done.
    async fn close(self) {
        self.close_with(Pactl).await;
    }

    async fn close_with<P: Pulse + Send + 'static>(mut self, mut pulse: P) {
        self.capture.abort();
        self.guard.abort();
        self.restored = true;
        let held = self.held.take();
        let (dir, state) = (self.dir.clone(), self.state.clone());
        let _ = tokio::task::spawn_blocking(move || {
            finish_with(&mut pulse, &dir, &state);
            drop(held);
        })
        .await;
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.capture.abort();
        self.guard.abort();
        if !self.restored {
            finish_with(&mut Pactl, &self.dir, &self.state);
        }
        // `held` is released after the restore, when the fields drop.
    }
}

fn finish_with(p: &mut impl Pulse, dir: &std::path::Path, state: &State) {
    sysaudio::restore(p, dir, state, None);
    *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    info!(prev = ?state.prev_default, "speakers: previous default sink restored");
}

/// How often the guard looks for streams that landed on our sink or monitor.
const GUARD_EVERY: Duration = Duration::from_secs(1);

/// Runs `sysaudio::guard_tick` until aborted.
async fn guard_loop(state: State) {
    let mut tick = tokio::time::interval(GUARD_EVERY);
    loop {
        tick.tick().await;
        let st = state.clone();
        let moved = tokio::task::spawn_blocking(move || sysaudio::guard_tick(&mut Pactl, &st)).await;
        if let Ok(n) = moved
            && n > 0
        {
            info!(streams = n, "speakers: moved streams back off the Seam sink and monitor");
        }
    }
}

/// Registers the restore with the shared shutdown hook, once.
fn install_signal_restore() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        crate::shutdown::on_signal(|| {
            let live = LIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((dir, st)) = live {
                sysaudio::restore(&mut Pactl, &dir, &st, None);
            }
        });
    });
}

/// Follows the Mac's want and `features.speakers` for the life of the
/// connection.
pub async fn run(ctx: Ctx, mut want_rx: mpsc::Receiver<Bytes>) {
    let mut features = ctx.env.features.clone();
    let mut want: Option<(Instant, bool)> = None;
    let mut active: Option<Active> = None;
    let mut retry_at = Instant::now();
    let mut idle_logged = false;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        // Read the toggle fresh each pass, so a change is never missed.
        let on = routing_wanted(features.borrow_and_update().speakers, want, Instant::now());
        if on && active.is_none() && Instant::now() >= retry_at {
            match Active::start(ctx.conn.clone()).await {
                Ok(a) => {
                    idle_logged = false;
                    active = Some(a);
                }
                Err(e) if e.downcast_ref::<sysaudio::NoRealOutput>().is_some() => {
                    // Not an error: nothing here to take over. Say so once.
                    if !idle_logged {
                        info!("speakers: {e:#}; staying idle and checking again every {}s", RETRY.as_secs());
                        idle_logged = true;
                    }
                    retry_at = Instant::now() + RETRY;
                }
                Err(e) => {
                    warn!("speakers: cannot set up the sink, retrying in {}s: {e:#}", RETRY.as_secs());
                    retry_at = Instant::now() + RETRY;
                }
            }
        } else if !on && let Some(a) = active.take() {
            info!("speakers: routing off");
            a.close().await;
        }
        tokio::select! {
            r = features.changed() => if r.is_err() { break },
            b = want_rx.recv() => match b {
                Some(b) => want = super::parse_want(&b).map(|on| (Instant::now(), on)),
                None => break,
            },
            _ = tick.tick() => {}
        }
        if ctx.conn.close_reason().is_some() {
            break;
        }
    }
    if let Some(a) = active.take() {
        a.close().await;
    }
}

/// Reads the monitor of the null sink and sends it until aborted. A dying
/// `parec` is restarted. Nothing here is cancelled mid-read: the report is
/// printed between chunks, not raced against them.
async fn capture_and_send(conn: quinn::Connection, sink: String) {
    // `SEAM_AUDIO_PROBE=1` logs the capture time of each click, for latency tests.
    let probe = std::env::var_os("SEAM_AUDIO_PROBE").is_some();
    let mut quiet_chunks = u32::MAX;
    let (mut sent, mut errs) = (0u64, 0u64);
    // Longest wait between two reads of the monitor since the last report.
    let (mut last_read, mut max_gap) = (Instant::now(), Duration::ZERO);
    let mut last_report = Instant::now();
    loop {
        let mut cmd = tokio::process::Command::new("parec");
        cmd.args([
            "-d",
            &format!("{sink}.monitor"),
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=5",
            "--client-name=seam-speakers",
            "--raw",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        // SAFETY: only async-signal-safe `prctl` runs between fork and exec.
        // The child dies with us, even on SIGKILL, so no capture lingers.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!("speakers: cannot start parec: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let Some(mut out) = child.stdout.take() else { return };
        let mut buf = [0u8; CHUNK_BYTES];
        loop {
            if out.read_exact(&mut buf).await.is_err() {
                warn!("speakers: parec stopped; restarting");
                break;
            }
            let t = now_us();
            let tick = Instant::now();
            max_gap = max_gap.max(tick - last_read);
            last_read = tick;
            if probe {
                let loud = buf.chunks_exact(2).any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 6000);
                if loud && quiet_chunks > 100 {
                    info!("speakers-probe click capture_us={t}");
                }
                quiet_chunks = if loud { 0 } else { quiet_chunks.saturating_add(1) };
            }
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            match send_datagram(&conn, dgram::SPEAKERS, &encode(seq, t, &buf)) {
                Ok(()) => sent += 1,
                Err(e) => {
                    errs += 1;
                    if conn.close_reason().is_some() {
                        return;
                    }
                    tracing::debug!("speakers: send failed: {e}");
                }
            }
            if last_report.elapsed() >= Duration::from_secs(10) {
                info!(sent, errs, max_gap_ms = max_gap.as_millis() as u64, "speakers: sending");
                max_gap = Duration::ZERO;
                last_report = Instant::now();
            }
        }
        let _ = child.kill().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speakers::sysaudio::tests::Fake;

    /// A fake whose `op` call takes a while, so a test can abort mid-way.
    #[derive(Clone)]
    struct Slow {
        inner: Fake,
        op: &'static str,
    }

    impl Pulse for Slow {
        fn call(&mut self, args: &[&str]) -> Result<String> {
            if args.first() == Some(&self.op) {
                std::thread::sleep(Duration::from_millis(150));
            }
            self.inner.call(args)
        }
    }

    fn leaked_gate() -> &'static tokio::sync::Mutex<()> {
        Box::leak(Box::new(tokio::sync::Mutex::new(())))
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("seam-speakers-linux-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn gate_free(gate: &'static tokio::sync::Mutex<()>) {
        for _ in 0..100 {
            if gate.try_lock().is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the gate was never released");
    }

    #[test]
    fn routing_needs_the_feature_and_a_fresh_want() {
        let t0 = Instant::now();
        let later = |s: u64| t0 + Duration::from_secs(s);
        // Never heard from the Mac: off.
        assert!(!routing_wanted(true, None, t0));
        // Fresh want, feature on: on.
        assert!(routing_wanted(true, Some((t0, true)), later(2)));
        // The Mac went quiet: off after 3 s.
        assert!(!routing_wanted(true, Some((t0, true)), later(3)));
        // The Mac said off.
        assert!(!routing_wanted(true, Some((t0, false)), later(1)));
        // Feature off here wins over a fresh want.
        assert!(!routing_wanted(false, Some((t0, true)), later(1)));
    }

    #[tokio::test]
    async fn an_abort_during_setup_still_restores_before_letting_go() {
        let (gate, dir, fake) = (leaked_gate(), temp_dir("abort-setup"), Fake::new());
        let pulse = Slow { inner: fake.clone(), op: "load-module" };
        let h = tokio::spawn(async move {
            let _ = setup_session(gate, dir.clone(), sysaudio::SINK.into(), pulse).await;
        });
        // The blocking setup is inside `load-module`; the connection drops.
        tokio::time::sleep(Duration::from_millis(40)).await;
        h.abort();
        let _ = h.await;
        gate_free(gate).await;
        // The gate is free only after the orphaned setup was undone.
        let mut f = fake.clone();
        assert_eq!(f.call(&["get-default-sink"]).unwrap(), "hdmi");
        assert!(!f.call(&["list", "short", "sinks"]).unwrap().contains(sysaudio::SINK));
        assert!(f.call(&["list", "short", "modules"]).unwrap().is_empty());
        assert!(sysaudio::read_state(&temp_dir_path("abort-setup")).unwrap().is_none());
    }

    fn temp_dir_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("seam-speakers-linux-{name}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn an_abort_during_close_keeps_the_gate_until_restored() {
        let (gate, dir, fake) = (leaked_gate(), temp_dir("abort-close"), Fake::new());
        let Setup { dir, state, held } = setup_session(gate, dir, sysaudio::SINK.into(), fake.clone()).await.unwrap();
        let active = Active {
            dir,
            state,
            capture: tokio::spawn(async {}),
            guard: tokio::spawn(async {}),
            restored: false,
            held: Some(held),
        };
        let slow = Slow { inner: fake.clone(), op: "unload-module" };
        let h = tokio::spawn(active.close_with(slow));
        tokio::time::sleep(Duration::from_millis(40)).await;
        h.abort();
        let _ = h.await;
        // The restore is still running: a new session must not start yet.
        assert!(gate.try_lock().is_err(), "gate released while the restore still runs");
        gate_free(gate).await;
        let mut f = fake.clone();
        assert_eq!(f.call(&["get-default-sink"]).unwrap(), "hdmi");
        assert!(f.call(&["list", "short", "modules"]).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_session_cleans_up_after_one_that_died() {
        let (gate, dir, fake) = (leaked_gate(), temp_dir("after-crash"), Fake::new());
        // Simulate a crash: sink loaded, state written, nobody restored.
        sysaudio::enable(&mut fake.clone(), &dir, sysaudio::SINK).unwrap();
        let Setup { state, held, .. } = setup_session(gate, dir, sysaudio::SINK.into(), fake.clone()).await.unwrap();
        let mut f = fake.clone();
        assert_eq!(state.prev_default.as_deref(), Some("hdmi"));
        assert_eq!(f.call(&["list", "short", "modules"]).unwrap().lines().count(), 1);
        drop(held);
    }
}
