# Contributing to seam

Thanks for helping. seam is small and young, so issues that describe a real
setup (Mac model and macOS version, distro, Hyprland version, what you did,
what happened) are as useful as code.

## Layout

| Path | What |
|---|---|
| `src/` | The `seam` daemon and CLI, one binary for both OSes. `macos.rs` and `linux.rs` hold the platform input code; each channel (`clipboard`, `speakers`, `mic`) has its own module. |
| `macos/` | Seam.app, the SwiftUI menu bar app. `SeamKit` (no UI, unit tested) and `Seam` (the app). |
| `contrib/` | The Linux installer, the systemd user unit and the Hyprland release bind. |
| `docs/` | Design, protocol and behaviour notes. Start with `docs/CHANNELS.md`. |
| `tests/` | `lifecycle_main_loop.rs` (runs on the real main thread) and `manual/`, the scripted tests that need two real machines. |

## Set up

The minimum supported Rust version is 1.88 (`rust-version` in `Cargo.toml`).
CI builds with the newer version pinned in `.github/workflows/ci.yml`
(`RUST_TOOLCHAIN`); any stable Rust from 1.88 on works for local builds.

### macOS

- Rust through [rustup](https://rustup.rs).
- Xcode or the Command Line Tools with Swift 6 (for `macos/`).
- macOS 14 or newer.

```sh
cargo build
(cd macos && swift build)
SIGN_IDENTITY=- macos/build.sh     # Seam.app in macos/build/, signed ad hoc
```

An ad-hoc signature changes on every build, so macOS may ask for
Accessibility and Microphone again after a rebuild.

### Linux

- Rust through rustup.
- The xkbcommon development files, which the build links: `libxkbcommon`
  on Arch, `libxkbcommon-dev` and `pkg-config` on Debian and Ubuntu,
  `libxkbcommon-devel` on Fedora.
- To run the daemon (not to build or unit test it): Hyprland (`hyprctl`),
  `wl-clipboard` (`wl-copy`, `wl-paste`), and `pactl`, `pacat` and `parec`
  from the PulseAudio client tools (PipeWire with `pipewire-pulse` works).

```sh
cargo build
```

## Checks before you send a change

Run these on every OS your change can affect. Shared code (`proto`, `net`,
`link`, `config`, `state`, `control`, `pair`, the channel logic) affects both.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
(cd macos && swift test)            # macOS, when macos/ or the control API changed
macos/build.sh                      # macOS, when the app or its build changed
```

CI runs the same commands on Ubuntu and macOS for every pull request.

Two tests need a real desktop session and are marked `#[ignore]`, so
`cargo test` and CI skip them. Run them by hand on a Linux machine inside
the session:

- `clipboard::linux::tests::live_snapshot_reads_what_wl_copy_set` needs
  Wayland and `wl-copy`. It replaces the clipboard and clears it after.
- `mic::route::tests::real_pactl_listings_parse` needs a PulseAudio or
  PipeWire server. It only reads.

```sh
cargo test -- --ignored
```

The macOS clipboard tests use private named pasteboards, never the general
one, so they are safe to run on your own Mac and in CI.

## Testing against real machines

Never test on top of your own live install. Every command takes
`SEAM_CONFIG_DIR`, which gives a test instance its own identity, config,
sockets and state files.

- Use a fresh, short config dir per instance (socket paths are limited to
  about 100 bytes) and set `listen` in its `config.toml` to a spare port.
- Pair test instances with `seam init --name X` and `seam peer-add`, or with
  `seam pair`.
- Run with `seam run --no-input` unless the test is about input. The Mac
  side then captures nothing, so it cannot grab the keyboard and mouse you
  are typing with. For input tests prefer `seam send-test` (and
  `--hold` for stuck-key tests) over a live `seam run`.
- Clipboard: set `SEAM_PASTEBOARD=<name>` on the Mac so the test instance
  uses a private pasteboard. Never leave the real clipboard changed.
- Audio: never play test audio on real speakers or take over a real mic.
  On the Mac, `SEAM_AUDIO_OUT="BlackHole 2ch"` plays the speakers channel
  into a loopback device and `SEAM_MIC_DEVICE` picks the mic. On Linux,
  `SEAM_MIC_NO_DEFAULT=1` keeps the default input alone.
  `SEAM_MIC_FORCE_ACTIVE_FILE` moves "focus" for the mic under `--no-input`.
  `SEAM_CALL_FORCE_FILE` starts a fake call ("test-call") while the file exists.
- On Linux, start a test receiver inside the Wayland session with
  `systemd-run --user --unit <name> -E SEAM_CONFIG_DIR=... seam run --no-input`
  and stop the unit when you are done.

`docs/CHANNELS.md`, `docs/SPEAKERS.md`, `docs/MACOS.md` ("Test environment")
and `tests/manual/` have the details for each area.

## Commits

- Small, atomic commits: one logical change each, which can be reviewed and
  reverted on its own. Split logic, wiring, platform code, tests, docs and
  config into separate commits.
- Conventional-style subjects in the imperative mood. The history uses a
  type or the module as the prefix: `fix(macos): ...`, `test(pair): ...`,
  `docs: ...`, `pair: ...`, `sink: ...`.
- Say what changed and why in the body when the subject is not enough.
- Run `cargo fmt` before each commit (`rustfmt.toml` sets the style).
- No emojis in code, docs or commit messages.

## Adding a channel

Read `docs/CHANNELS.md` first. A channel claims a tag in `proto.rs`, follows
its `[features]` toggle live, restores any system state it changes (also
after a crash), and gets loopback tests with `net::testing::connected_pair()`.
Add every new decoder to the randomized input tests and to the limits table
in `docs/SECURITY.md`.

## Releases

For maintainers.

1. Run `cargo audit` (matching `docs/SECURITY.md`) and resolve or document any
   new advisories.
2. Set `version` in `Cargo.toml`, run `cargo build` so `Cargo.lock` follows,
   and move the `Unreleased` notes in `CHANGELOG.md` under the new version
   with today's date.
3. Commit, then tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
4. `release.yml` checks that the tag matches `Cargo.toml`, runs CI, builds
   `seam-vX.Y.Z-x86_64-linux.tar.gz` and `Seam-vX.Y.Z-macos-arm64-unsigned.zip`,
   and creates a **draft** release with those files, `SHA256SUMS` and the
   changelog section as notes.
5. Signing secrets are not in CI. To add a Developer ID signed app, on a Mac
   with the certificate: `git checkout vX.Y.Z`, then
   `NOTARY_PROFILE=<profile> scripts/release-local.sh vX.Y.Z --upload`.
   It builds, signs, notarizes when `NOTARY_PROFILE` is set, uploads
   `Seam-vX.Y.Z-macos-arm64.zip` and adds its line to `SHA256SUMS`.
6. Review the draft and publish it.
7. Update packaging manifests with the published version and hashes from
   `SHA256SUMS`:
   - Copy [contrib/homebrew/seam.rb](contrib/homebrew/seam.rb) to
     `Casks/seam.rb` in `buddyh/homebrew-tap` with the signed macOS zip hash.
   - Update `pkgver` and `sha256sums` in [contrib/aur/PKGBUILD](contrib/aur/PKGBUILD)
     and publish `seam-bin` (regenerating `.SRCINFO` with
     `makepkg --printsrcinfo > .SRCINFO`).

To move CI to a newer Rust, change `RUST_TOOLCHAIN` in both workflow files
and fix any new clippy findings in the same pull request.

## Security issues

Do not open a public issue. Open a private security advisory on GitHub (the
**Security** tab, **Report a vulnerability**). See [SECURITY.md](SECURITY.md)
and [docs/SECURITY.md](docs/SECURITY.md#reporting-a-vulnerability).

## License

seam is licensed under GPL-3.0-or-later. By contributing you agree that your
contribution is licensed under the same terms.
