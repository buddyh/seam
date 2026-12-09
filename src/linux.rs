//! Input emulation on Wayland (Hyprland, and other wlroots-style compositors)
//! through the virtual-pointer and virtual-keyboard protocols. No root, no
//! uinput, no portal. One thread owns the Wayland connection; the async side
//! sends it commands.

use anyhow::{Context, Result, anyhow};
use std::collections::HashSet;
use std::io::Write;
use std::os::fd::AsFd;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

#[derive(Debug)]
pub enum Cmd {
    Motion {
        x: f64,
        y: f64,
    },
    Button {
        code: u16,
        down: bool,
    },
    Key {
        code: u16,
        down: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
        discrete_x: i32,
        discrete_y: i32,
    },
    ScrollStop,
    ReleaseAll,
    /// The monitor layout changed: the virtual pointer maps to this extent.
    Resize {
        width: u32,
        height: u32,
    },
    /// Flushes to the compositor, then signals. Used before exiting.
    Sync(mpsc::Sender<()>),
}

#[derive(Clone)]
pub struct Emulator {
    tx: mpsc::Sender<Cmd>,
}

impl Emulator {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    /// Releases every held key and button and waits (up to `wait`) until the
    /// compositor has been sent the releases.
    pub fn release_and_sync(&self, wait: Duration) {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::ReleaseAll);
        self.send(Cmd::Sync(tx));
        let _ = rx.recv_timeout(wait);
    }

    /// An emulator that drops everything, for `run --no-input`.
    pub fn disabled() -> Self {
        Self { tx: mpsc::channel().0 }
    }

    pub fn start(width: u32, height: u32) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        std::thread::Builder::new().name("seam-wayland".into()).spawn(move || match Wl::connect(width, height) {
            Ok(mut wl) => {
                let _ = ready_tx.send(Ok(()));
                wl.run(rx);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        ready_rx.recv()??;
        Ok(Self { tx })
    }
}

struct St;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(St: ignore wl_seat::WlSeat);
delegate_noop!(St: ZwlrVirtualPointerManagerV1);
delegate_noop!(St: ZwlrVirtualPointerV1);
delegate_noop!(St: ZwpVirtualKeyboardManagerV1);
delegate_noop!(St: ZwpVirtualKeyboardV1);

struct Wl {
    conn: Connection,
    queue: wayland_client::EventQueue<St>,
    ptr: ZwlrVirtualPointerV1,
    kb: ZwpVirtualKeyboardV1,
    xkb: xkb::State,
    width: u32,
    height: u32,
    start: Instant,
    keys: HashSet<u16>,
    buttons: HashSet<u16>,
    /// What the held-state file currently says, to skip redundant writes.
    saved: String,
}

impl Wl {
    fn connect(width: u32, height: u32) -> Result<Self> {
        let conn =
            Connection::connect_to_env().context("connecting to the Wayland compositor (is WAYLAND_DISPLAY set?)")?;
        let (globals, mut queue) = registry_queue_init::<St>(&conn)?;
        let qh = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).context("no wl_seat")?;
        let pm: ZwlrVirtualPointerManagerV1 =
            globals.bind(&qh, 1..=2, ()).context("compositor lacks zwlr_virtual_pointer_manager_v1")?;
        let km: ZwpVirtualKeyboardManagerV1 =
            globals.bind(&qh, 1..=1, ()).context("compositor lacks zwp_virtual_keyboard_manager_v1")?;
        let ptr = pm.create_virtual_pointer(Some(&seat), &qh, ());
        let kb = km.create_virtual_keyboard(&seat, &qh, ());

        let (layout, variant, options) = hypr_keyboard();
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&ctx, "", "", &layout, &variant, options, xkb::COMPILE_NO_FLAGS)
            .ok_or_else(|| anyhow!("cannot compile xkb keymap for layout {layout:?}"))?;
        let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let file = keymap_file(&text)?;
        kb.keymap(xkb::KEYMAP_FORMAT_TEXT_V1, file.as_fd(), text.len() as u32 + 1);
        let xkb_state = xkb::State::new(&keymap);
        queue.roundtrip(&mut St)?;
        info!(layout, pointer_version = ptr.version(), "virtual pointer and keyboard ready");
        Ok(Self {
            conn,
            queue,
            ptr,
            kb,
            xkb: xkb_state,
            width,
            height,
            start: Instant::now(),
            keys: HashSet::new(),
            buttons: HashSet::new(),
            saved: String::new(),
        })
    }

    /// A killed predecessor (SIGKILL, crash, OOM) cannot release what it held,
    /// and the compositor does not release it either. Release whatever its
    /// held-state file lists, using this process's fresh virtual devices.
    fn recover(&mut self) {
        let Some(path) = held_file() else { return };
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let (keys, buttons) = parse_held(&text);
        if keys.is_empty() && buttons.is_empty() {
            return;
        }
        warn!(?keys, ?buttons, "previous receiver died holding input; releasing it");
        let t = self.time();
        for k in keys {
            self.key(t, k, false);
        }
        for b in buttons {
            self.ptr.button(t, b as u32, wl_pointer::ButtonState::Released);
        }
        self.ptr.frame();
        self.flush();
        let _ = std::fs::remove_file(&path);
    }

    /// Records the held keys and buttons, so a successor can release them if
    /// this process dies without a chance to.
    ///
    /// With `before_flush`, the file also keeps what the last write listed, so
    /// it never claims less than the compositor may be holding.
    fn persist_held(&mut self, before_flush: bool) {
        let mut keys = self.keys.clone();
        let mut buttons = self.buttons.clone();
        if before_flush {
            let (k, b) = parse_held(&self.saved);
            keys.extend(k);
            buttons.extend(b);
        }
        let text = format_held(&keys, &buttons);
        if text == self.saved {
            return;
        }
        if let Some(path) = held_file() {
            // Best effort: a failed write only loses crash recovery.
            let _ = std::fs::write(path, &text);
        }
        self.saved = text;
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn run(&mut self, rx: mpsc::Receiver<Cmd>) {
        self.recover();
        let mut last_sync = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(c) => {
                    self.apply(c);
                    while let Ok(c) = rx.try_recv() {
                        self.apply(c);
                    }
                    self.persist_held(true);
                    self.flush();
                    self.persist_held(false);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // Drain compositor events now and then, even while busy, so its
            // buffer for this client never fills.
            if last_sync.elapsed() > Duration::from_secs(2) {
                if let Err(e) = self.queue.roundtrip(&mut St) {
                    fatal(&e);
                }
                last_sync = Instant::now();
            }
        }
    }

    /// Flushes, waiting out a full socket buffer (the compositor is busy)
    /// instead of treating it as fatal.
    fn flush(&self) {
        for _ in 0..500 {
            match self.conn.flush() {
                Ok(()) => return,
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => fatal(&e),
            }
        }
        fatal(&"compositor stopped reading for 1 s");
    }

    fn apply(&mut self, c: Cmd) {
        let t = self.time();
        match c {
            Cmd::Motion { x, y } => {
                let x = x.clamp(0.0, self.width as f64 - 1.0) as u32;
                let y = y.clamp(0.0, self.height as f64 - 1.0) as u32;
                self.ptr.motion_absolute(t, x, y, self.width, self.height);
                self.ptr.frame();
            }
            Cmd::Button { code, down } => {
                if down == self.buttons.contains(&code) {
                    return; // ignore a release we never pressed, or a double press
                }
                if down {
                    self.buttons.insert(code);
                } else {
                    self.buttons.remove(&code);
                }
                let state = if down { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
                self.ptr.button(t, code as u32, state);
                self.ptr.frame();
            }
            Cmd::Key { code, down } => {
                if down == self.keys.contains(&code) {
                    return;
                }
                if down {
                    self.keys.insert(code);
                } else {
                    self.keys.remove(&code);
                }
                self.key(t, code, down);
            }
            Cmd::Scroll { dx, dy, discrete_x, discrete_y } => {
                let source = if discrete_x != 0 || discrete_y != 0 {
                    wl_pointer::AxisSource::Wheel
                } else {
                    wl_pointer::AxisSource::Finger
                };
                self.ptr.axis_source(source);
                for (axis, value, discrete) in [
                    (wl_pointer::Axis::VerticalScroll, dy, discrete_y),
                    (wl_pointer::Axis::HorizontalScroll, dx, discrete_x),
                ] {
                    if value == 0.0 {
                        continue;
                    }
                    if discrete != 0 {
                        self.ptr.axis_discrete(t, axis, value, discrete);
                    } else {
                        self.ptr.axis(t, axis, value);
                    }
                }
                self.ptr.frame();
            }
            Cmd::ScrollStop => {
                self.ptr.axis_source(wl_pointer::AxisSource::Finger);
                self.ptr.axis_stop(t, wl_pointer::Axis::VerticalScroll);
                self.ptr.axis_stop(t, wl_pointer::Axis::HorizontalScroll);
                self.ptr.frame();
            }
            Cmd::Resize { width, height } => {
                self.width = width;
                self.height = height;
            }
            Cmd::Sync(ack) => {
                self.persist_held(true);
                self.flush();
                self.persist_held(false);
                let _ = self.queue.roundtrip(&mut St);
                let _ = ack.send(());
            }
            Cmd::ReleaseAll => {
                let keys: Vec<u16> = self.keys.drain().collect();
                for k in keys {
                    self.key(t, k, false);
                }
                let buttons: Vec<u16> = self.buttons.drain().collect();
                for b in buttons {
                    self.ptr.button(t, b as u32, wl_pointer::ButtonState::Released);
                }
                self.ptr.frame();
            }
        }
    }

    fn key(&mut self, t: u32, code: u16, down: bool) {
        self.kb.key(t, code as u32, if down { 1 } else { 0 });
        let dir = if down { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up };
        self.xkb.update_key(xkb::Keycode::new(code as u32 + 8), dir);
        self.kb.modifiers(
            self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.xkb.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
    }
}

/// Held-state file for this instance, in the runtime directory (tmpfs).
fn held_file() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let cfg = crate::config::dir().ok()?;
    // FNV-1a over the config dir, so test instances never share a file.
    let hash = cfg
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3));
    Some(std::path::Path::new(&dir).join(format!("seam-held-{hash:016x}")))
}

fn format_held(keys: &HashSet<u16>, buttons: &HashSet<u16>) -> String {
    let mut k: Vec<_> = keys.iter().map(|c| format!("k{c}")).collect();
    let mut b: Vec<_> = buttons.iter().map(|c| format!("b{c}")).collect();
    k.sort();
    b.sort();
    k.extend(b);
    k.join(" ")
}

fn parse_held(text: &str) -> (Vec<u16>, Vec<u16>) {
    let (mut keys, mut buttons) = (vec![], vec![]);
    for tok in text.split_whitespace() {
        match (tok.split_at_checked(1), tok.get(1..).and_then(|n| n.parse::<u16>().ok())) {
            (Some(("k", _)), Some(n)) => keys.push(n),
            (Some(("b", _)), Some(n)) => buttons.push(n),
            _ => {}
        }
    }
    (keys, buttons)
}

/// The compositor going away is fatal; systemd restarts the service.
fn fatal(e: &dyn std::fmt::Display) -> ! {
    warn!("wayland connection lost: {e}");
    // Exiting here skips destructors, so put back audio routing first.
    crate::shutdown::run_now();
    std::process::exit(1);
}

/// Writes the keymap to a new, private, unlinked file in XDG_RUNTIME_DIR.
fn keymap_file(text: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::path::Path::new(&dir).join(format!("seam-keymap-{}-{nanos}", std::process::id()));
    // create_new refuses an existing path, so a planted symlink cannot redirect it.
    let mut f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    f.write_all(text.as_bytes())?;
    f.write_all(&[0])?;
    f.flush()?;
    std::fs::remove_file(&path)?;
    Ok(f)
}

fn hyprctl_json(args: &[&str]) -> Option<serde_json::Value> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("hyprctl")
        .arg("-j")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + HYPRCTL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                warn!("hyprctl did not answer in {HYPRCTL_TIMEOUT:?}; killed");
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    serde_json::from_slice(&reader.join().ok()?).ok()
}

/// A hung compositor must not hang the caller.
const HYPRCTL_TIMEOUT: Duration = Duration::from_secs(3);

fn hypr_keyboard() -> (String, String, Option<String>) {
    let get = |opt: &str| {
        hyprctl_json(&["getoption", opt])
            .and_then(|v| v.get("str").and_then(|s| s.as_str()).map(str::to_string))
            .filter(|s| !s.is_empty() && s != "[[EMPTY]]")
    };
    (
        get("input:kb_layout").unwrap_or_else(|| "us".into()),
        get("input:kb_variant").unwrap_or_default(),
        get("input:kb_options"),
    )
}

/// Logical size of the whole monitor layout, as virtual-pointer absolute
/// motion maps to it.
#[allow(dead_code)]
pub fn screen_size() -> Result<(u32, u32)> {
    let layout = screen_layout()?;
    Ok((layout.width, layout.height))
}

/// Complete normalized monitor layout from Hyprland.
pub fn screen_layout() -> Result<crate::layout::MonitorLayout> {
    let mons = hyprctl_json(&["monitors"]).context("`hyprctl -j monitors` failed (is Hyprland running?)")?;
    parse_layout(&mons)
}

/// Parses a `hyprctl -j monitors` listing into a normalized `MonitorLayout`.
fn parse_layout(mons: &serde_json::Value) -> Result<crate::layout::MonitorLayout> {
    use crate::layout::{MAX_MONITORS, Monitor, MonitorLayout, clean_id, clean_label};

    let mons = mons.as_array().context("unexpected hyprctl output")?;
    let mut raw = Vec::new();
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (idx, m) in mons.iter().enumerate() {
        if m.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let n = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let scale = m.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0).clamp(0.1, 16.0);
        let (mut w, mut h) = (n("width") / scale, n("height") / scale);
        if n("transform") as i64 % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        if !(1.0..=65535.0).contains(&w) || !(1.0..=65535.0).contains(&h) {
            continue;
        }
        let x = n("x");
        let y = n("y");
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x + w);
        y1 = y1.max(y + h);
        let id = m
            .get("name")
            .and_then(|v| v.as_str())
            .map(clean_id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("monitor-{}", idx + 1));
        let label = clean_label(
            m.get("description").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&id),
        );
        raw.push((id, label, x, y, w.round(), h.round(), scale));
        if raw.len() >= MAX_MONITORS {
            break;
        }
    }
    if raw.is_empty() {
        return Err(anyhow!("no monitors reported"));
    }
    let (w, h) = ((x1 - x0).round(), (y1 - y0).round());
    if !(1.0..=65535.0).contains(&w) || !(1.0..=65535.0).contains(&h) {
        return Err(anyhow!("implausible monitor layout {w}x{h}"));
    }
    let mut monitors: Vec<Monitor> = raw
        .into_iter()
        .map(|(id, name, x, y, width, height, scale)| {
            let nx = (x - x0).round();
            let ny = (y - y0).round();
            // Primary is the monitor at the compositor's (0, 0) origin before normalization.
            Monitor { id, name, x: nx, y: ny, width, height, scale, primary: x.round() == 0.0 && y.round() == 0.0 }
        })
        .collect();
    if !monitors.iter().any(|m| m.primary)
        && let Some(first) = monitors.first_mut()
    {
        first.primary = true;
    }
    Ok(MonitorLayout { width: w as u32, height: h as u32, monitors })
}

#[cfg(test)]
fn layout_size(mons: &serde_json::Value) -> Result<(u32, u32)> {
    let l = parse_layout(mons)?;
    Ok((l.width, l.height))
}

/// True for a Hyprland socket2 line that can change the monitor layout.
fn is_monitor_event(line: &str) -> bool {
    let name = line.split_once(">>").map_or(line, |(n, _)| n);
    matches!(name, "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" | "configreloaded")
}

/// Quiet period after a monitor event before the layout is read: Hyprland
/// sends a burst of events while it reconfigures.
const MONITOR_SETTLE: Duration = Duration::from_millis(400);
/// How often the layout is re-read when there is no event socket.
const MONITOR_POLL: Duration = Duration::from_secs(5);

/// Reads Hyprland event lines until the stream ends, calling `changed` once
/// per burst of monitor events, after the burst settles.
async fn follow_events<R, F, Fut>(reader: R, settle: Duration, mut changed: F) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use tokio::io::AsyncBufReadExt;
    let mut lines = reader.lines();
    let mut pending = false;
    loop {
        match tokio::time::timeout(settle, lines.next_line()).await {
            Ok(Ok(Some(line))) => pending |= is_monitor_event(&line),
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                if std::mem::take(&mut pending) {
                    changed().await;
                }
            }
        }
    }
}

fn hypr_event_socket() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    Some(std::path::Path::new(&dir).join("hypr").join(sig).join(".socket2.sock"))
}

/// Keeps the virtual pointer's extent and the source's idea of this screen
/// current when monitors are added, removed or reconfigured. Follows
/// Hyprland's event socket; without one it polls.
pub async fn watch_monitors(
    emu: Emulator,
    tx: tokio::sync::watch::Sender<crate::layout::MonitorLayout>,
    daemon: std::sync::Arc<crate::state::Daemon>,
) {
    let recheck = || {
        let (emu, tx, daemon) = (emu.clone(), tx.clone(), daemon.clone());
        async move {
            let Ok(Ok(layout)) = tokio::task::spawn_blocking(screen_layout).await else {
                return; // mid-reconfigure: keep the last good layout
            };
            let prev = tx.borrow().clone();
            if layout != prev && layout.width > 0 && layout.height > 0 {
                info!(
                    width = layout.width,
                    height = layout.height,
                    monitors = layout.monitors.len(),
                    "monitor layout changed"
                );
                if (layout.width, layout.height) != (prev.width, prev.height) {
                    emu.send(Cmd::Resize { width: layout.width, height: layout.height });
                }
                daemon.set_local_displays(layout.monitors.clone());
                tx.send_replace(layout);
            }
        }
    };
    loop {
        match hypr_event_socket() {
            Some(path) => match tokio::net::UnixStream::connect(&path).await {
                Ok(sock) => {
                    // Catch a change that happened while no socket was open.
                    recheck().await;
                    if let Err(e) = follow_events(tokio::io::BufReader::new(sock), MONITOR_SETTLE, recheck).await {
                        warn!("hyprland event socket: {e}");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) => {
                    warn!("cannot open the hyprland event socket {}: {e}; polling", path.display());
                    tokio::time::sleep(MONITOR_POLL).await;
                    recheck().await;
                }
            },
            None => {
                tokio::time::sleep(MONITOR_POLL).await;
                recheck().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_held_state_files_never_panic() {
        use crate::fuzz::{ROUNDS, Rng};
        let mut rng = Rng::new(10);
        for _ in 0..ROUNDS {
            let raw = if rng.below(2) == 0 { rng.bytes(80) } else { rng.mutate(b"k30 k42 b272") };
            let (k, b) = parse_held(&String::from_utf8_lossy(&raw));
            assert!(k.len() + b.len() <= raw.len());
        }
    }

    #[test]
    fn random_monitor_listings_never_panic() {
        use crate::fuzz::{ROUNDS, Rng};
        let valid = br#"[{"x":0,"y":0,"width":2560,"height":1440,"scale":1.25,"transform":1}]"#;
        let mut rng = Rng::new(11);
        for _ in 0..ROUNDS {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&rng.mutate(valid)) else { continue };
            if let Ok((w, h)) = layout_size(&v) {
                assert!((1..=65535).contains(&w) && (1..=65535).contains(&h));
            }
        }
    }

    #[test]
    fn held_state_round_trips() {
        let keys: HashSet<u16> = [42, 30].into();
        let buttons: HashSet<u16> = [272].into();
        let text = format_held(&keys, &buttons);
        assert_eq!(text, "k30 k42 b272");
        let (mut k, b) = parse_held(&text);
        k.sort();
        assert_eq!((k, b), (vec![30, 42], vec![272]));
        assert_eq!(parse_held("junk kx b"), (vec![], vec![]));
    }

    #[test]
    fn layout_size_spans_all_monitors_with_scale_and_rotation() {
        let one = serde_json::json!([{"x":0,"y":0,"width":3840,"height":2160,"scale":1.5,"transform":0}]);
        assert_eq!(layout_size(&one).unwrap(), (2560, 1440));
        let two = serde_json::json!([
            {"x":0,"y":0,"width":2560,"height":1440,"scale":1.0,"transform":0},
            {"x":2560,"y":0,"width":1080,"height":1920,"scale":1.0,"transform":1}
        ]);
        // The rotated monitor is 1920 wide and 1080 high.
        assert_eq!(layout_size(&two).unwrap(), (4480, 1440));
        assert!(layout_size(&serde_json::json!([])).is_err());
        let huge = serde_json::json!([{"x":0,"y":0,"width":70000,"height":1000,"scale":1.0,"transform":0}]);
        assert!(layout_size(&huge).is_err());
        let empty = serde_json::json!([{"x":0,"y":0,"width":0,"height":0,"scale":1.0,"transform":0}]);
        assert!(layout_size(&empty).is_err());

        // Detailed layout normalizes negative coordinates, skips disabled monitors, and preserves names.
        let neg = serde_json::json!([
            {"name":"HDMI-A-1","description":"Portable 15\"","x":-1920,"y":0,"width":1920,"height":1080,"scale":1.0,"transform":0,"disabled":false},
            {"name":"DP-1","description":"Main 4K","x":0,"y":0,"width":3840,"height":2160,"scale":2.0,"transform":0,"disabled":false},
            {"name":"DP-2","description":"Off","x":1920,"y":0,"width":1920,"height":1080,"scale":1.0,"transform":0,"disabled":true}
        ]);
        let parsed = parse_layout(&neg).unwrap();
        assert_eq!((parsed.width, parsed.height), (3840, 1080));
        assert_eq!(parsed.monitors.len(), 2);
        assert_eq!(parsed.monitors[0].id, "HDMI-A-1");
        assert_eq!(parsed.monitors[0].name, "Portable 15\"");
        assert_eq!((parsed.monitors[0].x, parsed.monitors[0].width), (0.0, 1920.0));
        assert_eq!((parsed.monitors[1].x, parsed.monitors[1].width, parsed.monitors[1].scale), (1920.0, 1920.0, 2.0));
    }

    #[test]
    fn recognises_monitor_events() {
        for l in ["monitoradded>>DP-2", "monitorremoved>>DP-2", "monitoraddedv2>>1,DP-2,x", "configreloaded>>"] {
            assert!(is_monitor_event(l), "{l}");
        }
        for l in ["workspace>>1", "activewindow>>kitty,x", "monitorfocused>>DP-1,1", ""] {
            assert!(!is_monitor_event(l), "{l}");
        }
    }

    /// A fake Hyprland event feed: a burst of monitor events gives one
    /// recheck, and unrelated events give none.
    #[tokio::test]
    async fn event_burst_triggers_one_recheck() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        let (mut feed, reader) = tokio::io::duplex(1024);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let task =
            tokio::spawn(follow_events(tokio::io::BufReader::new(reader), Duration::from_millis(60), move || {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            }));
        feed.write_all(b"workspace>>1\nactivewindow>>a,b\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        feed.write_all(b"monitorremoved>>DP-2\nmonitoradded>>DP-3\nconfigreloaded>>\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(feed);
        task.await.unwrap().unwrap();
    }

    /// A key press the compositor must understand: the virtual keyboard's
    /// keymap has to name these evdev codes, or Hyprland cannot match its
    /// XF86Audio bindings.
    #[test]
    fn keymap_names_the_media_keys() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::COMPILE_NO_FLAGS).unwrap();
        for (code, name) in [
            (113u32, "XF86AudioMute"),
            (114, "XF86AudioLowerVolume"),
            (115, "XF86AudioRaiseVolume"),
            (163, "XF86AudioNext"),
            (164, "XF86AudioPlay"),
            (165, "XF86AudioPrev"),
        ] {
            let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(code + 8), 0, 0);
            let got: Vec<_> = syms.iter().map(|s| xkb::keysym_get_name(*s)).collect();
            assert_eq!(got, [name], "evdev {code}");
        }
    }
}
