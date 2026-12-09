# LAN Mouse (feschber/lan-mouse) - state as of 2026-12-01

Local clone of the upstream repo (read only, not built; depth 200, HEAD `69958c6`, 2026-10-25).
Repo: https://github.com/feschber/lan-mouse

## 1. Release, activity, license, layout

- **Latest release:** v0.11.0, published 2026-06-12 (`gh api repos/feschber/lan-mouse/releases/latest`). Release notes lead with "Encrypted network traffic ... DTLS" (https://github.com/feschber/lan-mouse/releases/tag/v0.11.0).
- **Since then:** 48 commits on main after the v0.11.0 tag (local `git rev-list --count v0.11.0..HEAD`). Rolling `main-<sha>` pre-releases continue; newest is 2026-10-25.
- **Default-branch HEAD:** commit dated 2026-10-25 (`gh api repos/feschber/lan-mouse/commits/main`). Repo `pushedAt` shows 2026-11-01 and `updatedAt` 2026-12-01 (issue/PR activity continues into late November).
- **Counts (GraphQL, 2026-12-01):** 120 open issues, 57 open PRs, 140 closed issues, 201 merged PRs total. About 5,500 stars. Created 2022-09-15.
- **License:** GPL-3.0-or-later (`Cargo.toml`, `LICENSE`). Any distributed fork must stay GPL-3.
- **Workspace** (`Cargo.toml` `[workspace] members`, version 0.11.0): `input-capture`, `input-emulation`, `input-event`, `lan-mouse-ipc`, `lan-mouse-cli`, `lan-mouse-gtk`, `lan-mouse-proto`, plus the root binary crate `src/`.
- **Rust LOC (tracked .rs files, approx):** total 15,395. `lan-mouse-gtk` ~2,760; root `src/` ~3,550; `input-capture` ~3,965; `input-emulation` ~2,750; `input-event` ~1,120; `lan-mouse-ipc` ~710; `lan-mouse-proto` 309; `lan-mouse-cli` 177.
- **Architecture doc:** `AGENTS.md` (pipeline: input-capture -> lan-mouse-ipc -> input-emulation), `DOC.md`, `README.md`.
- **Stale docs warning:** `AGENTS.md` and `DOC.md` say connection requests are TCP on the same port. The code uses UDP plus DTLS (see section 2). Trust the code.

## 2. Wire protocol

- **Transport:** UDP for input events, port 4242 by default (`config.toml`, `README.md:330`, `firewall/lan-mouse.xml`). Connect side binds `0.0.0.0:0` and runs a DTLS client over the UDP socket (`src/connect.rs:52-70`). Listen side is in `src/listen.rs`. No TCP listener exists for peer traffic.
- **Message enum:** `lan-mouse-proto/src/lib.rs`. `ProtoEvent` variants: `Enter(Position)`, `Leave(serial u32)`, `Ack(serial u32)`, `Input(InputEvent)`, `Ping`, `Pong(bool)`, `Hello { commit: [u8; 8] }`.
- **Input payloads:** `InputEvent` from `input-event`: pointer motion, button, axis, axis-discrete-120, keyboard key, keyboard modifiers.
- **Encoding:** hand-written binary. First byte is the `EventType` tag (`lan-mouse-proto/src/lib.rs`, `From<ProtoEvent>` impl), then fixed fields. Largest event is motion: u8 + u32 time + 2 x f64 (`MAX_EVENT_SIZE`). Byte order not checked.
- **Versioning:** no protocol version field seen. `Hello` (added later) exchanges the 8-char short commit hash so peers can warn on mismatch. Unknown event types are skipped per the comment on `Hello`. `AGENTS.md` says "Version bumps required when serialization changes", but I found no version constant in proto.
- **Position:** `Position { Left, Right, Top, Bottom }` (`lan-mouse-proto/src/lib.rs`). Each client entry in config is placed on one side of the local screen.
- **Edge crossing (sender):** `src/capture.rs:334-395` (`handle_capture_event`). On the first capture event for a client, state becomes `WaitingForAck`, and the sender sends `Enter(opposite_pos)`, where `opposite_pos` is the side on the receiver. It repeats `Enter` until `Ack`, then sends `Input` (state `Sending`).
- **Ack/Leave:** receiver answers `Enter` with `Ack(0)` (`src/emulation.rs:151-161`). Sender gets `Leave` when the remote returns the cursor, or when the release bind fires (`src/capture.rs:291-300`, `397-445`). Leave is re-sent and can be lost over UDP (comment at `src/capture.rs:416`).
- **Keepalive:** `Ping`/`Pong(emulation_available)` (`src/connect.rs:239`, `src/emulation.rs:164`). Receiver checks every 5 s (`src/emulation.rs:141`, `209-220`) and releases pressed keys for any peer silent for more than 1 s. Ping send interval: unverified.
- **Liveness and keys:** `README.md` roadmap items "Liveness tracking" (ungrab mouse, release keys when offline) are checked off.

## 3. Encryption and auth

- **DTLS:** `webrtc-dtls` 0.12 (`Cargo.toml`). Rustls is a dependency (`rustls` with `ring`) used for types. `src/connect.rs:54-63` builds the DTLS config with `insecure_skip_verify: true` and `extended_master_secret: Require`. Server-side verification is in `src/listen.rs:78-110`.
- **Identity:** each device has a self-signed certificate (`webrtc_dtls::crypto::Certificate::generate_self_signed`), saved as PEM (`src/crypto.rs:55-70`, default or `--cert-path`/`cert_path` in config).
- **Fingerprint:** SHA-256 of the DER cert, lowercase colon hex (`src/crypto.rs:21-30`).
- **Authorization model (pinning):** the server checks the peer fingerprint against `[authorized_fingerprints]` in `config.toml` (`src/listen.rs:81-100`). Unknown peers fail the handshake and their fingerprint is queued as a `ConnectionAttempt`. The user approves it with `lan-mouse-cli authorize-key` or the GTK UI (`lan-mouse-cli/src/lib.rs:69-74,160-170`; `src/emulation.rs:186-189`).
- **Config file:** TOML at XDG config dir (`src/config.rs:55-60`). Keys: `capture_backend`, `emulation_backend`, `port`, `release_bind`, `cert_path`, `[authorized_fingerprints]`, `[[clients]]` with `hostname`, `ips`, `port`, `position`, `activate_on_startup`, `enter_hook`, `leave_hook` (`src/config.rs:60-90`; sample `config.toml`).

## 4. Input capture per OS

Backends are tried in order: libei, layer-shell, X11, Windows, macOS, dummy (`input-capture/src/lib.rs:315-350`).

- **macOS:** `CGEventTap` on mouse and keyboard events (`input-capture/src/macos.rs`, about 900 lines). Permission: Accessibility is checked with `AXIsProcessTrusted` (`lan-mouse-gtk/src/macos_privacy.rs`). The comment there says Accessibility also grants the event-tap right that Input Monitoring usually gates on macOS 13+. Input Monitoring status not separately verified. Key mapping uses the `keycode` crate (`input-capture/src/macos.rs:226`).
- **Wayland, wlroots/KDE:** `layer-shell` backend (`input-capture/src/layer_shell.rs`, 1,021 lines). Creates 1-pixel `zwlr_layer_surface` windows on screen edges. Uses `zwp_pointer_constraints`, `zwp_relative_pointer`, and `zwp_keyboard_shortcuts_inhibit` (per `README.md:485`). Hyprland is listed as supported on this path.
- **Wayland, GNOME/KDE:** `libei` backend through the InputCapture portal (`input-capture/src/libei.rs`, 669 lines). The code also restarts sessions on device change, with comments about Hyprland fd leaks (`libei.rs:55-59`). Requires GNOME 45+ or Plasma 6.1+ (`README.md:35-36,466`).
- **X11:** capture is not implemented (`README.md:44`, roadmap item unchecked). Emulation only.
- **Windows:** low-level hooks `SetWindowsHookExW` with `WH_MOUSE_LL` and `WH_KEYBOARD_LL` (`input-capture/src/windows/event_thread.rs`).

## 5. Input emulation per OS

Order: Wlroots, Libei, Xdp (portal), X11, Windows, MacOs, Dummy (`input-emulation/src/lib.rs:110-124`).

- **wlroots:** `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1` (`input-emulation/src/wlroots.rs`).
- **libei:** EI emulation through the RemoteDesktop portal (`input-emulation/src/libei.rs`).
- **xdg-desktop-portal RemoteDesktop:** `input-emulation/src/xdg_desktop_portal.rs` (182 lines).
- **X11:** XTest (`XTestFakeKeyEvent`, `XTestFakeButtonEvent`, `XTestFakeRelativeMotionEvent`) in `input-emulation/src/x11.rs`.
- **Windows:** `SendInput` (`input-emulation/src/windows.rs`).
- **macOS:** `CGEvent::new_mouse_event`, `new_keyboard_event`, `new_scroll_event`, posted at `CGEventTapLocation::HID` (`input-emulation/src/macos.rs`, 741 lines).

## 6. Keyboard layout and keycode translation

- Canonical key codes are Linux evdev codes in `input-event/src/scancode.rs` (`enum Linux`, 851-line file, plus a Windows scancode enum). Windows scancodes are in the same file.
- macOS keycodes are mapped to these with the `keycode` crate (`input-capture/src/macos.rs:224-230`). `input-event/src/scancode.rs` contains "MacOS KeyCode Translation" per the README roadmap.
- No xkb keymap is sent over the wire. `DOC.md:46-51` has a sequence diagram with "request the keymap of a device" and "Ack (Keyboard Layout)", but I found no keymap message in `lan-mouse-proto`. So layout differences are probably handled by the receiving OS on keycodes alone. Unverified.

## 7. IPC and frontend interface (relevant to Lan Mic)

- **Daemon:** `lan-mouse daemon` runs the service. `lan-mouse cli ...` talks to it (`src/config.rs:121-130`, `lan-mouse-cli/src/lib.rs`).
- **Socket:** Unix domain socket. Linux: `$XDG_RUNTIME_DIR/lan-mouse-socket.sock`. macOS: `$HOME/Library/Caches/lan-mouse-socket.sock`. Windows: TCP `127.0.0.1:5252` (`lan-mouse-ipc/src/lib.rs:298-312`, `lan-mouse-ipc/src/listen.rs:62-75`).
- **Wire format:** one JSON object per line (`serde_json`, `lan-mouse-ipc/src/connect.rs:33-43`, `listen.rs:96,128`).
- **Events (`FrontendEvent`, `lan-mouse-ipc/src/lib.rs:190-230`):**
  - `State(handle, config, state)`. `ClientState.active` says whether this client is currently receiving input (outbound side).
  - `Created`, `Deleted`, `Enumerate` (full list on connect), `NoSuchClient`.
  - `DeviceEntered { fingerprint, addr, pos }` (incoming: a remote entered this machine).
  - `DeviceConnected`, `IncomingDisconnected`, `ConnectionAttempt { fingerprint }`.
  - `CaptureStatus`, `EmulationStatus`, `PortChanged`, `Error`, `AuthorizedUpdated`, `PublicKeyFingerprint`.
- **Requests:** `Activate(handle, bool)`, `Create`, `Delete`, `UpdatePosition`, `UpdateHostname`, `UpdatePort`, `AuthorizeKey`, `RemoveAuthorizedKey`, `UpdateEnterHook`, `UpdateLeaveHook`, `EnableCapture`, `EnableEmulation`, `Sync`, `SaveConfiguration` (`lan-mouse-ipc/src/lib.rs:232-270`).
- **Simplest hook point:** per-client `enter_hook` and `leave_hook` shell commands in `config.toml`. Added by PRs #448 and #407 (Ty Smith, 2026-09-23). Sample in `config.toml:36-39`. Exact environment and arguments passed to the hook: unverified (I did not read `src/service.rs` hook code).
- **Gap:** the IPC has no documented stable API or version. The IPC is a same-user local socket. Whether events fan out to every connected client, and whether a late joiner gets full state, not verified in detail (`listen.rs` broadcast path not read).
- **Practical answer for Lan Mic:** either subscribe to the IPC socket and watch `State.active`, or use `enter_hook`/`leave_hook` to write a file or call a local endpoint. The hook route needs no changes to lan-mouse.

## 8. Known limitations and open issues

- **Clipboard:** not implemented. Roadmap item unchecked (`README.md:442`).
  - #105 "[Feature Request] Clipboard" (open, 37 comments, maintainer `feschber` has replied).
  - #459 "No clipboard sharing support" (open, 2026-06-15).
  - #508 "Native bidirectional clipboard synchronization" (open, 2026-09-27). A contributor describes a working Windows-Linux prototype: separate TCP+TLS channel beside the DTLS/UDP input path, using ashpd/wl-clipboard. Asks for design feedback before a PR. Note: this is an issue, not a merged PR.
  - #477 (clipboard and background install, open). #249 (file transfer / drag and drop, open). #359 (copy/paste files, closed).
- **Multi-monitor:** #566 "Release the cursor at a position mapped from where it left the remote (multi-monitor)" (open, 2026-11-30, Hyprland). #512 "Cursor stuck on the other machine after changing monitors on KDE" (open, 2026-11-30). #267 "Sway: output rotation causes cursor stuck on remote" (open, 2025-02).
- **macOS:** #464 focus/raise on macOS 27 (open, 2026-10-26). #257 capture backend unavailable (open). #529 emulated cursor at configured edge never returns Leave (open, 2026-10-10). #397 cursor randomly stuck after switching screens (open, 2026-09-19). #497 missing `libsharpyuv.0.dylib` in bundle (open). #36 macOS tracking issue (open).
- **Hyprland:** #506 "Hyprland / xdg-desktop-portal-hyprland crashes after using Lan Mouse" (open, 2026-11-07). #554 panic on `wayland protocol violation` from `inhibit_shortcuts` during fast enter/leave with layer-shell in 0.11.0 (open, 2026-11-12). #472 libei backend recreates portal session on each device change, leaking fds (open, 2026-11-14). #478 crashes since 0.56 (open). #355 Windows to Arch (Hyprland) no scroll (open). #518 Windows keyboard and Fcitx5 composition on wlroots (closed).
- **Windows:** #504 duplicated or repeated keyboard input from a Windows client (open, 2026-09-25).
- **Sway/wlroots:** `README.md:47-48` says modifier keys do not work with a non-layer-shell sender unless the receiver has libei. Wayfire needs `shortcuts-inhibit` (`README.md:49`).
- **Latency measurement and bandwidth visualization:** roadmap items unchecked (`README.md:440-441`). Latency-specific open issues: my search returned none (search tool did not produce results; unverified).
- **Recent fixes (for trend):** #530 (wlroots timestamps), #513 and #498 (scroll direction across macOS/Windows/natural scrolling), #491 (share one virtual keyboard), #480 (libei restart only under GNOME), #460 (macOS modifier injection, VMs), #445 (macOS F13-F15 mapping).

## 9. Fork and extend

- **Size:** about 15k Rust lines, of which about 4k is the GTK frontend. The core (`src/`, `input-*`, `lan-mouse-proto`, `lan-mouse-ipc`) is about 11k. `AGENTS.md` gives clear rules for adding backends (feature in root `Cargo.toml`, gated module, log backend selection).
- **Code quality signals:** `AGENTS.md` sets test and lint commands (`cargo test --workspace`, `cargo clippy`). Tests exist (`src/capture_test.rs`, `src/emulation_test.rs`). Dependency updates for RustSec advisories are merged (#511, 2026-10-25). Code is dense, with some long files (`layer_shell.rs`, `macos.rs`). Not reviewed in full.
- **Maintainer openness:** 201 merged PRs. Many merged PRs come from external contributors in the last 3 months: #513, #498, #530, #509, #491, #485, #480, #475, #460, #448, #445, #407. The maintainer `feschber` merges own PRs too (#505). He replies on issues (#105). Time-to-merge stats: unverified.
- **Forking cost:** GPL-3 requires the fork to be GPL-3 if distributed. Lan Desk's license needs checking against that.

## Unverified list

- Exact byte order and framing of each `ProtoEvent` encoding (`lan-mouse-proto/src/lib.rs` 140-309 not read in full).
- Ping send interval and exact retry logic for `Enter` (only partly read in `src/connect.rs`, `src/capture.rs`).
- Whether IPC events fan out to all connected clients and what a new client receives (`lan-mouse-ipc/src/listen.rs` broadcast path).
- Enter/leave hook argument and environment conventions (`src/service.rs`).
- Keyboard layout handling on receiving end (no code path read).
- Latency issues on GitHub (search returned no results).
- Hyprland-specific issue root causes (only titles and dates read).
- Web docs (lan-mouse.org or docs site) not fetched; facts above come from repo and `gh`.
- Time-to-merge and maintainer response times.
- Current status of Input Monitoring permission on macOS 13+ (only the code comment read).
