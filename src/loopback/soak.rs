//! Two-host traffic generator. Only the test transport and in-memory boards
//! run here. Never enter daemon startup or initialize platform channels.
use super::*;
use crate::net::{self, testing};
use crate::proto::{Msg, write_msg};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Instant;

fn read_line() -> String {
    let mut s = String::new();
    assert!(std::io::stdin().read_line(&mut s).unwrap() > 0, "controller disconnected");
    s.trim().to_owned()
}

#[tokio::test]
#[ignore = "started by scripts/soak.py"]
async fn peer() {
    let secs: u64 = std::env::var("SEAM_SOAK_SECONDS").unwrap().parse().unwrap();
    let listening = std::env::var("SEAM_SOAK_LISTEN").ok();
    let id = testing::ident();
    println!("PIN {}", id.fingerprint());
    let pin = read_line();
    assert_eq!(hex::decode(&pin).unwrap().len(), 32);
    let mut cfg = testing::cfg("soak", pin);
    if let Some(ip) = &listening {
        cfg.listen = SocketAddr::from((ip.parse::<Ipv4Addr>().unwrap(), 0));
    }
    let ep = net::endpoint(&id, &cfg, listening.is_some()).unwrap();
    let conn = if listening.is_some() {
        println!("BOUND {}", ep.local_addr().unwrap());
        timeout(Duration::from_secs(30), async { ep.accept().await.unwrap().await.unwrap() }).await.unwrap()
    } else {
        ep.connect(read_line().parse().unwrap(), "seam").unwrap().await.unwrap()
    };
    timeout(Duration::from_secs(secs + 30), traffic(&conn, listening.is_some(), secs)).await.expect("soak stalled");
    ep.close(0u32.into(), b"complete");
    ep.wait_idle().await;
}

fn sample(start: Instant, counts: &[u64; 3]) {
    let ps =
        std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output().unwrap();
    assert!(ps.status.success());
    let rss: u64 = std::str::from_utf8(&ps.stdout).unwrap().trim().parse().unwrap();
    println!("SAMPLE {} {rss} {} {} {}", start.elapsed().as_secs(), counts[0], counts[1], counts[2]);
}

async fn traffic(conn: &quinn::Connection, server: bool, secs: u64) {
    let mut router = Router::new();
    let mut tasks = Tasks::default();
    let (copy, mut paste) = board(conn, &mut router, &mut tasks);
    let mut motion = router.datagrams(dgram::MOTION, 256);
    let mut audio = router.datagrams(if server { dgram::MIC } else { dgram::SPEAKERS }, 256);
    let _readers = router.start(conn);
    let (mut tx, rx) = if server { conn.accept_bi().await.unwrap() } else { conn.open_bi().await.unwrap() };
    write_msg(&mut tx, &Msg::Heartbeat).await.unwrap();
    let mut input = tasks.control(rx);
    let start = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut second = tokio::time::interval(Duration::from_secs(1));
    let mut seq = 0u32;
    let mut counts = [0u64; 3];
    let mut last = counts;
    let mut last_sample = start;
    let pcm = [25; mic::FRAME_BYTES];
    sample(start, &counts);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                seq += 1;
                if server {
                    link::send_datagram(conn, dgram::SPEAKERS, &speakers::encode(seq, 0, &pcm)).unwrap();
                } else {
                    source::send_motion(conn, &Motion { epoch: 1, seq: seq.into(), x: 3.0, y: 4.0 }).unwrap();
                    if seq.is_multiple_of(2) {
                        link::send_datagram(conn, dgram::MIC, &mic::encode_frame(seq / 2, seq.wrapping_mul(240), &pcm)).unwrap();
                    }
                }
            }
            Some(b) = motion.recv(), if server => {
                assert_eq!(decode::<Motion>(&b).unwrap().epoch, 1);
                counts[0] += 1;
            }
            Some(b) = audio.recv() => {
                let got = if server { mic::decode_frame(&b).unwrap().pcm } else { speakers::parse(&b).unwrap().2 };
                assert_eq!(got, pcm);
                counts[1] += 1;
            }
            Some(item) = paste.recv() => {
                assert!(matches!(item, Item::Text(t) if t.starts_with("sample ")));
                counts[2] += 1;
            }
            _ = second.tick() => {
                write_msg(&mut tx, &Msg::Heartbeat).await.unwrap();
                copy.try_send(Item::Text(format!("sample {seq}"))).unwrap();
                if last_sample.elapsed() >= Duration::from_secs(60) {
                    sample(start, &counts);
                    assert!(counts[1] > last[1] && counts[2] > last[2] && (!server || counts[0] > last[0]), "channel stopped");
                    last = counts;
                    last_sample = Instant::now();
                }
                if !server && start.elapsed().as_secs() >= secs {
                    write_msg(&mut tx, &Msg::Leave { epoch: 1 }).await.unwrap();
                    tx.finish().unwrap();
                    loop {
                        match input.recv().await.expect("missing final ack").unwrap() {
                            Msg::Heartbeat => {}
                            Msg::Ack { epoch: 1 } => break,
                            other => panic!("unexpected reply {other:?}"),
                        }
                    }
                    conn.closed().await;
                    break;
                }
            }
            m = input.recv() => match m.unwrap().unwrap() {
                Msg::Heartbeat => {}
                Msg::Leave { epoch: 1 } if server => {
                    write_msg(&mut tx, &Msg::Ack { epoch: 1 }).await.unwrap();
                    tx.finish().unwrap();
                    assert!(tx.stopped().await.unwrap().is_none());
                    break;
                }
                other => panic!("unexpected control frame {other:?}"),
            }
        }
    }
    sample(start, &counts);
    assert!(counts[1] > 0 && counts[2] > 0 && (!server || counts[0] > 0));
}
