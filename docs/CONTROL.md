# Control API

The daemon (`seam run`) serves a local control API for the menu bar app,
`seam status` and `seam ctl`. It is the only thing a UI should talk to.

## Transport

- A Unix stream socket named `control.sock` in the config dir
  (`~/.config/seam/control.sock`, or `$SEAM_CONFIG_DIR/control.sock`).
- Mode `0600`. The daemon also checks the peer's user id (`getpeereid` on
  macOS, `SO_PEERCRED` on Linux) and closes any connection from another user
  without a reply.
- A stale socket from a crash is removed at start. If another daemon answers
  on it, the new daemon refuses to take it over and runs without a control
  API (it logs a warning).
- Unix socket paths are limited to 103 bytes on macOS. A longer config dir
  disables the API with a clear log line; use a shorter `SEAM_CONFIG_DIR`.
- If the socket is missing or refuses connections, the daemon is not running.

## Protocol

JSON lines: one JSON object per line, UTF-8, `\n` terminated, at most 64 KiB.

Request:

```json
{"id": 1, "cmd": "status"}
```

`id` is any JSON value (use a number). The response echoes it. Omit it and
the response carries `null`. Extra fields are named per command below.

Response, on success and on failure:

```json
{"id": 1, "ok": true, "data": {}}
{"id": 1, "ok": false, "error": "unknown feature \"x\"; known: clipboard, speakers, mic"}
```

Events are pushed on a connection after `subscribe`. They have no `id`:

```json
{"event": "status", "data": {}}
```

Responses and events can interleave on a subscribed connection; match
responses by `id` and treat any line with an `event` key as an event.

Compatibility rules for clients:

- Ignore unknown fields in `data` and unknown `event` names.
- `hello` returns `api`, the protocol version. It is 1 now. A change that
  removes or renames a field, or changes a meaning, bumps it. Adding fields,
  commands or events does not.
- `proto` in `hello` is the daemon-to-daemon wire version, for display only.

## Commands

### hello

Returns `{"api": 1, "app": "seam", "version": "0.1.0", "proto": 3, "role": "source"}`.
`role` is `source` (a Mac, which can also receive) or `sink` (Linux).

### status

Returns the full state:

```json
{
  "name": "mac",
  "fingerprint": "ab12...64 hex...",
  "role": "source",
  "input": true,
  "displays": [
    {
      "id": "cg:1111:2222:aaaa0001",
      "name": "Ultrawide 40\"",
      "x": 0.0, "y": 0.0, "width": 3840.0, "height": 1600.0,
      "scale": 1.0, "primary": true
    }
  ],
  "peers": [
    {
      "name": "linux-box",
      "fingerprint": "cd34...",
      "addr": "192.0.2.10:7461",
      "edge": "right",
      "connected": true,
      "remote_addr": "192.0.2.10:7461",
      "latency_ms": 3,
      "monitors": [
        {
          "id": "HDMI-A-1", "name": "External 24\"",
          "x": 0.0, "y": 0.0, "width": 1920.0, "height": 1080.0,
          "scale": 1.0, "primary": true
        }
      ]
    }
  ],
  "seams": [
    {
      "monitor": "cg:1111:2222:aaaa0001",
      "monitor_name": "Ultrawide 40\"",
      "edge": "bottom",
      "start": 0.25, "end": 0.75,
      "peer": "linux-box",
      "peer_monitor": "HDMI-A-1",
      "peer_monitor_name": "External 24\"",
      "peer_edge": "top",
      "peer_start": 0.0, "peer_end": 1.0,
      "active": true,
      "status": "active"
    }
  ],
  "focus": {"where": "local", "peer": null},
  "secure_input": {"active": false, "app": null, "blocked": false},
  "features": {"clipboard": true, "speakers": true, "mic": false},
  "audio": {
    "speakers_mode": "manual", "mic_mode": "auto", "call_guard": true,
    "speakers_routed": false, "mic_routed": false, "held": false,
    "call": {
      "local": {"active": false, "apps": []},
      "peer": {"active": true, "apps": ["Google Chrome"]}
    }
  },
  "permissions": {"accessibility": true}
}
```

- `input` is false for `seam run --no-input` (nothing is captured or replayed).
- `displays` lists this machine's online displays in logical top-left-origin
  coordinates, with stable hardware-backed IDs on macOS and Hyprland connector
  names on Linux.
- `peers` lists every peer in config.toml. `addr` and `edge` are null when
  unset (the sink has no `addr`). `remote_addr` and `latency_ms` are null
  while not connected. `latency_ms` is the QUIC round-trip time in whole ms.
  `monitors` lists the connected peer's online displays (or a single synthesized
  entry from `Msg::Screen` when connected to an older sink).
  `allow_control` is this Mac's permission for the paired key. `accepts_input`
  is the remote input capability (null offline, assumed true for legacy Linux).
  `audio_peer` identifies the connection with audio and call detection.
- `receiving_from` names the peer currently driving this Mac or is null.
- `seams` lists the configured `[[seams]]` rules, each enriched with `active`
  (bool) and `status` (`active`, `source_disconnected`, `input_off`, `peer_offline`, or
  `target_disconnected`). When a peer has one or more `[[seams]]` entries,
  they replace that peer's legacy `edge`.
- `focus.where` is `local` or `remote`. When `remote`, `focus.peer` names the
  machine that currently receives the keyboard and mouse. On the sink,
  `remote` means the source is driving this machine.
- `secure_input.active` is true while an app holds macOS Secure Event Input.
  Focus then stays on the Mac and the edge does not cross. `app` names the
  holder when known. `blocked` turns true when an edge hit was refused for this
  holder, and resets when the holder changes or secure input ends. Always `active: false` on the sink.
- `features` has one boolean per channel. New channels add keys.
- `audio` is the audio policy (see [set_audio](#set_audio)). `speakers_mode`
  and `mic_mode` are `manual` or `auto`; `call_guard` is a bool. `speakers_routed`
  and `mic_routed` are what the Mac is asking for right now: speakers are
  wanted from the Linux box, the mic is being captured. They stay false on the
  sink, which never decides.
- `audio.held` is true while the call guard is freezing at least one channel:
  `call_guard` is on, a call is active on either machine (`audio.call`), and
  at least one channel is in `auto` mode with its `features` switch on. It is
  always false on the sink and for manual channels. While held, an active
  route stays as it is (a Linux call using the Mac mic is not cut when focus
  returns) and an idle route does not start. When the call ends, focus is
  judged afresh with the normal 300 ms settle and 2 s hold. The `audio` event
  is pushed when `held` changes.
- `audio.call` is the call state: `local` on this machine, `peer` as the other
  machine last reported it. `active` is true while an app is in a call
  (an app records a real mic and plays audio, or a known voice app records;
  it ends 3 s after the last one stops); `apps` holds display names, sorted,
  at most 8. `peer` reads `active: false` while disconnected or when the peer
  has been silent for 3 s. Status is pushed to subscribers when either changes.
  See docs/CHANNELS.md, "Call state".
- `permissions` holds only the keys that apply on the platform. On macOS:
  `accessibility` (true when granted; without it the tap cannot start).
  Linux reports none yet. Microphone permission is not reported yet.

### subscribe / unsubscribe

`subscribe` answers with the current status as `data` and then pushes
`{"event":"status","data":<status>}` whenever the status changes: a peer
connects or drops, focus moves, a feature or peer changes, or latency changes
by a whole millisecond (checked once a second). Events carry the full status,
so a client can replace its state. A subscribed connection also receives
`clip_history` events (see [Clipboard history](#clipboard-history)).
A subscribed connection also receives `{"event":"audio","data":<status.audio>}`
right after each status event in which the `audio` object changed (a mode, a
routing change, a call starting or ending).
`unsubscribe` stops them all. Commands keep working while subscribed.

### set_feature

`{"cmd":"set_feature","feature":"clipboard","enabled":true}`

Turns a channel on or off in the running daemon (channels follow the change
without reconnecting) and saves it to `[features]` in config.toml. Returns the
new `features` map. Unknown feature names fail.

### set_audio

`{"cmd":"set_audio","speakers_mode":"auto","mic_mode":"manual","call_guard":false}`

Changes any subset of the `[audio]` settings in the running daemon and saves
them to config.toml, keeping every other key. Returns the `audio` object of
`status`. Unknown keys and bad values fail and change nothing; the error names
the valid choices.

- `speakers_mode` (default `manual`) and `mic_mode` (default `auto`):
  - `manual`: the channel's `features` switch alone decides. On means routed
    until turned off, whatever the focus. For the mic, the macOS mic indicator
    stays lit while it is on.
  - `auto`: the switch allows it, and routing follows focus. It starts after
    focus has stayed on the other machine for 300 ms, and ends 2 s after
    focus returns.
- `call_guard` (default `true`): while a call is active on either machine,
  auto channels keep their routing as it is (see `audio.held` in `status`).
  Manual channels ignore it: the switch always wins. Changes apply to a
  running daemon at once.

The Mac decides for both channels; the sink needs no setting. The sink obeys
what the Mac sends: it routes speakers while its own switch is on and the
Mac's want is fresh, and routes the mic while PCM arrives.

### force_local

`{"cmd":"force_local"}`

Takes the keyboard and mouse back to the Mac, like the Ctrl+Option+Esc hotkey.
On the source it leaves the remote machine at once. On the sink it asks the
connected source to do so (`TakeBack`), so it also works from the
Linux side. Returns `{"was_remote": bool}`, true if focus was remote when
asked. Harmless when focus is already local.

### peer_remove

`{"cmd":"peer_remove","name":"linux-box"}`

Deletes the peer from config.toml and closes its connection. The daemon stops
dialling it (source) or accepting it (sink) at once, and its key is refused
at the next TLS handshake (the trusted key list is live, no restart).

### peer_update

`{"cmd":"peer_update","name":"linux-box","addr":"192.0.2.10:7461","edge":"bottom"}`

Changes a peer in config.toml. Each field is optional: absent leaves it alone,
`null` clears it, a value sets it. `addr` is `host:port` as an IP address;
`edge` is `left`, `right`, `top`, or `bottom`. Returns `{"restart_required": false}`.
Both `addr` (at next connect) and `edge` apply live without restarting.

To change incoming Mac control, send a boolean `allow_control` and the
peer's current `fingerprint` with its name. The daemon checks the key and
renegotiates the affected link. This permission defaults to false.

### set_seams

`{"cmd":"set_seams","seams":[{"monitor":"cg:1111:2222:aaaa0001","edge":"bottom","start":0.25,"end":0.75,"peer":"linux-box","peer_monitor":"HDMI-A-1","peer_edge":"top"}]}`

Replaces `[[seams]]` in config.toml and applies the new routing live without
restarting the daemon. Each seam links a normalized segment `[start, end]`
(default `0.0..1.0`, at least 2% wide) on `edge` of local `monitor` (an exact
display id from `status.displays`, or `"main"`) to a normalized segment
`[peer_start, peer_end]` on `peer_edge` (default opposite of `edge`) of `peer`
(and optional `peer_monitor`; omit for the peer's whole layout). Overlapping
source segments on the same `(monitor, edge)` or overlapping return segments on
the same `(peer, peer_monitor, peer_edge)` are rejected without modifying disk
state. Touching splits (for example `0.0..0.5` and `0.5..1.0`) are allowed.
Returns `{"seams": [...], "restart_required": false}`.

## Clipboard history

The daemon remembers the last clipboard items that went through the
clipboard channel: each local copy it sends to the peer and each peer item it
applies here, text and PNG, with the machine it came from and the time. The
list is newest first. Copying something already in the list moves it to the
top instead of adding it twice.

- `[clipboard] history` in config.toml sets how many items are kept (default
  50, at most 500, `0` turns the history off). It is read at start.
- Item data is capped at 64 MiB in total; the oldest items go first, and an
  item bigger than that alone is not kept.
- The history is in memory only. Nothing is written to disk, and it is gone
  when the daemon stops.
- Password-manager items are never recorded: the boards never read them, so
  they are neither sent nor stored. Items copied while no peer is connected,
  while the clipboard feature is off, or over the size limits are not shared,
  so they are not recorded either.

Item ids are numbers that only grow; an id is never reused for another item
while the daemon runs.

### clip_history

`{"cmd":"clip_history"}` returns the list, with no item data:

```json
{
  "limit": 50,
  "items": [
    {"id": 12, "kind": "png", "source": "linux-box", "local": false,
     "time": 1764590000000, "bytes": 245103, "width": 1920, "height": 1080},
    {"id": 11, "kind": "text", "source": "mac", "local": true,
     "time": 1764589940000, "bytes": 42, "preview": "first line second line"}
  ]
}
```

- `limit` is the configured size; 0 means the history is off.
- `kind` is `text` or `png`. Clients should show unknown kinds plainly.
- `source` is this machine's config `name` for local copies (`local: true`)
  and the peer's name for items from the peer.
- `time` is when the item was recorded, in milliseconds since the Unix epoch.
- `bytes` is the item's size. Text items have `preview`: the first 200
  characters with runs of whitespace collapsed to one space and control
  characters removed. PNG items have `width` and `height` when the PNG header
  carries them.

### clip_get

`{"cmd":"clip_get","item":12}` returns one item with its data: the fields of
its `clip_history` entry plus `text` (the full text) or `png_base64` (the PNG
file, base64). Items over 16 MiB are refused; use `clip_copy` for those.
Fails if the id is unknown.

### clip_copy

`{"cmd":"clip_copy","item":12}` puts the item on this machine's clipboard,
written the way another app would write it. The clipboard channel then sees an
ordinary local copy: it syncs to the peer by the usual rules (if the clipboard
feature is on and a peer is connected) and moves to the top of the history.
Returns `{}` once the clipboard holds the item. Fails if the id is unknown or
the clipboard cannot be written.

### clip_clear

`{"cmd":"clip_clear"}` forgets every item. Returns `{"cleared": n}`.

### clip_history event

```json
{"event":"clip_history","data":{"limit":50,"items":[...]}}
```

Pushed to subscribed connections whenever the list changes (an item is
recorded, or the history is cleared). `data` is the same as the
`clip_history` reply, so a client can replace its list.

## Pairing

Pairing makes two machines trust each other's key without typing a
fingerprint. One machine opens a pairing window (it accepts); the other dials
it. Both show the same 6-digit code; a person checks that the two screens
match and confirms on each machine. Only when both confirm do the two daemons
save each other as peers, and the running daemons start trusting the new key
at once (no restart). A declined, mismatched, cancelled or timed-out pairing
saves nothing.

The exchange runs on a separate short-lived QUIC endpoint on the listen port
plus one (ALPN `seam-pair/1`), open only while the window is. The window
closes after success, decline, cancel, or 120 seconds. Only one pairing runs
at a time per daemon. If an attempt fails after the accepting side has sent
its nonce (a bad reveal, a dropped connection), the window closes with state
`failed` and a "possible tampering" error: otherwise an attacker could retry
until a code matched. A person starts a new window if that happens.

The dialer is normally the Mac (the source): it stores the other machine's
address and screen edge, which it needs to connect. The accepting machine
stores neither. Macs listen and dial concurrently. Updating a peer's `edge` (`peer_update`) or
`[[seams]]` (`set_seams`) applies live without restarting the daemon.

### pair_start

Dial: `{"cmd":"pair_start","addr":"192.0.2.10","name":"linux-box","edge":"right"}`

Accept: `{"cmd":"pair_start"}`

- `addr` (optional): the other machine, as `host`, `host:port` or `ip:port`.
  The port is that machine's normal seam port (default 7461 or `port`); the
  pairing port is derived (that port plus one). With `addr` the daemon dials;
  without it the daemon opens the pairing window and waits.
- `port` (optional, number): the other machine's seam port when `addr` has none.
- `name` (optional): what to call the other machine here. Default: the name it
  announces (its config `name`). Control characters are removed and the name is
  cut to 64 characters, and Unicode format and line-separator characters are
  removed. A different peer already using the name keeps it and the new one is
  saved with a `-2`, `-3` suffix; a peer with the same key is replaced (and
  keeps its stored address and edge when the new entry has none).
- `edge` (optional, dial only): `left`, `right`, `top`, or `bottom`, where the
  other machine's screen sits. Stored with the peer. Defaults to `right`.

Returns the first pair state, for example
`{"state":"waiting","mode":"accept","expires_in":120,"pair_port":7462}`
(`pair_port` only when accepting). Fails if a pairing is already running, the
arguments are bad, or the pairing port cannot be opened. The connection that
sent `pair_start` receives `pair` events from then on without calling
`subscribe`; any subscribed connection receives them too. The pairing ends
(state `cancelled`) if that connection closes, so keep it open until a final
state arrives.

### pair_confirm

`{"cmd":"pair_confirm","accept":true}`

The person's answer to the code shown in the `code` state. `accept:false`
declines and ends the pairing. Fails when no code is waiting. After
`accept:true` the state becomes `confirmed` until the other machine answers.

### pair_cancel

`{"cmd":"pair_cancel"}` ends the pairing in progress (`seam pair --cancel`). Returns
`{"was_active": bool}`. The final state arrives as a `cancelled` event.

### pair_status

`{"cmd":"pair_status"}` returns the current or most recent pair state, or
`null` if none ran since the daemon started. Use it after reconnecting.

### pair events

```json
{"event":"pair","data":{"state":"code","mode":"dial","expires_in":120,
  "code":"482913","peer_name":"linux-box","fingerprint":"cd34...64 hex..."}}
```

`data.state` is one of:

| state | meaning | extra fields |
| --- | --- | --- |
| `waiting` | window open (accept) or connecting (dial) | `mode`, `expires_in`, `pair_port` (accept) |
| `code` | both sides computed the code; ask the person to compare it and call `pair_confirm` | `code`, `peer_name`, `fingerprint`, `saved_as`, `replaces` |
| `confirmed` | this side accepted; waiting for the other | same as `code` |
| `done` | both accepted; the peer is saved and trusted | `peer_name` (as saved), `fingerprint` |
| `failed` | the other side declined, the exchange broke or was tampered with, or saving failed | `error` |
| `cancelled` | this side declined or `pair_cancel` | |
| `timeout` | the 120 s window closed | `error` |

`saved_as` is the name the peer will be saved under: `name` or the announced
name, with a `-2`, `-3` suffix if a different peer already has it (pairing
never overwrites another peer). `replaces` is true when this key is already
paired and its entry will be replaced. Show both before the person confirms.

Fields from earlier states stay on later ones. `done`, `failed`, `cancelled`
and `timeout` are final. A client that is slow may not see every state, but it
always receives the latest one. `peer_name` and `fingerprint` in `code` come
from the other machine's TLS certificate and its announced name: the
fingerprint is real, the name is only a label. The code is what proves they
belong to the machine in front of the person.

On Linux the daemon also sends a desktop notification (`notify-send`, when
installed) when a code is shown, so a machine without a terminal in front of
the person still shows it.

## Command line

- `seam status` prints a summary, including one `audio:` line (for example
  `audio: speakers manual (on), mic auto (idle) [call in Zoom here]`); `seam status --json`
  prints the status JSON.
- `seam ctl '{"cmd":"set_feature","feature":"mic","enabled":true}'` sends one
  request (an `id` is added if missing) and prints the reply. With
  `{"cmd":"subscribe"}` it keeps printing events until interrupted.
- `seam clip list [--json]` prints the clipboard history (id, kind, source,
  age, preview). `seam clip get <id> [--out FILE]` prints a text item or saves
  an item to a file (required for an image). `seam clip copy <id>` puts an
  item back on this machine's clipboard. `seam clip clear` empties the
  history.
- `seam pair <addr[:port]> [--name N] [--edge right|left|top|bottom]` dials; `seam pair
  --accept` opens the window. Each talks to the local daemon, prints the code,
  asks "Does the other screen show the same code? [y/N]", sends `pair_confirm`
  and prints the result. It exits non-zero unless the pairing finished with
  `done`, and says so clearly when no daemon is running. `--edge` defaults to
  `right`.
