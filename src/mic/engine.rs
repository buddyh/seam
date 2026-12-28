//! The receiving side's routing state machine, free of I/O so a fake audio
//! system and a fake clock can prove the rules. The Linux task feeds it
//! datagrams and ticks, and plays whatever PCM it returns.
//!
//! Rules:
//! - Only a real PCM frame (valid header, non-empty even payload) while the
//!   feature is on and focus is on this machine starts a session. It then
//!   makes the virtual source the default input.
//! - A session ends on focus return, the feature turned off, or 2 s without a
//!   real frame. Ending restores the default (unless the user changed it) and
//!   drops queued audio. Peer loss ends the connection task, and dropping the
//!   engine drops the route, which restores too.
//! - Frames that arrive outside a session never start audio by themselves:
//!   with focus away or the feature off they are dropped.

use std::time::{Duration, Instant};

use tracing::{debug, warn};

use super::jitter::Jitter;
use super::route::{Pulse, Route};
use super::{Frame, decode_frame};

/// No real audio for this long ends the session.
pub const SILENCE: Duration = Duration::from_secs(2);
/// After a failed activation, wait this long before trying again.
const RETRY: Duration = Duration::from_secs(2);
/// 40 ms of audio queued before playout starts, and 120 ms before overflow.
const TARGET: usize = 4;
const MAX: usize = 12;

pub struct Engine<P: Pulse> {
    pub route: Route<P>,
    jitter: Jitter,
    enabled: bool,
    remote: bool,
    /// A session is running: frames are being played.
    live: bool,
    /// The player may still be holding the last partial device period.
    drain_pending: bool,
    last_audio: Option<Instant>,
    retry_at: Option<Instant>,
    /// When a failed restore may be tried again.
    restore_at: Option<Instant>,
}

impl<P: Pulse> Engine<P> {
    pub fn new(route: Route<P>) -> Self {
        Self {
            route,
            jitter: Jitter::new(TARGET, MAX),
            enabled: false,
            remote: false,
            live: false,
            drain_pending: false,
            last_audio: None,
            retry_at: None,
            restore_at: None,
        }
    }

    /// True while a session runs, so the caller keeps its player open.
    pub fn live(&self) -> bool {
        self.live
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.stop("feature off");
        }
    }

    pub fn set_remote(&mut self, on: bool) {
        self.remote = on;
        if !on {
            self.stop("focus returned");
        }
    }

    fn stop(&mut self, why: &str) {
        if self.live || self.route.active {
            debug!("mic: session ends ({why})");
        }
        self.live = false;
        self.drain_pending = false;
        self.last_audio = None;
        self.retry_at = None;
        self.jitter.clear();
        // On failure the route keeps its saved state; `on_tick` retries.
        if self.route.pending()
            && let Err(e) = self.route.deactivate()
        {
            warn!("mic: {e:#}");
        }
    }

    /// One datagram payload (without the tag byte).
    pub fn on_datagram(&mut self, now: Instant, bytes: &[u8]) {
        if !self.enabled || !self.remote {
            return;
        }
        let Some(Frame { seq, pcm, .. }) = decode_frame(bytes) else { return };
        self.last_audio = Some(now);
        self.jitter.push(seq, pcm.to_vec());
        if !self.live {
            self.live = true;
        }
        if !self.route.active && self.retry_at.is_none_or(|t| now >= t) {
            match self.route.activate() {
                Ok(()) => self.retry_at = None,
                Err(e) => {
                    warn!("mic: switching the default input failed: {e:#}");
                    self.retry_at = Some(now + RETRY);
                }
            }
        }
    }

    /// Call every 10 ms. Returns 10 ms of PCM to play, if any.
    pub fn on_tick(&mut self, now: Instant) -> Option<Vec<u8>> {
        if !self.live && self.route.pending() && self.restore_at.is_none_or(|t| now >= t) {
            match self.route.deactivate() {
                Ok(()) => self.restore_at = None,
                Err(e) => {
                    warn!("mic: {e:#}");
                    self.restore_at = Some(now + RETRY);
                }
            }
        }
        if self.live && self.last_audio.is_some_and(|t| now.duration_since(t) >= SILENCE) {
            self.stop("2 s without audio");
            return None;
        }
        if !self.live {
            return None;
        }
        if let Some(pcm) = self.jitter.pop() {
            self.drain_pending = true;
            return Some(pcm);
        }
        // An idle pacat pipe can retain the end of one utterance until the
        // next. Finish the last device period with one local frame of silence.
        // This doesn't advance network sequence numbers or the route timer.
        std::mem::take(&mut self.drain_pending).then(|| vec![0; super::FRAME_BYTES])
    }

    /// Queue statistics for the logs: (dropped, concealed).
    pub fn stats(&self) -> (u64, u64) {
        (self.jitter.dropped, self.jitter.concealed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::route::tests::Fake;
    use super::super::route::{Route, SOURCE};
    use super::super::{FRAME_BYTES, encode_frame};
    use super::*;

    fn engine(fake: &Fake, switch: bool) -> Engine<Fake> {
        let mut e = Engine::new(Route::new(fake.clone(), None, switch));
        e.set_enabled(true);
        e.set_remote(true);
        e
    }

    fn frame(seq: u32) -> Vec<u8> {
        encode_frame(seq, seq * 480, &vec![1u8; FRAME_BYTES])
    }

    #[test]
    fn a_gap_drains_the_player_once_without_extending_the_route() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        for i in 0..TARGET as u32 {
            e.on_datagram(t, &frame(i));
        }
        for i in 0..TARGET {
            assert_eq!(e.on_tick(t + Duration::from_millis(i as u64 * 10)).unwrap(), [1; FRAME_BYTES]);
        }
        let after = t + Duration::from_millis(TARGET as u64 * 10);
        assert_eq!(e.on_tick(after).expect("drain the last partial device period"), [0; FRAME_BYTES]);
        assert!(e.on_tick(after + Duration::from_millis(10)).is_none());
        assert_eq!(e.stats(), (0, 0));
        assert!(e.on_tick(t + SILENCE).is_none());
        assert_eq!(fake.default(), "local");
    }

    #[test]
    fn stopping_discards_the_pending_drain_before_another_session() {
        let fake = Fake::new();
        let mut e = engine(&fake, false);
        let t = Instant::now();
        for i in 0..TARGET as u32 {
            e.on_datagram(t, &frame(i));
        }
        assert!(e.on_tick(t).is_some());
        e.set_enabled(false);
        e.set_enabled(true);
        e.on_datagram(t, &frame(TARGET as u32));
        assert!(e.on_tick(t).is_none(), "the new session is still priming");
    }

    /// Hostile datagrams (random bytes, wild sequence numbers) never panic
    /// the engine and never grow its queue past the cap.
    #[test]
    fn random_datagrams_and_sequences_stay_bounded() {
        use crate::fuzz::{ROUNDS, Rng};
        let fake = Fake::new();
        let mut e = engine(&fake, false);
        let mut rng = Rng::new(8);
        let mut now = Instant::now();
        let mut seq = 0u32;
        for _ in 0..ROUNDS {
            seq = match rng.below(4) {
                0 => rng.u32(),
                1 => seq.wrapping_sub(rng.below(100) as u32),
                _ => seq.wrapping_add(rng.below(3) as u32),
            };
            let valid = encode_frame(seq, rng.u32(), &[1u8; FRAME_BYTES]);
            let b = if rng.below(4) == 0 { rng.mutate(&valid) } else { valid };
            e.on_datagram(now, &b);
            now += Duration::from_millis(rng.below(15) as u64);
            if let Some(pcm) = e.on_tick(now) {
                assert_eq!(pcm.len(), FRAME_BYTES);
            }
            assert!(e.jitter.len() <= MAX, "queue grew to {}", e.jitter.len());
        }
    }

    #[test]
    fn nothing_activates_without_real_pcm() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        e.on_datagram(t, &[]);
        e.on_datagram(t, &[1, 2, 3]);
        e.on_datagram(t, &encode_frame(0, 0, &[]));
        e.on_datagram(t, &encode_frame(0, 0, &[1, 2, 3]));
        assert!(!e.live());
        assert_eq!(fake.default(), "local", "garbage and empty frames never switch the default");
        assert!(fake.0.lock().unwrap().calls.is_empty());
        // Status-only traffic does nothing either: there is no such message here,
        // and a tick with no audio stays idle.
        assert!(e.on_tick(t).is_none());
    }

    #[test]
    fn first_real_frame_activates_and_audio_plays_after_priming() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        assert!(e.live());
        assert_eq!(fake.default(), SOURCE);
        assert!(e.on_tick(t).is_none(), "still priming");
        for s in 1..4 {
            e.on_datagram(t, &frame(s));
        }
        assert_eq!(e.on_tick(t).unwrap().len(), FRAME_BYTES);
    }

    #[test]
    fn frames_with_focus_away_or_feature_off_are_dropped() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        e.set_remote(false);
        e.on_datagram(Instant::now(), &frame(0));
        assert!(!e.live());
        e.set_remote(true);
        e.set_enabled(false);
        e.on_datagram(Instant::now(), &frame(1));
        assert!(!e.live());
        assert_eq!(fake.default(), "local");
    }

    #[test]
    fn focus_return_restores_and_glance_back_reactivates() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        assert_eq!(fake.default(), SOURCE);
        e.set_remote(false);
        assert_eq!(fake.default(), "local");
        assert!(!e.live());
        e.on_datagram(t, &frame(1)); // still arriving during the sender's hold
        assert_eq!(fake.default(), "local");
        e.set_remote(true);
        e.on_datagram(t, &frame(2));
        assert_eq!(fake.default(), SOURCE, "the next real frame after return activates again");
    }

    #[test]
    fn two_seconds_of_silence_restores() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        e.on_tick(t + Duration::from_millis(1900));
        assert_eq!(fake.default(), SOURCE);
        e.on_tick(t + Duration::from_millis(2000));
        assert_eq!(fake.default(), "local");
        assert!(!e.live());
    }

    #[test]
    fn manual_change_during_a_session_wins() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        fake.0.lock().unwrap().default = "headset".into();
        e.set_remote(false);
        assert_eq!(fake.default(), "headset");
    }

    #[test]
    fn disabling_the_feature_restores() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        e.on_datagram(Instant::now(), &frame(0));
        e.set_enabled(false);
        assert_eq!(fake.default(), "local");
    }

    #[test]
    fn dropping_the_engine_restores_like_peer_loss() {
        let fake = Fake::new();
        let mut e = engine(&fake, true);
        e.on_datagram(Instant::now(), &frame(0));
        assert_eq!(fake.default(), SOURCE);
        drop(e);
        assert_eq!(fake.default(), "local");
    }

    #[test]
    fn no_switch_mode_plays_audio_and_leaves_the_default_alone() {
        let fake = Fake::new();
        let mut e = engine(&fake, false);
        let t = Instant::now();
        for s in 0..4 {
            e.on_datagram(t, &frame(s));
        }
        assert!(e.live());
        assert!(e.on_tick(t).is_some());
        e.set_remote(false);
        let calls = fake.0.lock().unwrap().calls.clone();
        assert!(calls.iter().all(|c| c.starts_with("set-source-mute seam_mic")), "{calls:?}");
        assert_eq!(fake.default(), "local");
    }

    #[test]
    fn failed_restore_is_retried_until_it_works() {
        struct Gate(Fake, std::rc::Rc<std::cell::Cell<bool>>);
        impl Pulse for Gate {
            fn call(&mut self, args: &[&str]) -> anyhow::Result<String> {
                if args[0] == "set-default-source" && args[1] != SOURCE && self.1.get() {
                    anyhow::bail!("server busy");
                }
                self.0.call(args)
            }
        }
        let fake = Fake::new();
        let broken = std::rc::Rc::new(std::cell::Cell::new(false));
        let mut e = Engine::new(Route::new(Gate(fake.clone(), broken.clone()), None, true));
        e.set_enabled(true);
        e.set_remote(true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        assert_eq!(fake.default(), SOURCE);
        broken.set(true);
        e.set_remote(false);
        assert_eq!(fake.default(), SOURCE, "restore failed");
        assert!(e.route.pending(), "state is kept");
        e.on_tick(t); // immediate retry, still failing
        e.on_tick(t + Duration::from_millis(500));
        broken.set(false);
        e.on_tick(t + Duration::from_millis(1000));
        assert_eq!(fake.default(), SOURCE, "no retry inside the pause");
        e.on_tick(t + Duration::from_millis(2500));
        assert_eq!(fake.default(), "local");
        assert!(!e.route.pending());
    }

    #[test]
    fn failed_switch_retries_after_a_pause() {
        struct Flaky(Fake, u32);
        impl Pulse for Flaky {
            fn call(&mut self, args: &[&str]) -> anyhow::Result<String> {
                if args[0] == "set-default-source" && self.1 > 0 {
                    self.1 -= 1;
                    anyhow::bail!("busy");
                }
                self.0.call(args)
            }
        }
        let fake = Fake::new();
        let mut e = Engine::new(Route::new(Flaky(fake.clone(), 1), None, true));
        e.set_enabled(true);
        e.set_remote(true);
        let t = Instant::now();
        e.on_datagram(t, &frame(0));
        assert_eq!(fake.default(), "local");
        e.on_datagram(t + Duration::from_millis(500), &frame(1));
        assert_eq!(fake.default(), "local", "no retry inside the pause");
        e.on_datagram(t + Duration::from_millis(2100), &frame(2));
        assert_eq!(fake.default(), SOURCE);
    }
}
