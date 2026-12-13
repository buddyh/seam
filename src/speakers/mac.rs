//! Source role: receive the Linux box's audio, run it through the jitter buffer
//! and play it on the default output device.
//!
//! `SEAM_AUDIO_OUT` overrides the device by (case-insensitive) name substring,
//! for example `SEAM_AUDIO_OUT="BlackHole 2ch"` in tests. Without it the
//! current system default output is used, and the stream is rebuilt within a
//! second when the default changes (headphones plugged in, speakers switched).
//!
//! cpal streams are not `Send` on macOS, so one OS thread owns the stream.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::jitter::{Jitter, RATE, Verdict, pair};
use super::parse;
use crate::audio::{Follow, Report};
use crate::features::Ctx;
use crate::link::send_datagram;
use crate::proto::dgram;

const REPORT_EVERY: Duration = Duration::from_secs(5);
/// How often the audio thread checks that the right device is in use.
const WATCH_EVERY: Duration = Duration::from_millis(500);

struct Shared {
    jitter: Mutex<Jitter>,
    /// Output latency the device reports, microseconds.
    out_latency_us: AtomicU64,
    /// Set by the stream's error callback; forces a rebuild.
    broken: AtomicBool,
    /// Callbacks that found the buffer locked and played silence instead.
    contended: AtomicU64,
    device: Mutex<String>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

/// Stops the audio thread when the channel task ends.
struct ThreadGuard(Arc<AtomicBool>);

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

/// Asks macOS to schedule the calling thread as user-interactive work. On a
/// loaded Mac (builds, backups) a background-priority process can wake 50 ms
/// late, which starves the jitter buffer.
pub fn boost_current_thread() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: plain libpthread call on the current thread; arguments are valid.
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn run(ctx: Ctx, mut rx: mpsc::Receiver<Bytes>, mut remote: watch::Receiver<bool>) {
    let mut features = ctx.env.features.clone();
    let mut audio = ctx.env.audio.settings.clone();
    let report = Report::speakers(ctx.env.audio.routed.clone());
    let clock = std::time::Instant::now();
    let mut follow = Follow::default();
    let (mut meter, jitter) = pair();
    let shared = Arc::new(Shared {
        jitter: Mutex::new(jitter),
        out_latency_us: AtomicU64::new(0),
        broken: AtomicBool::new(false),
        contended: AtomicU64::new(0),
        device: Mutex::new(String::new()),
    });
    let stop = Arc::new(AtomicBool::new(false));
    // How late the runtime wakes a 5 ms timer, worst case since the last
    // report. Tells a stalled Mac process apart from a stalled network.
    let lag_us = Arc::new(AtomicU64::new(0));
    let lag_task = {
        let lag_us = lag_us.clone();
        let mut routed = ctx.env.audio.routed.subscribe();
        tokio::spawn(async move {
            // A diagnostic for active playback must not wake an idle Mac.
            while routed.wait_for(|r| r.speakers).await.is_ok() {
                let t = tokio::time::Instant::now();
                tokio::time::sleep(Duration::from_millis(5)).await;
                let late = t.elapsed().saturating_sub(Duration::from_millis(5));
                lag_us.fetch_max(late.as_micros() as u64, Ordering::Relaxed);
            }
        })
    };
    let _lag_guard = AbortOnDrop(lag_task);
    // Whether this channel is routed: the Linux box is asked to send audio and
    // it plays here. `[audio] speakers_mode` decides (manual: the switch;
    // auto: it follows focus).
    let (feat_now, audio_now, remote_now, calls) =
        (features.clone(), audio.clone(), remote.clone(), ctx.env.calls.clone());
    let evaluate = |follow: &mut Follow| {
        let mode = audio_now.borrow().speakers_mode;
        let held = crate::audio::call_held(&audio_now.borrow(), &calls);
        follow.update(clock.elapsed(), mode, feat_now.borrow().speakers, *remote_now.borrow(), held).routed
    };
    let play = Arc::new(AtomicBool::new(evaluate(&mut follow)));
    report.set(play.load(Ordering::Relaxed));
    info!(
        on = play.load(Ordering::Relaxed),
        mode = ?audio.borrow().speakers_mode,
        "speakers: asking the sender {}",
        if play.load(Ordering::Relaxed) { "to send" } else { "to stop" }
    );
    let _guard = ThreadGuard(stop.clone());
    {
        let (shared, stop, play) = (shared.clone(), stop.clone(), play.clone());
        std::thread::spawn(move || audio_thread(&shared, &stop, &play));
    }

    let mut tick = tokio::time::interval(REPORT_EVERY);
    let mut policy = tokio::time::interval(Duration::from_millis(50));
    policy.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The Linux box routes its audio here only while it hears this every second.
    let mut want_tick = tokio::time::interval(Duration::from_secs(1));
    let mut last = super::jitter::Stats::default();
    let mut received = 0u64;
    let mut bad = 0u64;
    // Longest wait between two datagrams since the last report.
    let (mut last_rx, mut max_gap) = (tokio::time::Instant::now(), Duration::ZERO);
    loop {
        let auto = feat_now.borrow().speakers && audio_now.borrow().speakers_mode == crate::config::Mode::Auto;
        tokio::select! {
            b = rx.recv() => {
                let Some(b) = b else { return };
                if !play.load(Ordering::Relaxed) {
                    continue;
                }
                let Some((seq, ts, pcm)) = parse(&b) else {
                    bad += 1;
                    continue;
                };
                let frames: Vec<[f32; 2]> = pcm
                    .chunks_exact(4)
                    .map(|f| {
                        [
                            f32::from(i16::from_le_bytes([f[0], f[1]])) / 32768.0,
                            f32::from(i16::from_le_bytes([f[2], f[3]])) / 32768.0,
                        ]
                    })
                    .collect();
                received += 1;
                let at = tokio::time::Instant::now();
                max_gap = max_gap.max(at - last_rx);
                last_rx = at;
                let verdict = meter.observe((now_us() as i64).saturating_sub(ts as i64));
                let mut j = lock(&shared.jitter);
                match verdict {
                    Verdict::Keep => j.push(seq, &frames, ts),
                    Verdict::Stale => j.drop_stale(seq, frames.len()),
                }
            }
            r = features.changed() => if r.is_err() { return },
            r = audio.changed() => if r.is_err() { return },
            r = remote.changed() => if r.is_err() { return },
            // Settings and focus changes wake us directly. Only auto mode
            // needs the timer to advance settle, hold and call state.
            _ = policy.tick(), if auto => {}
            _ = want_tick.tick() => {
                let on = play.load(Ordering::Relaxed);
                let _ = send_datagram(&ctx.conn, dgram::SPEAKERS_WANT, &[u8::from(on)]);
            }
            _ = tick.tick() => {
                if !play.load(Ordering::Relaxed) || received == 0 {
                    continue;
                }
                let (stats, fill, target, adj, cap, jit) = {
                    let j = lock(&shared.jitter);
                    (j.stats, j.fill_frames(), j.target_frames(), j.rate_adjust(), j.last_capture_us, j.jitter_frames())
                };
                let ms = |frames: usize| frames as f64 * 1000.0 / f64::from(RATE);
                let out_ms = shared.out_latency_us.load(Ordering::Relaxed) as f64 / 1000.0;
                // Age of the newest chunk on arrival, from the two wall clocks
                // (both machines are NTP synced), plus the time it waits in the
                // buffer and in the device. Includes the Linux box's 5 ms capture.
                let transit_ms = (now_us() as f64 - cap as f64) / 1000.0;
                let e2e = transit_ms + ms(fill) + out_ms;
                info!(
                    "speakers: dev=\"{}\" fill={:.1}ms target={:.1}ms jitter={:.1}ms underruns={}(+{}) overruns={}(+{}) \
                     lost={} late={} reord={} stale={} dropped={}fr transit={:.1}ms out={:.1}ms e2e~{:.1}ms rtt={:.1}ms max_gap={}ms lag={}ms silent_cb={} adj={:+.4}% bad={}",
                    lock(&shared.device),
                    ms(fill),
                    ms(target),
                    ms(jit),
                    stats.underruns,
                    stats.underruns - last.underruns,
                    stats.overruns,
                    stats.overruns - last.overruns,
                    stats.lost_chunks,
                    stats.late_chunks,
                    stats.reordered_chunks,
                    stats.stale_chunks,
                    stats.dropped_frames,
                    transit_ms,
                    out_ms,
                    e2e,
                    ctx.conn.rtt().as_secs_f64() * 1000.0,
                    max_gap.as_millis(),
                    lag_us.swap(0, Ordering::Relaxed) / 1000,
                    shared.contended.load(Ordering::Relaxed),
                    adj * 100.0,
                    bad,
                );
                last = stats;
                max_gap = Duration::ZERO;
            }
        }
        let on = evaluate(&mut follow);
        report.set(on);
        if play.swap(on, Ordering::Relaxed) != on {
            lock(&shared.jitter).reset();
            meter.reset();
            info!(on, mode = ?audio.borrow().speakers_mode, "speakers: playback switched, asking the sender {}", if on { "to send" } else { "to stop" });
            let _ = send_datagram(&ctx.conn, dgram::SPEAKERS_WANT, &[u8::from(on)]);
        }
    }
}

/// Picks the output device: the `SEAM_AUDIO_OUT` match, else the default.
fn pick_device(host: &cpal::Host) -> Option<cpal::Device> {
    if let Some(want) = std::env::var("SEAM_AUDIO_OUT").ok().filter(|s| !s.is_empty()) {
        let want = want.to_lowercase();
        return host
            .output_devices()
            .ok()?
            .find(|d| d.description().is_ok_and(|n| n.name().to_lowercase().contains(&want)));
    }
    host.default_output_device()
}

fn device_name(d: &cpal::Device) -> String {
    d.description().map(|n| n.name().to_string()).unwrap_or_else(|_| "?".into())
}

fn audio_thread(shared: &Arc<Shared>, stop: &AtomicBool, play: &AtomicBool) {
    let host = cpal::default_host();
    let mut current: Option<(String, cpal::Stream)> = None;
    let mut warned = String::new();
    while !stop.load(Ordering::Relaxed) {
        let want = if play.load(Ordering::Relaxed) { pick_device(&host) } else { None };
        let want_name = want.as_ref().map(device_name);
        if want.is_none() && play.load(Ordering::Relaxed) && warned != "none" {
            match std::env::var("SEAM_AUDIO_OUT") {
                Ok(n) if !n.is_empty() => warn!("speakers: no output device matches SEAM_AUDIO_OUT={n:?}"),
                _ => warn!("speakers: no default output device"),
            }
            warned = "none".into();
        }
        let broken = shared.broken.swap(false, Ordering::Relaxed);
        if broken || current.as_ref().map(|(n, _)| n) != want_name.as_ref() {
            current = None;
            if let Some(dev) = want {
                match build(&dev, shared) {
                    Ok(stream) => {
                        let name = device_name(&dev);
                        info!("speakers: playing on \"{name}\"");
                        *lock(&shared.device) = name.clone();
                        warned.clear();
                        current = Some((name, stream));
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if msg != warned {
                            warn!("speakers: cannot play on \"{}\": {msg}", device_name(&dev));
                            warned = msg;
                        }
                    }
                }
            }
        }
        std::thread::sleep(WATCH_EVERY);
    }
}

fn build(dev: &cpal::Device, shared: &Arc<Shared>) -> anyhow::Result<cpal::Stream> {
    use anyhow::Context as _;
    let def = dev.default_output_config().context("no output config")?;
    if def.sample_format() != cpal::SampleFormat::F32 {
        anyhow::bail!("unsupported sample format {:?}", def.sample_format());
    }
    let channels = usize::from(def.channels());
    anyhow::ensure!(channels >= 1, "device has no channels");
    let rate = def.sample_rate();
    let mut cfg =
        cpal::StreamConfig { channels: def.channels(), sample_rate: rate, buffer_size: cpal::BufferSize::Default };
    // A small device buffer keeps the added latency down.
    if let cpal::SupportedBufferSize::Range { min, max } = def.buffer_size() {
        let want = 256u32;
        if *min <= want && want <= *max {
            cfg.buffer_size = cpal::BufferSize::Fixed(want);
        }
    }
    let (s, e) = (shared.clone(), shared.clone());
    let mut scratch: Vec<[f32; 2]> = Vec::with_capacity(16_384);
    let stream = dev
        .build_output_stream(
            cfg,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let frames = data.len() / channels;
                scratch.resize(frames, [0.0; 2]);
                // Never wait for the lock on the audio thread.
                match s.jitter.try_lock() {
                    Ok(mut j) => j.pull(&mut scratch, rate),
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().pull(&mut scratch, rate),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        scratch.fill([0.0; 2]);
                        s.contended.fetch_add(1, Ordering::Relaxed);
                    }
                }
                for (out, f) in data.chunks_exact_mut(channels).zip(&scratch) {
                    match channels {
                        1 => out[0] = (f[0] + f[1]) * 0.5,
                        _ => {
                            out[0] = f[0];
                            out[1] = f[1];
                            out[2..].fill(0.0);
                        }
                    }
                }
                let ts = info.timestamp();
                let lat = ts.playback.saturating_duration_since(ts.callback);
                s.out_latency_us.store(lat.as_micros() as u64, Ordering::Relaxed);
            },
            move |err| {
                warn!("speakers: output stream error: {err}");
                e.broken.store(true, Ordering::Relaxed);
            },
            None,
        )
        .context("building output stream")?;
    stream.play().context("starting output stream")?;
    Ok(stream)
}
