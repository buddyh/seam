# seam

Share a keyboard, mouse and clipboard across Macs and Hyprland Linux.
Mac-to-Mac control requires the current source build on both Macs.

Push the pointer past the edge of the Mac's screen and it continues on the
other machine. Copy on one side, paste on the other. The Linux machine's sound
plays on the Mac's speakers, and the Mac's microphone can follow you across.
seam is one Rust daemon per machine, plus a menu bar app for the Mac. It is
written from scratch and licensed under GPL-3.0-or-later.

**[Get Seam for Mac and Linux](https://github.com/buddyh/seam/releases/latest)**
· [Install on Linux](#linux) · [Install on Mac](#mac) · [Pair](#pair)

The builds are for Apple silicon on macOS 14+ and x86_64 Linux with
Hyprland. **Control + Option + Esc** brings your keyboard and mouse back to
the Mac. The microphone starts off. Clipboard and speaker sharing start on.

<p align="center">
  <img alt="Seam Settings Displays tab showing visual monitor arrangement and a partial bottom-edge crossing segment" src=".github/assets/displays-light.png" width="760">
</p>

<details>
<summary>More screenshots (Audio &amp; Call Guard, Peers)</summary>
<br>
<table>
  <tr>
    <td width="50%" align="center">
      <img alt="Seam Settings Audio tab with automatic speakers, microphone routing, and active Call Guard hold banner" src=".github/assets/audio-light.png" width="380">
      <br><sub>Audio routing and Call Guard</sub>
    </td>
    <td width="50%" align="center">
      <img alt="Seam Settings Peers tab showing connected and offline paired Linux machines" src=".github/assets/peers-light.png" width="380">
      <br><sub>Paired peers and connection status</sub>
    </td>
  </tr>
</table>
</details>

## What it does

- **Keyboard and mouse across machines.** The Mac captures input with a
  CGEventTap across any outer edge (`left`, `right`, `top`, or `bottom`). The
  receiving Mac posts tagged Quartz events. Linux replays it through Hyprland's Wayland virtual-pointer and
  virtual-keyboard protocols: no root, no uinput, no portal. Media keys
  (volume, play/pause, next/previous) follow focus.
- **Per-monitor edge segments (`[[seams]]`).** Route specific segments of any
  Mac display's edge to a chosen remote monitor and return edge, or snap a peer
  to an entire side. Both `edge` and `[[seams]]` apply live without restarting
  the daemon, and monitor hotplug updates the layout automatically.
- **Clipboard, both ways.** Text and PNG images (macOS TIFF is converted).
  Items marked by password managers are never sent.
- **Clipboard history.** The last 50 items from both machines, in memory
  only. The menu bar app lists them, Control+Option+V opens a searchable
  picker, and choosing one puts it back on the clipboard. `seam clip` does the
  same from a terminal on either machine.
- **Speakers.** The Linux machine's audio plays on the Mac's current output,
  through a jitter buffer with clock-drift correction.
- **Microphone (opt-in) and call guard.** The Mac microphone becomes a
  "Seam mic" input on Linux while you work there (or continuously in `manual`
  mode). Call guard keeps automatic speakers and microphone routing steady
  while a call is active on either machine.
- **Pairing with a code.** `seam pair` or the app shows a 6-digit code on
  both screens. Confirm it on both, and each side pins the other's key.
- **Stuck-input safety.** Three escape hatches, and the receiver releases
  every held key when focus leaves, the Mac goes quiet for 1 s, the link
  drops or the daemon stops. See [Escape hatches](#escape-hatches).
- **Seam.app.** A menu bar app that runs the daemon, with a first-run setup
  window, pairing screens, audio and feature controls, and a visual
  **Displays** tab in Settings to arrange monitors and crossing segments live.

## Why another one

[LAN Mouse](https://github.com/feschber/lan-mouse) and the Synergy family
([Deskflow](https://github.com/deskflow/deskflow), Barrier, Input Leap) share
a keyboard and mouse well on many systems. Seam focuses on Macs and Hyprland:

- **Native Hyprland input.** It uses the wlroots virtual-pointer and the
  virtual-keyboard protocols that Hyprland ships, with a keymap built from
  Hyprland's configured keyboard layout. Deskflow's Wayland client needs a desktop portal that Hyprland does
  not provide.
- **One authenticated connection per peer.** Each link uses QUIC
  with mutual TLS 1.3. Each machine has its own certificate, and peers trust
  each other only by pinned SHA-256 fingerprint. Pointer motion goes as
  absolute positions in datagrams, so a lost packet never causes drift; keys
  and buttons use a reliable stream, so a key-up is never lost.
- **Stuck keys are treated as a bug class.** Each failure (a killed daemon, a
  dropped network, a crashed receiver) has a defined recovery, tested with
  scripts on real machines. Results are in
  [docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md).
- **More than input.** Clipboard with images, the Linux machine's audio on the
  Mac and the Mac's mic on Linux, in the same connection. As of late 2026 LAN
  Mouse has no clipboard sharing (an open feature request).

`docs/research/` has the notes on the other tools.

## Status

Version 0.1.0, early. It has been built and tested on one Mac and one
Hyprland machine. [docs/TESTING.md](docs/TESTING.md) lists what has been
verified on real machines and what is still pending.

Limitations:

- **Linux receives input only.** Either Mac can control the other. Audio
  sharing is between a Mac and one configured Linux destination. Media keys
  stay local when controlling a Mac.
- **Hyprland only** on the Linux side. seam reads the monitor layout with
  `hyprctl`. Other wlroots compositors are untested.
- **Speakers** send raw PCM, about 1.6 Mbit/s. That is fine on a LAN or a
  fast Tailscale link, not on a slow one. End-to-end delay was about 50 ms in
  testing. A long no-glitch run is still pending. Speakers are on by default:
  while connected, all the Linux machine's playback goes to the Mac. Set
  `speakers = false` to keep it local. `[audio] speakers_mode` is `manual` by
  default: the switch alone decides, so music on the Mac is never interrupted
  by a mouse crossing. Set `auto` to play only while you work on the Linux
  machine (after 300 ms there, until 2 s after you leave).
- **Mic** is off by default. Clock drift is corrected by dropping a 10 ms
  frame about once a minute, which can click. It is raw PCM (about
  770 kbit/s) with no loss recovery beyond silence. The "Seam mic" source
  stays loaded on Linux after seam exits. Do not turn it on while another
  tool (such as Lan Mic) routes the same machine's mic. `[audio] mic_mode` is
  `auto` by default: the mic follows focus. With `manual`, the mic switch
  alone decides and the Mac mic stays on (and its indicator lit) until you
  turn it off. Change either with `seam ctl '{"cmd":"set_audio","mic_mode":"manual"}'`.
- Brightness keys stay on the Mac. While an app holds Secure Event Input
  (password fields), focus returns to the Mac and the edge does not cross.
- Both machines should run the same seam version. The wire protocol may
  change before 1.0.

## Install

### Linux

Needs Hyprland, `wl-clipboard`, and `pactl`, `pacat` and `parec` (the
PulseAudio client tools; PipeWire with `pipewire-pulse` works). seam runs
without the audio tools or `wl-clipboard`; those features stay off.

From the latest x86_64 release (verifies `SHA256SUMS` before installing;
built on Ubuntu 24.04, so it needs glibc 2.39 or newer):

```sh
curl -fsSL https://raw.githubusercontent.com/buddyh/seam/main/contrib/install-release.sh | bash
```

Or download and inspect a release tarball manually:

```sh
tar -xzf seam-v0.1.0-x86_64-linux.tar.gz
cd seam-v0.1.0-x86_64-linux
contrib/install-linux.sh --skip-build
```

On Arch / Omarchy, a `PKGBUILD` template for `seam-bin` lives in
[contrib/aur/PKGBUILD](contrib/aur/PKGBUILD).

From source (any architecture; needs Rust and the xkbcommon development files):

```sh
git clone https://github.com/buddyh/seam
cd seam
contrib/install-linux.sh
```

Or install only the `seam` binary with Cargo (without the systemd unit or
Hyprland release bind):

```sh
cargo install --git https://github.com/buddyh/seam --locked
```

The install script puts `seam` in `~/.local/bin/seam`, installs and starts a
systemd user unit (`contrib/seam.service`), creates this machine's identity,
and adds a Hyprland bind for `seam release`. It never runs sudo, and running it
again upgrades in place. `--dry-run` shows what it would do. It ends by
printing the firewall rule, for example `sudo ufw allow 7461:7462/udp` (7461 is
the seam port, 7462 the pairing port). Over Tailscale no LAN rule is needed if
your firewall already allows `tailscale0`.

Every path can be overridden (`PREFIX`, `SEAM_CONFIG_DIR`, `UNIT_NAME`,
`HYPR_CONFIG_DIR` and more); see the top of `contrib/install-linux.sh`.

### Mac

Needs macOS 14 or newer (Apple silicon).

With Homebrew (installs `Seam.app` to `/Applications` and links the `seam` CLI
onto `$PATH`, using the `buddyh/homebrew-tap` cask in
[contrib/homebrew/seam.rb](contrib/homebrew/seam.rb)):

```sh
brew install --cask buddyh/tap/seam
```

For a direct download, choose the Developer ID signed and notarized
[Seam-v0.1.0-macos-arm64.zip](https://github.com/buddyh/seam/releases/download/v0.1.0/Seam-v0.1.0-macos-arm64.zip).
Unzip it, move `Seam.app` to `/Applications` and open it there. The separate
`-unsigned.zip` is an automated test build. If you downloaded it by mistake,
get the signed ZIP above.

From source (needs Rust and Xcode or the Command Line Tools):

```sh
macos/build.sh                 # signs with your Developer ID if you have one,
                               # otherwise ad hoc
cp -R macos/build/Seam.app /Applications/
```

On first launch, **Set Up Seam** walks through Accessibility (required to
capture input), the microphone (only if you want to share it), pairing, and
which side of the Mac the Linux screen sits on. Open it again any time from
the menu bar. Each new ad-hoc build has a new signature, so macOS may ask for
Accessibility again after an update.

Stop LAN Mouse (or any other tool that grabs the screen edge) first.

For updates, quit Seam from its menu bar, then replace the app with the
new signed copy or run `brew upgrade --cask buddyh/tap/seam` if you used
Homebrew. Update the Linux side to the same version by rerunning its
installer. It keeps the pairing. Check Accessibility again after an update
if keyboard and mouse sharing stay off.

The app includes the `seam` CLI at `/Applications/Seam.app/Contents/Helpers/seam`.
To run without the app, build it with `cargo build --release` and run
`seam run` from a terminal that has the Accessibility permission.

## Pair

### Two Macs

1. Install the same current build on each Mac and grant Seam Accessibility.
   In **Pair a Machine**, choose **Listen** on one and **Connect** on the
   other. Enter the listening Mac's address. Confirm matching six-digit codes.
   Skip pairing if the Macs are already paired.
2. On each Mac, open **Settings → Peers → Edit** for the other Mac. Turn on
   **Allow control of this Mac** only for a machine you trust. A single dial
   address is enough for both directions. The listening side can leave it blank.
3. Choose complementary screen edges. For a laptop on the right, select
   **Right** on the desktop and **Left** on the laptop. Use **Displays**
   for specific monitors or edge segments. Give each peer a distinct route.

Cross back to return or press **Control + Option + Esc**. Using the receiving
Mac's own input also ends remote control. Concurrent peers stay connected.
Local copies go to all connected peers with clipboard sharing enabled.
A copy received from one peer stays on this Mac and is never relayed.

### Mac and Linux

Both daemons must be running. On Linux, open a pairing window (120 s):

```sh
seam pair --accept
```

If your shell can’t find `seam` after the default Linux install, use
`~/.local/bin/seam pair --accept`.

On the Mac, in Seam.app use **Pair a Machine** (in Set Up Seam or the Peers
tab) and enter the Linux machine's address, or from a terminal:

```sh
seam pair <linux address> --name linux-box --edge right
```

Both screens show the same 6-digit code. Confirm only if they match. Each side
then pins the other's key, with no restart. `--edge` says which side of the
Mac the Linux screen is on (`left`, `right`, `top`, or `bottom`).

Or pair by hand with fingerprints (`seam fingerprint` prints this machine's):

```sh
# on the Mac
seam peer-add --name linux-box --fingerprint <linux fp> --addr <linux ip>:7461 --edge right
# on Linux
seam peer-add --name mac --fingerprint <mac fp>
```

## Use

Move the pointer past the configured edge of the Mac's screen. Input goes to
Linux until you move back across the matching edge of the Linux screen, or
use an escape hatch.

- `seam status` shows the peers, whether they are connected, the round-trip
  time and where focus is.
- `seam doctor` checks the identity, the config and (on the Mac) the
  Accessibility permission.
- `seam send-test`, on the Mac, draws a circle with the Linux pointer without
  capturing anything. It replaces a running `seam run` session for 2 s; the
  daemon reconnects on its own.
- `seam clip list` shows the clipboard history; `seam clip copy <id>` puts an
  item back on the clipboard (it syncs like any copy); `seam clip clear`
  empties it.
- `seam run --no-input` runs the clipboard and audio without sharing the
  keyboard and mouse. The app's **Share keyboard and mouse** switch does the
  same.

Locking or sleeping the Mac gives focus back to it. Linux monitor changes
are picked up without a restart.

### Use the Mac microphone on Linux

Microphone sharing starts off on both computers. On the Mac, open **Settings →
Audio**, turn on the microphone and allow access. With Seam running, run this
once in a terminal on the Linux machine.

```sh
seam ctl '{"cmd":"set_feature","feature":"mic","enabled":true}'
```

Move the pointer to Linux and select **Seam mic** in the app that needs it.
In Automatic mode the microphone follows input focus. Call Guard can hold
the current route during a call. To withdraw permission on the Linux side,
run the same command with `false` in place of `true`.

## Escape hatches

If a key, a button or the cursor ever seems stuck, use any of these:

1. **On the Mac: Control+Option+Escape.** The Mac handles it locally and takes
   focus back. It works even if the network is down.
2. **On the Mac, while focus is on Linux: hold both Shift keys, then press
   Escape.** The receiver sees the combination, releases every key and button,
   and asks the Mac to take focus back. It needs a working connection.
3. **On Linux: `seam release`.** It signals the running receiver over a Unix
   socket in the config directory, so it needs no network. The installer binds
   it to Control+Alt+Escape in Hyprland, so it works from the Linux machine's
   own keyboard; `contrib/hyprland-release.md` has the bind line. On the Mac,
   `seam release` re-attaches the mouse to the cursor, as a rescue after a
   killed seam.

### What happens when something dies

Verified with scripted tests on a Mac and a Hyprland 0.56 machine. The
scripts are in `tests/manual/` and the results in
[docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md).

| Event | Result |
|---|---|
| Mac daemon killed (SIGKILL), or the Mac stops sending, while keys are held | The receiver releases all after 1 s of silence. Keys were released 1.0 s after the kill. |
| Network drop (simulated by freezing the sender) | Same 1 s release on the receiver. The Mac returns to local after 2 s without a heartbeat (read from the code; not run live). |
| Receiver stopped or restarted (SIGTERM, SIGINT, `systemctl stop`) | The receiver releases all keys and buttons and syncs with the compositor before it exits. |
| Receiver killed (SIGKILL, crash, OOM) | Hyprland does not release a dead client's keys. The receiver records held keys in `$XDG_RUNTIME_DIR/seam-held-*`, and the next start releases them. With `Restart=always` in the unit that is about 2 s. Until then the keys stay held, and `seam release` cannot help. |
| Mac daemon killed while the cursor is hidden | macOS shows the cursor again when the process exits. |
| Mac session loop stalls while focus is remote | A watchdog gives input back to the Mac after 1.5 s and tells the receiver. Covered by a unit test only. |

A killed Mac daemon also drops its event tap, so the Mac keyboard and mouse
work again at once.

## Configuration

Each machine keeps its identity and config in `~/.config/seam/` (on the Mac
too). The directory is mode 0700 and the files 0600; seam refuses a config
directory owned by another user. `key.der` is the machine's credential:
anyone who holds it is a paired peer.

`config.toml` on the Mac:

```toml
name = "mac"
listen = "0.0.0.0:7461"     # default; the pairing port is listen + 1

[features]                  # applied live, no restart
clipboard = true            # default true
speakers = true             # default true; the Linux machine's audio on the Mac
mic = false                 # default false; the Mac mic as "Seam mic" on Linux

[audio]                     # applied live; the Mac's values drive both channels
speakers_mode = "manual"    # manual: the speakers switch alone decides. auto: follows focus
mic_mode = "auto"           # auto: follows focus. manual: the mic switch alone decides
call_guard = true           # auto modes keep their routing while a call is active on either machine
call_apps = []              # extra app names/bundle ids that count as a call on recording alone (read at start)
call_ignore = []            # app names/bundle ids that never count as a call, beats built-ins (read at start)

[clipboard]
history = 50                # recent items kept in memory; 0 turns it off (read at start)

[[peers]]
name = "linux-box"
fingerprint = "<64 hex characters>"
addr = "192.0.2.10:7461"    # set on the Mac, which dials
edge = "right"              # left, right, top, or bottom of the Mac's screens

# Optional: per-monitor edge-segment routing. When a peer has one or more
# [[seams]] entries, they replace that peer's legacy `edge`.
# [[seams]]
# monitor = "main"          # display id from `seam status --json`, or "main"
# edge = "bottom"           # left, right, top, or bottom
# start = 0.25              # normalized segment along the edge (0.0..1.0)
# end = 0.75
# peer = "linux-box"
# peer_monitor = "HDMI-A-1" # optional; omit for the peer's whole layout
# peer_edge = "top"         # optional; defaults to the opposite of `edge`
```

On Linux, the `[[peers]]` entry for the Mac has only `name` and
`fingerprint`. A feature runs only when it is on at both ends. Both `edge`
and `[[seams]]` apply live without restarting the daemon (via Seam.app's
Settings > Displays tab or `seam ctl`). `call_apps` and `call_ignore` match
case-insensitive substrings of an app's display name or bundle/binary id and
are read at daemon start.

Environment variables:

| Variable | Where | Effect |
|---|---|---|
| `SEAM_CONFIG_DIR` | both | Use another config directory: a separate instance with its own identity, port and sockets. |
| `RUST_LOG` | both | Log filter, for example `RUST_LOG=debug`. |
| `SEAM_CLIPBOARD_MAX_IMAGE_MIB` | both | Largest image sent or accepted, 1 to 256 (default 32). |
| `SEAM_AUDIO_OUT` | Mac | Play the speakers channel on this output device (name substring) instead of the default. |
| `SEAM_MIC_DEVICE` | Mac | Record the mic from this device. |
| `SEAM_PASTEBOARD` | Mac | Use a private named pasteboard instead of the real clipboard (for tests). |
| `SEAM_CALL_FORCE_FILE` | both | Test switch: while this file exists, a call from an app named "test-call" is detected (the end still debounces 3 s). |
| `SEAM_MIC_NO_DEFAULT` | Linux | Never change the default input; audio still reaches `seam_mic`. |

More switches for tests are in [CONTRIBUTING.md](CONTRIBUTING.md) and
[docs/MACOS.md](docs/MACOS.md).

## Troubleshooting

- **Logs.** Linux: `journalctl --user -u seam -f`. Mac app:
  `~/Library/Logs/Seam/daemon.log`, also shown in the About tab.
- **Peers never connect.** Check `seam status` on both sides. The Linux
  firewall must allow UDP 7461 (and 7462 while pairing). Both sides must have
  pinned each other; `seam doctor` lists the peers and the fingerprint. The
  Mac's peer entry needs an `addr`.
- **The pointer does not cross.** The Mac needs the Accessibility permission
  (`seam doctor`, or the app's Permissions tab), and the peer needs an `edge`.
  Make sure LAN Mouse is not running.
- **Permissions show "Not granted" after an update.** A new signature can
  reset them. Turn Seam off and on again in System Settings > Privacy &
  Security > Accessibility.
- **A key stays held on Linux.** Use an [escape hatch](#escape-hatches). If
  the receiver was killed, `systemctl --user restart seam` releases what it
  held.
- **Clipboard does not sync.** Install `wl-clipboard` on Linux and check
  `features.clipboard` on both sides. Password-manager items and items over
  the size limit are skipped on purpose; the log says so.
- **No sound on the Mac.** `speakers` must be on at both ends, and Linux needs
  `pactl` and `parec`. The Linux log shows `speakers:` lines while it sends.
  `docs/SPEAKERS.md` explains the Mac's buffer statistics.

## Security

seam pairs machines by pinned keys and trusts a paired peer like a keyboard
plugged into the machine. See [SECURITY.md](SECURITY.md) for vulnerability
reporting and [docs/SECURITY.md](docs/SECURITY.md) for the threat model, what
a paired peer can and cannot do, and audit findings.

## Documentation

| Document | Contents |
|---|---|
| [docs/MACOS.md](docs/MACOS.md) | Seam.app: build, behaviour, first-run setup, test environment |
| [docs/CONTROL.md](docs/CONTROL.md) | The local control API and pairing protocol |
| [docs/CHANNELS.md](docs/CHANNELS.md) | Wire format, channels, the clipboard and mic channels |
| [docs/SPEAKERS.md](docs/SPEAKERS.md) | The speakers channel, jitter buffer and restore rules |
| [docs/LIFECYCLE.md](docs/LIFECYCLE.md) | Lock, sleep, monitor hotplug and media keys |
| [docs/SECURITY.md](docs/SECURITY.md) | Threat model, trust model, findings, reporting |
| [docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md) | Recorded stuck-input test results |
| [docs/TESTING.md](docs/TESTING.md) | Cross-machine test matrix |
| [docs/DESIGN.md](docs/DESIGN.md), [docs/research/](docs/research/) | Original design and research notes |
| [contrib/hyprland-release.md](contrib/hyprland-release.md) | The Hyprland bind for `seam release` |
| [CHANGELOG.md](CHANGELOG.md) | Release notes |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for the development setup, the checks
to run and how to test without touching a live install.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
