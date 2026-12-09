//! Linux audio server changes for the speakers channel, all through the
//! `Pulse` trait (`pactl` on a real machine, a fake in tests).
//!
//! `enable` loads the "Seam: Mac speakers" null sink, moves the playback
//! streams that were on the default sink onto it, records their ids, and makes
//! it the default. `restore` undoes exactly that. What it needs is written to
//! `speakers-state.json` first, so a crash can be undone at the next start.
//!
//! One session owns the sink at a time. The owner holds an exclusive `flock`
//! on `speakers.lock` in the config dir; a second `seam run` sharing that dir
//! neither recovers nor creates anything while the lock is taken.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::mic::route::Pulse;

/// Sink name for the default listen port.
pub const SINK: &str = "seam_speakers";
const DESCRIPTION: &str = "Seam: Mac speakers";
/// How long to watch for streams the audio server moves on its own after a
/// default change, and how often to look.
#[cfg(not(test))]
const SETTLE: Duration = Duration::from_millis(500);
#[cfg(test)]
const SETTLE: Duration = Duration::from_millis(60);
const SETTLE_STEP: Duration = Duration::from_millis(20);
const STATE_FILE: &str = "speakers-state.json";
const LOCK_FILE: &str = "speakers.lock";

/// Sink name for one instance. The default listen port keeps the plain name;
/// any other port gets its own, so two instances never share or sweep each
/// other's sink.
pub fn sink_name(port: u16) -> String {
    if port == crate::config::DEFAULT_PORT { SINK.to_string() } else { format!("{SINK}_{port}") }
}

/// Files from before the sink name was recorded always used `SINK`.
fn legacy_sink() -> String {
    SINK.to_string()
}

/// Human-readable name for `sink_name`'s sink.
fn description(sink: &str) -> String {
    match sink.strip_prefix("seam_speakers_") {
        Some(port) => format!("{DESCRIPTION} ({port})"),
        None => DESCRIPTION.to_string(),
    }
}

/// Why speakers stays idle: the default output is not a real device.
#[derive(Debug)]
pub struct NoRealOutput(pub String);

impl std::fmt::Display for NoRealOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the default sink is \"{}\", not a real output device; nothing to take over", self.0)
    }
}

impl std::error::Error for NoRealOutput {}

/// Sinks that belong to Lan Mic or to seam. Taking one over would send the
/// Mac's own audio back to the Mac. Any other null sink (a holding sink a
/// user made on purpose) is the user's choice and is allowed.
fn is_own_null_sink(name: &str) -> bool {
    name.starts_with("lan_mic") || name.starts_with("seam_")
}

/// What `restore` needs to put things back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Name of this instance's null sink. Empty in files from older builds,
    /// which means `SINK`.
    #[serde(default = "legacy_sink")]
    pub sink: String,
    /// Module id of the null sink, 0 until it is loaded.
    pub module: u32,
    /// The default sink to put back.
    pub prev_default: Option<String>,
    /// Playback streams we moved onto our sink, to move back.
    #[serde(default)]
    pub moved: Vec<u32>,
    /// Capture streams that were not seam's own when the default changed, and
    /// the source (by name) each one was on. The guard puts one back there if
    /// the audio server moves it onto the Seam monitor.
    #[serde(default)]
    pub pinned_sources: Vec<Pin>,
    /// Set when `restore` starts; a guard tick that is still running then
    /// moves nothing. Shared by clones, never saved.
    #[serde(skip)]
    pub restoring: Flag,
}

/// A capture stream seam pinned: its id, the name of its source and the
/// name of the app. PipeWire reuses ids, so the guard also needs the app to
/// match before it acts on an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub id: u32,
    pub source: String,
    pub app: String,
    /// `object.serial`, which PipeWire never reuses. Absent in old state files
    /// and when the server does not show it; then id and app decide.
    #[serde(default)]
    pub serial: Option<String>,
}

impl Pin {
    fn is(&self, o: &SourceOutput) -> bool {
        self.id == o.id
            && self.app == o.app
            && match (&self.serial, &o.serial) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

/// A shared on/off switch that compares equal to any other, so `State`
/// equality ignores it.
#[derive(Debug, Clone, Default)]
pub struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Flag {
    fn set(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn is_set(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl PartialEq for Flag {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Flag {}

/// Exclusive ownership of the speakers sink for this config dir. Released
/// when dropped, or when the process dies.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

/// Takes the lock without waiting. `None` means someone else holds it.
pub fn try_lock(dir: &Path) -> Result<Option<Lock>> {
    std::fs::create_dir_all(dir)?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join(LOCK_FILE))
        .context("opening the speakers lock file")?;
    // SAFETY: `flock` on a file descriptor we own; no memory is shared.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        return Ok(Some(Lock(f)));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(e).context("locking the speakers lock file")
}

/// Writes the state file atomically and readable by the owner only.
pub fn write_state(dir: &Path, st: &State) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{STATE_FILE}.tmp"));
    // create_new never follows a planted symlink; a leftover from a crash goes first.
    let _ = std::fs::remove_file(&tmp);
    let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec(st)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(STATE_FILE))?;
    Ok(())
}

pub fn read_state(dir: &Path) -> Result<Option<State>> {
    match std::fs::read(dir.join(STATE_FILE)) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).context("parsing the speakers state file")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn clear_state(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(STATE_FILE));
}

/// (index, name) of every sink.
fn sinks(p: &mut impl Pulse) -> Result<Vec<(u32, String)>> {
    Ok(p.call(&["list", "short", "sinks"])?
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?.parse().ok()?, f.next()?.to_string()))
        })
        .collect())
}

/// (stream id, sink index) of every playback stream.
fn sink_inputs(p: &mut impl Pulse) -> Result<Vec<(u32, u32)>> {
    Ok(p.call(&["list", "short", "sink-inputs"])?
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        })
        .collect())
}

fn default_sink(p: &mut impl Pulse) -> Option<String> {
    let s = p.call(&["get-default-sink"]).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Module ids of null sinks named exactly `sink`, whoever loaded them.
fn named_modules(p: &mut impl Pulse, sink: &str) -> Vec<u32> {
    let want = format!("sink_name={sink}");
    p.call(&["list", "short", "modules"])
        .map(|t| {
            t.lines()
                .filter(|l| l.contains("module-null-sink") && l.split_whitespace().any(|w| w == want))
                .filter_map(|l| l.split('\t').next()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// One capture stream (`pactl list source-outputs`).
#[derive(Debug, Clone)]
struct SourceOutput {
    id: u32,
    /// Index of the source it records from.
    source: u32,
    /// `target.object`, when the stream names one.
    target: Option<String>,
    /// `application.name`, else `node.name`.
    app: String,
    /// `object.serial`.
    serial: Option<String>,
    /// True for this instance's own capture: "seam-speakers" targeting this
    /// instance's sink.
    own: bool,
}

fn source_outputs(p: &mut impl Pulse, sink: &str) -> Vec<SourceOutput> {
    let Ok(text) = p.call(&["list", "source-outputs"]) else { return vec![] };
    let mut out = Vec::new();
    for block in text.split("Source Output #").skip(1) {
        let id = block.lines().next().and_then(|l| l.trim().parse::<u32>().ok());
        let mut source = None;
        let (mut target, mut app, mut node, mut serial) = (None, String::new(), String::new(), None);
        for l in block.lines().map(str::trim) {
            if let Some(v) = l.strip_prefix("Source:") {
                source = v.trim().parse::<u32>().ok();
            } else if let Some(v) = l.strip_prefix("target.object = ") {
                target = Some(v.trim_matches('"').to_string()).filter(|t| t != "-1");
            } else if let Some(v) = l.strip_prefix("application.name = ") {
                app = v.trim_matches('"').to_string();
            } else if let Some(v) = l.strip_prefix("node.name = ") {
                node = v.trim_matches('"').to_string();
            } else if let Some(v) = l.strip_prefix("object.serial = ") {
                serial = Some(v.trim_matches('"').to_string());
            }
        }
        if app.is_empty() {
            app = node;
        }
        if let (Some(id), Some(source)) = (id, source) {
            let own = app == "seam-speakers" && target.as_deref() == Some(sink);
            out.push(SourceOutput { id, source, target, app, serial, own });
        }
    }
    out
}

/// (index, name) of every source, monitors included.
fn sources(p: &mut impl Pulse) -> Vec<(u32, String)> {
    p.call(&["list", "short", "sources"])
        .map(|t| {
            t.lines()
                .filter_map(|l| {
                    let mut f = l.split('\t');
                    Some((f.next()?.parse().ok()?, f.next()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn monitor_of(sink: &str) -> String {
    format!("{sink}.monitor")
}

/// Every capture stream that is not seam's own and not on `skip`, with the
/// name of its source.
fn foreign_captures(p: &mut impl Pulse, sink: &str, skip: Option<u32>) -> Vec<Pin> {
    let srcs = sources(p);
    source_outputs(p, sink)
        .into_iter()
        .filter(|o| !o.own && Some(o.source) != skip)
        .filter_map(|o| {
            let source = srcs.iter().find(|(i, _)| *i == o.source)?.1.clone();
            Some(Pin { id: o.id, source, app: o.app, serial: o.serial })
        })
        .collect()
}

/// Lan Mic and seam streams, by the sink they belong on: (stream id, sink
/// index it is on now, name of its home sink). A stream counts when its
/// `target.object` property names a `lan_mic*` or `seam_*` sink, or when it is
/// Lan Mic's own "LanMic" stream.
fn homes(p: &mut impl Pulse) -> Vec<(u32, u32, String)> {
    let Ok(text) = p.call(&["list", "sink-inputs"]) else { return vec![] };
    let mut out = Vec::new();
    for block in text.split("Sink Input #").skip(1) {
        let id = block.lines().next().and_then(|l| l.trim().parse::<u32>().ok());
        let mut on = None;
        let (mut target, mut app) = (None, None);
        for l in block.lines().map(str::trim) {
            if let Some(v) = l.strip_prefix("Sink:") {
                on = v.trim().parse::<u32>().ok();
            } else if let Some(v) = l.strip_prefix("target.object = ") {
                target = Some(v.trim_matches('"').to_string());
            } else if let Some(v) = l.strip_prefix("application.name = ") {
                app = Some(v.trim_matches('"').to_string());
            }
        }
        let home = match (target, app) {
            (Some(t), _) if is_own_null_sink(&t) => Some(t),
            (_, Some(a)) if a.eq_ignore_ascii_case("lanmic") => Some("lan_mic_bridge".to_string()),
            _ => None,
        };
        if let (Some(id), Some(on), Some(home)) = (id, on, home) {
            out.push((id, on, home));
        }
    }
    out
}

/// One pass of the session guard. A Lan Mic or seam stream found on our sink
/// (a follow-default stream that was created or reconnected after the pin
/// window) goes back to its home sink, if that exists. Streams seam moved
/// itself (`st.moved`) and ordinary apps stay. Moving sets an explicit target,
/// which turns a follow-default stream into a pinned one. Returns how many
/// moved.
pub fn guard_tick(p: &mut impl Pulse, st: &State) -> usize {
    let Ok(list) = sinks(p) else { return 0 };
    let Some(ours) = list.iter().find(|(_, n)| *n == st.sink).map(|(i, _)| *i) else { return 0 };
    let mut n = 0;
    for (id, on, home) in homes(p) {
        if st.restoring.is_set() {
            return n;
        }
        if on == ours && !st.moved.contains(&id) && home != st.sink && list.iter().any(|(_, h)| *h == home) {
            if p.call(&["move-sink-input", &id.to_string(), &home]).is_ok() {
                n += 1;
            } else {
                warn!("speakers: could not move stream {id} off the Seam sink back to {home}");
            }
        }
    }
    n + guard_captures(p, st, false)
}

/// A capture stream that is not seam's own and sits on the Seam monitor may
/// have been carried there by a default change. While the session runs
/// (`restoring` false) the guard acts only on a stream that matches an entry
/// seam pinned (same id, app and serial) and either follows the default (no
/// `target.object`, or -1) or names a known sink whose monitor is the pinned
/// source (Lan Mic's loopback), and moves it back to that source. A stream that names the Seam
/// sink or its monitor is the user's choice and stays. During restore the
/// sink is about to go, so a stream without a pin goes to the monitor of the
/// known sink it names, else to the previous default's monitor.
fn guard_captures(p: &mut impl Pulse, st: &State, restoring: bool) -> usize {
    let srcs = sources(p);
    let mon = monitor_of(&st.sink);
    let Some(ours) = srcs.iter().find(|(_, n)| *n == mon).map(|(i, _)| *i) else { return 0 };
    let known = |n: &str| *n != mon && srcs.iter().any(|(_, s)| s == n);
    let mut n = 0;
    for o in source_outputs(p, &st.sink).into_iter().filter(|o| !o.own && o.source == ours) {
        if o.target.as_deref().is_some_and(|t| t == st.sink || t == mon) {
            continue;
        }
        let follows = o.target.as_deref().is_none_or(|t| t == "-1");
        let pin = st.pinned_sources.iter().find(|x| x.is(&o));
        let pinned = pin.map(|x| x.source.clone()).filter(|s| known(s));
        // A stream that names a known sink declares its own home: if that is
        // where it was pinned, it is back where it chose.
        let declared = o.target.as_deref().map(monitor_of).filter(|m| known(m));
        let dest = if restoring {
            pinned.or(declared).or_else(|| st.prev_default.as_deref().map(monitor_of).filter(|s| known(s)))
        } else if follows {
            pinned
        } else {
            pinned.filter(|s| declared.as_ref() == Some(s))
        };
        let Some(dest) = dest else { continue };
        if !restoring && st.restoring.is_set() {
            break;
        }
        if p.call(&["move-source-output", &o.id.to_string(), &dest]).is_ok() {
            n += 1;
        } else {
            warn!("speakers: could not move capture {} off the Seam monitor back to {dest}", o.id);
        }
    }
    n
}

/// Streams whose sink differs from the snapshot: (id, was, now).
fn displaced(p: &mut impl Pulse, before: &[(u32, u32)]) -> Vec<(u32, u32, u32)> {
    let Ok(now) = sink_inputs(p) else { return vec![] };
    before
        .iter()
        .filter_map(|(id, was)| now.iter().find(|(i, s)| i == id && s != was).map(|(_, s)| (*id, *was, *s)))
        .collect()
}

/// Capture streams whose source differs from the snapshot: (id, source it was on).
fn displaced_captures(p: &mut impl Pulse, own: &str, before: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let now = source_outputs(p, own);
    before
        .iter()
        .filter(|(id, was)| now.iter().any(|o| o.id == *id && o.source != *was))
        .map(|(id, was)| (*id, *was))
        .collect()
}

/// Sets the default sink, then puts back every stream the audio server moved
/// along with it. WirePlumber moves streams that follow the default (Lan Mic's
/// playback stream is one), and does it a moment after the call, so this
/// watches for `SETTLE`. Call it after the streams we mean to move are moved:
/// anything else that changes sink here is a bystander. Fails if a bystander
/// is still on `name` at the end; others still out of place are logged.
fn set_default_pinned(p: &mut impl Pulse, name: &str, own: &str) -> Result<()> {
    let before = sink_inputs(p)?;
    // Capture streams too: WirePlumber moves ones that follow the default
    // monitor. Seam's own are left alone.
    let src_before: Vec<(u32, u32)> =
        source_outputs(p, own).iter().filter(|o| !o.own).map(|o| (o.id, o.source)).collect();
    p.call(&["set-default-sink", name])?;
    let end = Instant::now() + SETTLE;
    let mut fixed = false;
    loop {
        std::thread::sleep(SETTLE_STEP);
        let mut moved_any = false;
        for (id, was, _) in displaced(p, &before) {
            if p.call(&["move-sink-input", &id.to_string(), &was.to_string()]).is_ok() {
                moved_any = true;
            }
        }
        for (id, was) in displaced_captures(p, own, &src_before) {
            if p.call(&["move-source-output", &id.to_string(), &was.to_string()]).is_ok() {
                moved_any = true;
            }
        }
        // One clean look after a fix means the server is done.
        if (fixed && !moved_any) || Instant::now() >= end {
            break;
        }
        fixed |= moved_any;
    }
    let target = sinks(p)?.iter().find(|(_, n)| n == name).map(|(i, _)| *i);
    let left = displaced(p, &before);
    for (id, was, now) in &left {
        warn!("speakers: stream {id} is on sink {now}, not its sink {was}, after the default change");
    }
    for (id, was) in displaced_captures(p, own, &src_before) {
        warn!("speakers: capture stream {id} is not on its source {was} after the default change");
    }
    if let Some((id, ..)) = left.iter().find(|(_, _, now)| Some(*now) == target) {
        bail!("stream {id} could not be kept off {name}");
    }
    Ok(())
}

/// Creates the sink and makes it the default. On failure everything done so
/// far is undone. The caller must hold the `Lock`. Fails with `NoRealOutput`
/// when the default is a Lan Mic or seam sink.
pub fn enable(p: &mut impl Pulse, dir: &Path, sink: &str) -> Result<State> {
    if sinks(p)?.iter().any(|(_, n)| n == sink) {
        bail!("a sink named {sink} already exists (another seam instance?)");
    }
    let prev_default = default_sink(p).filter(|d| d != sink);
    if let Some(d) = prev_default.as_deref().filter(|d| is_own_null_sink(d)) {
        return Err(NoRealOutput(d.to_string()).into());
    }
    let mut st = State {
        sink: sink.to_string(),
        module: 0,
        prev_default,
        moved: vec![],
        pinned_sources: vec![],
        restoring: Flag::default(),
    };
    write_state(dir, &st)?;
    if let Err(e) = setup(p, dir, &mut st) {
        restore(p, dir, &st, None);
        return Err(e);
    }
    Ok(st)
}

fn setup(p: &mut impl Pulse, dir: &Path, st: &mut State) -> Result<()> {
    // The module argument parser needs spaces escaped inside the quotes.
    let props = format!("sink_properties=device.description=\"{}\"", description(&st.sink).replace(' ', "\\ "));
    let id = p.call(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={}", st.sink),
        "rate=48000",
        "channels=2",
        "channel_map=front-left,front-right",
        &props,
    ])?;
    st.module = id.trim().parse().context("module id from pactl")?;
    write_state(dir, st)?;

    // Only streams on the old default follow; a stream the user pinned to
    // another device stays there.
    let list = sinks(p)?;
    let prev_idx = st.prev_default.as_ref().and_then(|d| list.iter().find(|(_, n)| n == d)).map(|(i, _)| *i);
    if let Some(prev_idx) = prev_idx {
        for (id, sink) in sink_inputs(p)? {
            if sink == prev_idx && p.call(&["move-sink-input", &id.to_string(), &st.sink]).is_ok() {
                st.moved.push(id);
            }
        }
        write_state(dir, st)?;
    }
    let ours = sources(p).iter().find(|(_, n)| *n == monitor_of(&st.sink)).map(|(i, _)| *i);
    st.pinned_sources = foreign_captures(p, &st.sink, ours);
    write_state(dir, st)?;
    set_default_pinned(p, &st.sink, &st.sink)?;
    Ok(())
}

/// Undoes `enable`. Safe to run twice and when part of it never happened.
/// Unloads only `st.module`; `sweep` names a sink whose null-sink modules are
/// all unloaded too, which only startup recovery and `claim` may do (nobody
/// else on this instance's sink name is running then).
pub fn restore(p: &mut impl Pulse, dir: &Path, st: &State, sweep: Option<&str>) {
    st.restoring.set();
    let sink = if st.sink.is_empty() { sweep.unwrap_or(SINK) } else { st.sink.as_str() };
    match sinks(p) {
        Ok(list) => {
            let known = |n: &str| list.iter().any(|(_, i)| i == n);
            let seam_idx = list.iter().find(|(_, n)| n == sink).map(|(i, _)| *i);
            let ours_is_default = default_sink(p).as_deref() == Some(sink);
            let prev = st.prev_default.clone().filter(|d| known(d));
            // Where the default will be once we are done: our previous one if
            // the default is still ours, otherwise whatever the user chose.
            let after = if ours_is_default { prev.clone() } else { default_sink(p).filter(|d| d != sink) };
            // Streams on our sink leave first, while it still exists. Ones we
            // moved go back to where they came from; any other stream left
            // there follows the default as it will be.
            if let Some(idx) = seam_idx
                && let Ok(inputs) = sink_inputs(p)
            {
                let own = homes(p);
                for (id, on) in inputs {
                    if on != idx {
                        continue;
                    }
                    // Only streams we moved go to the previous default. A Lan
                    // Mic or seam stream goes home, never to a real output.
                    let home = own.iter().find(|(i, ..)| *i == id).map(|(_, _, h)| h.clone());
                    let dest = if st.moved.contains(&id) {
                        prev.clone().or_else(|| after.clone())
                    } else if let Some(h) = home {
                        Some(h).filter(|h| known(h))
                    } else {
                        after.clone()
                    };
                    if let Some(dest) = dest {
                        let _ = p.call(&["move-sink-input", &id.to_string(), &dest]);
                    }
                }
            }
            // Capture streams that ended up on our monitor leave before it goes.
            let st_view = State { prev_default: after.clone(), ..st.clone() };
            guard_captures(p, &State { sink: sink.to_string(), ..st_view }, true);
            if ours_is_default {
                match &prev {
                    // Streams that follow the default would move with it; pin them.
                    Some(prev) => {
                        if let Err(e) = set_default_pinned(p, prev, sink) {
                            warn!("speakers: restoring the default sink: {e:#}");
                        }
                    }
                    None => warn!("speakers: previous default sink is gone; leaving the default to the audio server"),
                }
            }
        }
        Err(e) => warn!("speakers: listing sinks: {e:#}"),
    }
    if st.module != 0
        && let Err(e) = p.call(&["unload-module", &st.module.to_string()])
    {
        warn!("speakers: unloading module {}: {e:#}", st.module);
    }
    if let Some(name) = sweep {
        for m in named_modules(p, if st.sink.is_empty() { name } else { &st.sink }) {
            let _ = p.call(&["unload-module", &m.to_string()]);
        }
    }
    clear_state(dir);
}

/// Takes over the sink while holding the `Lock`: whatever is named `sink`
/// now, and whatever the state file records, belongs to a session that died
/// without restoring (an aborted setup, a crash), so it is undone first, and
/// then `enable` runs.
pub fn claim(p: &mut impl Pulse, dir: &Path, sink: &str) -> Result<State> {
    let state = read_state(dir).unwrap_or_else(|e| {
        warn!("speakers: dropping an unreadable state file: {e:#}");
        Some(State::default())
    });
    let leftover = sinks(p)?.iter().any(|(_, n)| n == sink);
    if state.is_some() || leftover {
        tracing::info!("speakers: restoring what an earlier session left behind");
        let st = state.unwrap_or_else(|| State { sink: sink.to_string(), ..State::default() });
        restore(p, dir, &st, Some(sink));
        // The recorded sink may have a different name from ours (a file from
        // another port); anything left under our own name is cleaned too.
        if st.sink != sink && sinks(p)?.iter().any(|(_, n)| n == sink) {
            restore(p, dir, &State { sink: sink.to_string(), ..State::default() }, Some(sink));
        }
    }
    enable(p, dir, sink)
}

/// Restores what a run that did not exit cleanly left behind. Does nothing
/// when another session holds the lock, or when there is nothing to undo.
pub fn recover_stale(p: &mut impl Pulse, dir: &Path, sink: &str) {
    let lock = match try_lock(dir) {
        Ok(Some(l)) => l,
        Ok(None) => return,
        Err(e) => {
            warn!("speakers: {e:#}");
            return;
        }
    };
    match read_state(dir) {
        Ok(Some(st)) => {
            tracing::info!("speakers: restoring state left by an earlier run");
            restore(p, dir, &st, Some(sink));
        }
        Ok(None) => {}
        Err(e) => {
            warn!("speakers: dropping an unreadable state file: {e:#}");
            restore(p, dir, &State { sink: sink.to_string(), ..State::default() }, Some(sink));
        }
    }
    drop(lock);
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// An in-memory PulseAudio: sinks hdmi (1) and usb (2), a few streams.
    #[derive(Clone)]
    pub struct Fake(pub Arc<Mutex<FakeState>>);

    pub struct FakeState {
        pub sinks: Vec<(u32, String)>,
        pub default: String,
        /// stream id to sink index
        pub inputs: Vec<(u32, u32)>,
        /// module id to sink index it created
        pub modules: Vec<(u32, u32)>,
        pub next: u32,
        pub calls: Vec<String>,
        /// Streams with follow-default metadata: the server moves them to the
        /// new default whenever it changes.
        pub follow: Vec<u32>,
        /// stream id to (application.name, target.object)
        pub props: Vec<(u32, String, String)>,
        /// capture stream id to (source index, application.name, target.object)
        pub outputs: Vec<(u32, u32, String, String)>,
        /// Capture streams that follow the default monitor.
        pub follow_src: Vec<u32>,
        /// capture stream id to object.serial; unlisted ones get 9000 + id
        pub serials: Vec<(u32, String)>,
    }

    /// Index of a sink's monitor source in the fake.
    pub fn mon(sink: u32) -> u32 {
        sink + 5000
    }

    impl Fake {
        pub fn new() -> Self {
            Self(Arc::new(Mutex::new(FakeState {
                sinks: vec![(1, "hdmi".into()), (2, "usb".into())],
                default: "hdmi".into(),
                inputs: vec![(10, 1), (11, 1), (12, 2)],
                modules: vec![],
                next: 100,
                calls: vec![],
                follow: vec![],
                props: vec![],
                outputs: vec![],
                follow_src: vec![],
                serials: vec![],
            })))
        }
        /// Adds a sink and returns its index.
        pub fn add_sink(&self, name: &str) -> u32 {
            let mut s = self.0.lock().unwrap();
            s.next += 1;
            let id = s.next;
            s.sinks.push((id, name.into()));
            id
        }
        /// Adds a playback stream; `follow` gives it follow-default metadata.
        pub fn add_input(&self, id: u32, sink: u32, follow: bool) {
            let mut s = self.0.lock().unwrap();
            s.inputs.push((id, sink));
            if follow {
                s.follow.push(id);
            }
        }
        /// Gives a stream the properties `pactl list sink-inputs` shows.
        pub fn set_props(&self, id: u32, app: &str, target: &str) {
            self.0.lock().unwrap().props.push((id, app.into(), target.into()));
        }
        /// Adds a capture stream on source `src`; `follow` gives it
        /// follow-default-monitor metadata.
        pub fn add_capture(&self, id: u32, src: u32, app: &str, target: &str, follow: bool) {
            let mut s = self.0.lock().unwrap();
            s.outputs.push((id, src, app.into(), target.into()));
            if follow {
                s.follow_src.push(id);
            }
        }
        fn set_serial(&self, id: u32, serial: &str) {
            self.0.lock().unwrap().serials.push((id, serial.into()));
        }
        fn capture(&self, id: u32) -> u32 {
            self.0.lock().unwrap().outputs.iter().find(|(i, ..)| *i == id).unwrap().1
        }
        pub fn set_default(&self, name: &str) {
            self.0.lock().unwrap().default = name.into();
        }
        fn default(&self) -> String {
            self.0.lock().unwrap().default.clone()
        }
        fn input(&self, id: u32) -> u32 {
            self.0.lock().unwrap().inputs.iter().find(|(i, _)| *i == id).unwrap().1
        }
        fn sink_names(&self) -> Vec<String> {
            self.0.lock().unwrap().sinks.iter().map(|(_, n)| n.clone()).collect()
        }
        fn modules(&self) -> Vec<u32> {
            self.0.lock().unwrap().modules.iter().map(|(m, _)| *m).collect()
        }
        /// Another session's module and sink, named like ours.
        pub fn add_seam_sink(&self) -> u32 {
            self.add_named_sink(SINK)
        }
        /// Another session's module and sink with the given name.
        pub fn add_named_sink(&self, name: &str) -> u32 {
            let mut s = self.0.lock().unwrap();
            s.next += 1;
            let id = s.next;
            s.sinks.push((id, name.into()));
            s.modules.push((id + 1000, id));
            id + 1000
        }
    }

    impl Pulse for Fake {
        fn call(&mut self, args: &[&str]) -> Result<String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(args.join(" "));
            Ok(match args {
                ["get-default-sink"] => s.default.clone(),
                ["list", "short", "sinks"] => s
                    .sinks
                    .iter()
                    .map(|(i, n)| format!("{i}\t{n}\tPipeWire\ts16le\tIDLE"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                ["list", "short", "sink-inputs"] => {
                    s.inputs.iter().map(|(i, k)| format!("{i}\t{k}\t-\tPipeWire\ts16le")).collect::<Vec<_>>().join("\n")
                }
                ["list", "sink-inputs"] => s
                    .inputs
                    .iter()
                    .map(|(i, k)| {
                        let mut t = format!("Sink Input #{i}\n\tDriver: PipeWire\n\tSink: {k}\n\tProperties:\n");
                        if let Some((_, a, o)) = s.props.iter().find(|(x, ..)| x == i) {
                            t += &format!("\t\tapplication.name = \"{a}\"\n\t\ttarget.object = \"{o}\"\n");
                        }
                        t
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                ["list", "short", "sources"] => s
                    .sinks
                    .iter()
                    .map(|(i, n)| format!("{}\t{n}.monitor\tPipeWire\ts16le\tIDLE", mon(*i)))
                    .collect::<Vec<_>>()
                    .join("\n"),
                ["list", "source-outputs"] => s
                    .outputs
                    .iter()
                    .map(|(i, src, a, o)| {
                        let ser = s.serials.iter().find(|(x, _)| x == i).map_or(format!("{}", 9000 + i), |(_, v)| v.clone());
                        format!(
                            "Source Output #{i}\n\tDriver: PipeWire\n\tSource: {src}\n\tProperties:\n\t\tapplication.name = \"{a}\"\n\t\ttarget.object = \"{o}\"\n\t\tobject.serial = \"{ser}\"\n"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                ["move-source-output", i, n] => {
                    let id: u32 = i.parse().unwrap();
                    let Some(src) = s
                        .sinks
                        .iter()
                        .map(|(i, name)| (mon(*i), format!("{name}.monitor")))
                        .find(|(i, name)| name == n || i.to_string() == *n)
                        .map(|(i, _)| i)
                    else {
                        bail!("no such source {n}");
                    };
                    s.outputs.iter_mut().find(|(k, ..)| *k == id).unwrap().1 = src;
                    String::new()
                }
                ["list", "short", "modules"] => s
                    .modules
                    .iter()
                    .map(|(m, k)| {
                        let n = s.sinks.iter().find(|(i, _)| i == k).map_or("", |(_, n)| n.as_str());
                        format!("{m}\tmodule-null-sink\tsink_name={n} rate=48000")
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                ["load-module", "module-null-sink", rest @ ..] => {
                    let name = rest.iter().find_map(|a| a.strip_prefix("sink_name=")).unwrap().to_string();
                    s.next += 1;
                    let (sink, module) = (s.next, s.next + 1000);
                    s.sinks.push((sink, name));
                    s.modules.push((module, sink));
                    module.to_string()
                }
                ["unload-module", m] => {
                    let m: u32 = m.parse().unwrap();
                    let Some(at) = s.modules.iter().position(|(id, _)| *id == m) else {
                        bail!("no such module {m}");
                    };
                    let (_, sink) = s.modules.remove(at);
                    s.sinks.retain(|(i, _)| *i != sink);
                    // Streams on a vanished sink fall to the default.
                    let dflt = s.sinks.iter().find(|(_, n)| *n == s.default).map_or(1, |(i, _)| *i);
                    for inp in s.inputs.iter_mut().filter(|(_, k)| *k == sink) {
                        inp.1 = dflt;
                    }
                    for o in s.outputs.iter_mut().filter(|o| o.1 == mon(sink)) {
                        o.1 = mon(dflt);
                    }
                    String::new()
                }
                ["set-default-sink", n] => {
                    if !s.sinks.iter().any(|(_, name)| name == n) {
                        bail!("no such sink {n}");
                    }
                    s.default = n.to_string();
                    let idx = s.sinks.iter().find(|(_, name)| name == n).unwrap().0;
                    let follow = s.follow.clone();
                    for inp in s.inputs.iter_mut().filter(|(i, _)| follow.contains(i)) {
                        inp.1 = idx;
                    }
                    let follow_src = s.follow_src.clone();
                    for o in s.outputs.iter_mut().filter(|(i, ..)| follow_src.contains(i)) {
                        o.1 = mon(idx);
                    }
                    String::new()
                }
                ["move-sink-input", i, n] => {
                    let id: u32 = i.parse().unwrap();
                    let Some((idx, _)) = s.sinks.iter().find(|(i, name)| name == n || i.to_string() == *n).cloned()
                    else {
                        bail!("no such sink {n}");
                    };
                    s.inputs.iter_mut().find(|(k, _)| *k == id).unwrap().1 = idx;
                    String::new()
                }
                other => panic!("unexpected pactl call {other:?}"),
            })
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("seam-speakers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn seam_idx(f: &Fake) -> u32 {
        f.0.lock().unwrap().sinks.iter().find(|(_, n)| n == SINK).unwrap().0
    }

    #[test]
    fn enable_moves_only_streams_on_the_old_default_and_restore_puts_them_back() {
        let dir = temp_dir("move");
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(st.prev_default.as_deref(), Some("hdmi"));
        assert_eq!(st.moved, vec![10, 11]);
        assert_eq!(f.default(), SINK);
        let ours = seam_idx(&f);
        assert_eq!((f.input(10), f.input(11)), (ours, ours));
        assert_eq!(f.input(12), 2, "a stream pinned to usb stays on usb");
        assert_eq!(read_state(&dir).unwrap().unwrap(), st);

        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "hdmi");
        assert_eq!((f.input(10), f.input(11), f.input(12)), (1, 1, 2));
        assert!(!f.sink_names().contains(&SINK.to_string()));
        assert!(read_state(&dir).unwrap().is_none());
    }

    #[test]
    fn a_stream_the_user_moved_stays_with_the_user_default() {
        let dir = temp_dir("user");
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        // The user picks usb as the default and moves stream 10 there.
        f.call(&["set-default-sink", "usb"]).unwrap();
        f.call(&["move-sink-input", "10", "usb"]).unwrap();
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "usb", "the user's choice is not fought");
        assert_eq!(f.input(10), 2);
        assert_eq!(f.input(11), 1, "a stream we moved goes back to where it came from");
    }

    #[test]
    fn restore_unloads_only_its_own_module() {
        let dir = temp_dir("race");
        let mut f = Fake::new();
        let old = enable(&mut f, &dir, SINK).unwrap();
        // A reconnect: the old session is restored, then a new one is enabled.
        restore(&mut f, &dir, &old, None);
        let new = enable(&mut f, &dir, SINK).unwrap();
        // A late second restore of the old session must not unload the new
        // module. (The gate in `linux.rs` also keeps it from running at all.)
        restore(&mut f, &dir, &old, None);
        assert_eq!(f.modules(), vec![new.module]);
        assert!(f.sink_names().contains(&SINK.to_string()));
    }

    #[test]
    fn restore_leaves_another_sessions_module_alone_without_a_sweep() {
        let dir = temp_dir("other");
        let mut f = Fake::new();
        let other = f.add_seam_sink();
        let st = State {
            sink: SINK.into(),
            module: 0,
            prev_default: Some("hdmi".into()),
            moved: vec![],
            pinned_sources: vec![],
            restoring: Flag::default(),
        };
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.modules(), vec![other]);
    }

    #[test]
    fn startup_recovery_sweeps_leftovers_and_restores_the_default() {
        let dir = temp_dir("recover");
        let mut f = Fake::new();
        enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(f.default(), SINK);
        // The process died; a leftover module without a state entry also exists.
        let stray = f.add_seam_sink();
        assert!(f.modules().contains(&stray));
        recover_stale(&mut f, &dir, SINK);
        assert_eq!(f.default(), "hdmi");
        assert!(f.modules().is_empty());
        assert!(read_state(&dir).unwrap().is_none());
    }

    #[test]
    fn claim_cleans_up_a_session_that_died_mid_setup() {
        let dir = temp_dir("claim");
        let mut f = Fake::new();
        // A session loaded the sink and made it the default, then its result
        // was lost: no restore ran, the state file is still there.
        enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(f.default(), SINK);
        // Plain `enable` would refuse; `claim` restores first, then enables.
        assert!(enable(&mut f, &dir, SINK).is_err());
        let st = claim(&mut f, &dir, SINK).unwrap();
        assert_eq!(st.prev_default.as_deref(), Some("hdmi"), "the real default, not our own sink");
        assert_eq!(f.modules(), vec![st.module], "exactly one module, the new one");
        assert_eq!(f.default(), SINK);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "hdmi");
        assert!(f.modules().is_empty());
    }

    #[test]
    fn claim_without_leftovers_just_enables() {
        let dir = temp_dir("claim-clean");
        let mut f = Fake::new();
        let st = claim(&mut f, &dir, SINK).unwrap();
        assert_eq!(f.default(), SINK);
        assert_eq!(f.modules(), vec![st.module]);
    }

    #[test]
    fn enable_refuses_when_the_sink_already_exists() {
        let dir = temp_dir("exists");
        let mut f = Fake::new();
        f.add_seam_sink();
        assert!(enable(&mut f, &dir, SINK).is_err());
        assert_eq!(f.default(), "hdmi");
    }

    #[test]
    fn a_failed_enable_is_rolled_back() {
        struct Breaks(Fake);
        impl Pulse for Breaks {
            fn call(&mut self, args: &[&str]) -> Result<String> {
                if args.first() == Some(&"set-default-sink") && args.get(1) == Some(&SINK) {
                    bail!("server went away");
                }
                self.0.call(args)
            }
        }
        let dir = temp_dir("rollback");
        let f = Fake::new();
        let mut b = Breaks(f.clone());
        assert!(enable(&mut b, &dir, SINK).is_err());
        assert_eq!(f.default(), "hdmi");
        assert!(f.modules().is_empty());
        assert_eq!((f.input(10), f.input(11)), (1, 1));
        assert!(read_state(&dir).unwrap().is_none());
    }

    #[test]
    fn the_lock_has_one_owner() {
        let dir = temp_dir("lock");
        let a = try_lock(&dir).unwrap();
        assert!(a.is_some());
        assert!(try_lock(&dir).unwrap().is_none(), "second owner is refused");
        // A second session does not recover while the first is live.
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        recover_stale(&mut f, &dir, SINK);
        assert_eq!(f.default(), SINK);
        assert_eq!(read_state(&dir).unwrap().unwrap(), st);
        drop(a);
        assert!(try_lock(&dir).unwrap().is_some(), "released on drop");
    }

    #[test]
    fn the_state_file_is_private_and_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        write_state(
            &dir,
            &State {
                sink: SINK.into(),
                module: 7,
                prev_default: None,
                moved: vec![1],
                pinned_sources: vec![],
                restoring: Flag::default(),
            },
        )
        .unwrap();
        let mode = std::fs::metadata(dir.join(STATE_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.join(format!(".{STATE_FILE}.tmp")).exists());
        assert_eq!(read_state(&dir).unwrap().unwrap().module, 7);
    }

    /// Lan Mic's null sink with its playback stream, which follows the default.
    fn add_lan_mic(f: &Fake) -> (u32, u32) {
        let bridge = f.add_sink("lan_mic_bridge");
        f.add_input(20, bridge, true);
        f.set_props(20, "LanMic", "lan_mic_bridge");
        (bridge, 20)
    }

    #[test]
    fn a_follow_default_bystander_is_pinned_through_enable_and_restore() {
        let dir = temp_dir("pin");
        let mut f = Fake::new();
        let (bridge, lan_mic) = add_lan_mic(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(f.input(lan_mic), bridge, "Lan Mic stayed on its bridge");
        assert_eq!(st.moved, vec![10, 11], "only streams on the previous default move");
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "hdmi");
        assert_eq!(f.input(lan_mic), bridge, "and stayed there on restore");
        assert_eq!((f.input(10), f.input(11), f.input(12)), (1, 1, 2));
    }

    #[test]
    fn a_follow_default_stream_on_the_previous_default_is_moved_and_returned() {
        let dir = temp_dir("pin-prev");
        let mut f = Fake::new();
        f.add_input(30, 1, true);
        let (bridge, lan_mic) = add_lan_mic(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        assert!(st.moved.contains(&30));
        assert_eq!(f.input(30), seam_idx(&f));
        assert_eq!(f.input(lan_mic), bridge);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.input(30), 1);
        assert_eq!(f.input(lan_mic), bridge);
    }

    #[test]
    fn a_default_that_is_lan_mic_or_seam_owned_leaves_speakers_idle() {
        for name in ["lan_mic_bridge", "seam_mic_sink", "seam_speakers_7500"] {
            let dir = temp_dir(&format!("idle-{name}"));
            let mut f = Fake::new();
            f.add_sink(name);
            f.set_default(name);
            let err = enable(&mut f, &dir, SINK).unwrap_err();
            assert!(err.downcast_ref::<NoRealOutput>().is_some(), "{name}: {err:#}");
            assert_eq!(f.default(), name);
            assert!(f.modules().is_empty());
            assert!(!f.0.lock().unwrap().calls.iter().any(|c| c.starts_with("load-module")));
            assert!(read_state(&dir).unwrap().is_none());
            // A claim goes the same way.
            assert!(claim(&mut f, &dir, SINK).unwrap_err().downcast_ref::<NoRealOutput>().is_some());
        }
    }

    #[test]
    fn a_user_made_null_sink_is_a_valid_default() {
        let dir = temp_dir("hold");
        let mut f = Fake::new();
        f.add_sink("test_hold");
        f.set_default("test_hold");
        let st = enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(st.prev_default.as_deref(), Some("test_hold"));
    }

    #[test]
    fn instances_with_different_ports_do_not_touch_each_others_sinks() {
        assert_eq!(sink_name(7461), "seam_speakers");
        assert_eq!(sink_name(7500), "seam_speakers_7500");
        assert_eq!(description("seam_speakers"), "Seam: Mac speakers");
        assert_eq!(description("seam_speakers_7500"), "Seam: Mac speakers (7500)");

        let (dir_a, dir_b) = (temp_dir("inst-a"), temp_dir("inst-b"));
        let mut f = Fake::new();
        let (a, b) = (sink_name(7461), sink_name(7500));
        let sa = claim(&mut f, &dir_a, &a).unwrap();
        // B's user is on the real output (a separate session view of the same server).
        f.set_default("hdmi");
        let sb = claim(&mut f, &dir_b, &b).unwrap();
        assert_eq!(sb.sink, b);
        assert!(f.modules().contains(&sa.module), "A's module survived B's claim");
        // B going away, with a sweep, leaves A's sink alone, and the reverse.
        restore(&mut f, &dir_b, &sb, Some(&b));
        assert_eq!(f.modules(), vec![sa.module]);
        assert!(f.sink_names().contains(&a));
        let sb = claim(&mut f, &dir_b, &b).unwrap();
        restore(&mut f, &dir_a, &sa, Some(&a));
        assert_eq!(f.modules(), vec![sb.module]);
        assert!(f.sink_names().contains(&b));
    }

    #[test]
    fn a_lan_mic_stream_that_appears_mid_session_is_moved_off_within_one_tick() {
        let dir = temp_dir("guard");
        let mut f = Fake::new();
        let (bridge, _) = add_lan_mic(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        // Lan Mic reconnects: a new follow-default stream, created on the default.
        f.add_input(21, seam_idx(&f), true);
        f.set_props(21, "LanMic", "-1");
        // An ordinary app that starts now belongs on the Seam sink.
        f.add_input(22, seam_idx(&f), true);
        assert_eq!(guard_tick(&mut f, &st), 1);
        assert_eq!(f.input(21), bridge);
        assert_eq!(f.input(22), seam_idx(&f));
        assert_eq!(f.input(10), seam_idx(&f), "streams seam moved stay");
        assert_eq!(guard_tick(&mut f, &st), 0, "nothing left to do");
    }

    #[test]
    fn a_refused_move_back_fails_enable_and_rolls_back() {
        struct Refuses(Fake);
        impl Pulse for Refuses {
            fn call(&mut self, args: &[&str]) -> Result<String> {
                if args.first() == Some(&"move-sink-input") && args.get(1) == Some(&"20") {
                    bail!("refused");
                }
                self.0.call(args)
            }
        }
        let dir = temp_dir("refuse");
        let f = Fake::new();
        add_lan_mic(&f);
        assert!(enable(&mut Refuses(f.clone()), &dir, SINK).is_err());
        assert_eq!(f.default(), "hdmi");
        assert!(f.modules().is_empty());
        assert!(read_state(&dir).unwrap().is_none());
    }

    #[test]
    fn restore_sends_a_stray_lan_mic_stream_home_not_to_the_real_output() {
        let dir = temp_dir("stray");
        let mut f = Fake::new();
        let (bridge, _) = add_lan_mic(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        // A Lan Mic stream and an ordinary app both ended up on our sink.
        f.add_input(21, seam_idx(&f), false);
        f.set_props(21, "LanMic", "lan_mic_bridge");
        f.add_input(22, seam_idx(&f), false);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.input(21), bridge);
        assert_eq!(f.input(22), 1, "an ordinary stray follows the default");
    }

    #[test]
    fn an_old_state_file_keeps_the_legacy_sink_name_and_claim_cleans_the_own_name_too() {
        let dir = temp_dir("legacy");
        std::fs::write(dir.join(STATE_FILE), br#"{"module":0,"prev_default":"hdmi","moved":[]}"#).unwrap();
        assert_eq!(read_state(&dir).unwrap().unwrap().sink, SINK);
        let mut f = Fake::new();
        let own = sink_name(7500);
        f.add_named_sink(SINK);
        let leftover = f.add_named_sink(&own);
        let st = claim(&mut f, &dir, &own).unwrap();
        assert_eq!(st.sink, own);
        assert!(!f.modules().contains(&leftover));
        assert_eq!(f.sink_names().iter().filter(|n| **n == own).count(), 1);
        assert!(!f.sink_names().contains(&SINK.to_string()), "the legacy sink was swept");
    }

    /// Lan Mic's loopback capture: pinned to lan_mic_bridge.monitor, following
    /// the default monitor in the server's eyes. Another capture sits on the
    /// old default's monitor (already misplaced, as on the real box).
    fn add_captures(f: &Fake) -> (u32, u32) {
        let bridge = f.add_sink("lan_mic_bridge");
        f.add_capture(40, mon(bridge), "input.lan_mic", "lan_mic_bridge", true);
        f.add_capture(41, mon(1), "Chromium", "-1", true);
        (bridge, 40)
    }

    #[test]
    fn captures_stay_put_through_enable_and_restore() {
        let dir = temp_dir("cap");
        let mut f = Fake::new();
        let (bridge, lan) = add_captures(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        assert_eq!(f.capture(lan), mon(bridge), "Lan Mic's loopback stayed on its bridge");
        assert_eq!(f.capture(41), mon(1), "a capture on the old default's monitor stayed");
        assert_eq!(st.pinned_sources.len(), 2);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "hdmi");
        assert_eq!(f.capture(lan), mon(bridge));
        assert_eq!(f.capture(41), mon(1));
    }

    #[test]
    fn seams_own_capture_stays_on_the_seam_monitor() {
        let dir = temp_dir("cap-own");
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        f.add_capture(50, mon(seam_idx(&f)), "seam-speakers", SINK, false);
        assert_eq!(guard_tick(&mut f, &st), 0);
        assert_eq!(f.capture(50), mon(seam_idx(&f)));
    }

    #[test]
    fn another_instances_capture_is_pinned_not_mistaken_for_ours() {
        let dir = temp_dir("cap-other");
        let mut f = Fake::new();
        // The live instance's capture on its own monitor, following the default.
        let live = f.add_sink("seam_speakers");
        f.add_capture(70, mon(live), "seam-speakers", "seam_speakers", true);
        f.set_default("hdmi");
        let own = sink_name(7481);
        let st = enable(&mut f, &dir, &own).unwrap();
        assert_eq!(f.capture(70), mon(live), "stayed on the other instance's monitor");
        assert_eq!(st.pinned_sources.len(), 1);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.capture(70), mon(live));
    }

    fn pin(id: u32, source: &str, app: &str) -> Pin {
        Pin { id, source: source.into(), app: app.into(), serial: Some(format!("{}", 9000 + id)) }
    }

    #[test]
    fn the_guard_moves_only_pinned_follow_default_captures() {
        let dir = temp_dir("cap-guard");
        let mut f = Fake::new();
        let (_, lan) = add_captures(&f);
        let mut st = enable(&mut f, &dir, SINK).unwrap();
        let ours = mon(seam_idx(&f));
        // Pinned, follows the default: back to where it was.
        f.add_capture(42, ours, "x", "-1", false);
        st.pinned_sources.push(pin(42, "usb.monitor", "x"));
        // A recycled id: same app, different serial, so it is left alone.
        f.add_capture(43, ours, "x", "-1", false);
        f.set_serial(43, "777");
        st.pinned_sources.push(pin(43, "usb.monitor", "x"));
        // Never pinned: a stream the user (or an app) put there.
        f.add_capture(44, ours, "z", "-1", false);
        // A recorder that names the Seam sink or its monitor, pinned or not.
        f.add_capture(45, ours, "obs", SINK, false);
        f.add_capture(46, ours, "audacity", "seam_speakers.monitor", false);
        st.pinned_sources.push(pin(45, "usb.monitor", "obs"));
        assert_eq!(guard_tick(&mut f, &st), 1);
        assert_eq!(f.capture(42), mon(2));
        for id in [43, 44, 45, 46] {
            assert_eq!(f.capture(id), ours, "stream {id} stays");
        }
        assert_eq!(
            f.capture(lan),
            mon(f.0.lock().unwrap().sinks.iter().find(|(_, n)| n == "lan_mic_bridge").unwrap().0)
        );
        assert_eq!(guard_tick(&mut f, &st), 0);
    }

    #[test]
    fn a_named_target_capture_moved_late_goes_back_but_an_explicit_seam_target_stays() {
        let dir = temp_dir("cap-late");
        let mut f = Fake::new();
        let (bridge, lan) = add_captures(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        let ours = mon(seam_idx(&f));
        // WirePlumber carries Lan Mic's loopback over after the settle window.
        f.call(&["move-source-output", &lan.to_string(), "seam_speakers.monitor"]).unwrap();
        assert_eq!(f.capture(lan), ours);
        assert_eq!(guard_tick(&mut f, &st), 1);
        assert_eq!(f.capture(lan), mon(bridge));
        // A pinned stream that now targets the Seam sink is the user's choice.
        f.add_capture(80, ours, "obs", SINK, false);
        let mut st2 = st.clone();
        st2.pinned_sources.push(pin(80, "hdmi.monitor", "obs"));
        assert_eq!(guard_tick(&mut f, &st2), 0);
        assert_eq!(f.capture(80), ours);
    }

    #[test]
    fn restore_sends_a_stray_capture_to_the_current_default_not_the_old_one() {
        let dir = temp_dir("cap-after");
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        f.add_capture(81, mon(seam_idx(&f)), "x", "-1", false);
        // The user picks usb as the default during the session.
        f.call(&["set-default-sink", "usb"]).unwrap();
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.default(), "usb");
        assert_eq!(f.capture(81), mon(2));
    }

    #[test]
    fn a_guard_tick_after_restore_began_moves_nothing() {
        let dir = temp_dir("cap-restoring");
        let mut f = Fake::new();
        let mut st = enable(&mut f, &dir, SINK).unwrap();
        let ours = mon(seam_idx(&f));
        f.add_capture(42, ours, "x", "-1", false);
        st.pinned_sources.push(pin(42, "usb.monitor", "x"));
        st.restoring.set();
        assert_eq!(guard_tick(&mut f, &st), 0);
        assert_eq!(f.capture(42), ours);
    }

    #[test]
    fn restore_sends_unpinned_captures_to_a_named_sink_or_the_previous_default() {
        let dir = temp_dir("cap-restore-dest");
        let mut f = Fake::new();
        let (bridge, _) = add_captures(&f);
        let st = enable(&mut f, &dir, SINK).unwrap();
        let ours = mon(seam_idx(&f));
        f.add_capture(51, ours, "a", "lan_mic_bridge", false);
        f.add_capture(52, ours, "b", "-1", false);
        f.add_capture(53, ours, "c", "no_such_sink", false);
        f.add_capture(54, ours, "obs", SINK, false);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.capture(51), mon(bridge));
        assert_eq!(f.capture(52), mon(1));
        assert_eq!(f.capture(53), mon(1), "an unknown target falls to the previous default");
        let calls = f.0.lock().unwrap().calls.clone();
        assert!(
            !calls.iter().any(|c| c.starts_with("move-source-output 54 ")),
            "seam leaves an explicit recorder alone"
        );
    }

    #[test]
    fn restore_moves_a_stray_capture_off_the_seam_monitor_first() {
        let dir = temp_dir("cap-stray");
        let mut f = Fake::new();
        let st = enable(&mut f, &dir, SINK).unwrap();
        f.add_capture(60, mon(seam_idx(&f)), "obs", "-1", false);
        restore(&mut f, &dir, &st, None);
        assert_eq!(f.capture(60), mon(1));
        assert_eq!(f.default(), "hdmi");
    }
}
