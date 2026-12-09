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
