# Security

## Reporting a vulnerability

Please do not open a public issue for a security problem. Open a private
security advisory on GitHub instead: the repository's **Security** tab, then
**Report a vulnerability**. Include the version or commit, both operating
systems, what an attacker needs (network position, a paired key, a local
account) and the steps to reproduce. Only the latest release gets fixes
while seam is before 1.0.

Things that are not vulnerabilities, because they are the trust model below:
a paired peer typing, replacing the clipboard or receiving audio; a process
of the same user using the control socket.

## About this document

This file records the threat model, the trust model and the results of the
security sweep of 2026-12-01 (branch `chore/security`). Each finding has a
severity, a status and how it was checked:

- **verified**: a test, a live run or a direct read of the code proves it.
- **inferred**: it follows from the code or the docs, but nothing ran it.

Severities: high, medium, low, info. OWASP Top 10 (2021) and CWE references
are given where one fits.

## Threat model

### What seam protects

- The two machines' keyboard and mouse input (keystrokes include passwords).
- Clipboard contents, which often hold secrets.
- Audio: the Mac microphone and the Linux machine's playback.
- Each machine's private key (`key.der`). Whoever holds it is a paired peer.
- Availability of the escape hatches: a stuck key or a grabbed mouse must
  always be recoverable.

### Who can attack

| Actor | Can do | In scope |
|---|---|---|
| Unpaired host on the LAN or tailnet | Send UDP to the listen port, and to the pairing port while a window is open | Yes |
| On-path attacker (ARP or DNS spoofing) | Relay, drop or change packets | Yes |
| Paired peer (or anyone with its `key.der`) | Everything the protocol allows, see below | Yes: what it can make the other side do |
| Another local user on either machine | Read world-readable files, connect to sockets, plant files in shared dirs | Yes |
| A process running as the same user | Anything the user can do | No: it can already inject input itself (Wayland virtual keyboard, CGEvent) |
| Root, kernel, compositor, window server | Anything | No |
| Physical access, side channels | | No |

### Trust boundaries

1. The network. Crossed only by QUIC with mutual TLS 1.3. The main port
   (`listen`, default 7461) accepts only certificates whose SHA-256
   fingerprint is in the live peer list (`net::Pinned`). The pairing port
   (`listen` + 1) accepts any certificate, but only while a window is open,
   and a peer is saved only after both people confirm the 6-digit code.
2. The local user boundary. The config dir is 0700 and must belong to the
   user. `control.sock` is 0600 and checks the peer's user id. `release.sock`
   is reachable only by the owner (its dir is private).
3. Peer data to platform APIs: key codes to the Wayland virtual keyboard,
   positions to the virtual pointer and CGWarp, clipboard bytes to
   `wl-copy` and NSPasteboard, audio to PipeWire and CoreAudio.

## Trust model: what a paired peer can do

A paired peer is trusted like a keyboard plugged into the machine. Pairing
is the only access decision. There is no per-peer role: any pinned key may
connect to a sink and act as a source.

### A paired source (the Mac) can make the sink (Linux)

| Action | Gate | Notes |
|---|---|---|
| Type any key and click, scroll, move the pointer | `Enter` from the source; refused with `--no-input` | Works at any time, including on the lock screen (hyprlock takes input from virtual keyboards; inferred). This is the purpose of the tool. |
| Replace the clipboard | Local `features.clipboard` only | At any time, not only while focus is on the Linux machine. See SEC-A2. |
| Capture all Linux playback and stream it to the Mac, moving every playback stream | Local `features.speakers` (on by default) and the Mac's `SPEAKERS_WANT` | The Mac alone decides. Linux shows no indicator. |
| Make "Seam mic" the default input and move recording streams | Local `features.mic` (off by default) and incoming mic PCM, which the Mac alone decides whether to send (`mic_mode = "auto"` follows focus/call guard; `mic_mode = "manual"` sends whenever the Mac's `features.mic` switch is on) | |
| Flip features, change peers, start pairing | Not possible | Features and peers change only through the local config or control socket (verified: no wire message touches them). |

### A paired Mac

A paired key may drive this Mac only after you enable **Allow control of
this Mac** for it. Existing pairings default to off. This grant lets the
peer type and click as you, including using shortcuts. Remove the grant or
unpair the device if it is lost. A peer claiming Mac capabilities cannot
grant itself control. Both sides retain their own clipboard switch.

### A paired sink (Linux) can make the source (Mac)

| Action | Gate | Notes |
|---|---|---|
| Replace the clipboard | Local `features.clipboard` | At any time. A text item could be a shell command waiting for a paste (pastejacking). |
| Play any audio through the Mac's output | Local `features.speakers` | Samples are s16, so never above full scale. |
| Take focus back (`TakeBack`) | Must match the current epoch | Harmless. |
| Report its screen size | | A zero side crashed the Mac daemon before this sweep (SEC-F1). |
| Inject input into the Mac, or turn on the Mac microphone | Not possible | Mic capture is gated locally by the Mac's `features.mic` switch and `mic_mode` (`manual` captures only while the user's local switch is on; `auto` captures only while focus is remote or held by call guard after the Mac's own `Enter`/`Ack`). The sink cannot enable the Mac microphone (verified). |

### An unpaired host can

- Start QUIC handshakes on the main port. Since this sweep every attempt from
  an unproven source address gets a QUIC Retry first (SEC-F5). A spoofed
  source costs seam one small packet and no TLS work; a real source pays one
  round trip and then fails the certificate check. Failed handshakes are
  logged at most 5 times a minute. A paired peer pays that extra round trip
  only on its first connect after the listener starts; after that, the
  address token quinn hands out lets it skip the Retry.
- While a pairing window is open: complete a TLS handshake on the pairing
  port with any certificate and run the exchange. It cannot get trusted
  without both people confirming matching codes. It can end the window early
  (any failure after the acceptor's nonce closes it, by design, so codes
  cannot be ground) and it can hold the window for up to 2 s per attempt.
- Nothing else: no control socket, no release socket, no channels.

## Limits on every decoder

| Input | Where | Limit |
|---|---|---|
| Control-stream message | `proto::read_msg` | 4-byte length, at most 64 KiB, postcard. Random-input test. |
| Motion datagram | `sink.rs`, `proto::Motion` | postcard, fixed fields; position clamped to the layout before use. Queue of 256, newest dropped when full. |
| Speakers datagram | `speakers::parse` | Exactly 12 + 960 bytes. Queue of 512. Capture time clamped (SEC-F2). Random-input test. |
| `SPEAKERS_WANT` datagram | `speakers/linux.rs` | One byte; anything but 1 means off. |
| `CALL_STATE` datagram (`dgram::CALL_STATE`, tag 4) | `calls::CallState::decode` | At most 600 bytes (active 0/1, up to 8 UTF-8 app names of at most 64 bytes each, no trailing bytes). Queue of 8. Random-input test. |
| Mic datagram | `mic::decode_frame` | Exactly 8 + 960 bytes. Queue of 64, jitter buffer 12 frames. Random-input test. |
| Clipboard stream | `clipboard::read_item` | 13-byte header; text 1 MiB, PNG 32 MiB (1 to 256 by env); length checked before allocating; 2 text and 1 image held at once; 10 s / 60 s timeouts; 16 open streams per connection; 3 s for the tag byte. Random-input test. |
| Monitor layout stream | `layout::read_layout` | 4-byte length, at most 16 KiB, postcard; at most 32 monitors, finite coordinates in ±65535, dimensions 1..=65535, scale 0.1..=16, labels sanitized; 3 s timeout. Random-input test. |
| Pairing message | `pair::read_wire` | At most 4096 bytes; names cleaned to 64 printable characters; 2 s for the first message, 10 s per exchange, 120 s window; one stream, no datagrams (SEC-F7). Random-input test. |
| Control socket line | `control::client` | 64 KiB per line, read with a bound; 32 clients; 5 s write timeout; serde_json depth limit 128. Random-input test. |
| `release.sock` | `sink.rs` | 16-byte read; contents ignored. |
| `config.toml` | `config::Config::load_from` | Local file, read whole; fingerprints and `[[seams]]` spans/overlaps validated (at most 64 seams). Random-input test. |
| Held-state file | `linux::parse_held` | Tokens parsed as u16; junk skipped. Random-input test. |
| `hyprctl -j monitors` | `linux::layout_size` | Sizes must be 1 to 65535. Random-input test. |
| Speakers and mic state files | `sysaudio.rs`, `mic/route.rs` | Names used only if they match a live device from `pactl list`. |

The random-input tests use `src/fuzz.rs`, a small deterministic generator
(no new dependency). Each runs 3000 rounds of random and mutated input in a
debug build, so integer overflow panics too. Each round either decodes or is
refused; none may panic.

## Files and sockets

| Path | Mode | Notes |
|---|---|---|
| `~/.config/seam/` | 0700 | Created 0700; a looser existing dir is tightened; a dir owned by another user is refused (SEC-F3). |
| `key.der` | 0600 | Created 0600; a readable key is reset to 0600 with a warning (SEC-F4). |
| `cert.der` | 0600 | Public, kept private anyway. |
| `config.toml` | 0600 | Temp file with `create_new` and mode 0600, then rename. |
| `control.sock` | 0600 | Bound in a 0700 scratch dir, then renamed into place; peer uid checked. |
| `release.sock` | umask | Bound in a 0700 temp dir, then renamed into the private config dir. No credential check; the only action is "release everything". |
| `speakers-state.json`, `mic-route.toml` | 0600 | Temp files with `create_new` (SEC-F9). |
| `speakers.lock` | 0600 | `flock`. |
| `$XDG_RUNTIME_DIR/seam-held-*` | umask | In the user's 0700 runtime dir. Lists the keys held right now (SEC-I6). |
| `$XDG_RUNTIME_DIR/seam-keymap-*` | 0600 | `create_new`, unlinked at once. |
| `~/Library/Logs/Seam/daemon.log` (Mac app) | 0600 | Created and tightened to mode 0600 (along with rotated `.1`) by `DaemonSupervisor.swift` (SEC-I7). |

Live check on both machines (verified): a test config dir made 0755 by hand
came out 0700 after `seam init`, with `config.toml`, `cert.der` and
`key.der` all 0600. Before the sweep the live installs had the dir at 0755
and `config.toml` at 0644.

## Findings

### Fixed in this sweep

| ID | Sev | Finding | Fix | Check |
|---|---|---|---|---|
| SEC-F1 | medium | A peer that reports a screen side of 0 made the Mac's `f64::clamp(0.0, side - 1.0)` panic, which ended the daemon (CWE-20, CWE-248). A buggy sink could do it too. | `source::screen_dims` makes each side at least 1. | verified: unit test. Not run against a hostile peer live. |
| SEC-F2 | low | The speakers capture time comes from the peer. A value near `u64::MAX` overflowed the delay statistics (CWE-190): a panic in debug builds, wrapped values in release. | `Meter::observe` clamps the delay to ±60 s; the Mac uses `saturating_sub`. | verified: the random-input test failed before the fix and passes after. |
| SEC-F3 | low | The config dir was 0755 and `config.toml` 0644 (verified on both machines). Other users could list the dir and read the peer list and addresses (A05, CWE-276). | `config::ensure_private_dir`; config written 0600. | verified: unit test and live on both machines. |
| SEC-F4 | low | A `key.der` copied in by hand kept whatever mode it had. | `net::tighten` resets it to 0600 at load. | verified: unit test. |
| SEC-F5 | low | Every failed handshake on the main port did TLS work and wrote a warning, so a flood (also from spoofed addresses) cost CPU and filled the log (CWE-400, CWE-779). | QUIC Retry for unproven addresses (`net::validated`); failed handshakes logged 5 times a minute. | verified: unit test for the Retry path; live, a paired Mac connected over Tailscale through the Retry, and 9 failed attempts from an unpaired key gave 5 log lines. |
| SEC-F6 | low | The pairing port serves attempts one at a time, so spoofed Initials could keep it busy for the whole window. | Retry before each pairing handshake. | verified: pairing two test instances over Tailscale worked through it. Benefit against a flood is inferred. |
| SEC-F7 | low | The pairing port (any certificate) used the main transport: 100 bidirectional and 16 unidirectional streams of 1.25 MB each, so a stranger could make it buffer about 145 MB until the 10 s timeout (CWE-770). | Pairing transport allows one bidirectional stream, no unidirectional streams, no datagrams. | verified: unit test (a second stream, a uni stream and a datagram are all refused). |
| SEC-F8 | low | The name a peer announces in `Hello` went into logs as is; control characters could forge log lines (A09, CWE-117). | `pair::clean_name` on the announced name. | verified: code; `clean_name` has a random-input property test. |
| SEC-F9 | low | Speakers and mic state temp files were opened with `create` + `truncate`, which follow a planted symlink. Only matters with `SEAM_CONFIG_DIR` in a shared dir (CWE-59). | `create_new` after removing a leftover. | verified: existing tests pass. |
| SEC-F10 | low | The Mac re-attached the mouse on SIGTERM and SIGINT but not SIGHUP (terminal closed), so a hang-up could leave the mouse detached. | SIGHUP handled the same way. | verified: live, `kill -HUP` logged "re-attaching the mouse" and exited. |
| SEC-F11 | info | `cargo audit`: `heapless` 0.7.17 (nine "unsound" advisories, RUSTSEC-2026-0574 to 0582) and `atomic-polyfill` (unmaintained, RUSTSEC-2023-0089), both only from postcard's default `heapless-cas` feature, which seam does not use (A06). | postcard with `default-features = false`. | verified: `cargo audit` reports nothing. |
| SEC-F12 | medium | Secure Event Input was checked only when focus crossed, and only logged a warning. While another app held it, the tap saw no keys: text meant for Linux (a sudo password, say) went to the Mac's focused field, and Control+Option+Escape did not work. (Previously SEC-O1.) | `secure_input::Monitor` polls `IsSecureEventInputEnabled` (every 250 ms while remote, 1 s otherwise) and sets the `SecureInput` away reason. That gives focus back through `leave()`, blocks the edge, and names the holder (`kCGSSessionSecureInputPID`) in the log, in `status.secure_input` and in the app menu. A crossing also re-checks it and refuses. | verified: unit tests with a fake probe; the pid key read from the live session dictionary. Live crossing test pending (docs/TESTING.md). |

### Accepted by design

| ID | Sev | What | Why accepted |
|---|---|---|---|
| SEC-A1 | info | A paired source can type into the sink at any time, including its lock screen. | That is what a shared keyboard is. The key in `key.der` is the credential; protect it like a password. |
| SEC-A2 | medium | A paired peer can replace the clipboard at any time, not only while the user works on that machine. A compromised Linux box could put a command on the Mac's clipboard (pastejacking, CWE-451). | Clipboard sync needs to accept items soon after focus moves. A future hardening: accept an inbound item only while focus is on the sending machine or for a few seconds after it leaves. Open as a recommendation. |
| SEC-A3 | low | The Mac alone decides whether all Linux playback is captured and sent to it (`SPEAKERS_WANT`, on by default), with no indicator on Linux. With `features.mic` on, the Mac can switch the Linux default input. | Both are the features' purpose and need a paired peer. Turn `speakers` off on a machine whose audio must not leave it. |
| SEC-A4 | info | The pairing code is 6 digits: a man in the middle matches it with probability 1 in 10^6 per window. | Any failure after the acceptor's nonce closes the window, so there is one try per window, and a person starts each window. |
| SEC-A5 | info | Any process of the same user can use the control socket, including `pair_start` and `pair_confirm`, so same-user malware could pair a machine of its choice. | Same-user code can inject input directly; this is no escalation. |
| SEC-A6 | info | `release.sock` has no credential check. | It is reachable only by the owner, and its only action releases keys. |
| SEC-A7 | info | Certificates are self-signed, never expire and are not rotated. Removing a peer (`peer_remove`) is the only revocation; it cuts live connections at once. | Pinning by fingerprint makes expiry moot. Rotation would need re-pairing. |

### Open (recorded, not fixed here)

| ID | Sev | Finding | Status / suggested fix | Check |
|---|---|---|---|---|
| SEC-O2 | medium | No panic hook or Drop guard re-attaches the mouse if the main thread panics, and nothing checks that the tap thread is still alive. | Add a panic hook that calls `restore_local_input`, and a tap liveness check in the watchdog. | verified by reading |
| SEC-O3 | low | The `core-graphics` 0.25 tap wrapper builds a `CGEvent` from the event pointer before seam's `catch_unwind`; for `TapDisabledBy*` callbacks the pointer may be NULL (undefined behaviour if so). The media tap uses raw pointers and is fine. | Build the main tap with raw `CGEventTapCreate`, like the media tap. | inferred |
| SEC-O4 | low | `park` and `go_local` are not under one lock; a watchdog `go_local` racing a session `park` can leave a detached, hidden cursor while focus is local. | Do both under one mutex and re-check `remote` inside it. | inferred |
| SEC-O5 | low | TIFF to PNG conversion feeds local pasteboard bytes (for example an image copied from a web page) to ImageIO in the process that holds Accessibility. The decoded size is not capped, so a small TIFF with huge dimensions can use gigabytes. Network PNGs are never decoded on the Mac. | Read the pixel size first (CGImageSource) and cap it, or convert in a helper process. | verified path, inferred impact |
| SEC-O6 | low | A pasteboard poll or write can block forever if the owning app never provides lazily promised data; the clipboard channel then stalls. | Add a timeout around the blocking job. | verified by reading |
| SEC-O7 | low | The lock observer trusts the distributed notifications `com.apple.screenIsLocked` / `screenIsUnlocked`, which any local process can post. | Treat them as hints and derive "locked" from `CGSessionCopyCurrentDictionary` on every poll. | verified by reading |
| SEC-O8 | low | A paired peer can use memory on the other side: the sink's control-message queue is unbounded, and the main transport keeps quinn's defaults of 100 bidirectional streams and an unlimited connection receive window. | Authenticated only. If needed: a bounded queue, `max_concurrent_bidi_streams(1)` and a connection receive window on the main endpoint. | verified by reading |
| SEC-O9 | low | Each `SPEAKERS_WANT` change runs several `pactl` calls and moves every playback stream; a peer toggling it fast causes churn. | A minimum on and off time of 1 to 2 s. | verified by reading |
| SEC-O10 | low | `parec` gets `PR_SET_PDEATHSIG`, which fires when the spawning thread exits. With the mic on, `block_in_place` can turn that worker into a blocking-pool thread that later exits and kills `parec` (it restarts, with a glitch). | Spawn audio helpers from one long-lived thread. | inferred |
| SEC-O11 | low | Restoring audio routing in `Drop` runs blocking `pactl` calls (up to 4 s each) on an async worker. | Move the restore to `spawn_blocking`. | verified by reading |
| SEC-O12 | info | The speakers sweep matches sink names by substring, and the module id in `speakers-state.json` is used without a check. Changing that file needs the same user. | Match exact names; check the id belongs to a seam module. | verified by reading |
| SEC-O13 | low | `SEAM_MIC_FORCE_ACTIVE_FILE` turns the Mac mic on while a file exists. Pointed into `/tmp`, another local user can create it. | Test switch only; never set it on a real install. | verified by reading |
| SEC-O14 | info | `hostname`, `hyprctl`, `wl-copy`, `wl-paste`, `sh`, `notify-send`, `pactl`, `parec`, `pacat` and `timeout` are found through `PATH`. No argument comes from peer data (verified); `notify-send` gets the peer name escaped and after `--`. | Whoever controls the user's `PATH` already runs as the user. | verified by reading |
| SEC-O15 | info | On the Mac, `remote_active` is daemon-wide. With more than one connected peer, the mic would stream to all of them while any one has focus. | Key it per peer before supporting more than one sink. | verified by reading |
| SEC-I6 | info | The held-state file is rewritten on every key change, so it shows which keys are down right now. | It lives in the 0700 runtime dir; needed for crash recovery. | verified |
| SEC-I7 | info | The Swift app originally created `daemon.log` with the default umask and passed its whole environment, including any `SEAM_*` test switches, to the daemon. Logs hold names, addresses and fingerprints, not secrets. | Resolved in `DaemonSupervisor.swift`: `daemon.log` (and rotated `.1`) is created and tightened to mode `0600`, and the child daemon receives only an allowlisted environment (`PATH`, `HOME`, `USER`, `LOGNAME`, `TMPDIR`, `LANG`, `LC_ALL`, `RUST_LOG`, `RUST_BACKTRACE`, `SEAM_CONFIG_DIR`, plus `NO_COLOR=1`). | verified by reading and unit tests |
| SEC-I8 | info | Right after pairing, the Mac may dial before the Linux side has saved it; the first handshake fails and the next succeeds 0.5 s later. | Harmless. | verified live |

## Logging

No log line holds clipboard contents, audio, key codes typed in normal use,
or nonces (verified by reading every log call). Logs hold byte counts, kinds,
sequence numbers, MIME type lists, device names, peer names, addresses and
fingerprints. `send-test --hold` logs the key codes it sends, which is its
purpose. The pairing code is shown to the user, not logged.

## Unsafe code and FFI

Every `unsafe` block was reviewed (verified by reading): `libc` calls
(`getuid`, `getppid`, `kill`, `flock`, `prctl` in `pre_exec`), the macOS
extern blocks (signatures match the C prototypes), the media tap's raw
callback (leaked context, `catch_unwind`, NULL check), `dlsym` of the private
`CGSSetConnectionProperty`, `CGSessionCopyCurrentDictionary` (create rule),
the objc2 notification observer, NSPasteboard and NSBitmapImageRep calls
(retained ownership, autorelease pools), and `pthread_set_qos_class_self_np`.
Edition 2024 aborts on a panic that reaches an `extern "C"` boundary, and both
tap callbacks catch panics first. The open items are SEC-O3 and SEC-O4.

## Dependencies

`cargo audit` (advisory DB of 2026-12-01, 1594 advisories, 242 crates):
no vulnerabilities, no warnings after SEC-F11. Run it before each release:

```sh
cargo install cargo-audit --locked   # once
cargo audit
```

## Checklist for a new channel

- Check every length before you allocate, and allocate only what your cap allows.
- Treat every number from the peer as hostile: use `checked_*`,
  `saturating_*` or a clamp before arithmetic, and never `clamp(a, b)` with a
  bound that comes from the peer.
- Bound queues and in-flight items; drop the newest real-time data when full.
- Restore system state from a guard that survives a crash (a state file
  written with `create_new` and mode 0600 in the config dir).
- Never log contents. Log sizes and kinds.
- Never pass peer data to a subprocess as an argument; use stdin.
- Add a random-input test with `crate::fuzz::Rng`.
