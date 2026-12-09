//! A small jitter buffer for 10 ms mic frames that arrive as unordered,
//! lossy datagrams. The player pops one frame per 10 ms tick.
//!
//! - Frames play in sequence order. A frame that never came is replaced by
//!   silence once a later frame is waiting, so one lost datagram costs 10 ms
//!   and does not shift the rest.
//! - Playback starts after `target` frames are queued. If the queue runs dry
//!   it waits for `target` again instead of stuttering.
//! - Drift: the Mac's audio clock and this machine's timer differ by about
//!   100 ppm. If the queue grows past `max`, the oldest frames are dropped
//!   down to `max`, which costs one short click every minute or so.
//!   (An empty queue just re-primes the same way.)
//! - A jump in sequence numbers bigger than `RESYNC` means the sender
//!   restarted; the buffer starts over.

use std::collections::BTreeMap;

use super::FRAME_BYTES;

const RESYNC: u32 = 500;

#[derive(Debug)]
pub struct Jitter {
    frames: BTreeMap<u32, Vec<u8>>,
    next: Option<u32>,
    primed: bool,
    target: usize,
    max: usize,
    /// Frames dropped as late, duplicate or overflow, for the logs.
    pub dropped: u64,
    /// Frames replaced by silence.
    pub concealed: u64,
}

fn ahead(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

impl Jitter {
    pub fn new(target: usize, max: usize) -> Self {
        Self { frames: BTreeMap::new(), next: None, primed: false, target, max, dropped: 0, concealed: 0 }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.next = None;
        self.primed = false;
    }

    pub fn push(&mut self, seq: u32, pcm: Vec<u8>) {
        let next = *self.next.get_or_insert(seq);
        let d = ahead(seq, next);
        if d.unsigned_abs() > RESYNC {
            self.clear();
            self.next = Some(seq);
        } else if d < 0 {
            self.dropped += 1;
            return;
        }
        if self.frames.insert(seq, pcm).is_some() {
            self.dropped += 1;
        }
        while self.frames.len() > self.max {
            // Oldest by sequence, which is not key order across a wrap.
            let next = self.next.unwrap_or(seq);
            let oldest = *self.frames.keys().min_by_key(|k| ahead(**k, next)).expect("non-empty");
            self.frames.remove(&oldest);
            self.dropped += 1;
            self.next =
                Some(self.frames.keys().copied().min_by_key(|k| ahead(*k, next)).unwrap_or(oldest.wrapping_add(1)));
        }
    }

    /// The next 10 ms of audio, or `None` while priming or after an underrun.
    pub fn pop(&mut self) -> Option<Vec<u8>> {
        if !self.primed {
            if self.frames.len() < self.target {
                return None;
            }
            self.primed = true;
        }
        let next = self.next?;
        if let Some(f) = self.frames.remove(&next) {
            self.next = Some(next.wrapping_add(1));
            return Some(f);
        }
        if self.frames.is_empty() {
            self.primed = false;
            return None;
        }
        self.concealed += 1;
        self.next = Some(next.wrapping_add(1));
        Some(vec![0; FRAME_BYTES])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(n: u8) -> Vec<u8> {
        vec![n; FRAME_BYTES]
    }

    #[test]
    fn waits_for_target_then_plays_in_order() {
        let mut j = Jitter::new(3, 10);
        j.push(1, f(1));
        j.push(3, f(3));
        assert!(j.pop().is_none(), "not primed with two frames");
        j.push(2, f(2));
        assert_eq!(j.pop().unwrap()[0], 1);
        assert_eq!(j.pop().unwrap()[0], 2);
        assert_eq!(j.pop().unwrap()[0], 3);
        assert!(j.pop().is_none(), "underrun re-primes");
    }

    #[test]
    fn lost_frame_becomes_silence_and_late_frame_is_dropped() {
        let mut j = Jitter::new(2, 10);
        j.push(0, f(1));
        j.push(2, f(3));
        j.push(3, f(4));
        assert_eq!(j.pop().unwrap()[0], 1);
        assert_eq!(j.pop().unwrap()[0], 0, "gap filled with silence");
        assert_eq!(j.concealed, 1);
        j.push(1, f(2));
        assert_eq!(j.dropped, 1, "frame 1 arrived after its slot played");
        assert_eq!(j.pop().unwrap()[0], 3);
    }

    #[test]
    fn overflow_drops_oldest_down_to_max() {
        let mut j = Jitter::new(2, 4);
        for i in 0..8 {
            j.push(i, f(i as u8 + 1));
        }
        assert_eq!(j.len(), 4);
        assert_eq!(j.pop().unwrap()[0], 5, "frames 1..4 dropped, newest kept");
    }

    #[test]
    fn sequence_wraps_and_sender_restart_resyncs() {
        let mut j = Jitter::new(2, 10);
        j.push(u32::MAX, f(1));
        j.push(0, f(2));
        assert_eq!(j.pop().unwrap()[0], 1);
        assert_eq!(j.pop().unwrap()[0], 2);
        j.push(100_000, f(9));
        j.push(100_001, f(8));
        assert_eq!(j.pop().unwrap()[0], 9, "a big jump starts over");
    }

    #[test]
    fn hostile_sequence_numbers_do_not_panic() {
        let mut j = Jitter::new(1, 4);
        j.push(0, f(1));
        j.push(0x8000_0000, f(2)); // i32::MIN apart
        j.push(u32::MAX / 2, f(3));
        assert!(j.len() >= 1);
    }

    #[test]
    fn duplicate_is_counted() {
        let mut j = Jitter::new(1, 10);
        j.push(5, f(1));
        j.push(5, f(1));
        assert_eq!(j.dropped, 1);
        assert_eq!(j.len(), 1);
    }
}
