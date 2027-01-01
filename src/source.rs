//! The machine whose keyboard and mouse are in use. It dials the receiving
//! peer, keeps the session alive, and runs the focus state machine:
//! Local -> (edge hit) -> Remote(unacked) -> Ack -> Remote -> (return edge,
//! hotkey, timeout, peer loss) -> Local.

use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{Config, Peer};
use crate::features::{self, Ctx, Env};
use crate::layout::{MonitorLayout, read_layout};
use crate::link::{self, Router, Tasks};
use crate::net::{self, Identity};
use crate::proto::{Motion, Msg, PROTO_VERSION, dgram, read_msg, stream, write_msg};
#[cfg(target_os = "macos")]
use crate::state::Daemon;

const ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// A connected receiving peer.
pub struct Session {
    pub conn: quinn::Connection,
    pub tx: quinn::SendStream,
    pub incoming: mpsc::Receiver<Result<Msg>>,
    pub width: f64,
    pub height: f64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub layout: watch::Receiver<MonitorLayout>,
    /// Channel readers and channel tasks for this connection.
    _tasks: Tasks,
}

/// The peer's screen size as the focus code uses it. A zero side from a buggy
/// or hostile peer would make `clamp(0.0, side - 1.0)` panic, so each side is
/// at least 1.
fn screen_dims(width: u32, height: u32) -> (f64, f64) {
    (f64::from(width.max(1)), f64::from(height.max(1)))
}

pub fn the_peer(cfg: &Config) -> Result<Peer> {
    cfg.peers
        .iter()
        .find(|p| p.addr.is_some())
        .cloned()
        .context("no peer with an `addr` in the config; the source needs one to dial")
}

/// Connects and starts the channels. `env` is None for tools that only move
/// the pointer, such as `send-test`.
pub async fn connect(ep: &quinn::Endpoint, cfg: &Config, peer: &Peer, env: Option<&Env>) -> Result<Session> {
    tokio::time::timeout(Duration::from_secs(5), connect_inner(ep, cfg, peer, env))
        .await
        .with_context(|| format!("timed out connecting to {}", peer.name))?
}

async fn dial(
    ep: &quinn::Endpoint,
    cfg: &Config,
    peer: &Peer,
) -> Result<(quinn::Connection, quinn::SendStream, quinn::RecvStream, String)> {
    let addr = peer.addr.context("no dial address for the selected peer")?;
    let conn = ep.connect(addr, "seam")?.await.with_context(|| format!("connecting to {} at {addr}", peer.name))?;
    // The pin lets any paired key in; make sure it is the peer we dialled.
    if net::peer_fingerprint(&conn).is_none_or(|fp| !fp.eq_ignore_ascii_case(&peer.fingerprint)) {
        conn.close(2u32.into(), b"unexpected peer");
        bail!("the machine at {addr} is not {}: its key does not match the paired one", peer.name);
    }
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: cfg.name.clone() }).await?;
    let name = match read_msg(&mut rx).await? {
        // The announced name is only a label for logs; strip what could forge a log line.
        Some(Msg::Hello { proto, name }) if proto == PROTO_VERSION => crate::pair::clean_name(&name),
        Some(Msg::Hello { proto, .. }) => {
            bail!("peer speaks protocol {proto}, this build speaks {PROTO_VERSION}; update both")
        }
        other => bail!("expected Hello, got {other:?}"),
    };
    Ok((conn, tx, rx, name))
}

async fn connect_inner(ep: &quinn::Endpoint, cfg: &Config, peer: &Peer, env: Option<&Env>) -> Result<Session> {
    let (conn, tx, mut rx, name) = dial(ep, cfg, peer).await?;
    let (width_u32, height_u32) = match read_msg(&mut rx).await? {
        Some(Msg::Screen { width, height }) => (width.max(1), height.max(1)),
        other => bail!("expected Screen, got {other:?}"),
    };
    let (width, height) = screen_dims(width_u32, height_u32);
    let (layout_tx, layout) = watch::channel(MonitorLayout::single(&name, width_u32, height_u32));
    let mut router = Router::new();
    let mut monitor_streams = router.streams(stream::MONITORS);
    let mut tasks = match env {
        Some(env) => features::start(&Ctx { conn: conn.clone(), peer: name.clone(), env: env.clone() }, &mut router),
        None => Tasks::default(),
    };
    {
        let layout_tx = layout_tx.clone();
        tasks.0.push(tokio::spawn(async move {
            while let Some(mut s) = monitor_streams.recv().await {
                match tokio::time::timeout(Duration::from_secs(3), read_layout(&mut s)).await {
                    Ok(Ok(l)) => {
                        layout_tx.send_replace(l);
                    }
                    Ok(Err(e)) => warn!("ignored bad monitor layout from peer: {e:#}"),
                    Err(_) => warn!("timed out reading monitor layout from peer"),
                }
            }
        }));
    }
    let incoming = tasks.control(rx);
    tasks.0.append(&mut router.start(&conn).0);
    info!(peer = %name, width, height, "connected");
    Ok(Session { conn, tx, incoming, width, height, layout, _tasks: tasks })
}

pub(crate) fn send_motion(conn: &quinn::Connection, m: &Motion) -> Result<()> {
    // Two u64 varints (at most ten bytes each) and two f64 coordinates.
    // Only the tagged datagram needs a heap allocation.
    let mut buf = [0; 2 * 10 + 2 * 8];
    link::send_datagram(conn, dgram::MOTION, postcard::to_slice(m, &mut buf)?)
}

impl Session {
    pub fn motion(&self, m: &Motion) {
        let _ = send_motion(&self.conn, m);
    }
}

/// Synthetic test: enter the peer, draw a circle, leave. No capture needed.
pub async fn send_test(cfg: Config, id: Identity, hold: Vec<u16>, hold_secs: u64) -> Result<()> {
    let peer = the_peer(&cfg)?;
    let ep = net::endpoint(&id, &cfg, false)?;
    let mut s = connect(&ep, &cfg, &peer, None).await?;
    let (cx, cy) = (s.width / 2.0, s.height / 2.0);
    let r = s.height / 4.0;
    write_msg(&mut s.tx, &Msg::Enter { epoch: 1, x: cx + r, y: cy }).await?;
    let ack = tokio::time::timeout(ACK_TIMEOUT * 4, async {
        while let Some(m) = s.incoming.recv().await.transpose()? {
            if matches!(m, Msg::Ack { epoch: 1 }) {
                return Ok(Some(m));
            }
        }
        Ok::<_, anyhow::Error>(None)
    })
    .await
    .context("timed out waiting for focus acknowledgement")??
    .context("control stream closed before focus acknowledgement")?;
    info!(?ack, "enter answered");
    if !hold.is_empty() {
        return hold_keys(s, &hold, hold_secs).await;
    }
    let start = Instant::now();
    let mut seq = 0;
    while start.elapsed() < Duration::from_secs(2) {
        let t = start.elapsed().as_secs_f64() * std::f64::consts::TAU / 2.0;
        seq += 1;
        s.motion(&Motion { epoch: 1, seq, x: cx + r * t.cos(), y: cy + r * t.sin() });
        if seq % 25 == 0 {
            write_msg(&mut s.tx, &Msg::Heartbeat).await?;
        }
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    write_msg(&mut s.tx, &Msg::Leave { epoch: 1 }).await?;
    s.tx.finish()?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.conn.close(0u32.into(), b"test done");
    info!(motions = seq, "send-test finished");
    Ok(())
}

/// Test aid for `send-test --hold`: presses keys on the peer and keeps the
/// session alive, so a test can kill either side while they are held.
async fn hold_keys(mut s: Session, keys: &[u16], secs: u64) -> Result<()> {
    for &code in keys {
        write_msg(&mut s.tx, &Msg::Key { code, down: true }).await?;
        info!(code, "key down sent");
    }
    let deadline = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    let mut beat = tokio::time::interval(Duration::from_millis(250));
    let mut took_back = false;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = beat.tick() => write_msg(&mut s.tx, &Msg::Heartbeat).await?,
            m = s.incoming.recv() => match m.transpose()? {
                Some(Msg::Heartbeat) => {}
                Some(m @ Msg::TakeBack { .. }) => { info!(?m, "peer took focus back"); took_back = true; break }
                Some(m) => info!(?m, "received"),
                None => { warn!("control stream closed"); break }
            },
        }
    }
    if !took_back {
        for &code in keys {
            let _ = write_msg(&mut s.tx, &Msg::Key { code, down: false }).await;
        }
    }
    let _ = write_msg(&mut s.tx, &Msg::Leave { epoch: 1 }).await;
    let _ = s.tx.finish();
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.conn.close(0u32.into(), b"test done");
    Ok(())
}

#[cfg(target_os = "macos")]
pub use mac::run;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
mod peers;

#[cfg(all(test, target_os = "macos"))]
mod mac_tests {
    use super::mac::{SecureWatch, apply_secure_input};
    use crate::macos::lifecycle::{Away, Reason};
    use crate::secure_input::{Holder, Monitor, Probe};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Fake(VecDeque<Option<Holder>>);
    impl Probe for Fake {
        fn read(&mut self) -> Option<Holder> {
            self.0.pop_front().unwrap_or(None)
        }
    }

    #[test]
    fn secure_input_gives_focus_back_and_blocks_the_edge_until_it_ends() {
        let on = Some(Holder { app: Some("Terminal".into()) });
        let mut mon = Monitor::new(Fake([None, on.clone(), on.clone(), None].into()));
        let away = Away::new();
        let rx = away.subscribe();
        let published = RefCell::new(Vec::new());
        let mut tick = || {
            if let Some(state) = mon.poll() {
                apply_secure_input(&away, state, |h| published.borrow_mut().push(h));
            }
        };
        tick();
        assert!(!away.is_away());
        tick();
        assert!(away.is_away(), "the edge must not cross");
        assert!(away.has(Reason::SecureInput));
        assert_eq!(*rx.borrow(), 1, "the session loop is told once, so it leaves");
        tick();
        assert_eq!(*rx.borrow(), 1);
        tick();
        assert!(!away.is_away());
        assert_eq!(*published.borrow(), vec![on, None]);
    }

    #[test]
    fn the_crossing_check_applies_it_at_once_and_only_once() {
        let on = Some(Holder { app: Some("Terminal".into()) });
        // The poll has not run; the crossing-time check reads the probe.
        let watch = SecureWatch::new(Fake([on.clone(), on.clone(), None].into()));
        let away = Away::new();
        let published = RefCell::new(Vec::new());
        assert!(watch.check(&away, |h| published.borrow_mut().push(h)));
        assert!(away.has(Reason::SecureInput), "set without waiting for the poll");
        assert_eq!(*published.borrow(), vec![on.clone()], "status is published");
        // A second look (the poll, or another refused hit) changes nothing.
        assert!(watch.check(&away, |h| published.borrow_mut().push(h)));
        assert_eq!(published.borrow().len(), 1, "no second publish or log");
        assert!(!watch.check(&away, |h| published.borrow_mut().push(h)));
        assert!(!away.is_away());
    }

    #[test]
    fn the_away_state_names_the_reason_that_started_last() {
        let away = Away::new();
        away.set(Reason::SecureInput, true);
        away.set(Reason::Locked, true);
        assert_eq!(away.last_started(), Some(Reason::Locked));
        let rx = away.subscribe_refused();
        away.note_refused();
        assert_eq!(*rx.borrow(), 1);
    }

    #[test]
    fn secure_input_does_not_clear_a_lock() {
        let away = Away::new();
        away.set(Reason::Locked, true);
        apply_secure_input(&away, Some(Holder::default()), |_| {});
        apply_secure_input(&away, None, |_| {});
        assert!(away.is_away(), "still locked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Features;
    use crate::net::testing::ident;

    #[test]
    fn a_zero_screen_size_cannot_break_the_clamps() {
        let (w, h) = screen_dims(0, 0);
        assert_eq!((w, h), (1.0, 1.0));
        // What the focus code does with each side.
        assert_eq!(5.0f64.clamp(0.0, w - 1.0), 0.0);
        assert_eq!(5.0f64.clamp(0.0, h - 1.0), 0.0);
        assert_eq!(screen_dims(1920, 1080), (1920.0, 1080.0));
    }

    #[tokio::test]
    async fn dialling_checks_that_the_key_is_the_peer_we_meant() {
        // Both b and c are paired, but the config says the address is c's.
        let (a, b, c) = (ident(), ident(), ident());
        let mk = |peers: &[(&str, &net::Identity)]| Config {
            name: "x".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: peers
                .iter()
                .map(|(n, i)| Peer {
                    allow_control: false,
                    name: (*n).into(),
                    fingerprint: i.fingerprint(),
                    addr: None,
                    edge: None,
                })
                .collect(),
            seams: vec![],
        };
        let server = net::endpoint(&b, &mk(&[("a", &a)]), true).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(i) = server.accept().await {
                {
                    tokio::spawn(async move {
                        if let Ok(c) = i.await {
                            c.closed().await;
                        }
                    });
                }
            }
        });
        let cfg = mk(&[("b", &b), ("c", &c)]);
        let ep = net::endpoint(&a, &cfg, false).unwrap();
        let wrong =
            Peer { allow_control: false, name: "c".into(), fingerprint: c.fingerprint(), addr: Some(addr), edge: None };
        let err = connect(&ep, &cfg, &wrong, None).await.err().expect("must refuse").to_string();
        assert!(err.contains("does not match"), "{err}");
    }

    #[tokio::test]
    async fn receives_monitor_layout_stream_and_falls_back_for_legacy_sinks() {
        use crate::layout::{Monitor, MonitorLayout, write_layout};
        let (mac, linux) = (ident(), ident());
        let mk = |peers: &[(&str, &net::Identity)]| Config {
            name: "x".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: peers
                .iter()
                .map(|(n, i)| Peer {
                    allow_control: false,
                    name: (*n).into(),
                    fingerprint: i.fingerprint(),
                    addr: None,
                    edge: None,
                })
                .collect(),
            seams: vec![],
        };
        let server = net::endpoint(&linux, &mk(&[("mac", &mac)]), true).unwrap();
        let addr = server.local_addr().unwrap();

        let detailed = MonitorLayout {
            width: 3840,
            height: 1080,
            monitors: vec![
                Monitor {
                    id: "HDMI-A-1".into(),
                    name: "Portable 15\"".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: true,
                },
                Monitor {
                    id: "DP-1".into(),
                    name: "Side Display".into(),
                    x: 1920.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                    primary: false,
                },
            ],
        };
        let detailed_send = detailed.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let _ = read_msg(&mut rx).await.unwrap();
            write_msg(&mut tx, &Msg::Hello { proto: PROTO_VERSION, name: "linux-box".into() }).await.unwrap();
            write_msg(&mut tx, &Msg::Screen { width: 3840, height: 1080 }).await.unwrap();
            let mut s = link::open_stream(&conn, stream::MONITORS).await.unwrap();
            write_layout(&mut s, &detailed_send).await.unwrap();
            s.finish().unwrap();
            conn.closed().await;
        });

        let cfg = mk(&[("linux-box", &linux)]);
        let ep = net::endpoint(&mac, &cfg, false).unwrap();
        let peer = Peer {
            allow_control: false,
            name: "linux-box".into(),
            fingerprint: linux.fingerprint(),
            addr: Some(addr),
            edge: None,
        };
        let mut sess = connect(&ep, &cfg, &peer, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), sess.layout.wait_for(|l| l.monitors.len() == 2))
            .await
            .expect("detailed layout arrived")
            .unwrap();
        assert_eq!(*sess.layout.borrow(), detailed);
        sess.conn.close(0u32.into(), b"done");
    }
}
