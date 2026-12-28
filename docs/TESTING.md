# Cross-machine test matrix

The end-to-end checks for a Mac (source) and a Hyprland Linux box (sink),
and where each one stands. Three kinds of evidence:

- **auto**: covered by `cargo test` / `swift test` on both platforms.
- **live, test instance**: run on two real machines over a LAN/Tailscale link
  with a separate `SEAM_CONFIG_DIR`, port and `--no-input` (or a test sink with
  input on and a key probe holding focus). No real keyboard capture.
- **live, by hand**: requires a person at the Mac with live input capture on
  (`seam run`, or Seam.app with input sharing enabled).

Reference test environment: a Hyprland Linux host installed with
`contrib/install-linux.sh` and an Apple silicon Mac running Seam.app built
from the same commit.

## Results

| Area | Check | Evidence | Status |
|---|---|---|---|
| Connect | Mac dials the Linux box, mutual TLS with pinned keys | live, test instance and live install (`seam status`: connected) | pass |
| Connect | Connect after the Linux service restarts | live install, verified across service restarts | pass |
| Connect | Reconnect while a Mac session is running | auto; live by hand pending | pending live |
| Pairing | `seam pair` from the CLI, both sides show one code, both pin | live, test instance (multiple codes) | pass |
| Pairing | Pair from the Mac app (Settings and Set Up Seam) | live, test instance + auto | pass |
| Pairing | Decline, cancel, timeout, Ctrl-C save nothing | live, test instance + auto | pass |
| Pairing | Man in the middle and code grinding | auto (including partial-nonce regression) | pass |
| Install | `contrib/install-linux.sh` fresh and re-run, Lua and classic Hypr config | live, temp overrides and standard install | pass |
| Release hatches | `seam release` on the Linux box | live install (`release requested` logged) | pass |
| Release hatches | Hyprland bind Ctrl+Alt+Escape -> `seam release` | live install: bind loaded (`hyprctl binds`, no config errors) | pass (bind present; key press by hand pending) |
| Release hatches | Linux service stop or network loss releases held keys | live, test instance (see [SAFETY-TESTS.md](SAFETY-TESTS.md)) | pass |
| Release hatches | Linux sink killed (SIGKILL): keys released on restart | live, test instance (see [SAFETY-TESTS.md](SAFETY-TESTS.md)) | pass |
| Release hatches | Both Shift keys then Esc, from the Mac keyboard | auto (combo logic); live by hand pending | pending |
| Release hatches | Ctrl+Option+Esc on the Mac | live by hand (`focus back on this Mac why="hotkey"` logged) + auto (forwarded-modifier fix) | pass |
| Release hatches | Mac watchdog returns input when the Mac side stalls | auto only | pending live |
| Input | Edge crossing, back and forth | live by hand (repeated daily crossings in both directions) | pass |
| Input | Four-edge crossing (`left`, `right`, `top`, `bottom`) and per-monitor `[[seams]]` segments | auto (layout/routing/overlap/snap tests in Rust and SeamKit); live by hand pending | pending live |
| Input | Keys, modifiers, key repeat | test sink + key probe with `send-test` (keys arrive, release on hold) | partial; by hand pending |
| Input | Scroll, buttons, drag | live by hand pending | pending |
| Input | Media keys (volume, play/pause) | auto + test sink (play/pause reaches Hyprland's media bind) | partial; Mac key press by hand pending |
| Displays UI | Settings > Displays canvas, edge snapping, segment drag, live `set_seams` | auto (SeamKit arrangement/snapping/control tests); live by hand pending | pending live |
| Lifecycle | Mac lock, sleep, fast user switch return focus | auto (notification paths) | pending live |
| Lifecycle | Secure Event Input returns focus and blocks the edge | auto (fake probe) | pending live |
| Lifecycle | Monitor hotplug (`stream::MONITORS` on Linux, `seam-displays` poll on macOS) | auto (layout framing, debounce, validation) | pending live |
| Clipboard | Text both ways, no echo, password items skipped | live, test instance with a private pasteboard + auto | pass |
| Clipboard | PNG both ways, TIFF converted, size cap | live, test instance (byte-identical multi-MB images) + auto | pass |
| Clipboard | Password marker set after the text | auto (fails without the settle) | pass |
| Clipboard history | In-memory ring buffer, `seam clip`, menu submenu, Control+Option+V picker | auto (Rust history/control + SeamKit tests); live by hand pending | pending live |
| Audio modes | `speakers_mode` (`manual`/`auto`) and `mic_mode` (`auto`/`manual`), live `set_audio` | auto (policy/control/SeamKit tests); live by hand pending | pending live |
| Call guard | Call detection (`CALL_STATE`), `call_guard` hold in `auto` mode, `call_apps`/`call_ignore` | auto (detector/wire/hold tests); live by hand pending | pending live |
| Speakers | Linux audio plays on the Mac's output | live, test instance (about 50 ms e2e) | partial: 10-minute no-glitch soak pending |
| Speakers | Default sink restored on disconnect, crash, second instance | auto (fake audio server) + live restore | pass |
| Mic | Mac mic appears as the Linux box's input | live, test instance with a test tone | pass |
| Mic | Automatic handoff, last samples and input restoration on return | Scripted Mac edge crossings with synthetic speech into an isolated Hyprland and PipeWire session. The Linux virtual mic delivered all 193,920 samples per pass and restored the previous input twice. | lab pass, physical mic pending |
| Mac app | Supervises the daemon, quit and kill stop it, log `0600`, env allowlist | live, test instance + auto | pass |
| Security | Random-input tests for every decoder, `cargo audit` | auto | pass |

## Manual verification checklist

For checks that require a person at the keyboard:

1. Start `seam run` on the Mac (or Seam.app with input sharing on).
2. Cross the edge into the Linux box and back several times in both directions.
   Test both a legacy 4-edge peer setting and a per-monitor `[[seams]]` rule
   adjusted live in **Settings > Displays** (verifying no daemon restart is
   needed).
3. Type with modifiers (Shift, Ctrl, Super, Alt combos used in Hyprland),
   hold a key for repeat, scroll, click and drag a window.
4. While on the Linux side: press Ctrl+Option+Esc on the Mac (focus returns);
   cross again, press both Shifts then Esc (focus returns); cross again, press
   Ctrl+Alt+Escape on the Linux box's own keyboard (input released).
5. Press volume up/down and play/pause on the Mac keyboard while on the Linux
   side; they should act on the Linux box.
6. Lock the Mac (Ctrl+Cmd+Q) while on the Linux side: focus returns and no key
   stays held on the Linux box.
7. Secure input: while on the Linux side, focus a password field on the Mac
   (or a terminal with Secure Keyboard Entry on) and cause it to hold secure
   input. Focus returns to the Mac within about 250 ms, the menu shows
   "Paused: <App> is using secure input", `seam status --json` shows
   `secure_input.active`, and a macOS notification appears (the first time it
   asks for notification permission). While it is on, pushing the mouse to the
   edge does not cross. When it ends, the edge works again.
8. Clipboard history: copy text and an image on both machines, open the picker
   with Control+Option+V (or `seam clip list`), pick an older item, and verify
   it syncs to both sides.
9. Audio modes and call guard: switch `speakers_mode` and `mic_mode` between
   `manual` and `auto` in **Settings > Audio**; start a call (or touch a
   `SEAM_CALL_FORCE_FILE` on a test instance) and verify `status.audio.held`
   holds automatic routing until the call ends.
10. Speakers soak: play audio on the Linux box for 10 minutes and listen for
    dropouts; check underrun counts in the Mac daemon log:
    `grep underruns ~/Library/Logs/Seam/daemon.log`.
