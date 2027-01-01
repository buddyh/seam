//! Clipboard sync. Every shared item goes on its own unidirectional stream:
//!
//! ```text
//! tag (CLIPBOARD) | kind u8 | seq u64 BE | len u32 BE | payload (len bytes)
//! ```
//!
//! `kind` 0 is UTF-8 text. Kind 1 is a PNG image. An older peer logs and
//! ignores a kind it does not know. `seq` counts the sender's items on this
//! connection. Streams can arrive out of order, so a receiver drops any item
//! whose `seq` is not newer than the last one it applied.
//!
//! What is shared, and what is not:
//!
//! - Text up to [`MAX_TEXT`] bytes and PNG images up to [`max_image`] bytes
//!   (32 MiB, or `SEAM_CLIPBOARD_MAX_IMAGE_MIB`). Bigger items are skipped
//!   with a log line that carries the size. Contents are never logged. The
//!   receiver checks the length in the header against its own cap before it
//!   allocates anything, and checks the PNG signature before it applies an
//!   image. Peers that disagree on the image cap simply skip each other's
//!   large items.
//! - When the clipboard holds both text and an image, the type the source
//!   lists first wins. A macOS screenshot or a Wayland `grim | wl-copy` holds
//!   only an image, so it is sent as an image. Copying a spreadsheet range
//!   lists text before its picture, so it is sent as text. TIFF on macOS is
//!   converted to PNG before it is sent. Only one item is sent per change.
//!   Images land on the other side as PNG only; macOS apps paste PNG fine.
//! - Password-manager items (concealed, transient and auto-generated types on
//!   macOS, `x-kde-passwordManagerHint` on Wayland) are never read or sent.
//! - An item that arrived from the peer is never sent back. The platform
//!   boards own that: each one remembers the change its own write caused.
//! - When the connection comes up, the current clipboard is not sent unless it
//!   changed since the last item this process handled. The first connection
//!   of a process only sets the baseline. While the feature is off, local
//!   changes are still consumed and dropped, so turning it on never sends
//!   something copied earlier.
//!
//! All Mac connections subscribe to one pasteboard reader. Only local copies
//! fan out. Incoming writes are serialized and never relayed to another peer.
//!
//! Every item sent or applied is also recorded in the clipboard history (see
//! [`history`]), which the control API lists and copies back.

use anyhow::{Context, Result, bail};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::config::Features;
use crate::link;
use crate::proto::stream::CLIPBOARD;

pub mod history;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;

pub use history::Clips;

/// Largest text item we send or accept, in bytes.
pub const MAX_TEXT: usize = 1 << 20;
/// Default cap for an image item, in bytes.
const DEFAULT_MAX_IMAGE: usize = 32 << 20;
/// A text transfer that stalls this long is abandoned.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);
/// An image transfer may take longer on a slow link.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest image item we send or accept, in bytes. Read once from
/// `SEAM_CLIPBOARD_MAX_IMAGE_MIB`.
pub fn max_image() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let mib = std::env::var("SEAM_CLIPBOARD_MAX_IMAGE_MIB").ok().and_then(|v| v.parse::<usize>().ok());
        // The wire length is a u32, so stay well under 4 GiB.
        mib.map_or(DEFAULT_MAX_IMAGE, |m| m.clamp(1, 256) << 20)
    })
}

const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// Whether these bytes start like a PNG file.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&PNG_SIGNATURE)
}

/// Inbound items read at once. Others wait, so a flood cannot pile up in memory.
const MAX_INBOUND: usize = 2;
/// Inbound images held at once. Text has its own permits, so a big image in
/// flight never makes text wait. A permit is held until the item is applied
/// or dropped, so memory is bounded by `MAX_INBOUND` texts and one image.
const MAX_INBOUND_IMAGES: usize = 1;

/// Inbound permits, one pool per kind of item.
#[derive(Clone)]
struct Inbound {
    text: Arc<Semaphore>,
    image: Arc<Semaphore>,
}

impl Inbound {
    fn new() -> Self {
        Self { text: Arc::new(Semaphore::new(MAX_INBOUND)), image: Arc::new(Semaphore::new(MAX_INBOUND_IMAGES)) }
    }
}

const KIND_TEXT: u8 = 0;
const KIND_PNG: u8 = 1;
/// kind (1) + seq (8) + len (4)
const HEADER_LEN: usize = 13;

/// One clipboard item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Text(String),
    /// A PNG file, signature checked.
    Png(Vec<u8>),
}

impl Item {
    fn kind(&self) -> u8 {
        match self {
            Item::Text(_) => KIND_TEXT,
            Item::Png(_) => KIND_PNG,
        }
    }

    fn payload(&self) -> &[u8] {
        match self {
            Item::Text(t) => t.as_bytes(),
            Item::Png(b) => b,
        }
    }

    /// Size in bytes on the wire after the header.
    pub(crate) fn len(&self) -> usize {
        self.payload().len()
    }

    fn limit(&self) -> usize {
        match self {
            Item::Text(_) => MAX_TEXT,
            Item::Png(_) => max_image(),
        }
    }

    fn timeout(&self) -> Duration {
        match self {
            Item::Text(_) => TRANSFER_TIMEOUT,
            Item::Png(_) => IMAGE_TIMEOUT,
        }
    }

    fn header(&self, seq: u64) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[0] = self.kind();
        h[1..9].copy_from_slice(&seq.to_be_bytes());
        h[9..].copy_from_slice(&(self.len() as u32).to_be_bytes());
        h
    }
}

/// The system clipboard on this machine.
pub trait Board: Send + 'static {
    /// Waits for the next local change worth sharing. Password-manager items,
    /// our own writes and empty clipboards never show up here. Must be cancel
    /// safe. `None` means the board is gone and the channel should stop.
    fn next_local(&mut self) -> impl Future<Output = Option<Item>> + Send;

    /// Replaces the clipboard with an item from the peer. The board must not
    /// report this write from `next_local`.
    fn write(&mut self, item: &Item) -> impl Future<Output = Result<()>> + Send;
}

/// Where the channel records what it shares.
#[derive(Clone)]
pub struct Recorder {
    pub clips: Arc<Clips>,
    /// The peer's name, the source of the items it sends.
    pub peer: String,
}

/// How the history puts an item back on this machine's clipboard: written
/// as another app would, so the board reports it as a local change and it
/// syncs like any copy. Tests never touch a real clipboard.
#[cfg(not(test))]
fn platform_writer() -> history::Writer {
    Arc::new(|item| {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            return tokio::task::spawn_blocking(move || mac::set(&item)).await?;
            #[cfg(target_os = "linux")]
            return linux::set(&item).await;
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let _ = item;
                bail!("no clipboard on this platform")
            }
        })
    })
}

#[cfg(test)]
fn platform_writer() -> history::Writer {
    Arc::new(|_| Box::pin(async { bail!("tests never write the real clipboard") }))
}

/// Opens this machine's clipboard and runs the channel until the connection
/// ends. A clipboard that cannot be opened is logged and the channel stays off.
pub async fn run_platform(
    conn: quinn::Connection,
    features: watch::Receiver<Features>,
    streams: mpsc::Receiver<quinn::RecvStream>,
    rec: Recorder,
) {
    #[cfg(target_os = "macos")]
    let board = mac::Subscription::open();
    #[cfg(target_os = "linux")]
    let board = linux::WaylandBoard::open().await;
    match board {
        Ok(board) => run(conn, features, board, streams, rec).await,
        Err(e) => warn!("clipboard unavailable: {e:#}"),
    }
}

/// The channel: local changes go out, peer items come in, and both are
/// recorded in the history. Ends when the board is gone. The caller aborts it
/// when the connection ends.
pub async fn run<B: Board>(
    conn: quinn::Connection,
    features: watch::Receiver<Features>,
    mut board: B,
    mut streams: mpsc::Receiver<quinn::RecvStream>,
    rec: Recorder,
) {
    let enabled = move || features.borrow().clipboard;
    // Readers and senders in one set; dropping it aborts both.
    let mut jobs: JoinSet<Option<(u64, Item, OwnedSemaphorePermit)>> = JoinSet::new();
    let inbound = Inbound::new();
    let mut seq = 0u64;
    let mut image_send: Option<tokio::task::AbortHandle> = None;
    let mut applied: Option<u64> = None;
    loop {
        tokio::select! {
            local = board.next_local() => {
                let Some(item) = local else { return };
                if !enabled() {
                    continue;
                }
                if item.len() > item.limit() {
                    info!(bytes = item.len(), max = item.limit(), "clipboard item too large, not sent");
                    continue;
                }
                rec.clips.record_local(&item);
                seq += 1;
                let (conn, n) = (conn.clone(), seq);
                let is_image = matches!(item, Item::Png(_));
                let send = jobs.spawn(async move {
                    match tokio::time::timeout(item.timeout(), send_item(&conn, n, &item)).await {
                        Ok(Ok(())) => debug!(seq = n, bytes = item.len(), "clipboard sent"),
                        Ok(Err(e)) => warn!("clipboard send failed: {e:#}"),
                        Err(_) => warn!("clipboard send timed out"),
                    }
                    None
                });
                if is_image {
                    // One image in flight: the newest copy wins.
                    if let Some(old) = image_send.replace(send) {
                        old.abort();
                    }
                }
            }
            stream = streams.recv() => {
                let Some(s) = stream else { return };
                let inbound = inbound.clone();
                jobs.spawn(async move {
                    match read_item(s, &inbound).await {
                        Ok(got) => got,
                        Err(e) => {
                            warn!("clipboard receive failed: {e:#}");
                            None
                        }
                    }
                });
            }
            Some(done) = jobs.join_next(), if !jobs.is_empty() => {
                let Ok(Some((n, item, _permit))) = done else { continue };
                if !enabled() {
                    continue;
                }
                if applied.is_some_and(|a| n <= a) {
                    debug!(seq = n, "stale clipboard item dropped");
                    continue;
                }
                applied = Some(n);
                match board.write(&item).await {
                    Ok(()) => {
                        debug!(seq = n, bytes = item.len(), "clipboard applied");
                        rec.clips.record_peer(&item, &rec.peer);
                    }
                    Err(e) => warn!("clipboard write failed: {e:#}"),
                }
            }
        }
    }
}

async fn send_item(conn: &quinn::Connection, seq: u64, item: &Item) -> Result<()> {
    let mut s = link::open_stream(conn, CLIPBOARD).await?;
    s.write_all(&item.header(seq)).await?;
    s.write_all(item.payload()).await?;
    s.finish()?;
    // Wait until the peer has the bytes, so a dropped connection is an error here.
    s.stopped().await?;
    Ok(())
}

/// Reads one item. `Ok(None)` means a kind we do not handle or an item over
/// the limit; both are logged and the stream is refused.
async fn read_item(mut s: quinn::RecvStream, inbound: &Inbound) -> Result<Option<(u64, Item, OwnedSemaphorePermit)>> {
    let mut h = [0u8; HEADER_LEN];
    tokio::time::timeout(TRANSFER_TIMEOUT, s.read_exact(&mut h)).await.context("header timed out")??;
    let kind = h[0];
    let seq = u64::from_be_bytes(h[1..9].try_into()?);
    let len = u32::from_be_bytes(h[9..].try_into()?) as usize;
    let limit = match kind {
        KIND_TEXT => MAX_TEXT,
        KIND_PNG => max_image(),
        _ => {
            debug!(kind, "clipboard item of an unknown kind ignored");
            let _ = s.stop(0u32.into());
            return Ok(None);
        }
    };
    if len > limit {
        info!(bytes = len, max = limit, "clipboard item too large, refused");
        let _ = s.stop(1u32.into());
        return Ok(None);
    }
    // Wait for room only now, after the header says which pool to use. The
    // permit travels with the item until it is applied or dropped.
    let pool = if kind == KIND_PNG { &inbound.image } else { &inbound.text };
    let permit = pool.clone().acquire_owned().await?;
    let wait = if kind == KIND_PNG { IMAGE_TIMEOUT } else { TRANSFER_TIMEOUT };
    let mut buf = vec![0u8; len];
    tokio::time::timeout(wait, s.read_exact(&mut buf)).await.context("body timed out")??;
    if kind == KIND_PNG {
        if !is_png(&buf) {
            bail!("clipboard image is not a PNG");
        }
        return Ok(Some((seq, Item::Png(buf), permit)));
    }
    match String::from_utf8(buf) {
        Ok(t) => Ok(Some((seq, Item::Text(t), permit))),
        Err(_) => bail!("clipboard text is not UTF-8"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::testing::connected_pair;
    use std::sync::{Arc, Mutex};

    /// An in-memory board. `local` feeds `next_local`; writes are recorded.
    struct Fake {
        local: mpsc::UnboundedReceiver<Item>,
        written: Arc<Mutex<Vec<Item>>>,
    }

    impl Board for Fake {
        async fn next_local(&mut self) -> Option<Item> {
            self.local.recv().await
        }

        async fn write(&mut self, item: &Item) -> Result<()> {
            self.written.lock().unwrap().push(item.clone());
            Ok(())
        }
    }

    struct Side {
        copy: mpsc::UnboundedSender<Item>,
        written: Arc<Mutex<Vec<Item>>>,
        clips: Arc<Clips>,
        _task: tokio::task::JoinHandle<()>,
    }

    /// One end of the channel. Its history calls this machine "here" and
    /// the peer "there".
    fn side(conn: quinn::Connection, features: watch::Receiver<Features>) -> Side {
        let (copy, local) = mpsc::unbounded_channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut router = link::Router::new();
        let streams = router.streams(CLIPBOARD);
        let tasks = router.start(&conn);
        let board = Fake { local, written: written.clone() };
        let clips = Clips::new(history::DEFAULT_LIMIT, "here");
        let rec = Recorder { clips: clips.clone(), peer: "there".into() };
        let task = tokio::spawn(async move {
            let _tasks = tasks;
            run(conn, features, board, streams, rec).await;
        });
        Side { copy, written, clips, _task: task }
    }

    /// The history as (kind, source, local, preview) rows, newest first.
    fn rows(clips: &Clips) -> Vec<(String, String, bool, String)> {
        let list = clips.list();
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let s = |k: &str| e[k].as_str().unwrap_or_default().to_string();
                (s("kind"), s("source"), e["local"] == true, s("preview"))
            })
            .collect()
    }

    fn row(kind: &str, source: &str, local: bool, preview: &str) -> (String, String, bool, String) {
        (kind.into(), source.into(), local, preview.into())
    }

    #[tokio::test]
    async fn history_records_what_was_sent_and_applied() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        sa.copy.send(text("from a")).unwrap();
        settle().await;
        sb.copy.send(Item::Png(fake_png(1000))).unwrap();
        settle().await;
        assert_eq!(rows(&sa.clips), vec![row("png", "there", false, ""), row("text", "here", true, "from a")]);
        assert_eq!(rows(&sb.clips), vec![row("png", "here", true, ""), row("text", "there", false, "from a")]);
        let png_id = sa.clips.list()["items"][0]["id"].as_u64().unwrap();
        assert_eq!(sa.clips.get(png_id).unwrap().item, Item::Png(fake_png(1000)));
    }

    #[tokio::test]
    async fn history_skips_what_was_not_shared() {
        let (a, b) = connected_pair().await;
        let (tx, rx) = watch::channel(Features { clipboard: false, ..Features::default() });
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, rx), side(b, on));
        // Off on this side: not sent, so not recorded on either side.
        sa.copy.send(text("while off")).unwrap();
        // Off on this side: what the peer sends is not applied here.
        sb.copy.send(text("to an off side")).unwrap();
        settle().await;
        assert!(rows(&sa.clips).is_empty());
        assert_eq!(rows(&sb.clips), vec![row("text", "here", true, "to an off side")]);
        tx.send_modify(|f| f.clipboard = true);
        // Too large to send: not recorded.
        sa.copy.send(Item::Text("x".repeat(MAX_TEXT + 1))).unwrap();
        settle().await;
        assert!(rows(&sa.clips).is_empty());
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    fn text(s: &str) -> Item {
        Item::Text(s.into())
    }

    #[tokio::test]
    async fn text_goes_both_ways() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        sa.copy.send(text("from a")).unwrap();
        sb.copy.send(text("from b \u{1F600} \u{00e9}")).unwrap();
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![text("from a")]);
        assert_eq!(*sa.written.lock().unwrap(), vec![text("from b \u{1F600} \u{00e9}")]);
    }

    #[tokio::test]
    async fn size_cap_skips_and_next_item_still_flows() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        sa.copy.send(Item::Text("x".repeat(MAX_TEXT + 1))).unwrap();
        sa.copy.send(Item::Text("y".repeat(MAX_TEXT))).unwrap();
        settle().await;
        let got = sb.written.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].len(), MAX_TEXT);
    }

    #[tokio::test]
    async fn toggle_follows_changes_while_running() {
        let (a, b) = connected_pair().await;
        let (tx, rx) = watch::channel(Features { clipboard: false, ..Features::default() });
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, rx), side(b, on));
        sa.copy.send(text("while off")).unwrap();
        settle().await;
        assert!(sb.written.lock().unwrap().is_empty());
        tx.send_modify(|f| f.clipboard = true);
        sa.copy.send(text("while on")).unwrap();
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![text("while on")]);
        // The receiving end honours its own switch too.
        tx.send_modify(|f| f.clipboard = false);
        sb.copy.send(text("to a")).unwrap();
        settle().await;
        assert!(sa.written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stale_items_are_dropped_and_unknown_kinds_ignored() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let sb = side(b, on);
        let raw = |kind: u8, seq: u64, body: &[u8]| {
            let a = a.clone();
            let mut msg = vec![kind];
            msg.extend_from_slice(&seq.to_be_bytes());
            msg.extend_from_slice(&(body.len() as u32).to_be_bytes());
            msg.extend_from_slice(body);
            async move {
                let mut s = link::open_stream(&a, CLIPBOARD).await.unwrap();
                s.write_all(&msg).await.unwrap();
                s.finish().unwrap();
                s.stopped().await.ok();
            }
        };
        raw(0, 5, b"newer").await;
        settle().await;
        raw(0, 4, b"older").await;
        raw(9, 9, b"\x89PNG").await;
        raw(0, 6, b"newest").await;
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![text("newer"), text("newest")]);
    }

    /// Not a decodable image, but it carries the signature and a size.
    fn fake_png(len: usize) -> Vec<u8> {
        let mut v = PNG_SIGNATURE.to_vec();
        v.extend((0..len.saturating_sub(8)).map(|i| (i % 251) as u8));
        v
    }

    #[tokio::test]
    async fn png_goes_both_ways() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        let (p1, p2) = (fake_png(300_000), fake_png(70_000));
        sa.copy.send(Item::Png(p1.clone())).unwrap();
        sb.copy.send(Item::Png(p2.clone())).unwrap();
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![Item::Png(p1)]);
        assert_eq!(*sa.written.lock().unwrap(), vec![Item::Png(p2)]);
    }

    #[tokio::test]
    async fn oversize_png_is_skipped_and_text_still_flows() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        sa.copy.send(Item::Png(fake_png(max_image() + 1))).unwrap();
        sa.copy.send(text("after")).unwrap();
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![text("after")]);
    }

    #[tokio::test]
    async fn receiver_refuses_a_long_header_without_allocating() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let sb = side(b, on);
        let mut s = link::open_stream(&a, CLIPBOARD).await.unwrap();
        let mut head = vec![KIND_PNG];
        head.extend_from_slice(&1u64.to_be_bytes());
        head.extend_from_slice(&u32::MAX.to_be_bytes());
        s.write_all(&head).await.unwrap();
        s.finish().unwrap();
        settle().await;
        assert!(sb.written.lock().unwrap().is_empty());
    }

    /// Random and mutated item streams are refused or decoded, never panic,
    /// and every item that comes out is valid for its kind.
    #[tokio::test]
    async fn random_item_streams_are_refused_or_valid() {
        use crate::fuzz::Rng;
        let (a, b) = connected_pair().await;
        let inbound = Inbound::new();
        let mut rng = Rng::new(9);
        let text = Item::Text("hello".into());
        let png = Item::Png(fake_png(64));
        for _ in 0..300 {
            let base = if rng.below(2) == 0 { &text } else { &png };
            let mut valid = base.header(rng.u64()).to_vec();
            valid.extend_from_slice(base.payload());
            let bytes = if rng.below(4) == 0 { rng.bytes(64) } else { rng.mutate(&valid) };
            let mut tx = a.open_uni().await.unwrap();
            tx.write_all(&bytes).await.unwrap();
            tx.finish().unwrap();
            let rx = b.accept_uni().await.unwrap();
            match read_item(rx, &inbound).await {
                Ok(Some((_, Item::Text(t), _))) => assert!(t.len() <= MAX_TEXT),
                Ok(Some((_, Item::Png(p), _))) => assert!(is_png(&p) && p.len() <= max_image()),
                Ok(None) | Err(_) => {}
            }
        }
    }

    /// Opens a raw image stream that sends a header and part of the body, then stalls.
    async fn stalled_png(conn: &quinn::Connection, seq: u64) -> quinn::SendStream {
        let mut s = link::open_stream(conn, CLIPBOARD).await.unwrap();
        let mut msg = vec![KIND_PNG];
        msg.extend_from_slice(&seq.to_be_bytes());
        msg.extend_from_slice(&(20u32 << 20).to_be_bytes());
        msg.extend_from_slice(&fake_png(1 << 20));
        s.write_all(&msg).await.unwrap();
        s
    }

    #[tokio::test]
    async fn stalled_images_do_not_block_text() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let sb = side(b, on.clone());
        let sa = side(a.clone(), on);
        // Two images are mid-transfer and neither finishes.
        let _s1 = stalled_png(&a, 1).await;
        let _s2 = stalled_png(&a, 2).await;
        settle().await;
        sa.copy.send(text("still quick")).unwrap();
        settle().await;
        assert_eq!(*sb.written.lock().unwrap(), vec![text("still quick")]);
    }

    #[tokio::test]
    async fn png_without_signature_is_dropped() {
        let (a, _b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(_b, on));
        sa.copy.send(Item::Png(b"not a png at all".to_vec())).unwrap();
        // The sender does not check; the receiver must.
        settle().await;
        assert!(sb.written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_big_png_does_not_hold_up_text() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        sa.copy.send(Item::Png(fake_png(24 << 20))).unwrap();
        sa.copy.send(text("quick")).unwrap();
        sa.copy.send(text("quicker")).unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let got = sb.written.lock().unwrap().clone();
        // The image may land first or be dropped as older than the text that
        // overtook it; either way the newest copy is what ends up applied.
        assert_eq!(got.last(), Some(&text("quicker")));
    }

    #[tokio::test]
    async fn newest_image_wins_when_copies_come_fast() {
        let (a, b) = connected_pair().await;
        let on = watch::channel(Features::default()).1;
        let (sa, sb) = (side(a, on.clone()), side(b, on));
        let last = fake_png(2 << 20);
        for n in [20usize, 21, 22] {
            sa.copy.send(Item::Png(fake_png(n << 16))).unwrap();
        }
        sa.copy.send(Item::Png(last.clone())).unwrap();
        // About 6 MiB crosses loopback QUIC here, which can take longer than
        // `settle` in a debug build. Wait for the newest image, with a limit.
        let want = Item::Png(last);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while sb.written.lock().unwrap().last() != Some(&want) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Then give a late, older image the time to land after it.
        settle().await;
        assert_eq!(sb.written.lock().unwrap().last(), Some(&want));
    }

    #[test]
    fn png_header_layout_and_signature() {
        let h = Item::Png(fake_png(16)).header(3);
        assert_eq!(h, [1, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 16]);
        assert!(is_png(&fake_png(8)));
        assert!(!is_png(b"GIF89a.."));
    }

    #[test]
    fn header_layout() {
        let h = text("hi").header(0x0102);
        assert_eq!(h, [0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 2]);
    }
}
