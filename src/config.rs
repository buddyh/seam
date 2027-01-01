//! Config lives at ~/.config/seam/config.toml on both macOS and Linux.
//! `SEAM_CONFIG_DIR` points a test instance at another directory, so it gets
//! its own identity, config and port and never touches the live install.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 7461;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(self) -> Self {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Edge::Left => "left",
            Edge::Right => "right",
            Edge::Top => "top",
            Edge::Bottom => "bottom",
        }
    }
}

impl std::fmt::Display for Edge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    /// SHA-256 of the peer's certificate, hex. Only this key is trusted.
    pub fingerprint: String,
    /// Explicit local permission for this key to drive this Mac.
    #[serde(default)]
    pub allow_control: bool,
    /// Only one Mac needs to dial. Linux always listens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<SocketAddr>,
    /// Where the peer's screen sits relative to this machine's screens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<Edge>,
}

/// Channels that can be turned on or off. Missing keys take the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Features {
    pub clipboard: bool,
    /// The receiving machine's audio plays on this Mac.
    pub speakers: bool,
    /// This Mac's mic feeds a virtual mic on the receiving machine. Off by
    /// default so it never fights another tool for the default input.
    pub mic: bool,
}

impl Default for Features {
    fn default() -> Self {
        Self { clipboard: true, speakers: true, mic: false }
    }
}

/// How an audio channel is switched on. The Mac decides for both channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The feature switch alone decides: on means routed until turned off.
    Manual,
    /// The feature switch allows it; routing follows keyboard and mouse focus.
    Auto,
}

/// `[audio]` settings: how the speakers and mic channels switch. Applied
/// live. Missing keys take the defaults. Only the Mac's values drive policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Audio {
    /// Default manual: audio never moves on its own, so music playing on the
    /// Mac is not interrupted by a mouse crossing.
    pub speakers_mode: Mode,
    /// Default auto: the Mac mic follows focus.
    pub mic_mode: Mode,
    /// In auto modes, hold the current routing while a call is active on
    /// either machine.
    pub call_guard: bool,
    /// Apps that never count as a call, matched as a case-insensitive
    /// substring of the app name or its bundle id (for example a dictation
    /// tool that records the mic all day). Read at start.
    pub call_ignore: Vec<String>,
    /// Extra voice apps that count as a call on recording alone (the
    /// built-in list is Zoom, Teams, FaceTime, Discord and similar). Same
    /// matching as `call_ignore`. `call_ignore` still wins. Read at start.
    pub call_apps: Vec<String>,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            speakers_mode: Mode::Manual,
            mic_mode: Mode::Auto,
            call_guard: true,
            call_ignore: Vec::new(),
            call_apps: Vec::new(),
        }
    }
}

/// Clipboard items remembered when `[clipboard] history` is not set.
pub const DEFAULT_CLIPBOARD_HISTORY: usize = 50;

/// `[clipboard]` settings. Missing keys take the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clipboard {
    /// How many recent clipboard items the daemon remembers (in memory only).
    /// 0 turns the history off. Values over 500 are treated as 500. Read at
    /// start.
    pub history: usize,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self { history: DEFAULT_CLIPBOARD_HISTORY }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    #[serde(default)]
    pub features: Features,
    #[serde(default)]
    pub clipboard: Clipboard,
    #[serde(default)]
    pub audio: Audio,
    #[serde(default)]
    pub peers: Vec<Peer>,
    /// Explicit per-monitor edge-segment transition rules. When a peer has
    /// one or more entries here, they replace that peer's legacy `edge`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seams: Vec<crate::layout::SeamRule>,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT))
}

pub fn dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("SEAM_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    let home = dirs::home_dir().context("no home directory")?;
    Ok(home.join(".config").join("seam"))
}

pub fn path() -> Result<PathBuf> {
    Ok(dir()?.join("config.toml"))
}

/// Creates `dir` if needed and makes it private (0700). The config dir holds
/// the private key, the control and release sockets and state files, so no
/// other user may list it or swap anything in it. A directory owned by
/// another user is refused rather than trusted.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let meta = std::fs::metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    if meta.uid() != me {
        bail!("{} belongs to user id {}, not this user ({me}); refusing to use it", dir.display(), meta.uid());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("making {} private", dir.display()))?;
    }
    Ok(())
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_from(&path()?)
    }

    pub fn load_from(p: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(p).with_context(|| format!("reading {} (run `seam init` first)", p.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&path()?)
    }

    /// Writes a temp file (mode 0600) and renames it into place, so a crash
    /// or a concurrent reader never sees a partial config.
    pub fn save_to(&self, p: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = p.parent().context("config path has no directory")?;
        ensure_private_dir(dir)?;
        let tmp = dir.join(format!(".config.toml.{}.tmp", std::process::id()));
        // A leftover from a crashed process with the same pid; create_new
        // then refuses anything planted in its place.
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let mut permissions = std::collections::HashMap::new();
        for p in &self.peers {
            let fp = p.fingerprint.to_ascii_lowercase();
            if permissions.insert(fp.clone(), p.allow_control).is_some_and(|old| old != p.allow_control) {
                bail!("peer {}: aliases for the same key must agree on allow_control", p.name);
            }
            if fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("peer {}: fingerprint must be 64 hex characters", p.name);
            }
        }
        crate::layout::validate_seams(&self.seams, &self.peers)?;
        Ok(())
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn peer_by_fingerprint(&self, fp: &str) -> Option<&Peer> {
        self.peers.iter().find(|p| p.fingerprint.eq_ignore_ascii_case(fp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_and_full_configs() {
        let cfg: Config = toml::from_str(
            r#"
            name = "mac"
            [[peers]]
            name = "linux-box"
            fingerprint = "aa00000000000000000000000000000000000000000000000000000000000000"
            addr = "192.0.2.5:7461"
            edge = "right"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.listen.port(), DEFAULT_PORT);
        assert_eq!(cfg.features, Features::default());
        assert_eq!(cfg.peers[0].edge, Some(Edge::Right));
        cfg.validate().unwrap();
        assert!(cfg.peer_by_fingerprint(&format!("AA{}", "0".repeat(62))).is_some());
        assert!(cfg.peer_by_fingerprint(&"b".repeat(64)).is_none());
    }

    #[test]
    fn partial_features_keep_defaults() {
        let cfg: Config = toml::from_str("name = \"mac\"\n[features]\nmic = true\n").unwrap();
        assert_eq!(cfg.features, Features { clipboard: true, speakers: true, mic: true });
    }

    #[test]
    fn audio_defaults_and_parses() {
        let cfg: Config = toml::from_str("name = \"mac\"\n").unwrap();
        assert_eq!(
            cfg.audio,
            Audio { speakers_mode: Mode::Manual, mic_mode: Mode::Auto, call_guard: true, ..Audio::default() }
        );
        let cfg: Config =
            toml::from_str("name = \"mac\"\n[audio]\nspeakers_mode = \"auto\"\ncall_guard = false\n").unwrap();
        assert_eq!(
            (cfg.audio.speakers_mode, cfg.audio.mic_mode, cfg.audio.call_guard),
            (Mode::Auto, Mode::Auto, false)
        );
        assert!(toml::from_str::<Config>("name = \"mac\"\n[audio]\nmic_mode = \"sometimes\"\n").is_err());
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[audio]") && text.contains("speakers_mode = \"auto\""), "{text}");
    }

    #[test]
    fn clipboard_history_size_defaults_and_parses() {
        let cfg: Config = toml::from_str("name = \"mac\"\n").unwrap();
        assert_eq!(cfg.clipboard.history, 50);
        let cfg: Config = toml::from_str("name = \"mac\"\n[clipboard]\nhistory = 0\n").unwrap();
        assert_eq!(cfg.clipboard.history, 0);
        // Written back with the rest of the config.
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[clipboard]") && text.contains("history = 0"), "{text}");
    }

    #[test]
    fn audio_call_ignore_defaults_and_parses() {
        let cfg: Config = toml::from_str("name = \"mac\"\n").unwrap();
        assert!(cfg.audio.call_ignore.is_empty() && cfg.audio.call_apps.is_empty());
        let cfg: Config =
            toml::from_str("name = \"mac\"\n[audio]\ncall_ignore = [\"Superwhisper\", \"dictate\"]\n").unwrap();
        assert_eq!(cfg.audio.call_ignore, ["Superwhisper", "dictate"]);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[audio]") && text.contains("Superwhisper"), "{text}");
    }

    #[test]
    fn saving_makes_the_dir_and_the_file_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("seam");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg: Config = toml::from_str("name = \"mac\"\n").unwrap();
        cfg.save_to(&dir.join("config.toml")).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("config.toml")), 0o600);
        // A fresh nested dir is created private too.
        let nested = tmp.path().join("a/b");
        ensure_private_dir(&nested).unwrap();
        assert_eq!(mode(&nested), 0o700);
    }

    /// A damaged config.toml is an error, never a panic.
    #[test]
    fn random_config_text_never_panics() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid = br#"
name = "mac"
listen = "0.0.0.0:7461"
[features]
mic = true
[[peers]]
name = "linux-box"
fingerprint = "aa00000000000000000000000000000000000000000000000000000000000000"
addr = "192.0.2.5:7461"
edge = "right"
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut rng = Rng::new(4);
        for _ in 0..ROUNDS {
            let text = if rng.below(4) == 0 { rng.bytes(200) } else { rng.mutate(valid) };
            std::fs::write(&path, &text).unwrap();
            if let Ok(cfg) = Config::load_from(&path) {
                assert!(cfg.peers.iter().all(|p| p.fingerprint.len() == 64));
            }
        }
    }

    #[test]
    fn rejects_bad_fingerprint() {
        let cfg: Config = toml::from_str(
            r#"
            name = "mac"
            [[peers]]
            name = "x"
            fingerprint = "abc"
            "#,
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn parses_all_four_edges_and_seams_preserving_legacy_configs() {
        let cfg: Config = toml::from_str(
            r#"
            name = "mac"
            [[peers]]
            name = "linux-box"
            fingerprint = "aa00000000000000000000000000000000000000000000000000000000000000"
            addr = "192.0.2.5:7461"
            edge = "bottom"

            [[seams]]
            monitor = "cg:1111:2222:aaaa0001"
            monitor_name = "Ultrawide 40\""
            edge = "bottom"
            start = 0.25
            end = 0.75
            peer = "linux-box"
            peer_monitor = "HDMI-A-1"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.peers[0].edge, Some(Edge::Bottom));
        assert_eq!(cfg.seams.len(), 1);
        assert_eq!(cfg.seams[0].effective_peer_edge(), Edge::Top);
        assert_eq!((cfg.seams[0].peer_start, cfg.seams[0].peer_end), (0.0, 1.0));
        cfg.validate().unwrap();
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[[seams]]") && text.contains("start = 0.25"), "{text}");

        // Without seams, serialization omits [[seams]].
        let legacy: Config = toml::from_str("name = \"mac\"\n").unwrap();
        assert!(!toml::to_string_pretty(&legacy).unwrap().contains("[[seams]]"));
    }
}
