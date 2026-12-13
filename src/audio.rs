#![cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
//! Audio routing policy for the speakers and mic channels. It runs on the Mac
//! (source role); the Linux side obeys what the Mac sends.
//!
//! Each channel asks one question: "should this channel be routed now?". The
//! answer comes from `decide`, a pure function of the mode, the feature
//! switch, focus timing and the call hold.
//! `Follow` keeps the timers `decide` needs and has no I/O, so tests drive it
//! with a fake clock.
//!
//! - Manual: the feature switch alone decides.
//! - Auto: the feature switch allows it. Routing starts after focus has stayed
//!   on the receiver for `SETTLE`, and ends `HOLD` after focus returns. A
//!   quick glance back inside the hold needs no new settle.
//! - A call hold (`call_held`, only ever set for auto modes by the caller)
//!   freezes the current routing as it is. When the hold ends the timers
//!   restart, so the normal settle and hold apply before anything changes.
//!   So a call that starts while the mic is routed (or inside its hold) keeps
//!   the Mac mic on the Linux box for the whole call, even a call on the Mac.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::config::{Audio, Mode};

/// How long focus must stay on the receiver before an auto channel routes.
pub const SETTLE: Duration = Duration::from_millis(300);
/// How long an auto channel stays routed after focus returns.
pub const HOLD: Duration = Duration::from_secs(2);

/// Everything `decide` looks at.
#[derive(Debug, Clone, Copy)]
pub struct Facts {
    pub mode: Mode,
    /// The feature switch (`features.speakers` or `features.mic`).
    pub feature_on: bool,
    /// Focus has been on the receiver since this time, if it is there now.
    pub remote_since: Option<Duration>,
    /// Focus has been on this machine since this time (meaningful while
    /// `remote_since` is `None`).
    pub local_since: Duration,
    /// An auto channel must keep its routing as it is (a call is active and
    /// the guard is on). Ignored in manual mode.
    pub call_held: bool,
    pub routed: bool,
    pub now: Duration,
}

/// Whether the channel should be routed.
pub fn decide(f: &Facts) -> bool {
    if !f.feature_on {
        return false;
    }
    if f.mode == Mode::Manual {
        return true;
    }
    if f.call_held {
        return f.routed;
    }
    match f.remote_since {
        Some(since) => f.routed || f.now.saturating_sub(since) >= SETTLE,
        None => f.routed && f.now.saturating_sub(f.local_since) < HOLD,
    }
}

/// Whether auto channels must hold their routing now: the guard is on and a
/// call is active on either machine.
pub fn call_held(audio: &Audio, calls: &crate::calls::Calls) -> bool {
    audio.call_guard && calls.any_active()
}

/// What a channel gets from one `Follow::update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The channel is routed: the device is open, or the want is sent.
    pub routed: bool,
    /// The channel carries data right now. False during the hold after focus
    /// returns (the mic device stays warm but sends nothing).
    pub live: bool,
}

/// Focus timers and the current routing of one channel.
#[derive(Debug, Default)]
pub struct Follow {
    remote_since: Option<Duration>,
    local_since: Option<Duration>,
    routed: bool,
    was_held: bool,
}

impl Follow {
    /// `now` is any monotonic clock. `remote` is `remote_active`.
    pub fn update(&mut self, now: Duration, mode: Mode, feature_on: bool, remote: bool, call_held: bool) -> Outcome {
        let call_held = call_held && mode == Mode::Auto && feature_on;
        if remote {
            self.local_since = None;
            self.remote_since.get_or_insert(now);
        } else {
            self.remote_since = None;
            self.local_since.get_or_insert(now);
        }
        if self.was_held && !call_held {
            // The call ended: judge focus from now, not from before the call.
            if remote {
                self.remote_since = Some(now);
            } else {
                self.local_since = Some(now);
            }
        }
        self.was_held = call_held;
        if !feature_on {
            // Turning a channel off closes it at once and restarts its settle.
            // Disabled channels can sleep until a settings change. Do not
            // count that time toward settling after the switch comes back.
            self.remote_since = None;
        }
        self.routed = decide(&Facts {
            mode,
            feature_on,
            remote_since: self.remote_since,
            local_since: self.local_since.unwrap_or(now),
            call_held,
            routed: self.routed,
            now,
        });
        let live = self.routed && (mode == Mode::Manual || remote || call_held);
        Outcome { routed: self.routed, live }
    }
}

/// What the audio channels read from the daemon: the live `[audio]` settings,
/// and where to publish what they are routing.
#[derive(Clone)]
pub struct AudioEnv {
    pub settings: watch::Receiver<Audio>,
    pub routed: Arc<watch::Sender<Routed>>,
}

impl AudioEnv {
    /// Fixed settings for tests.
    #[allow(dead_code)] // for channel tests
    pub fn fixed(audio: Audio) -> Self {
        Self { settings: watch::channel(audio).1, routed: Arc::new(watch::channel(Routed::default()).0) }
    }
}

/// `remote_active` as the Mac's audio channels should see it: the real watch,
/// or a file that reads as true while it exists (`SEAM_MIC_FORCE_ACTIVE_FILE`,
/// a test switch that drives focus under `run --no-input`).
#[cfg(target_os = "macos")]
pub fn remote_watch(ctx: &crate::features::Ctx, tasks: &mut crate::link::Tasks) -> watch::Receiver<bool> {
    let Some(path) = std::env::var_os("SEAM_MIC_FORCE_ACTIVE_FILE").filter(|p| !p.is_empty()) else {
        return ctx.env.remote_active.clone();
    };
    let (tx, rx) = watch::channel(std::path::Path::new(&path).exists());
    tasks.push(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tick.tick().await;
            let on = std::path::Path::new(&path).exists();
            tx.send_if_modified(|v| std::mem::replace(v, on) != on);
        }
    }));
    rx
}

/// Which channels the Mac is asking to be routed right now, for `status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Routed {
    pub speakers: bool,
    pub mic: bool,
}

/// A channel's handle for publishing its routing. Dropping it reports the
/// channel as not routed, so a closed connection never leaves a stale `true`.
pub struct Report {
    tx: Arc<watch::Sender<Routed>>,
    set: fn(&mut Routed, bool),
}

impl Report {
    pub fn speakers(tx: Arc<watch::Sender<Routed>>) -> Self {
        Self { tx, set: |r, v| r.speakers = v }
    }

    pub fn mic(tx: Arc<watch::Sender<Routed>>) -> Self {
        Self { tx, set: |r, v| r.mic = v }
    }

    pub fn set(&self, on: bool) {
        let set = self.set;
        self.tx.send_if_modified(|r| {
            let before = *r;
            set(r, on);
            *r != before
        });
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        self.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn step(f: &mut Follow, t: u64, mode: Mode, on: bool, remote: bool, held: bool) -> Outcome {
        f.update(ms(t), mode, on, remote, held)
    }

    const A: Mode = Mode::Auto;
    const M: Mode = Mode::Manual;

    #[test]
    fn manual_ignores_focus_and_follows_the_switch() {
        let mut f = Follow::default();
        assert!(!step(&mut f, 0, M, false, true, false).routed);
        assert!(step(&mut f, 10, M, true, false, false).routed, "on at once, focus on the Mac");
        assert!(step(&mut f, 20, M, true, true, false).routed);
        assert!(step(&mut f, 9000, M, true, false, false).routed, "no hold, no follow");
        assert!(!step(&mut f, 9010, M, false, false, false).routed);
    }

    #[test]
    fn manual_ignores_the_call_guard() {
        let mut f = Follow::default();
        assert!(step(&mut f, 0, M, true, false, true).routed);
        assert!(!step(&mut f, 10, M, false, false, true).routed, "an explicit off wins");
    }

    #[test]
    fn auto_routes_after_settle_and_leaves_after_hold() {
        let mut f = Follow::default();
        assert!(!step(&mut f, 0, A, true, false, false).routed, "stays off on the Mac");
        assert!(!step(&mut f, 100, A, true, true, false).routed);
        assert!(!step(&mut f, 399, A, true, true, false).routed);
        assert_eq!(step(&mut f, 400, A, true, true, false), Outcome { routed: true, live: true });
        // Focus returns: still routed through the hold, but not live.
        assert_eq!(step(&mut f, 1000, A, true, false, false), Outcome { routed: true, live: false });
        assert!(step(&mut f, 2999, A, true, false, false).routed);
        assert!(!step(&mut f, 3000, A, true, false, false).routed);
    }

    #[test]
    fn auto_fast_crossing_never_routes() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, true, false);
        step(&mut f, 250, A, true, false, false);
        assert!(!step(&mut f, 260, A, true, true, false).routed, "settle restarts");
        assert!(!step(&mut f, 500, A, true, true, false).routed);
        assert!(step(&mut f, 560, A, true, true, false).routed);
    }

    #[test]
    fn auto_glance_back_inside_the_hold_resumes_at_once() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, true, false);
        step(&mut f, 400, A, true, true, false);
        step(&mut f, 1000, A, true, false, false);
        assert_eq!(step(&mut f, 1500, A, true, true, false), Outcome { routed: true, live: true });
        step(&mut f, 1600, A, true, false, false);
        assert!(step(&mut f, 3500, A, true, false, false).routed);
        assert!(!step(&mut f, 3600, A, true, false, false).routed, "the hold restarts at each departure");
    }

    #[test]
    fn auto_feature_off_closes_at_once_and_settle_applies_again() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, true, false);
        step(&mut f, 400, A, true, true, false);
        assert!(!step(&mut f, 401, A, false, true, false).routed);
        assert!(!step(&mut f, 500, A, true, true, false).routed, "settle again");
        assert!(!step(&mut f, 799, A, true, true, false).routed);
        assert!(step(&mut f, 800, A, true, true, false).routed);
    }

    #[test]
    fn call_hold_keeps_an_active_route_when_focus_returns() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, true, false);
        step(&mut f, 400, A, true, true, false);
        // A call starts, focus goes back to the Mac: the route stays and keeps sending.
        assert_eq!(step(&mut f, 1000, A, true, false, true), Outcome { routed: true, live: true });
        assert!(step(&mut f, 60_000, A, true, false, true).routed);
        // The call ends: the normal hold applies from that moment.
        assert_eq!(step(&mut f, 61_000, A, true, false, false), Outcome { routed: true, live: false });
        assert!(step(&mut f, 62_999, A, true, false, false).routed);
        assert!(!step(&mut f, 63_000, A, true, false, false).routed);
    }

    #[test]
    fn call_hold_stops_an_idle_route_from_starting() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, false, true);
        assert!(!step(&mut f, 1000, A, true, true, true).routed);
        assert!(!step(&mut f, 60_000, A, true, true, true).routed, "focus stayed, still held");
        // The call ends with focus on the receiver: settle counts from then.
        assert!(!step(&mut f, 61_000, A, true, true, false).routed);
        assert!(!step(&mut f, 61_299, A, true, true, false).routed);
        assert!(step(&mut f, 61_300, A, true, true, false).routed);
    }

    #[test]
    fn call_hold_does_not_outlive_the_feature_switch() {
        let mut f = Follow::default();
        step(&mut f, 0, A, true, true, false);
        step(&mut f, 400, A, true, true, false);
        assert!(!step(&mut f, 500, A, false, false, true).routed);
    }

    #[test]
    fn decide_is_pure() {
        let base = Facts {
            mode: A,
            feature_on: true,
            remote_since: Some(ms(0)),
            local_since: ms(0),
            call_held: false,
            routed: false,
            now: ms(300),
        };
        assert!(decide(&base));
        assert!(!decide(&Facts { now: ms(299), ..base }));
        assert!(!decide(&Facts { call_held: true, ..base }), "held and idle stays idle");
        assert!(decide(&Facts { call_held: true, routed: true, remote_since: None, ..base }));
    }

    #[test]
    fn the_guard_needs_the_setting_and_a_call_on_either_machine() {
        use crate::calls::{CallState, Calls};
        let calls = Calls::new();
        let on = Audio::default();
        let off = Audio { call_guard: false, ..Audio::default() };
        assert!(!call_held(&on, &calls));
        calls.set_peer(CallState::new(true, ["Google Chrome".to_string()]));
        assert!(call_held(&on, &calls), "a call on the peer holds");
        assert!(!call_held(&off, &calls), "guard off");
        calls.set_peer(CallState::default());
        calls.set_local(CallState::new(true, ["Zoom".to_string()]));
        assert!(call_held(&on, &calls), "a call here holds");
    }

    #[test]
    fn a_linux_call_on_the_mac_mic_survives_focus_returning() {
        use crate::calls::{CallState, Calls};
        let (calls, audio) = (Calls::new(), Audio::default());
        let mut f = Follow::default();
        let mut at = |t: u64, remote: bool| f.update(ms(t), audio.mic_mode, true, remote, call_held(&audio, &calls));
        at(0, true);
        assert!(at(400, true).routed);
        calls.set_peer(CallState::new(true, ["Google Chrome".to_string()]));
        assert!(at(1000, false).routed, "focus returned mid-call");
        assert!(at(30_000, false).live, "and it keeps sending");
        calls.set_peer(CallState::default());
        assert!(at(31_000, false).routed, "the hold starts when the call ends");
        assert!(!at(33_000, false).routed);
    }

    #[test]
    fn report_publishes_and_clears_on_drop() {
        let tx = Arc::new(watch::channel(Routed::default()).0);
        let rx = tx.subscribe();
        let (s, m) = (Report::speakers(tx.clone()), Report::mic(tx.clone()));
        s.set(true);
        assert_eq!(*rx.borrow(), Routed { speakers: true, mic: false });
        m.set(true);
        drop(s);
        assert_eq!(*rx.borrow(), Routed { speakers: false, mic: true });
    }
}
