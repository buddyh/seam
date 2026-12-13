//! Splits one QUIC connection into channels. Every datagram and every
//! unidirectional stream starts with a 1-byte tag (see `proto::dgram` and
//! `proto::stream`). A `Router` reads them and hands each to the channel that
//! registered for its tag. Unknown tags are dropped, so a newer peer can add a
//! channel without breaking an older one.

use crate::proto::{Msg, read_msg};
use anyhow::Result;
use bytes::Bytes;
use std::collections::HashMap;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;

/// How long a new unidirectional stream may take to send its tag byte.
const TAG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Default)]
pub struct Router {
    dgram: HashMap<u8, mpsc::Sender<Bytes>>,
    uni: HashMap<u8, mpsc::Sender<quinn::RecvStream>>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    /// Datagrams with this tag, without the tag byte. When the channel falls
    /// `depth` behind, new datagrams are dropped: late real-time data is
    /// worthless, and the network task must never wait on a slow consumer.
    pub fn datagrams(&mut self, tag: u8, depth: usize) -> mpsc::Receiver<Bytes> {
        let (tx, rx) = mpsc::channel(depth);
        assert!(self.dgram.insert(tag, tx).is_none(), "datagram tag {tag} registered twice");
        rx
    }

    /// Unidirectional streams with this tag, positioned after the tag byte.
    pub fn streams(&mut self, tag: u8) -> mpsc::Receiver<quinn::RecvStream> {
        let (tx, rx) = mpsc::channel(8);
        assert!(self.uni.insert(tag, tx).is_none(), "stream tag {tag} registered twice");
        rx
    }

    /// Starts reading. The returned guard stops the readers when dropped.
    pub fn start(self, conn: &quinn::Connection) -> Tasks {
        let Router { dgram, uni } = self;
        let c = conn.clone();
        let datagrams = tokio::spawn(async move {
            while let Ok(b) = c.read_datagram().await {
                let Some((&tag, _)) = b.split_first() else {
                    continue;
                };
                match dgram.get(&tag) {
                    Some(tx) => {
                        let _ = tx.try_send(b.slice(1..));
                    }
                    None => debug!(tag, "datagram for an unknown channel"),
                }
            }
        });
        let c = conn.clone();
        let streams = tokio::spawn(async move {
            // Tag readers live in a JoinSet owned by this task, so aborting
            // the task (when the connection's Tasks drop) aborts them too.
            let mut pending = tokio::task::JoinSet::new();
            loop {
                let mut s = tokio::select! {
                    s = c.accept_uni() => match s { Ok(s) => s, Err(_) => break },
                    Some(_) = pending.join_next(), if !pending.is_empty() => continue,
                };
                let uni = uni.clone();
                // Read the tag off the main loop so one slow opener cannot
                // hold up the streams behind it, and give up on a stream
                // that never sends one.
                pending.spawn(async move {
                    let tag = match tokio::time::timeout(TAG_TIMEOUT, s.read_u8()).await {
                        Ok(Ok(tag)) => tag,
                        _ => {
                            let _ = s.stop(0u32.into());
                            return;
                        }
                    };
                    match uni.get(&tag) {
                        Some(tx) => {
                            let _ = tx.send(s).await;
                        }
                        None => {
                            debug!(tag, "stream for an unknown channel");
                            let _ = s.stop(0u32.into());
                        }
                    }
                });
            }
        });
        Tasks(vec![datagrams, streams])
    }
}

/// Background tasks tied to one connection. Dropping this aborts them.
#[derive(Default)]
pub struct Tasks(pub Vec<JoinHandle<()>>);

impl Tasks {
    /// Frame reads are not cancel safe. Both session loops select on this
    /// queue instead. Apply backpressure if a peer outruns the consumer and
    /// abort the reader with the rest of the session, even on early errors.
    pub fn control(&mut self, mut rx: quinn::RecvStream) -> mpsc::Receiver<Result<Msg>> {
        let (tx, messages) = mpsc::channel(64);
        self.push(tokio::spawn(async move {
            while let Some(message) = read_msg(&mut rx).await.transpose() {
                let failed = message.is_err();
                if tx.send(message).await.is_err() || failed {
                    break;
                }
            }
        }));
        messages
    }

    pub fn push(&mut self, h: JoinHandle<()>) {
        self.0.push(h);
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

/// Sends one tagged datagram. Errors mean the datagram was not queued (too
/// large, peer has datagrams off, or the connection is gone).
pub fn send_datagram(conn: &quinn::Connection, tag: u8, payload: &[u8]) -> Result<()> {
    let mut b = Vec::with_capacity(1 + payload.len());
    b.push(tag);
    b.extend_from_slice(payload);
    conn.send_datagram(Bytes::from(b))?;
    Ok(())
}

/// Opens a unidirectional stream for a channel and writes its tag.
pub async fn open_stream(conn: &quinn::Connection, tag: u8) -> Result<quinn::SendStream> {
    let mut s = conn.open_uni().await?;
    s.write_all(&[tag]).await?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::testing::connected_pair;
    use std::time::Duration;

    #[tokio::test]
    async fn routes_by_tag_and_drops_unknown_tags() {
        let (a, b) = connected_pair().await;
        let mut router = Router::new();
        let mut dg = router.datagrams(5, 4);
        let mut st = router.streams(7);
        let _tasks = router.start(&b);

        send_datagram(&a, 9, b"nobody").unwrap();
        send_datagram(&a, 5, b"hello").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), dg.recv()).await.unwrap().unwrap();
        assert_eq!(&got[..], b"hello");

        let mut unknown = open_stream(&a, 8).await.unwrap();
        unknown.write_all(b"ignored").await.unwrap();
        let mut s = open_stream(&a, 7).await.unwrap();
        s.write_all(b"payload").await.unwrap();
        s.finish().unwrap();
        let mut r = tokio::time::timeout(Duration::from_secs(2), st.recv()).await.unwrap().unwrap();
        assert_eq!(r.read_to_end(1024).await.unwrap(), b"payload");
    }
}
