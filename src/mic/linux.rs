//! The receiving side of the mic channel: datagrams in, PCM into the virtual
//! source's null sink through `pacat`, routing by `engine`.

use std::process::Stdio;
use std::sync::Once;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::engine::Engine;
use super::route::{self, Pactl, Route};
use crate::features::Ctx;

/// `pactl` calls block for a few milliseconds. Hand the worker's other tasks
/// off first, so a slow audio server never stalls the connection's reader.
fn blocking<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Wait this long before restarting a failed `pacat`.
const PLAYER_RETRY: Duration = Duration::from_secs(2);

/// `SEAM_MIC_NO_DEFAULT=1` keeps the default input and streams untouched.
fn switch_default() -> bool {
    !std::env::var("SEAM_MIC_NO_DEFAULT").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Undoes a route a crashed run left behind. Called once when the daemon
/// starts, whether or not the feature is on, so a stale default never waits
/// for a connection.
pub fn startup() {
    if !switch_default() {
        return;
    }
    if let Err(e) = Route::new(Pactl, crate::config::dir().ok(), true).recover() {
        warn!("mic: recovering a saved route failed: {e:#}");
    }
}

/// `pacat` into the transport sink. Dropping this kills it.
struct Player {
    _child: Child,
    stdin: ChildStdin,
}

impl Player {
    fn spawn() -> anyhow::Result<Self> {
        let mut child = Command::new("pacat")
            .args([
                "--playback",
                &format!("--device={}", route::SINK),
                "--rate=48000",
                "--channels=1",
                "--format=s16le",
                "--latency-msec=40",
                "--process-time-msec=10",
                "--client-name=SeamMic",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("pacat has no stdin"))?;
        Ok(Self { _child: child, stdin })
    }

    async fn write(&mut self, pcm: &[u8]) -> bool {
        matches!(tokio::time::timeout(Duration::from_millis(200), self.stdin.write_all(pcm)).await, Ok(Ok(())))
    }
}

/// Once per process: on a termination signal put the default input back from
/// the state file. The shared shutdown hook runs it and then exits. Dropping
/// the route is not enough there, because a signal ends the process without
/// unwinding.
fn restore_on_signal(dir: Option<std::path::PathBuf>) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        crate::shutdown::on_signal(move || {
            if let Err(e) = Route::new(Pactl, dir.clone(), true).recover() {
                warn!("mic: restoring on shutdown failed: {e:#}");
            }
        });
    });
}

pub async fn run(ctx: Ctx, mut rx: mpsc::Receiver<Bytes>) {
    let dir = crate::config::dir().ok();
    let switch = switch_default();
    let mut features = ctx.env.features.clone();
    let mut engine = Engine::new(Route::new(Pactl, dir.clone(), switch));
    let mut player: Option<Player> = None;
    let mut player_retry = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    let mut enabled = false;
    let mut recovered = false;
    let mut features_open = true;
    let mut last_log = Instant::now();

    loop {
        let want = features.borrow().mic;
        if want != enabled {
            if want {
                if !recovered {
                    recovered = true;
                    if switch {
                        restore_on_signal(dir.clone());
                    }
                }
                match blocking(|| route::ensure_devices(&mut Pactl)) {
                    Ok(()) => info!(peer = %ctx.peer, switch, "mic: on, virtual source {}", route::SOURCE),
                    Err(e) => warn!("mic: creating the virtual source failed: {e:#}"),
                }
            }
            enabled = want;
            blocking(|| {
                engine.set_enabled(enabled);
                // The Mac decides when to send (`[audio] mic_mode`); any PCM
                // that arrives while the feature is on is routed.
                engine.set_remote(true);
            });
        }
        tokio::select! {
            b = rx.recv() => match b {
                Some(b) => blocking(|| engine.on_datagram(Instant::now(), &b)),
                None => return,
            },
            _ = tick.tick() => {
                if let Some(pcm) = blocking(|| engine.on_tick(Instant::now())) {
                    // After a failure wait before respawning, so a missing or
                    // crashing pacat costs one log line per pause, not per frame.
                    if player.is_none() && Instant::now() >= player_retry {
                        match Player::spawn() {
                            Ok(p) => player = Some(p),
                            Err(e) => {
                                warn!("mic: starting pacat failed: {e:#}");
                                player_retry = Instant::now() + PLAYER_RETRY;
                            }
                        }
                    }
                    if let Some(p) = &mut player && !p.write(&pcm).await {
                        warn!("mic: pacat stopped; retrying in {PLAYER_RETRY:?}");
                        player = None;
                        player_retry = Instant::now() + PLAYER_RETRY;
                    }
                }
                if !engine.live() && player.is_some() {
                    player = None;
                }
                if engine.live() && last_log.elapsed() >= Duration::from_secs(5) {
                    last_log = Instant::now();
                    let (dropped, concealed) = engine.stats();
                    debug!(dropped, concealed, "mic: playing");
                }
            }
            r = features.changed(), if features_open => features_open = r.is_ok(),
        }
    }
}
