//! State shared by the daemon and the control API. The source and sink update
//! it (connections, focus); the control API reads it and changes features,
//! peers and focus through it. Features live in one `watch` the daemon owns,
//! so a toggle reaches every running channel at once.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use tokio::sync::watch;

use crate::audio::{AudioEnv, Routed};
use crate::calls::Calls;
use crate::clipboard::Clips;
use crate::config::{Audio, Config, Edge, Features, Mode, Peer};
use crate::features::Env;
use crate::layout::{Monitor, MonitorLayout, SeamRule, rule_status, validate_seams_with_displays};
use crate::net::{self, Allowed, Identity};
use crate::pair::Pairing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The machine whose keyboard and mouse are in use (macOS).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Source,
    /// The receiving machine (Linux).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Sink,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Source => "source",
            Role::Sink => "sink",
        }
    }
}

/// What a peer edit changes right away and what needs a restart.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PeerChange {
    pub restart_required: bool,
}

struct Live {
    audio: bool,
    input: bool,
    fingerprint: String,
    conn: quinn::Connection,
}

struct Inner {
    cfg: Config,
    live: Vec<Live>,
    /// The peer that currently receives the keyboard and mouse.
    focus: Option<String>,
    receiving: Option<String>,
    /// Set while an app holds Secure Event Input (Mac source only).
    secure_input: Option<crate::secure_input::Holder>,
    /// An edge hit was refused while this holder had secure input.
    secure_blocked: bool,
    /// Online local displays on this machine.
    local_displays: Vec<Monitor>,
    /// Latest monitor layout reported by each connected peer (by lowercase fingerprint).
    peer_monitors: HashMap<String, MonitorLayout>,
}

pub struct Daemon {
    pub role: Role,
    pub fingerprint: String,
    /// False for `run --no-input`: nothing is captured or replayed.
    pub input: bool,
    config_path: PathBuf,
    /// Fingerprints the TLS layer accepts. Kept in step with the config.
    allowed: Allowed,
    identity: OnceLock<Arc<Identity>>,
    /// The pairing window and its current state.
    pub pair: Pairing,
    /// Recent clipboard items, from this machine and its peers.
    pub clips: Arc<Clips>,
    /// Call state here and on the peer.
    pub calls: Calls,
    inner: Mutex<Inner>,
    features: watch::Sender<Features>,
    audio: watch::Sender<Audio>,
    /// Live peers + seams snapshot for the source's edge router.
    routing: watch::Sender<(Vec<Peer>, Vec<SeamRule>)>,
    /// What the Mac's audio channels are routing right now.
    routed: Arc<watch::Sender<Routed>>,
    remote: watch::Sender<bool>,
    force_local: watch::Sender<u64>,
    /// Bumped on every change a client can see, except latency.
    changed: watch::Sender<u64>,
}

/// Marks a peer connected while it lives.
pub struct ConnGuard {
    daemon: Arc<Daemon>,
    fingerprint: String,
    stable_id: usize,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut g = self.daemon.lock();
        let before = g.live.len();
        g.live.retain(|l| !(l.fingerprint == self.fingerprint && l.conn.stable_id() == self.stable_id));
        let gone = g.live.len() != before;
        if gone && !g.live.iter().any(|l| l.fingerprint == self.fingerprint) {
            g.peer_monitors.remove(&self.fingerprint);
        }
        drop(g);
        if gone {
            self.daemon.bump();
        }
    }
}

impl Daemon {
    pub fn new(role: Role, cfg: Config, fingerprint: String, input: bool, config_path: PathBuf) -> Arc<Self> {
        let routing_init = (cfg.peers.clone(), cfg.seams.clone());
        Arc::new(Self {
            role,
            fingerprint,
            input,
            config_path,
            allowed: net::allowed_from(&cfg),
            identity: OnceLock::new(),
            pair: Pairing::new(),
            clips: Clips::new(cfg.clipboard.history, &cfg.name),
            calls: Calls::new(),
            features: watch::channel(cfg.features).0,
            audio: watch::channel(cfg.audio.clone()).0,
            routing: watch::channel(routing_init).0,
            routed: Arc::new(watch::channel(Routed::default()).0),
            remote: watch::channel(false).0,
            force_local: watch::channel(0).0,
            changed: watch::channel(0).0,
            inner: Mutex::new(Inner {
                cfg,
                live: Vec::new(),
                focus: None,
                receiving: None,
                secure_input: None,
                secure_blocked: false,
                local_displays: Vec::new(),
                peer_monitors: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// What the channels read: live features and whether focus is remote.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn env(&self) -> Env {
        Env {
            features: self.features.subscribe(),
            remote_active: self.remote.subscribe(),
            clips: self.clips.clone(),
            audio: self.audio_env(),
            calls: self.calls.clone(),
        }
    }

    /// The live `[audio]` settings and the routing report channels publish to.
    pub fn audio_env(&self) -> AudioEnv {
        AudioEnv { settings: self.audio.subscribe(), routed: self.routed.clone() }
    }

    /// Fires when a channel starts or stops routing, so clients can be told.
    pub fn routed_changes(&self) -> watch::Receiver<Routed> {
        self.routed.subscribe()
    }

    /// The `audio` object of `status` and the `audio` event: the modes, what
    /// the Mac is routing now, and (as detection lands) call state.
    pub fn audio_status(&self) -> Value {
        let audio = self.audio.borrow().clone();
        let routed = *self.routed.borrow();
        // True while the call guard freezes at least one auto channel. Only
        // the source decides routing, so the sink never reports a hold.
        let feat = *self.features.borrow();
        let auto_on =
            (audio.speakers_mode == Mode::Auto && feat.speakers) || (audio.mic_mode == Mode::Auto && feat.mic);
        let held = self.role == Role::Source && auto_on && crate::audio::call_held(&audio, &self.calls);
        json!({
            "speakers_mode": audio.speakers_mode,
            "mic_mode": audio.mic_mode,
            "call_guard": audio.call_guard,
            "speakers_routed": routed.speakers,
            "mic_routed": routed.mic,
            "held": held,
            "call": { "local": self.calls.local_now().json(), "peer": self.calls.peer_now().json() },
        })
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn features(&self) -> watch::Receiver<Features> {
        self.features.subscribe()
    }

    /// Starts call detection and makes clients see its changes. Call once
    /// from the running daemon, inside the runtime.
    pub fn start_calls(self: &Arc<Self>) {
        let (ignore, apps) = {
            let g = self.lock();
            (g.cfg.audio.call_ignore.clone(), g.cfg.audio.call_apps.clone())
        };
        self.calls.start_detector(ignore, apps);
        let (d, mut local, mut peer) = (self.clone(), self.calls.local(), self.calls.peer());
        tokio::spawn(async move {
            loop {
                tokio::select! { r = local.changed() => { if r.is_err() { break } }, r = peer.changed() => { if r.is_err() { break } } }
                d.bump();
            }
        });
    }

    /// Tells subscribers something changed (tests set call state directly).
    #[cfg(test)]
    pub fn bump_for_test(&self) {
        self.bump();
    }

    /// Fires on every client-visible change.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The live set of trusted fingerprints, for the TLS verifiers.
    pub fn allowed(&self) -> Allowed {
        self.allowed.clone()
    }

    /// Gives the daemon its own identity, which pairing needs.
    pub fn set_identity(&self, id: Identity) {
        let _ = self.identity.set(Arc::new(id));
    }

    pub fn identity(&self) -> Result<Arc<Identity>> {
        self.identity.get().cloned().context("this daemon has no identity loaded")
    }

    pub fn name(&self) -> String {
        self.lock().cfg.name.clone()
    }

    /// Where this machine listens for peers.
    pub fn listen_addr(&self) -> SocketAddr {
        self.lock().cfg.listen
    }

    #[cfg(target_os = "macos")]
    pub fn displays(&self) -> Vec<Monitor> {
        self.lock().local_displays.clone()
    }

    /// Subscribes to live peer + seam routing updates.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn routing_changes(&self) -> watch::Receiver<(Vec<Peer>, Vec<SeamRule>)> {
        self.routing.subscribe()
    }

    #[cfg(test)]
    pub fn routing_snapshot(&self) -> (Vec<Peer>, Vec<SeamRule>) {
        self.routing.borrow().clone()
    }

    /// Updates this machine's online display list (reported in `status.displays`).
    pub fn set_local_displays(&self, displays: Vec<Monitor>) {
        let mut g = self.lock();
        if g.local_displays != displays {
            g.local_displays = displays;
            drop(g);
            self.bump();
        }
    }

    /// Records the latest monitor layout reported by a connected peer.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn set_peer_monitors(&self, fingerprint: &str, layout: MonitorLayout) {
        let fp = fingerprint.to_ascii_lowercase();
        let mut g = self.lock();
        if g.peer_monitors.get(&fp) != Some(&layout) {
            g.peer_monitors.insert(fp, layout);
            drop(g);
            self.bump();
        }
    }

    /// Replaces the configured `[[seams]]` rules live and persists them to config.toml.
    pub fn set_seams(&self, seams: Vec<SeamRule>) -> Result<Vec<SeamRule>> {
        let displays = self.lock().local_displays.clone();
        let cfg = self.edit_config(|cfg| {
            validate_seams_with_displays(&seams, &cfg.peers, &displays)?;
            cfg.seams = seams;
            Ok(())
        })?;
        self.bump();
        Ok(cfg.seams)
    }

    /// A peer's current config, or None once it was removed.
    pub fn peer(&self, name: &str) -> Option<Peer> {
        self.lock().cfg.peers.iter().find(|p| p.name == name).cloned()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn peer_name(&self, fingerprint: &str) -> Option<String> {
        self.lock().cfg.peer_by_fingerprint(fingerprint).map(|p| p.name.clone())
    }

    /// Records a live connection. Keep the guard for as long as it lives.
    pub fn connected(
        self: &Arc<Self>,
        fingerprint: &str,
        conn: quinn::Connection,
        audio: bool,
        input: bool,
    ) -> ConnGuard {
        let fingerprint = fingerprint.to_ascii_lowercase();
        let stable_id = conn.stable_id();
        self.lock().live.push(Live { fingerprint: fingerprint.clone(), conn, audio, input });
        self.bump();
        ConnGuard { daemon: self.clone(), fingerprint, stable_id }
    }

    /// Records that `peer` now holds (`remote`) or gave back the keyboard and mouse.
    pub fn set_focus(&self, peer: &str, remote: bool) {
        {
            let mut g = self.lock();
            if remote {
                g.focus = Some(peer.to_string());
            } else if g.focus.as_deref() == Some(peer) {
                g.focus = None;
            }
            self.remote.send_replace(g.focus.is_some());
        }
        self.bump();
    }

    #[cfg(target_os = "macos")]
    pub fn receiving(&self, peer: Option<String>) {
        self.lock().receiving = peer;
        self.bump();
    }

    /// Records whether an app holds Secure Event Input, and which one.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn set_secure_input(&self, holder: Option<crate::secure_input::Holder>) {
        let mut g = self.lock();
        if g.secure_input != holder {
            g.secure_blocked = false;
        }
        g.secure_input = holder;
        drop(g);
        self.bump();
    }

    /// Records that an edge hit was refused for secure input. Only the first
    /// one per holder changes the status.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn note_secure_blocked(&self) {
        let mut g = self.lock();
        if g.secure_input.is_none() || g.secure_blocked {
            return;
        }
        g.secure_blocked = true;
        drop(g);
        self.bump();
    }

    /// Subscribes to force-local requests. The source or sink acts on each.
    pub fn force_local_requests(&self) -> watch::Receiver<u64> {
        self.force_local.subscribe()
    }

    /// Asks the daemon to take input back. Returns whether focus was remote.
    pub fn force_local(&self) -> bool {
        let was_remote = {
            let g = self.lock();
            g.focus.is_some() || g.receiving.is_some()
        };
        self.force_local.send_modify(|n| *n += 1);
        was_remote
    }

    /// Turns a channel on or off now and saves it to config.toml.
    /// `feature` is a key of `[features]`.
    pub fn set_feature(&self, feature: &str, enabled: bool) -> Result<Features> {
        // Flip only this key on the config as read from disk, under the
        // lock, so concurrent toggles of different features both survive.
        let cfg = self.edit_config(|cfg| {
            let mut value = serde_json::to_value(cfg.features)?;
            let map = value.as_object_mut().context("features are not a map")?;
            if !map.contains_key(feature) {
                let known: Vec<&str> = map.keys().map(String::as_str).collect();
                bail!("unknown feature {feature:?}; known: {}", known.join(", "));
            }
            map.insert(feature.to_string(), Value::Bool(enabled));
            cfg.features = serde_json::from_value(value)?;
            Ok(())
        })?;
        self.bump();
        Ok(cfg.features)
    }

    /// Changes `[audio]` now and saves it to config.toml. `patch` holds any
    /// subset of the `[audio]` keys; other keys on disk are kept.
    pub fn set_audio(&self, patch: &serde_json::Map<String, Value>) -> Result<Audio> {
        let cfg = self.edit_config(|cfg| {
            let mut value = serde_json::to_value(&cfg.audio)?;
            let map = value.as_object_mut().context("audio is not a map")?;
            for (key, new) in patch {
                if !map.contains_key(key) {
                    let known: Vec<&str> = map.keys().map(String::as_str).collect();
                    bail!("unknown audio setting {key:?}; known: {}", known.join(", "));
                }
                map.insert(key.clone(), new.clone());
            }
            cfg.audio = serde_json::from_value(value).context("invalid audio setting")?;
            Ok(())
        })?;
        self.bump();
        Ok(cfg.audio)
    }

    /// Removes a peer from config.toml and cuts its connection. Its key stops
    /// being accepted at the next handshake.
    pub fn peer_remove(&self, name: &str) -> Result<()> {
        if self.peer(name).is_none() {
            bail!("no peer named {name:?}");
        }
        let fp = self.peer(name).map(|p| p.fingerprint.to_ascii_lowercase()).unwrap_or_default();
        self.edit_config(|cfg| {
            cfg.peers.retain(|p| p.name != name);
            cfg.seams.retain(|s| s.peer != name);
            Ok(())
        })?;
        let cut: Vec<quinn::Connection> =
            self.lock().live.iter().filter(|l| l.fingerprint == fp).map(|l| l.conn.clone()).collect();
        for c in cut {
            c.close(2u32.into(), b"peer removed");
        }
        self.bump();
        Ok(())
    }

    /// The name a paired peer would be saved under, and whether it replaces
    /// an existing peer with the same key. A name used by a different key
    /// gets a numeric suffix, so pairing never overwrites another peer.
    pub fn pair_preview(&self, base: &str, fingerprint: &str) -> (String, bool) {
        let g = self.lock();
        let replaces = g.cfg.peer_by_fingerprint(fingerprint).is_some();
        (unique_name(&g.cfg.peers, base, fingerprint), replaces)
    }

    /// Adds a peer that just passed pairing and trusts its key from the next
    /// handshake on. A peer with the same key is replaced; a different peer
    /// with the same name is kept and the new one gets a suffix. Returns the
    /// name it was saved under.
    pub fn peer_pair(&self, peer: Peer) -> Result<String> {
        let fp = peer.fingerprint.to_ascii_lowercase();
        let mut saved = String::new();
        self.edit_config(|cfg| {
            // Pairing again as the accepting side must not wipe the address
            // and edge saved for this key earlier.
            let old = cfg.peers.iter().find(|p| p.fingerprint.eq_ignore_ascii_case(&fp)).cloned();
            cfg.peers.retain(|p| !p.fingerprint.eq_ignore_ascii_case(&fp));
            saved = unique_name(&cfg.peers, &peer.name, &fp);
            if let Some(old_name) = old.as_ref().map(|o| &o.name)
                && old_name != &saved
            {
                for s in &mut cfg.seams {
                    if &s.peer == old_name {
                        s.peer = saved.clone();
                    }
                }
            }
            let allow_control = old.as_ref().is_some_and(|p| p.allow_control);
            let (addr, edge) =
                (peer.addr.or(old.as_ref().and_then(|o| o.addr)), peer.edge.or(old.and_then(|o| o.edge)));
            cfg.peers.push(Peer { allow_control, name: saved.clone(), fingerprint: fp.clone(), addr, edge });
            Ok(())
        })?;
        self.bump();
        Ok(saved)
    }

    /// Changes a peer's dial address and screen edge. `None` leaves a field
    /// alone; `Some(None)` clears it. Both address and edge apply live.
    pub fn peer_update(
        &self,
        name: &str,
        addr: Option<Option<SocketAddr>>,
        edge: Option<Option<Edge>>,
        control: Option<(&str, bool)>,
    ) -> Result<PeerChange> {
        if self.peer(name).is_none() {
            bail!("no peer named {name:?}");
        }
        self.edit_config(|cfg| {
            let Some(p) = cfg.peers.iter_mut().find(|p| p.name == name) else {
                bail!("no peer named {name:?}");
            };
            if let Some(a) = addr {
                p.addr = a;
            }
            if let Some(e) = edge {
                p.edge = e;
            }
            if let Some((key, allow)) = control {
                if !p.fingerprint.eq_ignore_ascii_case(key) {
                    bail!("peer identity changed");
                }
                for alias in cfg.peers.iter_mut().filter(|p| p.fingerprint.eq_ignore_ascii_case(key)) {
                    alias.allow_control = allow;
                }
            }
            Ok(())
        })?;
        self.bump();
        Ok(PeerChange { restart_required: false })
    }

    /// Applies `f` to the config on disk (keeping edits made by other tools),
    /// saves it, and keeps the in-memory copy and the feature watch in step,
    /// all under the lock. A config file that exists but does not parse is
    /// an error: overwriting it would throw away the user's edit.
    fn edit_config(&self, f: impl FnOnce(&mut Config) -> Result<()>) -> Result<Config> {
        let mut g = self.lock();
        let mut disk = if self.config_path.exists() { Config::load_from(&self.config_path)? } else { g.cfg.clone() };
        f(&mut disk)?;
        disk.validate()?;
        disk.save_to(&self.config_path)?;
        self.features.send_replace(disk.features);
        self.audio.send_replace(disk.audio.clone());
        self.routing.send_replace((disk.peers.clone(), disk.seams.clone()));
        *self.allowed.write().unwrap_or_else(PoisonError::into_inner) =
            disk.peers.iter().map(|p| p.fingerprint.to_ascii_lowercase()).collect();
        g.cfg = disk.clone();
        Ok(disk)
    }

    /// Everything a client shows. Latency is read live from the connections.
    pub fn status(&self) -> Value {
        let g = self.lock();
        let peers: Vec<Value> = g
            .cfg
            .peers
            .iter()
            .map(|p| {
                let fp_lc = p.fingerprint.to_ascii_lowercase();
                let live = g.live.iter().rev().find(|l| l.fingerprint == fp_lc);
                let monitors = g.peer_monitors.get(&fp_lc).map(|l| l.monitors.as_slice()).unwrap_or(&[]);
                json!({
                    "name": p.name,
                    "fingerprint": p.fingerprint,
                    "addr": p.addr,
                    "edge": p.edge,
                    "connected": live.is_some(),
                    "audio_peer": live.is_some_and(|l| l.audio),
                    "allow_control": p.allow_control,
                    "accepts_input": live.map(|l| l.input),
                    "remote_addr": live.map(|l| l.conn.remote_address()),
                    "latency_ms": live.map(|l| (l.conn.rtt().as_secs_f64() * 1000.0).round()),
                    "monitors": monitors,
                })
            })
            .collect();
        let seams: Vec<Value> = g
            .cfg
            .seams
            .iter()
            .map(|s| {
                let peer_fp = g.cfg.peers.iter().find(|p| p.name == s.peer).map(|p| p.fingerprint.to_ascii_lowercase());
                let connected = peer_fp.as_deref().is_some_and(|fp| g.live.iter().any(|l| l.fingerprint == fp));
                let peer_layout = peer_fp.as_deref().and_then(|fp| g.peer_monitors.get(fp));
                let st = if peer_fp.as_ref().is_some_and(|fp| g.live.iter().any(|l| &l.fingerprint == fp && !l.input)) {
                    crate::layout::SeamStatus::InputOff
                } else {
                    rule_status(s, &g.local_displays, connected, peer_layout)
                };
                json!({
                    "monitor": s.monitor,
                    "monitor_name": s.monitor_name,
                    "edge": s.edge,
                    "start": s.start,
                    "end": s.end,
                    "peer": s.peer,
                    "peer_monitor": s.peer_monitor,
                    "peer_monitor_name": s.peer_monitor_name,
                    "peer_edge": s.effective_peer_edge(),
                    "peer_start": s.peer_start,
                    "peer_end": s.peer_end,
                    "active": st.is_active(),
                    "status": st,
                })
            })
            .collect();
        let focus = match &g.focus {
            Some(p) => json!({ "where": "remote", "peer": p }),
            None => json!({ "where": "local", "peer": null }),
        };
        let secure_input = json!({
            "active": g.secure_input.is_some(),
            "app": g.secure_input.as_ref().and_then(|h| h.app.as_deref()),
            "blocked": g.secure_blocked,
        });
        json!({
            "name": g.cfg.name,
            "fingerprint": self.fingerprint,
            "role": self.role.as_str(),
            "input": self.input,
            "displays": g.local_displays,
            "peers": peers,
            "seams": seams,
            "focus": focus,
            "receiving_from": g.receiving,
            "secure_input": secure_input,
            "features": *self.features.borrow(),
            "audio": self.audio_status(),
            "permissions": permissions(),
        })
    }
}

fn unique_name(peers: &[Peer], base: &str, fingerprint: &str) -> String {
    let taken = |n: &str| peers.iter().any(|p| p.name == n && !p.fingerprint.eq_ignore_ascii_case(fingerprint));
    if !taken(base) {
        return base.to_string();
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !taken(n)).unwrap_or_else(|| base.to_string())
}

/// OS permissions a client may need to prompt for. Only keys that apply on
/// this platform appear. Microphone status is not reported yet.
fn permissions() -> Value {
    #[cfg(target_os = "macos")]
    return json!({ "accessibility": crate::macos::accessibility_granted() });
    #[cfg(not(target_os = "macos"))]
    json!({})
}

#[cfg(test)]
pub mod testing {
    use super::*;

    pub fn daemon(dir: &std::path::Path, peers: Vec<Peer>) -> Arc<Daemon> {
        let cfg = Config {
            name: "mac".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers,
            seams: vec![],
        };
        let path = dir.join("config.toml");
        cfg.save_to(&path).unwrap();
        Daemon::new(Role::Source, cfg, "ab".repeat(32), true, path)
    }

    pub fn peer(name: &str) -> Peer {
        Peer {
            allow_control: false,
            name: name.into(),
            fingerprint: "cd".repeat(32),
            addr: Some("192.0.2.2:7461".parse().unwrap()),
            edge: Some(Edge::Right),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn feature_toggle_reaches_watchers_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![]);
        let rx = d.features();
        assert!(!rx.borrow().mic);
        let f = d.set_feature("mic", true).unwrap();
        assert!(f.mic);
        assert!(rx.borrow().mic, "running channels see the change");
        assert!(Config::load_from(&dir.path().join("config.toml")).unwrap().features.mic);
        assert!(d.set_feature("teleport", true).unwrap_err().to_string().contains("unknown feature"));
    }

    #[test]
    fn audio_settings_reach_watchers_and_config_and_keep_other_keys() {
        use crate::config::Mode;
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let path = dir.path().join("config.toml");
        let rx = d.audio_env().settings;
        assert_eq!((rx.borrow().speakers_mode, rx.borrow().mic_mode), (Mode::Manual, Mode::Auto));
        let patch = |v: serde_json::Value| v.as_object().unwrap().clone();
        let a = d.set_audio(&patch(json!({ "speakers_mode": "auto" }))).unwrap();
        assert_eq!(a.speakers_mode, Mode::Auto);
        assert_eq!(rx.borrow().speakers_mode, Mode::Auto);
        d.set_audio(&patch(json!({ "call_guard": false }))).unwrap();
        let disk = Config::load_from(&path).unwrap();
        assert_eq!(
            (disk.audio.speakers_mode, disk.audio.mic_mode, disk.audio.call_guard),
            (Mode::Auto, Mode::Auto, false)
        );
        assert_eq!(disk.peers.len(), 1, "the rest of the config is kept");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[audio]") && text.contains("speakers_mode = \"auto\""), "{text}");
        // Bad input names the valid choices and changes nothing.
        let e = d.set_audio(&patch(json!({ "mic_mode": "loud" }))).unwrap_err();
        assert!(format!("{e:#}").contains("manual"), "{e:#}");
        let e = d.set_audio(&patch(json!({ "nope": true }))).unwrap_err().to_string();
        assert!(e.contains("speakers_mode") && e.contains("mic_mode") && e.contains("call_guard"), "{e}");
        assert_eq!(rx.borrow().mic_mode, Mode::Auto);
        // A hand edit of an unrelated section survives a set.
        let mut disk = Config::load_from(&path).unwrap();
        disk.features.mic = true;
        disk.save_to(&path).unwrap();
        d.set_audio(&patch(json!({ "mic_mode": "manual" }))).unwrap();
        assert!(Config::load_from(&path).unwrap().features.mic);
        assert!(d.features().borrow().mic);
    }

    #[test]
    fn toggles_keep_each_other_and_a_broken_config_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![]);
        let path = dir.path().join("config.toml");
        // Another tool turns mic on behind the daemon's back.
        let mut disk = Config::load_from(&path).unwrap();
        disk.features.mic = true;
        disk.save_to(&path).unwrap();
        d.set_feature("clipboard", false).unwrap();
        let f = Config::load_from(&path).unwrap().features;
        assert!(f.mic && !f.clipboard, "only the toggled key changes: {f:?}");
        assert!(d.features().borrow().mic, "the watch matches the file");

        std::fs::write(&path, "name = [unterminated").unwrap();
        assert!(d.set_feature("speakers", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "name = [unterminated");
    }

    #[test]
    fn focus_and_force_local_are_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let env = d.env();
        let mut reqs = d.force_local_requests();
        assert!(!d.force_local(), "nothing to release while local");
        assert!(reqs.has_changed().unwrap());
        reqs.mark_unchanged();
        d.set_focus("linux-box", true);
        assert!(*env.remote_active.borrow());
        assert_eq!(d.status()["focus"], json!({ "where": "remote", "peer": "linux-box" }));
        assert!(d.force_local());
        assert!(reqs.has_changed().unwrap());
        d.set_focus("linux-box", false);
        assert!(!*env.remote_active.borrow());
        assert_eq!(d.status()["focus"]["where"], "local");
    }

    #[test]
    fn secure_input_shows_in_status() {
        use crate::secure_input::Holder;
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let mut changes = d.changes();
        changes.mark_unchanged();
        assert_eq!(d.status()["secure_input"], json!({ "active": false, "app": null, "blocked": false }));
        d.set_secure_input(Some(Holder { app: Some("Terminal".into()) }));
        assert!(changes.has_changed().unwrap());
        assert_eq!(d.status()["secure_input"], json!({ "active": true, "app": "Terminal", "blocked": false }));
        d.note_secure_blocked();
        assert_eq!(d.status()["secure_input"]["blocked"], true);
        d.set_secure_input(Some(Holder { app: Some("Terminal".into()) }));
        assert_eq!(d.status()["secure_input"]["blocked"], true, "same holder: still the same episode");
        d.set_secure_input(Some(Holder::default()));
        assert_eq!(d.status()["secure_input"]["blocked"], false, "a new holder starts over");
        assert_eq!(d.status()["secure_input"], json!({ "active": true, "app": null, "blocked": false }));
        d.set_secure_input(None);
        assert_eq!(d.status()["secure_input"]["active"], false);
        d.note_secure_blocked();
        assert_eq!(d.status()["secure_input"]["blocked"], false, "nothing to block while off");
    }

    #[test]
    fn incoming_control_follows_the_pinned_key_across_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("first"), peer("other")]);
        let fp = &"CD".repeat(32);
        assert!(d.peer_update("other", None, None, Some(("wrong", true))).is_err());
        assert!(!d.peer("other").unwrap().allow_control);
        d.peer_update("other", None, None, Some((fp, true))).unwrap();
        assert!(d.peer("first").unwrap().allow_control);
        d.peer_update("first", None, None, Some((fp, false))).unwrap();
        let saved = Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert!(saved.peers.iter().all(|p| !p.allow_control));
    }

    #[test]
    fn peer_edits_persist() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let c = d.peer_update("linux-box", Some(Some("192.0.2.9:7461".parse().unwrap())), None, None).unwrap();
        assert!(!c.restart_required);
        let c = d.peer_update("linux-box", None, Some(Some(Edge::Left)), None).unwrap();
        assert!(!c.restart_required);
        let c = d.peer_update("linux-box", Some(None), None, None).unwrap();
        assert!(!c.restart_required);
        let on_disk = Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert_eq!(on_disk.peers[0].edge, Some(Edge::Left));
        assert_eq!(on_disk.peers[0].addr, None);
        assert!(d.peer_update("nope", None, None, None).is_err());
        d.peer_remove("linux-box").unwrap();
        assert!(d.peer("linux-box").is_none());
        assert!(Config::load_from(&dir.path().join("config.toml")).unwrap().peers.is_empty());
        assert!(d.peer_remove("linux-box").is_err());
    }

    #[test]
    fn pairing_never_overwrites_another_peer_with_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let other = |fp: &str| Peer {
            allow_control: false,
            name: "linux-box".into(),
            fingerprint: fp.repeat(32),
            addr: None,
            edge: None,
        };
        assert_eq!(d.pair_preview("linux-box", &"ee".repeat(32)), ("linux-box-2".into(), false));
        assert_eq!(d.peer_pair(other("ee")).unwrap(), "linux-box-2");
        assert_eq!(d.peer_pair(other("ff")).unwrap(), "linux-box-3");
        // The original is untouched; pairing the same key again replaces it.
        assert_eq!(d.peer("linux-box").unwrap().fingerprint, "cd".repeat(32));
        assert_eq!(d.pair_preview("linux-box", &"ee".repeat(32)), ("linux-box-2".into(), true));
        assert_eq!(d.peer_pair(other("ee")).unwrap(), "linux-box-2");
        // Re-pairing a key with no address keeps the address and edge it had.
        let kept = d.peer_pair(Peer { fingerprint: "cd".repeat(32), ..other("cd") }).unwrap();
        assert_eq!(kept, "linux-box");
        let p = d.peer("linux-box").unwrap();
        assert_eq!((p.addr, p.edge), (Some("192.0.2.2:7461".parse().unwrap()), Some(Edge::Right)));
        assert_eq!(d.status()["peers"].as_array().unwrap().len(), 3);
        assert!(d.allowed().read().unwrap().contains(&"ee".repeat(32)));

        // Re-pairing a peer under a new name rewrites its seams so validation succeeds.
        d.set_seams(vec![crate::layout::SeamRule {
            monitor: "main".into(),
            monitor_name: None,
            edge: Edge::Bottom,
            start: 0.25,
            end: 0.75,
            peer: "linux-box".into(),
            peer_monitor: None,
            peer_monitor_name: None,
            peer_edge: Some(Edge::Top),
            peer_start: 0.0,
            peer_end: 1.0,
        }])
        .unwrap();
        let renamed = d
            .peer_pair(Peer {
                allow_control: false,
                name: "workstation".into(),
                fingerprint: "cd".repeat(32),
                addr: None,
                edge: None,
            })
            .unwrap();
        assert_eq!(renamed, "workstation");
        let on_disk = Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert_eq!(on_disk.seams[0].peer, "workstation");
    }

    #[tokio::test]
    async fn connected_peers_report_latency_and_remove_cuts_them() {
        let dir = tempfile::tempdir().unwrap();
        let (dial, accept) = crate::net::testing::connected_pair().await;
        let mut p = peer("linux-box");
        p.fingerprint = crate::net::peer_fingerprint(&dial).unwrap();
        let d = daemon(dir.path(), vec![p.clone()]);
        let mut changes = d.changes();
        changes.mark_unchanged();
        let guard = d.connected(&p.fingerprint, dial.clone(), true, true);
        assert!(changes.has_changed().unwrap());
        let s = d.status();
        assert_eq!(s["peers"][0]["connected"], true);
        assert!(s["peers"][0]["latency_ms"].is_number());
        d.peer_remove("linux-box").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), accept.closed()).await.expect("peer was cut");
        drop(guard);
    }

    #[tokio::test]
    async fn dropping_the_guard_marks_disconnected() {
        let dir = tempfile::tempdir().unwrap();
        let (dial, _accept) = crate::net::testing::connected_pair().await;
        let mut p = peer("linux-box");
        p.fingerprint = crate::net::peer_fingerprint(&dial).unwrap();
        let d = daemon(dir.path(), vec![p.clone()]);
        let g = d.connected(&p.fingerprint, dial, true, true);
        assert_eq!(d.status()["peers"][0]["connected"], true);
        drop(g);
        assert_eq!(d.status()["peers"][0]["connected"], false);
    }
}
