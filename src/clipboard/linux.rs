//! The Wayland clipboard through `wl-paste` and `wl-copy`.
//!
//! Why the tools and not the `wl-clipboard-rs` crate: the crate can copy and
//! paste but has no way to watch for changes, which this channel needs, and a
//! copy needs a background process that serves the selection until something
//! replaces it. `wl-copy` already forks that server, and `wl-paste --watch`
//! reports every change over data-control (ext or wlr, whichever Hyprland
//! offers). Both ship in the `wl-clipboard` package.
//!
//! Echo suppression is by content marker: the marker (a hash of the text) of
//! the last item this process handled is kept, a write of ours sets it before
//! `wl-copy` runs, and a change event with an equal marker is ignored. The
//! marker also survives reconnects, so a reconnect sends only what changed.
//! Copying the same text twice in a row is therefore sent once.
//!
//! Text and PNG are shared. Of the types the source lists, the first text or
//! `image/png` entry wins. Other image types (JPEG, BMP) are not converted.
//! The marker of an image is a hash of its bytes.
//!
//! Items with the `x-kde-passwordManagerHint` type are never read.

use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::{Board, Item, MAX_TEXT, is_png, max_image};

const SECRET_TYPE: &str = "x-kde-passwordManagerHint";
/// Text types, best first.
const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const PNG_TYPE: &str = "image/png";
const TOOL_TIMEOUT: Duration = Duration::from_secs(3);
/// Moving a big image through a pipe takes longer than text.
const IMAGE_TOOL_TIMEOUT: Duration = Duration::from_secs(15);

/// Markers for clipboards that carry nothing we share. Text markers are
/// hashes, so these only collide with a hash by chance.
const MARKER_EMPTY: u64 = 1;
const MARKER_SECRET: u64 = 2;
const MARKER_OTHER: u64 = 3;

/// How many of our own writes are remembered, and for how long. Several peer
/// items can land before the watcher reads the first change, so one marker is
/// not enough.
const OWN_KEEP: usize = 4;
const OWN_TTL: Duration = Duration::from_secs(2);

/// What this process has handled, kept across reconnects.
struct Handled {
    /// The marker last handled. `None` until the first connection has taken
    /// its baseline.
    last: Option<u64>,
    /// Markers of our own recent writes, oldest first.
    own: VecDeque<(u64, Instant)>,
}

impl Handled {
    const fn new() -> Self {
        Self { last: None, own: VecDeque::new() }
    }

    /// Records our own write. Returns what to restore if the write fails.
    fn note_own(&mut self, marker: u64, now: Instant) -> Option<u64> {
        let prev = self.last.replace(marker);
        self.own.push_back((marker, now));
        while self.own.len() > OWN_KEEP {
            self.own.pop_front();
        }
        prev
    }

    /// Undoes `note_own` after a failed write.
    fn forget_own(&mut self, marker: u64, prev: Option<u64>) {
        if let Some(i) = self.own.iter().rposition(|(m, _)| *m == marker) {
            self.own.remove(i);
        }
        self.last = prev;
    }

    /// Whether a change with this marker is new and should be shared.
    fn is_new(&mut self, marker: u64, now: Instant) -> bool {
        self.own.retain(|(_, t)| now.duration_since(*t) < OWN_TTL);
        if self.own.iter().any(|(m, _)| *m == marker) {
            // Our write, or a later one that a slow snapshot already sees.
            self.last = Some(marker);
            return false;
        }
        if self.last == Some(marker) {
            return false;
        }
        self.last = Some(marker);
        true
    }
}

static HANDLED: Mutex<Handled> = Mutex::new(Handled::new());

pub struct WaylandBoard {
    events: mpsc::Receiver<Item>,
    handled: &'static Mutex<Handled>,
    watcher: JoinHandle<()>,
}

impl Drop for WaylandBoard {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl WaylandBoard {
    pub async fn open() -> Result<Self> {
        Self::with(&HANDLED).await
    }

    async fn with(handled: &'static Mutex<Handled>) -> Result<Self> {
        // Take the baseline before watching, so the first copy is never
        // mistaken for it even if the clipboard started out empty.
        let first = handled.lock().unwrap().last.is_none();
        let now =
            snapshot().await.context("wl-paste is not usable (is wl-clipboard installed and WAYLAND_DISPLAY set?)")?;
        if first {
            handled.lock().unwrap().last = Some(now.marker);
        }
        let (tx, events) = mpsc::channel(8);
        let watcher = tokio::spawn(watch(tx, handled));
        Ok(Self { events, handled, watcher })
    }
}

impl Board for WaylandBoard {
    async fn next_local(&mut self) -> Option<Item> {
        self.events.recv().await
    }

    async fn write(&mut self, item: &Item) -> Result<()> {
        // Set the marker first: the change event can arrive before wl-copy exits.
        let marker = marker_of(item);
        let prev = self.handled.lock().unwrap().note_own(marker, Instant::now());
        let res = wl_copy(item).await;
        if res.is_err() {
            self.handled.lock().unwrap().forget_own(marker, prev);
        }
        res
    }
}

/// Puts `item` on the clipboard the way another app would. Unlike
/// `WaylandBoard::write` it does not mark the change as ours, so a running
/// board reports it as a local copy and it syncs to the peer. Used by the
/// clipboard history.
#[cfg_attr(test, allow(dead_code))]
pub async fn set(item: &Item) -> Result<()> {
    wl_copy(item).await
}

/// Runs `wl-copy` with the item on its stdin.
async fn wl_copy(item: &Item) -> Result<()> {
    let (mime, timeout) = match item {
        Item::Text(_) => (TEXT_TYPES[0], TOOL_TIMEOUT),
        Item::Png(_) => (PNG_TYPE, IMAGE_TOOL_TIMEOUT),
    };
    let mut child = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("running wl-copy")?;
    let mut stdin = child.stdin.take().context("wl-copy stdin")?;
    tokio::time::timeout(timeout, stdin.write_all(item.payload())).await.context("wl-copy stdin timed out")??;
    drop(stdin);
    // wl-copy forks its selection server and the parent exits.
    let status = tokio::time::timeout(timeout, child.wait()).await.context("wl-copy timed out")??;
    if !status.success() {
        bail!("wl-copy failed: {status}");
    }
    Ok(())
}

/// What the clipboard holds right now.
struct Snapshot {
    marker: u64,
    /// Present when the content is text or an image we may share.
    item: Option<Item>,
}

fn marker_of(item: &Item) -> u64 {
    let mut h = DefaultHasher::new();
    // The kind goes in, so text that equals PNG bytes never matches an image.
    item.kind().hash(&mut h);
    item.payload().hash(&mut h);
    h.finish().max(MARKER_OTHER + 1)
}

/// The mime type to read, or why there is none. The first text or PNG type in
/// the source's own order wins.
fn pick_type(types: &[&str]) -> Pick {
    if types.contains(&SECRET_TYPE) {
        return Pick::Secret;
    }
    for ty in types {
        if let Some(t) = TEXT_TYPES.iter().find(|t| *t == ty) {
            return Pick::Text(t);
        }
        if *ty == PNG_TYPE {
            return Pick::Png;
        }
    }
    if types.is_empty() { Pick::Empty } else { Pick::Other }
}

#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Text(&'static str),
    Png,
    Secret,
    Other,
    Empty,
}

async fn snapshot() -> Result<Snapshot> {
    let out = tool(&["--list-types"], MAX_TEXT, TOOL_TIMEOUT).await?;
    // With nothing copied, wl-paste exits with an error and no types.
    let listing = String::from_utf8_lossy(&out.stdout).into_owned();
    let types: Vec<&str> = listing.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    debug!(?types, "clipboard types");
    let (marker, item) = match pick_type(&types) {
        Pick::Empty => (MARKER_EMPTY, None),
        Pick::Secret => (MARKER_SECRET, None),
        Pick::Other => (MARKER_OTHER, None),
        Pick::Text(t) => match read_text(t).await {
            Some(s) if !s.is_empty() => {
                let item = Item::Text(s);
                (marker_of(&item), Some(item))
            }
            _ => (MARKER_EMPTY, None),
        },
        Pick::Png => match read_png().await {
            Some(b) if is_png(&b) => {
                let item = Item::Png(b);
                (marker_of(&item), Some(item))
            }
            _ => (MARKER_EMPTY, None),
        },
    };
    Ok(Snapshot { marker, item })
}

struct Output {
    stdout: Vec<u8>,
}

/// Runs `wl-paste` with these args. A failing exit is not an error: an empty
/// clipboard does that. Only a missing tool is.
async fn tool(args: &[&str], cap: usize, timeout: Duration) -> Result<Output> {
    let mut child = Command::new("wl-paste")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("running wl-paste")?;
    let mut out = child.stdout.take().context("wl-paste stdout")?;
    let mut stdout = Vec::new();
    // One byte past the cap is enough to tell the caller the item is too big.
    let mut capped = (&mut out).take(cap as u64 + 1);
    let read = capped.read_to_end(&mut stdout);
    tokio::time::timeout(timeout, read).await.context("wl-paste timed out")??;
    drop(out);
    let _ = child.kill().await;
    Ok(Output { stdout })
}

async fn read_text(mime: &str) -> Option<String> {
    let out = tool(&["--no-newline", "--type", mime], MAX_TEXT, TOOL_TIMEOUT).await.ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The clipboard as PNG bytes. An image over the cap comes back one byte past
/// it, which the channel logs and skips.
async fn read_png() -> Option<Vec<u8>> {
    let out = tool(&["--no-newline", "--type", PNG_TYPE], max_image(), IMAGE_TOOL_TIMEOUT).await.ok()?;
    Some(out.stdout)
}

/// Runs `wl-paste --watch` and turns each change into an item. Restarts the
/// watcher if it dies.
async fn watch(tx: mpsc::Sender<Item>, handled: &'static Mutex<Handled>) {
    loop {
        // The command drains the clipboard it is handed and prints one line.
        let mut cmd = Command::new("wl-paste");
        cmd.args(["--watch", "sh", "-c", "cat >/dev/null; echo"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // SAFETY: the hook only calls prctl, which is async-signal-safe.
        unsafe {
            // kill_on_drop does not run if seam is killed, so ask the kernel
            // to stop the watcher when we die.
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let spawned = cmd.spawn();
        match spawned {
            Ok(mut child) => {
                let Some(out) = child.stdout.take() else { return };
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(_)) = lines.next_line().await {
                    // Stamp the change before the read: a slow image read must
                    // not let our own write's marker expire meanwhile.
                    let seen = Instant::now();
                    let now = match snapshot().await {
                        Ok(now) => now,
                        Err(e) => {
                            warn!("cannot read the clipboard: {e:#}");
                            continue;
                        }
                    };
                    debug!(marker = now.marker, shareable = now.item.is_some(), "clipboard changed");
                    {
                        if !handled.lock().unwrap().is_new(now.marker, seen) {
                            continue; // our own write, or nothing new
                        }
                    }
                    if let Some(item) = now.item {
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    } else {
                        debug!("clipboard change has nothing to share");
                    }
                }
                warn!("wl-paste --watch ended, restarting");
            }
            Err(e) => warn!("cannot run wl-paste --watch: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Item {
        Item::Text(s.into())
    }

    #[test]
    fn image_markers_follow_the_bytes_and_the_kind() {
        let a = Item::Png(b"\x89PNG\r\n\x1a\nA".to_vec());
        let b = Item::Png(b"\x89PNG\r\n\x1a\nB".to_vec());
        assert_eq!(marker_of(&a), marker_of(&a.clone()));
        assert_ne!(marker_of(&a), marker_of(&b));
        assert_ne!(marker_of(&a), marker_of(&text("\u{89}PNG\r\n\x1a\nA")));
        let mut h = Handled::new();
        let t = Instant::now();
        h.last = Some(5);
        h.note_own(marker_of(&a), t);
        assert!(!h.is_new(marker_of(&a), t), "our own image write is not echoed");
        assert!(h.is_new(marker_of(&b), t));
    }

    #[test]
    fn picks_text_and_skips_secrets() {
        assert_eq!(pick_type(&["text/plain;charset=utf-8", "UTF8_STRING"]), Pick::Text("text/plain;charset=utf-8"));
        assert_eq!(pick_type(&["STRING", "UTF8_STRING"]), Pick::Text("UTF8_STRING"));
        assert_eq!(pick_type(&["text/plain", "x-kde-passwordManagerHint"]), Pick::Secret);
        assert_eq!(pick_type(&["image/png"]), Pick::Png);
        assert_eq!(pick_type(&["image/jpeg"]), Pick::Other);
        assert_eq!(pick_type(&["image/png", "text/html", "text/plain"]), Pick::Png);
        assert_eq!(pick_type(&["text/plain", "image/png"]), Pick::Text("text/plain"));
        assert_eq!(pick_type(&["image/png", "x-kde-passwordManagerHint"]), Pick::Secret);
        assert_eq!(pick_type(&[]), Pick::Empty);
    }

    #[test]
    fn two_quick_peer_items_never_bounce() {
        let t = Instant::now();
        let mut h = Handled::new();
        h.last = Some(100);
        let (x, y) = (marker_of(&text("X")), marker_of(&text("Y")));
        h.note_own(x, t);
        h.note_own(y, t);
        // The watcher is slow: both change events read the clipboard as Y.
        assert!(!h.is_new(y, t));
        assert!(!h.is_new(y, t));
        assert!(!h.is_new(x, t));
        // A later local copy is new, and repeating it is not.
        assert!(h.is_new(marker_of(&text("mine")), t));
        assert!(!h.is_new(marker_of(&text("mine")), t));
    }

    #[test]
    fn own_markers_expire_and_failed_writes_are_forgotten() {
        let t = Instant::now();
        let mut h = Handled::new();
        let m = marker_of(&text("peer"));
        let prev = h.note_own(m, t);
        assert!(!h.is_new(m, t));
        h.last = Some(7);
        assert!(h.is_new(m, t + OWN_TTL + Duration::from_millis(1)), "expired");
        let mut h = Handled::new();
        h.last = Some(5);
        let prev2 = h.note_own(m, t);
        h.forget_own(m, prev2);
        assert_eq!(h.last, Some(5));
        assert!(h.is_new(m, t), "a failed write leaves no suppression");
        let _ = prev;
    }

    #[test]
    fn text_markers_avoid_the_reserved_ones() {
        for s in ["", "a", "hello"] {
            assert!(marker_of(&text(s)) > MARKER_OTHER);
        }
        assert_eq!(marker_of(&text("same")), marker_of(&text("same")));
        assert_ne!(marker_of(&text("a")), marker_of(&text("b")));
    }

    /// Needs a Wayland session; it replaces the clipboard and clears it after.
    /// Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_snapshot_reads_what_wl_copy_set() {
        let mut copy = Command::new("wl-copy").args(["--type", TEXT_TYPES[0]]).stdin(Stdio::piped()).spawn().unwrap();
        copy.stdin.take().unwrap().write_all(b"snapshot probe").await.unwrap();
        copy.wait().await.unwrap();
        let snap = snapshot().await.unwrap();
        let _ = Command::new("wl-copy").arg("--clear").status().await;
        assert_eq!(snap.item, Some(Item::Text("snapshot probe".into())));
        assert_eq!(snap.marker, marker_of(&text("snapshot probe")));
    }
}
