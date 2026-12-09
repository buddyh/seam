# Prior art: Lan Mic, LAN Mouse usage, and dell-network-kvm-linux

Scout report for lan-desk (archival prior-art notes). Read-only. Nothing was built, started, stopped or reloaded.
Paths below are local unless marked as URLs. IP addresses and keys were left out on purpose.
"Linux box" refers to the Hyprland + PipeWire test machine (Arch/Omarchy). Local session details, private paths and host details were omitted.

## 1. Lan Mic: how focus is detected

- Lan Mic does not use LAN Mouse IPC for focus. It tails LAN Mouse's **daemon log** and parses it.
  - `src/focus.rs`: `Focus::ingest` looks for these lines.
    - `entering client N ...` sets `pending`.
    - `client N acknowledged the connection!` sets `remote = true` only if N matches the pending ID and the selected target.
    - `releasing capture:`, `sending Leave event to client`, `leaving client`, `using config:`, `input capture exited`, `input capture backend unavailable` and a `connection closed` for the target all reset `remote`.
  - `focus.rs` `Tail::poll` starts at the end of the file, so old sessions are never replayed. It detects rotation by inode and truncation. It resets the pending buffer when it grows past 64 KiB.
  - The log path comes from config (`lan_mouse_log`, default in `config.rs`). The default target is LAN Mouse client 0 (`config.rs` `target_client: 0`).
- The LAN Mouse IPC socket is used only as a liveness probe.
  - Linux `receiver.rs` `daemon_alive()` connects to `$XDG_RUNTIME_DIR/lan-mouse-socket.sock`.
  - Mac `mac.rs` (around line 511) connects to `~/Library/Caches/lan-mouse-socket.sock`.
- Focus drives the mic in `receiver.rs` `session()` (Linux) and `mac.rs` `engine()` (Mac).
  - Linux sender: `desired = focus.remote && peer_ready`. It then starts `parec`.
  - Mac sender: capture runs only when `!muted && !focus.remote && daemon` (mac.rs ~465).
  - Receiving: only real PCM frames plus `allowed` (peer says `capturing` and the local daemon is up) activate the route. `route.activate()` runs on the first audio frame.
  - Returning focus, mute, peer heartbeat loss (3 s), remote audio timeout (2 s) and process exit all deactivate the route.
- Documented limit: "LAN Mouse's public IPC lacks a complete focus-change event stream" (`docs/ARCHITECTURE.md`, `README.md`). A future upstream change would replace the log adapter.

## 2. Audio pipeline

- **Mac capture**: CPAL (`cpal = 0.18.2`), `mac.rs` `Microphone::start`.
  - Downmix to mono, then `pcm.rs`: rubato `SincFixedIn` resampler if the device rate is not 48 kHz (sinc_len 128, cubic, 960-frame chunks).
  - Output is mono s16le at 48 kHz in 960-frame (20 ms) blocks, clipped to ±1.0.
  - Input queue is `sync_channel(16)`. A block older than 250 ms fails with "Microphone queue stalled" (`mac.rs` `pump`).
- **Linux capture**: `receiver.rs` `microphone()` runs `parec --record --device=<src> --rate=48000 --channels=1 --format=s16le --latency-msec=40 --process-time-msec=10`.
  - It refuses monitor sources and its own virtual source (`safe_input`).
- **Linux playback (receiving the Mac mic)**: `receiver.rs` runs `pacat --playback --device=lan_mic_bridge` with the same format.
- **Mac receive into BlackHole**: `mac_audio.rs`.
  - Output stream on "BlackHole 2ch" at 48 kHz, f32 samples converted from s16le.
  - Bounded queue: `queue.len() + pcm.len()/2 <= 9600` samples, which is about 200 ms.
  - Saves and restores the default input via CoreAudio `AudioObjectSetPropertyData` on the `dIn ` selector (`mac_audio.rs` `set_input`).
- **Linux virtual mic**: `route.rs` `ensure_source()`.
  - `module-null-sink sink_name=lan_mic_bridge rate=48000 channel_map=mono` (description `LanMicTransport`).
  - `module-remap-source master=lan_mic_bridge.monitor source_name=lan_mic` (description `LAN_Microphone`).
  - So the virtual mic is a PipeWire/Pulse null sink plus a remap source. BlackHole is used only on the Mac side.
- **Route switching on Linux** (`route.rs` `Route`): `activate()` saves the old default source, mutes `lan_mic`, sets it as default and unmutes on audio. `refresh()` moves a newly opened recording stream from the old source once (Chromium caches the old default). `deactivate()` moves streams back and restores the default. Saved state is written atomically to `route.json` (mode 0600) and `recover()` runs at startup.
- **Codec**: none. Raw PCM. The README says about 0.77 Mbit/s per direction before SSH overhead (48000 x 2 bytes x 8).
- **Transport**: one SSH TCP connection per pair. No UDP, no QUIC, no jitter buffer (`docs/ARCHITECTURE.md`: "SSH/TCP is used, without adaptive UDP jitter buffering").
  - Linux runs `ssh -T -oBatchMode=yes -oStrictHostKeyChecking=yes -oConnectTimeout=5 -oServerAliveInterval=3 -oServerAliveCountMax=2 -oCompression=no <host> <remote>`.
  - The default remote command runs `lan-mic relay` on the Mac. That command joins stdin/stdout to a user-only Unix socket `audio.sock` in the state dir (`main.rs` `relay`). Linux is always the SSH client.
- **Timing constants**: status is sent at least every 500 ms. The Linux heartbeat timeout is 3 s. The audio timeout is 2 s. Linux poll tick is 50 ms.

## 3. Wire format and security

- Frame: 1 byte kind + 4 byte big-endian payload length + payload (`src/wire.rs`).
  - `S` = protocol-1 JSON status (`protocol`, `implementation`, `platform`, `computer_name`, `peer_name`, `capturing`, `focused`, `receive_ready`, `receiving`, `forwarding`, `input`, `reason`, `updated`).
  - `A` = even-length mono s16le PCM.
  - Max payload 65536. `A` frames must have even length. `Decoder` buffer is capped at 2 x 65536 + 10 bytes. Tests cover split and malformed frames.
- Linux refuses a status whose `protocol != 1`.
- Security model (`SECURITY.md`):
  - No own crypto. Confidentiality and peer auth come from SSH (existing keys, strict host-key checking, `BatchMode`). No pairing protocol.
  - Lan Mic does not generate keys, change host trust or enable Remote Login.
  - Local sockets and state are user-only (0600 files, atomic writes).
  - Any program running as the desktop user, root and the authenticated SSH peer are trusted.
  - The SSH account is a normal login, not a sandbox.
  - The focus log and config are trusted user files.
- LAN Mouse's own transport is separate. Its log shows DTLS client connects on UDP.

## 4. Process model and install

- **macOS, two LaunchAgents** (`~/Library/LaunchAgents/`):
  - `local.<user>.lanmic` runs `~/Applications/Lan Mic.app/Contents/MacOS/LanMic agent --background`. `RunAtLoad`, `KeepAlive.SuccessfulExit=false` (restart only after a failure), `ThrottleInterval 5`, `LimitLoadToSessionType Aqua`. Logs go to `~/Library/Logs/LanMic/helper.log`.
  - `local.<user>.lanmic.input` runs `/Applications/Lan Mouse.app/Contents/MacOS/lan-mouse daemon`. `KeepAlive true` (always restart), `ThrottleInterval 5`, same session limit. Logs go to `lan-mouse.log`.
  - Why two (inferred, not stated): the LAN Mouse daemon keeps its own permissions (Accessibility, Input Monitoring for the CGEventTap) and config, and `install-mac.sh`/`README.md` say those are kept separate. Lan Mic can also be closed without stopping forwarding, and LAN Mouse can be restarted separately.
  - `install-mac.sh` writes these plists (mode 600), backs up old ones, and uses `launchctl bootout`/`bootstrap`. `uninstall-mac.sh` removes them and restores backups. It leaves BlackHole installed.
  - Lan Mic's `README.md` says the first launch of the `.app` installs itself. Its `Info.plist` requests `NSMicrophoneUsageDescription`.
- **Linux, systemd user units** (`install-linux.sh`, not run):
  - `lan-mouse.service`: `ExecStart=<lan-mouse> [capture flag] daemon`, enabled. The installer refuses to proceed if LAN Mouse runs outside systemd (`pgrep`).
  - Drop-in `lan-mouse.service.d/lan-mic-logs.conf` sends the daemon log to `~/.local/state/lan-mic/lan-mouse.log`.
  - `lan-mic.service`: `ExecStart=<lan-mic> receiver` (or `agent`), `After=graphical-session.target pipewire-pulse.service lan-mouse.service`, enabled with `--now`.
  - Uninstall: `uninstall-linux.sh`. Prerequisites: `pactl pacat parec systemctl ssh`.
- Binary-only app code path: the Mac app is a single Rust binary (`main.rs`). Subcommands: `agent`, `relay`, `show`, `about`, `doctor`, `peers`, `configure`, `receiver` (Linux).

## 5. Dependencies (Cargo.toml, version 0.3.0, Rust 1.90+, GPL-3.0-or-later)

- All platforms: `anyhow 1`, `serde`/`serde_json 1`, `libc 0.2`, `rubato 0.16.2` (no default features), `tokio 1` (rt, macros, process, signal, time, io-util, io-std, net).
- macOS only: `cpal 0.18.2`, `tray-icon 0.26.1`, `objc2 0.6`, `objc2-app-kit 0.3.2`, `objc2-foundation 0.3.2`, `objc2-av-foundation 0.3.2`, `block2 0.6`. CoreAudio and CoreFoundation are linked by hand with `extern "C"`.
- Release profile: thin LTO, strip.
- Linux has no audio crate. It shells out to `pactl`, `pacat`, `parec`, `ssh`.

## 6. Known issues (docs, logs, notes)

- Stated limits (`README.md`, `VALIDATION.txt`, `docs/ARCHITECTURE.md`):
  - Mac to Linux is tested. Linux to Mac (Mac receiving through BlackHole) is "experimental". README says the BlackHole check needs a restart after install (detection, not an audio pass). End-to-end Linux to Mac audio has not passed.
  - Linux to Linux passed with two agents on one host. Separate machines are not tested.
  - No multi-peer arbitration, no Windows, no signed or notarized release, no hosted CI run yet.
  - LAN Mouse protocol mismatch: the June 2026 and October 2026 development builds of LAN Mouse both say `0.11.0` but do not interoperate.
  - Apps that pick a microphone explicitly ignore the system default.
- Helper log (`~/Library/Logs/LanMic/helper.log`):
  - Repeated `Audio stopped: Resource temporarily unavailable (os error 35)` (`EAGAIN`/`WouldBlock` on macOS), raised around `mac.rs` line 584 when the peer socket or capture path fails. Root cause not established; likely the 100 ms read and write timeouts on the UNIX socket (`mac.rs` lines 247, 422).
  - Repeated `Incoming audio stopped: Peer disconnected`, heartbeat timeouts, `Microphone input stalled or changed`, and occasional buffer under/overruns.
- LAN Mouse log (`~/Library/Logs/LanMic/lan-mouse.log`):
  - The same `releasing capture: <peer> entered this device` line repeated thousands of times for a single peer, pointing to a resend/ack loop.
  - Recurring `CGEventTap disabled by timeout — re-enabling`, `failed to send Leave ... not connected`, `failed to reset modifiers ... not connected`, and `did not respond, closing connection` / `releasing keys ... not responding!` warnings.
- Operational observations:
  - LAN Mouse occasionally needed restarts on macOS and Linux; on macOS, `killall` did not stick because the `.input` LaunchAgent (`KeepAlive`) respawned it until `launchctl bootout`.
  - These reliability issues motivated building a unified daemon (combining edge crossing, clipboard, microphone routing, and audio in one transport).
  - The Linux test machine ran LAN Mouse `69958c62` with a layer-shell capture backend and a capture-recovery watcher.

## 7. dell-network-kvm-linux (github.com/buddyh/dell-network-kvm-linux, MIT, commit 5bb1682, shallow clone)

Clone used: a local shallow clone of the public repo (read only, no build run).

- **Scope**: receives keyboard and mouse from a Mac running Dell DDPM 2.3.0.1005 "Network KVM". The Linux side is one Hyprland display, one horizontal arrangement, 10-minute sessions. It is not a general protocol implementation.
- **Protocol** (`docs/protocol.md`, `schema/ddpm-2.3.0.1005.json`, `discovery.py`, `pair_hello.py`, `protocol.py`):
  - Proprietary Dell protocol. Schemas were reconstructed from the recorded DDPM build: 45 messages, 201 fields, 12 enums. It is not Dell source.
  - Discovery: one UDP Ping to port 5567 with a fixed magic prefix, a little-endian length and a protobuf body.
  - Pairing and streams run over SSH (Paramiko) to the Mac on TCP 5566 and 5567, using a fixed service username. The first run uses the DDPM PIN, typed in the Linux terminal. First-contact host keys are pinned (TOFU).
  - Channel roles reverse after JoinResponse: read 5566, write 5567. Getting this wrong closes the connection about 10 s after join.
  - Public-key reconnect: command 27 (`SshCopyId`) registers the Linux client's generated RSA-3072 public key with relay disabled. Command 28 confirms it. Later runs use the private key (`state/identity-rsa`, mode 0600).
  - Stream frames: little-endian length + protobuf. Compact mouse frames have high byte `0x40` and an ASCII `dx,dy` payload (`stream_frames.py`).
- **Input injection** (`input_sink.py`): `python-evdev` `UInput` device named "Dell Network KVM (Linux)". This is **uinput**, not libei and not wlroots virtual-pointer/keyboard.
  - Keys: Dell VirtualKey enum values mapped to `KEY_*` codes. Auto-generated for letters, digits, F-keys and keypad. Hand-written table for the rest (`SPECIAL`).
  - Mouse: `REL_X`/`REL_Y` relative moves. Buttons map to `BTN_LEFT/RIGHT/MIDDLE`. Wheel deltas are 120 per notch and accumulated.
  - Held keys and buttons are released on deactivation and cleanup.
- **Hyprland backend** (`receiver.py`):
  - Uses `hyprctl` through subprocess. Requires exactly one enabled monitor.
  - Cursor placement: `hyprctl eval "hl.dispatch(hl.dsp.cursor.move({ x, y }))"` (Lua config, Hyprland 0.56). Falls back to `hyprctl dispatch movecursor x y` for hyprlang configs.
  - Cursor position: `hyprctl cursorpos -j`, polled every 0.1 s after a 0.7 s grace period, to detect the return edge. Return happens at the Mac-side boundary.
  - Emergency return: Ctrl+Alt+Escape while Linux holds control.
  - Session ends after 10 minutes. It also sends Leave on exit.
- **Permissions**: `/dev/uinput` access by a per-user ACL (`setfacl`, through `pkexec`). The README says to review this first. The ACL lets any program running as that user create input devices. `SECURITY.md`: no hardened handling of malformed peer traffic or abrupt termination.
- **Works (tested)**: UDP discovery, PIN pairing, public-key reconnect, keyboard and mouse receive, handoff and return. Tested with DDPM 2.3.0.1005 on a Dell Network KVM-capable monitor, Arch/Omarchy, Hyprland 0.56, and Python 3.14. Pinned requirements in `requirements.lock`.
- **Did not work or not tested**:
  - Clipboard and file transfer (not implemented).
  - Multiple Linux displays, vertical arrangements, multi-monitor Mac boundary alignment.
  - Scroll, international and media keys (mapping exists, not validated).
  - Autostart, automatic reconnect, sessions over 10 minutes.
  - DDPM 2.3.0.2004: schemas match, runtime not verified.
  - Other Hyprland distros, GNOME and KDE (no backend).
- **Repo facts**: Public. Description: "Experimental Linux receiver for Dell Network KVM, with a Hyprland backend. Tested on Omarchy."

## Unknown or unverified

- Why LAN Mouse log lines repeat thousands of times, and whether a stuck capture loop causes the `CGEventTap` and `not connected` warnings.
- Root cause of the repeated `os error 35` lines in `helper.log`. The mapping to `mac.rs` line 584 is a code reading, not a reproduced test.
- Which LAN Mouse emulation and capture backends run on the Linux box (notes say "layer-shell capture"). Not checked in the logs.
- Whether LAN Mouse's protocol changed again since the June and October builds. Not checked upstream.
- Whether the two-agent split is deliberate for permissions, or only convenient. Inferred from `install-mac.sh` and `README.md`.
- Whether the Mac sender still works for Linux to Mac audio (`validation` says not passed). Not tested.
- `VALIDATION.txt` and `docs/RELEASING.md` in the Lan Mic tree were not read in full.
- `dell-network-kvm-linux`: `join_probe.py`, `stream_frames.py` and the full `pair_hello.py` were skimmed, not analysed. The DDPM schema was not checked against a live Mac. `.github` CI was not read.
- No Linux-to-Mac microphone latency or jitter numbers exist in the sources read.
- Dell's protocol is reverse-engineered. Its licensing and stability are unknown. The repo has a NOTICE file saying it is unaffiliated with Dell.
- Not checked: LAN Mouse's own docs and source (https://github.com/feschber/lan-mouse) for its IPC or focus-event API.

## Sources

- Lan Mic: a local copy of the Lan Mic source tree (README.md, docs/ARCHITECTURE.md, SECURITY.md, Cargo.toml, VALIDATION.txt, install-mac.sh, install-linux.sh, src/{focus,route,wire,pcm,receiver,mac,mac_audio,config,main}.rs).
- LaunchAgents: `~/Library/LaunchAgents/local.<user>.lanmic.plist`, `local.<user>.lanmic.input.plist`.
- Logs: `~/Library/Logs/LanMic/helper.log`, `lan-mouse.log`.
- GitHub: https://github.com/buddyh/lan-mic (repo description: "Your microphone follows your keyboard and mouse. A Rust companion to LAN Mouse for macOS and Linux.").
- GitHub: https://github.com/buddyh/dell-network-kvm-linux (README.md, SECURITY.md, docs/protocol.md, docs/troubleshooting.md, input_sink.py, receiver.py, protocol.py, pair_hello.py, auth_identity.py, discovery.py, stream_frames.py).
