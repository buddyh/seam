//! Jitter buffer with drift correction for the speakers channel. Pure logic:
//! no clocks and no audio API, so it runs under unit tests on any platform.
//!
//! The Linux box captures at its own 48 kHz clock and the Mac plays on the
//! output device's clock. The two never match exactly, so the buffer fill
//! creeps up or down. `pull` steers the resampling ratio by a few hundredths
//! of a percent from the smoothed fill so the fill stays near the target and
//! no sample is ever dropped or repeated in the steady state.

// Only the Mac plays audio; Linux builds it for the unit tests alone.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Sample rate of the wire format.
pub const RATE: u32 = 48_000;
/// Frames in one datagram (5 ms).
#[cfg(test)]
pub const CHUNK_FRAMES: usize = 240;

const MS: usize = (RATE / 1000) as usize;
const START_TARGET: usize = 40 * MS;
const MIN_TARGET: usize = 30 * MS;
const MAX_TARGET: usize = 150 * MS;
/// More than this above the target means a burst or a stall: drop the excess.
const MAX_OVER: usize = 100 * MS;
/// After this much audio without an underrun the target may shrink.
const DECAY_AFTER: u64 = 20 * RATE as u64;
/// Headroom over the measured jitter: one output callback plus slack.
const JITTER_MARGIN: usize = 12 * MS;
/// Arrival delays kept to measure jitter (60 s of chunks).
const JITTER_WINDOW: usize = 12_000;
/// Chunks ignored at the start, while the connection settles.
const SETTLE_CHUNKS: usize = 400;
/// A chunk this much later than the best arrival seen is the tail of a
/// stall (a burst of old audio) and is dropped, not played.
const STALE_US: i64 = 100_000;
/// The target covers the worst stall of the window, up to this much. A longer
/// stall glitches once and is then learned through the underrun bump.
const STALL_CAP: usize = 80 * MS;
/// This many stale chunks in a row are a lasting step in the path delay, not
/// a stall: the delay estimate starts over and the chunk is played.
const STALE_RESYNC: u32 = 40;
/// Stale delays within this much of the first of the run count as level.
const STEP_LEVEL_US: i64 = 30_000;
/// Arrival delays are clamped to this many microseconds either way. Far more
/// than any real path, far less than overflows the window statistics.
const MAX_DELAY_US: i64 = 60_000_000;
/// This many late chunks in a row mean the sender restarted its counter.
const LATE_RESYNC: u32 = 50;
/// The target follows the measured jitter once per this many chunks.
const RETARGET_EVERY: usize = 200;
/// Longest gap, in chunks, that is filled with silence to keep timing.
const MAX_CONCEAL: u32 = 20;
const FADE: usize = 96;
/// Strongest rate steering, as a fraction (1 percent is inaudible).
const MAX_ADJ: f64 = 0.01;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Stats {
    pub underruns: u64,
    pub overruns: u64,
    /// Chunks that never arrived (a sequence gap), concealed with silence.
    pub lost_chunks: u64,
    /// Chunks that arrived after a newer one and were dropped.
    pub late_chunks: u64,
    /// Chunks that arrived out of order in time to fill their silent gap.
    pub reordered_chunks: u64,
    /// Chunks dropped as the tail of a long stall.
    pub stale_chunks: u64,
    pub dropped_frames: u64,
}

pub struct Jitter {
    q: VecDeque<[f32; 2]>,
    target: usize,
    playing: bool,
    /// Position between q[0] and q[1], in [0, 1).
    frac: f64,
    last: [f32; 2],
    fade_in: usize,
    /// Fill smoothed over about one second.
    fill_avg: f64,
    adj: f64,
    since_underrun: u64,
    tuning: Arc<Tuning>,
    late_run: u32,
    next_seq: Option<u32>,
    /// Sequence numbers whose gap was filled with silence and may still be
    /// repaired if the chunk turns up late.
    concealed: VecDeque<u32>,
    /// Capture time (unix microseconds) of the newest chunk pushed.
    pub last_capture_us: u64,
    pub stats: Stats,
}

/// What the arrival-delay meter tells the buffer. Written by the network
/// task, read by the audio callback; plain atomics, so neither waits.
pub struct Tuning {
    wanted: AtomicUsize,
    jitter: AtomicUsize,
}

impl Tuning {
    fn wanted(&self) -> usize {
        self.wanted.load(Ordering::Relaxed)
    }
}

/// Measures arrival delay variation off the audio path and keeps the target
/// the buffer should hold. Lives with the network task, outside the lock the
/// audio callback takes.
pub struct Meter {
    /// Arrival minus capture time of recent chunks, microseconds. The two
    /// clocks differ by an unknown constant; only the variation matters.
    delays: VecDeque<i64>,
    since_retarget: usize,
    /// Smallest arrival delay in the window, microseconds.
    min_delay_us: Option<i64>,
    settled: usize,
    stale_run: u32,
    stale_anchor: i64,
    tuning: Arc<Tuning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Play the chunk.
    Keep,
    /// The chunk is the tail of a stall: drop it.
    Stale,
}

/// A meter and the buffer it tunes.
pub fn pair() -> (Meter, Jitter) {
    let tuning = Arc::new(Tuning { wanted: AtomicUsize::new(MIN_TARGET), jitter: AtomicUsize::new(0) });
    (Meter::new(tuning.clone()), Jitter::new(tuning))
}

impl Meter {
    fn new(tuning: Arc<Tuning>) -> Self {
        Self {
            delays: VecDeque::new(),
            since_retarget: 0,
            min_delay_us: None,
            settled: 0,
            stale_run: 0,
            stale_anchor: 0,
            tuning,
        }
    }

    pub fn reset(&mut self) {
        self.delays.clear();
        self.since_retarget = 0;
        self.min_delay_us = None;
        self.settled = 0;
        self.stale_run = 0;
    }

    /// Judges one chunk by its arrival delay (arrival minus capture time,
    /// microseconds) and learns from it.
    pub fn observe(&mut self, delay_us: i64) -> Verdict {
        // The peer sets the capture time, so keep a wild delay from
        // overflowing the arithmetic below.
        let delay_us = delay_us.clamp(-MAX_DELAY_US, MAX_DELAY_US);
        if self.min_delay_us.is_some_and(|m| delay_us - m > STALE_US) {
            // The tail of a stall arrives with a delay that falls fast; a
            // route change keeps it level. Only a level run counts.
            if self.stale_run == 0 || (delay_us - self.stale_anchor).abs() > STEP_LEVEL_US {
                self.stale_anchor = delay_us;
                self.stale_run = 0;
            }
            self.stale_run += 1;
            if self.stale_run < STALE_RESYNC {
                return Verdict::Stale;
            }
            // The path got slower for good (a route change): learn it anew.
            let tuning = self.tuning.clone();
            *self = Self::new(tuning);
            return Verdict::Keep;
        }
        self.stale_run = 0;
        self.measure(delay_us);
        Verdict::Keep
    }

    /// Tracks arrival jitter and raises the wanted target. The buffer lets
    /// the target come down slowly.
    fn measure(&mut self, delay_us: i64) {
        if self.settled < SETTLE_CHUNKS {
            self.settled += 1;
            return;
        }
        if self.delays.len() == JITTER_WINDOW {
            self.delays.pop_front();
        }
        self.delays.push_back(delay_us);
        self.since_retarget += 1;
        if self.since_retarget < RETARGET_EVERY || self.delays.len() < RETARGET_EVERY {
            return;
        }
        self.since_retarget = 0;
        let min = self.delays.iter().copied().min().unwrap_or(0);
        self.min_delay_us = Some(min);
        let mut v: Vec<i64> = self.delays.iter().map(|d| d - min).collect();
        let k = (v.len() as f64 * 0.995) as usize;
        let k = k.min(v.len() - 1);
        let (_, p, _) = v.select_nth_unstable(k);
        let jitter = (*p).max(0) as usize * RATE as usize / 1_000_000;
        let worst = v.iter().copied().max().unwrap_or(0).max(0) as usize * RATE as usize / 1_000_000;
        let wanted = (jitter + JITTER_MARGIN).max((worst + 5 * MS).min(STALL_CAP)).clamp(MIN_TARGET, MAX_TARGET);
        self.tuning.jitter.store(jitter, Ordering::Relaxed);
        self.tuning.wanted.store(wanted, Ordering::Relaxed);
    }
}

impl Jitter {
    fn new(tuning: Arc<Tuning>) -> Self {
        Self {
            q: VecDeque::new(),
            target: START_TARGET,
            playing: false,
            frac: 0.0,
            last: [0.0; 2],
            fade_in: 0,
            fill_avg: 0.0,
            adj: 0.0,
            since_underrun: 0,
            tuning,
            late_run: 0,
            next_seq: None,
            concealed: VecDeque::new(),
            last_capture_us: 0,
            stats: Stats::default(),
        }
    }

    /// Forgets queued audio and sequence state, keeping the learned target and
    /// the counters. Used when the channel is switched off and on.
    pub fn reset(&mut self) {
        self.q.clear();
        self.playing = false;
        self.frac = 0.0;
        self.next_seq = None;
        self.late_run = 0;
        self.concealed.clear();
    }

    pub fn fill_frames(&self) -> usize {
        self.q.len()
    }

    pub fn target_frames(&self) -> usize {
        self.target
    }

    /// Recent arrival jitter (99.5th percentile over its minimum), in frames.
    pub fn jitter_frames(&self) -> usize {
        self.tuning.jitter.load(Ordering::Relaxed)
    }

    /// Current rate steering as a fraction (0.001 means 0.1 percent faster).
    pub fn rate_adjust(&self) -> f64 {
        self.adj
    }

    /// Counts a chunk dropped as the tail of a stall. The sequence moves on,
    /// so the next chunk is not mistaken for a loss.
    pub fn drop_stale(&mut self, seq: u32, frames: usize) {
        self.stats.stale_chunks += 1;
        self.stats.dropped_frames += frames as u64;
        self.next_seq = Some(seq.wrapping_add(1));
    }

    /// Adds one chunk. `seq` is the sender's counter, used to detect loss and
    /// reordering.
    pub fn push(&mut self, seq: u32, pcm: &[[f32; 2]], capture_us: u64) {
        if let Some(next) = self.next_seq {
            let delta = seq.wrapping_sub(next) as i32;
            if delta < 0 {
                if self.repair(seq, next, pcm) {
                    return;
                }
                self.stats.late_chunks += 1;
                self.late_run += 1;
                if self.late_run < LATE_RESYNC {
                    return;
                }
                // The sender restarted its counter: follow it.
                self.concealed.clear();
                self.next_seq = None;
                return self.push(seq, pcm, capture_us);
            }
            let gap = delta as u32;
            if gap > 0 && gap <= MAX_CONCEAL {
                self.stats.lost_chunks += u64::from(gap);
                if self.playing {
                    // Keep timing: a lost chunk becomes silence, not a skip.
                    let n = gap as usize * pcm.len();
                    self.q.extend(std::iter::repeat_n([0.0; 2], n));
                    for k in 0..gap {
                        self.concealed.push_back(next.wrapping_add(k));
                    }
                    while self.concealed.len() > 64 {
                        self.concealed.pop_front();
                    }
                }
            } else if gap > MAX_CONCEAL {
                self.stats.lost_chunks += u64::from(gap);
            }
        }
        self.late_run = 0;
        self.next_seq = Some(seq.wrapping_add(1));
        self.last_capture_us = capture_us;
        self.q.extend(pcm.iter().copied());
        let wanted = self.tuning.wanted();
        if wanted > self.target {
            self.target = wanted;
        }

        let cap = self.target + MAX_OVER;
        if self.q.len() > cap {
            let drop = self.q.len() - self.target;
            self.q.drain(..drop);
            self.concealed.clear();
            self.stats.overruns += 1;
            self.stats.dropped_frames += drop as u64;
        }
    }

    /// Puts a chunk that arrived out of order into the silence that stood in
    /// for it, if that silence has not been played yet.
    fn repair(&mut self, seq: u32, next: u32, pcm: &[[f32; 2]]) -> bool {
        let Some(at) = self.concealed.iter().position(|&c| c == seq) else {
            return false;
        };
        let behind = next.wrapping_sub(seq) as usize * pcm.len();
        let Some(start) = self.q.len().checked_sub(behind) else {
            return false;
        };
        self.concealed.remove(at);
        for (slot, f) in self.q.range_mut(start..start + pcm.len()).zip(pcm) {
            *slot = *f;
        }
        self.stats.lost_chunks = self.stats.lost_chunks.saturating_sub(1);
        self.stats.reordered_chunks += 1;
        true
    }

    /// Fills `out` with audio resampled to `out_rate`. Writes silence while
    /// (re)buffering or after an underrun.
    pub fn pull(&mut self, out: &mut [[f32; 2]], out_rate: u32) {
        if !self.playing {
            if self.q.len() >= self.target {
                self.playing = true;
                self.frac = 0.0;
                self.fill_avg = self.q.len() as f64;
                self.fade_in = FADE;
            } else {
                out.fill([0.0; 2]);
                return;
            }
        }
        let err = self.fill_avg - self.target as f64;
        self.adj = (err / (f64::from(RATE) * 5.0)).clamp(-MAX_ADJ, MAX_ADJ);
        let step = f64::from(RATE) / f64::from(out_rate) * (1.0 + self.adj);

        let mut i = 0;
        while i < out.len() {
            if self.q.len() < 2 {
                self.underrun(&mut out[i..]);
                break;
            }
            let (a, b) = (self.q[0], self.q[1]);
            let t = self.frac as f32;
            let mut s = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            if self.fade_in > 0 {
                let g = 1.0 - self.fade_in as f32 / FADE as f32;
                s = [s[0] * g, s[1] * g];
                self.fade_in -= 1;
            }
            out[i] = s;
            self.last = s;
            i += 1;
            self.frac += step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                self.q.pop_front();
            }
        }

        let alpha = (out.len() as f64 / f64::from(out_rate)).min(1.0);
        self.fill_avg += (self.q.len() as f64 - self.fill_avg) * alpha;
        if self.playing {
            self.since_underrun += (out.len() as f64 * f64::from(RATE) / f64::from(out_rate)) as u64;
            let floor = self.tuning.wanted();
            if self.since_underrun > DECAY_AFTER && self.target > floor {
                self.target = (self.target - 5 * MS).max(floor);
                self.since_underrun = DECAY_AFTER - 10 * RATE as u64;
            }
        }
    }

    fn underrun(&mut self, rest: &mut [[f32; 2]]) {
        let n = rest.len().min(FADE);
        for (k, f) in rest.iter_mut().enumerate() {
            let g = if k < n { 1.0 - (k + 1) as f32 / n as f32 } else { 0.0 };
            *f = [self.last[0] * g, self.last[1] * g];
        }
        self.last = [0.0; 2];
        self.playing = false;
        self.q.clear();
        self.concealed.clear();
        self.stats.underruns += 1;
        self.since_underrun = 0;
        // Absorb more jitter next time.
        self.target = (self.target + 10 * MS).min(MAX_TARGET);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::{Deref, DerefMut};

    /// Capture times come from the peer, so any i64 delay and any seq must
    /// be safe, in a debug build too (where overflow panics).
    #[test]
    fn random_delays_and_sequences_never_panic() {
        use crate::fuzz::{ROUNDS, Rng};
        let mut rng = Rng::new(5);
        let (mut m, mut j) = pair();
        let pcm = vec![[0.25f32, -0.25]; CHUNK_FRAMES];
        let mut out = vec![[0f32; 2]; 512];
        for _ in 0..ROUNDS {
            let delay = rng.edgy_i64();
            let seq = if rng.below(3) == 0 { rng.u32() } else { rng.u32() % 64 };
            let n = rng.below(CHUNK_FRAMES + 1);
            match m.observe(delay) {
                Verdict::Keep => j.push(seq, &pcm[..n], rng.u64()),
                Verdict::Stale => j.drop_stale(seq, n),
            }
            let want = rng.below(out.len() + 1);
            j.pull(&mut out[..want], [44_100, 48_000, 96_000][rng.below(3)]);
            assert!(out[..want].iter().flatten().all(|s| s.is_finite()));
        }
    }

    /// A meter and its buffer, fed the way the network task feeds them.
    struct Rig {
        m: Meter,
        j: Jitter,
    }

    impl Rig {
        fn new() -> Self {
            let (m, j) = pair();
            Self { m, j }
        }

        fn push(&mut self, seq: u32, pcm: &[[f32; 2]], capture_us: u64, arrival_us: u64) {
            match self.m.observe(arrival_us as i64 - capture_us as i64) {
                Verdict::Keep => self.j.push(seq, pcm, capture_us),
                Verdict::Stale => self.j.drop_stale(seq, pcm.len()),
            }
        }
    }

    impl Deref for Rig {
        type Target = Jitter;
        fn deref(&self) -> &Jitter {
            &self.j
        }
    }

    impl DerefMut for Rig {
        fn deref_mut(&mut self) -> &mut Jitter {
            &mut self.j
        }
    }

    fn chunk(v: f32) -> Vec<[f32; 2]> {
        vec![[v, v]; CHUNK_FRAMES]
    }

    #[test]
    fn waits_for_target_then_plays() {
        let mut j = Rig::new();
        let mut out = vec![[1.0; 2]; 240];
        j.push(0, &chunk(0.5), 0, 0);
        j.pull(&mut out, RATE);
        assert!(out.iter().all(|f| *f == [0.0; 2]), "still buffering");
        for s in 1..8 {
            j.push(s, &chunk(0.5), 0, 0);
        }
        j.pull(&mut out, RATE);
        assert!(out.last().unwrap()[0] > 0.4);
        assert_eq!(j.stats.underruns, 0);
    }

    #[test]
    fn underrun_is_counted_and_target_grows() {
        let mut j = Rig::new();
        for s in 0..8 {
            j.push(s, &chunk(0.5), 0, 0);
        }
        let before = j.target_frames();
        let mut out = vec![[0.0; 2]; 240];
        for _ in 0..20 {
            j.pull(&mut out, RATE);
        }
        assert_eq!(j.stats.underruns, 1);
        assert!(j.target_frames() > before);
    }

    #[test]
    fn lost_chunk_is_concealed_with_silence() {
        let mut j = Rig::new();
        for s in 0..9 {
            j.push(s, &chunk(0.5), 0, 0);
        }
        let mut out = vec![[0.0; 2]; 1];
        j.pull(&mut out, RATE); // start playing
        let fill = j.fill_frames();
        j.push(11, &chunk(0.5), 0, 0); // 9 and 10 lost
        assert_eq!(j.stats.lost_chunks, 2);
        assert_eq!(j.fill_frames(), fill + 3 * CHUNK_FRAMES);
        j.push(10, &chunk(0.5), 0, 0);
        // The chunk that was late is put back where its silence stood.
        assert_eq!(j.stats.reordered_chunks, 1);
        assert_eq!(j.stats.lost_chunks, 1);
        assert_eq!(j.fill_frames(), fill + 3 * CHUNK_FRAMES);
        j.push(10, &chunk(0.5), 0, 0);
        assert_eq!(j.stats.late_chunks, 1, "a duplicate is dropped");
    }

    #[test]
    fn burst_is_dropped_down_to_target() {
        let mut j = Rig::new();
        for s in 0..60 {
            j.push(s, &chunk(0.1), 0, 0);
        }
        assert!(j.fill_frames() <= j.target_frames() + MAX_OVER);
        assert!(j.stats.overruns > 0);
    }

    #[test]
    fn tail_of_a_long_stall_is_dropped_once() {
        let mut j = Rig::new();
        let (mut seq, mut t) = (0u32, 0u64);
        // Steady chunks, 4 ms in flight, long enough to settle.
        let mut out = vec![[0.0; 2]; CHUNK_FRAMES];
        for _ in 0..800 {
            j.push(seq, &chunk(0.2), t, t + 4_000);
            j.pull(&mut out, RATE);
            seq += 1;
            t += 5_000;
        }
        // The link stalls for 2 s, then delivers everything at once.
        let arrive = t + 2_000_000;
        for _ in 0..400 {
            j.push(seq, &chunk(0.2), t, arrive);
            seq += 1;
            t += 5_000;
        }
        // Chunks captured during the stall have arrived 100 ms+ late and are
        // dropped; the last ones are fresh enough to keep.
        assert!(j.stats.stale_chunks >= 300, "{:?}", j.stats);
        assert_eq!(j.stats.overruns, 0, "{:?}", j.stats);
    }

    /// The sender runs `ppm` faster than the player and the network adds a
    /// random delay of up to `spike_ms`. After a minute of learning, ten
    /// minutes of audio must play with no underrun and no overrun.
    fn simulate(ppm: f64, out_rate: u32, spike_ms: u64) {
        let mut j = Rig::new();
        let sender_step = 5_000.0 / (1.0 + ppm * 1e-6); // us between chunks
        let block = 512usize;
        let block_us = block as f64 * 1e6 / f64::from(out_rate);
        let mut out = vec![[0.0; 2]; block];
        let (mut seq, mut next_send, mut last_arrival) = (0u32, 0.0f64, 0.0f64);
        let mut pending: VecDeque<(f64, u32, u64)> = VecDeque::new();
        let mut rng = 12345u64;
        let mut rand = move || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (rng >> 33) as f64 / (1u64 << 31) as f64
        };
        let (mut at_minute, mut worst) = (0, 0usize);
        let total_blocks = (660e6 / block_us) as usize;
        for n in 0..total_blocks {
            let now = n as f64 * block_us;
            while next_send <= now {
                // Mostly small delays, with spikes; delivery stays in order.
                let d = 4_000.0 + if rand() < 0.02 { rand() * spike_ms as f64 * 1000.0 } else { rand() * 3_000.0 };
                last_arrival = last_arrival.max(next_send + d);
                pending.push_back((last_arrival, seq, next_send as u64));
                seq = seq.wrapping_add(1);
                next_send += sender_step;
            }
            while pending.front().is_some_and(|p| p.0 <= now) {
                let (arr, s, cap) = pending.pop_front().unwrap();
                j.push(s, &chunk(0.25), cap, arr as u64);
            }
            j.pull(&mut out, out_rate);
            if now > 60e6 {
                if at_minute == 0 {
                    at_minute = j.stats.underruns;
                }
                worst = worst.max(j.fill_frames().abs_diff(j.target_frames()));
            }
        }
        assert_eq!(j.stats.underruns, at_minute, "underrun after learning: ppm {ppm} rate {out_rate} spike {spike_ms}");
        assert_eq!(j.stats.overruns, 0, "ppm {ppm} rate {out_rate}");
        assert!(at_minute <= 3, "too many underruns while learning: {at_minute}");
        assert!(worst < 80 * MS, "fill strayed {worst} frames from target");
    }

    #[test]
    fn tracks_drift_without_glitches() {
        simulate(0.0, 48_000, 0);
        simulate(150.0, 48_000, 0);
        simulate(-150.0, 48_000, 0);
        simulate(300.0, 44_100, 0);
    }

    #[test]
    fn rides_out_network_jitter() {
        simulate(100.0, 48_000, 25);
        simulate(-100.0, 44_100, 40);
    }

    /// A route change adds 150 ms of delay for good. The first chunks are
    /// dropped as stale, then the meter relearns and audio flows again.
    #[test]
    fn a_lasting_delay_step_is_followed() {
        let mut j = Rig::new();
        let mut out = vec![[0.0; 2]; CHUNK_FRAMES];
        let (mut seq, mut t) = (0u32, 0u64);
        for _ in 0..1000 {
            j.push(seq, &chunk(0.2), t, t + 4_000);
            j.pull(&mut out, RATE);
            seq += 1;
            t += 5_000;
        }
        let stale_before = j.stats.stale_chunks;
        for _ in 0..400 {
            j.push(seq, &chunk(0.2), t, t + 154_000 + (seq as u64 % 7) * 1_000);
            j.pull(&mut out, RATE);
            seq += 1;
            t += 5_000;
        }
        let dropped = j.stats.stale_chunks - stale_before;
        assert!((39..=41).contains(&dropped), "dropped {dropped} chunks before following the step");
        // Audio plays again after the step.
        assert!(out.iter().any(|f| f[0] > 0.1), "still silent: {:?}", j.stats);
        assert!(j.fill_frames() > 0);
    }

    /// The Linux box restarts its chunk counter from 0 while the Mac expects a
    /// number near 5000.
    #[test]
    fn a_restarted_sequence_is_followed() {
        let mut j = Rig::new();
        let mut out = vec![[0.0; 2]; CHUNK_FRAMES];
        for s in 5000..5100u32 {
            j.push(s, &chunk(0.2), 0, 0);
            j.pull(&mut out, RATE);
        }
        let late_before = j.stats.late_chunks;
        for s in 0..100u32 {
            j.push(s, &chunk(0.2), 0, 0);
            j.pull(&mut out, RATE);
        }
        let late = j.stats.late_chunks - late_before;
        assert!((49..=51).contains(&late), "dropped {late} chunks before following the restart");
        assert!(j.fill_frames() > 0);
        assert!(out.iter().any(|f| f[0] > 0.1));
    }
}
