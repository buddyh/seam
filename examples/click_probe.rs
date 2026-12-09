//! Listens on an input device (use BlackHole 2ch) and prints the wall-clock
//! time of each click, for measuring speakers latency end to end:
//!
//! ```sh
//! cargo run --release --example click_probe -- "BlackHole 2ch" 60
//! ```
//!
//! A click is a burst of high frequencies (the signal is differentiated, so a
//! steady low tone on the same device is ignored) after at least half a second
//! of quiet. The time is unix microseconds, corrected for the device's capture
//! latency.

#[cfg(target_os = "macos")]
fn main() {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let mut args = std::env::args().skip(1);
    let want = args.next().unwrap_or_else(|| "BlackHole 2ch".into()).to_lowercase();
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
    let host = cpal::default_host();
    let dev = host
        .input_devices()
        .expect("listing input devices")
        .find(|d| d.description().is_ok_and(|n| n.name().to_lowercase().contains(&want)))
        .expect("no such input device");
    let cfg = dev.default_input_config().expect("input config");
    let (rate, ch) = (cfg.sample_rate() as f64, usize::from(cfg.channels()));
    let mut quiet = u64::MAX;
    let mut prev = 0.0f32;
    let stream = dev
        .build_input_stream(
            cfg.config(),
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let ts = info.timestamp();
                let age = ts.callback.saturating_duration_since(ts.capture);
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let first = now.saturating_sub(age).as_micros() as f64;
                for (i, f) in data.chunks_exact(ch).enumerate() {
                    let v = (f[0] - prev).abs();
                    prev = f[0];
                    if v > 0.2 && quiet as f64 > rate * 0.5 {
                        println!("click wall_us={:.0}", first + i as f64 * 1e6 / rate);
                    }
                    quiet = if v > 0.2 { 0 } else { quiet.saturating_add(1) };
                }
            },
            |e| eprintln!("input error: {e}"),
            None,
        )
        .expect("building input stream");
    stream.play().expect("starting input stream");
    std::thread::sleep(Duration::from_secs(secs));
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("click_probe needs macOS");
}
