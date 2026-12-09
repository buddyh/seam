#!/bin/bash
# Scripted stuck-input tests. Run on the Mac, against the Linux box over ssh.
# Uses a private test instance on its own port; it never touches the live
# seam.service and never captures Mac input (only `seam send-test`).
#
#   SEAM=./target/release/seam LINUX_HOST=linux-box LINUX_REPO=seam \
#   PORT=7466 LINUX_IP=192.0.2.10 WORK=/some/scratch/dir \
#   tests/manual/safety-tests.sh
#
# The Linux box needs the same tree built in release mode at $LINUX_REPO. The probe
# takes exclusive keyboard focus for a few seconds per test, so keys held by
# the tests land in the probe, not in another window.
set -u
: "${SEAM:?path to the Mac seam binary}" "${WORK:?scratch dir}"
LINUX_HOST=${LINUX_HOST:-linux-box}; LINUX_REPO=${LINUX_REPO:-seam}
PORT=${PORT:-7466}; : "${LINUX_IP:?address of the Linux box}"
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$WORK" || exit 1
SEAM_CONFIG_DIR=$(mktemp -d "$WORK/mac-cfg.XXXXXXXX") || exit 1
export SEAM_CONFIG_DIR
LINUX_WORK=$(ssh "$LINUX_HOST" 'mktemp -d /tmp/seam-safety.XXXXXXXX') || exit 1
if [[ ! $LINUX_WORK =~ ^/tmp/seam-safety\.[a-zA-Z0-9]{8}$ ]]; then
  printf 'Could not create the Linux test directory.\n' >&2
  exit 1
fi
UNIT=seam-safety-sink-${LINUX_WORK##*.}
LINUX_CONFIG_DIR=$LINUX_WORK/config
LINUX_SEAM='$HOME/'"$LINUX_REPO"'/target/release/seam'
LINUX_ENV="export SEAM_CONFIG_DIR='$LINUX_CONFIG_DIR';"'
 eval "$(systemctl --user show-environment | grep -E "^(HYPRLAND_INSTANCE_SIGNATURE|WAYLAND_DISPLAY|XDG_RUNTIME_DIR)=" | sed "s/^/export /")"'
on_linux() { ssh "$LINUX_HOST" "$LINUX_ENV; $*"; }
say() { printf '\n== %s\n' "$*"; }
held_state_name() {
  # Match src/linux.rs: FNV-1a over the exact config directory bytes.
  local LC_ALL=C path=$1 hash=0xcbf29ce484222325 byte i
  for ((i = 0; i < ${#path}; i++)); do
    printf -v byte '%d' "'${path:i:1}"
    hash=$(((hash ^ byte) * 0x100000001b3))
  done
  printf 'seam-held-%016x' "$hash"
}
HELD_STATE=$(held_state_name "$LINUX_CONFIG_DIR")
start_sink() {
  on_linux "systemctl --user reset-failed $UNIT 2>/dev/null
   systemd-run --user --unit $UNIT -E SEAM_CONFIG_DIR=\$SEAM_CONFIG_DIR $LINUX_SEAM run >/dev/null &&
   sleep 1 && systemctl --user is-active --quiet $UNIT" || {
    printf 'Test sink did not start. Check journalctl --user -u %s on %s.\n' "$UNIT" "$LINUX_HOST" >&2
    exit 1
  }
}
probe() { # seconds, logname: start the keyboard probe on the Linux box
  on_linux "(setsid $LINUX_WORK/kbprobe/target/release/kbprobe $1 > $LINUX_WORK/kbprobe-$2.log 2>&1 &); sleep 0.5"
}
show() { on_linux "cat $LINUX_WORK/kbprobe-$1.log"; }
hold() { "$SEAM" send-test --hold "$1" --hold-secs "$2" >"$WORK/hold.log" 2>&1 & HOLD_PID=$!; }

say "setup"
MFP=$("$SEAM" init --name mac-safety) || exit 1
NFP=$(on_linux "$LINUX_SEAM init --name linux-safety &&
 $LINUX_SEAM peer-add --name mac --fingerprint $MFP &&
 sed -i 's/^listen = .*/listen = \"0.0.0.0:$PORT\"/' \$SEAM_CONFIG_DIR/config.toml") || exit 1
"$SEAM" peer-add --name linux-box --fingerprint "$NFP" --addr "$LINUX_IP:$PORT" --edge right || exit 1
rsync -a --exclude target "$HERE/kbprobe/" "$LINUX_HOST:$LINUX_WORK/kbprobe/" || exit 1
ssh "$LINUX_HOST" "export PATH=\$HOME/.cargo/bin:\$PATH; cd $LINUX_WORK/kbprobe && cargo build --release" || exit 1
start_sink

say "1. escape combo (both Shift, then Esc) makes the sink hand focus back"
"$SEAM" send-test --hold 42,54,1 --hold-secs 6 2>&1 | sed 's/\x1b\[[0-9;]*m//g' | grep -E "key down|took focus back" | cut -c28-

say "2. seam release on the Linux box while keys are held"
probe 8 rel; hold 42,30 7; sleep 2.5
on_linux "$LINUX_SEAM release"; sleep 1; show rel | grep -E "Key|Modifiers depressed=0x0 latched=0x0 locked=0x0" | head -8
sed 's/\x1b\[[0-9;]*m//g' "$WORK/hold.log" | grep "took focus back" | cut -c28-; wait $HOLD_PID 2>/dev/null

say "3. sink killed with SIGKILL while Shift and a key are held (no restart yet)"
probe 9 sigkill; hold 42,30 8; sleep 2.5
on_linux "systemctl --user kill -s KILL $UNIT"; sleep 5; show sigkill | grep -E "Key|Modifiers"; wait $HOLD_PID 2>/dev/null
echo "-- the client saw no release after the kill. Held-state file:"
on_linux "cat -- \"\${XDG_RUNTIME_DIR:?}/$HELD_STATE\""
echo

say "3b. restart the sink: it releases what its predecessor held"
probe 6 recover; start_sink; sleep 3
show recover | grep -E "Key|Modifiers"
on_linux "journalctl --user -u $UNIT --no-pager | grep 'died holding' | tail -1 | cut -c40-"

say "4. sink stopped with SIGTERM while keys are held"
probe 9 sigterm; hold 42,30 8; sleep 2.5
on_linux "systemctl --user stop $UNIT"; sleep 3; show sigterm | grep -E "Key|Modifiers"; wait $HOLD_PID 2>/dev/null
start_sink

say "5. Mac sender killed with SIGKILL while keys are held"
probe 9 macdead; hold 42,30 20; sleep 2.5
date +'kill -9 at %T.%N' ; kill -9 $HOLD_PID; sleep 4; show macdead | grep -E "Key"
on_linux "journalctl --user -u $UNIT --no-pager | grep 'went quiet' | tail -1 | cut -c40-"

say "6. Mac sender frozen 3 s (a network drop as the sink sees it)"
probe 9 frozen; hold 42,30 6; sleep 2
date +'SIGSTOP at %T.%N'; kill -STOP $HOLD_PID; sleep 3; kill -CONT $HOLD_PID; wait $HOLD_PID 2>/dev/null; sleep 1
show frozen | grep -E "Key"
on_linux "journalctl --user -u $UNIT --no-pager | grep 'went quiet' | tail -1 | cut -c40-"

say "7. seam release with the receiver down, and a bind failure that must not abort"
on_linux "systemctl --user stop $UNIT"; on_linux "$LINUX_SEAM release 2>&1 | head -2"
LONG=$(printf 'x%.0s' $(seq 1 120))
LONG_CONFIG_DIR=$LINUX_CONFIG_DIR/$LONG
on_linux "mkdir -p $LONG_CONFIG_DIR &&
 cp \$SEAM_CONFIG_DIR/config.toml \$SEAM_CONFIG_DIR/cert.der \$SEAM_CONFIG_DIR/key.der $LONG_CONFIG_DIR/ &&
 systemd-run --user --unit $UNIT -E SEAM_CONFIG_DIR=$LONG_CONFIG_DIR $LINUX_SEAM run >/dev/null 2>&1;
 sleep 1; systemctl --user is-active $UNIT; journalctl --user -u $UNIT --no-pager | tail -2 | cut -c40-160"
on_linux "systemctl --user stop $UNIT 2>/dev/null; true"

say "8. Mac: hidden cursor after a killed process (cursor test; touches the cursor for <1 s)"
if command -v clang >/dev/null; then
  clang -Wno-deprecated-declarations -o "$WORK/cur" "$HERE/cur.c" -framework ApplicationServices
  "$WORK/cur" probe; ("$WORK/cur" hold & HP=$!; sleep 0.4; echo "holder alive:"; "$WORK/cur" probe
   kill -9 $HP; wait $HP 2>/dev/null; sleep 0.2; echo "after kill -9:"; "$WORK/cur" probe restore)
fi

say "cleanup"
LONG_HELD_STATE=$(held_state_name "$LONG_CONFIG_DIR")
on_linux "if ! systemctl --user stop $UNIT 2>/dev/null; then
   units=\$(systemctl --user list-units --all --plain --no-legend --no-pager $UNIT.service) || exit 1
   [ -z \"\$units\" ] || exit 1
 fi
 rm -f -- \"\${XDG_RUNTIME_DIR:?}/$HELD_STATE\" \"\$XDG_RUNTIME_DIR/$LONG_HELD_STATE\" &&
 rm -rf -- '$LINUX_WORK'" || {
  printf 'Linux cleanup did not finish. Check %s and %s.\n' "$UNIT" "$LINUX_WORK" >&2
  exit 1
}
