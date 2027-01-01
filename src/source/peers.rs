//! Connection setup runs independently of the input loop. The owner accepts
//! one session per key before starting any clipboard or audio workers.
use super::*;
use crate::inject::desktop;
use crate::state::ConnGuard;
use std::sync::Arc;
use tokio::time::timeout;

pub struct Pending {
    pub peer: Peer,
    pub outgoing: bool,
    pub mac: bool,
    pub input: bool,
    pub layout: MonitorLayout,
    pub conn: quinn::Connection,
    tx: quinn::SendStream,
    rx: quinn::RecvStream,
}

pub fn screen(d: &Daemon, peer: &Peer) -> Msg {
    Msg::MacScreen { layout: desktop(d.displays()).0, input: d.input && peer.allow_control }
}

pub async fn negotiate(
    ep: &quinn::Endpoint,
    cfg: &Config,
    d: &Daemon,
    target: Result<Peer, quinn::Incoming>,
) -> Result<Pending> {
    let outgoing = target.is_ok();
    let (conn, mut tx, mut rx, peer) = match target {
        Ok(peer) => {
            let (conn, tx, rx, _) = dial(ep, cfg, &peer).await?;
            (conn, tx, rx, peer)
        }
        Err(incoming) => {
            let conn = incoming.await?;
            let fp = net::peer_fingerprint(&conn).context("missing identity")?;
            let peer = d
                .peer_name(&fp)
                .and_then(|n| d.peer(&n))
                .filter(|p| p.fingerprint.eq_ignore_ascii_case(&fp))
                .context("unpaired")?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            if !matches!(read_msg(&mut rx).await?, Some(Msg::Hello { proto: PROTO_VERSION, .. })) {
                bail!("incompatible greeting");
            }
            write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: cfg.name.clone() }).await?;
            write_msg(&mut tx, &screen(d, &peer)).await?;
            (conn, tx, rx, peer)
        }
    };
    let (mac, input, layout) = match read_msg(&mut rx).await? {
        Some(Msg::MacScreen { layout, input }) => {
            let layout = layout.sanitize()?;
            if outgoing {
                write_msg(&mut tx, &screen(d, &peer)).await?;
            }
            (true, input, layout)
        }
        Some(Msg::Screen { width, height }) if outgoing => {
            (false, true, MonitorLayout::single(&peer.name, width.max(1), height.max(1)))
        }
        _ => bail!("missing peer display"),
    };
    Ok(Pending { peer, outgoing, mac, input, layout, conn, tx, rx })
}

pub enum Event {
    Message(Msg),
    Layout(MonitorLayout),
    Motion(Motion),
    Closed,
}
pub type Updates = mpsc::Sender<(String, usize, Event)>;

pub struct Link {
    pub audio: bool,
    pub peer: Peer,
    pub mac: bool,
    pub outgoing: bool,
    pub input: bool,
    pub layout: MonitorLayout,
    pub detailed: bool,
    pub conn: quinn::Connection,
    pub last: Instant,
    pub active: watch::Sender<bool>,
    tx: mpsc::Sender<Msg>,
    _tasks: Tasks,
    _live: ConnGuard,
}

impl Link {
    pub fn send(&self, msg: Msg) {
        if self.tx.try_send(msg).is_err() {
            // Never lose a release or let one stalled writer block local escape.
            self.conn.close(1u32.into(), b"control stalled");
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"session ended");
    }
}

impl Pending {
    pub fn start(self, d: &Arc<Daemon>, updates: Updates, audio: bool) -> Option<Link> {
        let Self { peer, outgoing, mac, input, layout, conn, mut tx, rx } = self;
        let live = d.connected(&peer.fingerprint, conn.clone(), audio, input);
        // Re-check after registration so removal during handshake also cuts this session.
        if !valid(d, &peer, outgoing) {
            conn.close(1u32.into(), b"pairing changed");
            return None;
        }
        let mut router = Router::new();
        let mut env = d.env();
        let (active, rx_active) = watch::channel(false);
        env.remote_active = rx_active;
        let ctx = Ctx { conn: conn.clone(), peer: peer.name.clone(), env };
        let mut tasks = features::clipboard(&ctx, &mut router);
        if audio {
            features::audio(&ctx, &mut router, &mut tasks);
        }
        let id = conn.stable_id();
        let name = peer.name.clone();
        let send = async move |event| updates.send((name.clone(), id, event)).await;
        if mac {
            let mut motions = router.datagrams(dgram::MOTION, 32);
            let report = send.clone();
            tasks.push(tokio::spawn(async move {
                while let Some(bytes) = motions.recv().await {
                    if let Ok(m) = crate::proto::decode(&bytes)
                        && report(Event::Motion(m)).await.is_err()
                    {
                        break;
                    }
                }
            }));
        } else {
            let mut layouts = router.streams(stream::MONITORS);
            let report = send.clone();
            tasks.push(tokio::spawn(async move {
                while let Some(mut s) = layouts.recv().await {
                    if let Ok(Ok(layout)) = timeout(Duration::from_secs(3), read_layout(&mut s)).await
                        && report(Event::Layout(layout)).await.is_err()
                    {
                        break;
                    }
                }
            }));
        }
        let mut incoming = tasks.control(rx);
        tasks.0.append(&mut router.start(&conn).0);
        let (sender, mut queue) = mpsc::channel(128);
        let c = conn.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(msg) = queue.recv().await {
                if !matches!(timeout(ACK_TIMEOUT, write_msg(&mut tx, &msg)).await, Ok(Ok(()))) {
                    c.close(1u32.into(), b"write failed");
                    break;
                }
            }
        }));
        tasks.push(tokio::spawn(async move {
            while let Some(Ok(msg)) = incoming.recv().await {
                if send(Event::Message(msg)).await.is_err() {
                    return;
                }
            }
            let _ = send(Event::Closed).await;
        }));
        d.set_peer_monitors(&peer.fingerprint, layout.clone());
        info!(peer=%peer.name,mac,outgoing,"connected");
        Some(Link {
            audio,
            peer,
            mac,
            outgoing,
            input,
            layout,
            detailed: false,
            conn,
            last: Instant::now(),
            active,
            tx: sender,
            _tasks: tasks,
            _live: live,
        })
    }
}

pub fn valid(d: &Daemon, peer: &Peer, outgoing: bool) -> bool {
    d.peer(&peer.name).is_some_and(|p| {
        p.fingerprint.eq_ignore_ascii_case(&peer.fingerprint)
            && p.allow_control == peer.allow_control
            && (!outgoing || p.addr == peer.addr)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::testing::{cfg, ident};
    use crate::state::Role;

    #[tokio::test]
    async fn a_single_dial_exchanges_both_layouts_and_reconnects() {
        let (a, b) = (ident(), ident());
        let (mut ca, cb) = (cfg("left", b.fingerprint()), cfg("right", a.fingerprint()));
        let ea = net::endpoint(&a, &ca, true).unwrap();
        let eb = net::endpoint(&b, &cb, true).unwrap();
        ca.peers[0].allow_control = true;
        ca.peers[0].addr = Some(eb.local_addr().unwrap());
        let da = Daemon::new(Role::Source, ca.clone(), a.fingerprint(), true, Default::default());
        let db = Daemon::new(Role::Source, cb.clone(), b.fingerprint(), false, Default::default());
        da.set_local_displays(MonitorLayout::single("main", 800, 600).monitors);
        db.set_local_displays(MonitorLayout::single("panel", 900, 700).monitors);
        for _ in 0..2 {
            let (dial, accept) = timeout(Duration::from_secs(3), async {
                tokio::join!(negotiate(&ea, &ca, &da, Ok(ca.peers[0].clone())), async {
                    loop {
                        if let Some(i) = net::validated(eb.accept().await.unwrap()) {
                            break negotiate(&eb, &cb, &db, Err(i)).await;
                        }
                    }
                })
            })
            .await
            .unwrap();
            let (dial, accept) = (dial.unwrap(), accept.unwrap());
            assert!(dial.mac && accept.mac && !dial.input && accept.input);
            assert_eq!(dial.layout.width, 900);
            assert_eq!(accept.layout.width, 800);
            assert!(accept.peer.addr.is_none());
            dial.conn.close(0u32.into(), b"reconnect");
            timeout(Duration::from_secs(2), accept.conn.closed()).await.unwrap();
        }
    }
}
