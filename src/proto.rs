//! Wire messages. Control messages travel on one reliable QUIC stream, framed
//! as a 4-byte big-endian length plus a postcard body. Pointer motion travels
//! as QUIC datagrams so a lost packet never delays newer positions. Other
//! channels use tagged datagrams and unidirectional streams (see `link`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PROTO_VERSION: u16 = 3;
pub const ALPN: &[u8] = b"seam/1";
const MAX_FRAME: usize = 64 * 1024;

/// First byte of every datagram.
pub mod dgram {
    pub const MOTION: u8 = 0;
    /// Receiving machine's audio, played on the Mac.
    pub const SPEAKERS: u8 = 1;
    /// Mac mic audio, fed to the receiving machine's virtual mic.
    pub const MIC: u8 = 2;
    /// The Mac's speakers switch, one byte (1 on, 0 off). Sent on change and
    /// every second; the receiving machine routes audio only while it hears it.
    pub const SPEAKERS_WANT: u8 = 3;
    /// Each side's call state (an app recording a real mic), sent on change
    /// and every second. See `calls`.
    pub const CALL_STATE: u8 = 4;
}

/// First byte of every unidirectional stream.
pub mod stream {
    pub const CLIPBOARD: u8 = 1;
    /// Receiver's monitor layout snapshot (`layout::MonitorLayout`, postcard).
    pub const MONITORS: u8 = 2;
}

/// Messages on the reliable control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    Hello {
        proto: u16,
        name: String,
    },
    /// Sent by the receiving machine: the logical size of its screen layout.
    Screen {
        width: u32,
        height: u32,
    },
    /// The source hands input to the receiver, starting at (x, y).
    Enter {
        epoch: u64,
        x: f64,
        y: f64,
    },
    Ack {
        epoch: u64,
    },
    /// The source takes input back. The receiver releases everything it holds.
    Leave {
        epoch: u64,
    },
    /// Linux evdev key code.
    Key {
        code: u16,
        down: bool,
    },
    /// Linux evdev button code. Carries the pointer position so a click lands
    /// where the latest motion put the cursor, even if a datagram was lost.
    Button {
        code: u16,
        down: bool,
        x: f64,
        y: f64,
    },
    /// Scroll in Wayland axis units (positive dy scrolls down). `discrete`
    /// holds wheel notches for a physical wheel, 0 for a trackpad.
    Scroll {
        dx: f64,
        dy: f64,
        discrete_x: i32,
        discrete_y: i32,
    },
    /// A trackpad scroll (including momentum) ended.
    ScrollStop,
    ReleaseAll,
    Heartbeat,
    /// Sent by the receiver: it released everything and wants the source to
    /// take input back (the escape combo, `seam release`, or a control
    /// client's force_local). The source answers like its own hotkey.
    TakeBack {
        epoch: u64,
    },
    /// Mac listeners reply with this instead of Screen. The dialer then
    /// sends its own snapshot. Linux peers continue to see only v3 frames.
    MacScreen {
        layout: crate::layout::MonitorLayout,
        input: bool,
    },
    MacRepeat {
        code: u16,
    },
}

/// Pointer motion datagram, absolute in the receiver's layout.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Motion {
    pub epoch: u64,
    pub seq: u64,
    pub x: f64,
    pub y: f64,
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(postcard::to_allocvec(value)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    Ok(postcard::from_bytes(bytes)?)
}

pub async fn write_msg<W: AsyncWriteExt + Unpin>(w: &mut W, msg: &Msg) -> Result<()> {
    let body = encode(msg)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame).await?;
    Ok(())
}

/// Returns `None` on a clean end of stream.
pub async fn read_msg<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<Option<Msg>> {
    let mut len = [0u8; 4];
    let n = r.read(&mut len).await?;
    if n == 0 {
        return Ok(None);
    }
    r.read_exact(&mut len[n..]).await.context("truncated frame length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame of {len} bytes exceeds the {MAX_FRAME} byte limit");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context("truncated frame")?;
    Ok(Some(decode(&body)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip() {
        let msgs = vec![
            Msg::Hello { proto: PROTO_VERSION, name: "mac".into() },
            Msg::Enter { epoch: 3, x: 0.0, y: 540.5 },
            Msg::Key { code: 30, down: true },
            Msg::Button { code: 272, down: false, x: 10.0, y: 20.0 },
            Msg::Scroll { dx: 0.0, dy: -15.0, discrete_x: 0, discrete_y: -1 },
            Msg::ReleaseAll,
            Msg::TakeBack { epoch: 7 },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_msg(&mut buf, m).await.unwrap();
        }
        let mut r = buf.as_slice();
        for m in &msgs {
            assert_eq!(read_msg(&mut r).await.unwrap().as_ref(), Some(m));
        }
        assert_eq!(read_msg(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_eof_between_frames_is_clean() {
        let mut frame = vec![];
        write_msg(&mut frame, &Msg::Heartbeat).await.unwrap();
        for n in 1..frame.len() {
            assert!(read_msg(&mut &frame[..n]).await.is_err(), "truncated at byte {n}");
        }
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let mut buf = ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec();
        buf.extend(std::iter::repeat_n(0u8, 8));
        assert!(read_msg(&mut buf.as_slice()).await.is_err());
    }

    /// Hostile bytes never panic the decoders, and a frame header never
    /// makes `read_msg` allocate past its limit.
    #[tokio::test]
    async fn random_bytes_never_panic_the_decoders() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid: Vec<Vec<u8>> = [
            Msg::Hello { proto: PROTO_VERSION, name: "mac".into() },
            Msg::Enter { epoch: 3, x: 0.0, y: 540.5 },
            Msg::Key { code: 30, down: true },
            Msg::Button { code: 272, down: false, x: 10.0, y: 20.0 },
            Msg::Scroll { dx: 0.0, dy: -15.0, discrete_x: 0, discrete_y: -1 },
            Msg::TakeBack { epoch: 7 },
        ]
        .iter()
        .map(|m| encode(m).unwrap())
        .collect();
        let motion = encode(&Motion { epoch: 1, seq: 2, x: 3.0, y: 4.0 }).unwrap();
        let mut rng = Rng::new(1);
        for _ in 0..ROUNDS {
            let noise = rng.bytes(64);
            let pick = rng.below(valid.len());
            let near = rng.mutate(&valid[pick]);
            for b in [&noise, &near] {
                let _ = decode::<Msg>(b);
                let _ = decode::<Motion>(b);
            }
            let _ = decode::<Motion>(&rng.mutate(&motion));
            // A framed stream: random length prefixes, random bodies.
            let mut stream = Vec::new();
            for _ in 0..3 {
                let body = if rng.below(2) == 0 { rng.bytes(32) } else { rng.mutate(&near) };
                let len = if rng.below(4) == 0 { rng.u32() } else { body.len() as u32 };
                stream.extend_from_slice(&len.to_be_bytes());
                stream.extend_from_slice(&body);
            }
            let mut r = stream.as_slice();
            for _ in 0..3 {
                match read_msg(&mut r).await {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    #[test]
    fn motion_round_trips() {
        let m = Motion { epoch: 1, seq: 99, x: 1.5, y: 2.5 };
        assert_eq!(decode::<Motion>(&encode(&m).unwrap()).unwrap(), m);
    }
}
