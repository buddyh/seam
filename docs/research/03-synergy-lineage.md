# Synergy-lineage KVM software: state as of 2026-12-01

Scout findings. Sources were checked with `gh` (repo metadata, releases, README and source paths) and web search/fetch. Nothing was cloned or built. Items I could not confirm are in the Unverified list at the end.

## Summary table

| Project | Latest release | Last push (repo) | License | Status |
|---|---|---|---|---|
| Deskflow | v1.27.0 (2026-10-01); continuous v1.27.0.30 pre-release (2026-11-28) | 2026-12-01 | GPL-2.0 with OpenSSL exception | Active. Synergy-sponsored. Best Linux/Wayland option of the lineage. |
| Input Leap | v3.0.3 (2025-06-13) | 2025-12-01 | "Other" per GitHub API | Repo flagged archived by GitHub API. Effectively dead. |
| Barrier | v2.4.0 (2021-11-01) | 2024-06-22 | "Other" per GitHub API | Unmaintained. README says so. |
| rkvm | v0.7.1 (2026-11-25) | 2026-11-25 | MIT | Active, single maintainer. Linux only. |
| lan-mouse | v0.11.0 (2026-06-12) | 2026-11-01 | GPL-3.0 | Active. Rust. Not in the Synergy family but a related option. |
| Synergy 3 (Symless, commercial) | v3.6.3 (2026-06-12) | n/a | Proprietary | Active. Paid. Not compatible with Deskflow. |

## Per project

### Deskflow (fork of Synergy 1.x line, Synergy-sponsored)
- **Status.** Latest stable v1.27.0, published 2026-10-01. Release notes: https://github.com/deskflow/deskflow/releases/tag/v1.27.0 (fetched via `gh api repos/deskflow/deskflow/releases/tags/v1.27.0`). Repo pushed 2026-12-01. License GPL-2.0 with OpenSSL exception (README, https://github.com/deskflow/deskflow/blob/master/README.md).
- **Compatibility.** README FAQ: Deskflow >= 1.17.0.96 works with Input Leap and Barrier. Connects to Synergy 1 servers. Synergy 3 is not compatible.
- **Architecture.** Server/client. Server owns the physical keyboard and mouse and sends events to clients. Screen layout is set by a grid in the GUI, as in Barrier. Protocol message names are in `src/lib/deskflow/protocol_types.h` (for example `kMsgDMouseMove`). The message framing was not read.
- **Clipboard.** Chunked. `src/lib/deskflow/ClipboardChunk.h` defines chunk assembly with an expected size. Maximum size not determined.
- **Security.** TLS on by default (README). `src/lib/net/SecureSocket.cpp`: minimum TLSv1.2 (SSL_OP_NO_* for older versions), `SSL_VERIFY_PEER`, and certificate fingerprint checks against trusted-server and trusted-client databases (`verifyCertFingerprint`, `tlsTrustedServersDb` / `tlsTrustedClientsDb`). Fingerprint dialogs: `src/lib/gui/dialogs/FingerprintDialog.cpp`, `src/lib/gui/widgets/FingerprintPreview.cpp`. This is trust-on-first-use style pinning. Pairing UX: accept a fingerprint in the GUI.
- **macOS.** Needs Accessibility permission for both the Deskflow app and the `deskflow` process. Sequoia may also need Local Network. README "Installing on macOS". Event tap: `src/lib/platform/OSXComputer.mm` (`CGEventTapCreate`). Notarization is not used; users clear quarantine with `xattr -c` (README).
- **Windows.** Low-level hooks: `src/lib/platform/MSWindowsHook.cpp` (`SetWindowsHookEx` with `WH_MOUSE_LL` and `WH_KEYBOARD_LL`). Needs VC++ redistributable (README).
- **Wayland (libei + libportal).** README: Linux needs libei 1.3+ and libportal 0.8+ for server/client, Qt 6.7+ for GUI. Server mode needs the InputCapture portal, client mode needs RemoteDesktop (discussion #7499).
  - GNOME: 46+ basic (V1, no clipboard); 50+ V2 (with clipboard). KDE Plasma: 6.1+ V1, 6.7.1+ V2. Per discussion #7499 (https://github.com/deskflow/deskflow/discussions/7499).
  - Hyprland: server mode lacked InputCapture; a maintainer wrote on 2026-06-12 that "Hyprland support is almost ready to land for Input Capture portal". Client support incomplete. Nov 2026 user used a workaround with another portal backend.
  - wlroots/Sway: both InputCapture and RemoteDesktop listed as unsupported in #7499.
- **Known Wayland issues** (discussion #7499): modifier state not synced to clients while the cursor is on the host screen (issue #8437); stuck keys reported on KDE/macOS; AltGr typed as capitals on Hyprland; cursor bounce under fractional scaling; mouse not hidden on the client side when leaving a screen; server screen may lock or sleep during use (inhibit call suggested, not built); InputCapture has no restore-token support, so a permission prompt appears each start. Sleep prevention fix in PR #8947.
- **Latest source-level signal.** v1.27.0 notes list "feat: handle input capture session persistence" (PR #9415) and "Closes core upon accessibility permissions revocation" (PR #9579). Source: https://github.com/deskflow/deskflow/releases/tag/v1.27.0.

### Input Leap (fork of Barrier, by former Barrier maintainers)
- **Status.** Latest release v3.0.3, 2025-06-13 (`gh release list -R input-leap/input-leap`). GitHub API reports the repo archived. Last push 2025-12-01. Issue #1414 (the Barrier-to-Input-Leap fork issue) is still open and was last updated 2021-12-09 (`gh api repos/input-leap/input-leap/issues/1414`). Note: the archive flag and the push date conflict a little. Treat the project as dead.
- **README** (https://github.com/input-leap/input-leap/blob/master/README.md): clipboard sharing supported, "Not currently supported on Linux/Wayland". Drag and drop on Linux not supported. Says Barrier "is considered unmaintained". Lists Windows 10/11, macOS 10.12+, Linux, FreeBSD, OpenBSD.
- **Source.** Protocol: `src/lib/inputleap/protocol_types.h` and `.cpp`. Fingerprints: `src/lib/net/FingerprintData.cpp`, `src/lib/net/FingerprintDatabase.cpp`, and `src/gui/src/FingerprintAcceptDialog.cpp`. Message codes were not extracted.
- **Wayland.** None. Also no libei path.

### Barrier (Synergy 1.9 fork, original)
- **Status.** Latest v2.4.0 (2021-11-01). Last push 2024-06-22. README says that as of late 2021 there is no expected completion date for Wayland, and it names the "Synergy 1.9" origin (https://github.com/debauchee/barrier/blob/master/README.md). Only v2.3.4+ is supported (README FAQ). Barrier is not compatible with Synergy (README).
- **Security.** Same fingerprint dialog design as Input Leap (`src/gui/src/FingerprintAcceptDialog.cpp`, `src/lib/net/FingerprintDatabase.cpp`). README: upgrade is recommended because of security fixes in old versions.
- **Clipboard.** Supported (README).
- **Use.** Do not start new work on Barrier. Use Deskflow as the Barrier successor.

### rkvm (htrefil/rkvm): low-level Linux route
- **Status.** Latest 0.7.1 (2026-11-25), 0.7.0 same day (`gh api repos/htrefil/rkvm/releases/tags/0.7.1`). MIT. Last push 2026-11-25. About 556 stars.
- **Architecture.** `rkvm-server` grabs all local input via uinput and evdev/libevdev and relays events to `rkvm-client`, which replays them as virtual devices. Switching clients by configurable keyboard shortcut. No display server involved (README: https://github.com/htrefil/rkvm/blob/master/README.md).
- **Protocol.** Bincode messages over Tokio. Crate layout: `rkvm-input`, `rkvm-net`, `rkvm-server`, `rkvm-client`, `rkvm-certificate-gen`.
- **Security.** TLS by default with rustls. Certificate and key files on both ends. Disabling TLS sends all keystrokes unencrypted (README).
- **Keyboard layout.** Sends raw keycodes, not characters. The README says this avoids the Czech-layout problems the author had with Barrier and Synergy. Layout is applied on the receiving side.
- **Wayland / X11.** Works under any compositor because it bypasses them. Requires `/dev/uinput`.
- **USB output mode.** Client can act as a USB HID keyboard and mouse via OTG and configfs (libcomposite). Forwards keys, 5 mouse buttons, relative motion, scroll. Ignores absolute devices and media keys (README). This is the only hardware-forwarding route found. It is not audio.
- **Limitations.** Linux only (README). Server grabs all input, so the README tells you to test with `--shutdown-after 15`. No clipboard feature in the README.

### Synergy 3 (Symless, commercial)
- **Status.** v3.6.3 released 2026-06-12, v3.6.2 on 2026-06-10 (Symless release notes: https://symless.com/synergy/download/release-notes/synergy3-personal/v3.6.3). Paid, proprietary. Not compatible with Deskflow (Deskflow README FAQ).
- **Wayland.** Pointer and keyboard sharing on Wayland since June 2025. Clipboard on Wayland not supported as of the support article (undated): https://support.symless.com/hc/en-us/articles/35748398109841. Synergy Dragon alpha blog (Aug 2026) also says clipboard does not transfer on Wayland.
- **Security.** Search snippets mention CVE-2026-41476 (clipboard memory safety) and CVE-2026-41477 (privilege escalation), patched in 3.6.2. Primary source not opened.

### lan-mouse (feschber/lan-mouse): Rust, related option
- **Status.** Latest v0.11.0 (2026-06-12). GPL-3.0. Pushed 2026-11-01 (`gh api repos/feschber/lan-mouse`).
- **Architecture.** Native front-ends. Input capture and emulation are separate backends. README (https://github.com/feschber/lan-mouse/blob/main/README.md) says receiving on Wayland needs both an emulation and a capture backend.
- **Wayland matrix** (README table): libei and remote-desktop portal work on KDE and GNOME. wlroots backend covers wlroots compositors. Sway/wlroots receivers without libei do not handle modifier events on the client side (README).
- **Also has** libei capture on Linux, macOS capture, and Windows capture (README checklist). X11 capture not done.

### Other
- **Mouse Without Borders (Microsoft PowerToys).** Windows only. Up to four PCs. Microsoft docs say one file at a time, up to 100 MB (secondary source: https://www.anyviewer.com/how-to/mouse-without-borders-alternative-2578.html). No security details found.
- **ShareMouse.** Paid. Vendor claims encrypted transfers (SourceForge listing: https://sourceforge.net/app/sharemouse/). Not independently verified.
- **waynergy.** Repo lookup for `mgdm/waynergy` returned 404. Not researched further.

## Answers to the specific questions

**Does Hyprland support InputCapture or libei now?**
Partly. The portal side exists. `hyprland.portal` in xdg-desktop-portal-hyprland v1.5.0 (published 2026-10-28) lists `org.freedesktop.impl.portal.InputCapture` among its interfaces (https://github.com/hyprwm/xdg-desktop-portal-hyprland/blob/main/hyprland.portal). Compositor-side input-capture PRs in Hyprland were closed in Aug to Oct 2026 (#15916 libeis fd backend, #16204 session destroy, #16453 eis fd leak). Open problems remain. Issue #436 (opened 2026-09-23) says `EI_EVENT_KEYBOARD_MODIFIERS` is never sent, which "breaks modifier sync for input-capture clients like Deskflow". Issue #435 says libei regions use physical pixels while barriers use logical pixels. Issue #419 reports leaking EIS fds. RemoteDesktop portal is not done: issue #252 and PRs #308 and #428 are open. Clipboard portal PR #452 was closed 2026-11-11 (merged status not checked). Deskflow issue #7499 says Hyprland server mode is "almost ready", dated 2026-06-12. Upshot: Deskflow server on Hyprland is close but not usable without the modifier bug in #436.

**Is libei used?**
Yes. Deskflow and Input Leap's Wayland work use libei/libportal (Deskflow README). Input Leap has no Wayland path. Synergy 3 uses the same stack.

**Does any project use the InputCapture portal besides Deskflow?**
lan-mouse does on KDE and GNOME (README).

**Audio or USB forwarding?**
- USB: only rkvm, as an HID output mode for a client on an OTG controller. Keyboard and mouse only.
- Audio: none found in Deskflow, Input Leap, Barrier, rkvm, or lan-mouse READMEs. Not exhaustively checked.

## Lessons and complaints (from READMEs and issue discussions)
- **Keyboard layout.** Barrier and Synergy send characters that are mapped back to keycodes. rkvm sends raw keycodes to avoid this (rkvm README). Relevant to AltGr issues in Deskflow on Hyprland (#7499).
- **Modifier state on edge crossing.** Modifier sync is the open Wayland bug in Deskflow (#8437) and in Hyprland's portal (#436).
- **Stuck keys.** Reported on KDE/macOS in Deskflow discussion #7499. No fix confirmed.
- **Scroll Lock.** When Scroll Lock is on, screen switching is blocked (Barrier and Input Leap README; likely in Deskflow too, not checked).
- **Sleep and lock.** Deskflow server screen can sleep or lock during use. Inhibit call suggested. Fix PR #8947 for sleep prevention (discussion #7499).
- **Multi-monitor and DPI.** Fractional scaling: Deskflow cursor bounce when the portal reports physical sizes (#7499). Hyprland #435 is the same class of bug.
- **Permissions.** Wayland InputCapture needs a permission prompt each start because restore tokens are missing (#7499). Accessibility permission on macOS must be granted to both app and helper process (Deskflow README).
- **Unsigned macOS builds.** Deskflow does not notarize; users must clear quarantine (README).

## Unverified
- Input Leap and Barrier protocol message codes and framing (not extracted from `protocol_types.*`).
- Deskflow message framing (TCP port, length prefix) and clipboard size limits.
- Deskflow Windows/macOS clipboard file support (Deskflow README says "Clipboard sharing is supported", no file detail).
- Deskflow 1.27 Wayland clipboard via portals (Debian package note in search result; libportal 0.10 version not confirmed).
- Whether Hyprland PRs #15916, #16204, #16453 are merged (search result said "closed", which may mean merged or dropped).
- Input Leap license text (GitHub API says "Other"; LICENSE file not opened).
- Input Leap archived flag date (API says archived; `archivedAt` not returned).
- Synergy 3 CVE details (from search snippet only).
- waynergy status (repo lookup 404).
- Mouse Without Borders and ShareMouse security claims (secondary and vendor sources only).
- Deskflow fingerprint pairing UX details beyond the dialog files.
- Audio forwarding: not exhaustively checked across all projects.
- Sway/wlroots: rkvm has no Wayland issues because it bypasses the compositor. Not tested.
