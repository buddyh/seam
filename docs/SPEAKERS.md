# Speakers

The Linux box's audio plays on the Mac's current output. It is on by default and
follows `[features] speakers` in `config.toml`, live, without reconnecting.

## What happens

On the Linux machine (sink role), while connected and enabled:

1. seam saves the current default sink, loads a null sink named
   `seam_speakers` ("Seam: Mac speakers") through `pactl`, moves the playback
   streams that sit on the saved default onto it and makes it the default.
   Other streams are pinned where they are (see "Bystander streams").
2. `parec` captures its monitor (s16le, 48 kHz, stereo, 5 ms latency). Each
   5 ms chunk goes to the Mac as one `proto::dgram::SPEAKERS` datagram.

On the Mac (source role), a jitter buffer feeds a cpal output stream on the
default output device. The stream is rebuilt within a second if the default
output changes.

## Wire

After the tag byte: `seq: u32 LE`, `capture_us: u64 LE` (sender wall clock,
unix microseconds), then 960 bytes of PCM (240 frames, s16le stereo, 48 kHz).
That is 973 bytes per datagram, 200 per second, about 1.6 Mbit/s. PCM avoids
codec latency and a dependency; Opus is the way out if this ever has to cross
a slow link.

## Jitter buffer and drift correction

`src/speakers/jitter.rs` holds the logic and is unit tested on both machines,
including ten simulated minutes at plus and minus 150 ppm clock drift, with
44.1 kHz outputs and with random network delay spikes.

- Playback starts when the buffer holds the target (40 ms to begin with).
- Drift: the two clocks differ, so the smoothed fill is steered back to the
  target by changing the resampling ratio by at most 1 percent (typically
  0.01 percent). No sample is dropped or repeated in the steady state. A linear
  resampler also covers outputs that run at 44.1 kHz.
- Loss and reordering: a gap in `seq` is filled with silence so timing holds.
  If the missing chunk arrives out of order before its silence plays, it
  replaces the silence (`reord`). Otherwise late and duplicate chunks are
  dropped (`late`). The tail of a long stall (chunks over 100 ms later than the
  best arrival) is dropped (`stale`) instead of played late. If 40 stale chunks
  in a row arrive at a steady delay, the path got slower for good: the delay
  estimate starts over and audio flows again.
- Target: follows arrival jitter. It is the larger of the 99.5th percentile of
  arrival delay variation plus 12 ms, and the worst stall in the last 60 s
  plus 5 ms (up to 80 ms). It never goes below 30 ms and comes down slowly,
  5 ms per 10 s. An underrun adds 10 ms at once.
- An underrun fades out, plays silence and rebuffers to the target. A backlog
  more than 100 ms above the target is cut back to the target (an overrun).

## Logs

The Mac logs one line every 5 s:

```
speakers: dev="BlackHole 2ch" fill=36.1ms target=30.0ms jitter=9.0ms
  underruns=0(+0) overruns=0(+0) lost=0 late=0 reord=0 stale=0 dropped=0fr transit=6.9ms
  out=5.3ms e2e~48.4ms rtt=1.4ms max_gap=24ms lag=8ms adj=-0.0231% bad=0
```

- `fill`, `target`, `jitter`: buffer state. `adj` is the rate steering.
- `underruns`, `overruns` (total, then the change since the last line),
  `lost`, `late`, `stale`, `dropped`: the glitch counters.
- `transit`: newest chunk's arrival time minus its capture time. It needs both
  wall clocks (NTP synced) and is off by their offset, a few ms.
- `out`: output latency the device reports. `e2e` is `transit + fill + out`.
- `max_gap`: longest wait between datagrams. `lag`: how late a 5 ms timer
  fired. When both are high together, the Mac was too busy, not the network.

The Linux side logs `speakers: sending sent=N errs=N max_gap_ms=N` every 10 s.

## Output device

`SEAM_AUDIO_OUT="BlackHole 2ch" seam run` picks the output device by name
(case-insensitive substring) instead of the system default. Tests use it so
nothing plays on the speakers.

## When audio is routed

The Mac's `[audio]` policy decides when speakers are wanted:

- `speakers_mode = "manual"` (default): `[features] speakers` alone decides.
  While it is on, the Mac wants Linux audio regardless of keyboard/mouse focus,
  so audio on either machine is never interrupted by a pointer crossing.
- `speakers_mode = "auto"`: `[features] speakers` allows routing, and audio
  routes to the Mac only while focus is on the Linux machine (starting after
  focus stays there for 300 ms, and stopping 2 s after focus returns).
- `call_guard = true` (default): in `auto` mode, if a call is active on either
  machine (`dgram::CALL_STATE`, see `docs/CHANNELS.md`), the current speakers
  routing stays frozen until the call ends. `manual` mode ignores `call_guard`.

The Linux box routes its audio to the Mac only while its own `speakers` feature
is on and the Mac has said it wants speakers within the last 3 seconds. The
Mac sends `dgram::SPEAKERS_WANT` (one byte, 1 or 0) on every change and every
second. Silence means off. So switching the feature off on the Mac, switching
away in `auto` mode, or losing the Mac gives the Linux box its audio back
within 3 seconds.

## Real output only (and optional Lan Mic coexistence)

seam takes over the default sink only if it is a real output, not a seam-owned
or Lan Mic virtual sink. Specifically, seam checks whether the default sink
name starts with `seam_` or `lan_mic` (for example another seam instance's
sink, or `lan_mic_bridge` when coexisting with [Lan Mic](https://github.com/buddyh/lan-mic)).
If so, seam does nothing: it logs once that there is no real output device to
take over, stays idle, and checks again every 5 seconds. For example, on setups
where a display sleeps and its HDMI audio sink disappears, PipeWire can fall
back to a virtual bridge sink; skipping `lan_mic*` and `seam_*` avoids looping
mic audio back to the Mac speakers.

Any other null sink is allowed, on purpose: it is the user's choice (for
example a silent holding sink for tests). Only the `seam_` and `lan_mic` name
prefixes are checked; a name check is reliable, while the module list cannot
see null sinks that PipeWire creates itself.

## Bystander streams

WirePlumber gives some playback streams follow-default metadata
(`target.node=-1`, `target.object=-1`), which causes any `set-default-sink` to
pull streams onto the new default even when they belong on a specific sink.
This matters generally for pinned streams and specifically for optional
coexistence with Lan Mic (whose `"LanMic"` stream targets `lan_mic_bridge`
while carrying follow-default metadata). Every default change seam makes
(enable and restore) is therefore wrapped: seam records each stream's sink
first, changes the default, then watches for up to 500 ms (WirePlumber moves
streams a moment later) and moves back every stream whose sink changed. If a
bystander cannot be moved back and is still on the Seam sink, enabling fails
and is rolled back; one stuck elsewhere is logged by name. The same applies in
reverse on restore.

The default change is only the first hazard. A bystander bridge stream can
also reconnect later and start on the current default (the Seam sink). While a
session is active, a guard runs every second and looks for streams on the Seam
sink that seam did not move itself and that match the coexistence rule: their
`target.object` names a `lan_mic*` or `seam_*` sink, or their application name
matches `LanMic` (case-insensitive, mapped to `lan_mic_bridge`). Matching
streams are moved back to their home sink. Ordinary apps that start during a
session stay on the Seam sink; that is the feature. Streams seam moved stay
too. Moving a stream gives it an explicit target, so a follow-default stream
becomes a pinned one.

Capture streams get the same treatment. Streams that record "the default
monitor" move when the default sink changes. Before each default change seam
records every capture stream that is not its own (application name
`seam-speakers` and `target.object` equal to this instance's sink), moves back
any that changed source within the 500 ms settle window, and keeps each one's
id, source and app name in the state file. Optional coexistence examples
include Lan Mic's `input.lan_mic` loopback capture.

The guard is narrower than for playback. It moves a capture off the Seam
monitor only if it matches a recorded entry by id, app name and `object.serial`
(PipeWire reuses ids; without a serial, id and app decide) and either follows
the default (no `target.object`, or -1) or names a known sink whose monitor is
the recorded source (such as a `lan_mic_bridge` loopback, so a late
WirePlumber move is undone). A stream that names the Seam sink or its monitor,
such as OBS or `parec` recording it on purpose, or one the user dragged there,
stays. Seam's own `parec` stays too. Restore moves captures off the Seam
monitor before the sink is unloaded: to the recorded source, else to the
monitor of the sink the stream names, else to the monitor of the default as it
will be after restore (the previous default, or the user's new choice).
Restore skips streams that name the Seam sink. Once restore has begun, a guard
tick still running moves nothing. A follow-default capture that is moved back
this way becomes pinned to that monitor: it no longer follows the default,
including after the Seam sink is gone.

Otherwise, the only streams that move onto the Seam sink are the ones seam
moves itself, from the previous default, and ordinary new apps. Streams pinned
to any other sink (including `lan_mic_bridge` when present) stay put. This is
checked with a fake audio server in the unit tests, and by reading `pactl list
sink-inputs` on the Linux box, not by playing audio.

## One sink per instance

The sink name is per instance. The default listen port 7461 keeps
`seam_speakers` ("Seam: Mac speakers"). Any other port uses
`seam_speakers_<port>` ("Seam: Mac speakers (<port>)"). The state file records
the sink name (files from older builds mean `seam_speakers`), and recovery
cleans up the recorded name first, then the instance's own. The startup sweep
and `claim` unload only null sinks with exactly those names, so a test
instance with its own `SEAM_CONFIG_DIR` and port cannot tear down the live
sink. Because `seam_` names count as seam-owned, an instance never takes over
another instance's sink as the user's output either.

## Restoring the Linux box

Everything seam changes is written to `speakers-state.json` (mode 0600, replaced
atomically) in the config dir before it changes: the previous default, the
module id, and the ids of the streams moved. Only streams that were on the
previous default move to the Seam sink; a stream pinned elsewhere is left
alone. It is undone when:

- routing turns off or the connection ends (destructor),
- the process gets SIGTERM, SIGINT or SIGHUP. One shared hook
  (`src/shutdown.rs`) runs the speakers and mic restores, then exits,
- seam starts again after a crash or SIGKILL (`recover_stale` at start).

Restoring unloads only its own module. Only startup recovery and `claim` also
sweep leftover null sinks with this instance's own sink name. Moved streams go
back to the previous default. A stray Lan Mic or seam stream left on the Seam
sink goes back to its home sink, never to a real output. Any other stream left
there follows the default.

One session owns the sink at a time, in two ways. Inside the process, a new
connection waits for the old one to finish restoring (a reconnect). Across
processes, the owner holds an exclusive `flock` on `speakers.lock` in the
config dir. A second `seam run` on the same dir neither recovers nor creates
anything while it is held.

Restoring sets the default back only if the default is still the Seam sink. If
you changed the default sink by hand while connected, seam leaves your choice
alone. If the saved sink has disappeared (a USB device that was unplugged),
seam leaves the default to the audio server. Lan Mic's `lan_mic` and
`lan_mic_bridge` are never touched, and streams that follow the default are
pinned as described above.

Chunk numbers keep counting across sessions (a process-wide counter). If the
Mac still sees 50 chunks in a row behind its expected number, it follows the
new counter.

## Latency test

`examples/click_probe.rs` listens on BlackHole and prints the wall-clock time
of each 6 kHz click. With `SEAM_AUDIO_PROBE=1` on the Linux instance, seam logs
the capture time of each click it sends. A script plays a click track into
the instance's seam sink with `paplay`; the difference of the two times,
corrected by the NTP offset between the machines, is the latency from the Linux capture to
the Mac's device input. See `docs/CHANNELS.md` for running test instances and
`tests/manual/speakers.md` for the safe manual procedure.
