//! Speakers channel: the Linux box's audio plays on the Mac's current output.
//!
//! The Linux machine (sink role) creates a null sink named "Seam: Mac
//! speakers", makes it the default and captures its monitor. It sends the PCM
//! as 5 ms datagrams. The Mac (source role) runs a jitter buffer with drift
//! correction and plays the audio through the default output device.
//!
//! Wire format of a `proto::dgram::SPEAKERS` datagram (after the tag byte):
//!
//! ```text
//! seq: u32 LE         counts chunks, wraps
//! capture_us: u64 LE  sender wall clock (unix microseconds) at capture
//! pcm: 240 frames of interleaved s16le stereo at 48 kHz (960 bytes)
//! ```
//!
//! The datagram is 973 bytes with the tag, under the roughly 1200 byte limit
//! of a Tailscale path. PCM is sent raw (1.5 Mbit/s): it adds no codec latency
//! and no dependency, and the link is a LAN or tailnet. Opus could cut the
//! rate tenfold if this ever needs to cross a slow link.

use crate::features::Ctx;
use crate::link::{Router, Tasks};

mod jitter;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "linux")]
mod sysaudio;

/// Bytes of header before the PCM.
const HEADER: usize = 12;
/// PCM bytes in one datagram: 240 frames of s16 stereo.
const CHUNK_BYTES: usize = 960;

/// Splits a datagram payload into (seq, capture time, pcm bytes).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
pub(crate) fn parse(b: &[u8]) -> Option<(u32, u64, &[u8])> {
    if b.len() <= HEADER {
        return None;
    }
    let pcm = &b[HEADER..];
    if pcm.len() != CHUNK_BYTES {
        return None;
    }
    let seq = u32::from_le_bytes(b[0..4].try_into().ok()?);
    let ts = u64::from_le_bytes(b[4..12].try_into().ok()?);
    Some((seq, ts, pcm))
}

#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
pub(crate) fn encode(seq: u32, capture_us: u64, pcm: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER + pcm.len());
    v.extend_from_slice(&seq.to_le_bytes());
    v.extend_from_slice(&capture_us.to_le_bytes());
    v.extend_from_slice(pcm);
    v
}

/// The routing switch is exactly one boolean byte. A malformed request
/// must never move the receiving machine's audio.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn parse_want(bytes: &[u8]) -> Option<bool> {
    match bytes {
        [0] => Some(false),
        [1] => Some(true),
        _ => None,
    }
}

/// Registers the channel for this connection.
#[cfg(target_os = "linux")]
pub fn start(ctx: &Ctx, router: &mut Router, tasks: &mut Tasks) {
    let want = router.datagrams(crate::proto::dgram::SPEAKERS_WANT, 16);
    tasks.push(tokio::spawn(linux::run(ctx.clone(), want)));
}

#[cfg(target_os = "macos")]
pub fn start(ctx: &Ctx, router: &mut Router, tasks: &mut Tasks) {
    let rx = router.datagrams(crate::proto::dgram::SPEAKERS, 512);
    let remote = crate::audio::remote_watch(ctx, tasks);
    tasks.push(tokio::spawn(mac::run(ctx.clone(), rx, remote)));
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn start(_: &Ctx, _: &mut Router, _: &mut Tasks) {}

/// Called as each runtime thread starts: keeps audio timing steady on a busy Mac.
#[cfg(target_os = "macos")]
pub fn boost_current_thread() {
    mac::boost_current_thread();
}

/// Undoes what a crashed run left behind (default sink, null sink module).
/// Call once at process start, before any connection.
#[cfg(target_os = "linux")]
pub fn recover_stale() {
    linux::recover_stale();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_switch_bytes_cannot_enable_playback() {
        use crate::fuzz::{ROUNDS, Rng};
        let mut rng = Rng::new(23);
        for _ in 0..ROUNDS {
            for b in [rng.bytes(32), rng.mutate(&[1]), rng.mutate(&[0])] {
                assert_eq!(parse_want(&b) == Some(true), b == [1]);
                assert_eq!(parse_want(&b) == Some(false), b == [0]);
            }
        }
    }

    #[test]
    fn random_datagrams_parse_or_are_refused() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid = encode(41, 1_700_000_000_123_456, &[7u8; CHUNK_BYTES]);
        let mut rng = Rng::new(6);
        for _ in 0..ROUNDS {
            for b in [rng.bytes(1100), rng.mutate(&valid)] {
                if let Some((_, _, pcm)) = parse(&b) {
                    assert_eq!(pcm.len(), CHUNK_BYTES);
                }
            }
        }
    }

    #[test]
    fn datagram_round_trips_and_fits() {
        let pcm = vec![7u8; 960];
        let b = encode(41, 1_700_000_000_123_456, &pcm);
        assert!(b.len() < 1100);
        assert_eq!(parse(&b), Some((41, 1_700_000_000_123_456, &pcm[..])));
        assert_eq!(parse(&b[..HEADER]), None);
        assert_eq!(parse(&b[..HEADER + 3]), None);
        // Exactly one chunk, no more and no less.
        assert_eq!(parse(&encode(1, 2, &[0u8; 964])), None);
        assert_eq!(parse(&encode(1, 2, &[0u8; 956])), None);
    }
}
