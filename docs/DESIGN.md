# seam design (archival)

> **Archival design note.** This document records the original architecture
> exploration, prior-art comparison, and early decisions made when starting
> `seam` (originally under the working name `lan-desk`). Parts of the current
> implementation evolved past this draft (for example, `seam` ships a speakers
> channel, clipboard history, call guard, 4-edge per-monitor `[[seams]]`, and
> a native SwiftUI menu bar app). For current behavior, see
> [README.md](../README.md), [CHANNELS.md](CHANNELS.md),
> [CONTROL.md](CONTROL.md), [SPEAKERS.md](SPEAKERS.md), [MACOS.md](MACOS.md),
> and [SECURITY.md](SECURITY.md).

Date: 2026-12-01. Status: Archival / superseded by current docs.
Name: seam (originally working name lan-desk).

## Decisions (2026-12-01)

Key architectural decisions adopted from this draft. Where the rest of this document disagrees, these win.

- **Name**: seam. Repo `seam`.
- **Language**: Rust.
- **Architecture**: a standalone daemon (option C), **written from scratch**, input included. Do not use LAN Mouse's crates or code, and do not run LAN Mouse as a focus source. The rest of this document still describes reusing its crates; read those parts as prior art only.
- **No validation spike before use.** Ship working slices and use them right away. The spikes in section 9 become checks made while building, not gates.
- **First slice (built)**: Mac to Hyprland keyboard and mouse. Mac capture through a CGEventTap. Linux emulation through wlr virtual-pointer and zwp virtual-keyboard. QUIC with mutual TLS and pinned fingerprints. Pointer motion as absolute-position datagrams. Pairing by exchanging fingerprints with `seam peer-add`; the 6-digit code pairing comes later.
- **Next**: clipboard, then the mic (porting Lan Mic's routing rules), then the foot pedal, then Hyprland capture so the Linux box can drive the Mac.

## Original recommendation (superseded where it conflicts with the decisions)

Build a standalone Rust daemon (option C), and build it in phases (section 9). Phase 1 ships the new core: one QUIC session per peer pair, SAS pairing with pinned keys, one focus bus, and the mic and clipboard channels. In phase 1 the focus bus is fed by LAN Mouse's `enter_hook` and `leave_hook`, so LAN Mouse still moves the pointer, but nothing parses its log any more. This replaces Lan Mic's log parsing and SSH relay first, which are the parts the author owns and that already fail. Phase 2 adds a native input channel built on LAN Mouse's published `input-capture` and `input-emulation` crates, plugged in behind the same focus-source interface, and then LAN Mouse is retired. Our own focus state machine replaces LAN Mouse's service layer, which is where the repeated-Enter log loop comes from. Phase 3 adds the USB/HID channel for the foot pedal and clipboard files. Because input is the riskiest part, spike S1 runs the input crates for a full workday before phase 1 starts. Reusing the crates makes lan-desk GPL-3.0-or-later, which matches Lan Mic's license today. Do not fork LAN Mouse (option B): the mic and USB channels do not fit its scope, and a fork would carry all of its runtime behavior, which is the thing the author is unhappy with.

## 1. Goals and non-goals

### Goals

- One physical keyboard and mouse drive several machines, with LAN Mouse-style edge crossing.
- The clipboard follows you: text, images, and later files.
- The microphone follows the active machine, with no manual switching.
- Selected USB/HID peripherals (first case: a foot pedal) act on the active machine, or on a fixed machine if configured.
- One daemon per machine, one pairing step per pair, one config. No SSH accounts, no log parsing.
- It feels like Lan Mic: invisible when it works, restores the system state when it stops, and respects the user's manual choices.
- Clear logs. State changes are logged once, and failures are rate-limited. No error spam.

### Non-goals (for now)

- Screen sharing or video.
- Routing over the internet. Tailscale already gives a flat network, and static peer addresses cover it.
- More than one active input source at the same moment. One machine owns the pointer at a time.
- General USB device passthrough to a Mac. macOS does not allow it without restricted Apple entitlements (see section 8.4).
- Audio output (speaker) forwarding. It could be a later channel. It is not in scope.
- Distributing notarized builds in v1 (local and self-hosted builds first).

### Platform targets

| Platform | Status | Notes |
|---|---|---|
| macOS 14+ on Apple Silicon | Required | Needs Accessibility, Microphone, and Local Network permissions, all held by one `.app` bundle. |
| Linux: Hyprland + PipeWire (tested on Arch/Omarchy) | Required | Wayland-only paths. Needs `/dev/uinput` or `/dev/uhid` access only for optional HID channels. |
| Other Linux (GNOME, KDE) | Out of initial scope | libei and portal backends exist in prior-art crates; untested here. |
| Windows 11 | Deferred | See the cost note below. |

**What Windows would cost.** Input is cheap if we reuse the LAN Mouse crates, which already have low-level hooks for capture and `SendInput` for emulation. Text and image clipboard is cheap through `arboard`. The mic is not cheap: receiving needs a virtual audio device, which means a third-party driver (VB-Cable) or writing and signing a kernel-mode driver. Raw HID on a Windows receiver also needs a driver, so it would be key translation only. Add a test machine, CI and code signing. Estimate: 1 to 2 weeks for input and clipboard, then a stop at mic and HID. Defer until a real Windows machine is in the loop for testing.

## 2. Prior art

| Project | Borrow | Avoid | Sources |
|---|---|---|---|
| Lan Mic (same author) | Routing rules: only real PCM activates a route; save and restore the default input; the user's manual change wins; crash recovery from a 0600 state file; refuse monitor sources as mic input; length-prefixed frames with tests for split and malformed input; `doctor` subcommand. | Focus from log parsing. Raw PCM over SSH/TCP with no jitter buffer. 100 ms blocking socket timeouts (likely cause of repeated `os error 35` disconnects in helper logs, root cause not proven). Two LaunchAgents with separate TCC identities. | `docs/ARCHITECTURE.md`, `src/focus.rs`, `src/route.rs`, `src/mac_audio.rs`; [buddyh/lan-mic](https://github.com/buddyh/lan-mic) |
| dell-network-kvm-linux (same author) | uinput injection with explicit release of held keys and buttons on deactivate. An emergency-return hotkey (Ctrl+Alt+Escape). PIN pairing, then pinned keys. `hyprctl` cursor warp on enter. | Polling `hyprctl cursorpos` every 100 ms for edge detection. Single monitor only. | [buddyh/dell-network-kvm-linux](https://github.com/buddyh/dell-network-kvm-linux) `input_sink.py`, `receiver.py` |
| LAN Mouse | Capture and emulation backends as crates (`input-capture`, `input-emulation`, `input-event`). Evdev keycodes as the wire format. Enter, Ack, Leave handshake. Per-device self-signed certs with SHA-256 fingerprint pinning. Release bind. | All input over unreliable UDP, including key-up events. No protocol version field (June and October 2026 builds both say 0.11.0 and do not interoperate). No clipboard. Open Hyprland issues: portal crash [#506](https://github.com/feschber/lan-mouse/issues/506), layer-shell panic [#554](https://github.com/feschber/lan-mouse/issues/554), libei fd leak [#472](https://github.com/feschber/lan-mouse/issues/472). | [feschber/lan-mouse](https://github.com/feschber/lan-mouse) |
| Deskflow | Clipboard sent in chunks. TLS 1.2+ with a fingerprint trust database. The list of Wayland bugs to design against: modifier sync, stuck keys, AltGr, fractional scaling, sleep while serving. | Server and client roles fixed in a grid GUI. C++ codebase, GPL-2.0. Needs the RemoteDesktop portal on Linux clients, which Hyprland does not have. | [deskflow/deskflow](https://github.com/deskflow/deskflow), [discussion #7499](https://github.com/deskflow/deskflow/discussions/7499) |
| Barrier, Input Leap | Nothing new beyond Deskflow. They show that character-based key transport breaks non-US layouts. | Both are unmaintained. | [debauchee/barrier](https://github.com/debauchee/barrier), [input-leap/input-leap](https://github.com/input-leap/input-leap) |
| rkvm | Raw keycodes, layout applied at the receiver. rustls TLS by default. Compositor-independent evdev and uinput path as a fallback idea. | Grabs all input with no edge crossing. Linux only. | [htrefil/rkvm](https://github.com/htrefil/rkvm) |
| Roc, JackTrip, PipeWire RTP | Network audio needs a jitter buffer, clock-drift handling, and loss concealment. | Taking them as dependencies. They do not know about focus. | [roc-toolkit](https://github.com/roc-streaming/roc-toolkit), [PipeWire RTP sink](https://manpages.debian.org/testing/libpipewire-0.3-modules/libpipewire-module-rtp-sink.7.en.html) |
| Karabiner DriverKit VirtualHIDDevice | Proof that a virtual keyboard on macOS needs Apple-approved signing. | Depending on it in v1. It is a separate install with its own approval flow. | [pqrs-org/Karabiner-DriverKit-VirtualHIDDevice](https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice) |

## 3. Architecture options

### The three options

- **(A) Companion to LAN Mouse.** Like Lan Mic. LAN Mouse keeps pointer and keys. lan-desk learns focus from LAN Mouse and adds clipboard, mic and HID as sidecar channels with their own transport.
- **(B) Fork or extend LAN Mouse.** Add channels inside the LAN Mouse codebase. Upstream clipboard if the maintainer wants it. Keep mic and HID in the fork.
- **(C) Standalone daemon with per-channel plugins.** lan-desk owns session, transport, pairing, focus and every channel. The input channel may use LAN Mouse's crates as libraries or our own code.

### What LAN Mouse actually exposes for focus (checked in source)

Option A depends on this, checked against LAN Mouse commit `69958c6`.

- `enter_hook` and `leave_hook` run as `sh -c <command>` with no arguments or extra environment (`src/service.rs` `spawn_hook_command`). They fire on the **capturing** side only, on `ClientEntered` and `ClientLeft`. Each hook is a separate spawned process, so two fast crossings can reach us out of order. `ClientEntered` is sent when the edge is hit, **before** the peer acks (`src/capture.rs` around line 366), so the enter hook can fire even when the peer never accepts.
- IPC `ClientState.active` means "this client is enabled", not "the pointer is on it now" (`src/client.rs` activate and deactivate). The scout note said otherwise. That claim is wrong.
- IPC `DeviceEntered` fires once per incoming connection, not once per crossing, and there is no incoming "left" event (`src/service.rs` around line 287).
- IPC events are broadcast to every connected client, and a new client gets a full sync (`lan-mouse-ipc/src/listen.rs`).

So the hooks are the only per-crossing signal. They are good enough for a phase-1 focus source, but only as a **hint**: they can race, and they fire before the ack. The IPC is useful only for liveness and config.

### Comparison

| | (A) Companion | (B) Fork or extend | (C) Standalone with plugins |
|---|---|---|---|
| Effort to first value | Low. 2 to 3 weeks for mic and clipboard on a new transport. | Medium. Must learn about 11k lines of core first. | High if input is written from scratch. Medium if the LAN Mouse crates are reused. |
| Effort over time | Grows. Two daemons, two pairing systems, two configs, and a hook race. | High. Rebase on an active upstream (48 commits since v0.11.0) or diverge. | Lowest once built. One model for everything. |
| Fixes "lan mouse gives me problems"? | No. All LAN Mouse runtime bugs stay. | Partly. We could fix them, but we inherit the service-layer design that produces them. | Yes, for the service layer (focus, retries, liveness). Backend bugs in reused crates remain until we fix or replace that backend. |
| Risk | Low technical risk. High UX risk: focus can drift between two systems. | Fork drift. Upstream may not want clipboard in our shape ([#508](https://github.com/feschber/lan-mouse/issues/508) proposes a separate TCP+TLS channel). Mic and USB are out of upstream scope. | Input on macOS and Hyprland is the hardest part. Reused crates are pinned to a git revision because crates.io has only 0.4.0 from 2026-06-12. |
| License | Free. A separate process that talks to LAN Mouse over IPC or hooks is not a derived work. | GPL-3.0-or-later, required. | GPL-3.0-or-later if we link the LAN Mouse crates. Any license if we write our own input code. |
| UX outcome | Same as today, plus better audio and a clipboard. Still "kill and relaunch LAN Mouse". | One app, but its behavior is LAN Mouse's. | One app, one tray, one pairing, one focus model that every channel shares. |

### Recommendation: C, built in phases

The phases are defined in section 9. In short:

1. **Phase 1 (C core, A-style input).** Build the lan-desk daemon with transport, pairing, focus bus, mic and clipboard. Feed the focus bus from LAN Mouse hooks: `enter_hook = "lan-desk focus enter linux-box"`, `leave_hook = "lan-desk focus leave linux-box"`. This replaces Lan Mic outright and removes log parsing on day one.
2. **Phase 2 (C input).** Add a native input channel that uses `input-capture` and `input-emulation` as git dependencies, behind the same `FocusSource` trait. Our own state machine replaces LAN Mouse's `src/` service layer. Then retire LAN Mouse. Replace individual backends only where reliability issues arise. For example, if layer-shell capture on Hyprland keeps panicking, try the Hyprland input-capture protocol or a custom backend.

**Why this order, measured against observed failure modes.** The main issues observed with the earlier setup were LAN Mouse instability (stuck cursor, repeated relaunches, and log floods of repeated `releasing capture` lines) and the fragile coupling between Lan Mic and LAN Mouse. Phase 1 alone does not fix LAN Mouse. It fixes the coupling and the audio, and it builds the transport and focus model that phase 2 needs, so no work is wasted. Phase 2 targets the main pain. The cause of the repeated line is in source: while the sender waits for an Ack, it resends `Enter` on **every** captured input event (`src/capture.rs` lines 378 to 381). The receiver logs `releasing capture` on each one (`src/emulation.rs:153`). So a lost or late Ack produces the log flood. Both files are in the service layer we replace, not in the reused crates. The `CGEventTap disabled by timeout` warnings come from `input-capture/src/macos.rs:468`, which we would inherit. Spike S1 tests whether the crates alone are stable on real macOS and Hyprland hardware before committing to them.

**License note.** Lan Mic is already GPL-3.0-or-later. Choose GPL-3.0-or-later for lan-desk from day one, so reusing the crates never needs a relicense.

## 4. Process model and channel interface

### Processes

- **One daemon per machine**: `lan-desk agent`. Same binary on both OSes, as with Lan Mic.
  - macOS: a LaunchAgent runs the binary **inside** `lan-desk.app/Contents/MacOS/`, so Accessibility, Input Monitoring, Microphone and Local Network grants attach to one bundle. Sign it with a stable identity (Developer ID or a fixed self-signed cert), so the grants survive rebuilds. Ad-hoc signatures change per build and reset TCC grants.
  - Linux: a systemd user unit, `After=graphical-session.target pipewire-pulse.service`.
- **One CLI** on the same binary: `pair`, `peers`, `status`, `stats`, `doctor`, `focus enter|leave|local` (phase 1 hook target, plus a manual reset), `mic`, `clip`.
- **Local control socket**: a user-only Unix socket (0600) at `$XDG_RUNTIME_DIR/lan-desk.sock` or `~/Library/Caches/lan-desk/lan-desk.sock`. JSON lines, versioned. The tray UI and CLI use it.
- **Optional privileged helper**: none in v1. On Linux, `/dev/uinput` and `/dev/uhid` access comes from a udev rule with `TAG+="uaccess"` or a group, set once by the installer.

Channels run as async tasks inside the daemon, not as separate processes. Separate processes would split TCC identities on macOS and add IPC with no gain. Channels are compiled in, behind Cargo features. "Plugin" means a Rust trait implementation, not dynamic loading.

### Session

One `Session` per paired peer. It owns one QUIC connection (section 5) and hands out:

- datagram send and receive, tagged with a channel ID;
- reliable streams, opened per channel and per transfer;
- peer liveness (QUIC keepalive and idle timeout) as an event on the focus bus.

### Focus bus

A single `tokio::sync::watch` value per machine, updated by one focus state machine (section 7):

```rust
pub struct Focus {
    pub active: MachineId,       // the machine that receives the user's input now
    pub source: MachineId,       // the machine whose keyboard and mouse are in use
    pub epoch: FocusEpoch,       // (counter, source machine_id), ordered as a pair
    pub since: Instant,
    pub reason: FocusReason,     // EdgeCross, Hotkey, PeerLost, Sleep, Startup, ...
}
```

Every channel reads the same value. Only the current source changes focus. It sends a `FocusUpdate { epoch, active }` on the control stream to every peer, so all machines agree on the active machine. The epoch is ordered as the pair `(counter, machine_id)`. Each machine sets its counter to one more than the highest counter it has seen, so the order is total even when two machines act as sources. Cross-machine messages carry the epoch, so a channel can drop work that belongs to an old focus period (for example, a mic frame after focus moved).

### Channel interface

```rust
pub trait FocusSource: Send {
    // Phase 1: LanMouseHooks (lan-desk focus enter|leave via the control socket)
    // Phase 2: the input channel itself
    async fn next(&mut self) -> FocusEvent;
}

pub trait Channel: Send + 'static {
    const ID: ChannelId;                 // "input", "clip", "mic", "hid"
    fn needs(&self) -> Needs;            // datagrams, streams, stream priority
    async fn run(self, ctx: ChannelCtx) -> anyhow::Result<()>;
}

pub struct ChannelCtx {
    pub focus: watch::Receiver<Focus>,   // the one focus bus (read-only)
    pub peers: PeerSet,                  // send_datagram, open_stream, incoming, per-peer permissions
    pub local: LocalBus,                 // local cross-channel events, e.g. "held keys", "recording active"
    pub cfg: ChannelConfig,
    pub metrics: Metrics,                // latency histograms, drop counts, for `lan-desk stats`
}
```

Registration and rules:

- The daemon builds a static list of enabled channels from config and Cargo features, then spawns each with its own `ChannelCtx`.
- At session start, peers exchange `Hello { proto: 1, machine_id, channels: [(id, version)] }`. A channel runs with a peer only if both sides list it with a compatible version **and** the local pairing record allows it (for example, allow `clip` and `input` but not `hid`).
- Channels never change focus directly. The input channel, or the phase-1 hook source, is the only `FocusSource`. Other channels only read the bus. One writer, many readers.
- A channel that crashes is restarted with backoff by the daemon. It does not take down the session.

## 5. Transport and security

### Encryption and transport choice

| Option | Datagrams and streams | Multiplexing | Effort | Verdict |
|---|---|---|---|---|
| **QUIC: `quinn` 0.11 + `rustls` 0.23** | Both. Unreliable datagrams per RFC 9221 and many reliable streams. | Built in, with per-stream flow control and priority. No head-of-line blocking between streams. | Low. Mature crates, about 174M recent downloads for quinn. | **Choose.** |
| DTLS (`webrtc-dtls` 0.12, as LAN Mouse) | Datagrams only. | None. Needs a second TCP+TLS channel for clipboard and files, as LAN Mouse [#508](https://github.com/feschber/lan-mouse/issues/508) proposes. | Medium. Last crate release 2025-05. | No. |
| Noise (`snow` 0.10) | Neither. It only encrypts. | We would build reliability, ordering, flow control and congestion control ourselves. | High. | No. A good fit only for a tiny fixed protocol. |
| WireGuard-style | IP tunnel. | Not our layer. | High. Needs root and a tun device. | No. Tailscale already gives this where needed. |
| SSH (as Lan Mic) | TCP only. Audio suffers head-of-line blocking. | One stream, or many SSH channels. | Low, but needs Remote Login on the Mac. A peer is trusted as a full login account. | No. |
| `iroh` 1.x (QUIC with hole punching and relays) | Both. | Yes. | Low. | Not now. Off-LAN reach is a non-goal. Keep as an option. |

Settings to start with, to tune in spikes: ALPN `lan-desk/1`. 0-RTT off, so no early data can be replayed. QUIC keepalive 1 s and idle timeout 15 s, so a short Wi-Fi stall does not drop the connection and the mic and clipboard transfers with it. Fast peer loss for focus comes from a separate 250 ms heartbeat on the control stream instead: 1 s without one forces `Local` (section 7). Stream priority: input over clipboard over files. Clipboard and file streams are also rate-limited, because they share one congestion window with input and mic.

### Channel multiplexing

| Traffic | QUIC primitive | Why |
|---|---|---|
| Pointer motion, scroll | Datagram, with a sequence number | Fresh data beats retransmitted data. A lost relative motion is a few pixels of drift. |
| Keys, buttons, modifiers, enter, leave, ack | One reliable ordered stream per session ("control and input") | A lost key-up is a stuck key. Each button and key event carries the last motion sequence number, so the receiver applies pending motion first. |
| Held-key snapshot | Same stream, every 250 ms while keys are held | Lets the receiver release keys it holds but the sender no longer does. |
| Mic audio | Datagram, with sequence number and capture timestamp | Late audio is useless. The jitter buffer and Opus loss concealment cover gaps. |
| Mic control (start, stop, route state) | Control stream | Must not be lost. |
| Clipboard offer | Control stream | Small and must arrive. |
| Clipboard data, files | A new stream per transfer, low priority | Large. Cancelable. Does not block input. |
| HID reports | Reliable stream per device | A foot-pedal release must never be lost. Reports are small. |

Wire encoding: `serde` plus `postcard` for control messages, with a 1-byte channel ID and a length prefix. Raw bytes for audio and HID payloads. Unknown message types are skipped. Unknown channels are refused at `Hello`.

### Pairing

Each machine has a long-term self-signed certificate (`rcgen`), stored 0600. Its identity is the SHA-256 of the public key (SPKI). After pairing, both sides require mutual TLS with the pinned peer key.

Pairing flow (numeric comparison, like Bluetooth):

1. Run `lan-desk pair` on both machines (or click Pair in the tray). This opens a 2-minute pairing window, and the mDNS record shows `pair=1`.
2. Machine B lists machines in pairing mode and connects to A with ALPN `lan-desk-pair/1`. Only in this mode, both sides accept any certificate.
3. Both compute a 6-digit code from the TLS exporter (`export_keying_material`, label `lan-desk pair v1`) and both key fingerprints. Both screens show the code.
4. Next to the code, both screens show the peer's name and a fingerprint prefix. The user confirms that the codes match on both machines. Each side stores the peer's key, name and allowed channels.

The code is bound to this TLS session and both keys, so a man in the middle sees different codes on each side and would need to match a 1-in-a-million guess. To stop an attacker from retrying until a code matches, a pairing window accepts **one** pairing handshake. Any mismatch, reject or second connection closes the window. No secret has to be typed, and no account is created.

| | SAS pairing (proposed) | LAN Mouse fingerprint approve | SSH (Lan Mic) |
|---|---|---|---|
| Setup | One command on each side, compare 6 digits | Read and approve a 95-character fingerprint | SSH keys plus Remote Login on the Mac |
| MITM resistance | Yes, if the user compares codes | Yes, if the user compares fingerprints (rarely done) | Yes, with strict host keys |
| Trust granted | Only the channels allowed at pairing | Input | A full login shell on the Mac |
| Revoke | `lan-desk peers remove` | Edit config | Edit `authorized_keys` |

### Discovery

- mDNS service `_lan-desk._udp.local` through `mdns-sd` 0.22. TXT records: `id` (fingerprint prefix), `proto=1`, `pair=0|1`.
- Static addresses in config as a fallback. This covers Tailscale names, where mDNS does not cross.
- Discovery only finds addresses. Trust comes only from the pinned key.
- macOS: Local Network permission is required for mDNS and LAN sockets. The bundle needs `NSLocalNetworkUsageDescription` and `NSBonjourServices`. Verify in spike S6 that a LaunchAgent-started bundle binary gets the prompt.

### Threat model

In scope:

- **Other devices on the LAN** (guests, IoT). They must not inject input, read keystrokes, clipboard or audio, or pair without the user's confirmation. QUIC with TLS 1.3 and pinned keys covers this. Pairing is only possible during an open window.
- **Spoofed discovery.** Harmless. A wrong address fails the key check.
- **Replay and stale state.** TLS prevents replay. Focus epochs drop stale focus messages.
- **Sensitive clipboard data.** Concealed and transient items are not synced by default (section 8.2). Contents are never logged.

Out of scope, and stated plainly:

- **Malware running as the user, or root, on any paired machine.** It can already read the clipboard and inject input locally. A paired peer is trusted for the channels it is allowed. Keystroke injection from a compromised peer is inherent to any KVM. Per-peer channel permissions and quick revocation limit the damage.
- **Traffic analysis.** Packet timing still shows when keys are pressed. This is acceptable on a home LAN.

### Versioning

`Hello` carries `proto` and per-channel versions. A major mismatch shows a clear "update the other machine" status. It never falls back to a silent partial mode. This is a direct lesson from the incompatible LAN Mouse builds that both say 0.11.0.

## 6. Latency budget

All numbers are **estimates to measure**, not measurements. "Wi-Fi" assumes one hop on a 5 GHz network.

| Channel | Path | Estimate, wired | Estimate, Wi-Fi | Target | How to measure |
|---|---|---|---|---|---|
| Pointer motion | capture, encode, datagram, inject | 1 to 3 ms | 3 to 15 ms, with spikes | p99 under 10 ms wired | Capture timestamp in each datagram. Clock offset from a ping exchange in the session (use the lowest-RTT sample). `lan-desk stats` histograms. Check end to end with 240 fps phone video of the mouse and both screens. |
| Keys and buttons | capture, control stream, inject | 1 to 3 ms. One loss adds about RTT plus ack delay. | 3 to 20 ms | p99 under 15 ms wired | Same timestamps. Count retransmits from quinn stats. |
| Edge crossing | edge hit, Enter, Ack, first injected motion | 2 to 5 ms | 5 to 25 ms | under 30 ms | Timestamp the edge hit and the Ack. |
| Mic, Opus 10 ms frames | capture buffer, encode, network, jitter buffer, virtual device | 20 to 35 ms with a fixed PipeWire quantum of 256 or 480; add about 21 ms at the default 1024-sample quantum | 35 to 80 ms | under 40 ms wired | Loopback: play a click into the Mac mic, record the Mac mic and the Linux virtual source together, and cross-correlate. Log jitter-buffer depth and late or lost frames. |
| Mic, raw PCM 5 ms blocks (debug option) | same, no codec | 12 to 25 ms | 30 to 70 ms | for comparison | Same test. |
| Clipboard text (under 256 KB) | copy, offer with inline text, write to the peer clipboard | under 50 ms | under 100 ms | paste never blocks over 100 ms | Script: copy on A, then paste on B through `wl-paste` or `pbpaste`, with timestamps. |
| Clipboard image, 10 MB | offer, then lazy fetch on paste | 0.1 to 0.3 s on gigabit | 1 to 3 s | under 1 s wired | Same script, with a fixed PNG. |
| HID report (foot pedal) | read report, stream, inject | 1 to 3 ms, plus the device poll interval | 3 to 20 ms | under 10 ms wired | Timestamp at read and at inject. Check the device poll interval from its descriptor. |

The scout's Opus estimate assumed 2.5 to 5 ms frames. This table assumes 10 ms frames (see [Opus recommended settings](https://wiki.xiph.org/Opus_Recommended_Settings) for frame sizes). Lan Mic has no Linux-to-Mac latency numbers. The MVP must publish the first real numbers.

## 7. The "active machine" focus model

### Terms

- **Source**: the machine whose physical keyboard and mouse are being used. Usually the Mac. Either machine can be a source, but only one is active at a time.
- **Active machine**: the machine that receives input now. It is the source itself when focus is local.
- **Owner of a device**: the machine where a mic or pedal is physically attached.

### State machine (on the source)

| State | Meaning | Events and next state |
|---|---|---|
| `Local` | Input goes to this machine. | Edge hit toward peer P, with no mouse button held: send `Enter{epoch+1, pos, modifiers}`, go to `Entering(P)`. While a button is held, crossing is blocked, so a drag never splits across machines. |
| `Entering(P)` | Waiting for P to accept. Capture is not yet grabbed. | `Ack(epoch)`: grab capture, go to `Remote(P)`. No ack in 500 ms, or P lost: go to `Local`, log once. |
| `Remote(P)` | Captured input goes to P. | Receiver reports its return edge (`Leave`), release hotkey, P lost, local sleep or lock, P sleep, or capture error: release capture locally **at once**, send `ReleaseAll` and `Leave{epoch}`, go to `Leaving(P)`. |
| `Leaving(P)` | Local again, waiting for P to confirm it released keys. | `LeaveAck`, 500 ms timeout, or P lost: go to `Local`. |

On the receiver: `Idle`, then `Active(source, epoch)` on `Enter`, which it acks. On `Leave`, source lost, or no held-key snapshot for 1 s while keys are held, it releases every key and button it injected, then goes to `Idle`. A machine that is itself in `Entering` or `Remote` refuses an incoming `Enter`, so two sources can never both own focus.

Rules:

- Enter and Leave use the reliable stream, so the transport retransmits them. Unlike LAN Mouse, there is no application-level resend loop. A newer epoch, ordered as `(counter, machine_id)`, always wins.
- **Peer loss** comes from the control-stream heartbeat: 1 s without one is treated as Leave on both sides. The QUIC connection itself stays up for its longer idle timeout (section 5).
- **Sleep and wake.** Notifications alone do not leave time to send `Leave`. macOS: register with `IORegisterForSystemPower`, send `Leave`, then call `IOAllowPowerChange`. Linux: hold a logind delay inhibitor, handle `PrepareForSleep`, then release it. Before sleep: Leave, and tell peers "sleeping". After wake: start in `Local`, reconnect, and never resume a remote focus.
- **Screen lock** on the source: go to `Local`, so the password is typed on the right machine.
- **Emergency return.** A fixed hotkey on the source (default Ctrl+Alt+Escape, as in the Dell receiver) always forces `Local`. It is handled before anything is forwarded.
- **Phase 1 hook race.** LAN Mouse hooks are separate `sh -c` processes and can arrive out of order. A timestamp taken inside the hook does not fix this, because the processes themselves can start out of order. Two options: (a) send upstream a small LAN Mouse patch that exports the event kind and a sequence number as environment variables to the hook, or (b) settle for about 100 ms after a hook event and accept the last one. The daemon also offers `lan-desk focus local` as a manual reset. Since the enter hook fires before the Ack, phase-1 focus is a hint, not a guarantee. The race goes away in phase 2.

### Stuck keys and modifiers

- The sender tracks the set of keys and buttons it has forwarded and not released. On every exit from `Remote`, it sends `ReleaseAll`.
- The receiver tracks what it injected and releases it on `Leave`, on peer loss, and on a held-key snapshot that disagrees.
- On `Enter`, the sender includes the current modifier state, so the receiver starts in sync (the Deskflow [#8437](https://github.com/deskflow/deskflow/issues/8437) class of bug).
- On return to `Local`, the source re-syncs its own OS modifier **and mouse button** state. On macOS, post a flags-changed event that matches the real hardware state, because keys pressed while grabbed were never seen locally. This also covers a peer lost in the middle of a drag.

### How focus drives each channel

| Channel | Behavior on focus change |
|---|---|
| Input | It is the focus source. See above. |
| Mic | Route when `active != mic owner` and focus has stayed put for about 300 ms. The delay stops fast crossings from moving call streams back and forth. Start capture after that settle time, not on every edge hit, so the macOS mic indicator does not flash on each crossing. The active machine sets its virtual mic as default **only on the first real PCM frame**. On return, peer loss, mute, or 2 s without audio: restore the saved default and move streams back. |
| Clipboard | On a local copy, send an offer (types, sizes, flags, `(origin, seq)` tag, small text inline) to peers at once. Each peer publishes it lazily (types only, bytes on paste). On focus enter, the new active machine prefetches items under a size cap, so paste never waits and content survives if the other machine sleeps. Echo suppression uses ownership, not a content hash: a lazy item has no bytes to hash, and TIFF to PNG conversion changes them. On macOS, ignore the `changeCount` we wrote ourselves. On Wayland, ignore selections whose source is our own data-control source. Note that a clipboard-history app on the receiver will fetch every lazy item at once. The size cap and rate limit keep that cheap. |
| HID | Default: reports go to the active machine. Per-device option: pin to one machine regardless of focus. On focus change, send release reports for any held usage to the old target first. |

### Lan Mic lessons, kept as rules

1. Only real PCM activates a route. A peer that says "capturing" is not enough.
2. Save the default input before switching, restore it after, and persist the saved state atomically (0600) so a crash can recover at startup.
3. The user's manual choice wins. If the user changes the default input while routed, do not restore over it. Never guess an unrelated device to restore.
4. Move existing recording streams once on activate, because Chromium caches the old default. Later manual moves are left alone.
5. Refuse monitor sources and our own virtual source as mic input.

One open design question from this draft (section 10): should the mic stay routed while an app on the receiving machine is still recording, even after focus moves back? Lan Mic cuts the mic at once, which can drop a call when you glance at the other screen. Both OSes can tell whether the virtual mic is in use. macOS: `kAudioDevicePropertyDeviceIsRunningSomewhere`. Linux: source-outputs on the virtual source.

## 8. Per-channel design notes

### 8.1 Input

| | macOS (sender and receiver) | Hyprland (sender and receiver) |
|---|---|---|
| Capture | `CGEventTap` via `input-capture`. Needs Accessibility. Whether Input Monitoring is also needed on recent macOS releases is open (LAN Mouse's code comment says Accessibility is enough). Handle `disabled by timeout` by re-enabling, and keep the tap callback cheap. | Default: layer-shell backend in `input-capture` (pointer constraints, relative pointer, shortcuts inhibit). Watch [#554](https://github.com/feschber/lan-mouse/issues/554). Alternative: the InputCapture portal. Hyprland merged a native input-capture protocol on 2026-07-15 ([Hyprland #7919](https://github.com/hyprwm/Hyprland/pull/7919), in v0.57.2), but xdg-desktop-portal-hyprland still never sends modifier events ([xdph #436](https://github.com/hyprwm/xdg-desktop-portal-hyprland/issues/436), open). |
| Emulation | `CGEvent` posted at the HID tap location, via `input-emulation`. Needs Accessibility. | `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1` via `input-emulation`. Both are implemented in Hyprland (`src/protocols/VirtualPointer.cpp`, `VirtualKeyboard.cpp`). The RemoteDesktop portal is still missing ([xdph #252](https://github.com/hyprwm/xdg-desktop-portal-hyprland/issues/252), [#428](https://github.com/hyprwm/xdg-desktop-portal-hyprland/pull/428), open), so libei emulation is not an option on Hyprland. Fallback: uinput, as in the Dell receiver. It is compositor-independent, also works on the lock screen, and needs `/dev/uinput` access. |
| Cursor placement on enter | Warp with `CGWarpMouseCursorPosition` | Virtual pointer absolute motion, or `hyprctl dispatch movecursor` |

- **Keycodes**: Linux evdev codes on the wire, as LAN Mouse and rkvm do. The receiver's layout applies. No characters on the wire. macOS virtual keycodes map through the existing table in `input-event`.
- **Wayland virtual keyboard keymap**: the receiver uploads an xkb keymap. Use the session's real keymap, so AltGr and layouts match (the Deskflow AltGr bug on Hyprland is the warning).
- **Layout of screens**: v1 supports one edge per peer (left, right, top, bottom), as LAN Mouse does. Multi-monitor mapping of the return position ([lan-mouse #566](https://github.com/feschber/lan-mouse/issues/566)) is phase 4.
- **Spike S1 decides** layer-shell versus portal capture, and wlroots versus uinput emulation, on the real Linux box.

### 8.2 Clipboard

- **macOS change detection**: poll `NSPasteboard.general.changeCount` every 250 ms. There is no change notification ([Chromium comment](https://chromium.googlesource.com/chromium/src/+/08d828b920062e2b0be1f95b7d2416d163091745/base/mac/pasteboard_changed_observation.mm)). `changeCount` can miss a same-type replace, so also compare a content hash when the count is unchanged but the types are relevant. Only do this hash check on focus change, not every tick.
- **macOS privacy prompt**: Apple previewed a "Paste from Other Apps" prompt in macOS 15.4 ([mjtsai](https://mjtsai.com/blog/2025/05/12/pasteboard-privacy-preview-in-macos-15-4)). Whether newer macOS releases enforce it by default was **unverified** at draft time, and reports conflicted. Design for it anyway: check types first with the `detect` methods, read data only when a peer needs it, and expose the `accessBehavior` state in `lan-desk doctor`. Spike S4 checks this on macOS.
- **Concealed and transient markers**: skip items that carry `org.nspasteboard.ConcealedType`, `TransientType` or `AutoGeneratedType` ([nspasteboard.org](https://nspasteboard.org/)) by default. On Linux, skip the `x-kde-passwordManagerHint` MIME type, which KeePassXC is believed to set (verify). A per-peer setting can allow concealed items, and they still never touch disk or logs.
- **Lazy provision**: on macOS, publish with an `NSPasteboardItemDataProvider`, so bytes are fetched when an app pastes. On Wayland, a data-control source gets `send(mime, fd)` when an app pastes, and we stream from the peer into the fd. Both OSes support "bytes on paste" natively.
- **Wayland protocol**: Hyprland implements `ext-data-control-v1` since 2025-08-15 ([Hyprland #11323](https://github.com/hyprwm/Hyprland/pull/11323), `src/protocols/ExtDataDevice.cpp`) and the older `wlr-data-control` (`DataDeviceWlr.cpp`). The scout note left this open. It is now **verified**. Use `wl-clipboard-rs` 0.9.5 (Oct 2026) on Linux, and `arboard` 3.7 or direct `objc2-app-kit` on macOS. Check whether `arboard`'s Wayland image path works before relying on it. We probably don't need it there.
- **Types in v1**: UTF-8 text, HTML, PNG (convert TIFF to PNG on the Mac side). Map between UTIs (`public.utf8-plain-text`, `public.png`) and MIME types (`text/plain;charset=utf-8`, `image/png`).
- **Files (phase 3)**: Mac `public.file-url` maps to `text/uri-list` on Linux. Transfer on paste into a per-session cache directory, then offer local paths. Set a size cap with a prompt above it. Handle `NSFilePromiseProvider` items, whose files may not exist yet when `changeCount` moves.
- **Primary selection**: not synced in v1.

### 8.3 Mic

- **Codec**: Opus with `OPUS_APPLICATION_RESTRICTED_LOWDELAY` (CELT only, confirmed in [libopus `opus_defines.h`](https://github.com/xiph/opus/blob/main/include/opus_defines.h)), 48 kHz mono, 10 ms frames, about 64 kbps, in-band FEC off on wired. Opus brings packet loss concealment for free. Use the `opus` crate 0.4.0 (Aug 2026). `audiopus` has had no release since 2021. Keep raw PCM as a debug option for A/B latency tests.
- **Jitter buffer**: adaptive. Start at 2 frames (20 ms), with a floor of 1 frame and a ceiling of 60 ms. Grow on late frames and shrink slowly when stable. Use Opus PLC for missing frames.
- **Clock drift**: the two machines' audio clocks differ slightly. Lan Mic drops or underruns when its bounded queue drifts. Fix this by steering a `rubato` resampler ratio (plus or minus 0.1 percent) from the jitter-buffer fill level.
- **Mac capture**: `cpal` 0.18 with `BufferSize::Fixed` (480 samples), as Lan Mic does today.
- **Mac virtual mic (receiving)**: BlackHole 2ch for the MVP, since Lan Mic already uses it. Later, our own AudioServerPlugIn (user-space HAL plug-in, no kext) named "lan-desk Mic". It needs no third-party install, and it can tell us when an app is recording. Rust option: `tympan-aspl` 0.1 (young). C++ option: `libASPL`. Risk: a macOS 26.5 forum report says `StartIO` never fires for some clients ([thread 835816](https://developer.apple.com/forums/thread/835816)). Linux-to-Mac audio has **never passed** end to end in Lan Mic. Treat it as a spike (S3b), not a given.
- **Linux virtual mic**: keep Lan Mic's proven pair for the MVP: `module-null-sink` plus `module-remap-source` through `pactl`. Later, a native PipeWire node with `media.class=Audio/Source/Virtual` through the `pipewire` crate 0.10. That class is used in practice but is not in the documented class list, so verify that WirePlumber honors it.
- **Error handling**: async sockets, no 100 ms blocking timeouts. Log route state changes once, not per frame.

### 8.4 HID and USB

Approaches:

| Approach | Linux receiver | macOS receiver | Vendor apps see real VID/PID | Verdict |
|---|---|---|---|---|
| Translate to key or mouse events | uinput or the input channel's emulation | `CGEvent` (Accessibility) | No | **Default.** Works both ways today. |
| Forward raw HID reports, recreate the device | `/dev/uhid` (`UHID_CREATE2`, `UHID_INPUT2`, answer GET and SET report) ([kernel doc](https://www.kernel.org/doc/html/latest/hid/uhid.html)) | CoreHID `HIDVirtualDevice` (a Swift API, macOS 15+) needs `com.apple.developer.hid.virtual.device`. It can be requested in the developer portal, but approval is slow: one request waited 2.5 months ([forum 845599](https://developer.apple.com/forums/thread/845599)). The DriverKit route needs a separate entitlement ([forum 840311](https://developer.apple.com/forums/thread/840311)). | Yes, if the descriptor and IDs are copied | Linux receivers only. Phase 3. |
| USB/IP (whole device) | `vhci-hcd`. No auth or crypto in the protocol ([kernel doc](https://docs.kernel.org/usb/usbip_protocol.html)), so tunnel it. | Not possible. No open-source client, and a virtual host controller needs `com.apple.developer.usb.host-controller-interface`. usbipd-mac reports Apple denied its related request ([usbipd-mac](https://github.com/beriberikix/usbipd-mac)). | Yes | Out of scope. |
| Commercial (VirtualHere, FlexiHub) | Yes | Claimed. HID support is unverified. | Yes | Not ours to control. Mention only. |

**The macOS receiver limit, stated plainly:** without an Apple-granted entitlement, which is slow to get and not assured, a Mac cannot present a forwarded device as a real HID or USB device. It can only receive translated key, mouse or scroll events. The Karabiner DriverKit driver is the one existing workaround for keyboard-type output, and it is a separate install.

**Sender side**: macOS reads with `IOHIDManager` and seizes the device (`kIOHIDOptionsTypeSeizeDevice`), so the local machine ignores it. This may need Input Monitoring. Verify with the real pedal. Linux reads `hidraw` or evdev with `EVIOCGRAB`. Use `hidapi` 2.6 on both, plus an evdev path on Linux.

**Recommendation for the foot pedal:**

1. First identify it (spike S5): `ioreg` or `hidutil list` on the Mac, `lsusb -v` and the report descriptor on Linux. Is it keyboard-class (sends keys such as F13 or B) or vendor-class?
2. If it is **keyboard-class** and should act on the active machine: **no HID channel is needed**. The capture backend already sees its key events like any keyboard, so the input channel forwards them when focus is remote. Remap with the OS or a lan-desk key map.
3. If it is keyboard-class but must always go to one machine (for example, a transcription app on the Linux box), or if it is **vendor-class**: use the HID channel. Seize it on the owner, send raw reports, then translate to keys on a Mac receiver, or recreate it with uhid on a Linux receiver.
4. Do not use USB/IP for the pedal.

## 9. MVP slice and roadmap

### Spikes first (about 1 to 2 weeks, each with a written result)

| Spike | Question | Pass condition |
|---|---|---|
| S1 Input crates | Do `input-capture` and `input-emulation` (pinned at `69958c6`) work in a small harness on the Mac and the Linux box, over a minimal QUIC link, with no LAN Mouse service layer? Which Hyprland backends are stable? | A full workday of real use, including sleep, screen lock and return to the Mac, with no panic, no stuck key, and no repeated-Enter loop. Record which backends were picked. This is the riskiest part of the design, so it runs first. |
| S2 QUIC on the LAN | quinn datagram and stream latency, Mac to Linux box, wired and Wi-Fi. Effect of keepalive and idle timeout. | p99 one-way under 5 ms wired. Clean reconnect after sleep. |
| S3a Mic Mac to Linux | Opus low-delay, jitter buffer and drift steering into the PipeWire virtual source. | Loopback-measured latency published. 1 hour with no under or overrun spam. |
| S3b Mic Linux to Mac | Does BlackHole receive work end to end on current macOS? | Audio in a real Mac app, measured. If it fails, plan the AudioServerPlugIn. |
| S4 Mac pasteboard | Does current macOS prompt on programmatic reads? Does `changeCount` polling behave? | Prompt behavior documented, and `doctor` reports it. |
| S5 Pedal | Device class, report descriptor, whether seize needs Input Monitoring. | Choice between section 8.4 cases 2 and 3. |
| S6 macOS bundle and TCC | A LaunchAgent starts the binary inside the `.app`, and Accessibility, Microphone and Local Network grants survive a rebuild with a stable signature. | Grants stay after 3 rebuilds. |

### MVP: the smallest slice that proves the architecture

On the initial macOS and Hyprland test pair:

- The `lan-desk agent` daemon on both machines, with LaunchAgent and systemd user unit installers. It does not change an existing Lan Mic install. Both tools would switch the Linux box's default input, so Lan Mic's routing must be turned off while the lan-desk mic channel is under test, then turned back on afterwards if needed.
- Static peer addresses (mDNS comes later), SAS pairing, pinned-key QUIC session, `Hello` with versions.
- The focus bus, fed by LAN Mouse hooks (phase 1 `FocusSource`).
- **Mic channel, Mac to Linux box**: Opus over datagrams, jitter buffer, Lan Mic routing rules. This proves datagrams and focus-driven routing.
- **Clipboard channel, both ways**: text and PNG, offers plus lazy fetch. This proves reliable streams and focus-timed prefetch.
- `lan-desk status`, `stats` and `doctor`.

Exit criteria: run lan-desk in place of Lan Mic for a week of daily use. Latency numbers are measured, not guessed. An 8-hour soak test produces no repeated error lines.

### Phases

| Phase | Scope | Exit |
|---|---|---|
| 0 | Spikes S1 to S6 | Written results. Architecture confirmed or changed. |
| 1 (MVP) | As above | Lan Mic retired. |
| 2 | Native input channel: capture and emulation via the crates, our focus state machine, stuck-key handling, sleep, lock and emergency return | LAN Mouse uninstalled. A test script for stuck keys and modifiers passes. A week of daily use with no relaunch. |
| 3 | HID channel for the pedal. Clipboard files. Linux-to-Mac mic, if S3b allows. | Pedal works end to end. Files paste both ways. |
| 4 | Polish: tray UI, mDNS discovery, own AudioServerPlugIn, multi-monitor edges, per-peer permission UI, packaging. Windows only if a Windows machine appears. | |

## 10. Open questions from the initial draft

1. **Architecture.** Approve phased C: a new daemon now, LAN Mouse as a temporary focus source, then a native input channel on LAN Mouse's crates? The alternatives are A (stay a companion forever) or B (fork LAN Mouse).
2. **Language.** Rust, to match Lan Mic and to reuse the LAN Mouse crates, quinn, cpal and wl-clipboard-rs. Swift would only matter for a CoreHID virtual device, which needs a slow, uncertain entitlement, and could be a small Swift helper later if it is ever granted. Lean: Rust, with small `objc2` bindings for AppKit and CoreAudio as Lan Mic does.
3. **License.** GPL-3.0-or-later, so the LAN Mouse crates can be linked. Same as Lan Mic.
4. **Name.** Keep `lan-desk`, or rename now before the bundle ID and config paths exist?
5. **Foot pedal.** Which model? Which machine is it plugged into? Should it follow focus, or always drive one machine?
6. **Mic during calls.** Should the mic stay routed while an app on the receiving machine is still recording, even after focus returns? Or cut at once, as Lan Mic does?
7. **Network.** Are both machines wired? If the Mac is on Wi-Fi, the input and mic targets in section 6 change.
8. **Concealed clipboard items.** Never sync passwords (the default), or allow them per peer?
9. **Apple signing.** Use Developer ID signing (which gives a stable signature for TCC and is required for any future restricted entitlement request) or ad-hoc local builds?
10. **Linux-to-Mac mic.** Is it needed for the MVP, or is Mac to Linux enough at first?
11. **Screen layout.** Does the Mac use more than one display at the crossing edge? That moves multi-monitor work earlier.
12. **Upstream patches.** Is a small LAN Mouse patch acceptable for phase 1 (the hook sequence number in section 7), or should phase 1 live with the settle-time workaround?
13. **Second source.** Is the Linux box's own keyboard and mouse ever used to drive the Mac? If not, v1 can fix the Mac as the only source, and the split-brain rules in section 7 become a safety net only.
14. **Mic indicator.** Is it fine that the macOS orange mic dot shows whenever focus is on the Linux box, even when no app there is recording?

## Appendix: claims checked for this draft

Checked against source or primary repos on 2026-12-01:

- **Overturned**: LAN Mouse IPC `ClientState.active` is "client enabled", not "pointer is on this client" (`src/client.rs`). The IPC has no per-crossing focus event. Only hooks fire per crossing.
- **Verified**: hooks run `sh -c <cmd>` with no arguments, on the capturing side only (`src/service.rs` `spawn_hook_command`). IPC broadcasts to all clients and syncs new ones (`lan-mouse-ipc/src/listen.rs`). Liveness is 4 pings 500 ms apart (`src/connect.rs`).
- **Verified**: `input-capture`, `input-emulation`, `input-event` 0.4.0 and `lan-mouse-proto` 0.3.0 are on crates.io (published 2026-06-12), all GPL-3.0-or-later.
- **Verified**: the repeated `releasing capture: <addr> entered this device` line is logged on every received Enter (`src/emulation.rs:153`). The sender resends Enter on every captured input event while it waits for an Ack (`src/capture.rs` lines 378 to 381), so a lost or late Ack floods the log. Why the Ack is lost in real setups is still unknown.
- **Corrected in review**: the CoreHID virtual-device entitlement can be requested and is slow to approve, not blocked outright. Forum 840311 is about the DriverKit entitlement.
- **Verified**: Hyprland implements `ext-data-control-v1` (since 2025-08-15), `wlr-data-control`, virtual pointer and virtual keyboard, and a native input-capture protocol (merged 2026-07-15, present in v0.57.2). xdph [#436](https://github.com/hyprwm/xdg-desktop-portal-hyprland/issues/436) (modifiers) and RemoteDesktop [#252](https://github.com/hyprwm/xdg-desktop-portal-hyprland/issues/252) are open. Clipboard portal [#452](https://github.com/hyprwm/xdg-desktop-portal-hyprland/pull/452) closed without merge.
- **Verified**: `OPUS_APPLICATION_RESTRICTED_LOWDELAY` exists in libopus. Crate versions: quinn 0.11.12, rustls 0.23.46, snow 0.10.3, mdns-sd 0.22.0, opus 0.4.0 (audiopus last released 2021), wl-clipboard-rs 0.9.5, arboard 3.7.0, pipewire 0.10.1, cpal 0.18.2, hidapi 2.6.7, webrtc-dtls 0.12.0 (May 2025), uhid-virt 0.0.8 (Jan 2025).
- **Still unverified at draft time**: recent macOS pasteboard prompt default; Input Monitoring needs for `CGEventTap` and HID seize; CoreHID virtual device details; BlackHole receive on recent macOS; WirePlumber handling of `Audio/Source/Virtual`; the pedal's device class; all latency numbers.
