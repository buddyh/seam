# Lock, sleep, hotplug and media keys

## Mac away state

`macos::lifecycle` tracks five independent reasons the Mac is not in front of
its user: system sleep, display sleep, a locked screen, an inactive session
(fast user switch) and the screensaver. Any one of them:

- gives remote focus back, through the same `leave()` as the hotkey (the Linux box
  gets `Leave` and releases its keys), and
- stops the screen edge from crossing until every reason has ended.

Sources: NSWorkspace notifications (`WillSleep`, `ScreensDidSleep`,
`SessionDidResignActive` and their wake twins), the distributed notifications
`com.apple.screenIsLocked` / `screenIsUnlocked` and `com.apple.screensaver.*`,
and a 2 s poll of `CGSessionCopyCurrentDictionary` (locked and on-console
flags) so a lost "unlocked" notification cannot disable the edge for good.

Distributed notifications are delivered only to the main thread's run loop, so
`seam run` runs its tokio runtime on a worker thread and services the main run
loop (`macos::with_main_loop`).

The session loop reacts to every transition into away, even one that already
ended by the time it runs (a sleep and wake in between still hands focus back).

## Secure Event Input

While an app holds Secure Event Input (a password field, a terminal with
Secure Keyboard Entry, the lock screen), the event tap receives no keyboard
events. Keys meant for Linux would go to the Mac's focused field, and
Ctrl+Option+Esc would not work. So it is a sixth away reason, `SecureInput`,
and it acts like the others: remote focus goes back through `leave()` and the
edge does not cross until it ends. A crossing also re-checks it at the moment
of the hit, so the poll delay cannot let one through.

`secure_input::Monitor` reads a `Probe` (a trait; tests use a fake) and
reports changes: on, off, or a different holding app. The real probe calls
`IsSecureEventInputEnabled` and names the holder from the
`kCGSSessionSecureInputPID` key of the session dictionary, through
`NSRunningApplication`. The source polls every 250 ms while focus is remote
and every 1 s otherwise. The name can be missing; the notice then says "An
app".

The notice is a warning log line, `status.secure_input` (`{"active": bool,
"app": string|null, "blocked": bool}`, see CONTROL.md), a menu line in the Mac
app ("Paused: <App> is using secure input"), and a macOS notification from
Seam.app. The notification goes out once per holder per episode (an episode
ends when secure input does): when it starts while focus is on the peer, or on
the first edge hit it refuses (`blocked`). The app asks for notification
permission the first time it needs one; if that is denied, only the menu line
and the status field remain. The daemon never posts notifications itself (a
bare binary has no bundle for Notification Center), so CLI-only users get the
log line and `seam status`. The lock screen's own secure input is not
announced.

The crossing-time check and the poll share one monitor, so a refused hit
publishes the state at once and logs once, not once per hit. The reason logged
when focus returns is the one that actually started last (lock, sleep, secure
input, ...). An app that holds secure input all the
time (Secure Keyboard Entry left on in a terminal) keeps the edge off; turn
that setting off.

## Monitor hotplug

### Linux

The sink follows Hyprland's `.socket2.sock` for `monitoradded`,
`monitorremoved` (and the v2 forms) and `configreloaded`. After the burst
settles (400 ms) it re-reads `hyprctl -j monitors`; on a change it resizes the
virtual pointer extent (`Cmd::Resize`), sends every connected source a new
`Msg::Screen`, and opens a `stream::MONITORS` unidirectional stream (tag 2,
with a 3 s timeout) carrying the full `MonitorLayout` snapshot (connector IDs,
names, bounds, scale, primary flag). The same snapshot is sent on connect.
Without the socket it polls every 5 s.

### macOS

On the Mac source, a background thread (`seam-displays`) polls CoreGraphics
online displays every 2 s. When displays are attached, detached, or
rearranged, it updates the live routing table and publishes the updated
`status.displays` snapshot over the control API without restarting the daemon.
Saved `[[seams]]` rules for a disconnected monitor stay in config with status
`source_disconnected` and resume automatically when the monitor returns.

## Media keys

While focus is remote, a second raw event tap (CGEventType 14, NSSystemDefined,
subtype 8) swallows volume, mute, play/pause and next/previous and forwards
them as evdev 115/114/113/164/163/165. Auto-repeat downs are dropped (the
receiver repeats); an up is forwarded only for a down that was forwarded.
Brightness and keyboard-backlight keys stay on the Mac. Hyprland acts on the
forwarded keys through standard `XF86Audio*` bindings (for example, Omarchy's
default media key bindings).

## What was tested

Verified:
- Unit tests: secure input with a fake probe (focus released, edge blocked,
  a lock not cleared by it), the `status.secure_input` field, reason bookkeeping, NX decoding, NX to evdev table, a real
  NSEvent/CGEvent round trip, layout size maths, event classification, a fake
  event feed (burst gives one re-check), and that the keymap names
  XF86AudioMute/Lower/Raise/Next/Play/Prev for evdev 113..115/163..165.
- Workspace notifications posted to the process's own workspace centre
  (the real names) and distributed notifications with test names, the latter
  in `tests/lifecycle_main_loop.rs` on the real main thread.
- Live on the Linux box with a test sink: evdev 164 sent from a test source was
  consumed by Hyprland's XF86AudioPlay binding (the focused probe saw no key),
  while evdev 30 reached the probe. The sink opened the event socket without
  warnings.

Not tested (inferred):
- Secure input starting while the real tap is live, with a password field on
  the Mac and focus on Linux (needs a manual check with live capture).
- A real lock, sleep or fast user switch: that would take the tester's screen. The
  real notification names are the documented ones, but delivery from the system
  was not observed.
- A real monitor change: the Linux box's monitor config was not touched.
- Real media key presses on the Mac keyboard (needs the live capture). Volume
  and mute were not sent to the Linux box, to keep its volume unchanged.
- The media tap's own installation and the tap's behaviour on a real key.
