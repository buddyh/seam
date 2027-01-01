use super::*;
use crate::layout::{Crossing, detect_return, entry_point, fallback_return_point};
use crate::macos::lifecycle::{Away, Reason};
use crate::macos::{CapEvent, Capture};
use crate::secure_input::{self, Holder, Monitor, Probe};
const HEARTBEAT: Duration = Duration::from_millis(250);
/// Focus returns to the Mac if the peer is silent this long.
const PEER_SILENT: Duration = Duration::from_secs(2);
use core_graphics::display::CGPoint;
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct Remote {
    link: String,
    epoch: u64,
    x: f64,
    y: f64,
    acked: bool,
    since: Instant,
    entry: Crossing,
    seq: u64,
}

/// Maps a Secure Event Input change onto the away state (which gives
/// remote focus back and stops the edge) and the status.
pub(super) fn apply_secure_input(away: &Away, state: Option<Holder>, publish: impl FnOnce(Option<Holder>)) {
    match secure_input::notice(state.as_ref()) {
        Some(text) => warn!("{text}; focus stays on this Mac until it ends"),
        None => info!("secure input ended"),
    }
    away.set(Reason::SecureInput, state.is_some());
    publish(state);
}

/// The one reader of Secure Event Input. The poll and the crossing-time
/// check share it, so both see the same last reading and a change is
/// applied (and logged) once.
pub(super) struct SecureWatch<P> {
    mon: std::sync::Mutex<Monitor<P>>,
}

impl<P: Probe> SecureWatch<P> {
    pub(super) fn new(probe: P) -> Self {
        Self { mon: std::sync::Mutex::new(Monitor::new(probe)) }
    }

    /// Reads the probe now, applies a change, and says whether it is on.
    pub(super) fn check(&self, away: &Away, publish: impl FnOnce(Option<Holder>)) -> bool {
        let mut m = self.mon.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = m.poll() {
            apply_secure_input(away, state, publish);
        }
        m.current().is_some()
    }
}

/// Polls Secure Event Input: often while focus is on the peer (keys
/// typed into the wrong place are the harm), slowly otherwise. Also
/// reports edge hits the tap refused.
async fn watch_secure_input(cap: Arc<Capture>, daemon: Arc<Daemon>, watch: Arc<SecureWatch<impl Probe>>) {
    let mut refused = cap.away.subscribe_refused();
    loop {
        watch.check(&cap.away, |h| daemon.set_secure_input(h));
        let wait = if cap.is_remote() { secure_input::POLL_REMOTE } else { secure_input::POLL_LOCAL };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = refused.changed() => daemon.note_secure_blocked(),
        }
    }
}

use super::peers::{self, Event, Link};
use crate::inject::Replay;
use std::collections::{HashMap, HashSet};

enum Focus {
    Local,
    Sending(Box<Remote>),
    Receiving { name: String, epoch: u64, seq: u64 },
}

impl Focus {
    fn owner(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Sending(r) => Some(&r.link),
            Self::Receiving { name, .. } => Some(name),
        }
    }
}

struct Desk {
    d: Arc<Daemon>,
    cap: Option<Arc<Capture>>,
    secure: Arc<SecureWatch<secure_input::SystemProbe>>,
    links: HashMap<String, Link>,
    focus: Focus,
    epoch: u64,
    routing: watch::Receiver<(Vec<Peer>, Vec<crate::layout::SeamRule>)>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        // The tap and watchdog outlive this task. Do not leave pressed keys
        // in the tap when shutdown cancels a visit.
        if let Some(cap) = &self.cap {
            cap.end_visit();
        }
    }
}

impl Desk {
    fn by_key(&self, key: &str) -> Option<&Link> {
        self.links.values().find(|l| l.peer.fingerprint.eq_ignore_ascii_case(key))
    }

    fn arm(&self) {
        if let Some(cap) = &self.cap {
            cap.set_ready(
                self.routing
                    .borrow()
                    .0
                    .iter()
                    .filter_map(|p| {
                        let l = self.by_key(&p.fingerprint).filter(|l| l.input)?;
                        Some((p.name.clone(), l.layout.clone()))
                    })
                    .collect(),
            );
            cap.peer_ready.store(!self.links.is_empty(), Ordering::SeqCst);
        }
    }

    fn local(&mut self, at: Option<CGPoint>) {
        let Some(cap) = &self.cap else { return };
        match std::mem::replace(&mut self.focus, Focus::Local) {
            Focus::Local => {}
            Focus::Receiving { name, epoch, .. } => {
                cap.end_visit();
                self.d.receiving(None);
                self.links[&name].send(Msg::TakeBack { epoch });
            }
            Focus::Sending(r) => {
                let l = &self.links[&r.link];
                let point = at.unwrap_or_else(|| {
                    cap.with_displays(|ds| {
                        let (x, y) = fallback_return_point(ds, &l.layout, &r.entry, (r.x, r.y));
                        CGPoint::new(x, y)
                    })
                });
                cap.go_local(Some(point));
                l.active.send_replace(false);
                self.d.set_focus(&r.entry.peer, false);
                l.send(Msg::Leave { epoch: r.epoch });
            }
        }
    }

    fn remove(&mut self, name: &str) {
        if self.focus.owner() == Some(name) {
            self.local(None);
        }
        self.links.remove(name);
        self.arm();
    }

    fn blocked(&self, cap: &Capture) -> bool {
        cap.away.is_away() || self.secure.check(&cap.away, |h| self.d.set_secure_input(h))
    }

    fn capture(&mut self, ev: CapEvent) {
        let Some(cap) = &self.cap else { return };
        if matches!(ev, CapEvent::TookOver) {
            if matches!(self.focus, Focus::Receiving { .. }) && !cap.visiting() {
                self.local(None);
            }
            return;
        }
        if matches!(ev, CapEvent::ForceLocal) {
            self.local(None);
            return;
        }
        if let CapEvent::Enter(entry) = ev {
            if !cap.is_remote() {
                return;
            }
            let target = self
                .d
                .peer(&entry.peer)
                .and_then(|p| self.by_key(&p.fingerprint))
                .filter(|l| l.input)
                .and_then(|l| entry_point(&entry, &l.layout).map(|p| (l, p)));
            let Some((l, (x, y))) = target.filter(|_| matches!(self.focus, Focus::Local) && !self.blocked(cap)) else {
                if cap.away.has(Reason::SecureInput) {
                    cap.away.note_refused();
                }
                cap.go_local(None);
                return;
            };
            let epoch = self.epoch + 1;
            cap.park(l.mac);
            l.send(Msg::Enter { epoch, x, y });
            self.focus = Focus::Sending(Box::new(Remote {
                link: l.peer.name.clone(),
                epoch,
                x,
                y,
                acked: false,
                since: Instant::now(),
                entry,
                seq: 0,
            }));
            self.epoch = epoch;
            return;
        }
        let Focus::Sending(r) = &mut self.focus else {
            return;
        };
        if !cap.is_remote() || cap.away.is_away() {
            self.local(None);
            return;
        }
        let l = &self.links[&r.link];
        match ev {
            CapEvent::Motion { dx, dy } => {
                let back = cap.with_displays(|ds| {
                    let rules = self.routing.borrow();
                    detect_return(&r.entry.peer, &l.layout, ds, &rules.0, &rules.1, &r.entry, (r.x, r.y), (dx, dy))
                });
                if let Some((x, y)) = back {
                    self.local(Some(CGPoint::new(x, y)));
                    return;
                }
                // Accumulate through display gaps. Only the receiver projects
                // the logical pointer onto a physical monitor.
                if dx.is_finite() && dy.is_finite() {
                    let x = (r.x + dx).clamp(0., f64::from(l.layout.width) - 1.);
                    let y = (r.y + dy).clamp(0., f64::from(l.layout.height) - 1.);
                    r.x = x;
                    r.y = y;
                    r.seq += 1;
                    let _ = send_motion(&l.conn, &Motion { epoch: r.epoch, seq: r.seq, x, y });
                }
            }
            CapEvent::Key { code, down } => l.send(Msg::Key { code, down }),
            CapEvent::Repeat(code) if l.mac => l.send(Msg::MacRepeat { code }),
            CapEvent::Button { code, down } => l.send(Msg::Button { code, down, x: r.x, y: r.y }),
            CapEvent::Scroll { dx, dy, discrete_x, discrete_y } => {
                l.send(Msg::Scroll { dx, dy, discrete_x, discrete_y })
            }
            CapEvent::ScrollStop => l.send(Msg::ScrollStop),
            _ => {}
        }
    }

    fn layout(&mut self, name: &str, layout: MonitorLayout) {
        if self.links[name].layout != layout {
            if self.focus.owner() == Some(name) {
                self.local(None);
            }
            let l = self.links.get_mut(name).unwrap();
            self.d.set_peer_monitors(&l.peer.fingerprint, layout.clone());
            l.layout = layout;
            self.arm();
        }
    }

    fn network(&mut self, name: String, id: usize, event: Event) {
        let Some(l) = self.links.get_mut(&name).filter(|l| l.conn.stable_id() == id) else { return };
        if matches!(event, Event::Message(_)) {
            l.last = Instant::now();
        }
        let mine = self.focus.owner() == Some(&name);
        match event {
            Event::Closed => self.remove(&name),
            Event::Layout(layout) => {
                l.detailed = true;
                self.layout(&name, layout);
            }
            Event::Message(Msg::Screen { width, height }) if !l.mac && !l.detailed => {
                self.layout(&name, MonitorLayout::single(&name, width.max(1), height.max(1)));
            }
            Event::Message(Msg::MacScreen { layout, input }) if l.mac => {
                if input != l.input {
                    self.remove(&name);
                    return;
                }
                if let Ok(layout) = layout.sanitize() {
                    self.layout(&name, layout);
                    self.arm();
                } else {
                    self.remove(&name);
                }
            }
            Event::Message(Msg::Ack { epoch }) if mine => {
                if let Focus::Sending(r) = &mut self.focus
                    && r.epoch == epoch
                    && !r.acked
                {
                    r.acked = true;
                    l.active.send_replace(true);
                    self.d.set_focus(&r.entry.peer, true);
                }
            }
            Event::Message(Msg::TakeBack { epoch }) if mine => {
                if matches!(&self.focus,Focus::Sending(r) if r.epoch==epoch) {
                    self.local(None);
                }
            }
            Event::Message(Msg::Enter { epoch, x, y }) if l.mac => {
                // Busy endpoints refuse simultaneous crossings. Neither side
                // can be both sending and receiving, even before an Ack.
                let l = &self.links[&name];
                if let Some(cap) = &self.cap
                    && l.peer.allow_control
                    && peers::valid(&self.d, &l.peer, l.outgoing)
                    && matches!(self.focus, Focus::Local)
                    && !self.blocked(cap)
                    && cap.accept(Replay::new(self.d.displays()), x, y)
                {
                    self.d.receiving(Some(name.clone()));
                    self.focus = Focus::Receiving { name, epoch, seq: 0 };
                    l.send(Msg::Ack { epoch });
                    return;
                }
                l.send(Msg::TakeBack { epoch });
            }
            Event::Message(Msg::Leave { epoch }) if mine => {
                if matches!(self.focus,Focus::Receiving{epoch:e,..} if e==epoch) {
                    self.local(None);
                }
            }
            Event::Message(Msg::Heartbeat) => {}
            _ if mine && l.mac => {
                if let Focus::Receiving { epoch, seq, .. } = &mut self.focus {
                    if self.cap.as_ref().is_none_or(|c| c.away.is_away()) || crate::macos::secure_input_enabled() {
                        self.local(None);
                        return;
                    }
                    let result = self.cap.as_ref().unwrap().replay(|replay| match event {
                        Event::Motion(m) if m.epoch == *epoch && m.seq > *seq => {
                            *seq = m.seq;
                            replay.motion(m.x, m.y)
                        }
                        Event::Message(msg) => replay.apply(msg),
                        _ => Ok(()),
                    });
                    if result.is_err() {
                        self.local(None);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Pin audio to the same configured destination across reconnects. Never
/// fail over a manual microphone to another peer just because it is online.
fn audio_owner((peers, seams): &(Vec<Peer>, Vec<crate::layout::SeamRule>), peer: &Peer) -> bool {
    let eligible = |p: &&Peer| p.addr.is_some() && !p.allow_control;
    seams
        .iter()
        .find_map(|s| peers.iter().find(|p| eligible(p) && p.name == s.peer))
        .or_else(|| peers.iter().find(eligible))
        .is_some_and(|p| p.fingerprint.eq_ignore_ascii_case(&peer.fingerprint))
}

/// Rotate through aliases on retry, giving explicit seams first choice.
fn dial_targets(peers: &[Peer], seams: &[crate::layout::SeamRule], rounds: &HashMap<String, usize>) -> Vec<Peer> {
    let mut groups: HashMap<String, Vec<&Peer>> = HashMap::new();
    for p in peers.iter().filter(|p| p.addr.is_some()) {
        groups.entry(p.fingerprint.to_ascii_lowercase()).or_default().push(p);
    }
    groups
        .into_iter()
        .map(|(key, mut aliases)| {
            let round = rounds.get(&key).copied().unwrap_or_default();
            aliases.sort_by_key(|p| !seams.iter().any(|s| s.peer == p.name));
            aliases[round % aliases.len()].clone()
        })
        .collect()
}

pub async fn run(cfg: Config, id: Identity, d: Arc<Daemon>) -> Result<()> {
    let ep = net::endpoint_live(&id, &cfg, true, d.allowed())?;
    let client = net::endpoint_live(&id, &cfg, false, d.allowed())?;
    let mut routing = d.routing_changes();
    let secure = Arc::new(SecureWatch::new(secure_input::SystemProbe));
    let mut force = d.force_local_requests();
    let (hold, mut events) = mpsc::unbounded_channel();
    let cap = if d.input {
        let (peers, seams) = routing.borrow().clone();
        let daemon = d.clone();
        let (cap, rx) = Capture::start(peers, seams, move |ds| daemon.set_local_displays(ds))?;
        events = rx;
        tokio::spawn(watch_secure_input(cap.clone(), d.clone(), secure.clone()));
        Some(cap)
    } else {
        d.set_local_displays(crate::macos::monitors());
        None
    };
    let _keep_open = hold;
    let mut away = cap.as_ref().map_or_else(|| d.force_local_requests(), |c| c.away.subscribe());
    let mut desk = Desk {
        d: d.clone(),
        cap,
        secure,
        links: HashMap::new(),
        focus: Focus::Local,
        epoch: 0,
        routing: routing.clone(),
    };
    let (updates, mut net_rx) = mpsc::channel(256);
    let mut jobs = tokio::task::JoinSet::new();
    let mut dialing = HashSet::new();
    let mut rounds = HashMap::<String, usize>::new();
    let failures = net::Throttle::new(6, Duration::from_secs(30));
    let mut beat = tokio::time::interval(HEARTBEAT);
    let mut retry = tokio::time::interval(Duration::from_secs(2));
    let mut displays = d.displays();
    let start = |target: Result<Peer, quinn::Incoming>| {
        let (ep, cfg, d) = (client.clone(), cfg.clone(), d.clone());
        async move {
            let name = target.as_ref().ok().map(|p| (p.name.clone(), p.fingerprint.to_ascii_lowercase()));
            let r = tokio::time::timeout(Duration::from_secs(5), peers::negotiate(&ep, &cfg, &d, target)).await;
            (name, r)
        }
    };
    loop {
        tokio::select! {
            Some(ev) = events.recv() => desk.capture(ev),
            Some((name, id, event)) = net_rx.recv() => desk.network(name, id, event),
            _ = force.changed() => desk.local(None),
            _ = away.changed() => {
                if let Some(reason) = desk.cap.as_ref().and_then(|c| c.away.last_started()) {
                    info!(reason = reason.label(), "returning input");
                }
                desk.local(None);
            }
            _ = routing.changed() => {
                let (peers, seams) = routing.borrow_and_update().clone();
                rounds.clear();
                if let Some(cap) = &desk.cap {
                    cap.set_routing(peers, seams);
                }
                for name in desk.links.keys().cloned().collect::<Vec<_>>() {
                    let l = &desk.links[&name];
                    if !peers::valid(&d, &l.peer, l.outgoing)
                        || (!l.mac && l.audio != audio_owner(&routing.borrow(), &l.peer))
                    {
                        desk.remove(&name);
                    }
                }
                desk.arm();
                retry.reset_immediately();
            }
            _ = retry.tick() => {
                if !d.input {
                    d.set_local_displays(crate::macos::monitors());
                }
                let rules = routing.borrow();
                for peer in dial_targets(&rules.0, &rules.1, &rounds) {
                    let key = peer.fingerprint.to_ascii_lowercase();
                    if desk.by_key(&key).is_none() && dialing.insert(key.clone()) {
                        *rounds.entry(key).or_default() += 1;
                        jobs.spawn(start(Ok(peer)));
                    }
                }
            }
            Some(i) = ep.accept() => {
                if jobs.len() >= 32 {
                    i.refuse();
                } else if let Some(i) = net::validated(i) {
                    jobs.spawn(start(Err(i)));
                }
            }
            Some(done) = jobs.join_next() => {
                let (target, result) = done?;
                if let Some((_, key)) = &target {
                    dialing.remove(key);
                }
                let p = match result.context("handshake timed out").and_then(|v| v) {
                    Ok(p) => p,
                    Err(e) => {
                        if failures.allow() {
                            warn!(peer = ?target.as_ref().map(|t| &t.0), "connection failed: {e:#}");
                        }
                        continue;
                    }
                };
                let name = p.peer.name.clone();
                if let Some(old) = desk.by_key(&p.peer.fingerprint) {
                    // If both Macs dial, both keep the lower key's outgoing connection.
                    let prefer_out = d.fingerprint < p.peer.fingerprint.to_ascii_lowercase();
                    if old.outgoing == prefer_out || p.outgoing != prefer_out {
                        p.conn.close(0u32.into(), b"duplicate");
                        continue;
                    }
                    let previous = old.peer.name.clone();
                    desk.remove(&previous);
                }
                let audio = !p.mac && audio_owner(&routing.borrow(), &p.peer);
                if let Some(link) = p.start(&d, updates.clone(), audio) {
                    desk.links.insert(name, link);
                    desk.arm();
                }
            }
            _ = beat.tick() => {
                if let Some(cap) = &desk.cap {
                    cap.checkin();
                    if let Focus::Sending(r) = &desk.focus
                        && (!cap.is_remote() || !r.acked && r.since.elapsed() > ACK_TIMEOUT)
                    {
                        desk.local(None);
                    }
                }
                let current = d.displays();
                if displays != current {
                    desk.local(None);
                    displays = current;
                    for l in desk.links.values().filter(|l| l.mac) {
                        l.send(peers::screen(&d, &l.peer));
                    }
                }
                let mut dead = vec![];
                for (name, l) in &desk.links {
                    if l.last.elapsed() > PEER_SILENT || l.conn.close_reason().is_some() {
                        dead.push(name.clone());
                    } else {
                        l.send(Msg::Heartbeat);
                    }
                }
                for name in dead {
                    desk.remove(&name);
                }
                if let Some(cap) = &desk.cap {
                    cap.peer_ready.store(!desk.links.is_empty(), Ordering::SeqCst);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_peers_keep_audio_on_linux_and_retry_aliases() {
        let peer = |name: &str, key: &str, port, allow_control| Peer {
            name: name.into(),
            addr: Some(([127, 0, 0, 1], port).into()),
            edge: None,
            fingerprint: key.repeat(32),
            allow_control,
        };
        let laptop = peer("laptop", "aa", 7000, true);
        let linux = peer("linux", "bb", 7001, false);
        let alias = peer("alias", "BB", 7002, false);
        let seam = serde_json::from_str(r#"{"monitor":"main","peer":"alias","edge":"right"}"#).unwrap();
        let rules = (vec![laptop.clone(), linux.clone(), alias.clone()], vec![seam]);
        assert!(!audio_owner(&rules, &laptop));
        assert!(audio_owner(&rules, &linux));
        let mut rounds = HashMap::new();
        let targets = dial_targets(&rules.0, &rules.1, &rounds);
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().any(|p| p.addr == alias.addr));
        rounds.insert(linux.fingerprint.clone(), 1);
        assert!(dial_targets(&rules.0, &rules.1, &rounds).iter().any(|p| p.addr == linux.addr));
    }
}
