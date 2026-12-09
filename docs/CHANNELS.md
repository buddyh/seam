# Channels

One QUIC connection per peer pair carries everything. Input uses the control
stream (a bidirectional stream opened by the source) plus motion datagrams.
Every other feature is a **channel** that shares the same connection.

## Wire

- Every datagram starts with a 1-byte tag from `proto::dgram`
  (`MOTION`, `SPEAKERS`, `MIC`, `SPEAKERS_WANT`, `CALL_STATE`).
- Every unidirectional stream starts with a 1-byte tag from `proto::stream`
  (`CLIPBOARD`, tag 1; `MONITORS`, tag 2). The rest of the stream belongs to
  that channel: `CLIPBOARD` carries clipboard items and `MONITORS` carries
  `layout::MonitorLayout` snapshots (4-byte length prefix plus postcard body,
  at most 16 KiB) from the Linux sink on connect and on display changes.
- Unknown tags are dropped, so adding a channel does not break an older peer.
  Changing the meaning of an existing tag needs a `PROTO_VERSION` bump.

## Adding a channel

1. Claim a tag in `proto.rs`.
2. Write the channel in its own module. It gets a `features::Ctx`:
   - `conn`: the connection, for `link::send_datagram` and `link::open_stream`.
   - `peer`: the peer's name.
   - `env.features`: a watch of the `[features]` toggles. The channel must
     follow changes while it runs, since the control API can flip them live.
   - `env.remote_active`: a watch that is true while the keyboard and mouse
     drive the receiving (Linux) machine. Both ends use the same meaning.
3. Register it in `features::start`, which runs before the router starts:
   `router.datagrams(tag, depth)` or `router.streams(tag)` returns a
   receiver, and the channel's task goes into the returned `Tasks`. Tasks are
   aborted when the connection ends, so restore any system state (default
   audio device, clipboard ownership) in a guard that also survives a crash,
   for example a state file checked at start.
4. Test it on loopback with `net::testing::connected_pair()`.

Datagram receivers drop new data when they fall `depth` behind; never block
the router. Large payloads go on streams, never on the control stream.

## Mic channel

`src/mic.rs` is the reference for a channel with system state to restore.
`mic/route.rs` talks to `pactl` through a `Pulse` trait, `mic/engine.rs` is
the routing state machine (no I/O, fake clock and fake audio system in the
tests), and `mic/linux.rs` and `mic/capture.rs` are the thin platform tasks.
Datagram payload: `seq u32 BE`, `timestamp u32 BE` (48 kHz sample frames), then
480 mono s16le samples (10 ms, 968 bytes with the tag). See the README for the
rules and the `SEAM_MIC_*` test switches.

## Call state (`CALL_STATE`, datagram tag 4)

`src/calls.rs` detects whether anyone is in a call and shares it, so the audio
channels can leave routing alone during one. Detection is read-only: it never
changes audio state.

What counts as a call (`Detector`):

1. An app that records a real microphone **and** plays audio at the same time.
   Streams and helper processes are grouped per app first, so Chrome's
   recording renderer plus its audio helper count as one "Google Chrome".
2. A known voice app (`VOICE_APPS` in `calls.rs`: Zoom, Teams, FaceTime and
   `avconferenced`, Webex, Discord, Slack, WhatsApp, Signal; bundle ids on the
   Mac, binaries on Linux) counts on recording alone, since a call may be
   muted at the output. `[audio] call_apps` adds more names (case-insensitive
   substrings of the app name or id).
3. Record-only tools (ffmpeg, `pw-record`, dictation, or a local meeting
   transcriber) are not calls. `[audio] call_ignore` (same matching) beats
   both rules.

- **Mac** (`calls/mac.rs`): CoreAudio process objects
  (`kAudioHardwarePropertyProcessObjectList`, then per process
  `IsRunningInput`, `IsRunningOutput`, `PID`, `BundleID`; macOS 14+). Helper
  bundles (`...helper...`) group under their parent app; `com.apple.WebKit.*`
  reads as Safari and `org.mozilla.plugincontainer` as Firefox (a WebKit
  helper serving another app's web view also reads as Safari). A process
  without a bundle (ffmpeg, python3) is its own app, grouped by pid. The name comes from
  `NSRunningApplication`, else the bundle id, else the executable. Excluded:
  this process, the bundle `dev.seam.*`, and any process whose executable is
  named `seam` or lives in `Seam.app`. That includes the other seam daemon on
  the same Mac.
- **Linux** (`calls/linux.rs`): `pactl -f json list sources`, `source-outputs`
  and `sink-inputs`, through the `Pulse` trait (fake in tests). Recording: an
  uncorked stream on a non-monitor source. When nothing is recording, a poll
  makes one `pactl` call. Playing: an uncorked sink input. Streams
  group by `application.process.id`, else binary, else app name. Left out:
  monitor sources, streams whose app, binary, node or media name starts with
  `seam`, Lan Mic's `input.lan_mic`, and peak meters. A stream on `seam_mic`
  counts as recording: an app using the Mac's mic.
- Polled every 1 s on a blocking thread. A call ends 3 s after the last
  qualifying app stops. A failed poll keeps the last state.
- Wire: `active u8 (0|1) | count u8 (0..8) | (len u8 (0..64) | utf8)*`, 600
  bytes at most. Each side sends its local state every 1 s and on change. A
  malformed datagram is dropped. The peer's state reads as no call when the
  connection ends or nothing arrives for 3 s. No `PROTO_VERSION` bump: older
  peers drop the unknown tag.
- In code: `Env.calls` (`Calls::local()`, `Calls::peer()` watches,
  `Calls::any_active()`).

## Testing against the real machines

Use a separate instance so the live install keeps running:

```sh
SEAM_CONFIG_DIR=/tmp/seam-a seam init --name a-test
# pair the two test instances with `seam peer-add`, set listen to a spare port
SEAM_CONFIG_DIR=/tmp/seam-a seam run --no-input
```

## Clipboard channel

`src/clipboard.rs` carries every item on its own unidirectional stream:
`tag CLIPBOARD | kind u8 | seq u64 BE | len u32 BE | payload`.

- Kind 0 is UTF-8 text, at most 1 MiB. Kind 1 is a PNG file (signature
  checked), at most 32 MiB by default. Set `SEAM_CLIPBOARD_MAX_IMAGE_MIB`
  (1 to 256) on a machine to change both what it sends and what it accepts. A
  larger item is skipped with a log line; the peer refuses it by the header
  length before allocating. Unknown kinds are ignored.
- Text times out after 10 s and an image after 60 s. Header reads time out
  after 10 s.
- Inbound memory is bounded: up to 2 text items and 1 image are held, from
  the end of the header until the item is applied or dropped. Text has its own
  permits, so a slow image never blocks text.
- If the clipboard holds both text and an image, the type the source lists
  first is sent. macOS converts TIFF to PNG; Wayland shares `image/png` only.
- Password-manager items are never sent. macOS polls `changeCount` every
  150 ms; `changeCount` moves only on `clearContents`, and apps set the text
  before their `org.nspasteboard` concealed, transient or auto-generated
  marker. So a changed pasteboard is read only after a 40 ms settle with no
  further change, and again if the count moved. A marker set later than the
  settle is not seen. Wayland needs no settle: a source announces all its mime
  types, including `x-kde-passwordManagerHint`, with the offer, before the
  selection is set.
- Items older than the last applied `seq` are dropped, so a newer copy always
  wins over a slow older image.
- Every item sent and every item applied is also recorded in the daemon's
  in-memory clipboard history (`src/clipboard/history.rs`), which the control
  API lists and copies back (docs/CONTROL.md, "Clipboard history"). Copying an
  item back writes the clipboard as another app would, so it goes out again
  as a normal local copy.
