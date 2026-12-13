# Mac app release checks

From the repository root, run the following on a Mac.

```sh
swift build --package-path macos -c release
swift test --package-path macos
```

The Swift tests use temporary Unix sockets, fake permission providers and stub
child processes. They do not need a running Seam pair. The subscription tests
cover rejected, unreadable and silent replies followed by a successful retry.
The pairing tests cover invalid comparison codes and stale reconnect replies.

## Checks on a test pair

Use a dedicated test setup. Keep the installed app, normal config and input
service out of these checks. A second copy with the same bundle identifier
will activate the running app and exit.

1. Open Settings in light and dark mode. At the smallest window size, scroll
   each section and check that the buttons remain reachable.
2. Start setup with no peers. Connect to a listening test peer. Switch to
   Listen after filling in a name and check that the hidden name is ignored.
   Decline a code first, retry, then confirm only matching codes on both ends.
   Check that an incoming peer can finish setup without a dial address.
3. In Peers, change only the edge and verify that the address stays the same.
   Clear the edge. Compare the connection details with `seam status --json`
   for the same test instance. Disconnect the peer while the editor is open.
   Losing a network connection should still allow edits to a paired machine.
   Removing the pairing should disable Save.
4. In Displays, resize a crossing. Switch sections and come back. Check that
   the draft survives. Apply, reopen and compare the saved percentages. On a
   failed write, check that the error stays beside Try Again. Revert should
   restore the saved span and clear the error.
5. Open Audio & Call Guard from the menu. With a test audio device, check
   Manual and Automatic separately, then start a call and move focus in both
   directions. An automatic route should hold its previous state until the
   call ends. A routed device can be warm without carrying samples.
6. Check that Control + Option + Esc returns input. Verify the menu shortcuts
   with Settings both closed and already open.

## Status decoding measurement

An optimized Swift harness decoded 5,000 synthetic status events per batch,
five times. Each event described one Mac display, two peers, a remote display,
one crossing, audio and feature settings. The timed loop included UTF-8 data
creation, envelope decoding and extraction of the typed status. Each batch
checked a total of 15,000 peers plus crossings.

The median fell from 103.0 to 16.6 microseconds per event after decoding
the event payload directly. The previous path built a generic JSON tree,
encoded it again and then decoded the status. This measures local decoding
only. It excludes socket latency, SwiftUI rendering and physical input.
