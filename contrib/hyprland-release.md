# Hyprland bind for `seam release`

`seam release` makes the running receiver release every key and button it
holds and hand focus back to the Mac. It needs no network and no running
control API, so it works from the Linux box's own keyboard even if the Mac is
unreachable. Bind it so it fires on the compositor's own keyboard:

`contrib/install-linux.sh` adds it for you. It detects the config style,
backs the file up (`<file>.bak.seam.<time>`) and writes the bind between two
marker comments, so a second run changes nothing and a changed path replaces
the old lines instead of adding more. It uses the full path of the installed
binary, because the compositor's PATH may not include `~/.local/bin`.

Lua config (Hyprland 0.55+, Omarchy), in `~/.config/hypr/bindings.lua` (or
`hyprland.lua` when there is no `bindings.lua`):

```lua
-- seam release bind: begin (managed by seam contrib/install-linux.sh)
hl.bind("CTRL + ALT + ESCAPE", hl.dsp.exec_cmd("/home/you/.local/bin/seam release"), { description = "Release seam input" })
-- seam release bind: end
```

On Omarchy the shorter helper does the same:
`o.bind("CTRL + ALT + ESCAPE", "Release seam input", "seam release")`.

Classic config (`hyprland.conf`):

```
# seam release bind: begin (managed by seam contrib/install-linux.sh)
bind = CTRL ALT, ESCAPE, exec, /home/you/.local/bin/seam release
# seam release bind: end
```

Hyprland reloads the config when the file changes (or run `hyprctl reload`).
To remove the bind, delete the lines between the markers, markers included.

For a test instance, run it with the same `SEAM_CONFIG_DIR` as the receiver:
`SEAM_CONFIG_DIR=... seam release`. The install script adds that prefix to
the bind when `SEAM_CONFIG_DIR` is not the default.
