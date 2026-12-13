//! The Mac side of the mic channel: record the input device, convert to 48 kHz
//! mono s16le, and send 10 ms datagrams while focus is on the receiver.
//!
//! The cpal stream is not `Send`, so each capture session owns one thread that
//! builds the stream, converts, and sends. The async task only decides when a
//! session should exist (`Gate`) and whether it may send.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::{FRAME_SAMPLES, RATE, encode_frame};
use crate::audio::{Follow, Report};
use crate::features::Ctx;
use crate::link;
use crate::proto::dgram;

/// No audio callback for this long means the device went away.
const STALL: Duration = Duration::from_secs(3);
/// After a failed or ended session, wait before opening the device again.
const RETRY: Duration = Duration::from_secs(2);
const BLACKHOLE: &str = "BlackHole";

/// Downmixes to mono and resamples to 48 kHz (linear interpolation, which is
/// plenty for speech and costs nothing when the device already runs at 48 kHz).
pub struct Converter {
    channels: usize,
    /// Input samples per output sample.
    step: f64,
    buf: Vec<f32>,
    pos: f64,
}

impl Converter {
    pub fn new(rate: u32, channels: u16) -> Self {
        Self { channels: channels.max(1) as usize, step: rate as f64 / RATE as f64, buf: Vec::new(), pos: 0.0 }
    }

    /// Appends converted samples to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<i16>) {
        let ch = self.channels;
        self.buf.extend(input.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
        let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        if (self.step - 1.0).abs() < 1e-9 {
            out.extend(self.buf.drain(..).map(to_i16));
            return;
        }
        while self.pos + 1.0 < self.buf.len() as f64 {
            let i = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            out.push(to_i16(self.buf[i] * (1.0 - frac) + self.buf[i + 1] * frac));
            self.pos += self.step;
        }
        let used = (self.pos as usize).min(self.buf.len());
        self.buf.drain(..used);
        self.pos -= used as f64;
    }
}

fn pick_device() -> Result<cpal::Device> {
    let host = cpal::default_host();
    if let Some(want) = std::env::var("SEAM_MIC_DEVICE").ok().filter(|s| !s.is_empty()) {
        return host
            .input_devices()?
            .find(|d| d.id().is_ok_and(|id| id.to_string() == want) || d.description().is_ok_and(|v| v.name() == want))
            .with_context(|| format!("SEAM_MIC_DEVICE {want:?} is not an input device"));
    }
    let device = host.default_input_device().context("no default microphone")?;
    let name = device.description()?.name().to_owned();
    if name.contains(BLACKHOLE) {
        // Received audio is played into BlackHole by other tools; sending it
        // back would loop. Set SEAM_MIC_DEVICE to override on purpose.
        bail!("the default input is {name}; refusing to forward a loopback device");
    }
    Ok(device)
}

fn build<T>(
    device: &cpal::Device,
    cfg: cpal::StreamConfig,
    tx: mpsc::SyncSender<Vec<f32>>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    Ok(device.build_input_stream(
        cfg,
        move |data: &[T], _: &_| {
            let v = data.iter().map(|s| <f32 as cpal::Sample>::from_sample(*s)).collect();
            // A full queue means the worker is behind; drop, never block CoreAudio.
            let _ = tx.try_send(v);
        },
        move |e| {
            warn!("mic: input stream error: {e}");
            failed.store(true, Ordering::Relaxed);
        },
        None,
    )?)
}

/// One open capture device. Dropping it stops the thread and the device.
struct Session {
    stop: Arc<AtomicBool>,
    send: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Session {
    async fn start(conn: quinn::Connection) -> Result<Self> {
        // The guard exists before the await: if the task is aborted while the
        // device opens, dropping `session` still stops the worker.
        let session = Self {
            stop: Arc::new(AtomicBool::new(false)),
            send: Arc::new(AtomicBool::new(false)),
            dead: Arc::new(AtomicBool::new(false)),
        };
        let (ready_tx, ready_rx) = mpsc::channel();
        let flags = (session.stop.clone(), session.send.clone(), session.dead.clone());
        thread::Builder::new().name("seam-mic".into()).spawn(move || worker(conn, flags, ready_tx))?;
        match tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(10))).await? {
            Ok(Ok(())) => Ok(session),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("opening the microphone timed out"),
        }
    }
}

fn open(failed: Arc<AtomicBool>) -> Result<(cpal::Stream, mpsc::Receiver<Vec<f32>>, Converter, String)> {
    let device = pick_device()?;
    let name = device.description()?.name().to_owned();
    let format = device.default_input_config()?;
    info!(
        device = %name,
        rate = format.sample_rate(),
        channels = format.channels(),
        format = ?format.sample_format(),
        buffer = ?format.buffer_size(),
        "mic: input format"
    );
    let conv = Converter::new(format.sample_rate(), format.channels());
    let (tx, rx) = mpsc::sync_channel(64);
    let mut cfg: cpal::StreamConfig = format.into();
    // Small fixed buffer: about 10 ms at 48 kHz, within the device's range.
    if let cpal::SupportedBufferSize::Range { min, max } = format.buffer_size() {
        cfg.buffer_size = cpal::BufferSize::Fixed((FRAME_SAMPLES as u32).clamp(*min, *max));
    }
    let stream = match format.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, cfg, tx, failed)?,
        SampleFormat::I16 => build::<i16>(&device, cfg, tx, failed)?,
        SampleFormat::I32 => build::<i32>(&device, cfg, tx, failed)?,
        SampleFormat::U16 => build::<u16>(&device, cfg, tx, failed)?,
        SampleFormat::F64 => build::<f64>(&device, cfg, tx, failed)?,
        other => bail!("unsupported microphone format {other}"),
    };
    stream.play()?;
    Ok((stream, rx, conv, name))
}

fn worker(
    conn: quinn::Connection,
    (stop, send, dead): (Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>),
    ready: mpsc::Sender<Result<()>>,
) {
    let failed = Arc::new(AtomicBool::new(false));
    let (stream, rx, mut conv, name) = match open(failed.clone()) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    info!(device = %name, "mic: capturing");
    let _ = ready.send(Ok(()));
    let (mut pcm, mut seq, mut ts) = (Vec::<i16>::new(), 0u32, 0u32);
    let mut last_audio = Instant::now();
    let (mut peak, mut last_log) = (0u16, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        if failed.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(samples) => {
                last_audio = Instant::now();
                conv.push(&samples, &mut pcm);
            }
            Err(RecvTimeoutError::Timeout) if last_audio.elapsed() < STALL => {}
            Err(_) => {
                warn!("mic: input stopped delivering audio");
                break;
            }
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            debug!(peak, "mic: input level (16-bit peak over 5 s)");
            (peak, last_log) = (0, Instant::now());
        }
        while pcm.len() >= FRAME_SAMPLES {
            peak = peak.max(pcm[..FRAME_SAMPLES].iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
            if send.load(Ordering::Relaxed) {
                let bytes: Vec<u8> = pcm[..FRAME_SAMPLES].iter().flat_map(|s| s.to_le_bytes()).collect();
                // The sequence only advances for frames actually sent, so a
                // hold period leaves no gap for the receiver to conceal.
                let _ = link::send_datagram(&conn, dgram::MIC, &encode_frame(seq, ts, &bytes));
                seq = seq.wrapping_add(1);
            }
            ts = ts.wrapping_add(FRAME_SAMPLES as u32);
            pcm.drain(..FRAME_SAMPLES);
        }
    }
    drop(stream);
    dead.store(true, Ordering::Relaxed);
    info!("mic: capture stopped");
}

pub async fn run(ctx: Ctx, remote: watch::Receiver<bool>) {
    let mut features = ctx.env.features.clone();
    let audio = ctx.env.audio.settings.clone();
    let report = Report::mic(ctx.env.audio.routed.clone());
    let clock = Instant::now();
    let mut follow = Follow::default();
    let mut session: Option<Session> = None;
    let mut retry_at = clock;
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let mut logged = None;
    loop {
        tick.tick().await;
        let mode = audio.borrow().mic_mode;
        let held = crate::audio::call_held(&audio.borrow(), &ctx.env.calls);
        let enabled = features.borrow().mic;
        let out = follow.update(clock.elapsed(), mode, enabled, *remote.borrow(), held);
        if logged != Some(out.routed) {
            info!(?mode, routed = out.routed, "mic: routing");
            logged = Some(out.routed);
        }
        report.set(out.routed);
        if session.as_ref().is_some_and(|s| s.dead.load(Ordering::Relaxed)) {
            session = None;
            retry_at = Instant::now() + RETRY;
        }
        match (&session, out.routed) {
            (None, true) if Instant::now() >= retry_at => match Session::start(ctx.conn.clone()).await {
                Ok(s) => session = Some(s),
                Err(e) => {
                    warn!("mic: cannot capture: {e:#}");
                    retry_at = Instant::now() + RETRY;
                }
            },
            (Some(_), false) => session = None,
            _ => {}
        }
        if let Some(s) = &session {
            s.send.store(out.live, Ordering::Relaxed);
        }
        if !enabled {
            // The session is closed. Resume with a fresh settle window,
            // without replaying missed ticks or polling a disabled device.
            if features.wait_for(|f| f.mic).await.is_err() {
                return;
            }
            tick.reset_immediately();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zero_crossings(s: &[i16]) -> usize {
        s.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count()
    }

    fn tone(rate: u32, ch: usize, secs: f32, hz: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5;
                std::iter::repeat_n(v, ch)
            })
            .collect()
    }

    #[test]
    fn same_rate_stereo_is_downmixed_and_clipped() {
        let mut c = Converter::new(48_000, 2);
        let mut out = vec![];
        c.push(&[1.0, 1.0, 4.0, 4.0, 0.5, -0.5], &mut out);
        assert_eq!(out, vec![32767, 32767, 0]);
    }

    #[test]
    fn resampled_tone_keeps_its_pitch_and_length() {
        for rate in [44_100u32, 16_000, 96_000] {
            let mut c = Converter::new(rate, 1);
            let mut out = vec![];
            // Feed in uneven chunks, as a device callback would.
            for chunk in tone(rate, 1, 1.0, 440.0).chunks(441) {
                c.push(chunk, &mut out);
            }
            assert!((out.len() as i64 - 48_000).abs() < 8, "{rate}: {} samples", out.len());
            let hz = zero_crossings(&out) as f64 * 48_000.0 / out.len() as f64;
            assert!((hz - 440.0).abs() < 3.0, "{rate}: {hz} Hz");
        }
    }
}
