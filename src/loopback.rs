//! Device-free fixtures. Both endpoints use ephemeral identities and ports.
use crate::clipboard::{self, Board, Clips, Item, Recorder};
use crate::config::Features;
use crate::link::{self, Router, Tasks};
use crate::net::testing::connected_pair;
use crate::proto::{Motion, decode, dgram, stream};
use crate::{mic, source, speakers};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

struct MemoryBoard {
    local: mpsc::Receiver<Item>,
    applied: mpsc::Sender<Item>,
}

impl Board for MemoryBoard {
    async fn next_local(&mut self) -> Option<Item> {
        self.local.recv().await
    }

    async fn write(&mut self, item: &Item) -> anyhow::Result<()> {
        self.applied.send(item.clone()).await?;
        Ok(())
    }
}

fn board(
    conn: &quinn::Connection,
    router: &mut Router,
    tasks: &mut Tasks,
) -> (mpsc::Sender<Item>, mpsc::Receiver<Item>) {
    let (copy, local) = mpsc::channel(1);
    let (applied, paste) = mpsc::channel(1);
    let rec = Recorder { clips: Clips::new(10, "local"), peer: "peer".into() };
    tasks.push(tokio::spawn(clipboard::run(
        conn.clone(),
        watch::channel(Features::default()).1,
        MemoryBoard { local, applied },
        router.streams(stream::CLIPBOARD),
        rec,
    )));
    (copy, paste)
}

#[cfg(target_os = "macos")]
mod latency;

#[tokio::test]
async fn channels_share_a_pinned_connection() {
    timeout(Duration::from_secs(5), exercise()).await.expect("channel stalled");
}

async fn exercise() {
    use crate::calls::{self, CallState};
    use crate::features::{Ctx, Env};
    use crate::layout::{MonitorLayout, read_layout, write_layout};
    use crate::proto::{Msg, write_msg};

    let (a, b) = connected_pair().await;
    let (mut left, mut right) = (Router::new(), Router::new());
    let mut tasks = Tasks::default();
    let mut motion = right.datagrams(dgram::MOTION, 4);
    let mut want = right.datagrams(dgram::SPEAKERS_WANT, 4);
    let mut speakers_rx = left.datagrams(dgram::SPEAKERS, 4);
    let mut mic_rx = right.datagrams(dgram::MIC, 4);
    let mut monitors = left.streams(stream::MONITORS);
    let (copy_a, mut paste_a) = board(&a, &mut left, &mut tasks);
    let (copy_b, mut paste_b) = board(&b, &mut right, &mut tasks);
    let ctx = |conn: &quinn::Connection| Ctx {
        conn: conn.clone(),
        peer: "peer".into(),
        env: Env::fixed(Features::default(), false),
    };
    let (ca, cb) = (ctx(&a), ctx(&b));
    calls::start(&ca, &mut left, &mut tasks);
    calls::start(&cb, &mut right, &mut tasks);
    let (_l, _r) = (left.start(&a), right.start(&b));

    let (mut tx, rx) = a.open_bi().await.unwrap();
    let mut replies = tasks.control(rx);
    let enter = Msg::Enter { epoch: 7, x: 1.0, y: 2.0 };
    write_msg(&mut tx, &enter).await.unwrap();
    let (mut reply, rx) = b.accept_bi().await.unwrap();
    let mut input = tasks.control(rx);
    assert_eq!(input.recv().await.unwrap().unwrap(), enter);
    let ack = Msg::Ack { epoch: 7 };
    write_msg(&mut reply, &ack).await.unwrap();
    assert_eq!(replies.recv().await.unwrap().unwrap(), ack);

    // Interleave both directions and both stream kinds before consuming.
    let call = CallState::new(true, ["test".into()]);
    ca.env.calls.set_local(call.clone());
    let layout = MonitorLayout::single("panel", 1920, 1080);
    let mut s = link::open_stream(&b, stream::MONITORS).await.unwrap();
    write_layout(&mut s, &layout).await.unwrap();
    s.finish().unwrap();
    let text = Item::Text("sample".into());
    let png = Item::Png(include_bytes!("clipboard/fixtures/gradient-48x32.png").to_vec());
    copy_a.send(text.clone()).await.unwrap();
    copy_b.send(png.clone()).await.unwrap();
    let m = Motion { epoch: u64::MAX, seq: u64::MAX, x: 1.25, y: 2.5 };
    source::send_motion(&a, &m).unwrap();
    link::send_datagram(&a, dgram::SPEAKERS_WANT, &[1]).unwrap();
    let pcm = [37; mic::FRAME_BYTES];
    link::send_datagram(&a, dgram::MIC, &mic::encode_frame(4, 1920, &pcm)).unwrap();
    link::send_datagram(&b, dgram::SPEAKERS, &speakers::encode(9, 42, &pcm)).unwrap();

    assert_eq!(decode::<Motion>(&motion.recv().await.unwrap()).unwrap(), m);
    assert_eq!(speakers::parse_want(&want.recv().await.unwrap()), Some(true));
    assert_eq!(mic::decode_frame(&mic_rx.recv().await.unwrap()), Some(mic::Frame { seq: 4, ts: 1920, pcm: &pcm }));
    assert_eq!(speakers::parse(&speakers_rx.recv().await.unwrap()), Some((9, 42, pcm.as_slice())));
    assert_eq!(read_layout(&mut monitors.recv().await.unwrap()).await.unwrap(), layout);
    assert_eq!(paste_b.recv().await.unwrap(), text);
    assert_eq!(paste_a.recv().await.unwrap(), png);
    cb.env.calls.peer().wait_for(|state| state == &call).await.unwrap();

    for msg in [Msg::Key { code: 30, down: true }, Msg::Key { code: 30, down: false }, Msg::Leave { epoch: 7 }] {
        write_msg(&mut tx, &msg).await.unwrap();
        assert_eq!(input.recv().await.unwrap().unwrap(), msg);
    }
    tx.finish().unwrap();
    assert!(input.recv().await.is_none());
    reply.write_all(&[0, 0]).await.unwrap();
    reply.finish().unwrap();
    assert!(replies.recv().await.unwrap().unwrap_err().to_string().contains("truncated"));
    assert!(replies.recv().await.is_none());
}

mod soak;
