//! Clipboard history: the last few items that went through the clipboard
//! channel, from this machine and from the peer.
//!
//! An item is recorded when this machine sends a local copy to the peer and
//! when an item from the peer is applied here. Both paths only ever see what
//! the boards share, so a password-manager item (concealed, transient or
//! auto-generated on macOS, `x-kde-passwordManagerHint` on Wayland) never
//! reaches the history. Items copied while no peer is connected, or while the
//! clipboard feature is off, are not shared and so are not recorded either.
//!
//! The history lives in memory only and is gone when the daemon exits. It
//! keeps at most `limit` items (newest first) and at most [`MAX_BYTES`] of
//! item data; the oldest go first. Copying something that is already in the
//! history moves it to the top instead of adding it twice.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

use super::Item;

/// Items kept when the config does not say.
#[cfg(test)]
pub const DEFAULT_LIMIT: usize = crate::config::DEFAULT_CLIPBOARD_HISTORY;
/// Largest `[clipboard] history` honoured. Keeps a `clip_history` reply small.
pub const MAX_LIMIT: usize = 500;
/// Total item bytes kept. An item bigger than this alone is not kept.
pub const MAX_BYTES: usize = 64 << 20;
/// Characters of text shown in a preview.
pub const PREVIEW_CHARS: usize = 200;

/// One remembered item.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: u64,
    pub item: Item,
    /// The machine the item was copied on.
    pub source: String,
    /// True when `source` is this machine.
    pub local: bool,
    /// When it was recorded, in milliseconds since the Unix epoch.
    pub time_ms: u64,
    hash: u64,
}

impl Entry {
    /// The metadata clients list: no item bytes, only a short text preview
    /// or an image's size.
    pub fn meta(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "kind": match self.item { Item::Text(_) => "text", Item::Png(_) => "png" },
            "source": self.source,
            "local": self.local,
            "time": self.time_ms,
            "bytes": self.item.len(),
        });
        match &self.item {
            Item::Text(t) => v["preview"] = json!(preview(t)),
            Item::Png(b) => {
                if let Some((w, h)) = png_size(b) {
                    v["width"] = json!(w);
                    v["height"] = json!(h);
                }
            }
        }
        v
    }
}

/// The text for a one-line preview: whitespace runs become one space,
/// control characters are dropped, and it is cut to [`PREVIEW_CHARS`].
pub fn preview(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if space {
            if chars + 1 >= PREVIEW_CHARS {
                break;
            }
            out.push(' ');
            chars += 1;
            space = false;
        }
        if chars >= PREVIEW_CHARS {
            break;
        }
        out.push(c);
        chars += 1;
    }
    out
}

/// Width and height from a PNG's IHDR chunk, if the header is there.
pub fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
    Some((w, h))
}

fn hash_of(item: &Item) -> u64 {
    let mut h = DefaultHasher::new();
    item.kind().hash(&mut h);
    item.payload().hash(&mut h);
    h.finish()
}

/// The list itself, with its caps. Not thread safe; [`Clips`] wraps it.
#[derive(Debug)]
pub struct History {
    limit: usize,
    max_bytes: usize,
    /// Newest first.
    entries: VecDeque<Entry>,
    bytes: usize,
    next_id: u64,
}

impl History {
    pub fn new(limit: usize, max_bytes: usize) -> Self {
        Self { limit: limit.min(MAX_LIMIT), max_bytes, entries: VecDeque::new(), bytes: 0, next_id: 1 }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Item bytes held now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn iter(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter()
    }

    pub fn get(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Adds an item at the top. An equal item already in the list is removed
    /// first, so it moves up. Returns false when nothing was kept: history is
    /// off, or the item alone is over the byte cap.
    pub fn record(&mut self, item: &Item, source: &str, local: bool, time_ms: u64) -> bool {
        if self.limit == 0 || item.len() > self.max_bytes {
            return false;
        }
        let hash = hash_of(item);
        if let Some(i) = self.entries.iter().position(|e| e.hash == hash && e.item == *item) {
            let old = self.entries.remove(i).expect("index from position");
            self.bytes -= old.item.len();
        }
        let id = self.next_id;
        self.next_id += 1;
        self.bytes += item.len();
        self.entries.push_front(Entry { id, item: item.clone(), source: source.into(), local, time_ms, hash });
        while self.entries.len() > self.limit || self.bytes > self.max_bytes {
            let Some(old) = self.entries.pop_back() else { break };
            self.bytes -= old.item.len();
        }
        true
    }

    /// Forgets everything. Returns how many items there were. Ids keep
    /// counting up, so an old id never names a new item.
    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        self.bytes = 0;
        n
    }
}

/// Puts an item on this machine's clipboard as if the user copied it there,
/// so the board reports it as a local change and the usual sync rules apply.
pub type Writer = Arc<dyn Fn(Item) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

/// The daemon's history, shared by the clipboard channel (which records) and
/// the control API (which lists, copies and clears).
pub struct Clips {
    history: Mutex<History>,
    /// This machine's name, the source of local items.
    name: String,
    changed: watch::Sender<u64>,
    writer: Mutex<Writer>,
}

impl Clips {
    pub fn new(limit: usize, name: &str) -> Arc<Self> {
        Arc::new(Self {
            history: Mutex::new(History::new(limit, MAX_BYTES)),
            name: name.into(),
            changed: watch::channel(0).0,
            writer: Mutex::new(super::platform_writer()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, History> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// Fires whenever the list changes.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Replaces how `copy` writes the clipboard. Tests use a fake.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_writer(&self, w: Writer) {
        *self.writer.lock().unwrap_or_else(PoisonError::into_inner) = w;
    }

    /// Records an item copied on this machine and sent to the peer.
    pub fn record_local(&self, item: &Item) {
        self.record(item, &self.name, true);
    }

    /// Records an item from `peer` that was applied here.
    pub fn record_peer(&self, item: &Item, peer: &str) {
        self.record(item, peer, false);
    }

    fn record(&self, item: &Item, source: &str, local: bool) {
        let kept = self.lock().record(item, source, local, now_ms());
        if kept {
            self.bump();
        }
    }

    /// The `clip_history` reply and event: the limit and every item's metadata.
    pub fn list(&self) -> Value {
        let h = self.lock();
        let items: Vec<Value> = h.iter().map(Entry::meta).collect();
        json!({ "limit": h.limit(), "items": items })
    }

    pub fn get(&self, id: u64) -> Option<Entry> {
        self.lock().get(id).cloned()
    }

    pub fn clear(&self) -> usize {
        let n = self.lock().clear();
        if n > 0 {
            self.bump();
        }
        n
    }

    /// Puts item `id` on this machine's clipboard. It then syncs like any
    /// local copy and moves to the top of the history when it is sent.
    pub async fn copy(&self, id: u64) -> Result<()> {
        let entry = self.get(id).with_context(|| format!("no clipboard history item {id}"))?;
        let write = self.writer.lock().unwrap_or_else(PoisonError::into_inner).clone();
        write(entry.item).await
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Item {
        Item::Text(s.into())
    }

    /// Signature plus an IHDR chunk header for a `w` by `h` image, padded.
    fn png(w: u32, h: u32, len: usize) -> Item {
        let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.resize(len.max(v.len()), 7);
        Item::Png(v)
    }

    fn ids(h: &History) -> Vec<u64> {
        h.iter().map(|e| e.id).collect()
    }

    #[test]
    fn stores_newest_first_with_source_and_time() {
        let mut h = History::new(DEFAULT_LIMIT, MAX_BYTES);
        assert!(h.record(&text("one"), "mac", true, 10));
        assert!(h.record(&png(4, 3, 100), "linux-box", false, 20));
        let all: Vec<&Entry> = h.iter().collect();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].id, all[0].source.as_str(), all[0].local, all[0].time_ms), (2, "linux-box", false, 20));
        assert_eq!((all[1].id, all[1].source.as_str(), all[1].local, all[1].time_ms), (1, "mac", true, 10));
        assert_eq!(h.get(1).unwrap().item, text("one"));
        assert_eq!(h.bytes(), 3 + 100);
        let m = all[0].meta();
        assert_eq!((m["kind"].as_str(), m["width"].as_u64(), m["height"].as_u64()), (Some("png"), Some(4), Some(3)));
        assert!(m.get("preview").is_none());
        let m = all[1].meta();
        assert_eq!(
            (m["kind"].as_str(), m["preview"].as_str(), m["bytes"].as_u64()),
            (Some("text"), Some("one"), Some(3))
        );
    }

    #[test]
    fn count_cap_evicts_the_oldest() {
        let mut h = History::new(3, MAX_BYTES);
        for i in 0..5 {
            h.record(&text(&format!("item {i}")), "mac", true, i);
        }
        assert_eq!(ids(&h), vec![5, 4, 3]);
        assert_eq!(h.bytes(), 3 * "item 0".len());
    }

    #[test]
    fn byte_cap_evicts_the_oldest_and_skips_a_giant() {
        let mut h = History::new(DEFAULT_LIMIT, 1000);
        h.record(&png(1, 1, 400), "mac", true, 1);
        h.record(&png(2, 2, 400), "mac", true, 2);
        h.record(&png(3, 3, 400), "mac", true, 3);
        assert_eq!(ids(&h), vec![3, 2]);
        assert!(h.bytes() <= 1000);
        // Alone over the cap: not kept, and nothing else is pushed out.
        assert!(!h.record(&png(9, 9, 1001), "mac", true, 4));
        assert_eq!(ids(&h), vec![3, 2]);
    }

    #[test]
    fn a_repeated_item_moves_to_the_top() {
        let mut h = History::new(DEFAULT_LIMIT, MAX_BYTES);
        h.record(&text("a"), "mac", true, 1);
        h.record(&text("b"), "linux-box", false, 2);
        h.record(&text("a"), "linux-box", false, 3);
        let all: Vec<&Entry> = h.iter().collect();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].item.clone(), all[0].source.as_str(), all[0].time_ms), (text("a"), "linux-box", 3));
        assert_eq!(h.bytes(), 2);
    }

    #[test]
    fn zero_limit_disables_and_the_limit_is_capped() {
        let mut h = History::new(0, MAX_BYTES);
        assert!(!h.record(&text("x"), "mac", true, 1));
        assert_eq!(h.len(), 0);
        assert_eq!(History::new(100_000, MAX_BYTES).limit(), MAX_LIMIT);
    }

    #[test]
    fn clear_empties_and_ids_keep_counting() {
        let mut h = History::new(DEFAULT_LIMIT, MAX_BYTES);
        h.record(&text("a"), "mac", true, 1);
        h.record(&text("b"), "mac", true, 2);
        assert_eq!(h.clear(), 2);
        assert_eq!((h.len(), h.bytes()), (0, 0));
        assert!(h.get(1).is_none());
        h.record(&text("a"), "mac", true, 3);
        assert_eq!(ids(&h), vec![3]);
    }

    #[test]
    fn preview_is_one_short_line() {
        assert_eq!(preview("  hello\n\tworld \r\n"), "hello world");
        assert_eq!(preview("a\u{0}b\u{1b}c"), "abc");
        let long = "x".repeat(1000);
        assert_eq!(preview(&long).chars().count(), PREVIEW_CHARS);
        let words = "ab ".repeat(500);
        assert!(preview(&words).chars().count() <= PREVIEW_CHARS);
        assert_eq!(preview("\u{e9}t\u{e9}").chars().count(), 3);
        assert_eq!(png_size(b"\x89PNG"), None);
    }

    #[tokio::test]
    async fn clips_record_list_copy_and_clear() {
        let clips = Clips::new(DEFAULT_LIMIT, "mac");
        let written = Arc::new(Mutex::new(Vec::new()));
        let w = written.clone();
        clips.set_writer(Arc::new(move |item| {
            w.lock().unwrap().push(item);
            Box::pin(async { Ok(()) })
        }));
        let mut changes = clips.changes();
        clips.record_local(&text("here"));
        clips.record_peer(&text("there"), "linux-box");
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        let list = clips.list();
        assert_eq!(list["limit"], 50);
        assert_eq!(list["items"][0]["source"], "linux-box");
        assert_eq!(list["items"][0]["local"], false);
        assert_eq!(list["items"][1]["source"], "mac");
        assert_eq!(list["items"][1]["local"], true);
        clips.copy(1).await.unwrap();
        assert_eq!(*written.lock().unwrap(), vec![text("here")]);
        assert!(clips.copy(99).await.is_err());
        assert!(!changes.has_changed().unwrap(), "a copy alone does not change the list");
        assert_eq!(clips.clear(), 2);
        assert!(changes.has_changed().unwrap());
        assert_eq!(clips.list()["items"], json!([]));
    }
}
