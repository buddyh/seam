# Changelog

All notable changes to seam are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version may
change the wire protocol or the config format.

## [Unreleased]

- Linux now flushes the last few milliseconds of microphone audio when
  the Mac stops sending. They could be held until the next crossing.
- Updated the Mac app icon to show the pointer crossing between displays.
- Mac setup shows the current microphone setting and applies an explicit
  change when you go back. It describes both routing modes and shows how
  to enable the microphone on Linux.
- Setup checks that the selected screen crossing is usable. Skipped pairing,
  secure input, disconnected displays and a missing address each have a
  recovery step. Setup remembers the paired identity when you defer the
  edge and explains which machine has connection priority.
- Added Linux installation guidance, the About Seam menu item and links to
  the release downloads.

## [0.1.0] - 2026-12-09

The first public release. A Mac shares its keyboard, mouse, clipboard and
microphone with a Linux machine running Hyprland, and plays that machine's
audio.

### Input

- Mac to Hyprland keyboard and mouse. The Mac captures with a CGEventTap; the
  Linux side replays through the Wayland virtual-pointer and virtual-keyboard
  protocols, with no root, uinput or portal.
- Pointer motion goes as absolute positions in unreliable QUIC datagrams, so a
  lost packet never causes drift. Keys, buttons and focus changes go on a
  reliable stream.
- Media keys (volume, mute, play/pause, next/previous) are forwarded while
  focus is on Linux.
- Locking, sleeping or switching user on the Mac gives focus back to it and
  stops the edge from crossing until the Mac is back.
- The Linux side follows Hyprland monitor changes without a restart.
- Seams on any edge. A peer `edge` can be `left`, `right`, `top` or `bottom`,
  and `[[seams]]` rules route a span of one Mac display edge (for example the
  middle of the bottom edge) to a chosen Linux monitor and return edge.
  Changes apply live, without restarting the daemon.
- Monitor layout sync: the Linux side sends its monitor geometry on connect
  and after Hyprland hotplug events, and the Mac follows its own displays
  live.
- While an app holds macOS Secure Event Input, focus returns to the Mac and
  the edge does not cross. The app menu says which app holds it.

### Stuck-input safety

- Three escape hatches: Control+Option+Escape on the Mac (it works while
  focus is on Linux, and Seam.app shows it next to "Take Input Back"), both
  Shift keys then Escape while on Linux, and `seam release` on Linux (with a
  Hyprland bind added by the installer).
- The receiver releases every key and button when focus leaves, when the Mac
  goes quiet for 1 s, when the connection drops, and on SIGTERM or SIGINT.
- A receiver killed with SIGKILL leaves a held-key file; the next start
  releases those keys.
- A watchdog on the Mac gives input back if the capture loop stalls.

### Clipboard

- Text and PNG images both ways. macOS TIFF is converted to PNG.
- Password-manager items (`org.nspasteboard` markers,
  `x-kde-passwordManagerHint`) are never sent, including a marker set just
  after the text.
- Size caps: 1 MiB of text, 32 MiB per image by default
  (`SEAM_CLIPBOARD_MAX_IMAGE_MIB`).
- Clipboard history: the daemon keeps the last 50 items from both machines
  (text and PNG, with source machine and time) in memory, capped at 64 MiB.
  `[clipboard] history` sets the size; 0 turns it off. Password-manager items
  are never stored. `seam clip list|get|copy|clear` works on both machines.

### Audio

- Speakers: the Linux machine's audio plays on the Mac's current output, with
  a jitter buffer and clock-drift correction. On by default.
- Mic: the Mac microphone feeds a virtual "Seam mic" source on Linux while
  focus is there. Off by default.
- Both restore the previous default device on disconnect, on exit and after a
  crash.
- Audio modes in `[audio]`: `speakers_mode` (`manual` by default, so the
  Linux box's audio never starts playing on the Mac by itself) and `mic_mode`
  (`auto` by default: the mic follows the keyboard and mouse).
- Call guard: with `[audio] call_guard` on (the default), auto modes never
  switch speakers or the mic during a call on either machine. `seam status`
  shows when it holds a channel.

### Pairing and security

- QUIC with mutual TLS 1.3. Each machine has its own certificate, and peers
  trust each other only by pinned SHA-256 fingerprint.
- `seam pair`: pairing with a 6-digit code compared on both screens
  (commit-reveal), with no restart and no fingerprints to copy.
- A security sweep: QUIC Retry address validation, private config directory
  and files, control socket peer checks, and randomized input tests for every
  decoder. See `docs/SECURITY.md`.

### Tools

- Seam.app: a menu bar app that bundles and supervises the daemon, with
  settings, pairing screens and a first-run "Set Up Seam" window.
- Seam.app Displays tab: a to-scale canvas of both machines' monitors, with
  edge snapping, draggable crossing-segment handles, and target monitor and
  return-edge pickers.
- Seam.app clipboard history: a menu bar submenu and a searchable picker on
  Control+Option+V.
- `contrib/install-linux.sh`: builds and installs the daemon and a systemd
  user unit, creates the identity and adds the Hyprland release bind.
- A local control API (`seam status`, `seam ctl`) over a Unix socket, with
  clipboard history, audio and seam commands and live events.
- Feature toggles in `config.toml` that apply live, `seam run --no-input`,
  and `SEAM_CONFIG_DIR` for separate test instances.
- Install paths: a Homebrew cask, a one-command Linux installer that checks
  `SHA256SUMS`, an AUR `seam-bin` PKGBUILD, and `cargo install --git`.
- Source under GPL-3.0-or-later, CI on Linux and macOS, and release builds
  for Linux x86_64 and a Developer ID signed, notarized Seam.app.

[Unreleased]: https://github.com/buddyh/seam/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/buddyh/seam/releases/tag/v0.1.0
