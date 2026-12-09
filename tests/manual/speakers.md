# Manual speakers test (safe procedure)

Unit tests cover the logic with fakes. Run this only when you need to hear or
record the real path. It is built so nothing can reach a real speaker on
either machine. Read all of it first.

## Rules

- Never play into the default sink or an HDMI or USB sink. Every tone player
  gets an explicit `--device=seam_speakers_<port>` (or `--target`).
- On the Mac, set `SEAM_AUDIO_OUT="BlackHole 2ch"`. If no device matches,
  seam plays nothing; it does not fall back to the default output.
- Use a temporary `SEAM_CONFIG_DIR` and your own port on both machines. Never
  touch the live `seam.service` or its config.
- Run the Mac test from a terminal that already has microphone permission.
  Never as a LaunchAgent or `launchctl submit`: creating a stream on BlackHole
  raises a microphone prompt that blocks all BlackHole use until cleared.
- BlackHole may be shared with other tools. Use a tone or click at a frequency
  nothing else uses (6 kHz click, 2.5 kHz tone), and detect it with a filter.

## Linux box preparation (read-only checks first)

1. Check `pactl get-default-sink`. It must print a real hardware sink (HDMI,
   USB, analog). If it prints a `seam_*` or `lan_mic*` sink, or is empty
   (for example display off and HDMI sink absent), stop: seam stays idle there
   by design, and there is nothing to test. Note the sink name; it is what
   restore must put back.
2. Start the test sink instance with its own config dir and a port other than
   7461, so its sink is `seam_speakers_<port>`:

   ```sh
   systemd-run --user --unit seam-spk-test \
     -E SEAM_CONFIG_DIR=$HOME/.config/spk-test \
     /path/to/seam/target/release/seam run --no-input
   ```

## Run

Start the Mac instance (`SEAM_CONFIG_DIR=<temp> SEAM_AUDIO_OUT="BlackHole 2ch"
seam run --no-input`). Within about 2 seconds the Linux box logs
`Seam sink is now the default`. Play test audio only into the seam sink
(`seam_speakers_<port>` for a test port):

```sh
paplay --device=seam_speakers_<port> /tmp/tone.wav
```

Watch the Mac log line (`speakers: dev="BlackHole 2ch" ... underruns=...`).
Record BlackHole with `cargo run --release --example click_probe` to inspect
latency and clicks.

## Stop, in this order

1. Stop every tone player you started, each by its own PID.
   A stream still running when the sink is unloaded is moved to the default
   sink, so do not leave one running.
2. Stop seam on the Mac, then on the Linux box
   (`systemctl --user stop seam-spk-test`). SIGTERM restores the default sink.
3. Check that `pactl get-default-sink` prints the sink from step 1 of the
   preparation and that `pactl list short sinks` no longer lists
   `seam_speakers_<port>`.

## Checks worth doing

- Toggle `[features] speakers = false` on the Mac while connected: within
  about 3 seconds the Linux box restores its default (no audio into the void).
- `kill -9` the Linux box seam, then start it again: the stale state file is
  recovered at start and the default is back on the original sink.
- Start a second `seam run` on the same config dir: it must not tear down the
  first one's sink.
- With the live `seam.service` (port 7461) running, the test instance's port
  gives it a different sink name; neither touches the other's sink.

## Optional: Lan Mic coexistence check

Run these extra read-only checks only if the Linux machine also runs
[Lan Mic](https://github.com/buddyh/lan-mic) (`lan_mic_bridge` / `LanMic`
stream). Never run `pactl set-default-sink` by hand during this check, because
Lan Mic's follow-default playback stream moves with manual default changes.

1. Before starting the test instance, confirm Lan Mic's follow-default
   metadata exists (read-only):

   ```sh
   pactl list sink-inputs              # note the LanMic stream id; target.object = "lan_mic_bridge"
   pactl list short sinks              # map sink indexes to names
   pw-metadata 0 | grep -E 'target\.(node|object)'
   ```

   Look for `target.node` / `target.object` of `-1` on the LanMic stream's
   node (find the node id with `pw-dump`). If it is missing, the bystander pin
   is not being exercised.
2. About half a second after `Seam sink is now the default`, verify read-only
   that the LanMic stream is still on `lan_mic_bridge` (`pactl list
   sink-inputs`, checking the `Sink:` index against `pactl list short sinks`).
   The guard re-checks every second, so it stays pinned even if Lan Mic
   reconnects.
3. After stopping the test instance, verify the LanMic stream is still on
   `lan_mic_bridge`.
