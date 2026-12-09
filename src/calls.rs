//! Call detection. A call is any app recording a real microphone, on either
//! machine. Each machine polls its own audio system (see `calls/mac.rs` and
//! `calls/linux.rs`), debounces the end, and shares the result with its peer
//! as a small `CALL_STATE` datagram. The audio channels read both states to
//! decide whether switching speakers or mic is safe. Detection is read-only:
//! it never changes any audio state.

use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::features::Ctx;
use crate::link::{Router, Tasks, send_datagram};
use crate::proto::dgram;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg(target_os = "macos")]
mod mac;

/// How often the audio system is polled.
const POLL: Duration = Duration::from_secs(1);
/// A call ends this long after the last recording stream stops.
pub const END_DEBOUNCE: Duration = Duration::from_secs(3);
/// A peer state older than this reads as no call.
pub const STALE: Duration = Duration::from_secs(3);
/// How often our state is sent when nothing changes.
const RESEND: Duration = Duration::from_secs(1);
pub const MAX_APPS: usize = 8;
pub const MAX_NAME: usize = 64;

/// Whether anyone is in a call, and which apps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallState {
    pub active: bool,
    /// Display names, deduped and sorted, at most `MAX_APPS`.
    pub apps: Vec<String>,
}

impl CallState {
    /// Builds a state from raw app names: trimmed, deduped, sorted, capped.
    pub fn new(active: bool, apps: impl IntoIterator<Item = String>) -> Self {
        let mut apps: Vec<String> = apps
            .into_iter()
            .filter(|a| !a.trim().is_empty())
            .map(|a| truncate(&crate::pair::clean_name(&a), MAX_NAME))
            .collect();
        apps.sort();
        apps.dedup();
        apps.truncate(MAX_APPS);
        Self { active, apps }
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({ "active": self.active, "apps": self.apps })
    }

    /// `active u8 | count u8 | (len u8 | utf8)*`
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![u8::from(self.active), 0];
        for a in self.apps.iter().take(MAX_APPS) {
            let a = truncate(a, MAX_NAME);
            out.push(a.len() as u8);
            out.extend_from_slice(a.as_bytes());
            out[1] += 1;
        }
        out
    }

    /// Returns `None` for anything malformed. Never panics.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let (&active, rest) = b.split_first()?;
        let (&count, mut rest) = rest.split_first()?;
        if active > 1 || count as usize > MAX_APPS {
            return None;
        }
        let mut apps = Vec::new();
        for _ in 0..count {
            let (&len, r) = rest.split_first()?;
            if len as usize > MAX_NAME || r.len() < len as usize {
                return None;
            }
            apps.push(std::str::from_utf8(&r[..len as usize]).ok()?.to_owned());
            rest = &r[len as usize..];
        }
        rest.is_empty().then(|| Self::new(active == 1, apps))
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// What one audio stream or process is doing now. Several of an app's
/// streams or helper processes share a `group` and are judged together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub name: String,
    pub id: String,
    /// Same value for everything that belongs to one app.
    pub group: String,
    pub recording: bool,
    pub playing: bool,
}

/// Voice apps that count on recording alone, since a call may be muted at
/// the output. Entries with a dot match an id exactly or as a prefix (so
/// `com.microsoft.teams` also covers `com.microsoft.teams2`); the rest match
/// a Linux binary or Mac executable name exactly. Lowercase.
const VOICE_APPS: &[&str] = &[
    "us.zoom.xos",
    "com.microsoft.teams",
    "com.apple.facetime",
    "com.apple.avconferenced",
    "avconferenced",
    "com.cisco.webexmeetingsapp",
    "com.cisco.webex",
    "com.hnc.discord",
    "com.tinyspeck.slackmacgap",
    "net.whatsapp.whatsapp",
    "org.whispersystems.signal-desktop",
    "zoom",
    "teams",
    "teams-for-linux",
    "discord",
    "slack",
    "webex",
    "signal-desktop",
];

fn is_voice_app(id: &str, extra: &[String]) -> bool {
    let id = id.to_lowercase();
    VOICE_APPS.iter().any(|k| if k.contains('.') { id.starts_with(k) } else { id == *k })
        || extra.iter().any(|e| id.contains(e.as_str()))
}

/// Something that lists what is recording or playing audio right now.
pub trait Probe {
    fn activity(&mut self) -> Result<Vec<Activity>>;
}

/// Turns raw polls into a debounced `CallState`.
///
/// A call is an app that records a real mic and plays audio at the same
/// time, or a known voice app that records. Record-only tools (ffmpeg,
/// dictation, a transcriber) are not calls. The ignore list beats both rules.
pub struct Detector {
    ignore: Vec<String>,
    /// `[audio] call_apps`: lowercase, matched as a substring of the id.
    extra: Vec<String>,
    last_seen: Option<Instant>,
    state: CallState,
}

fn lowered(list: &[String]) -> Vec<String> {
    list.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect()
}

impl Detector {
    /// `ignore` and `extra`: case-insensitive substrings of an app name or id.
    pub fn new(ignore: &[String], extra: &[String]) -> Self {
        Self { ignore: lowered(ignore), extra: lowered(extra), last_seen: None, state: CallState::default() }
    }

    fn ignored(&self, name: &str, id: &str) -> bool {
        let (n, i) = (name.to_lowercase(), id.to_lowercase());
        self.ignore.iter().any(|g| n.contains(g) || i.contains(g))
    }

    /// The apps that are in a call, one name each.
    fn voice(&self, found: Vec<Activity>) -> Vec<String> {
        use std::collections::BTreeMap;
        // group -> (name, recording, playing, known)
        let mut groups: BTreeMap<String, (String, bool, bool, bool)> = BTreeMap::new();
        for a in found {
            if self.ignored(&a.name, &a.id) {
                continue;
            }
            let known = is_voice_app(&a.id, &self.extra) || is_voice_app(&a.name, &self.extra);
            let g = groups.entry(a.group).or_insert((a.name.clone(), false, false, false));
            g.1 |= a.recording;
            g.2 |= a.playing;
            g.3 |= known;
        }
        groups.into_values().filter(|(_, rec, play, known)| *rec && (*play || *known)).map(|g| g.0).collect()
    }

    /// Feeds one poll taken at `now` and returns the debounced state.
    pub fn update(&mut self, now: Instant, found: Vec<Activity>) -> &CallState {
        let live = self.voice(found);
        if live.is_empty() {
            if self.state.active && self.last_seen.is_none_or(|t| now.duration_since(t) >= END_DEBOUNCE) {
                self.state = CallState::default();
            }
        } else {
            self.last_seen = Some(now);
            self.state = CallState::new(true, live);
        }
        &self.state
    }
}

/// The two call states a daemon knows. Cheap to clone.
#[derive(Clone)]
pub struct Calls {
    local: Arc<watch::Sender<CallState>>,
    peer: Arc<watch::Sender<CallState>>,
}

impl Default for Calls {
    fn default() -> Self {
        Self::new()
    }
}

impl Calls {
    pub fn new() -> Self {
        Self {
            local: Arc::new(watch::channel(CallState::default()).0),
            peer: Arc::new(watch::channel(CallState::default()).0),
        }
    }

    pub fn local(&self) -> watch::Receiver<CallState> {
        self.local.subscribe()
    }

    /// The peer's state. It resets to "no call" when the connection ends or
    /// the peer stops sending.
    pub fn peer(&self) -> watch::Receiver<CallState> {
        self.peer.subscribe()
    }

    pub fn local_now(&self) -> CallState {
        self.local.borrow().clone()
    }

    pub fn peer_now(&self) -> CallState {
        self.peer.borrow().clone()
    }

    /// Sets the local state directly, for tests with a fake call source.
    #[cfg(test)]
    pub fn set_local(&self, state: CallState) {
        self.local.send_replace(state);
    }

    /// Sets the peer state directly, for tests with a fake call source.
    #[cfg(test)]
    pub fn set_peer(&self, state: CallState) {
        self.peer.send_replace(state);
    }

    /// True while a call is active on either machine.
    pub fn any_active(&self) -> bool {
        self.local.borrow().active || self.peer.borrow().active
    }

    /// Starts polling this machine's audio system on a blocking thread.
    /// Returns at once. The thread lives as long as the process.
    pub fn start_detector(&self, ignore: Vec<String>, apps: Vec<String>) {
        let local = self.local.clone();
        let spawned = std::thread::Builder::new().name("seam-calls".into()).spawn(move || {
            #[cfg(target_os = "macos")]
            let probe = mac::MacProbe::new();
            #[cfg(target_os = "linux")]
            let probe = linux::PactlProbe::new();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            poll_loop(ForceFile::new(probe), &ignore, &apps, &local, POLL);
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let _ = (ignore, apps, local);
        });
        if let Err(e) = spawned {
            warn!("call detection did not start: {e}");
        }
    }
}

/// Test switch `SEAM_CALL_FORCE_FILE=<path>`: while the file exists, a call
/// from an app called "test-call" is added to what the probe sees, so a test
/// can start and end a call (the end still debounces) without any real audio.
struct ForceFile<P> {
    inner: P,
    path: Option<std::path::PathBuf>,
}

impl<P: Probe> ForceFile<P> {
    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    fn new(inner: P) -> Self {
        let path = std::env::var_os("SEAM_CALL_FORCE_FILE").filter(|p| !p.is_empty()).map(Into::into);
        Self { inner, path }
    }
}

impl<P: Probe> Probe for ForceFile<P> {
    fn activity(&mut self) -> Result<Vec<Activity>> {
        let polled = self.inner.activity();
        if !self.path.as_ref().is_some_and(|p| p.exists()) {
            return polled;
        }
        let mut found = polled.unwrap_or_default();
        found.push(Activity {
            name: "test-call".into(),
            id: "test-call".into(),
            group: "test-call".into(),
            recording: true,
            playing: true,
        });
        Ok(found)
    }
}

/// Feeds poll results to a `Detector`. One failed poll says nothing about
/// calls, so the last state stays. A probe that keeps failing for
/// `END_DEBOUNCE` is treated as seeing nothing, so a stuck "call" decays.
struct Poller {
    det: Detector,
    failing_since: Option<Instant>,
}

impl Poller {
    fn new(det: Detector) -> Self {
        Self { det, failing_since: None }
    }

    fn step(&mut self, now: Instant, polled: Result<Vec<Activity>>) -> &CallState {
        match polled {
            Ok(found) => {
                self.failing_since = None;
                self.det.update(now, found)
            }
            Err(_) => {
                let since = *self.failing_since.get_or_insert(now);
                if now.duration_since(since) >= END_DEBOUNCE {
                    self.det.update(now, Vec::new())
                } else {
                    &self.det.state
                }
            }
        }
    }
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn poll_loop(
    mut probe: impl Probe,
    ignore: &[String],
    apps: &[String],
    tx: &watch::Sender<CallState>,
    every: Duration,
) {
    let mut poller = Poller::new(Detector::new(ignore, apps));
    let mut warned = false;
    loop {
        let polled = probe.activity();
        match &polled {
            Ok(_) => warned = false,
            Err(e) if !warned => {
                warn!("call detection poll failed: {e:#}");
                warned = true;
            }
            Err(_) => {}
        }
        let state = poller.step(Instant::now(), polled).clone();
        tx.send_if_modified(|cur| {
            let changed = *cur != state;
            if changed {
                debug!(active = state.active, apps = ?state.apps, "call state changed");
                *cur = state;
            }
            changed
        });
        std::thread::sleep(every);
    }
}

/// Registers the datagram tag and spawns the exchange for one connection.
pub fn start(ctx: &Ctx, router: &mut Router, tasks: &mut Tasks) {
    let incoming = router.datagrams(dgram::CALL_STATE, 8);
    let calls = ctx.env.calls.clone();
    let conn = ctx.conn.clone();
    tasks.push(tokio::spawn(exchange(conn, calls, incoming)));
}

/// Clears the peer state when the exchange ends, however it ends (the
/// connection's tasks are aborted on drop).
struct ResetPeer(Arc<watch::Sender<CallState>>);

impl Drop for ResetPeer {
    fn drop(&mut self) {
        self.0.send_if_modified(|s| std::mem::take(s) != CallState::default());
    }
}

async fn exchange(conn: quinn::Connection, calls: Calls, mut incoming: tokio::sync::mpsc::Receiver<bytes::Bytes>) {
    let _reset = ResetPeer(calls.peer.clone());
    let mut local = calls.local();
    let mut tick = tokio::time::interval(RESEND);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let _ = send_datagram(&conn, dgram::CALL_STATE, &calls.local_now().encode());
                if last_heard.elapsed() >= STALE {
                    calls.peer.send_if_modified(|s| std::mem::take(s) != CallState::default());
                }
            }
            changed = local.changed() => {
                if changed.is_err() { break; }
                let _ = send_datagram(&conn, dgram::CALL_STATE, &calls.local_now().encode());
            }
            got = incoming.recv() => {
                let Some(b) = got else { break };
                if let Some(s) = CallState::decode(&b) {
                    last_heard = tokio::time::Instant::now();
                    calls.peer.send_if_modified(|cur| {
                        let changed = *cur != s;
                        if changed { *cur = s; }
                        changed
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::testing::connected_pair;

    /// An app recording and playing at once.
    fn both(name: &str, id: &str) -> Activity {
        Activity { name: name.into(), id: id.into(), group: id.into(), recording: true, playing: true }
    }
    fn rec_only(name: &str, id: &str) -> Activity {
        Activity { recording: true, playing: false, ..both(name, id) }
    }
    fn play_only(name: &str, id: &str) -> Activity {
        Activity { recording: false, playing: true, ..both(name, id) }
    }

    #[test]
    fn wire_round_trips_and_caps() {
        let s = CallState::new(true, ["Zoom".to_owned(), "Chrome".to_owned(), "Zoom".to_owned()]);
        assert_eq!(s.apps, ["Chrome", "Zoom"]);
        assert_eq!(CallState::decode(&s.encode()), Some(s));
        assert_eq!(CallState::decode(&CallState::default().encode()), Some(CallState::default()));
        let many = CallState::new(true, (0..20).map(|i| format!("app{i:02}{}", "x".repeat(100))));
        assert_eq!(many.apps.len(), MAX_APPS);
        assert!(many.apps.iter().all(|a| a.len() <= MAX_NAME));
        assert!(many.encode().len() <= 600);
        // Truncation never splits a character.
        let wide = CallState::new(true, ["é".repeat(40)]);
        assert!(wide.apps[0].len() <= MAX_NAME && wide.apps[0].chars().all(|c| c == 'é'));
    }

    #[test]
    fn malformed_datagrams_are_rejected() {
        for bad in [&[][..], &[1], &[2, 0], &[1, 9], &[1, 1], &[1, 1, 5, b'a'], &[1, 1, 1, 0xff], &[0, 0, 0]] {
            assert_eq!(CallState::decode(bad), None, "{bad:?}");
        }
        use crate::fuzz::{ROUNDS, Rng};
        let mut rng = Rng::new(9);
        let valid = CallState::new(true, ["Zoom".to_owned()]).encode();
        for _ in 0..ROUNDS {
            let _ = CallState::decode(&rng.bytes(40));
            let _ = CallState::decode(&rng.mutate(&valid));
        }
    }

    #[test]
    fn call_ends_three_seconds_after_the_last_stream() {
        let mut d = Detector::new(&[], &[]);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(!d.update(at(0), vec![]).active);
        let s = d.update(at(1), vec![both("Zoom", "us.zoom.xos")]).clone();
        assert!(s.active && s.apps == ["Zoom"]);
        // Stream stops at t=2: still a call until 3 s have passed since the last sighting.
        assert!(d.update(at(2), vec![]).active);
        assert!(d.update(at(3), vec![]).active);
        assert!(!d.update(at(4), vec![]).active);
        assert!(d.update(at(5), vec![]).apps.is_empty());
    }

    #[test]
    fn a_blip_inside_the_debounce_keeps_the_call() {
        let mut d = Detector::new(&[], &[]);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        d.update(at(0), vec![both("Meet", "x")]);
        d.update(at(2), vec![]);
        assert!(d.update(at(3), vec![both("Meet", "x")]).active);
        assert!(d.update(at(5), vec![]).active);
        assert!(!d.update(at(6), vec![]).active);
    }

    #[test]
    fn a_recorder_only_app_is_not_a_call() {
        let mut d = Detector::new(&[], &[]);
        let t = Instant::now();
        // An FFmpeg recorder, a dictation tool, and a standalone player.
        assert!(
            !d.update(t, vec![rec_only("ffmpeg", "ffmpeg"), rec_only("Dictate", "x"), play_only("Music", "m")]).active
        );
    }

    #[test]
    fn recording_and_playing_at_once_is_a_call() {
        let mut d = Detector::new(&[], &[]);
        let s = d.update(Instant::now(), vec![both("Google Chrome", "com.google.Chrome")]).clone();
        assert!(s.active && s.apps == ["Google Chrome"]);
    }

    #[test]
    fn helper_processes_of_one_app_are_judged_together() {
        let mut d = Detector::new(&[], &[]);
        let mut rec = rec_only("Google Chrome", "com.google.Chrome");
        rec.group = "chrome".into();
        let mut play = play_only("Google Chrome", "com.google.Chrome");
        play.group = "chrome".into();
        assert_eq!(d.update(Instant::now(), vec![rec.clone(), play]).apps, ["Google Chrome"]);
        // Another app's playback does not complete a recorder.
        let mut other = play_only("Music", "m");
        other.group = "music".into();
        assert!(!Detector::new(&[], &[]).update(Instant::now(), vec![rec, other]).active);
    }

    #[test]
    fn a_known_voice_app_counts_on_recording_alone() {
        for (name, id) in [
            ("zoom.us", "us.zoom.xos"),
            ("Teams", "com.microsoft.teams2"),
            ("FaceTime", "com.apple.FaceTime"),
            ("Discord", "com.hnc.Discord"),
            ("Signal", "org.whispersystems.signal-desktop"),
            ("Discord", "discord"),
            ("Zoom", "zoom"),
        ] {
            let mut d = Detector::new(&[], &[]);
            assert!(d.update(Instant::now(), vec![rec_only(name, id)]).active, "{id}");
        }
        // A look-alike id is not known.
        assert!(!Detector::new(&[], &[]).update(Instant::now(), vec![rec_only("x", "zoomer")]).active);
    }

    #[test]
    fn call_apps_extends_the_known_list() {
        let mut d = Detector::new(&[], &["MyVoip".into()]);
        assert!(d.update(Instant::now(), vec![rec_only("MyVoip Client", "com.me.myvoip")]).active);
    }

    #[test]
    fn ignore_list_beats_both_rules() {
        let mut d = Detector::new(&["superwhisper".into(), " DICTATE ".into(), "".into()], &[]);
        let t0 = Instant::now();
        assert!(!d.update(t0, vec![both("SuperWhisper", "x"), rec_only("Foo", "com.dictate.app")]).active);
        // Ignored even though it is a known voice app, and the rest still counts.
        let s = d
            .update(t0, vec![both("SuperWhisper", "x"), both("Zoom", "z"), both("Dictate Zoom", "us.zoom.xos")])
            .clone();
        assert_eq!(s.apps, ["Zoom"]);
    }

    fn err() -> Result<Vec<Activity>> {
        Err(anyhow::anyhow!("boom"))
    }

    #[test]
    fn one_failed_poll_keeps_the_call() {
        let mut p = Poller::new(Detector::new(&[], &[]));
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(p.step(at(0), Ok(vec![both("Zoom", "z")])).active);
        assert!(p.step(at(1000), err()).active);
        assert!(p.step(at(2000), Ok(vec![both("Zoom", "z")])).active);
        // A success resets the failure clock.
        assert!(p.step(at(3000), err()).active);
        assert!(p.step(at(4000), err()).active);
    }

    #[test]
    fn a_probe_that_keeps_failing_lets_the_call_decay() {
        let mut p = Poller::new(Detector::new(&[], &[]));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(p.step(at(0), Ok(vec![both("Zoom", "z")])).active);
        for s in 1..=2 {
            assert!(p.step(at(s), err()).active, "{s}");
        }
        assert!(p.step(at(3), err()).active);
        // Failing since t=1 for END_DEBOUNCE, and the last sighting is old.
        assert!(!p.step(at(4), err()).active);
    }

    #[tokio::test]
    async fn peer_state_arrives_and_resets_when_the_connection_ends() {
        let (a, b) = connected_pair().await;
        let (ca, cb) = (Calls::new(), Calls::new());
        let mut ra = Router::new();
        let mut rb = Router::new();
        let (ia, ib) = (ra.datagrams(dgram::CALL_STATE, 8), rb.datagrams(dgram::CALL_STATE, 8));
        let _ta = ra.start(&a);
        let _tb = rb.start(&b);
        let xa = tokio::spawn(exchange(a.clone(), ca.clone(), ia));
        let xb = tokio::spawn(exchange(b.clone(), cb.clone(), ib));
        ca.local.send_replace(CallState::new(true, ["Google Chrome".to_owned()]));
        let mut peer = cb.peer();
        tokio::time::timeout(Duration::from_secs(5), peer.wait_for(|s| s.active)).await.unwrap().unwrap();
        assert_eq!(cb.peer_now().apps, ["Google Chrome"]);
        assert!(!ca.peer_now().active);
        assert!(cb.any_active());
        // Aborting the exchange (what dropping a connection's tasks does) resets the peer state.
        xb.abort();
        let _ = xb.await;
        assert!(!cb.peer_now().active);
        xa.abort();
    }

    #[tokio::test]
    async fn a_silent_peer_goes_stale() {
        let (a, b) = connected_pair().await;
        let (ca, cb) = (Calls::new(), Calls::new());
        let mut rb = Router::new();
        let ib = rb.datagrams(dgram::CALL_STATE, 8);
        let _tb = rb.start(&b);
        // Only b runs the exchange; a sends one state by hand, then goes quiet.
        send_datagram(&a, dgram::CALL_STATE, &CallState::new(true, ["Zoom".to_owned()]).encode()).unwrap();
        let _ = ca;
        let xb = tokio::spawn(exchange(b.clone(), cb.clone(), ib));
        let mut peer = cb.peer();
        tokio::time::timeout(Duration::from_secs(5), peer.wait_for(|s| s.active)).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(8), peer.wait_for(|s| !s.active)).await.unwrap().unwrap();
        xb.abort();
    }
}
