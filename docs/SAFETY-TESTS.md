# Safety test results

Recorded by `tests/manual/safety-tests.sh` (see
[tests/manual/README.md](../tests/manual/README.md)) between a macOS source and
a Hyprland 0.56 Linux receiver over QUIC using an isolated test instance on
port 7466. Key codes used by the script: `42` Left Shift, `54` Right Shift,
`1` Esc, `30` `a`.

How to read the evidence: in tests 3, 3b, 4, 5, and 6 the Wayland key probe
(`tests/manual/kbprobe`) is the focused client. A `Pressed` event without a
matching `Released` event means a real client would see that key stay held.

| Test | Claim | Observed result |
|---|---|---|
| 1 | Shift+Shift+Esc on the Mac is recognized by the receiver, which asks for focus back | Receiver sent `TakeBack` within ~1 ms after receiving codes 42, 54, 1. |
| 2 | `seam release` on the Linux box releases everything and hands focus back | Probe recorded `Released` for codes 30 and 42 and `Modifiers depressed=0x0`; sender received `TakeBack`. |
| 3 | Receiver killed with SIGKILL while keys are held | Hyprland does not release a dead virtual-keyboard client's keys; probe saw no release, and the held-state file recorded `k30 k42`. |
| 3b | Receiver restarted after SIGKILL | New receiver read the held-state file, logged `previous receiver died holding input; releasing it keys=[30, 42] buttons=[]`, and the probe received `Released` for both keys and zeroed modifiers within ~1 s of restart. |
| 4 | Receiver stopped with SIGTERM while keys are held | Receiver flushed `Released` for codes 42 and 30 and zeroed modifiers to the compositor before exiting. |
| 5 | Mac sender killed with SIGKILL while keys are held | Receiver logged `source went quiet; releasing held keys and buttons` and released codes 42 and 30 after 1.0 s of silence. |
| 6 | Mac sender frozen with SIGSTOP for 3 s (simulated network drop) | Same 1.0 s silence timeout: receiver logged `source went quiet; releasing held keys and buttons` and released both keys. |
| 7 | `seam release` with no receiver; unbindable release socket | Missing receiver returns a clear error (`no receiver is listening at .../release.sock`). With an oversized (>103-byte) config path, the receiver stays up and logs a warning that `seam release` is unavailable. |
| 8 | Mac cursor hidden by a process that is then killed with SIGKILL | `cur` probe observed `cursor_visible=1` before, `cursor_visible=0` while held, and `cursor_visible=1` immediately after `kill -9`. |

## Coverage limits

The Mac watchdog and the Mac-side 2 s silence timeout live inside `seam run`,
which captures the real keyboard and mouse, so `safety-tests.sh` does not
invoke them live. The watchdog is covered by unit tests (`macos::tests`).
Whether macOS re-attaches a mouse that a killed process had disassociated
could not be proved by the `cur` probe (`follows_posted_move` stayed 1 in both
states), so test 8 only confirms cursor visibility recovery.

## Reproducing

Run the suite against a dedicated test config and port (never against a live
`seam.service`):

```sh
tests/manual/safety-tests.sh
```

See [tests/manual/README.md](../tests/manual/README.md) for prerequisites and
environment overrides.
