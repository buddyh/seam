# Daemon latency and resource use

The most consistent change was on an idle connection. Interrupt wakeups fell
96% and CPU time fell 90% with the Mac's mic and speakers disabled. The 5 ms
scheduler probe now runs only while speakers are routed. Disabled channels
wait for settings changes instead of polling their policy every 50 ms.
The off request still goes out every second.

## Results

Measured on Apple silicon with Rust 1.95.0 in release mode, December 2026.
Each cell is the median of five runs, alternating baseline (44a5c22) and
updated code (c9dc53d) on the same Mac. CPU is a percentage of one core.
RSS is the resident size at the end of the phase. Both peers, the Tokio
runtime and the generator run in one test process.

| Phase | CPU before | CPU after | Interrupt wakes/s before | After | RSS before | RSS after |
|---|---:|---:|---:|---:|---:|---:|
| Connected, idle | 0.384% | 0.038% | 163.47 | 6.80 | 11.55 MiB | 11.58 MiB |
| Moving, 500 Hz target | 6.521% | 6.682% | 532.01 | 514.90 | 11.73 MiB | 11.73 MiB |

| One-way latency in microseconds | Samples per run | Before p50 | After p50 | Before p99 | After p99 |
|---|---:|---:|---:|---:|---:|
| Pointer motion | 5,000 | 110.46 | 115.92 | 1,536.62 | 860.88 |
| Clipboard, 1 KiB text | 300 | 62.88 | 58.42 | 236.50 | 190.75 |
| Speakers, 5 ms stereo PCM | 1,000 | 140.04 | 144.21 | 1,740.67 | 1,255.04 |
| Mic, 10 ms mono PCM | 500 | 85.58 | 76.50 | 1,491.33 | 915.58 |

Moving CPU and typical pointer latency rose slightly. Run-to-run variation
was larger. Pointer p99 ranged from 0.56 to 3.11 ms before and 0.72 to
8.27 ms after. In the slowest updated run both audio p99s reached 14 ms.
These samples do not establish a consistent speedup under load. Motion
encoding now uses stack scratch space. Display, peer and seam lists are
borrowed during edge checks, which are outside the timed path.

## Reproduce

From a clean checkout at each revision on macOS, run the profile alone.

```sh
SEAM_CONFIG_DIR="$(mktemp -d)" cargo test --locked --release --bin seam \
  loopback::latency::profile -- --exact --ignored --nocapture
```

The test uses temporary in-memory identities, loopback QUIC, ephemeral
ports, in-memory clipboards and real Mac audio policy tasks with both
features off. Leave SEAM_MIC_FORCE_ACTIVE_FILE unset. No event tap, virtual
input device, system clipboard, capture or playback is needed.

After one second of warmup the test samples five seconds idle and ten
seconds moving. It uses getrusage for process CPU and proc_pid_rusage for
interrupt wakeups and RSS. Pointer and PCM timings start before encoding
and stop after routing and decoding. Each sample waits for delivery before
the next send, so a stall can bunch subsequent ticks. Clipboard timing
runs from the local copy queue to the receiving board. Percentiles use
nearest rank. The idle phase excludes platform clipboard polling, call
detection, input capture, the control socket and the desktop app.

Audio numbers measure delivery of complete chunks. A physical measurement
also includes capture, network transit, buffering and hardware output.
Both receive buffers start with a 40 ms target. To check a real speaker
path during an intentional test, follow the [speaker runbook](../tests/manual/speakers.md)
and record the receiver's transit, fill, out, e2e estimate, underruns and
clock offset. Loopback timings alone cannot predict acoustic latency.
