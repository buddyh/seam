//! Local control API for the menu bar app and `seam status`. One Unix socket
//! in the config dir, mode 0600, served only to the daemon's own user. The
//! protocol is JSON lines; see docs/CONTROL.md.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tracing::{info, warn};

use crate::config::{self, Edge};
use crate::pair;
use crate::proto::PROTO_VERSION;
use crate::state::Daemon;

/// Version of this protocol. Bump on a breaking change.
pub const API_VERSION: u32 = 1;
const MAX_LINE: usize = 64 * 1024;
/// Concurrent clients. The menu app needs one or two.
const MAX_CLIENTS: usize = 32;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a subscriber is checked for a changed latency.
const LATENCY_POLL: Duration = Duration::from_secs(1);
/// Longest socket path that fits `sockaddr_un` on macOS (104 with the NUL).
const MAX_SOCKET_PATH: usize = 103;
/// Largest item `clip_get` returns, before base64. Bigger images can still be
/// put back with `clip_copy`.
pub const CLIP_GET_MAX: usize = 16 << 20;

pub fn socket_path() -> Result<PathBuf> {
    Ok(config::dir()?.join("control.sock"))
}

/// Binds the socket with mode 0600, replacing a stale one left by a crash.
/// Fails if another daemon answers on it.
pub fn bind(path: &Path) -> Result<UnixListener> {
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        bail!("socket path {} is too long for a Unix socket; use a shorter SEAM_CONFIG_DIR", path.display());
    }
    std::fs::create_dir_all(path.parent().context("socket path has no parent")?)?;
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => bail!("another seam daemon already serves {}", path.display()),
            Err(_) => std::fs::remove_file(path).with_context(|| format!("removing stale {}", path.display()))?,
        }
    }
    // Bind inside a private (0700) scratch directory, set mode 0600, then
    // move the socket into place, so it is never reachable with looser
    // permissions. (A umask change would race with other threads.)
    let parent = path.parent().context("socket path has no parent")?;
    let scratch = parent.join(format!(".c{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::DirBuilder::new().mode(0o700).create(&scratch)?;
    let tmp = scratch.join("s");
    let result = (|| -> Result<UnixListener> {
        let listener = UnixListener::bind(&tmp).with_context(|| format!("binding {}", path.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, path)?;
        Ok(listener)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    let listener = result?;
    Ok(listener)
}

/// Binds the socket in the config dir and serves clients until the process
/// ends. A failure is logged and the daemon carries on without a control API.
pub fn spawn(daemon: Arc<Daemon>) {
    let listener = match socket_path().and_then(|p| bind(&p).map(|l| (p, l))) {
        Ok((p, l)) => {
            info!(socket = %p.display(), "control API ready");
            l
        }
        Err(e) => return warn!("control API disabled: {e:#}"),
    };
    // SAFETY: getuid has no preconditions.
    let owner = unsafe { libc::getuid() };
    tokio::spawn(serve(listener, daemon, owner));
}

/// Accepts clients whose user id is `owner` and drops every other.
pub async fn serve(listener: UnixListener, daemon: Arc<Daemon>, owner: u32) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CLIENTS));
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                warn!("control accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        match stream.peer_cred() {
            Ok(c) if c.uid() == owner => {}
            other => {
                warn!(?other, "control client refused: not the daemon's user");
                continue; // dropping the stream closes it
            }
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            warn!("control client refused: {MAX_CLIENTS} clients already connected");
            continue;
        };
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let _slot = slot;
            // A pairing started by this client ends with it, so a closed
            // `seam pair` never leaves the window open.
            let mut owned = None;
            if let Err(e) = client(stream, daemon.clone(), &mut owned).await {
                tracing::debug!("control client ended: {e:#}");
            }
            if let Some(id) = owned {
                daemon.pair.cancel_id(id);
            }
        });
    }
}

fn ok(id: &Value, data: Value) -> Value {
    json!({ "id": id, "ok": true, "data": data })
}

fn fail(id: &Value, error: impl std::fmt::Display) -> Value {
    json!({ "id": id, "ok": false, "error": error.to_string() })
}

/// Writes one line. A client that stops reading is dropped after
/// `WRITE_TIMEOUT` instead of holding its task forever.
async fn send(w: &mut (impl AsyncWriteExt + Unpin), v: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(v)?;
    line.push(b'\n');
    tokio::time::timeout(WRITE_TIMEOUT, w.write_all(&line)).await.context("client stopped reading")??;
    Ok(())
}

async fn client(stream: UnixStream, daemon: Arc<Daemon>, owned: &mut Option<u64>) -> Result<()> {
    let (r, mut w) = stream.into_split();
    let mut r = tokio::io::BufReader::new(r);
    let mut buf = Vec::new();
    let mut changes = daemon.changes();
    let mut routed = daemon.routed_changes();
    let mut poll = tokio::time::interval(LATENCY_POLL);
    // What this client is subscribed to.
    let mut sub = Sub::default();
    loop {
        tokio::select! {
            // `take` bounds the read itself, so a client that never sends a
            // newline cannot grow `buf` past the limit.
            n = read_bounded(&mut r, &mut buf) => {
                let n = n?;
                if buf.len() > MAX_LINE { bail!("request line too long") }
                if n == 0 { return Ok(()) }
                if buf.last() != Some(&b'\n') { continue } // partial line at EOF is read again as 0 next
                let line = std::mem::take(&mut buf);
                let reply = match serde_json::from_slice::<Value>(&line) {
                    Ok(req) => {
                        let reply = handle(&daemon, &req, &mut sub).await;
                        *owned = sub.started;
                        reply
                    }
                    Err(e) => fail(&Value::Null, format!("bad json: {e}")),
                };
                send(&mut w, &reply).await?;
            }
            _ = changes.changed(), if sub.status.is_some() => push(&daemon, &mut sub, &mut w).await?,
            _ = routed.changed(), if sub.status.is_some() => push(&daemon, &mut sub, &mut w).await?,
            _ = poll.tick(), if sub.status.is_some() => push(&daemon, &mut sub, &mut w).await?,
            changed = watch_changed(&mut sub.pair) => {
                if changed.is_err() { sub.pair = None; continue }
                let state = sub.pair.as_mut().map(|r| r.borrow_and_update().clone()).unwrap_or(Value::Null);
                if !state.is_null() {
                    send(&mut w, &json!({ "event": "pair", "data": state })).await?;
                }
            }
            changed = watch_changed(&mut sub.clips) => {
                if changed.is_err() { sub.clips = None; continue }
                if let Some(r) = sub.clips.as_mut() { r.mark_unchanged() }
                send(&mut w, &json!({ "event": "clip_history", "data": daemon.clips.list() })).await?;
            }
        }
    }
}

/// What one client receives as pushes. `status` holds the last status sent;
/// `pair` follows the pairing state (set by `subscribe` and `pair_start`);
/// `clips` follows the clipboard history (set by `subscribe`).
#[derive(Default)]
struct Sub {
    status: Option<Value>,
    /// The last `audio` event sent (or the audio object at subscribe time).
    audio: Option<Value>,
    pair: Option<tokio::sync::watch::Receiver<Value>>,
    clips: Option<tokio::sync::watch::Receiver<u64>>,
    /// The pairing this client started, cancelled when the client leaves.
    started: Option<u64>,
}

async fn watch_changed<T>(
    rx: &mut Option<tokio::sync::watch::Receiver<T>>,
) -> Result<(), tokio::sync::watch::error::RecvError> {
    match rx {
        Some(r) => r.changed().await,
        None => std::future::pending().await,
    }
}

/// Reads toward the next newline, never letting `buf` grow past
/// `MAX_LINE + 1`. Cancel-safe: bytes read so far stay in `buf`.
async fn read_bounded(r: &mut (impl AsyncBufReadExt + Unpin), buf: &mut Vec<u8>) -> std::io::Result<usize> {
    let limit = (MAX_LINE + 1).saturating_sub(buf.len()) as u64;
    r.take(limit).read_until(b'\n', buf).await
}

async fn push(daemon: &Daemon, sub: &mut Sub, w: &mut (impl AsyncWriteExt + Unpin)) -> Result<()> {
    let now = daemon.status();
    if sub.status.as_ref() != Some(&now) {
        send(w, &json!({ "event": "status", "data": now })).await?;
        // The `audio` event carries the same object as `status.audio`.
        if sub.audio.as_ref() != Some(&now["audio"]) {
            send(w, &json!({ "event": "audio", "data": now["audio"] })).await?;
            sub.audio = Some(now["audio"].clone());
        }
        sub.status = Some(now);
    }
    Ok(())
}

/// Runs one request and returns its response. `sub` is the subscription
/// state of the calling client.
async fn handle(daemon: &Arc<Daemon>, req: &Value, sub: &mut Sub) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(cmd) = req.get("cmd").and_then(Value::as_str) else {
        return fail(&id, "missing \"cmd\"");
    };
    match run(daemon, cmd, req, sub).await {
        Ok(data) => ok(&id, data),
        Err(e) => fail(&id, format!("{e:#}")),
    }
}

async fn run(daemon: &Arc<Daemon>, cmd: &str, req: &Value, sub: &mut Sub) -> Result<Value> {
    match cmd {
        "hello" => Ok(json!({
            "api": API_VERSION,
            "app": "seam",
            "version": env!("CARGO_PKG_VERSION"),
            "proto": PROTO_VERSION,
            "role": daemon.role.as_str(),
        })),
        "status" => Ok(daemon.status()),
        "subscribe" => {
            let now = daemon.status();
            sub.status = Some(now.clone());
            sub.audio = Some(now["audio"].clone());
            watch_pairing(daemon, sub);
            if sub.clips.is_none() {
                let mut rx = daemon.clips.changes();
                rx.mark_unchanged();
                sub.clips = Some(rx);
            }
            Ok(now)
        }
        "unsubscribe" => {
            sub.status = None;
            sub.audio = None;
            sub.pair = None;
            sub.clips = None;
            Ok(json!({}))
        }
        "pair_start" => {
            let text = |key: &str| match req.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => {
                    v.as_str().map(|s| Some(s.to_string())).with_context(|| format!("\"{key}\" must be a string"))
                }
            };
            let port = match req.get("port") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    Some(v.as_u64().and_then(|n| u16::try_from(n).ok()).context("\"port\" must be a port number")?)
                }
            };
            let edge = opt_field(req, "edge", parse_edge_val)?.flatten();
            let request = pair::Request { addr: text("addr")?, port, name: text("name")?, edge };
            // Follow the pairing from before it starts, so no state is missed.
            watch_pairing(daemon, sub);
            let (id, first) = daemon.pair.start_session(daemon.clone(), request)?;
            sub.started = Some(id);
            Ok(first)
        }
        "pair_confirm" => {
            let accept = req.get("accept").and_then(Value::as_bool).context("\"accept\" must be true or false")?;
            daemon.pair.confirm(accept)?;
            Ok(json!({}))
        }
        "pair_cancel" => Ok(json!({ "was_active": daemon.pair.cancel() })),
        "pair_status" => Ok(daemon.pair.state()),
        "set_feature" => {
            let feature = str_arg(req, "feature")?;
            let enabled = req.get("enabled").and_then(Value::as_bool).context("\"enabled\" must be true or false")?;
            Ok(serde_json::to_value(daemon.set_feature(feature, enabled)?)?)
        }
        "set_audio" => {
            let Some(obj) = req.as_object() else { bail!("request is not an object") };
            let patch: serde_json::Map<String, Value> = obj
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "id" | "cmd"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            daemon.set_audio(&patch)?;
            Ok(daemon.audio_status())
        }
        "force_local" => Ok(json!({ "was_remote": daemon.force_local() })),
        "peer_remove" => {
            daemon.peer_remove(str_arg(req, "name")?)?;
            Ok(json!({}))
        }
        "peer_update" => {
            let addr = opt_field(req, "addr", |v| {
                v.as_str()
                    .context("\"addr\" must be a string like \"192.0.2.2:7461\"")?
                    .parse::<SocketAddr>()
                    .map_err(Into::into)
            })?;
            let edge = opt_field(req, "edge", parse_edge_val)?;
            let control = match req.get("allow_control") {
                Some(value) => {
                    Some((str_arg(req, "fingerprint")?, value.as_bool().context("allow_control must be boolean")?))
                }
                None => None,
            };
            let change = daemon.peer_update(str_arg(req, "name")?, addr, edge, control)?;
            Ok(json!({ "restart_required": change.restart_required }))
        }
        "set_seams" => {
            let raw = req.get("seams").context("missing \"seams\" array")?.clone();
            let seams: Vec<crate::layout::SeamRule> =
                serde_json::from_value(raw).context("\"seams\" must be a list of seam rules")?;
            daemon.set_seams(seams)?;
            let status = daemon.status();
            Ok(json!({ "seams": status["seams"], "restart_required": false }))
        }
        "clip_history" => Ok(daemon.clips.list()),
        "clip_get" => {
            let item = item_arg(req)?;
            let e = daemon.clips.get(item).with_context(|| format!("no clipboard history item {item}"))?;
            if e.item.len() > CLIP_GET_MAX {
                bail!(
                    "item {item} is {} bytes, over the clip_get limit of {CLIP_GET_MAX}; use clip_copy",
                    e.item.len()
                );
            }
            let mut v = e.meta();
            match &e.item {
                crate::clipboard::Item::Text(t) => v["text"] = json!(t),
                crate::clipboard::Item::Png(b) => {
                    use base64::Engine;
                    v["png_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(b));
                }
            }
            Ok(v)
        }
        "clip_copy" => {
            daemon.clips.copy(item_arg(req)?).await?;
            Ok(json!({}))
        }
        "clip_clear" => Ok(json!({ "cleared": daemon.clips.clear() })),
        other => bail!("unknown command {other:?}"),
    }
}

/// The `item` argument of the clip commands: a history item id.
fn item_arg(req: &Value) -> Result<u64> {
    req.get("item").and_then(Value::as_u64).context("\"item\" must be a history item id (a number)")
}

/// Starts pushing `pair` events to this client, from the next change on.
fn watch_pairing(daemon: &Daemon, sub: &mut Sub) {
    if sub.pair.is_none() {
        let mut rx = daemon.pair.subscribe();
        rx.mark_unchanged();
        sub.pair = Some(rx);
    }
}

fn str_arg<'a>(req: &'a Value, key: &str) -> Result<&'a str> {
    req.get(key).and_then(Value::as_str).with_context(|| format!("\"{key}\" must be a string"))
}

fn parse_edge_val(v: &Value) -> Result<Edge> {
    match v.as_str() {
        Some("left") => Ok(Edge::Left),
        Some("right") => Ok(Edge::Right),
        Some("top") => Ok(Edge::Top),
        Some("bottom") => Ok(Edge::Bottom),
        _ => bail!("\"edge\" must be \"left\", \"right\", \"top\", or \"bottom\""),
    }
}

/// A field that may be absent (leave alone), null (clear) or a value (set).
fn opt_field<T>(req: &Value, key: &str, parse: impl Fn(&Value) -> Result<T>) -> Result<Option<Option<T>>> {
    match req.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => Ok(Some(Some(parse(v)?))),
    }
}

// Client side, used by `seam status` and `seam ctl`.

fn connect_client() -> Result<std::os::unix::net::UnixStream> {
    let p = socket_path()?;
    std::os::unix::net::UnixStream::connect(&p)
        .with_context(|| format!("cannot reach the seam daemon at {} (is `seam run` going?)", p.display()))
}

/// Sends one request line and prints each reply line. A `subscribe` keeps
/// printing pushed events until the daemon or the user ends it.
pub fn ctl(request: &str) -> Result<()> {
    let mut req: Value = serde_json::from_str(request).context("request must be JSON")?;
    let Some(obj) = req.as_object_mut() else { bail!("request must be a JSON object") };
    obj.entry("id").or_insert(json!(1));
    let follow = obj.get("cmd").and_then(Value::as_str) == Some("subscribe");
    let mut s = connect_client()?;
    writeln!(s, "{req}")?;
    for line in BufReader::new(s).lines() {
        println!("{}", line?);
        if !follow {
            break;
        }
    }
    Ok(())
}

/// Sends one request and returns the reply's `data`, or the daemon's error.
fn request(mut req: Value) -> Result<Value> {
    req["id"] = json!(1);
    let mut s = connect_client()?;
    writeln!(s, "{req}")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    let mut reply: Value = serde_json::from_str(&line).context("daemon sent bad JSON")?;
    if reply["ok"] != true {
        bail!("{}", reply["error"].as_str().unwrap_or("request failed"));
    }
    Ok(reply["data"].take())
}

/// `seam status`: asks the daemon and prints a short summary, or the raw JSON.
pub fn status(json_out: bool) -> Result<()> {
    let reply = request(json!({ "cmd": "status" }))?;
    let d = &reply;
    if json_out {
        println!("{}", serde_json::to_string_pretty(d)?);
        return Ok(());
    }
    println!(
        "{} ({}), fingerprint {}",
        d["name"].as_str().unwrap_or("?"),
        d["role"].as_str().unwrap_or("?"),
        d["fingerprint"].as_str().unwrap_or("?")
    );
    match d["focus"]["where"].as_str() {
        Some("remote") => println!("focus: on {}", d["focus"]["peer"].as_str().unwrap_or("?")),
        _ => println!("focus: this machine"),
    }
    for p in d["peers"].as_array().into_iter().flatten() {
        let state = if p["connected"] == true {
            match p["latency_ms"].as_f64() {
                Some(ms) => format!("connected, {ms:.0} ms"),
                None => "connected".into(),
            }
        } else {
            "not connected".into()
        };
        println!("peer {}: {state}", p["name"].as_str().unwrap_or("?"));
    }
    if let Some(seams) = d["seams"].as_array().filter(|s| !s.is_empty()) {
        for s in seams {
            let mon = s["monitor_name"].as_str().or_else(|| s["monitor"].as_str()).unwrap_or("?");
            let edge = s["edge"].as_str().unwrap_or("?");
            let start = (s["start"].as_f64().unwrap_or(0.0) * 100.0).round() as i64;
            let end = (s["end"].as_f64().unwrap_or(1.0) * 100.0).round() as i64;
            let peer = s["peer"].as_str().unwrap_or("?");
            let p_edge = s["peer_edge"].as_str().unwrap_or("?");
            let state = s["status"].as_str().unwrap_or("?");
            println!("seam: {mon} {edge} {start}%-{end}% -> {peer} {p_edge} ({state})");
        }
    }
    let on = |m: &Map<String, Value>| {
        m.iter().map(|(k, v)| format!("{k} {}", if *v == true { "on" } else { "off" })).collect::<Vec<_>>().join(", ")
    };
    if let Some(f) = d["features"].as_object() {
        println!("features: {}", on(f));
    }
    if let Some(line) = audio_line(d) {
        println!("{line}");
    }
    if let Some(p) = d["permissions"].as_object().filter(|p| !p.is_empty()) {
        let list: Vec<String> =
            p.iter().map(|(k, v)| format!("{k} {}", if *v == true { "granted" } else { "MISSING" })).collect();
        println!("permissions: {}", list.join(", "));
    }
    Ok(())
}

/// The `audio:` line of `seam status`, or None from a daemon without the
/// `audio` object. Example: `audio: speakers manual (on), mic auto (idle)`.
fn audio_line(d: &Value) -> Option<String> {
    let a = d["audio"].as_object()?;
    let apps = |side: &str| -> Vec<String> {
        d["audio"]["call"][side]["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    };
    let active = |side: &str| d["audio"]["call"][side]["active"] == true;
    let (local, peer) = (apps("local"), apps("peer"));
    let mut parts = Vec::new();
    if active("local") {
        parts.push(if local.is_empty() { "call here".into() } else { format!("call in {} here", local.join(", ")) });
    }
    if active("peer") {
        let on = d["peers"][0]["name"].as_str().unwrap_or("the peer");
        parts.push(if peer.is_empty() {
            format!("call on {on}")
        } else {
            format!("call in {} on {on}", peer.join(", "))
        });
    }
    let why = if parts.is_empty() { "call active".to_string() } else { parts.join("; ") };
    let held = a.get("held") == Some(&Value::Bool(true));
    let channel = |name: &str| {
        let mode = a.get(&format!("{name}_mode")).and_then(Value::as_str).unwrap_or("?");
        let feature_on = d["features"][name] == true;
        // The guard freezes an auto channel that is switched on.
        let state = match (feature_on, mode, a.get(&format!("{name}_routed")) == Some(&Value::Bool(true))) {
            (false, ..) => "off".to_string(),
            (true, "manual", _) => "on".into(),
            (true, "auto", _) if held => format!("held: {why}"),
            (true, _, true) => "routed".into(),
            (true, _, false) => "idle".into(),
        };
        format!("{name} {mode} ({state})")
    };
    let mut line = format!("audio: {}, {}", channel("speakers"), channel("mic"));
    // A call the guard is not holding (manual modes, guard off) is still worth a note.
    if !held && !parts.is_empty() {
        line.push_str(&format!(" [{}]", parts.join("; ")));
    }
    Some(line)
}

/// `seam clip list`: the clipboard history, newest first.
pub fn clip_list(json_out: bool) -> Result<()> {
    let d = request(json!({ "cmd": "clip_history" }))?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&d)?);
        return Ok(());
    }
    let items = d["items"].as_array().cloned().unwrap_or_default();
    if d["limit"] == 0 {
        println!("clipboard history is off ([clipboard] history = 0)");
    } else if items.is_empty() {
        println!("clipboard history is empty");
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_millis() as u64);
    for e in &items {
        println!("{}", clip_line(e, now));
    }
    Ok(())
}

/// One `seam clip list` row: id, kind, source, age, preview.
fn clip_line(e: &Value, now_ms: u64) -> String {
    let age = now_ms.saturating_sub(e["time"].as_u64().unwrap_or(now_ms)) / 1000;
    let age = match age {
        0..60 => format!("{age}s ago"),
        60..3600 => format!("{}m ago", age / 60),
        3600..86400 => format!("{}h ago", age / 3600),
        _ => format!("{}d ago", age / 86400),
    };
    let what = match e["kind"].as_str() {
        Some("png") => format!(
            "[image {}x{}, {} KB]",
            e["width"].as_u64().unwrap_or(0),
            e["height"].as_u64().unwrap_or(0),
            e["bytes"].as_u64().unwrap_or(0).div_ceil(1024)
        ),
        _ => {
            let p = e["preview"].as_str().unwrap_or("");
            let cut: String = p.chars().take(60).collect();
            if cut.len() < p.len() { format!("{cut}...") } else { cut }
        }
    };
    format!(
        "{:>5}  {:<4}  {:<14}  {:>8}  {what}",
        e["id"].as_u64().unwrap_or(0),
        e["kind"].as_str().unwrap_or("?"),
        e["source"].as_str().unwrap_or("?"),
        age
    )
}

/// `seam clip get`: prints a text item, or writes an image item to `out`.
pub fn clip_get(item: u64, out: Option<&Path>) -> Result<()> {
    let d = request(json!({ "cmd": "clip_get", "item": item }))?;
    match (d["kind"].as_str(), out) {
        (Some("text"), None) => print!("{}", d["text"].as_str().unwrap_or("")),
        (Some("text"), Some(p)) => std::fs::write(p, d["text"].as_str().unwrap_or(""))?,
        (Some("png"), Some(p)) => {
            use base64::Engine;
            let b64 = d["png_base64"].as_str().context("reply has no image")?;
            std::fs::write(p, base64::engine::general_purpose::STANDARD.decode(b64)?)?;
        }
        (Some("png"), None) => bail!("item {item} is an image; pass --out FILE.png"),
        _ => bail!("item {item} has a kind this seam does not know"),
    }
    Ok(())
}

/// `seam clip copy`: puts an item back on this machine's clipboard.
pub fn clip_copy(item: u64) -> Result<()> {
    request(json!({ "cmd": "clip_copy", "item": item }))?;
    Ok(())
}

/// `seam clip clear`: forgets every item.
pub fn clip_clear() -> Result<()> {
    let d = request(json!({ "cmd": "clip_clear" }))?;
    println!("cleared {} items", d["cleared"].as_u64().unwrap_or(0));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::testing::{daemon, peer};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct Client {
        r: BufReader<tokio::net::unix::OwnedReadHalf>,
        w: tokio::net::unix::OwnedWriteHalf,
    }

    impl Client {
        async fn connect(path: &Path) -> Self {
            let (r, w) = UnixStream::connect(path).await.unwrap().into_split();
            Self { r: BufReader::new(r), w }
        }

        async fn line(&mut self) -> Value {
            let mut s = String::new();
            let n = tokio::time::timeout(Duration::from_secs(3), self.r.read_line(&mut s))
                .await
                .expect("reply in time")
                .unwrap();
            assert!(n > 0, "connection closed");
            serde_json::from_str(&s).unwrap()
        }

        async fn call(&mut self, req: Value) -> Value {
            self.w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            self.line().await
        }

        /// Like `call`, but passes over pushed events until the reply arrives.
        async fn call_past_events(&mut self, req: Value) -> Value {
            self.w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            loop {
                let v = self.line().await;
                if v.get("event").is_none() {
                    return v;
                }
            }
        }
    }

    /// A daemon served on a socket in a short temp dir (Unix paths are short).
    async fn setup(owner: u32) -> (tempfile::TempDir, Arc<Daemon>, PathBuf) {
        let dir = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp").unwrap();
        let d = daemon(dir.path(), vec![peer("linux-box")]);
        let path = dir.path().join("control.sock");
        tokio::spawn(serve(bind(&path).unwrap(), d.clone(), owner));
        (dir, d, path)
    }

    fn me() -> u32 {
        unsafe { libc::getuid() }
    }

    /// Random and mutated request lines get an answer, never a panic, and
    /// the daemon keeps serving afterwards. `pair_start` is skipped: it opens
    /// network endpoints, and its arguments are covered by its own tests.
    #[tokio::test]
    async fn random_request_lines_never_break_the_api() {
        use crate::fuzz::{ROUNDS, Rng};
        let (_dir, d, path) = setup(me()).await;
        let valid = [
            r#"{"id":1,"cmd":"status"}"#,
            r#"{"id":2,"cmd":"set_feature","feature":"mic","enabled":true}"#,
            r#"{"id":21,"cmd":"set_audio","mic_mode":"manual","call_guard":false}"#,
            r#"{"id":22,"cmd":"set_audio","speakers_mode":7}"#,
            r#"{"id":3,"cmd":"peer_update","name":"linux-box","addr":"192.0.2.9:7461","edge":"bottom"}"#,
            r#"{"id":4,"cmd":"peer_update","name":"linux-box","addr":null,"edge":null}"#,
            r#"{"id":41,"cmd":"set_seams","seams":[{"monitor":"main","edge":"bottom","start":0.25,"end":0.75,"peer":"linux-box"}]}"#,
            r#"{"id":42,"cmd":"set_seams","seams":[]}"#,
            r#"{"id":5,"cmd":"pair_confirm","accept":true}"#,
            r#"{"cmd":"subscribe"}"#,
            r#"{"cmd":"force_local"}"#,
            r#"{"id":[1,{"a":null}],"cmd":"hello"}"#,
            r#"{"id":6,"cmd":"clip_get","item":1}"#,
            r#"{"id":7,"cmd":"clip_copy","item":2}"#,
            r#"{"cmd":"clip_history"}"#,
            r#"{"cmd":"clip_clear"}"#,
        ];
        let mut rng = Rng::new(3);
        d.clips.record_local(&crate::clipboard::Item::Text("one".into()));
        d.clips.record_local(&crate::clipboard::Item::Text("two".into()));
        let mut sub = Sub::default();
        for _ in 0..ROUNDS {
            let pick = rng.below(valid.len());
            let line = rng.mutate(valid[pick].as_bytes());
            let Ok(req) = serde_json::from_slice::<Value>(&line) else { continue };
            if req.get("cmd").and_then(Value::as_str) == Some("pair_start") {
                continue;
            }
            let reply = handle(&d, &req, &mut sub).await;
            assert!(reply.get("ok").is_some_and(Value::is_boolean), "{reply}");
        }
        // The same over the socket, with raw noise lines in between.
        let mut c = Client::connect(&path).await;
        for _ in 0..200 {
            let mut noise = rng.bytes(200);
            noise.retain(|b| *b != b'\n');
            noise.push(b'\n');
            c.w.write_all(&noise).await.unwrap();
            let reply = c.line().await;
            assert!(reply.get("event").is_some() || reply.get("ok").is_some(), "{reply}");
        }
        let hello = Client::connect(&path).await.call(json!({"id": 9, "cmd": "hello"})).await;
        assert_eq!(hello["ok"], true);
    }

    #[tokio::test]
    async fn socket_is_0600() {
        let (_dir, _d, path) = setup(me()).await;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn another_user_cannot_use_the_socket() {
        let (_dir, _d, path) = setup(me().wrapping_add(1)).await;
        let mut c = Client::connect(&path).await;
        c.w.write_all(b"{\"id\":1,\"cmd\":\"status\"}\n").await.unwrap();
        let mut s = String::new();
        let n = tokio::time::timeout(Duration::from_secs(3), c.r.read_line(&mut s)).await.unwrap().unwrap_or(0);
        assert_eq!(n, 0, "the daemon must close the connection without answering: {s:?}");
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_and_live_one_is_kept() {
        let dir = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp").unwrap();
        let path = dir.path().join("control.sock");
        drop(bind(&path).unwrap()); // leaves the file behind, nobody listening
        assert!(path.exists());
        let live = bind(&path).expect("stale socket is replaced");
        assert!(bind(&path).is_err(), "a live socket is not stolen");
        drop(live);
    }

    #[tokio::test]
    async fn long_paths_are_refused_clearly() {
        let p = PathBuf::from(format!("/tmp/{}/control.sock", "x".repeat(120)));
        assert!(bind(&p).unwrap_err().to_string().contains("too long"));
    }

    #[tokio::test]
    async fn hello_and_status() {
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 7, "cmd": "hello" })).await;
        assert_eq!(r["id"], 7);
        assert_eq!(r["ok"], true);
        assert_eq!(r["data"]["api"], API_VERSION);
        assert_eq!(r["data"]["role"], "source");
        let r = c.call(json!({ "id": 8, "cmd": "status" })).await;
        let s = &r["data"];
        assert_eq!(s["name"], "mac");
        assert_eq!(s["fingerprint"], d.fingerprint);
        assert_eq!(s["role"], "source");
        assert_eq!(s["peers"][0]["name"], "linux-box");
        assert_eq!(s["peers"][0]["connected"], false);
        assert_eq!(s["peers"][0]["edge"], "right");
        assert_eq!(s["focus"], json!({ "where": "local", "peer": null }));
        assert_eq!(s["features"], json!({ "clipboard": true, "speakers": true, "mic": false }));
        assert!(s["permissions"].is_object());
        assert_eq!(
            s["audio"]["call"],
            json!({ "local": { "active": false, "apps": [] }, "peer": { "active": false, "apps": [] } })
        );
    }

    #[tokio::test]
    async fn held_follows_calls_the_guard_and_the_modes() {
        use crate::calls::CallState;
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let held = |r: Value| r["data"]["audio"]["held"].clone();
        // Defaults: speakers manual, mic auto but off, so nothing can be held.
        let chrome = CallState::new(true, ["Google Chrome".to_string()]);
        d.calls.set_peer(chrome.clone());
        assert_eq!(held(c.call(json!({ "id": 1, "cmd": "status" })).await), false);
        c.call(json!({ "id": 2, "cmd": "set_feature", "feature": "mic", "enabled": true })).await;
        assert_eq!(held(c.call(json!({ "id": 3, "cmd": "status" })).await), true, "auto mic during a call");
        c.call(json!({ "id": 4, "cmd": "set_audio", "call_guard": false })).await;
        assert_eq!(held(c.call(json!({ "id": 5, "cmd": "status" })).await), false, "guard off");
        c.call(json!({ "id": 6, "cmd": "set_audio", "call_guard": true, "mic_mode": "manual" })).await;
        assert_eq!(held(c.call(json!({ "id": 7, "cmd": "status" })).await), false, "manual ignores the guard");
        c.call(json!({ "id": 8, "cmd": "set_audio", "speakers_mode": "auto" })).await;
        assert_eq!(held(c.call(json!({ "id": 9, "cmd": "status" })).await), true, "auto speakers during a call");
        d.calls.set_peer(CallState::default());
        assert_eq!(held(c.call(json!({ "id": 10, "cmd": "status" })).await), false, "the call ended");
    }

    #[tokio::test]
    async fn the_audio_event_is_pushed_when_held_changes() {
        use crate::calls::CallState;
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        c.call(json!({ "id": 1, "cmd": "set_feature", "feature": "mic", "enabled": true })).await;
        c.call(json!({ "id": 2, "cmd": "subscribe" })).await;
        d.calls.set_local(CallState::new(true, ["Zoom".to_string()]));
        d.bump_for_test();
        let e = c.line().await;
        assert_eq!(e["event"], "status");
        let e = c.line().await;
        assert_eq!((e["event"].clone(), e["data"]["held"].clone()), (json!("audio"), json!(true)));
        d.calls.set_local(CallState::default());
        d.bump_for_test();
        c.line().await;
        let e = c.line().await;
        assert_eq!((e["event"].clone(), e["data"]["held"].clone()), (json!("audio"), json!(false)));
    }

    #[test]
    fn the_audio_line_names_who_is_in_a_call() {
        let st = |l: Value, p: Value, held: bool| {
            json!({
                "features": { "speakers": true, "mic": true },
                "peers": [{ "name": "linux-box" }],
                "audio": { "speakers_mode": "manual", "mic_mode": "auto", "held": held, "call": { "local": l, "peer": p } },
            })
        };
        let base = "audio: speakers manual (on), mic auto (idle)";
        let none = json!({ "active": false, "apps": [] });
        assert_eq!(audio_line(&st(none.clone(), none.clone(), false)).unwrap(), base);
        let zoom = json!({ "active": true, "apps": ["Zoom"] });
        assert_eq!(audio_line(&st(zoom.clone(), none.clone(), false)).unwrap(), format!("{base} [call in Zoom here]"));
        let chrome = json!({ "active": true, "apps": ["Google Chrome"] });
        assert_eq!(
            audio_line(&st(none.clone(), chrome, true)).unwrap(),
            "audio: speakers manual (on), mic auto (held: call in Google Chrome on linux-box)"
        );
        let two = json!({ "active": true, "apps": ["Chrome", "Discord"] });
        assert_eq!(
            audio_line(&st(zoom, two, true)).unwrap(),
            "audio: speakers manual (on), mic auto (held: call in Zoom here; call in Chrome, Discord on linux-box)"
        );
    }

    #[tokio::test]
    async fn bad_requests_get_errors() {
        let (_dir, _d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "dance" })).await;
        assert_eq!((r["ok"].clone(), r["id"].clone()), (json!(false), json!(1)));
        assert!(r["error"].as_str().unwrap().contains("unknown command"));
        assert_eq!(c.call(json!({ "id": 2 })).await["ok"], false);
        c.w.write_all(b"not json\n").await.unwrap();
        assert_eq!(c.line().await["ok"], false);
        // The connection still works after errors.
        assert_eq!(c.call(json!({ "id": 3, "cmd": "hello" })).await["ok"], true);
    }

    #[tokio::test]
    async fn an_endless_line_is_cut_off() {
        let (_dir, _d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let chunk = vec![b'x'; 16 * 1024];
        let mut closed = false;
        for _ in 0..(MAX_LINE / chunk.len() + 8) {
            if c.w.write_all(&chunk).await.is_err() {
                closed = true;
                break;
            }
        }
        if !closed {
            let mut s = String::new();
            let n = tokio::time::timeout(Duration::from_secs(3), c.r.read_line(&mut s)).await.unwrap().unwrap_or(0);
            closed = n == 0;
        }
        assert!(closed, "the daemon must drop a client whose line exceeds MAX_LINE");
    }

    #[tokio::test]
    async fn set_feature_flips_live_and_persists() {
        let (dir, d, path) = setup(me()).await;
        let watch = d.features();
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "set_feature", "feature": "mic", "enabled": true })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["data"]["mic"], true);
        assert!(watch.borrow().mic);
        assert!(config::Config::load_from(&dir.path().join("config.toml")).unwrap().features.mic);
        let r = c.call(json!({ "id": 2, "cmd": "set_feature", "feature": "nope", "enabled": true })).await;
        assert_eq!(r["ok"], false);
        let r = c.call(json!({ "id": 3, "cmd": "set_feature", "feature": "mic" })).await;
        assert_eq!(r["ok"], false);
    }

    #[tokio::test]
    async fn status_reports_audio_modes_and_routing() {
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "status" })).await;
        assert_eq!(
            r["data"]["audio"],
            json!({
                "speakers_mode": "manual", "mic_mode": "auto", "call_guard": true,
                "speakers_routed": false, "mic_routed": false, "held": false,
                "call": { "local": { "active": false, "apps": [] }, "peer": { "active": false, "apps": [] } },
            })
        );
        let report = crate::audio::Report::mic(d.audio_env().routed);
        report.set(true);
        let r = c.call(json!({ "id": 2, "cmd": "status" })).await;
        assert_eq!(r["data"]["audio"]["mic_routed"], true);
        drop(report);
        let r = c.call(json!({ "id": 3, "cmd": "status" })).await;
        assert_eq!(r["data"]["audio"]["mic_routed"], false, "a closed channel is not routed");
    }

    #[tokio::test]
    async fn set_audio_flips_live_persists_and_keeps_other_keys() {
        let (dir, d, path) = setup(me()).await;
        let watch = d.audio_env().settings;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "set_audio", "speakers_mode": "auto" })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["data"]["speakers_mode"], "auto");
        assert_eq!(r["data"]["mic_mode"], "auto");
        assert_eq!(watch.borrow().speakers_mode, config::Mode::Auto, "running channels see it");
        let r = c.call(json!({ "id": 2, "cmd": "set_audio", "mic_mode": "manual", "call_guard": false })).await;
        assert_eq!((r["data"]["mic_mode"].clone(), r["data"]["call_guard"].clone()), (json!("manual"), json!(false)));
        let saved = config::Config::load_from(&dir.path().join("config.toml")).unwrap().audio;
        assert_eq!(
            (saved.speakers_mode, saved.mic_mode, saved.call_guard),
            (config::Mode::Auto, config::Mode::Manual, false),
            "an earlier key survives a later set"
        );
        assert_eq!(c.call(json!({ "id": 3, "cmd": "status" })).await["data"]["audio"]["mic_mode"], "manual");
    }

    #[tokio::test]
    async fn set_audio_rejects_bad_keys_and_values_naming_valid_ones() {
        let (dir, _d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "set_audio", "speakers_mode": "sometimes" })).await;
        assert_eq!(r["ok"], false);
        let e = r["error"].as_str().unwrap();
        assert!(e.contains("manual") && e.contains("auto"), "{e}");
        let r = c.call(json!({ "id": 2, "cmd": "set_audio", "volume": 3 })).await;
        let e = r["error"].as_str().unwrap();
        assert!(
            e.contains("volume") && e.contains("speakers_mode") && e.contains("mic_mode") && e.contains("call_guard"),
            "{e}"
        );
        let r = c.call(json!({ "id": 3, "cmd": "set_audio", "call_guard": "yes" })).await;
        assert_eq!(r["ok"], false);
        // A rejected request changes nothing, even when another key was valid.
        let r = c.call(json!({ "id": 4, "cmd": "set_audio", "mic_mode": "manual", "speakers_mode": "x" })).await;
        assert_eq!(r["ok"], false);
        let saved = config::Config::load_from(&dir.path().join("config.toml")).unwrap().audio;
        assert_eq!(saved, config::Audio::default());
    }

    #[tokio::test]
    async fn audio_events_follow_modes_and_routing() {
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        c.call(json!({ "id": 1, "cmd": "subscribe" })).await;
        let mut other = Client::connect(&path).await;
        other.call(json!({ "id": 1, "cmd": "set_audio", "mic_mode": "manual" })).await;
        let e = c.line().await;
        assert_eq!(e["event"], "status");
        let e = c.line().await;
        assert_eq!((e["event"].clone(), e["data"]["mic_mode"].clone()), (json!("audio"), json!("manual")));
        let report = crate::audio::Report::speakers(d.audio_env().routed);
        report.set(true);
        let e = c.line().await;
        assert_eq!(e["event"], "status");
        let e = c.line().await;
        assert_eq!((e["event"].clone(), e["data"]["speakers_routed"].clone()), (json!("audio"), json!(true)));
    }

    #[test]
    fn audio_line_reads_short() {
        let d = json!({
            "features": { "speakers": true, "mic": true },
            "audio": { "speakers_mode": "manual", "mic_mode": "auto", "speakers_routed": true, "mic_routed": false },
        });
        assert_eq!(audio_line(&d).unwrap(), "audio: speakers manual (on), mic auto (idle)");
        let d = json!({
            "features": { "speakers": false, "mic": true },
            "audio": { "speakers_mode": "auto", "mic_mode": "auto", "speakers_routed": false, "mic_routed": true },
        });
        assert_eq!(audio_line(&d).unwrap(), "audio: speakers auto (off), mic auto (routed)");
        assert!(audio_line(&json!({})).is_none(), "an older daemon has no audio object");
    }

    #[tokio::test]
    async fn force_local_signals_the_daemon() {
        let (_dir, d, path) = setup(me()).await;
        let mut reqs = d.force_local_requests();
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "force_local" })).await;
        assert_eq!(r["data"]["was_remote"], false);
        assert!(reqs.has_changed().unwrap());
        reqs.mark_unchanged();
        d.set_focus("linux-box", true);
        let r = c.call(json!({ "id": 2, "cmd": "force_local" })).await;
        assert_eq!(r["data"]["was_remote"], true);
        assert!(reqs.has_changed().unwrap());
    }

    #[tokio::test]
    async fn peer_update_and_remove_persist() {
        let (dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c
            .call(json!({ "id": 1, "cmd": "peer_update", "name": "linux-box", "addr": "198.51.100.1:9000", "edge": "left" }))
            .await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["data"]["restart_required"], false);
        let cfg = config::Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert_eq!(cfg.peers[0].addr, Some("198.51.100.1:9000".parse().unwrap()));
        assert_eq!(cfg.peers[0].edge, Some(Edge::Left));
        let r = c.call(json!({ "id": 11, "cmd": "peer_update", "name": "linux-box", "edge": "bottom" })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(
            config::Config::load_from(&dir.path().join("config.toml")).unwrap().peers[0].edge,
            Some(Edge::Bottom)
        );
        let r = c.call(json!({ "id": 2, "cmd": "peer_update", "name": "linux-box", "addr": null })).await;
        assert_eq!(r["data"]["restart_required"], false);
        assert_eq!(d.peer("linux-box").unwrap().addr, None);
        assert_eq!(
            c.call(json!({ "id": 3, "cmd": "peer_update", "name": "linux-box", "edge": "up" })).await["ok"],
            false
        );
        assert_eq!(c.call(json!({ "id": 4, "cmd": "peer_update", "name": "ghost" })).await["ok"], false);
        assert_eq!(c.call(json!({ "id": 5, "cmd": "peer_remove", "name": "linux-box" })).await["ok"], true);
        assert!(config::Config::load_from(&dir.path().join("config.toml")).unwrap().peers.is_empty());
        assert_eq!(c.call(json!({ "id": 6, "cmd": "peer_remove", "name": "linux-box" })).await["ok"], false);
    }

    #[tokio::test]
    async fn set_seams_persists_validates_and_pushes_status() {
        let (dir, d, path) = setup(me()).await;
        d.set_local_displays(vec![crate::layout::Monitor {
            id: "cg:1111:2222:aaaa0001".into(),
            name: "Ultrawide 40\"".into(),
            x: 0.0,
            y: 0.0,
            width: 3840.0,
            height: 1600.0,
            scale: 1.0,
            primary: true,
        }]);
        let mut sub = Client::connect(&path).await;
        let init = sub.call(json!({ "id": 1, "cmd": "subscribe" })).await;
        assert_eq!(init["data"]["displays"][0]["name"], "Ultrawide 40\"");
        assert_eq!(init["data"]["seams"], json!([]));

        let mut c = Client::connect(&path).await;
        let r = c
            .call(json!({
                "id": 2,
                "cmd": "set_seams",
                "seams": [{
                    "monitor": "cg:1111:2222:aaaa0001",
                    "monitor_name": "Ultrawide 40\"",
                    "edge": "bottom",
                    "start": 0.25,
                    "end": 0.75,
                    "peer": "linux-box",
                    "peer_edge": "top"
                }]
            }))
            .await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["data"]["restart_required"], false);
        assert_eq!(r["data"]["seams"][0]["status"], "peer_offline");
        let on_disk = config::Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert_eq!(on_disk.seams.len(), 1);
        assert_eq!((on_disk.seams[0].start, on_disk.seams[0].end), (0.25, 0.75));

        let ev = sub.line().await;
        assert_eq!(ev["event"], "status");
        assert_eq!(ev["data"]["seams"].as_array().unwrap().len(), 1);

        // Overlapping seams are rejected without changing disk state.
        let bad = c
            .call(json!({
                "id": 3,
                "cmd": "set_seams",
                "seams": [
                    { "monitor": "cg:1111:2222:aaaa0001", "edge": "bottom", "start": 0.0, "end": 0.6, "peer": "linux-box" },
                    { "monitor": "cg:1111:2222:aaaa0001", "edge": "bottom", "start": 0.4, "end": 1.0, "peer": "linux-box" }
                ]
            }))
            .await;
        assert_eq!(bad["ok"], false);
        assert_eq!(config::Config::load_from(&dir.path().join("config.toml")).unwrap().seams.len(), 1);

        // Removing the peer also cleans up its seams so config stays valid.
        assert_eq!(c.call(json!({ "id": 4, "cmd": "peer_remove", "name": "linux-box" })).await["ok"], true);
        assert!(config::Config::load_from(&dir.path().join("config.toml")).unwrap().seams.is_empty());
    }

    #[tokio::test]
    async fn subscribe_pushes_changes() {
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "subscribe" })).await;
        assert_eq!(r["data"]["focus"]["where"], "local");
        d.set_focus("linux-box", true);
        let e = c.line().await;
        assert_eq!(e["event"], "status");
        assert_eq!(e["data"]["focus"]["where"], "remote");
        // A change made through the socket by another client is pushed too.
        let mut other = Client::connect(&path).await;
        other.call(json!({ "id": 1, "cmd": "set_feature", "feature": "clipboard", "enabled": false })).await;
        let e = c.line().await;
        assert_eq!(e["data"]["features"]["clipboard"], false);
        // After unsubscribe nothing more arrives.
        assert_eq!(c.call(json!({ "id": 2, "cmd": "unsubscribe" })).await["ok"], true);
        d.set_focus("linux-box", false);
        assert_eq!(c.call(json!({ "id": 3, "cmd": "hello" })).await["id"], 3);
    }

    /// A history whose writer records instead of touching a clipboard.
    fn fake_writer(d: &Daemon) -> Arc<std::sync::Mutex<Vec<crate::clipboard::Item>>> {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let w = written.clone();
        d.clips.set_writer(Arc::new(move |item| {
            w.lock().unwrap().push(item);
            Box::pin(async { Ok(()) })
        }));
        written
    }

    #[tokio::test]
    async fn clip_history_get_copy_and_clear() {
        use crate::clipboard::Item;
        let (_dir, d, path) = setup(me()).await;
        let written = fake_writer(&d);
        let png = include_bytes!("clipboard/fixtures/gradient-48x32.png").to_vec();
        d.clips.record_local(&Item::Text("first line\nsecond".into()));
        d.clips.record_peer(&Item::Png(png.clone()), "linux-box");
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "clip_history" })).await;
        assert_eq!(r["ok"], true, "{r}");
        let items = r["data"]["items"].as_array().unwrap();
        assert_eq!(r["data"]["limit"], 50);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["kind"], "png");
        assert_eq!(items[0]["source"], "linux-box");
        assert_eq!(items[0]["local"], false);
        assert_eq!((items[0]["width"].clone(), items[0]["height"].clone()), (json!(48), json!(32)));
        assert_eq!(items[0]["bytes"], png.len());
        assert!(items[0]["time"].as_u64().unwrap() > 1_600_000_000_000);
        assert_eq!(items[1]["kind"], "text");
        assert_eq!(items[1]["source"], "mac");
        assert_eq!(items[1]["local"], true);
        assert_eq!(items[1]["preview"], "first line second");
        assert!(items[1].get("text").is_none(), "the list carries no item bytes");
        let (png_id, text_id) = (items[0]["id"].as_u64().unwrap(), items[1]["id"].as_u64().unwrap());

        let r = c.call(json!({ "id": 2, "cmd": "clip_get", "item": text_id })).await;
        assert_eq!(r["data"]["text"], "first line\nsecond");
        let r = c.call(json!({ "id": 3, "cmd": "clip_get", "item": png_id })).await;
        use base64::Engine;
        let b64 = r["data"]["png_base64"].as_str().unwrap();
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(b64).unwrap(), png);
        assert_eq!(c.call(json!({ "id": 4, "cmd": "clip_get", "item": 999 })).await["ok"], false);
        assert_eq!(c.call(json!({ "id": 5, "cmd": "clip_get", "item": "1" })).await["ok"], false);

        let r = c.call(json!({ "id": 6, "cmd": "clip_copy", "item": png_id })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(*written.lock().unwrap(), vec![Item::Png(png)]);
        assert_eq!(c.call(json!({ "id": 7, "cmd": "clip_copy", "item": 999 })).await["ok"], false);

        let r = c.call(json!({ "id": 8, "cmd": "clip_clear" })).await;
        assert_eq!(r["data"]["cleared"], 2);
        assert_eq!(c.call(json!({ "id": 9, "cmd": "clip_history" })).await["data"]["items"], json!([]));
        assert_eq!(c.call(json!({ "id": 10, "cmd": "clip_copy", "item": text_id })).await["ok"], false);
    }

    #[test]
    fn clip_list_rows_are_short_and_readable() {
        let now = 1_700_000_000_000u64;
        let text = json!({ "id": 12, "kind": "text", "source": "mac", "time": now - 5_000, "preview": "x".repeat(80) });
        let line = clip_line(&text, now);
        assert!(line.starts_with("   12  text  mac"), "{line}");
        assert!(line.contains("5s ago") && line.ends_with(&format!("{}...", "x".repeat(60))), "{line}");
        let png = json!({ "id": 3, "kind": "png", "source": "linux-box", "time": now - 7_200_000,
                          "bytes": 2048, "width": 48, "height": 32 });
        let line = clip_line(&png, now);
        assert!(line.contains("2h ago") && line.ends_with("[image 48x32, 2 KB]"), "{line}");
    }

    #[tokio::test]
    async fn a_failed_clipboard_write_is_reported() {
        let (_dir, d, path) = setup(me()).await;
        // The default writer in tests refuses, like a clipboard that is gone.
        d.clips.record_local(&crate::clipboard::Item::Text("x".into()));
        let mut c = Client::connect(&path).await;
        let r = c.call(json!({ "id": 1, "cmd": "clip_copy", "item": 1 })).await;
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("never write the real clipboard"), "{r}");
    }

    #[tokio::test]
    async fn subscribers_get_clip_history_events() {
        let (_dir, d, path) = setup(me()).await;
        let mut c = Client::connect(&path).await;
        // Not subscribed: nothing is pushed.
        d.clips.record_local(&crate::clipboard::Item::Text("before".into()));
        assert_eq!(c.call(json!({ "id": 1, "cmd": "hello" })).await["id"], 1);
        c.call(json!({ "id": 2, "cmd": "subscribe" })).await;
        d.clips.record_peer(&crate::clipboard::Item::Text("pushed".into()), "linux-box");
        let e = c.line().await;
        assert_eq!(e["event"], "clip_history", "{e}");
        assert_eq!(e["data"]["items"][0]["preview"], "pushed");
        assert_eq!(e["data"]["items"][1]["preview"], "before");
        let r = c.call(json!({ "id": 3, "cmd": "clip_clear" })).await;
        assert_eq!(r["data"]["cleared"], 2);
        let e = c.line().await;
        assert_eq!((e["event"].clone(), e["data"]["items"].clone()), (json!("clip_history"), json!([])));
        // After unsubscribe nothing more arrives.
        c.call(json!({ "id": 4, "cmd": "unsubscribe" })).await;
        d.clips.record_local(&crate::clipboard::Item::Text("quiet".into()));
        assert_eq!(c.call(json!({ "id": 5, "cmd": "hello" })).await["id"], 5);
    }

    #[tokio::test]
    async fn pairing_over_the_socket_pushes_events_and_pins_on_confirm() {
        let dir = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp").unwrap();
        let (nuc, mac) = (crate::pair::tests::node("linux-box-host"), crate::pair::tests::node("mac"));
        let path = dir.path().join("control.sock");
        tokio::spawn(serve(bind(&path).unwrap(), nuc.daemon.clone(), me()));
        let mut c = Client::connect(&path).await;
        // Confirming with nothing to confirm is an error, not a crash.
        assert_eq!(c.call(json!({ "id": 1, "cmd": "pair_confirm", "accept": true })).await["ok"], false);
        assert_eq!(c.call(json!({ "id": 2, "cmd": "pair_status" })).await["data"], Value::Null);
        let r = c.call_past_events(json!({ "id": 3, "cmd": "pair_start" })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["data"]["state"], "waiting");
        assert_eq!(r["data"]["mode"], "accept");
        assert_eq!(r["data"]["pair_port"], nuc.listen + 1);
        // Bad arguments are refused without touching the window.
        let r = c.call_past_events(json!({ "id": 4, "cmd": "pair_start", "edge": "up" })).await;
        assert_eq!(r["ok"], false);

        let req = crate::pair::Request {
            addr: Some(format!("127.0.0.1:{}", nuc.listen)),
            edge: Some(Edge::Left),
            ..Default::default()
        };
        mac.daemon.pair.start(mac.daemon.clone(), req).unwrap();
        // The client that started pairing gets pair events without subscribing.
        let code = loop {
            let e = c.line().await;
            assert_eq!(e["event"], "pair", "{e}");
            if e["data"]["state"] == "code" {
                break e["data"].clone();
            }
        };
        assert_eq!(code["code"].as_str().unwrap().len(), 6);
        assert_eq!(code["peer_name"], "mac");
        assert_eq!(c.call_past_events(json!({ "id": 5, "cmd": "pair_confirm", "accept": true })).await["ok"], true);
        mac.daemon.pair.confirm(true).unwrap();
        let done = loop {
            let e = c.line().await;
            if e["data"]["state"] == "done" {
                break e["data"].clone();
            }
        };
        assert_eq!(done["fingerprint"], mac.id.fingerprint());
        assert_eq!(nuc.daemon.peer("mac").unwrap().fingerprint, mac.id.fingerprint());
        assert_eq!(c.call_past_events(json!({ "id": 6, "cmd": "pair_status" })).await["data"]["state"], "done");
        assert_eq!(c.call_past_events(json!({ "id": 7, "cmd": "pair_cancel" })).await["data"]["was_active"], false);
    }

    #[tokio::test]
    async fn a_pairing_ends_when_the_client_that_started_it_leaves() {
        let dir = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp").unwrap();
        let nuc = crate::pair::tests::node("linux-box-host");
        let path = dir.path().join("control.sock");
        tokio::spawn(serve(bind(&path).unwrap(), nuc.daemon.clone(), me()));
        let mut rx = nuc.daemon.pair.subscribe();
        let mut c = Client::connect(&path).await;
        assert_eq!(c.call(json!({ "id": 1, "cmd": "pair_start" })).await["ok"], true);
        // Another client cannot start a second one meanwhile.
        let mut other = Client::connect(&path).await;
        assert_eq!(other.call(json!({ "id": 1, "cmd": "pair_start" })).await["ok"], false);
        drop(other); // did not start it; must not cancel it
        assert_eq!(c.call(json!({ "id": 2, "cmd": "pair_status" })).await["data"]["state"], "waiting");
        drop(c); // `seam pair` was interrupted
        tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|v| v["state"] == "cancelled"))
            .await
            .expect("the window closes")
            .unwrap();
        // The next `seam pair` can start at once.
        let mut next = Client::connect(&path).await;
        assert_eq!(next.call(json!({ "id": 1, "cmd": "pair_start" })).await["ok"], true);
        assert_eq!(next.call_past_events(json!({ "id": 2, "cmd": "pair_cancel" })).await["data"]["was_active"], true);
    }
}
