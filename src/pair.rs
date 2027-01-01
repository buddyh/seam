//! Secure pairing. Two machines that have never met agree on each other's
//! certificate fingerprint without any prior secret:
//!
//! 1. One machine opens a pairing window (it accepts); the other dials it.
//!    They talk on a separate short-lived QUIC endpoint, ALPN `seam-pair/1`,
//!    on the listen port plus one. That endpoint accepts any self-signed
//!    certificate; TLS still proves each side holds its key, and the code
//!    below proves it is the key the human thinks it is. The main endpoint
//!    stays strictly pinned and never sees an unpaired machine.
//! 2. Commit-reveal exchange. The dialer sends `H(nonce_d, fp_d, name_d)`;
//!    the acceptor answers with its own nonce; the dialer reveals `nonce_d`.
//!    Both check the reveal against the commitment and compute a 6-digit
//!    code from both fingerprints, both nonces and both names. A machine in
//!    the middle terminates TLS with its own certificates, so each side
//!    hashes a different fingerprint pair, and a plain relay fails the
//!    reveal check. A cleverer attacker runs two exchanges, one with each
//!    machine, and needs the two codes to match by luck (1 in 10^6). The
//!    dialer commits before it learns the acceptor's nonce, so the attacker
//!    cannot choose nonces afterwards. What it can still do is learn the
//!    acceptor's code once the acceptor's nonce is out, and abort if the
//!    codes differ. That is why an attempt that fails after the acceptor
//!    sent its nonce closes the whole window: the attacker gets one guess
//!    per window (and per dialer run), not a free retry loop.
//! 3. Both people compare the code. Each side confirms locally and sends its
//!    decision. Only when both accept does either side pin the other.
//!
//! The names the machines exchange are not authenticated by anything but the
//! code (they are in its hash), and they are only labels.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::{DEFAULT_PORT, Edge, Peer};
use crate::net;
use crate::state::Daemon;

/// How long a pairing window stays open.
pub const WINDOW: Duration = Duration::from_secs(120);
/// How long connecting and the commit-reveal exchange may take. The human
/// comparing codes is not counted here, only the window.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a new connection may stay silent before its commitment arrives.
const FIRST_MSG_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait for our last message to reach the peer before closing.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_MSG: usize = 4096;
const MAX_NAME: usize = 64;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Wire {
    Commit { name: String, commit: [u8; 32] },
    Nonce { name: String, nonce: [u8; 32] },
    Reveal { nonce: [u8; 32] },
    Decision { accept: bool },
}

async fn write_wire(tx: &mut quinn::SendStream, m: &Wire) -> Result<()> {
    let body = postcard::to_allocvec(m)?;
    tx.write_all(&(body.len() as u32).to_be_bytes()).await?;
    tx.write_all(&body).await?;
    Ok(())
}

async fn read_wire(rx: &mut (impl tokio::io::AsyncReadExt + Unpin)) -> Result<Wire> {
    let mut len = [0u8; 4];
    rx.read_exact(&mut len).await.context("connection ended")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MSG {
        bail!("pairing message of {len} bytes is too large");
    }
    let mut body = vec![0u8; len];
    rx.read_exact(&mut body).await.context("connection ended")?;
    postcard::from_bytes(&body).context("bad pairing message")
}

/// Strips control characters and caps the length. Idempotent, so both sides
/// hash the same string.
pub fn clean_name(s: &str) -> String {
    let t: String = s
        .chars()
        .filter(|c| !c.is_control() && !is_format_char(*c) && !matches!(*c, '\u{2028}' | '\u{2029}'))
        .collect();
    let t: String = t.trim().chars().take(MAX_NAME).collect();
    let t = t.trim();
    if t.is_empty() { "peer".into() } else { t.to_string() }
}

/// Unicode "format" characters (category Cf) that can hide or reorder text:
/// bidi overrides, zero-width marks, joiners and tags.
fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0xE0001 | 0xE0020..=0xE007F)
}

fn random32() -> Result<[u8; 32]> {
    let mut b = [0u8; 32];
    rustls::crypto::ring::default_provider().secure_random.fill(&mut b).map_err(|_| anyhow!("no secure randomness"))?;
    Ok(b)
}

/// SHA-256 over length-prefixed parts, so no two inputs share an encoding.
fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u32).to_be_bytes());
        h.update(p);
    }
    h.finalize().into()
}

fn commitment(nonce_d: &[u8; 32], fp_d: &str, name_d: &str) -> [u8; 32] {
    hash(&[b"seam-commit", nonce_d, fp_d.to_ascii_lowercase().as_bytes(), name_d.as_bytes()])
}

/// The six digits both people compare.
fn sas(fp_d: &str, fp_a: &str, nd: &[u8; 32], na: &[u8; 32], name_d: &str, name_a: &str) -> String {
    let d = hash(&[
        b"seam-sas",
        fp_d.to_ascii_lowercase().as_bytes(),
        fp_a.to_ascii_lowercase().as_bytes(),
        nd,
        na,
        name_d.as_bytes(),
        name_a.as_bytes(),
    ]);
    format!("{:06}", u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000)
}

/// This machine, as it presents itself.
pub struct Me {
    pub name: String,
    pub fingerprint: String,
}

/// A decision from the local human, or an abort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Confirm(bool),
    Cancel,
}

/// Progress a session reports while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Both machines agree on `code`; ask the human to compare it.
    Code { code: String, peer_name: String, fingerprint: String },
    /// The local human accepted; waiting for the other side.
    Confirmed,
}

/// The other machine, once both sides accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    /// The name the other machine gave itself.
    pub name: String,
    /// The fingerprint of the certificate it presented.
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Failed(String),
    /// The local human declined or cancelled.
    Cancelled,
    Timeout,
}

impl From<anyhow::Error> for End {
    fn from(e: anyhow::Error) -> Self {
        End::Failed(format!("{e:#}"))
    }
}

/// How a session talks to the outside: commands in, events out.
pub struct Ui<'a> {
    pub cmds: &'a mut mpsc::UnboundedReceiver<Cmd>,
    pub emit: &'a (dyn Fn(Event) + Send + Sync),
}

/// A finished exchange waiting for the humans.
struct Exchanged {
    conn: quinn::Connection,
    tx: quinn::SendStream,
    rx: quinn::RecvStream,
    code: String,
    peer: Paired,
}

async fn cancelled(cmds: &mut mpsc::UnboundedReceiver<Cmd>) {
    loop {
        match cmds.recv().await {
            Some(Cmd::Cancel) | None => return,
            Some(Cmd::Confirm(_)) => {}
        }
    }
}

/// Dialer side: connect to the pairing port at `addr` and run the exchange.
pub async fn dial(ep: &quinn::Endpoint, addr: SocketAddr, me: &Me, ui: Ui<'_>) -> Result<Paired, End> {
    let attempt = async {
        let conn = ep.connect(addr, "seam")?.await.with_context(|| format!("connecting to {addr}"))?;
        let fp_a = net::peer_fingerprint(&conn).context("the other machine sent no certificate")?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let nd = random32()?;
        let name_d = clean_name(&me.name);
        let commit = commitment(&nd, &me.fingerprint, &name_d);
        write_wire(&mut tx, &Wire::Commit { name: name_d.clone(), commit }).await?;
        let Wire::Nonce { name, nonce: na } = read_wire(&mut rx).await? else { bail!("expected the acceptor's nonce") };
        let name_a = clean_name(&name);
        write_wire(&mut tx, &Wire::Reveal { nonce: nd }).await?;
        let code = sas(&me.fingerprint, &fp_a, &nd, &na, &name_d, &name_a);
        Ok::<_, anyhow::Error>(Exchanged { conn, tx, rx, code, peer: Paired { name: name_a, fingerprint: fp_a } })
    };
    let ex = tokio::select! {
        r = tokio::time::timeout(EXCHANGE_TIMEOUT, attempt) => r.map_err(|_| End::Failed("the other machine did not answer in time".into()))??,
        () = cancelled(ui.cmds) => return Err(End::Cancelled),
    };
    decide(ex, ui).await
}

/// Acceptor side: wait on the pairing endpoint for a dialer and run the
/// exchange. An attempt that fails before this side has revealed its nonce
/// (a stranger, a stall, a bad commitment) is dropped and the window stays
/// open. Once the nonce is out, any failure ends the session: a man in the
/// middle learns the acceptor's code from that nonce, and if it could abort
/// and try again it would grind until the two codes happened to match.
pub async fn accept(ep: &quinn::Endpoint, me: &Me, ui: Ui<'_>) -> Result<Paired, End> {
    let mut dropped = 0u32;
    loop {
        let incoming = tokio::select! {
            i = ep.accept() => i.ok_or_else(|| End::Failed("the pairing endpoint closed".into()))?,
            () = cancelled(ui.cmds) => return Err(End::Cancelled),
        };
        // Attempts are served one at a time, so a spoofed flood must not
        // hold the window: only a proven source address gets a handshake.
        let Some(incoming) = net::validated(incoming) else { continue };
        let nonce_sent = std::sync::atomic::AtomicBool::new(false);
        let attempt = async {
            // A silent connection must not hold the window for long: the
            // handshake, the stream and the commitment share one short budget.
            let early = async {
                let conn = incoming.await.context("handshake failed")?;
                let (tx, mut rx) = match conn.accept_bi().await {
                    Ok(s) => s,
                    Err(e) => {
                        conn.close(1u32.into(), b"pairing attempt failed");
                        return Err(anyhow!(e));
                    }
                };
                let first = read_wire(&mut rx).await;
                Ok::<_, anyhow::Error>((conn, tx, rx, first))
            };
            let (conn, mut tx, mut rx, first) = tokio::time::timeout(FIRST_MSG_TIMEOUT, early)
                .await
                .map_err(|_| anyhow!("no commitment arrived in time"))??;
            let result = async {
                let fp_d = net::peer_fingerprint(&conn).context("the other machine sent no certificate")?;
                let first = first?;
                let Wire::Commit { name, commit } = first else { bail!("expected a commitment") };
                let name_d = clean_name(&name);
                let na = random32()?;
                let name_a = clean_name(&me.name);
                // Flip the flag before any byte of `na` can leave: a peer that
                // reads part of the message and then stalls the write must
                // still count as having seen the nonce.
                nonce_sent.store(true, Ordering::SeqCst);
                write_wire(&mut tx, &Wire::Nonce { name: name_a.clone(), nonce: na }).await?;
                let Wire::Reveal { nonce: nd } = read_wire(&mut rx).await? else { bail!("expected the reveal") };
                if commitment(&nd, &fp_d, &name_d) != commit {
                    bail!("the reveal does not match the commitment (someone is tampering with the exchange)");
                }
                let code = sas(&fp_d, &me.fingerprint, &nd, &na, &name_d, &name_a);
                Ok::<_, anyhow::Error>((tx, rx, code, Paired { name: name_d, fingerprint: fp_d }))
            }
            .await;
            match result {
                Ok((tx, rx, code, peer)) => Ok(Exchanged { conn, tx, rx, code, peer }),
                Err(e) => {
                    conn.close(1u32.into(), b"pairing attempt failed");
                    Err(e)
                }
            }
        };
        let ex = tokio::select! {
            r = tokio::time::timeout(EXCHANGE_TIMEOUT, attempt) => r,
            () = cancelled(ui.cmds) => return Err(End::Cancelled),
        };
        let reason = match ex {
            Ok(Ok(ex)) => return decide(ex, ui).await,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "it stalled".to_string(),
        };
        if nonce_sent.load(Ordering::SeqCst) {
            warn!("pairing attempt aborted after the nonce was sent: {reason}");
            return Err(End::Failed(
                "a pairing attempt was aborted part way; possible tampering. Window closed".into(),
            ));
        }
        // Log the first few drops only, so a flood cannot fill the log.
        dropped += 1;
        if dropped <= 3 {
            warn!("pairing attempt dropped: {reason}");
        } else if dropped == 4 {
            warn!("more pairing attempts dropped; not logging them");
        }
    }
}

/// Shows the code, then waits until both humans have decided. Pins nothing
/// itself: the caller stores the returned peer.
async fn decide(ex: Exchanged, ui: Ui<'_>) -> Result<Paired, End> {
    let Exchanged { conn, mut tx, mut rx, code, peer } = ex;
    (ui.emit)(Event::Code { code, peer_name: peer.name.clone(), fingerprint: peer.fingerprint.clone() });
    let (mut mine, mut theirs) = (false, false);
    let result = {
        // One read for the peer's decision, kept across loop turns so a
        // command arriving first never cuts it off half way.
        let their_decision = read_wire(&mut rx);
        tokio::pin!(their_decision);
        loop {
            tokio::select! {
                cmd = ui.cmds.recv() => match cmd {
                    Some(Cmd::Confirm(true)) => {
                        if !mine {
                            if let Err(e) = write_wire(&mut tx, &Wire::Decision { accept: true }).await {
                                break Err(End::from(e));
                            }
                            mine = true;
                            (ui.emit)(Event::Confirmed);
                            if theirs { break Ok(()) }
                        }
                    }
                    Some(Cmd::Confirm(false) | Cmd::Cancel) | None => {
                        let _ = write_wire(&mut tx, &Wire::Decision { accept: false }).await;
                        break Err(End::Cancelled);
                    }
                },
                msg = &mut their_decision, if !theirs => match msg {
                    Ok(Wire::Decision { accept: true }) => {
                        theirs = true;
                        if mine { break Ok(()) }
                    }
                    Ok(Wire::Decision { accept: false }) => {
                        break Err(End::Failed("the other machine declined the code".into()));
                    }
                    Ok(_) => break Err(End::Failed("unexpected pairing message".into())),
                    Err(e) => break Err(End::Failed(format!("lost the other machine: {e:#}"))),
                },
            }
        }
    };
    let _ = tx.finish();
    let _ = tokio::time::timeout(FLUSH_TIMEOUT, tx.stopped()).await;
    conn.close(0u32.into(), b"pairing finished");
    result.map(|()| peer)
}

// The pairing window, as the daemon runs it.

/// What a client asks for. With `addr` the daemon dials that machine; without
/// it opens a window and waits to be dialled.
#[derive(Debug, Default, Clone)]
pub struct Request {
    /// `host`, `host:port` or `ip:port` of the other machine's seam port.
    pub addr: Option<String>,
    /// The other machine's seam port when `addr` has none (default 7461).
    pub port: Option<u16>,
    /// What to call the other machine here. Defaults to the name it gave.
    pub name: Option<String>,
    /// Where its screen sits. Stored only when dialling; defaults to right.
    pub edge: Option<Edge>,
}

struct Active {
    id: u64,
    cmds: mpsc::UnboundedSender<Cmd>,
    can_confirm: bool,
}

struct Shared {
    state: watch::Sender<Value>,
    active: Mutex<Option<Active>>,
    next_id: AtomicU64,
    window_ms: AtomicU64,
}

/// The pairing window of one daemon: at most one session at a time.
pub struct Pairing(Arc<Shared>);

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Merges fields into the state of session `id`. A session that was
    /// replaced or finished can no longer write.
    fn update(&self, id: u64, state: &str, extra: Value, can_confirm: Option<bool>) {
        let mut a = self.lock();
        let Some(act) = a.as_mut().filter(|x| x.id == id) else { return };
        if let Some(c) = can_confirm {
            act.can_confirm = c;
        }
        self.merge(state, extra);
    }

    fn merge(&self, state: &str, extra: Value) {
        self.state.send_modify(|v| {
            v["state"] = json!(state);
            if let Some(o) = extra.as_object() {
                for (k, x) in o {
                    v[k] = x.clone();
                }
            }
        });
    }

    /// Writes the last state of session `id` and frees the slot.
    fn finish(&self, id: u64, state: &str, extra: Value) {
        let mut a = self.lock();
        if a.as_ref().is_some_and(|x| x.id == id) {
            *a = None;
            self.merge(state, extra);
        }
    }
}

impl Pairing {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            state: watch::channel(Value::Null).0,
            active: Mutex::new(None),
            next_id: AtomicU64::new(1),
            window_ms: AtomicU64::new(WINDOW.as_millis() as u64),
        }))
    }

    #[cfg(test)]
    pub fn set_window(&self, d: Duration) {
        self.0.window_ms.store(d.as_millis() as u64, Ordering::SeqCst);
    }

    fn window(&self) -> Duration {
        Duration::from_millis(self.0.window_ms.load(Ordering::SeqCst))
    }

    /// The current or most recent state; null before the first pairing.
    pub fn state(&self) -> Value {
        self.0.state.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Value> {
        self.0.state.subscribe()
    }

    /// Records the human's decision on the code shown.
    pub fn confirm(&self, accept: bool) -> Result<()> {
        let mut a = self.0.lock();
        let act = a.as_mut().context("no pairing in progress")?;
        if !act.can_confirm {
            bail!("there is no code to confirm right now");
        }
        act.can_confirm = false;
        let _ = act.cmds.send(Cmd::Confirm(accept));
        Ok(())
    }

    /// Cancels pairing `id` only if it is still the one running.
    pub fn cancel_id(&self, id: u64) {
        if let Some(a) = self.0.lock().as_ref().filter(|a| a.id == id) {
            let _ = a.cmds.send(Cmd::Cancel);
        }
    }

    /// Aborts the running pairing. Returns false if there was none.
    pub fn cancel(&self) -> bool {
        match self.0.lock().as_ref() {
            Some(act) => act.cmds.send(Cmd::Cancel).is_ok(),
            None => false,
        }
    }

    /// Starts pairing and returns the first state. Needs a Tokio runtime.
    #[cfg(test)]
    pub fn start(&self, daemon: Arc<Daemon>, req: Request) -> Result<Value> {
        self.start_session(daemon, req).map(|(_, first)| first)
    }

    /// Like `start`, and also returns the id of the session it began.
    pub fn start_session(&self, daemon: Arc<Daemon>, req: Request) -> Result<(u64, Value)> {
        let identity = daemon.identity()?;
        let me = Me { name: daemon.name(), fingerprint: identity.fingerprint() };
        let window = self.window();
        let dial_target = req.addr.clone();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let id = self.0.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut a = self.0.lock();
            if a.is_some() {
                bail!("a pairing is already in progress; cancel it first");
            }
            *a = Some(Active { id, cmds: cmd_tx, can_confirm: false });
        }
        // An accepting machine binds its pairing port now, so a busy port is
        // an error for the caller instead of a silent failure later.
        let opened = match &dial_target {
            Some(_) => Ok((None, None)),
            None => open_window(&daemon, &identity).map(|(ep, port)| (Some(ep), Some(port))),
        };
        let (accept_ep, pair_port) = match opened {
            Ok(v) => v,
            Err(e) => {
                *self.0.lock() = None;
                return Err(e);
            }
        };
        let mode = if dial_target.is_some() { "dial" } else { "accept" };
        let mut first = json!({ "state": "waiting", "mode": mode, "expires_in": window.as_secs() });
        if let Some(p) = pair_port {
            first["pair_port"] = json!(p);
        }
        self.0.state.send_replace(first.clone());

        let shared = self.0.clone();
        tokio::spawn(async move {
            let emit_shared = shared.clone();
            let emit_daemon = daemon.clone();
            let label = req.name.as_deref().map(clean_name);
            let emit = move |ev: Event| match ev {
                Event::Code { code, peer_name, fingerprint } => {
                    notify_code(&code, &peer_name);
                    // Tell the person now what confirming will do.
                    let (saved_as, replaces) =
                        emit_daemon.pair_preview(label.as_deref().unwrap_or(&peer_name), &fingerprint);
                    emit_shared.update(
                        id,
                        "code",
                        json!({
                            "code": code, "peer_name": peer_name, "fingerprint": fingerprint,
                            "saved_as": saved_as, "replaces": replaces,
                        }),
                        Some(true),
                    );
                }
                Event::Confirmed => emit_shared.update(id, "confirmed", json!({}), Some(false)),
            };
            let ui = Ui { cmds: &mut cmd_rx, emit: &emit };
            let session = async {
                match (dial_target, accept_ep.as_ref()) {
                    (Some(target), _) => {
                        let main = resolve(&target, req.port.unwrap_or(DEFAULT_PORT)).await.map_err(End::from)?;
                        let port =
                            main.port().checked_add(1).context("the peer's port has no pairing port above it")?;
                        let ep = net::pairing_endpoint(&identity, None)?;
                        let r = dial(&ep, SocketAddr::new(main.ip(), port), &me, ui).await;
                        ep.close(0u32.into(), b"pairing over");
                        r.map(|p| (p, Some(main)))
                    }
                    (None, Some(ep)) => accept(ep, &me, ui).await.map(|p| (p, None)),
                    (None, None) => Err(End::Failed("no pairing endpoint".into())),
                }
            };
            let result = tokio::time::timeout(window, session).await.unwrap_or(Err(End::Timeout));
            if let Some(ep) = accept_ep {
                // Free the port before reporting, so a new window can open at once.
                ep.close(0u32.into(), b"pairing over");
                let _ = tokio::time::timeout(Duration::from_secs(1), ep.wait_idle()).await;
            }
            match result {
                Ok((paired, main)) => {
                    let name = req.name.as_deref().map(clean_name).unwrap_or_else(|| paired.name.clone());
                    let peer = Peer {
                        allow_control: false,
                        name,
                        fingerprint: paired.fingerprint.clone(),
                        addr: main,
                        edge: main.and(req.edge.or(Some(Edge::Right))),
                    };
                    match daemon.peer_pair(peer) {
                        Ok(name) => {
                            info!(peer = %name, fingerprint = %paired.fingerprint, "paired");
                            shared.finish(id, "done", json!({ "peer_name": name, "fingerprint": paired.fingerprint }));
                        }
                        Err(e) => shared.finish(id, "failed", json!({ "error": format!("saving the peer: {e:#}") })),
                    }
                }
                Err(End::Failed(e)) => {
                    warn!("pairing failed: {e}");
                    shared.finish(id, "failed", json!({ "error": e }));
                }
                Err(End::Cancelled) => shared.finish(id, "cancelled", json!({})),
                Err(End::Timeout) => shared.finish(id, "timeout", json!({ "error": "the pairing window closed" })),
            }
        });
        Ok((id, first))
    }
}

/// Binds the pairing port: the listen port plus one.
fn open_window(daemon: &Daemon, id: &net::Identity) -> Result<(quinn::Endpoint, u16)> {
    let listen = daemon.listen_addr();
    let port = listen.port().checked_add(1).context("the listen port has no pairing port above it")?;
    let bind = SocketAddr::new(listen.ip(), port);
    let ep = net::pairing_endpoint(id, Some(bind)).with_context(|| format!("cannot open the pairing port {bind}"))?;
    Ok((ep, port))
}

/// Resolves `host`, `host:port` or `ip:port`. Prefers IPv4, which is what
/// the dialling endpoint binds.
async fn resolve(target: &str, default_port: u16) -> Result<SocketAddr> {
    if let Ok(sa) = target.parse::<SocketAddr>() {
        return Ok(sa);
    }
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    let (host, port) = match target.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().unwrap_or(default_port)),
        _ => (target, default_port),
    };
    let found: Vec<SocketAddr> =
        tokio::net::lookup_host((host, port)).await.with_context(|| format!("cannot resolve {host}"))?.collect();
    found.iter().find(|a| a.is_ipv4()).or(found.first()).copied().with_context(|| format!("no address for {host}"))
}

/// Shows the code on the desktop where a notification daemon exists, so a
/// headless-looking Linux box still tells its user. Best effort.
#[cfg(target_os = "linux")]
fn notify_code(code: &str, peer: &str) {
    // Notification bodies are Pango markup; the peer name is not trusted.
    let body = format!(
        "Code {code} from {}. Compare it with the other screen, then answer in `seam pair`.",
        peer.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    );
    let child = tokio::process::Command::new("notify-send")
        .args(["--app-name=seam", "--expire-time=60000", "--", "Seam pairing", &body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut c) = child {
        tokio::spawn(async move {
            let _ = c.wait().await;
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn notify_code(_: &str, _: &str) {}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{Config, Features};
    use crate::net::testing::ident;
    use crate::state::{Daemon, Role};
    use tokio::sync::mpsc::unbounded_channel;

    const T: Duration = Duration::from_secs(8);

    fn me(name: &str, id: &net::Identity) -> Me {
        Me { name: name.into(), fingerprint: id.fingerprint() }
    }

    /// One side of an in-process session, driven by a test.
    struct Side {
        cmds: mpsc::UnboundedSender<Cmd>,
        events: mpsc::UnboundedReceiver<Event>,
        task: tokio::task::JoinHandle<Result<Paired, End>>,
    }

    enum Role2 {
        Dial(SocketAddr),
        Accept,
    }

    fn side(id: &net::Identity, name: &str, role: Role2, ep: quinn::Endpoint) -> Side {
        let (cmds, mut cmd_rx) = unbounded_channel();
        let (ev_tx, events) = unbounded_channel();
        let me = me(name, id);
        let task = tokio::spawn(async move {
            let emit = move |e: Event| {
                let _ = ev_tx.send(e);
            };
            let ui = Ui { cmds: &mut cmd_rx, emit: &emit };
            match role {
                Role2::Dial(addr) => dial(&ep, addr, &me, ui).await,
                Role2::Accept => accept(&ep, &me, ui).await,
            }
        });
        Side { cmds, events, task }
    }

    async fn code_of(s: &mut Side) -> String {
        match tokio::time::timeout(T, s.events.recv()).await.expect("a code in time").expect("event") {
            Event::Code { code, .. } => code,
            other => panic!("expected a code, got {other:?}"),
        }
    }

    fn listener(id: &net::Identity) -> (quinn::Endpoint, SocketAddr) {
        let ep = net::pairing_endpoint(id, Some("127.0.0.1:0".parse().unwrap())).unwrap();
        let addr = ep.local_addr().unwrap();
        (ep, addr)
    }

    fn dialer(id: &net::Identity) -> quinn::Endpoint {
        net::pairing_endpoint(id, None).unwrap()
    }

    #[tokio::test]
    async fn both_sides_show_the_same_code_and_pin_each_other() {
        let (ia, id_) = (ident(), ident());
        let (ep_a, addr) = listener(&ia);
        let mut a = side(&ia, "linux-box", Role2::Accept, ep_a);
        let mut d = side(&id_, "mac", Role2::Dial(addr), dialer(&id_));
        let (ca, cd) = (code_of(&mut a).await, code_of(&mut d).await);
        assert_eq!(ca, cd, "both humans must see the same code");
        assert_eq!(ca.len(), 6);
        assert!(ca.chars().all(|c| c.is_ascii_digit()));
        a.cmds.send(Cmd::Confirm(true)).unwrap();
        d.cmds.send(Cmd::Confirm(true)).unwrap();
        let (ra, rd) = (a.task.await.unwrap().unwrap(), d.task.await.unwrap().unwrap());
        assert_eq!(ra, Paired { name: "mac".into(), fingerprint: id_.fingerprint() });
        assert_eq!(rd, Paired { name: "linux-box".into(), fingerprint: ia.fingerprint() });
    }

    #[tokio::test]
    async fn a_decline_on_either_side_pins_nothing() {
        for decliner_is_dialer in [true, false] {
            let (ia, id_) = (ident(), ident());
            let (ep_a, addr) = listener(&ia);
            let mut a = side(&ia, "linux-box", Role2::Accept, ep_a);
            let mut d = side(&id_, "mac", Role2::Dial(addr), dialer(&id_));
            code_of(&mut a).await;
            code_of(&mut d).await;
            let (decliner, other) = if decliner_is_dialer { (&d, &a) } else { (&a, &d) };
            decliner.cmds.send(Cmd::Confirm(false)).unwrap();
            // The other human may still say yes; it must not matter.
            let _ = other.cmds.send(Cmd::Confirm(true));
            let (ra, rd) = (a.task.await.unwrap(), d.task.await.unwrap());
            let (dec, oth) = if decliner_is_dialer { (rd, ra) } else { (ra, rd) };
            assert_eq!(dec, Err(End::Cancelled));
            assert!(matches!(oth, Err(End::Failed(ref m)) if m.contains("declined")), "{oth:?}");
        }
    }

    /// A relay with its own certificates that forwards messages untouched.
    /// It cannot make a valid exchange: the dialer's commitment names the
    /// dialer's real fingerprint, which the acceptor never sees.
    async fn naive_relay(real: SocketAddr) -> SocketAddr {
        let m = ident();
        let (ep_in, addr) = listener(&m);
        let ep_out = dialer(&ident());
        tokio::spawn(async move {
            let inc = ep_in.accept().await.unwrap().await.unwrap();
            let out = ep_out.connect(real, "seam").unwrap().await.unwrap();
            let (mut tx_d, mut rx_d) = inc.accept_bi().await.unwrap();
            let (mut tx_a, mut rx_a) = out.open_bi().await.unwrap();
            let commit = read_wire(&mut rx_d).await.unwrap();
            write_wire(&mut tx_a, &commit).await.unwrap();
            let nonce = read_wire(&mut rx_a).await.unwrap();
            write_wire(&mut tx_d, &nonce).await.unwrap();
            let reveal = read_wire(&mut rx_d).await.unwrap();
            write_wire(&mut tx_a, &reveal).await.unwrap();
            let up = async {
                while let Ok(m) = read_wire(&mut rx_d).await {
                    let _ = write_wire(&mut tx_a, &m).await;
                }
            };
            let down = async {
                while let Ok(m) = read_wire(&mut rx_a).await {
                    let _ = write_wire(&mut tx_d, &m).await;
                }
            };
            tokio::select! { () = up => {}, () = down => {} }
            inc.close(0u32.into(), b"relay done");
            out.close(0u32.into(), b"relay done");
        });
        addr
    }

    /// A machine that plays acceptor to the real dialer and dialer to the
    /// real acceptor, each with a full valid exchange of its own. This is the
    /// best a man in the middle can do. Returns where the dialer should
    /// connect, plus the two sessions to keep them alive.
    fn smart_mitm(real: SocketAddr) -> (SocketAddr, Side, Side) {
        let (m_in, m_out) = (ident(), ident());
        let (ep_in, addr) = listener(&m_in);
        let to_dialer = side(&m_in, "linux-box", Role2::Accept, ep_in);
        let to_acceptor = side(&m_out, "mac", Role2::Dial(real), dialer(&m_out));
        (addr, to_dialer, to_acceptor)
    }

    #[tokio::test]
    async fn a_man_in_the_middle_makes_the_codes_differ() {
        let (ia, id_) = (ident(), ident());
        let (ep_a, real) = listener(&ia);
        let mut a = side(&ia, "linux-box", Role2::Accept, ep_a);
        let (via, _m1, _m2) = smart_mitm(real);
        let mut d = side(&id_, "mac", Role2::Dial(via), dialer(&id_));
        let (ca, cd) = (code_of(&mut a).await, code_of(&mut d).await);
        assert_ne!(ca, cd, "the humans must see different codes when a third party sits between them");
        // Seeing different codes, both decline and nothing is paired.
        a.cmds.send(Cmd::Confirm(false)).unwrap();
        d.cmds.send(Cmd::Confirm(false)).unwrap();
        assert!(a.task.await.unwrap().is_err());
        assert!(d.task.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_relay_with_other_certificates_never_reaches_a_code() {
        let (ia, id_) = (ident(), ident());
        let (ep_a, real) = listener(&ia);
        let (_cmds, mut cmd_rx) = unbounded_channel();
        let (ev_tx, mut events) = unbounded_channel();
        let me_a = me("linux-box", &ia);
        let acceptor = tokio::spawn(async move {
            let emit = move |e: Event| {
                let _ = ev_tx.send(e);
            };
            accept(&ep_a, &me_a, Ui { cmds: &mut cmd_rx, emit: &emit }).await
        });
        let via = naive_relay(real).await;
        let mut d = side(&id_, "mac", Role2::Dial(via), dialer(&id_));
        // The acceptor rejects the reveal, shows nothing, and closes the window.
        let r = tokio::time::timeout(T, acceptor).await.expect("acceptor ends").unwrap();
        assert!(matches!(r, Err(End::Failed(ref m)) if m.contains("aborted part way")), "{r:?}");
        assert!(events.try_recv().is_err(), "no code was shown on the acceptor");
        // The dialer saw a code, but the other side never answers.
        code_of(&mut d).await;
        let r = tokio::time::timeout(T, d.task).await.expect("dialer ends").unwrap();
        assert!(matches!(r, Err(End::Failed(_))), "{r:?}");
    }

    /// The grind attack: learn the acceptor's nonce, then abort and retry
    /// until a code matches. One abort after the nonce must end the window,
    /// so the second try finds nobody listening.
    #[tokio::test]
    async fn aborting_after_the_nonce_closes_the_window() {
        let ia = ident();
        let (ep_a, addr) = listener(&ia);
        let (_cmds, mut cmd_rx) = unbounded_channel();
        let me_a = me("linux-box", &ia);
        let acceptor = tokio::spawn(async move {
            let emit = |_: Event| {};
            let r = accept(&ep_a, &me_a, Ui { cmds: &mut cmd_rx, emit: &emit }).await;
            ep_a.close(0u32.into(), b"window closed");
            r
        });
        let attacker = ident();
        let ep = dialer(&attacker);
        let conn = ep.connect(addr, "seam").unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let commit = commitment(&[7; 32], &attacker.fingerprint(), "x");
        write_wire(&mut tx, &Wire::Commit { name: "x".into(), commit }).await.unwrap();
        // The attacker now has the acceptor's nonce, and so its code.
        assert!(matches!(read_wire(&mut rx).await.unwrap(), Wire::Nonce { .. }));
        conn.close(0u32.into(), b"not the code I wanted");
        let r = tokio::time::timeout(T, acceptor).await.expect("acceptor ends").unwrap();
        assert!(matches!(r, Err(End::Failed(ref m)) if m.contains("possible tampering")), "{r:?}");
        // A second try cannot get an exchange going.
        let again = ep.connect(addr, "seam").unwrap();
        assert!(tokio::time::timeout(T, again).await.unwrap().is_err(), "the window must be closed");
    }

    /// A stingier grind: the attacker allows the acceptor to send everything
    /// except the last byte of its nonce, reads that much and aborts. The
    /// acceptor's write never completes, but 31 of 32 nonce bytes have left,
    /// so this must close the window like any other abort after the nonce.
    #[tokio::test]
    async fn a_partly_sent_nonce_closes_the_window() {
        let ia = ident();
        let (ep_a, addr) = listener(&ia);
        let (_cmds, mut cmd_rx) = unbounded_channel();
        let me_a = me("linux-box", &ia);
        let acceptor = tokio::spawn(async move {
            let emit = |_: Event| {};
            accept(&ep_a, &me_a, Ui { cmds: &mut cmd_rx, emit: &emit }).await
        });
        let attacker = ident();
        // 4-byte length prefix, enum tag, name length, name, 32 nonce bytes.
        let body_len = 1 + 1 + "linux-box".len() + 32;
        let credit = 4 + body_len - 1;
        let ep = net::pairing_endpoint_with_window(&attacker, None, credit as u32).unwrap();
        let conn = ep.connect(addr, "seam").unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let commit = commitment(&[7; 32], &attacker.fingerprint(), "x");
        write_wire(&mut tx, &Wire::Commit { name: "x".into(), commit }).await.unwrap();
        let mut buf = vec![0u8; credit];
        rx.read_exact(&mut buf).await.unwrap();
        conn.close(0u32.into(), b"not the code I wanted");
        let r = tokio::time::timeout(T, acceptor).await.expect("the window closes").unwrap();
        assert!(matches!(r, Err(End::Failed(ref m)) if m.contains("possible tampering")), "{r:?}");
    }

    /// A connection that stays silent before its commitment does not keep
    /// the window busy for the full exchange timeout.
    #[tokio::test]
    async fn a_silent_connection_is_dropped_quickly() {
        let (ia, id_) = (ident(), ident());
        let (ep_a, addr) = listener(&ia);
        let mut a = side(&ia, "linux-box", Role2::Accept, ep_a);
        let silent = dialer(&ident());
        let conn = silent.connect(addr, "seam").unwrap().await.unwrap();
        let (mut tx, _rx) = conn.open_bi().await.unwrap();
        tx.write_all(&[0]).await.unwrap(); // opens the stream, sends no commitment
        let started = std::time::Instant::now();
        let mut d = side(&id_, "mac", Role2::Dial(addr), dialer(&id_));
        let (ca, cd) = (code_of(&mut a).await, code_of(&mut d).await);
        assert_eq!(ca, cd);
        assert!(started.elapsed() < Duration::from_secs(6), "waited {:?}", started.elapsed());
    }

    /// Accepts on a main endpoint like the daemon does and hands over each
    /// connection that completes its handshake.
    fn serve_main(ep: quinn::Endpoint) -> mpsc::UnboundedReceiver<quinn::Connection> {
        let (tx, rx) = unbounded_channel();
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(c) = inc.await {
                        let _ = tx.send(c);
                    }
                });
            }
        });
        rx
    }

    /// A stranger on the pairing port gets one stream and nothing more.
    #[tokio::test]
    async fn the_pairing_port_allows_a_single_stream() {
        let (acc, stranger) = (ident(), ident());
        let (ep, addr) = listener(&acc);
        let server = tokio::spawn(async move {
            let conn = ep.accept().await.unwrap().await.unwrap();
            conn.closed().await;
        });
        let conn = dialer(&stranger).connect(addr, "seam").unwrap().await.unwrap();
        let (mut tx, _rx) = conn.open_bi().await.unwrap();
        tx.write_all(b"x").await.unwrap();
        let more = Duration::from_millis(500);
        assert!(tokio::time::timeout(more, conn.open_bi()).await.is_err(), "a second stream must wait");
        assert!(tokio::time::timeout(more, conn.open_uni()).await.is_err(), "no uni streams");
        assert!(conn.send_datagram(bytes::Bytes::from_static(b"d")).is_err(), "no datagrams");
        conn.close(0u32.into(), b"done");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn the_main_endpoint_refuses_the_pairing_protocol() {
        // The main endpoint speaks another ALPN, so a pairing dial to it fails.
        let (a, d) = (ident(), ident());
        let cfg = Config {
            name: "a".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: vec![],
            seams: vec![],
        };
        let main = net::endpoint(&a, &cfg, true).unwrap();
        let addr = main.local_addr().unwrap();
        let _accepted = serve_main(main);
        let ep = dialer(&d);
        let attempt = tokio::time::timeout(T, ep.connect(addr, "seam").unwrap()).await.unwrap();
        assert!(attempt.is_err());
    }

    // The daemon-level behaviour.

    /// Two ports in a row that are free right now.
    fn free_port_pair() -> u16 {
        loop {
            let a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let p = a.local_addr().unwrap().port();
            if p < 65000 && std::net::UdpSocket::bind(("127.0.0.1", p + 1)).is_ok() {
                return p;
            }
        }
    }

    pub(crate) struct Node {
        _dir: tempfile::TempDir,
        pub daemon: Arc<Daemon>,
        pub id: net::Identity,
        pub listen: u16,
    }

    pub(crate) fn node(name: &str) -> Node {
        let dir = tempfile::tempdir().unwrap();
        let id = ident();
        let listen = free_port_pair();
        let cfg = Config {
            name: name.into(),
            listen: format!("127.0.0.1:{listen}").parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: vec![],
            seams: vec![],
        };
        let path = dir.path().join("config.toml");
        cfg.save_to(&path).unwrap();
        let daemon = Daemon::new(Role::Source, cfg, id.fingerprint(), false, path);
        daemon.set_identity(id.clone());
        Node { _dir: dir, daemon, id, listen }
    }

    async fn reach(rx: &mut watch::Receiver<Value>, state: &str) -> Value {
        tokio::time::timeout(T, rx.wait_for(|v| v["state"] == state))
            .await
            .unwrap_or_else(|_| panic!("state {state} not reached"))
            .unwrap()
            .clone()
    }

    fn dial_req(to: &Node) -> Request {
        Request {
            addr: Some(format!("127.0.0.1:{}", to.listen)),
            name: Some("linux-box".into()),
            // No edge: the dialer must still save a usable one (right).
            edge: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn pairing_adds_the_peer_live_without_a_restart() {
        let (mac, linux) = (node("mac"), node("linux-box-host"));
        // The Linux box's main endpoint is already up and trusts nobody.
        let linux_cfg = Config {
            name: "n".into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Features::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: vec![],
            seams: vec![],
        };
        let linux_main = net::endpoint_live(&linux.id, &linux_cfg, true, linux.daemon.allowed()).unwrap();
        let linux_addr = linux_main.local_addr().unwrap();
        let mut accepted = serve_main(linux_main);
        let mac_main = net::endpoint_live(&mac.id, &linux_cfg, false, mac.daemon.allowed()).unwrap();
        let before = tokio::time::timeout(T, mac_main.connect(linux_addr, "seam").unwrap()).await.unwrap();
        // TLS 1.3 may let the dialer finish first; the listener must close it.
        if let Ok(c) = before {
            tokio::time::timeout(T, c.closed()).await.expect("an unpaired machine is cut off");
        }
        assert!(accepted.try_recv().is_err(), "an unpaired machine never gets a session");

        let (mut rn, mut rm) = (linux.daemon.pair.subscribe(), mac.daemon.pair.subscribe());
        let first = linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        assert_eq!(first["state"], "waiting");
        assert_eq!(first["pair_port"], linux.listen + 1);
        mac.daemon.pair.start(mac.daemon.clone(), dial_req(&linux)).unwrap();
        let (cn, cm) = (reach(&mut rn, "code").await, reach(&mut rm, "code").await);
        assert_eq!(cn["code"], cm["code"]);
        assert_eq!(cm["peer_name"], "linux-box-host");
        assert_eq!(cn["peer_name"], "mac");
        assert_eq!(cm["fingerprint"], linux.id.fingerprint());
        linux.daemon.pair.confirm(true).unwrap();
        // Confirming twice is an error, and nothing is pinned until both agree.
        assert!(linux.daemon.pair.confirm(true).is_err());
        assert!(linux.daemon.routing_snapshot().0.is_empty() && mac.daemon.routing_snapshot().0.is_empty());
        mac.daemon.pair.confirm(true).unwrap();
        let (dn, dm) = (reach(&mut rn, "done").await, reach(&mut rm, "done").await);
        assert_eq!(dm["peer_name"], "linux-box");
        assert_eq!(dn["peer_name"], "mac");

        // The dialer stored the address and edge; the acceptor stored neither.
        let p = mac.daemon.peer("linux-box").unwrap();
        assert_eq!(p.addr, Some(format!("127.0.0.1:{}", linux.listen).parse().unwrap()));
        assert_eq!(p.edge, Some(Edge::Right));
        assert_eq!(p.fingerprint, linux.id.fingerprint());
        let q = linux.daemon.peer("mac").unwrap();
        assert_eq!((q.addr, q.edge, q.fingerprint.as_str()), (None, None, mac.id.fingerprint().as_str()));
        assert_eq!(mac.daemon.routing_snapshot().0[0].name, "linux-box");
        // Persisted.
        let disk = Config::load_from(&mac.daemon_config_path()).unwrap();
        assert_eq!(disk.peers.len(), 1);

        // The same running endpoints now accept each other.
        let conn = tokio::time::timeout(T, mac_main.connect(linux_addr, "seam").unwrap())
            .await
            .unwrap()
            .expect("dialer connects after pairing");
        let inc = tokio::time::timeout(T, accepted.recv()).await.unwrap().expect("listener accepts");
        assert_eq!(net::peer_fingerprint(&inc).unwrap(), mac.id.fingerprint());
        assert_eq!(net::peer_fingerprint(&conn).unwrap(), linux.id.fingerprint());
    }

    impl Node {
        fn daemon_config_path(&self) -> std::path::PathBuf {
            self._dir.path().join("config.toml")
        }
    }

    #[tokio::test]
    async fn a_declined_code_pins_nothing_and_frees_the_window() {
        let (mac, linux) = (node("mac"), node("linux-box-host"));
        let (mut rn, mut rm) = (linux.daemon.pair.subscribe(), mac.daemon.pair.subscribe());
        linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        mac.daemon.pair.start(mac.daemon.clone(), dial_req(&linux)).unwrap();
        reach(&mut rn, "code").await;
        reach(&mut rm, "code").await;
        mac.daemon.pair.confirm(true).unwrap();
        linux.daemon.pair.confirm(false).unwrap();
        assert_eq!(reach(&mut rn, "cancelled").await["state"], "cancelled");
        let failed = reach(&mut rm, "failed").await;
        assert!(failed["error"].as_str().unwrap().contains("declined"), "{failed}");
        for n in [&mac, &linux] {
            assert!(n.daemon.status()["peers"].as_array().unwrap().is_empty());
            assert!(n.daemon.allowed().read().unwrap().is_empty());
            assert!(Config::load_from(&n.daemon_config_path()).unwrap().peers.is_empty());
        }
        // The window is closed: a new pairing can start on the same port.
        linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        assert!(linux.daemon.pair.cancel());
        reach(&mut rn, "cancelled").await;
    }

    #[tokio::test]
    async fn the_window_closes_on_its_own() {
        let linux = node("linux-box-host");
        linux.daemon.pair.set_window(Duration::from_millis(300));
        let mut rn = linux.daemon.pair.subscribe();
        linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        let t = reach(&mut rn, "timeout").await;
        assert!(t["error"].is_string());
        assert!(linux.daemon.pair.confirm(true).is_err(), "nothing left to confirm");
        // The port is free again, so a dial to it now fails and a new window opens.
        linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        assert!(linux.daemon.pair.cancel());
    }

    #[tokio::test]
    async fn one_pairing_at_a_time_and_confirm_needs_a_code() {
        let linux = node("linux-box-host");
        linux.daemon.pair.start(linux.daemon.clone(), Request::default()).unwrap();
        let again = linux.daemon.pair.start(linux.daemon.clone(), Request::default());
        assert!(again.unwrap_err().to_string().contains("already in progress"));
        assert!(linux.daemon.pair.confirm(true).is_err(), "no code yet");
        assert!(linux.daemon.pair.cancel());
        assert!(!node("x").daemon.pair.cancel(), "nothing to cancel");
    }

    #[tokio::test]
    async fn dialling_a_closed_window_fails_cleanly() {
        let (mac, linux) = (node("mac"), node("linux-box-host"));
        let mut rm = mac.daemon.pair.subscribe();
        let mut req = dial_req(&linux);
        req.addr = Some(format!("127.0.0.1:{}", free_port_pair()));
        mac.daemon.pair.start(mac.daemon.clone(), req).unwrap();
        let f = tokio::time::timeout(Duration::from_secs(20), rm.wait_for(|v| v["state"] == "failed"))
            .await
            .expect("fails in time")
            .unwrap()
            .clone();
        assert!(f["error"].is_string());
        assert!(mac.daemon.status()["peers"].as_array().unwrap().is_empty());
    }

    /// Hostile pairing messages never panic the decoder, and any name a
    /// peer announces cleans to a short, printable, stable label.
    #[tokio::test]
    async fn random_wire_bytes_and_names_are_handled() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid: Vec<Vec<u8>> = [
            Wire::Commit { name: "mac".into(), commit: [3; 32] },
            Wire::Nonce { name: "linux-box".into(), nonce: [4; 32] },
            Wire::Reveal { nonce: [5; 32] },
            Wire::Decision { accept: true },
        ]
        .iter()
        .map(|w| postcard::to_allocvec(w).unwrap())
        .collect();
        let mut rng = Rng::new(2);
        for _ in 0..ROUNDS {
            let pick = rng.below(valid.len());
            let near = rng.mutate(&valid[pick]);
            for body in [near, rng.bytes(80)] {
                let mut frame = (body.len() as u32).to_be_bytes().to_vec();
                frame.extend_from_slice(&body);
                let _ = read_wire(&mut frame.as_slice()).await;
                let _ = read_wire(&mut rng.mutate(&frame).as_slice()).await;
            }
            // Names: random bytes as lossy UTF-8, plus random code points.
            let mut name = String::from_utf8_lossy(&rng.bytes(300)).into_owned();
            for _ in 0..rng.below(20) {
                if let Some(c) = char::from_u32(rng.u32() % 0x11_0000) {
                    name.push(c);
                }
            }
            let clean = clean_name(&name);
            assert!(!clean.is_empty() && clean.chars().count() <= MAX_NAME, "{clean:?}");
            assert!(!clean.chars().any(|c| c.is_control() || is_format_char(c)), "{clean:?}");
            assert_eq!(clean_name(&clean), clean, "cleaning must be idempotent");
        }
    }

    #[test]
    fn code_and_names_are_stable() {
        let (nd, na) = ([1u8; 32], [2u8; 32]);
        let c = sas("aa", "bb", &nd, &na, "d", "a");
        assert_eq!(c, sas("AA", "BB", &nd, &na, "d", "a"));
        assert_ne!(c, sas("aa", "bb", &nd, &na, "d", "other"));
        assert_ne!(c, sas("bb", "aa", &nd, &na, "d", "a"));
        assert_eq!(clean_name("  mac\u{7}book  "), "macbook");
        assert_eq!(clean_name(""), "peer");
        assert_eq!(clean_name("a\u{2028}b\u{2029}c"), "abc");
        assert_eq!(clean_name("lin\u{202E}ux-box\u{200B}"), "linux-box");
        assert_eq!(clean_name(&"x".repeat(200)).len(), MAX_NAME);
        assert_eq!(
            clean_name(&clean_name(&format!("{} y", "x".repeat(63)))),
            clean_name(&format!("{} y", "x".repeat(63)))
        );
    }
}
