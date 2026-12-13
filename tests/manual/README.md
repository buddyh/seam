# Manual safety tests

Scripted tests for the stuck-input escape hatches. They need real machines, so
they are not part of `cargo test`. The recorded results are in
`docs/SAFETY-TESTS.md`.

- `safety-tests.sh`: the driver. Run it on the Mac with a release build on both
  machines (on the Linux box, the tree at `$LINUX_REPO`). It creates a private test instance
  (its own config dir and port, default 7466), starts a test receiver on the
  Linux box with `systemd-run`, and runs eight tests. It uses `seam send-test
  --hold`, never `seam run`, so it does not capture the Mac keyboard or mouse.
  It never touches the live `seam.service`.

  ```sh
  cargo build --release          # on the Mac, and on the Linux box in $LINUX_REPO
  SEAM=$PWD/target/release/seam WORK=/some/scratch/dir LINUX_IP=192.0.2.10 \
    tests/manual/safety-tests.sh
  ```

  `LINUX_IP` is the Linux box's address as the Mac dials it. Optional
  variables: `LINUX_HOST` (ssh host, default `linux-box`), `LINUX_REPO` (path
  relative to the home directory on the Linux box), `PORT`.
- `kbprobe/`: a small Wayland client. It takes exclusive keyboard focus with a
  1x1 transparent overlay for N seconds and prints every `wl_keyboard` event
  (key, modifiers) with a timestamp. It shows what a focused client sees, which
  is how a stuck key becomes visible. The driver builds and runs it on the
  Linux box. By hand: `cd kbprobe && cargo build --release && ./target/release/kbprobe 8`
  (run it inside the Wayland session).
- `cur.c`: the Mac cursor test. `cur hold` hides the cursor and detaches the
  mouse for 3 s; `cur probe` reports whether the cursor is visible. The driver
  starts `hold`, kills it with SIGKILL and probes. It moves the cursor by about
  3 px and puts it back, in under a second. It never installs an event tap.
  Build: `clang -Wno-deprecated-declarations -o cur cur.c -framework ApplicationServices`.

The tests send Shift (42) and `a` (30) to the receiver. The probe holds
keyboard focus, so the keys land there and not in another window.

## Eight-hour transport soak

From the Mac, run `python3 scripts/soak.py "$LINUX_HOST"` with LINUX_HOST
set to the Linux SSH alias. Use `--seconds 65` for a smoke test. Both hosts
need Python 3.10+, tar, Cargo, the normal build prerequisites, SSH key
access and direct IPv4 UDP connectivity to the SSH server address. Keep
both machines awake. The runner sends the committed Rust inputs at HEAD
over SSH and builds them in fresh temporary directories. Uncommitted edits
are excluded. The test exchanges throwaway certificate pins over SSH and
binds an ephemeral UDP port. It never starts the installed daemon.

The peers send heartbeats, synthetic motion and PCM and exchange text on
in-memory boards. Only test processes are sampled. No capture, emulation,
platform clipboard, audio routing or service management runs. Review the
private log directory printed at startup under your home directory.
Each SAMPLE row gives elapsed seconds, RSS in KiB, received motion packets,
received audio packets and received clipboard items. The Mac sends motion,
so its received motion count stays zero.

Check both exit statuses through the runner, the two logs and stderr files.
Every full minute must show progress on all expected channels. Compare
steady-state RSS after warmup across the run, investigate sustained growth
or repeated errors, and keep the revision and logs with the result. The
runner flags stalls, test failures and error output. It reports RSS for
review without assigning a leak threshold. A short smoke run does not
establish eight-hour stability.
