//! Mic channel: the Mac's microphone feeds a virtual "Seam mic" source on the
//! receiving (Linux) machine.
//!
//! Off by default (`features.mic`), so it never fights another tool, such as
//! Lan Mic, for the default input. `[audio] mic_mode` says how it switches
//! (the policy lives in `audio`, on the Mac):
//!
//! - `auto` (default): `capture` records the default input at 48 kHz mono,
//!   10 ms at a time, and sends each frame as a `proto::dgram::MIC` datagram.
//!   Capture starts only after focus has stayed on the receiver for `SETTLE`,
//!   so quick crossings never light the macOS mic indicator. It stops `HOLD`
//!   after focus returns, so a glance back does not cut a call and restart
//!   the device; frames are not sent during the hold.
//! - `manual`: the mic switch alone decides. While it is on the Mac captures
//!   and sends whatever the focus, and the macOS mic indicator stays lit.
//!
//! The Linux side (sink) does not look at focus: it plays frames through a
//! jitter buffer into a virtual source and routes it per `engine` and `route`
//! while PCM arrives, and ends the route 2 s after the PCM stops.
//!
//! Test switches (both are environment variables):
//! - `SEAM_MIC_NO_DEFAULT=1`: the receiver never changes the default input or
//!   moves recording streams. Audio still flows, so it can be recorded from
//!   `seam_mic` directly.
//! - `SEAM_MIC_FORCE_ACTIVE_FILE=<path>` (Mac): replaces `env.remote_active`
//!   for the Mac's audio policy. It reads as true while the file exists. This
//!   drives the channels under `run --no-input`, where focus never moves.
//!   Create or remove the file to move "focus".
//! - `SEAM_CALL_FORCE_FILE=<path>` (either machine): while the file exists,
//!   call detection also reports a call from an app named "test-call". It
//!   ends 3 s after the file is removed, like a real call.
//! - `SEAM_MIC_DEVICE=<name or id>` (Mac): record from this device instead of
//!   the default input. It also lifts the refusal of BlackHole, which is
//!   refused as a default because it carries received audio (feedback loop).

use crate::features::Ctx;
use crate::link::{Router, Tasks};

#[cfg(target_os = "macos")]
mod capture;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod engine;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod jitter;
#[cfg(target_os = "linux")]
mod linux;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod route;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const RATE: u32 = 48_000;
/// Samples per datagram: 10 ms.
pub const FRAME_SAMPLES: usize = 480;
pub const FRAME_BYTES: usize = FRAME_SAMPLES * 2;
/// seq (u32, big endian) + timestamp in sample frames since capture start
/// (u32, wraps).
const HEADER: usize = 8;

/// A decoded mic datagram (without the tag byte).
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub struct Frame<'a> {
    pub seq: u32,
    /// Capture position in 48 kHz sample frames. Used for diagnostics.
    pub ts: u32,
    /// Mono s16le PCM at 48 kHz.
    pub pcm: &'a [u8],
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn encode_frame(seq: u32, ts: u32, pcm: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(HEADER + pcm.len());
    b.extend_from_slice(&seq.to_be_bytes());
    b.extend_from_slice(&ts.to_be_bytes());
    b.extend_from_slice(pcm);
    b
}

/// `None` unless this is real audio: a full header, then exactly one
/// frame of audio.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub fn decode_frame(b: &[u8]) -> Option<Frame<'_>> {
    if b.len() <= HEADER {
        return None;
    }
    let pcm = &b[HEADER..];
    if pcm.len() != FRAME_BYTES {
        return None;
    }
    Some(Frame {
        seq: u32::from_be_bytes(b[0..4].try_into().ok()?),
        ts: u32::from_be_bytes(b[4..8].try_into().ok()?),
        pcm,
    })
}

/// Linux daemon start: undo a route a crashed run left behind.
#[cfg(target_os = "linux")]
pub fn startup() {
    linux::startup();
}

/// Registers the mic channel for this connection.
pub fn start(ctx: &Ctx, router: &mut Router, tasks: &mut Tasks) {
    #[cfg(target_os = "macos")]
    {
        let _ = &router;
        let remote = crate::audio::remote_watch(ctx, tasks);
        tasks.push(tokio::spawn(capture::run(ctx.clone(), remote)));
    }
    #[cfg(target_os = "linux")]
    {
        let rx = router.datagrams(crate::proto::dgram::MIC, 64);
        let _ = &tasks;
        tasks.push(tokio::spawn(linux::run(ctx.clone(), rx)));
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (ctx, router, tasks);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_datagrams_decode_or_are_refused() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid = encode_frame(9, 4320, &[1u8; FRAME_BYTES]);
        let mut rng = Rng::new(7);
        for _ in 0..ROUNDS {
            for b in [rng.bytes(1100), rng.mutate(&valid)] {
                if let Some(f) = decode_frame(&b) {
                    assert_eq!(f.pcm.len(), FRAME_BYTES);
                }
            }
        }
    }

    #[test]
    fn frame_round_trips_and_stays_small() {
        let pcm = vec![7u8; FRAME_BYTES];
        let b = encode_frame(9, 4320, &pcm);
        assert!(1 + b.len() < 1100);
        assert_eq!(decode_frame(&b), Some(Frame { seq: 9, ts: 4320, pcm: &pcm }));
    }

    #[test]
    fn bad_frames_are_not_audio() {
        assert!(decode_frame(&[]).is_none());
        assert!(decode_frame(&[0; 8]).is_none(), "header only");
        assert!(decode_frame(&encode_frame(0, 0, &[1, 2, 3])).is_none(), "odd length");
        assert!(decode_frame(&encode_frame(0, 0, &vec![0; FRAME_BYTES + 2])).is_none(), "too big");
        assert!(decode_frame(&encode_frame(0, 0, &vec![0; FRAME_BYTES - 2])).is_none(), "short");
    }
}
