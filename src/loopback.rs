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
