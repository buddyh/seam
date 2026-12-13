//! Run alone in a release test process. Counters include both QUIC peers.
use super::*;
use crate::features::{Ctx, Env};
use std::time::Instant;

struct Usage {
    start: Instant,
    cpu: f64,
    wakes: u64,
    rss: u64,
}

impl Usage {
    fn sample() -> Self {
        // SAFETY: both calls fill the matching C structs for this process.
        unsafe {
            let mut info = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
            assert_eq!(libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V0, info.as_mut_ptr().cast()), 0);
            let info = info.assume_init();
            let mut usage = std::mem::MaybeUninit::uninit();
            assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
            let usage = usage.assume_init();
            let secs = |t: libc::timeval| t.tv_sec as f64 + f64::from(t.tv_usec) / 1e6;
            Self {
                start: Instant::now(),
                cpu: secs(usage.ru_utime) + secs(usage.ru_stime),
                wakes: info.ri_interrupt_wkups,
                rss: info.ri_resident_size,
            }
        }
    }

    fn report(self, phase: &str) {
        let end = Self::sample();
        let dt = self.start.elapsed().as_secs_f64();
        println!(
            "{phase} cpu={:.3}% interrupt_wakeups/s={:.2} rss_mib={:.2}",
            (end.cpu - self.cpu) * 100.0 / dt,
            (end.wakes - self.wakes) as f64 / dt,
            end.rss as f64 / 1048576.0
        );
    }
}

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let us = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e6;
    println!("{name} n={} p50_us={:.2} p99_us={:.2}", samples.len(), us(50), us(99));
}

#[test]
#[ignore = "run alone with --release --ignored --nocapture"]
fn profile() {
    crate::runtime().unwrap().block_on(async {
        timeout(Duration::from_secs(45), measure()).await.expect("loopback stalled");
    });
}

async fn measure() {
    let (a, b) = connected_pair().await;
    let (mut left, mut right) = (Router::new(), Router::new());
    let mut tasks = Tasks::default();
    let mut motion = right.datagrams(dgram::MOTION, 256);
    let mut mic_rx = right.datagrams(dgram::MIC, 64);
    let (copy, _paste) = board(&a, &mut left, &mut tasks);
    let (_copy, mut paste) = board(&b, &mut right, &mut tasks);

    // Keep the real Mac policy loops alive, with both devices switched off.
    let (features, rx) = watch::channel(Features { speakers: false, mic: false, clipboard: true });
    let (_focus, remote_active) = watch::channel(false);
    let (_settings, settings) = watch::channel(Default::default());
    let mut env = Env::fixed(features.borrow().clone(), false);
    env.features = rx;
    env.remote_active = remote_active;
    env.audio.settings = settings;
    let ctx = Ctx { conn: a.clone(), peer: "peer".into(), env };
    speakers::start(&ctx, &mut left, &mut tasks);
    mic::start(&ctx, &mut left, &mut tasks);
    let (_l, _r) = (left.start(&a), right.start(&b));

    tokio::time::sleep(Duration::from_secs(1)).await;
    let idle = Usage::sample();
    tokio::time::sleep(Duration::from_secs(5)).await;
    idle.report("idle");

    let mut samples = Vec::with_capacity(5000);
    let mut pace = tokio::time::interval(Duration::from_millis(2));
    let moving = Usage::sample();
    for seq in 0..5000 {
        pace.tick().await;
        let m = Motion { epoch: 1, seq, x: (seq % 1000) as f64, y: 50.0 };
        let t = Instant::now();
        source::send_motion(&a, &m).unwrap();
        let got = decode::<Motion>(&motion.recv().await.unwrap()).unwrap();
        samples.push(t.elapsed());
        assert_eq!(got, m);
    }
    moving.report("moving");
    report("motion", samples);

    let mut samples = Vec::new();
    for i in 0..300 {
        let item = Item::Text(format!("{i:01024}"));
        let t = Instant::now();
        copy.send(item.clone()).await.unwrap();
        let got = paste.recv().await.unwrap();
        samples.push(t.elapsed());
        assert_eq!(got, item);
    }
    report("clipboard", samples);

    // The disabled playback channel owns the original speakers tag. Use
    // another pair to time PCM delivery without opening an output device.
    let (c, d) = connected_pair().await;
    let mut speaker = Router::new();
    let mut spk_rx = speaker.datagrams(dgram::SPEAKERS, 512);
    let _reader = speaker.start(&c);
    let pcm = [42; mic::FRAME_BYTES];
    let (mut spk, mut mic) = (vec![], vec![]);
    let mut pace = tokio::time::interval(Duration::from_millis(5));
    for i in 0..1000 {
        pace.tick().await;
        let t = Instant::now();
        link::send_datagram(&d, dgram::SPEAKERS, &speakers::encode(i, 0, &pcm)).unwrap();
        let data = spk_rx.recv().await.unwrap();
        let (seq, _, got) = speakers::parse(&data).unwrap();
        spk.push(t.elapsed());
        assert_eq!((seq, got), (i, pcm.as_slice()));
        if i % 2 == 0 {
            let t = Instant::now();
            link::send_datagram(&a, dgram::MIC, &mic::encode_frame(i / 2, 0, &pcm)).unwrap();
            let data = mic_rx.recv().await.unwrap();
            let frame = mic::decode_frame(&data).unwrap();
            mic.push(t.elapsed());
            assert_eq!((frame.seq, frame.pcm), (i / 2, pcm.as_slice()));
        }
    }
    report("speakers", spk);
    report("mic", mic);
}
