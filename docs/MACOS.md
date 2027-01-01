# Mac menu bar app

`macos/` holds Seam.app: a SwiftUI menu bar app (`MenuBarExtra`) with a
settings window. It bundles the `seam` daemon, runs it as a child process, and
talks to it only through the control API (docs/CONTROL.md).

## Build

```
macos/build.sh
```

This runs `cargo build --release`, `swift build -c release`, assembles
`macos/build/Seam.app` (the daemon is `Contents/Helpers/seam`), and signs
the helper and then the app with hardened runtime and the audio-input
entitlement. Nothing is installed or launched.

- `SIGN_IDENTITY="-"` signs ad hoc (no certificate).
  `SIGN_IDENTITY="Developer ID Application: Name (TEAMID)"` picks an identity.
  Without it the script uses the first Developer ID Application identity in
  the keychain, or signs ad hoc when there is none.
- `SKIP_CARGO=1` reuses `target/release/seam`.
- Re-signing changes the code signature, and macOS may then reset the
  Accessibility and Microphone grants for Seam. Grant them again if the
  Permissions tab shows "Not granted" after a rebuild.
- `spctl -a` rejects the result until it is notarized.

Layout: `Sources/SeamKit` (control client, models, daemon supervisor; has
unit tests, `swift test`), `Sources/Seam` (the app), `Resources/` (Info.plist,
entitlements), `make-icon.swift` (placeholder icon).

## Behaviour

- On a fresh install (no `config.toml` in the config dir) the app runs the
  bundled `seam init` once before the first `seam run`, so the daemon starts
  with a new identity and no peers.
- The app starts `seam run` on launch, restarts it with backoff (1 s up to
  30 s, reset after 20 s of uptime) and stops it on quit or SIGTERM. Because
  the daemon is the app's child, macOS attributes Accessibility and Microphone
  to Seam.app. The daemon runs with `--exit-with-parent`, so if the app is
  killed or crashes the daemon notices within about a second and shuts down.
- Only one Seam runs: a second launch activates the first and exits.
- "Share keyboard and mouse" (General) runs the daemon with or without
  `--no-input`. Changing it restarts the daemon.
- Daemon output goes to `~/Library/Logs/Seam/daemon.log`, or
  `$SEAM_CONFIG_DIR/daemon.log` when that is set. The About tab shows its tail.
- Start at login uses `SMAppService.mainApp`. It is off until the user
  turns it on. `SMAppService` registers the copy that is running, so do it
  from the installed copy (for example in /Applications), not from `build/`.
- Settings is organized into seven tabs: **General** (login item and input
  sharing), **Peers** (pairing, per-peer 4-edge picker, edit/remove),
  **Displays** (interactive 2D arrangement canvas and crossing segments),
  **Features** (clipboard, speakers, microphone toggles), **Audio** (manual
  versus automatic modes and call guard), **Permissions** (Accessibility and
  Microphone status), and **About** (daemon state, fingerprint, and log tail).
- Pairing: the Peers tab "Pair a Machine" sheet dials a machine (address,
  optional name, left/right/top/bottom edge) or opens an accept window. It shows the
  6-digit code, the other machine's name and key, the name it will be saved as
  and a warning when it replaces a peer, then Codes Match or Decline. It is
  driven only by `pair` events and the pair commands. The app has one control
  connection, which owns the pairing, so a daemon restart or lost connection
  ends it and the sheet says "Pairing cancelled: lost connection to the
  daemon". A pairing started elsewhere (`seam pair`) is shown too. Each peer
  row has a live 4-edge picker (`peer_update`) — or a button jumping to the
  Displays tab when custom seams are configured — plus Edit and Remove
  (`peer_remove`).
- Displays: Settings has a Displays tab with an interactive 2D arrangement
  canvas showing this Mac's online displays and paired machines to scale. Drag
  a peer tile to snap it to any outer edge of any Mac display, drag the segment
  handles on the highlighted seam bar (or use presets/sliders) to choose an
  exact crossing portion along that edge, and pick the destination machine,
  remote monitor, and return edge. Changes save through `set_seams` and apply
  live with no daemon restart. Disconnected monitors keep their saved rules and
  resume automatically when reconnected.
- Restart Daemon (shown in Peers when a notice requests one) restarts the
  daemon even when its arguments did not change.
- Quit (menu or SIGTERM) stops the daemon and closes any open sheet before
  terminating, with a 2 s exit fallback, so an open sheet cannot hang it.
- Daemon isolation: `DaemonSupervisor` passes only an allowlisted environment
  (`PATH`, `HOME`, `USER`, `LOGNAME`, `TMPDIR`, `LANG`, `LC_ALL`, `RUST_LOG`,
  `RUST_BACKTRACE`, `SEAM_CONFIG_DIR`, plus `NO_COLOR=1`) to the child daemon,
  and creates/tightens `daemon.log` (and rotated `.1`) to mode `0600`.

## Audio

- Settings has an Audio tab. Speakers ("Play <peer> audio on this Mac") and
  the microphone ("Use this Mac's mic on <peer>") each have the feature switch
  and a mode: Manual or "Automatic: follows the keyboard and mouse". A note
  says the macOS mic indicator stays on while the mic is on in Manual mode.
- "Hold while a call is active" keeps the current routing in Automatic mode
  while a call runs on either machine. Below it, the live call state of this
  Mac and the peer (app names) and, while held, the Held line.
- The menu keeps the Speakers and Mic switches (they flip the feature) and
  shows "Held: call in <App> on <machine>" while the daemon reports `held`.
- Everything comes from `status.audio`, the `audio` event and `set_audio`
  (docs/CONTROL.md). A daemon without `audio` in its status leaves the tab
  with a short note and no controls.

## Clipboard history

- The menu has a Clipboard History submenu: the 20 newest items (an icon for
  text or image, a one-line preview, the machine it came from and how long
  ago). Clicking one puts it on this Mac's clipboard through `clip_copy`, so it
  also syncs to the peer as usual. Search History... and Clear History are at
  the bottom.
- Control+Option+V, from any app, opens the picker: a small floating panel
  with a search field over every item. Type to filter (words match the
  preview and the machine name, "image" matches images), Up and Down move,
  Return or a click copies the item and closes the panel, Escape or clicking
  elsewhere closes it. The app that was in front gets focus back, so Command+V
  pastes the item. The hotkey goes through Carbon `RegisterEventHotKey`, which
  needs no extra permission; if another app already holds the combination,
  the menu item still opens the picker.
- The list comes from the daemon (`clip_history` at connect, then
  `clip_history` events). The app stores nothing itself; the daemon keeps the
  history in memory only.

## First-run setup

"Set Up Seam" is a window with six steps: Welcome, Accessibility,
Microphone, Pair, Edge, Done. The step rules live in `SetupFlow`
(`Sources/SeamKit/Setup.swift`, unit tested with fake permissions and a fake
daemon); `SetupView` draws them.

- It opens by itself at launch when the daemon's first status has no peers
  and the config dir has no `onboarded` marker. Finishing or closing the
  window writes the marker (mode 0600), so it opens by itself only once per
  config dir. The menu bar item "Set Up Seam..." opens it any time.
- Accessibility: why Seam needs it, a button that opens Privacy & Security,
  Accessibility, and a status that `AXIsProcessTrusted` polls once a second.
  Continue needs the grant; Skip goes on without it.
- Microphone: a switch for sharing the microphone, off by default. Only when
  it is on does the step show the status and the "Allow Microphone Access"
  button, the only thing that can raise the macOS prompt; Continue then needs
  the grant and turns the `mic` feature on. Leaving it off never prompts and
  leaves the feature alone.
- Pair: the Pair a Machine content (same `PairController`): dial another Mac or Linux
  machine or listen for the other Mac, compare the code, confirm. A pairing in
  this window is not also shown as a Peers tab sheet. A machine paired
  earlier counts too, so a re-run can go straight on to the edge.
- Edge: left, right, top, or bottom of the Mac, saved with `peer_update` and
  applied live without restarting the daemon. A note points to **Settings >
  Displays** for per-monitor edges and crossing segments.
- Done: what was granted, paired and set, and how to get back here.

## Concurrent peers

Mac peers reply to the version 3 greeting with `MacScreen` instead of
`Screen`. The dialer then sends its own layout and input availability.
Both directions use the same connection. The lower fingerprint's dial wins
if both connect. Input ownership is exclusive, including while awaiting an
acknowledgement. Simultaneous crossings are refused until both return local.

The first dialable peer without incoming control permission in seam order
(then peer order) is reserved for Linux audio. Keep that Linux seam first
in a mixed setup. Losing that connection stops routing until it reconnects.
A Mac link never starts audio. Only the audio link's own focus activates
automatic routing.

## Test environment

- `SEAM_CONFIG_DIR` is passed to the daemon and used to find `control.sock`
  (keep it short: socket paths are limited to 103 bytes).
- `SEAM_APP_NO_INPUT=1` forces `--no-input` whatever the setting says.
- `SEAM_APP_OPEN_SETTINGS=1` opens the settings window at launch.
- `SEAM_APP_SETTINGS_TAB=displays` selects a tab at launch (`general`, `peers`,
  `displays`, `features`, `audio`, `permissions`, `about`).
- `SEAM_APP_APPEARANCE=dark` (or `light`) forces the app's Aqua appearance for
  isolated light/dark UI checks without changing the system theme.
- `SEAM_APP_PAIR_ADDR` and `SEAM_APP_PAIR_NAME` prefill the pairing form.
- `SEAM_APP_OPEN_SETUP=1` opens Set Up Seam at launch whatever the marker
  and peers say.
- `SEAM_APP_NO_DAEMON=1` starts no daemon; the app talks to one already
  running with the same `SEAM_CONFIG_DIR`. The app passes only allowlisted
  variables to its own daemon, so this is how to try the clipboard history
  against a hand-run `SEAM_PASTEBOARD=<name> seam run --no-input` that never
  touches the real clipboard.
- `SEAM_APP_DENY_ACCESSIBILITY=1` makes Set Up Seam report Accessibility as
  not granted, to see that state on a Mac where Seam already has it.

The Mac daemon listens even without a dial address, so a
fresh test config dir works. Write its `config.toml` before the first launch
to keep the clipboard and speakers off; the app then skips `seam init` and
the daemon creates the identity:

```
mkdir -m 700 /tmp/seam-setup-mac
printf 'name = "mac-test"\nlisten = "0.0.0.0:7482"\npeers = []\n\n[features]\nclipboard = false\nspeakers = false\nmic = false\n' > /tmp/seam-setup-mac/config.toml
SEAM_APP_NO_INPUT=1 SEAM_CONFIG_DIR=/tmp/seam-setup-mac macos/build/Seam.app/Contents/MacOS/Seam
```

To test with a peer that is not really there (an unreachable address is fine,
the peer just shows offline):

```
export SEAM_CONFIG_DIR=/tmp/seam-app-test
seam init --name app-test
seam peer-add --name p --fingerprint $(printf 'ab%.0s' {1..32}) --addr 127.0.0.1:7499 --edge right
SEAM_APP_NO_INPUT=1 macos/build/Seam.app/Contents/MacOS/Seam
```
