#!/usr/bin/env bash
# Install seam on a Linux (Hyprland) machine: build it, install the binary and
# a systemd user unit, create the identity, add the Hyprland release bind, and
# print the firewall rule and the next step.
#
#   contrib/install-linux.sh              build, install, enable and start
#   contrib/install-linux.sh --no-start   install the unit but do not start it
#   contrib/install-linux.sh --dry-run    print what would happen, change nothing
#   contrib/install-linux.sh --skip-build install an existing release build
#
# Every location can be overridden, so a test install never touches the real
# one:
#
#   PREFIX           binary goes to $PREFIX/bin/seam      (default ~/.local)
#   SEAM_CONFIG_DIR  identity and config.toml             (default ~/.config/seam)
#   UNIT_NAME        systemd user unit name               (default seam)
#   SYSTEMD_USER_DIR where the unit file goes             (default ~/.config/systemd/user)
#   HYPR_CONFIG_DIR  Hyprland config dir                  (default ~/.config/hypr)
#   SEAM_RUN_ARGS    extra arguments for `seam run`, such as --no-input
#   SEAM_NAME        machine name for `seam init`         (default: the hostname)
#   CARGO            cargo binary                         (default: cargo on PATH,
#                                                          then ~/.cargo/bin/cargo)
#
# Running it again is safe: the binary is replaced atomically, the unit is
# rewritten and restarted, the identity is kept, and the Hyprland bind is not
# added twice. Nothing here runs sudo.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"

DRY_RUN=0
START=1
BUILD=1
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    --no-start) START=0 ;;
    --skip-build) BUILD=0 ;;
    -h | --help)
      sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "unknown option: $arg (try --help)" >&2
      exit 2
      ;;
  esac
done

PREFIX="${PREFIX:-$HOME/.local}"
CONFIG_DIR="${SEAM_CONFIG_DIR:-$HOME/.config/seam}"
UNIT_NAME="${UNIT_NAME:-seam}"
UNIT_NAME="${UNIT_NAME%.service}"
SYSTEMD_USER_DIR="${SYSTEMD_USER_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"
HYPR_CONFIG_DIR="${HYPR_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/hypr}"
SEAM_RUN_ARGS="${SEAM_RUN_ARGS:-}"
BIN="$PREFIX/bin/seam"
UNIT_FILE="$SYSTEMD_USER_DIR/$UNIT_NAME.service"
MARK_BEGIN="seam release bind: begin (managed by seam contrib/install-linux.sh)"
MARK_END="seam release bind: end"

say() { printf '==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }
die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}
# Runs a command, or prints it under --dry-run.
run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '    [dry-run] %s\n' "$*"
  else
    "$@"
  fi
}

case "$UNIT_NAME" in
  "" | */* | *" "*) die "UNIT_NAME must be a plain unit name, got '$UNIT_NAME'" ;;
esac
for p in "$PREFIX" "$CONFIG_DIR" "$SYSTEMD_USER_DIR"; do
  case "$p" in
    *[[:space:]\"\\]*) die "paths with spaces, quotes or backslashes are not supported: '$p'" ;;
  esac
done

# Only set SEAM_CONFIG_DIR for seam when it differs from the default, so the
# normal install keeps a plain unit and bind line.
CUSTOM_CONFIG=0
if [ "$CONFIG_DIR" != "$HOME/.config/seam" ]; then CUSTOM_CONFIG=1; fi
seam_env() {
  if [ "$CUSTOM_CONFIG" = 1 ]; then
    SEAM_CONFIG_DIR="$CONFIG_DIR" "$@"
  else
    "$@"
  fi
}
# The command line a person (or the bind) types to reach this install.
seam_cmd() {
  if [ "$CUSTOM_CONFIG" = 1 ]; then
    printf 'SEAM_CONFIG_DIR=%s %s' "$CONFIG_DIR" "$BIN"
  else
    printf '%s' "$BIN"
  fi
}

# --- dependencies -----------------------------------------------------------

say "checking dependencies"
if [ -z "${CARGO:-}" ]; then
  if command -v cargo >/dev/null 2>&1; then
    CARGO=cargo
  elif [ -x "$HOME/.cargo/bin/cargo" ]; then
    CARGO="$HOME/.cargo/bin/cargo"
  else
    CARGO=""
  fi
fi
missing=""
check() { # name, why
  if command -v "$1" >/dev/null 2>&1; then
    note "ok       $1"
  else
    note "MISSING  $1 ($2)"
    missing="$missing $1"
  fi
}
if [ -n "$CARGO" ]; then note "ok       cargo ($CARGO)"; else note "MISSING  cargo (needed to build seam)"; fi
check wl-copy "clipboard sharing; package wl-clipboard"
check wl-paste "clipboard sharing; package wl-clipboard"
audio_tools="speakers and mic; libpulse on Arch, pulseaudio-utils on Debian, Ubuntu, and Fedora"
check pactl "$audio_tools"
check parec "$audio_tools"
check pacat "$audio_tools"
check hyprctl "Hyprland; seam replays input into a Wayland compositor"
check systemctl "the systemd user unit"
if [ "$BUILD" = 1 ] && [ -z "$CARGO" ]; then
  die "cargo is required to build seam; install Rust (rustup) or pass --skip-build with an existing build"
fi
if [ -n "$missing" ]; then
  note "missing:$missing. seam installs anyway; the features above stay unavailable until they are installed."
fi

# --- build ------------------------------------------------------------------

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BUILT="$TARGET_DIR/release/seam"
if [ "$BUILD" = 1 ]; then
  say "building (cargo build --release)"
  run "$CARGO" build --release --manifest-path "$ROOT/Cargo.toml"
fi
if [ "$DRY_RUN" = 0 ] && [ ! -x "$BUILT" ]; then
  die "no build at $BUILT"
fi

# --- binary -----------------------------------------------------------------

say "installing $BIN"
run mkdir -p "$PREFIX/bin"
# Copy next to the target and rename over it: a running seam keeps its old
# file, and nothing ever sees a half-written binary.
TMP_BIN="$PREFIX/bin/.seam.install.$$"
CHANGED=0
if [ -f "$BIN" ] && cmp -s "$BUILT" "$BIN"; then
  note "binary unchanged"
elif [ "$DRY_RUN" = 0 ]; then
  CHANGED=1
  trap 'rm -f "$TMP_BIN"' EXIT
  install -m 0755 "$BUILT" "$TMP_BIN"
  mv -f "$TMP_BIN" "$BIN"
  trap - EXIT
  note "$("$BIN" --version)"
else
  CHANGED=1
  note "[dry-run] install -m 0755 $BUILT $TMP_BIN && mv -f $TMP_BIN $BIN"
fi

# --- identity ---------------------------------------------------------------

say "identity in $CONFIG_DIR"
if [ -f "$CONFIG_DIR/key.der" ] && [ -f "$CONFIG_DIR/cert.der" ] && [ -f "$CONFIG_DIR/config.toml" ]; then
  note "already set up; keeping it"
else
  init_args=(init)
  if [ -n "${SEAM_NAME:-}" ]; then init_args+=(--name "$SEAM_NAME"); fi
  if [ "$DRY_RUN" = 1 ]; then
    note "[dry-run] $(seam_cmd) ${init_args[*]}"
  else
    seam_env "$BIN" "${init_args[@]}" >/dev/null
    note "created"
  fi
fi

# --- systemd user unit ------------------------------------------------------

say "systemd user unit $UNIT_FILE"
exec_line="ExecStart=$BIN run${SEAM_RUN_ARGS:+ $SEAM_RUN_ARGS}"
unit_text="$(
  while IFS= read -r line; do
    case "$line" in
      (ExecStart=*)
        printf '%s\n' "$exec_line"
        if [ "$CUSTOM_CONFIG" = 1 ]; then printf 'Environment=SEAM_CONFIG_DIR=%s\n' "$CONFIG_DIR"; fi
        ;;
      (*) printf '%s\n' "$line" ;;
    esac
  done <"$HERE/seam.service"
)"
if [ -f "$UNIT_FILE" ] && [ "$(cat "$UNIT_FILE")" = "$unit_text" ]; then
  note "unchanged"
elif [ "$DRY_RUN" = 1 ]; then
  note "[dry-run] write $UNIT_FILE:"
  printf '%s\n' "$unit_text" | sed 's/^/      /'
else
  mkdir -p "$SYSTEMD_USER_DIR"
  printf '%s\n' "$unit_text" >"$UNIT_FILE.tmp.$$"
  mv -f "$UNIT_FILE.tmp.$$" "$UNIT_FILE"
  CHANGED=1
  note "written"
fi
if command -v systemctl >/dev/null 2>&1; then
  run systemctl --user daemon-reload
  if [ "$START" = 1 ]; then
    run systemctl --user enable "$UNIT_NAME.service"
    # Restart only when something changed or it is not running: a restart
    # drops a live session with the Mac and releases its input.
    if [ "$CHANGED" = 1 ] || ! systemctl --user is-active --quiet "$UNIT_NAME.service"; then
      run systemctl --user restart "$UNIT_NAME.service"
    else
      note "binary and unit unchanged; not restarting the running service"
    fi
    if [ "$DRY_RUN" = 0 ]; then
      sleep 1
      if systemctl --user is-active --quiet "$UNIT_NAME.service"; then
        note "running"
      else
        note "the unit is not running; see: journalctl --user -u $UNIT_NAME -n 50"
      fi
    fi
  else
    note "--no-start: not enabled or started. Start it with: systemctl --user enable --now $UNIT_NAME"
  fi
fi

# --- Hyprland release bind --------------------------------------------------

# Adds `seam release` on Ctrl+Alt+Escape so the machine's own keyboard can
# always take input back. The block sits between two marker comments; a
# re-run replaces it if it changed and leaves it alone otherwise.
release_cmd="$(seam_cmd) release"
say "Hyprland release bind ($HYPR_CONFIG_DIR)"
hypr_file=""
hypr_block=""
if [ -f "$HYPR_CONFIG_DIR/hyprland.lua" ]; then
  hypr_file="$HYPR_CONFIG_DIR/hyprland.lua"
  bindings_file="$HYPR_CONFIG_DIR/bindings.lua"
  if grep -qF -e "$MARK_BEGIN" -e "$MARK_END" "$hypr_file"; then
    : # Keep the managed block in the main file even if it now loads bindings.lua.
  elif [ -f "$bindings_file" ] && grep -qF -e "$MARK_BEGIN" -e "$MARK_END" "$bindings_file"; then
    hypr_file="$bindings_file"
  # If neither file has a managed block, look for a direct load outside Lua comments.
  elif [ -f "$bindings_file" ] && awk -v bindings="$bindings_file" '
    !closing && match($0, /^[[:space:]]*--\[=*\[/) {
      opener = substr($0, RSTART, RLENGTH)
      sub(/^[[:space:]]*--/, "", opener)
      gsub(/\[/, "]", opener)
      closing = opener
      $0 = substr($0, RSTART + RLENGTH)
    }
    closing {
      if (index($0, closing)) closing = ""
      next
    }
    /^[[:space:]]*require[[:space:]]*\([[:space:]]*["\047](hypr\.)?bindings["\047][[:space:]]*\)/ ||
    /^[[:space:]]*require[[:space:]]*["\047](hypr\.)?bindings["\047]/ {
      found = 1
      exit
    }
    /^[[:space:]]*dofile[[:space:]]*\([[:space:]]*["\047][^"\047]+["\047][[:space:]]*\)/ {
      split($0, args, /["\047]/)
      if (args[2] == bindings || args[2] == "bindings.lua" || args[2] == "./bindings.lua") {
        found = 1
        exit
      }
    }
    END { exit !found }
  ' "$hypr_file"; then
    hypr_file="$bindings_file"
  fi
  lua_cmd="${release_cmd//\\/\\\\}"
  lua_cmd="${lua_cmd//\"/\\\"}"
  hypr_block="-- $MARK_BEGIN
hl.bind(\"CTRL + ALT + ESCAPE\", hl.dsp.exec_cmd(\"$lua_cmd\"), { description = \"Release seam input\" })
-- $MARK_END"
  note "Lua config: $hypr_file"
elif [ -f "$HYPR_CONFIG_DIR/hyprland.conf" ]; then
  hypr_file="$HYPR_CONFIG_DIR/hyprland.conf"
  hypr_block="# $MARK_BEGIN
bind = CTRL ALT, ESCAPE, exec, $release_cmd
# $MARK_END"
  note "classic config: $hypr_file"
else
  note "no hyprland.lua or hyprland.conf in $HYPR_CONFIG_DIR; skipped. Add the bind by hand (contrib/hyprland-release.md)."
fi

if [ -n "$hypr_file" ]; then
  current=""
  begins="$(grep -cF "$MARK_BEGIN" "$hypr_file" || true)"
  ends="$(grep -cF "$MARK_END" "$hypr_file" || true)"
  if [ "$begins" != "$ends" ] || [ "$begins" -gt 1 ]; then
    die "$hypr_file has $begins seam begin marker(s) and $ends end marker(s); fix the seam block by hand, then re-run"
  fi
  if [ "$begins" = 1 ]; then
    current="$(awk -v b="$MARK_BEGIN" -v e="$MARK_END" \
      'index($0, b) { on = 1 } on { print } on && index($0, e) { on = 0 }' "$hypr_file")"
  fi
  if [ "$current" = "$hypr_block" ]; then
    note "bind already present; unchanged"
  else
    backup="$hypr_file.bak.seam.$(date +%Y%m%d%H%M%S)"
    if [ "$DRY_RUN" = 1 ]; then
      note "[dry-run] back up to $backup and write:"
      printf '%s\n' "$hypr_block" | sed 's/^/      /'
    else
      cp -p "$hypr_file" "$backup"
      tmp="$hypr_file.seam.tmp.$$"
      {
        # Everything except an old block, then the new block at the end.
        awk -v b="$MARK_BEGIN" -v e="$MARK_END" \
          'index($0, b) { skip = 1 } !skip { print } skip && index($0, e) { skip = 0 }' "$hypr_file"
        [ -n "$current" ] || printf '\n'
        printf '%s\n' "$hypr_block"
      } >"$tmp"
      # Keep the original file's mode; write through it so a symlinked
      # config (dotfile managers) stays a symlink.
      cat "$tmp" >"$hypr_file"
      rm -f "$tmp"
      note "${current:+replaced the old bind; }added Ctrl+Alt+Escape -> $release_cmd"
      note "backup: $backup"
      note "Hyprland reloads the config when the file changes (or run: hyprctl reload)"
    fi
  fi
fi

# --- next steps -------------------------------------------------------------

port=7461
if [ -f "$CONFIG_DIR/config.toml" ]; then
  p="$(sed -n 's/^listen *= *"[^"]*:\([0-9][0-9]*\)".*/\1/p' "$CONFIG_DIR/config.toml" | head -1)"
  if [ -n "$p" ]; then port="$p"; fi
fi
pair_port=$((port + 1))

say "firewall"
note "seam listens on UDP $port, and on UDP $pair_port while a pairing window is open."
note "With ufw on the LAN, allow both (this script does not run sudo):"
note ""
note "    sudo ufw allow $port:$pair_port/udp"
note ""
note "Over Tailscale no LAN rule is needed if ufw already trusts the tailscale0"
note "interface (sudo ufw allow in on tailscale0); dial this machine's 100.x address."

say "done"
if [ "$DRY_RUN" = 0 ]; then
  note "fingerprint: $(seam_env "$BIN" fingerprint)"
fi
note ""
note "Next: pair with the Mac. Open a pairing window here:"
note ""
note "    $(seam_cmd) pair --accept"
note ""
note "then, on the Mac, choose Pair a Machine (or Set Up Seam) and dial this"
note "machine's address, or run: seam pair <this machine's address>:$port"
