//! The receiving machine's virtual mic and its default-input routing, ported
//! from Lan Mic's `route.rs`. Rules (docs/DESIGN.md section 7):
//!
//! 1. Only real PCM activates the route (the caller decides; see `engine`).
//! 2. The default input is saved before it is switched, and the saved state is
//!    written atomically to a file (0600) so a crash can be recovered at start.
//! 3. The user's manual choice wins: restore only while our source is still
//!    the default, and move only streams still sitting on our source.
//! 4. Recording streams already on the old default move to our source once on
//!    activate (Chromium caches the old default), then are left alone.
//!
//! All `pactl` access goes through the `Pulse` trait, so tests drive a fake
//! audio system and never touch a real default.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use tracing::{error, info, warn};

/// The virtual source apps record from. Its description is "Seam mic".
pub const SOURCE: &str = "seam_mic";
/// The null sink the received PCM plays into. `SOURCE` remaps its monitor.
pub const SINK: &str = "seam_mic_sink";
const STATE_FILE: &str = "mic-route.toml";
/// A restore that keeps failing is given up after this many tries, with a
/// loud log, so the state file does not pin a dead route forever.
const MAX_RESTORE_FAILURES: u32 = 5;

/// State files with a live owner in this process. Two routes (two peers, or a
/// reconnect overlap) must never share one file.
static OWNED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A PulseAudio-compatible control connection. `pactl` on real machines.
pub trait Pulse {
    fn call(&mut self, args: &[&str]) -> Result<String>;
}

/// `pactl`, with a 4 second cap so a hung server cannot stall a task forever.
#[derive(Clone, Copy)]
pub struct Pactl;

impl Pulse for Pactl {
    fn call(&mut self, args: &[&str]) -> Result<String> {
        let out = Command::new("timeout")
            .args(["4", "pactl"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("running pactl")?;
        if !out.status.success() {
            bail!("pactl {args:?}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

/// What a crash needs to put things back.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    /// The default input before we switched. `None` when ours was already default.
    #[serde(default)]
    previous: Option<String>,
    /// Recording stream index to the source it was on before we moved it.
    #[serde(default)]
    moved: BTreeMap<String, String>,
}

pub struct Route<P: Pulse> {
    pub pulse: P,
    /// False while the route is idle. In no-switch mode it still flips, so the
    /// callers' logic is the same, but nothing is sent to the audio system.
    pub active: bool,
    switch: bool,
    saved: Saved,
    path: Option<PathBuf>,
    /// This route holds `path` in `OWNED`.
    owns: bool,
    restore_failures: u32,
    observed: HashSet<String>,
}

fn rows(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| l.split('\t').collect())
}

impl<P: Pulse> Route<P> {
    /// `switch` false is the test mode (`SEAM_MIC_NO_DEFAULT=1`): the default
    /// input and recording streams are never touched. Only our own source is
    /// muted and unmuted.
    pub fn new(pulse: P, dir: Option<PathBuf>, switch: bool) -> Self {
        Self {
            pulse,
            active: false,
            switch,
            saved: Saved::default(),
            path: dir.map(|d| d.join(STATE_FILE)),
            owns: false,
            restore_failures: 0,
            observed: HashSet::new(),
        }
    }

    fn claim(&mut self) -> Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        if self.owns {
            return Ok(());
        }
        let mut owned = OWNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if owned.contains(p) {
            bail!("another mic route in this process owns {}", p.display());
        }
        owned.push(p.clone());
        self.owns = true;
        Ok(())
    }

    fn release(&mut self) {
        if self.owns
            && let Some(p) = &self.path
        {
            OWNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|q| q != p);
        }
        self.owns = false;
    }

    /// True while the audio system may still need restoring: the route is
    /// active, or a failed restore left saved state behind.
    pub fn pending(&self) -> bool {
        self.switch && (self.active || self.saved != Saved::default())
    }

    fn persist(&self) -> Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        if self.saved == Saved::default() {
            return match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = p.with_extension("tmp");
        write_private(&tmp, toml::to_string(&self.saved)?.as_bytes())?;
        std::fs::rename(tmp, p)?;
        Ok(())
    }

    fn sources(&mut self) -> Result<HashMap<String, String>> {
        let text = self.pulse.call(&["list", "short", "sources"])?;
        Ok(rows(&text).filter(|r| r.len() >= 2).map(|r| (r[0].to_owned(), r[1].to_owned())).collect())
    }

    /// (stream index, index of the source it records from)
    fn streams(&mut self) -> Result<Vec<(String, String)>> {
        let text = self.pulse.call(&["list", "short", "source-outputs"])?;
        Ok(rows(&text).filter(|r| r.len() >= 2).map(|r| (r[0].to_owned(), r[1].to_owned())).collect())
    }

    /// Makes the virtual source the default input. Call on the first real PCM.
    pub fn activate(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        if !self.switch {
            // Our own source is ours to unmute; nothing else is touched.
            self.pulse.call(&["set-source-mute", SOURCE, "0"])?;
            self.active = true;
            return Ok(());
        }
        self.claim()?;
        if let Err(e) = self.switch_default() {
            // Undo a half-done switch; the claim stays only if undoing fails.
            let _ = self.deactivate();
            return Err(e);
        }
        Ok(())
    }

    fn switch_default(&mut self) -> Result<()> {
        let previous = self.pulse.call(&["get-default-source"])?;
        if previous == SOURCE {
            warn!("mic: {SOURCE} was already the default input; there is nothing to restore");
        }
        // Persist before switching, so a crash right after never loses it.
        self.saved = Saved { previous: (previous != SOURCE).then_some(previous), moved: BTreeMap::new() };
        self.persist()?;
        self.pulse.call(&["set-default-source", SOURCE])?;
        self.pulse.call(&["set-source-mute", SOURCE, "0"])?;
        self.active = true;
        info!("mic: default input is now {SOURCE}");
        self.refresh()
    }

    /// Streams already on the old default move once; later manual moves and
    /// a manual default change are respected.
    pub fn refresh(&mut self) -> Result<()> {
        if !self.active || !self.switch {
            return Ok(());
        }
        let follow = self.pulse.call(&["get-default-source"])? == SOURCE;
        let names = self.sources()?;
        let streams = self.streams()?;
        self.observed.retain(|id| streams.iter().any(|(index, _)| index == id));
        for (index, source) in streams {
            if !self.observed.insert(index.clone()) || !follow {
                continue;
            }
            if let Some(current) = names.get(&source)
                && Some(current) == self.saved.previous.as_ref()
            {
                self.saved.moved.insert(index.clone(), current.clone());
                if let Err(e) = self.persist() {
                    warn!("mic: saving the route failed: {e:#}");
                }
                // One stream that cannot move must not fail the activation.
                if let Err(e) = self.pulse.call(&["move-source-output", &index, SOURCE]) {
                    warn!("mic: moving stream {index} failed: {e:#}");
                }
            }
        }
        Ok(())
    }

    /// Puts things back. Safe to call when idle.
    pub fn deactivate(&mut self) -> Result<()> {
        if !self.switch {
            if self.active {
                let _ = self.pulse.call(&["set-source-mute", SOURCE, "1"]);
            }
            self.active = false;
            return Ok(());
        }
        match self.restore() {
            Ok(()) => {}
            Err(e) => {
                self.restore_failures += 1;
                if self.restore_failures < MAX_RESTORE_FAILURES {
                    // Keep everything: the saved default, the file, `active`.
                    // The caller retries, and a restart recovers from the file.
                    return Err(e.context("restoring the default input failed; will retry"));
                }
                error!("mic: giving up restoring the default input after {} tries: {e:#}", self.restore_failures);
            }
        }
        self.active = false;
        self.saved = Saved::default();
        self.observed.clear();
        self.restore_failures = 0;
        let cleared = self.persist();
        self.release();
        cleared
    }

    fn restore(&mut self) -> Result<()> {
        let _ = self.pulse.call(&["set-source-mute", SOURCE, "1"]);
        let names = self.sources()?;
        let available: HashSet<&String> = names.values().collect();
        let fallback = self.saved.previous.clone().filter(|p| available.contains(p));
        for (index, source) in self.streams()? {
            let original = self.saved.moved.get(&index).filter(|s| available.contains(s));
            let target = original.or(fallback.as_ref());
            if names.get(&source).is_some_and(|s| s == SOURCE)
                && let Some(target) = target
            {
                let _ = self.pulse.call(&["move-source-output", &index, target]);
            }
        }
        if self.pulse.call(&["get-default-source"])? == SOURCE {
            match fallback {
                Some(previous) => {
                    self.pulse.call(&["set-default-source", &previous])?;
                    info!("mic: default input restored to {previous}");
                }
                None => {
                    // The user chose it, or the old default is gone. Never guess
                    // another device, but do not leave the default muted.
                    warn!("mic: {SOURCE} stays the default input with no saved device; leaving it unmuted");
                    self.pulse.call(&["set-source-mute", SOURCE, "0"])?;
                }
            }
        }
        Ok(())
    }

    /// Reads a state file left by a crash and undoes it. Call once at start.
    pub fn recover(&mut self) -> Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let Ok(text) = std::fs::read_to_string(p) else { return Ok(()) };
        warn!("mic: recovering a route left by a crashed run");
        self.saved = toml::from_str(&text).unwrap_or_default();
        self.deactivate()
    }
}

impl<P: Pulse> Drop for Route<P> {
    /// Connection tasks are aborted when a connection ends. Dropping the route
    /// then puts the default back.
    fn drop(&mut self) {
        if self.pending()
            && let Err(e) = self.deactivate()
        {
            warn!("mic: restoring the default input failed: {e:#}");
        }
    }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // create_new never follows a planted symlink; a leftover from a crash goes first.
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Creates the virtual sink and source if they are missing, muted. They stay
/// loaded after the daemon exits, as Lan Mic's do.
pub fn ensure_devices(pulse: &mut impl Pulse) -> Result<()> {
    let sinks = pulse.call(&["list", "short", "sinks"])?;
    if !rows(&sinks).any(|r| r.get(1) == Some(&SINK)) {
        pulse.call(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK}"),
            "rate=48000",
            "channels=1",
            "channel_map=mono",
            "sink_properties=device.description=SeamMicTransport node.virtual=true",
        ])?;
    }
    let sources = pulse.call(&["list", "short", "sources"])?;
    if !rows(&sources).any(|r| r.get(1) == Some(&SOURCE)) {
        pulse.call(&[
            "load-module",
            "module-remap-source",
            &format!("master={SINK}.monitor"),
            &format!("source_name={SOURCE}"),
            "channels=1",
            "channel_map=mono",
            // pactl joins these into one module argument string: a quoted value
            // with an escaped space is the only form that keeps "Seam mic" whole.
            r#"source_properties=device.description="Seam\ mic" node.virtual=true"#,
        ])?;
        // New source starts muted; the route unmutes it on activate.
        pulse.call(&["set-source-mute", SOURCE, "1"])?;
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// An in-memory audio system: sources 1 (local), 2 (ours), 3 (headset).
    #[derive(Clone)]
    pub struct Fake(pub Arc<Mutex<FakeState>>);

    pub struct FakeState {
        pub default: String,
        pub streams: HashMap<String, String>,
        pub muted: bool,
        pub calls: Vec<String>,
    }

    impl Fake {
        pub fn new() -> Self {
            Self(Arc::new(Mutex::new(FakeState {
                default: "local".into(),
                streams: HashMap::from([("10".into(), "1".into()), ("11".into(), "3".into())]),
                muted: true,
                calls: vec![],
            })))
        }
        pub fn default(&self) -> String {
            self.0.lock().unwrap().default.clone()
        }
        pub fn stream(&self, i: &str) -> String {
            self.0.lock().unwrap().streams[i].clone()
        }
    }

    impl Pulse for Fake {
        fn call(&mut self, args: &[&str]) -> Result<String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(args.join(" "));
            let names = [("1", "local"), ("2", SOURCE), ("3", "headset")];
            Ok(match args {
                ["get-default-source"] => s.default.clone(),
                ["list", "short", "sources"] => {
                    names.iter().map(|(i, n)| format!("{i}\t{n}\tPipeWire\ts16le\tIDLE")).collect::<Vec<_>>().join("\n")
                }
                ["list", "short", "source-outputs"] => {
                    let mut v: Vec<_> =
                        s.streams.iter().map(|(i, src)| format!("{i}\t{src}\t-\tPipeWire\ts16le")).collect();
                    v.sort();
                    v.join("\n")
                }
                ["set-default-source", n] => {
                    s.default = n.to_string();
                    String::new()
                }
                ["set-source-mute", _, v] => {
                    s.muted = *v == "1";
                    String::new()
                }
                ["move-source-output", i, n] => {
                    let idx = names.iter().find(|(_, name)| name == n).unwrap().0;
                    s.streams.insert(i.to_string(), idx.into());
                    String::new()
                }
                other => panic!("unexpected pactl call {other:?}"),
            })
        }
    }

    #[test]
    fn activate_switches_and_deactivate_restores() {
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), None, true);
        r.activate().unwrap();
        assert_eq!(fake.default(), SOURCE);
        assert_eq!(fake.stream("10"), "2", "stream on the old default moves");
        assert_eq!(fake.stream("11"), "3", "stream on another source stays");
        assert!(!fake.0.lock().unwrap().muted);
        fake.0.lock().unwrap().streams.insert("12".into(), "2".into());
        r.deactivate().unwrap();
        assert_eq!(fake.default(), "local");
        assert_eq!(fake.stream("10"), "1");
        assert_eq!(fake.stream("12"), "1", "a stream opened on ours falls back to the saved default");
        assert!(fake.0.lock().unwrap().muted);
        assert!(!r.active);
    }

    #[test]
    fn manual_default_change_wins() {
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), None, true);
        r.activate().unwrap();
        fake.0.lock().unwrap().default = "headset".into();
        fake.0.lock().unwrap().streams.insert("10".into(), "3".into());
        r.deactivate().unwrap();
        assert_eq!(fake.default(), "headset", "the user's choice is not overwritten");
        assert_eq!(fake.stream("10"), "3");
    }

    #[test]
    fn late_stream_follows_once_and_manual_moves_stick() {
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), None, true);
        r.activate().unwrap();
        fake.0.lock().unwrap().streams.insert("12".into(), "1".into());
        fake.0.lock().unwrap().streams.insert("13".into(), "3".into());
        r.refresh().unwrap();
        assert_eq!(fake.stream("12"), "2");
        assert_eq!(fake.stream("13"), "3");
        fake.0.lock().unwrap().streams.insert("12".into(), "1".into());
        r.refresh().unwrap();
        assert_eq!(fake.stream("12"), "1", "a manual move after observation wins");
        fake.0.lock().unwrap().default = "headset".into();
        fake.0.lock().unwrap().streams.insert("14".into(), "1".into());
        r.refresh().unwrap();
        assert_eq!(fake.stream("14"), "1", "after a manual default change nothing moves");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("seam-mic-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// Fails `set-default-source` away from ours while `broken` is set.
    struct Breaker(Fake, Arc<Mutex<bool>>);
    impl Pulse for Breaker {
        fn call(&mut self, args: &[&str]) -> Result<String> {
            if args[0] == "set-default-source" && args[1] != SOURCE && *self.1.lock().unwrap() {
                bail!("server busy");
            }
            if args[0] == "move-source-output" && *self.1.lock().unwrap() {
                bail!("no such stream");
            }
            self.0.call(args)
        }
    }

    #[test]
    fn failed_restore_keeps_state_and_file_then_retries() {
        let dir = tmp("p1");
        let (fake, broken) = (Fake::new(), Arc::new(Mutex::new(false)));
        let mut r = Route::new(Breaker(fake.clone(), broken.clone()), Some(dir.clone()), true);
        r.activate().unwrap();
        *broken.lock().unwrap() = true;
        assert!(r.deactivate().is_err());
        assert!(r.active && r.pending(), "still active after a failed restore");
        assert_eq!(fake.default(), SOURCE);
        let text = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        assert!(text.contains("previous = \"local\""), "file kept: {text}");
        *broken.lock().unwrap() = false;
        r.deactivate().unwrap();
        assert_eq!(fake.default(), "local");
        assert!(!dir.join(STATE_FILE).exists());
        assert!(!r.pending());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_is_given_up_after_bounded_attempts() {
        let dir = tmp("giveup");
        let (fake, broken) = (Fake::new(), Arc::new(Mutex::new(false)));
        let mut r = Route::new(Breaker(fake.clone(), broken.clone()), Some(dir.clone()), true);
        r.activate().unwrap();
        *broken.lock().unwrap() = true;
        for _ in 1..MAX_RESTORE_FAILURES {
            assert!(r.deactivate().is_err());
            assert!(dir.join(STATE_FILE).exists());
        }
        r.deactivate().unwrap();
        assert!(!r.pending());
        assert!(!dir.join(STATE_FILE).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stream_move_errors_do_not_fail_activation() {
        let (fake, broken) = (Fake::new(), Arc::new(Mutex::new(true)));
        let mut r = Route::new(Breaker(fake.clone(), broken), None, true);
        r.activate().unwrap();
        assert!(r.active);
        assert_eq!(fake.default(), SOURCE, "the default does not flap back");
        r.refresh().unwrap();
    }

    #[test]
    fn one_state_file_has_one_owner() {
        let dir = tmp("owner");
        let fake = Fake::new();
        let mut a = Route::new(fake.clone(), Some(dir.clone()), true);
        let mut b = Route::new(fake.clone(), Some(dir.clone()), true);
        a.activate().unwrap();
        assert!(b.activate().is_err(), "a second route cannot take over");
        assert!(!b.active);
        assert_eq!(fake.default(), SOURCE);
        assert!(
            !fake.0.lock().unwrap().calls.iter().skip(1).any(|c| c == "set-source-mute seam_mic 1"),
            "b did not touch a's source"
        );
        a.deactivate().unwrap();
        b.activate().unwrap();
        b.deactivate().unwrap();
        assert_eq!(fake.default(), "local");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn gone_previous_device_leaves_ours_unmuted() {
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), None, true);
        r.activate().unwrap();
        r.saved.previous = Some("unplugged".into());
        r.deactivate().unwrap();
        assert_eq!(fake.default(), SOURCE);
        assert!(!fake.0.lock().unwrap().muted);
    }

    #[test]
    fn already_selected_source_stays_selected() {
        let fake = Fake::new();
        fake.0.lock().unwrap().default = SOURCE.into();
        let mut r = Route::new(fake.clone(), None, true);
        r.activate().unwrap();
        r.deactivate().unwrap();
        assert_eq!(fake.default(), SOURCE, "never guess a device to restore");
        assert!(!fake.0.lock().unwrap().muted, "a default we cannot restore is left unmuted");
    }

    #[test]
    fn no_switch_mode_only_mutes_its_own_source() {
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), None, false);
        r.activate().unwrap();
        assert!(r.active);
        r.refresh().unwrap();
        r.deactivate().unwrap();
        assert!(!r.active);
        let calls = fake.0.lock().unwrap().calls.clone();
        assert_eq!(calls, [format!("set-source-mute {SOURCE} 0"), format!("set-source-mute {SOURCE} 1")]);
        assert_eq!(fake.default(), "local");
        assert_eq!(fake.stream("10"), "1");
    }

    #[test]
    fn crash_recovery_from_the_state_file() {
        let dir = std::env::temp_dir().join(format!("seam-mic-route-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), Some(dir.clone()), true);
        r.activate().unwrap();
        assert!(dir.join(STATE_FILE).exists());
        std::mem::forget(r); // a crash: no Drop, no restore
        assert_eq!(fake.default(), SOURCE);
        let mut next = Route::new(fake.clone(), Some(dir.clone()), true);
        next.recover().unwrap();
        assert_eq!(fake.default(), "local");
        assert_eq!(fake.stream("10"), "1");
        assert!(!dir.join(STATE_FILE).exists());
        let mode = std::fs::metadata(&dir).unwrap();
        assert!(mode.is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_file_is_private_and_written_before_the_switch() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("seam-mic-perm-{}", std::process::id()));
        let fake = Fake::new();
        let mut r = Route::new(fake.clone(), Some(dir.clone()), true);
        r.activate().unwrap();
        let mode = std::fs::metadata(dir.join(STATE_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        assert!(text.contains("previous = \"local\""), "{text}");
        drop(r);
        assert_eq!(fake.default(), "local", "dropping an active route restores");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ensure_devices_is_idempotent() {
        struct Dev(Vec<String>, bool);
        impl Pulse for Dev {
            fn call(&mut self, args: &[&str]) -> Result<String> {
                self.0.push(args.join(" "));
                Ok(match args {
                    ["list", "short", "sinks"] if self.1 => format!("5\t{SINK}\tx"),
                    ["list", "short", "sources"] if self.1 => format!("6\t{SOURCE}\tx"),
                    _ => String::new(),
                })
            }
        }
        let mut fresh = Dev(vec![], false);
        ensure_devices(&mut fresh).unwrap();
        assert_eq!(fresh.0.iter().filter(|c| c.starts_with("load-module")).count(), 2);
        let mut existing = Dev(vec![], true);
        ensure_devices(&mut existing).unwrap();
        assert!(!existing.0.iter().any(|c| c.starts_with("load-module")));
    }

    /// Read-only check of the parsers against the machine's real `pactl`.
    /// Run by hand: `cargo test real_pactl -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a running PulseAudio or PipeWire server"]
    fn real_pactl_listings_parse() {
        let mut r = Route::new(Pactl, None, false);
        let sources = r.sources().unwrap();
        let streams = r.streams().unwrap();
        println!("{sources:?}\n{streams:?}");
        assert!(!sources.is_empty());
        assert!(streams.iter().all(|(i, s)| i.parse::<u64>().is_ok() && s.parse::<u64>().is_ok()));
        let default = Pactl.call(&["get-default-source"]).unwrap();
        assert!(sources.values().any(|n| *n == default));
    }
}
