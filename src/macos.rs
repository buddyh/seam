//! macOS input capture with a CGEventTap. Needs the Accessibility permission.
//!
//! While focus is local, the tap passes every event through and only watches
//! for the pointer pushing against the configured screen edge. While focus is
//! remote, it swallows keyboard and mouse events and forwards them. The tap
//! callback never waits for the network. Local takeover releases replayed
//! keys and buttons under the same lock that serializes their injection.

use anyhow::{Result, anyhow};
use core_foundation::base::TCFType;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes};
use core_foundation::string::CFString;
use core_graphics::display::{CGDisplay, CGPoint};
use core_graphics::event::{
    CGEvent, CGEventField, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::Peer;
use crate::inject::Replay;
pub const INJECTED: i64 = 0x0053_4541_4d4d_4143;
use crate::keymap::{mac_button_to_evdev, mac_to_evdev};
use crate::layout::{Crossing, Monitor, MonitorLayout, SeamRule, clean_label, detect_crossing, resolve_remote_monitor};

#[derive(Debug)]
pub enum CapEvent {
    /// The pointer crossed a configured seam (or legacy edge).
    Enter(Crossing),
    Motion {
        dx: f64,
        dy: f64,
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
    /// A trackpad scroll, including its momentum, ended.
    ScrollStop,
    /// The emergency hotkey (Control+Option+Escape) was pressed.
    ForceLocal,
    TookOver,
    Repeat(u16),
}

/// Live geometry and routing table read by the event tap without blocking.
struct Routing {
    displays: Vec<Monitor>,
    peers: Vec<Peer>,
    seams: Vec<SeamRule>,
    ready: HashMap<String, MonitorLayout>,
    visitor: Option<Replay>,
}

struct TapState {
    /// mac key codes forwarded down while remote, so their key-up is forwarded too.
    forwarded: HashSet<u16>,
    /// Modifiers already held on the Mac when focus left. Their release is
    /// forwarded and also passed to the Mac, so neither side keeps them stuck.
    held_at_enter: HashSet<u16>,
    /// Last caps lock state seen, to forward one toggle per real change.
    caps: Option<bool>,
    /// evdev codes of media keys forwarded down while remote.
    media_forwarded: HashSet<u16>,
    mac_target: bool,
    park: CGPoint,
}

/// Gives input back to the Mac when the session loop stops checking in while
/// focus is remote (a stuck await, a wedged runtime), so the keyboard and
/// mouse never stay captured with nothing forwarding them.
fn spawn_watchdog(cap: Arc<Capture>, stall: Duration, poll: Duration) -> std::io::Result<()> {
    std::thread::Builder::new().name("seam-watchdog".into()).spawn(move || {
        loop {
            std::thread::sleep(poll);
            if cap.is_remote() && cap.since_checkin() > stall {
                warn!("session loop stalled while focus was remote; restoring local input");
                // No new edge hit may capture input while the loop is stuck.
                cap.peer_ready.store(false, Ordering::SeqCst);
                cap.go_local(None);
            }
        }
    })?;
    Ok(())
}

/// Runs `work` on a new thread and services the main thread's run loop until
/// it returns. NSDistributedNotificationCenter (screen lock, screensaver)
/// delivers only to the main thread's run loop, and tokio's `block_on` would
/// otherwise keep the main thread from ever running it.
pub fn with_main_loop<F>(work: F) -> Result<()>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    use core_foundation::runloop::{CFRunLoopRunInMode, kCFRunLoopDefaultMode};
    // Sets the flag when the worker ends, even by panic.
    struct Done(Arc<AtomicBool>);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let done = Arc::new(AtomicBool::new(false));
    let guard = Done(done.clone());
    let worker = std::thread::Builder::new().name("seam-main".into()).spawn(move || {
        let _guard = guard;
        work()
    })?;
    while !done.load(Ordering::SeqCst) {
        let t = Instant::now();
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, 0) };
        // With no source yet the call returns at once; do not spin.
        if t.elapsed() < Duration::from_millis(50) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    match worker.join() {
        Ok(r) => r,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Adds the media-key tap to the current thread's run loop. A failure only
/// costs media-key forwarding.
fn install_media_tap(ctx: media::Ctx) {
    let info = Box::into_raw(Box::new(ctx)) as *mut c_void;
    // Session tap (1), head insert (0), default options (0), NSSystemDefined only.
    let port = unsafe { CGEventTapCreate(1, 0, 0, 1u64 << media::NS_SYSTEM_DEFINED, media::callback, info) };
    if port.is_null() {
        warn!("media-key tap could not be created; media keys stay on this Mac");
        return;
    }
    media::PORT.store(port, Ordering::SeqCst);
    let mach = unsafe { core_foundation::mach_port::CFMachPort::wrap_under_create_rule(port as _) };
    match mach.create_runloop_source(0) {
        Ok(source) => {
            CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
            unsafe { CGEventTapEnable(port, true) };
            info!("media-key tap installed");
            // Both objects must outlive the run loop.
            std::mem::forget(source);
            std::mem::forget(mach);
        }
        Err(()) => warn!("media-key tap has no run loop source"),
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct Capture {
    remote: Arc<AtomicBool>,
    pub peer_ready: Arc<AtomicBool>,
    /// Lock, sleep and similar: while set, the edge does not cross.
    pub away: Arc<lifecycle::Away>,
    routing: Arc<RwLock<Routing>>,
    state: Arc<Mutex<TapState>>,
    cursor_hidden: Mutex<bool>,
    born: Instant,
    /// Milliseconds since `born` at which the async session loop last ran.
    checkin_ms: AtomicU64,
}

/// While focus is remote, input returns to the Mac if the session loop has
/// not checked in for this long.
const WATCHDOG_STALL: Duration = Duration::from_millis(1500);

static TAP_PORT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: unsafe extern "C" fn(*const c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn AXIsProcessTrusted() -> bool;
    fn CGDisplayIsMain(display: u32) -> u32;
    fn CGDisplayVendorNumber(display: u32) -> u32;
    fn CGDisplayModelNumber(display: u32) -> u32;
    fn CGDisplaySerialNumber(display: u32) -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeRelease(mode: *mut c_void);
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> bool;
}

/// Re-attaches the mouse to the cursor. Run at start-up and by `seam release`
/// so a seam that was killed while it held the pointer cannot leave it frozen.
/// (The hidden cursor needs no such fix: macOS shows it again when the
/// process that hid it exits.)
pub fn restore_local_input() {
    unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
}

/// True while some app holds Secure Event Input; the tap then sees no keys.
pub fn secure_input_enabled() -> bool {
    unsafe { IsSecureEventInputEnabled() }
}

unsafe extern "C" {
    fn dlopen(path: *const std::ffi::c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
}

const RTLD_LAZY: i32 = 1;
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

pub fn accessibility_granted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Lets a background process hide the cursor. Uses a private CoreGraphics
/// call, looked up at run time so a missing symbol only disables hiding.
fn allow_background_cursor_hiding() {
    type DefaultConn = unsafe extern "C" fn() -> i32;
    type SetProp = unsafe extern "C" fn(i32, i32, *const c_void, *const c_void) -> i32;
    unsafe {
        let conn_sym = dlsym(RTLD_DEFAULT, CString::new("_CGSDefaultConnection").unwrap().as_ptr());
        let set_sym = dlsym(RTLD_DEFAULT, CString::new("CGSSetConnectionProperty").unwrap().as_ptr());
        if conn_sym.is_null() || set_sym.is_null() {
            warn!("cannot hide the cursor in the background on this macOS version");
            return;
        }
        let conn: DefaultConn = std::mem::transmute(conn_sym);
        let set: SetProp = std::mem::transmute(set_sym);
        let key = core_foundation::string::CFString::new("SetsCursorInBackground");
        let cid = conn();
        set(
            cid,
            cid,
            key.as_concrete_TypeRef() as *const c_void,
            core_foundation::boolean::CFBoolean::true_value().as_concrete_TypeRef() as *const c_void,
        );
    }
}

/// Looks up a display's human-readable product name via CoreDisplay (best effort).
fn display_name(id: u32) -> Option<String> {
    type InfoFn = unsafe extern "C" fn(u32) -> CFDictionaryRef;
    static FN: OnceLock<Option<InfoFn>> = OnceLock::new();
    let f = (*FN.get_or_init(|| unsafe {
        let lib = dlopen(c"/System/Library/Frameworks/CoreDisplay.framework/CoreDisplay".as_ptr(), RTLD_LAZY);
        if lib.is_null() {
            return None;
        }
        let sym = dlsym(lib, c"CoreDisplay_DisplayCreateInfoDictionary".as_ptr());
        if sym.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, InfoFn>(sym)) }
    }))?;
    let raw = unsafe { f(id) };
    if raw.is_null() {
        return None;
    }
    let dict: CFDictionary<CFString, core_foundation::base::CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(raw) };
    let names = dict.find(CFString::new("DisplayProductName"))?.downcast::<CFDictionary>()?;
    let (_, vals) = names.get_keys_and_values();
    for v in vals {
        let cf = unsafe { core_foundation::base::CFType::wrap_under_get_rule(v) };
        if let Some(s) = cf.downcast::<CFString>() {
            let text = clean_label(&s.to_string());
            if !text.is_empty() && text != "Display" {
                return Some(text);
            }
        }
    }
    None
}

fn display_scale(id: u32) -> f64 {
    let mode = unsafe { CGDisplayCopyDisplayMode(id) };
    if mode.is_null() {
        return 1.0;
    }
    let lw = unsafe { CGDisplayModeGetWidth(mode) };
    let pw = unsafe { CGDisplayModeGetPixelWidth(mode) };
    unsafe { CGDisplayModeRelease(mode) };
    if lw == 0 || pw == 0 {
        return 1.0;
    }
    ((pw as f64) / (lw as f64)).clamp(0.5, 4.0)
}

struct RawMonitor {
    cg_id: u32,
    base_id: String,
    name: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
    primary: bool,
}

/// Online displays on this Mac in CoreGraphics global logical coordinates
/// (top-left origin), with stable hardware-backed IDs.
pub fn monitors() -> Vec<Monitor> {
    let ids = CGDisplay::active_displays().unwrap_or_default();
    let mut raw: Vec<RawMonitor> = ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| {
            let b = CGDisplay::new(id).bounds();
            let primary = unsafe { CGDisplayIsMain(id) != 0 };
            let vendor = unsafe { CGDisplayVendorNumber(id) };
            let model = unsafe { CGDisplayModelNumber(id) };
            let serial = unsafe { CGDisplaySerialNumber(id) };
            let base_id = if vendor != 0 || model != 0 {
                format!("cg:{vendor:04x}:{model:04x}:{serial:08x}")
            } else {
                format!("cgid:{id}")
            };
            let name = display_name(id)
                .unwrap_or_else(|| if primary { "Main Display".into() } else { format!("Display {}", i + 1) });
            let scale = display_scale(id);
            RawMonitor {
                cg_id: id,
                base_id,
                name,
                x: b.origin.x,
                y: b.origin.y,
                width: b.size.width.max(1.0),
                height: b.size.height.max(1.0),
                scale,
                primary,
            }
        })
        .collect();
    // Deterministic ordering so duplicate base IDs (identical panels with
    // serial 0) get stable suffixes across refreshes.
    raw.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.cg_id.cmp(&b.cg_id))
    });
    let mut totals: HashMap<String, usize> = HashMap::new();
    for r in &raw {
        *totals.entry(r.base_id.clone()).or_insert(0) += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    raw.into_iter()
        .map(|r| {
            let count = totals.get(&r.base_id).copied().unwrap_or(1);
            let id = if count > 1 {
                let n = seen.entry(r.base_id.clone()).or_insert(0);
                *n += 1;
                format!("{}-{}", r.base_id, *n)
            } else {
                r.base_id
            };
            Monitor {
                id,
                name: r.name,
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
                scale: r.scale,
                primary: r.primary,
            }
        })
        .collect()
}

// Device-dependent modifier flag bits (IOLLEvent.h, NX_DEVICE*KEYMASK).
fn modifier_down(kvk: u16, flags: u64) -> Option<bool> {
    let bit = match kvk {
        0x3B => 0x0000_0001, // left control
        0x38 => 0x0000_0002, // left shift
        0x3C => 0x0000_0004, // right shift
        0x37 => 0x0000_0008, // left command
        0x36 => 0x0000_0010, // right command
        0x3A => 0x0000_0020, // left option
        0x3D => 0x0000_0040, // right option
        0x3E => 0x0000_2000, // right control
        0x3F => 0x0080_0000, // fn (device-independent secondary fn)
        _ => return None,
    };
    Some(flags & bit != 0)
}

const MODIFIER_KEYS: [u16; 8] = [0x3B, 0x38, 0x3C, 0x37, 0x36, 0x3A, 0x3D, 0x3E];
const FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const KVK_ESCAPE: u16 = 0x35;

/// True when a key-down is the emergency hotkey, Control+Option+Escape.
/// The modifiers count when the event's flags say so, or when seam forwarded
/// them down itself: the tap drops their FlagsChanged events while remote, so
/// the flags alone are not trusted to carry them.
fn is_force_local(kvk: u16, down: bool, flags: u64, forwarded: &HashSet<u16>) -> bool {
    let held = |a: u16, b: u16| forwarded.contains(&a) || forwarded.contains(&b);
    let control = flags & FLAG_CONTROL != 0 || held(0x3B, 0x3E);
    let option = flags & FLAG_OPTION != 0 || held(0x3A, 0x3D);
    down && kvk == KVK_ESCAPE && control && option
}
const SCROLL_PHASE: CGEventField = 99; // kCGScrollWheelEventScrollPhase
const MOMENTUM_PHASE: CGEventField = 123; // kCGScrollWheelEventMomentumPhase
const KVK_CAPS_LOCK: u16 = 0x39;

impl Capture {
    /// Starts the event tap on its own thread. Fails if Accessibility is missing.
    pub fn start(
        peers: Vec<Peer>,
        seams: Vec<SeamRule>,
        on_displays: impl Fn(Vec<Monitor>) + Send + Sync + 'static,
    ) -> Result<(Arc<Capture>, mpsc::UnboundedReceiver<CapEvent>)> {
        if !accessibility_granted() {
            return Err(anyhow!(
                "Accessibility permission is missing. Grant it in System Settings > Privacy & Security > Accessibility for the app that runs seam, then restart seam"
            ));
        }
        restore_local_input();
        allow_background_cursor_hiding();
        let initial_displays = monitors();
        on_displays(initial_displays.clone());
        let routing = Arc::new(RwLock::new(Routing {
            displays: initial_displays,
            peers,
            seams,
            ready: HashMap::new(),
            visitor: None,
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        let cap = Arc::new(Capture {
            remote: Arc::new(AtomicBool::new(false)),
            peer_ready: Arc::new(AtomicBool::new(false)),
            away: lifecycle::Away::new(),
            routing: routing.clone(),
            state: Arc::new(Mutex::new(TapState {
                forwarded: HashSet::new(),
                held_at_enter: HashSet::new(),
                caps: None,
                media_forwarded: HashSet::new(),
                mac_target: false,
                park: CGPoint::new(0.0, 0.0),
            })),
            cursor_hidden: Mutex::new(false),
            born: Instant::now(),
            checkin_ms: AtomicU64::new(0),
        });
        spawn_watchdog(cap.clone(), WATCHDOG_STALL, Duration::from_millis(250))?;
        lifecycle::start(cap.away.clone())?;
        {
            let routing = routing.clone();
            std::thread::Builder::new().name("seam-displays".into()).spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    let mons = monitors();
                    on_displays(mons.clone());
                    routing.write().unwrap_or_else(std::sync::PoisonError::into_inner).displays = mons;
                }
            })?;
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let remote = cap.remote.clone();
        let peer_ready = cap.peer_ready.clone();
        let away = cap.away.clone();
        let state = cap.state.clone();
        let media_ctx = media::Ctx { remote: cap.remote.clone(), state: cap.state.clone(), tx: tx.clone() };
        std::thread::Builder::new().name("seam-tap".into()).spawn(move || {
            let cb = move |_proxy, ty: CGEventType, ev: &CGEvent| -> CallbackResult {
                // A panic must not unwind into CoreGraphics; that would abort.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handle(ty, ev, &remote, (&peer_ready, &away), &state, &routing, &tx)
                }))
                .unwrap_or(CallbackResult::Keep)
            };
            let tap = CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                vec![
                    CGEventType::MouseMoved,
                    CGEventType::LeftMouseDown,
                    CGEventType::LeftMouseUp,
                    CGEventType::RightMouseDown,
                    CGEventType::RightMouseUp,
                    CGEventType::OtherMouseDown,
                    CGEventType::OtherMouseUp,
                    CGEventType::LeftMouseDragged,
                    CGEventType::RightMouseDragged,
                    CGEventType::OtherMouseDragged,
                    CGEventType::ScrollWheel,
                    CGEventType::KeyDown,
                    CGEventType::KeyUp,
                    CGEventType::FlagsChanged,
                ],
                cb,
            );
            let tap = match tap {
                Ok(t) => t,
                Err(()) => {
                    let _ = ready_tx.send(Err(anyhow!("CGEventTapCreate failed; check the Accessibility permission")));
                    return;
                }
            };
            TAP_PORT.store(tap.mach_port().as_concrete_TypeRef() as *mut c_void, Ordering::SeqCst);
            let source = tap.mach_port().create_runloop_source(0).expect("run loop source");
            CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
            tap.enable();
            install_media_tap(media_ctx);
            let _ = ready_tx.send(Ok(()));
            info!("event tap installed");
            CFRunLoop::run_current();
        })?;
        ready_rx.recv()??;
        Ok((cap, rx))
    }

    /// Updates the live peer and seam routing rules without restarting the tap.
    pub fn set_routing(&self, peers: Vec<Peer>, seams: Vec<SeamRule>) {
        let mut r = self.routing.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        r.peers = peers;
        r.seams = seams;
    }

    /// Sets which peer currently has an active, ready session and its monitor layout.
    pub fn set_ready(&self, ready: HashMap<String, MonitorLayout>) {
        self.routing.write().unwrap_or_else(std::sync::PoisonError::into_inner).ready = ready;
    }

    /// Starting a visit and crossing a local edge are mutually exclusive.
    pub fn accept(&self, mut visitor: Replay, x: f64, y: f64) -> bool {
        let mut r = self.routing.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_remote() || r.visitor.is_some() || visitor.motion(x, y).is_err() {
            return false;
        }
        r.visitor = Some(visitor);
        true
    }

    pub fn replay(&self, apply: impl FnOnce(&mut Replay) -> Result<(), ()>) -> Result<(), ()> {
        let mut r = self.routing.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        apply(r.visitor.as_mut().ok_or(())?)
    }

    pub fn visiting(&self) -> bool {
        self.routing.read().unwrap_or_else(std::sync::PoisonError::into_inner).visitor.is_some()
    }

    pub fn end_visit(&self) {
        self.routing.write().unwrap_or_else(std::sync::PoisonError::into_inner).visitor = None;
    }

    /// Read the online Mac displays without copying every display name on each motion.
    pub fn with_displays<T>(&self, read: impl FnOnce(&[Monitor]) -> T) -> T {
        let routing = self.routing.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        read(&routing.displays)
    }

    /// The session loop calls this regularly so the watchdog knows it lives.
    pub fn checkin(&self) {
        self.checkin_ms.store(self.born.elapsed().as_millis() as u64, Ordering::SeqCst);
    }

    fn since_checkin(&self) -> Duration {
        let last = Duration::from_millis(self.checkin_ms.load(Ordering::SeqCst));
        self.born.elapsed().saturating_sub(last)
    }

    pub fn is_remote(&self) -> bool {
        self.remote.load(Ordering::SeqCst)
    }

    /// Called right after the tap reports `Enter`: hide and park the cursor.
    pub fn park(&self, mac_target: bool) {
        lock(&self.state).mac_target = mac_target;
        unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        let mut hidden = lock(&self.cursor_hidden);
        if !*hidden {
            unsafe { CGDisplayHideCursor(0) };
            *hidden = true;
        }
    }

    /// Returns input to this Mac and puts the cursor at `at`.
    pub fn go_local(&self, at: Option<CGPoint>) {
        {
            let mut st = lock(&self.state);
            st.forwarded.clear();
            st.held_at_enter.clear();
            st.media_forwarded.clear();
        }
        // Warp before re-attaching, so the warp's short event suppression
        // does not freeze the mouse after it is attached again.
        if let Some(p) = at {
            let _ = CGDisplay::warp_mouse_cursor_position(p);
        }
        unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        // Last, so the tap cannot re-cross before the state above is reset.
        self.remote.store(false, Ordering::SeqCst);
        let mut hidden = lock(&self.cursor_hidden);
        if *hidden {
            unsafe { CGDisplayShowCursor(0) };
            *hidden = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle(
    ty: CGEventType,
    ev: &CGEvent,
    remote: &AtomicBool,
    (peer_ready, away): (&AtomicBool, &lifecycle::Away),
    state: &Mutex<TapState>,
    routing: &RwLock<Routing>,
    tx: &mpsc::UnboundedSender<CapEvent>,
) -> CallbackResult {
    use CallbackResult::{Drop, Keep};
    let f = |field: CGEventField| ev.get_double_value_field(field);
    let i = |field: CGEventField| ev.get_integer_value_field(field);

    if matches!(ty, CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput) {
        let port = TAP_PORT.load(Ordering::SeqCst);
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        warn!("event tap was disabled by the system; re-enabled");
        return Keep;
    }

    // Posted events may still be in the WindowServer queue after Leave.
    if i(EventField::EVENT_SOURCE_USER_DATA) == INJECTED {
        return Keep;
    }
    if !remote.load(Ordering::SeqCst) {
        let mut r = routing.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(visitor) = r.visitor.take() {
            // Release before passing physical input on. Queued network events
            // cannot recreate the visit, even if they beat TookOver to the loop.
            drop(visitor);
            let _ = tx.send(CapEvent::TookOver);
            return Keep;
        }
        // Only a plain move can cross, so a drag never splits across machines.
        // While away only secure input needs a look: a hit then is counted as refused.
        let blocked = away.is_away();
        if matches!(ty, CGEventType::MouseMoved)
            && peer_ready.load(Ordering::SeqCst)
            && (!blocked || away.has(lifecycle::Reason::SecureInput))
        {
            let dx = f(EventField::MOUSE_EVENT_DELTA_X);
            let dy = f(EventField::MOUSE_EVENT_DELTA_Y);
            let p = ev.location();
            let hit = {
                detect_crossing(
                    &r.displays,
                    &r.peers,
                    &r.seams,
                    |name, target_mon| {
                        r.ready.get(name).is_some_and(|layout| resolve_remote_monitor(layout, target_mon).is_some())
                    },
                    (p.x, p.y),
                    (dx, dy),
                )
            };
            if hit.is_some() && blocked {
                away.note_refused();
                return Keep;
            }
            if let Some(crossing) = hit {
                remote.store(true, Ordering::SeqCst);
                let mut st = lock(state);
                st.forwarded.clear();
                st.held_at_enter.clear();
                st.media_forwarded.clear();
                st.park = p;
                let _ = tx.send(CapEvent::Enter(crossing));
                // Carry modifiers that are already held, so Cmd+drag-to-edge
                // then C still arrives as a shortcut.
                let flags = ev.get_flags().bits();
                st.caps = Some(flags & FLAG_ALPHA_SHIFT != 0);
                for kvk in MODIFIER_KEYS {
                    if modifier_down(kvk, flags) == Some(true)
                        && let Some(code) = mac_to_evdev(kvk)
                    {
                        st.held_at_enter.insert(kvk);
                        let _ = tx.send(CapEvent::Key { code, down: true });
                    }
                }
                return Drop;
            }
        }
        return Keep;
    }

    let send = |e: CapEvent| {
        let _ = tx.send(e);
    };
    match ty {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => {
            send(CapEvent::Motion { dx: f(EventField::MOUSE_EVENT_DELTA_X), dy: f(EventField::MOUSE_EVENT_DELTA_Y) });
            // Keep the hidden cursor parked in case disassociation is ignored.
            let park = lock(state).park;
            let p = ev.location();
            if (p.x - park.x).abs() > 1.0 || (p.y - park.y).abs() > 1.0 {
                let _ = CGDisplay::warp_mouse_cursor_position(park);
            }
            Drop
        }
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => {
            send(CapEvent::Button { code: mac_button_to_evdev(i(EventField::MOUSE_EVENT_BUTTON_NUMBER)), down: true });
            Drop
        }
        CGEventType::LeftMouseUp | CGEventType::RightMouseUp | CGEventType::OtherMouseUp => {
            send(CapEvent::Button { code: mac_button_to_evdev(i(EventField::MOUSE_EVENT_BUTTON_NUMBER)), down: false });
            Drop
        }
        CGEventType::ScrollWheel => {
            let continuous = i(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0;
            let (dx, dy, discrete_x, discrete_y) = if continuous {
                (
                    -f(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2),
                    -f(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
                    0,
                    0,
                )
            } else {
                let lx = -i(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2) as i32;
                let ly = -i(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as i32;
                (lx as f64 * 15.0, ly as f64 * 15.0, lx, ly)
            };
            if dx != 0.0 || dy != 0.0 {
                send(CapEvent::Scroll { dx, dy, discrete_x, discrete_y });
            }
            // Stop at the end of macOS momentum (3) or on a cancelled gesture
            // (8). Not at finger lift: macOS sends its own momentum next, and a
            // stop there would make toolkits add a second fling of their own.
            let phase = i(SCROLL_PHASE);
            let momentum = i(MOMENTUM_PHASE);
            if continuous && (momentum == 3 || phase == 8) {
                send(CapEvent::ScrollStop);
            }
            Drop
        }
        CGEventType::KeyDown | CGEventType::KeyUp => {
            let kvk = i(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
            let down = matches!(ty, CGEventType::KeyDown);
            let flags = ev.get_flags().bits();
            let mut st = lock(state);
            if is_force_local(kvk, down, flags, &st.forwarded) {
                drop(st);
                send(CapEvent::ForceLocal);
                return Drop;
            }
            if !down && !st.forwarded.contains(&kvk) {
                // Pressed before focus left this Mac: release it here.
                return Keep;
            }
            if down && i(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0 {
                if st.forwarded.contains(&kvk)
                    && let Some(code) = mac_to_evdev(kvk)
                {
                    send(CapEvent::Repeat(code));
                }
                return Drop; // Linux repeats on its own
            }
            if down {
                st.forwarded.insert(kvk);
            } else {
                st.forwarded.remove(&kvk);
            }
            if let Some(code) = mac_to_evdev(kvk) {
                send(CapEvent::Key { code, down });
            }
            Drop
        }
        CGEventType::FlagsChanged => {
            let kvk = i(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
            let flags = ev.get_flags().bits();
            let mut st = lock(state);
            if kvk == KVK_CAPS_LOCK {
                let on = flags & FLAG_ALPHA_SHIFT != 0;
                if st.caps.is_some_and(|c| c != on) {
                    send(CapEvent::Key { code: 58, down: true });
                    send(CapEvent::Key { code: 58, down: false });
                }
                st.caps = Some(on);
                return Drop;
            }
            let Some(down) = modifier_down(kvk, flags) else { return Drop };
            if !down && st.held_at_enter.remove(&kvk) {
                // Held since before focus left: release it on both machines.
                if let Some(code) = mac_to_evdev(kvk) {
                    send(CapEvent::Key { code, down: false });
                }
                return Keep;
            }
            if !down && !st.forwarded.contains(&kvk) {
                return Keep;
            }
            if down {
                st.forwarded.insert(kvk);
            } else {
                st.forwarded.remove(&kvk);
            }
            if let Some(code) = mac_to_evdev(kvk) {
                send(CapEvent::Key { code, down });
            }
            Drop
        }
        _ => Keep,
    }
}

/// Lock, sleep, screensaver and fast-user-switch tracking. While any of them
/// is active the Mac is "away": remote focus is given up and the screen edge
/// refuses to cross.
pub mod lifecycle {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::runloop::CFRunLoop;
    use core_foundation::string::CFString;
    use objc2::rc::Retained;
    use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{
        NSDistributedNotificationCenter, NSNotification, NSNotificationSuspensionBehavior, NSObject, NSObjectProtocol,
        NSString,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;
    use tokio::sync::watch;
    use tracing::{info, warn};

    /// Why the Mac is not in front of its user. Each is a separate bit, so
    /// "asleep" ending cannot hide "still locked".
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Reason {
        Sleep = 1,
        ScreensSleep = 2,
        Locked = 4,
        SessionInactive = 8,
        Screensaver = 16,
        /// An app holds Secure Event Input: the tap sees no keys.
        SecureInput = 32,
    }

    impl Reason {
        const ALL: [Reason; 6] = [
            Reason::Sleep,
            Reason::ScreensSleep,
            Reason::Locked,
            Reason::SessionInactive,
            Reason::Screensaver,
            Reason::SecureInput,
        ];

        /// A short phrase for logs.
        pub fn label(self) -> &'static str {
            match self {
                Reason::Sleep => "Mac asleep",
                Reason::ScreensSleep => "display asleep",
                Reason::Locked => "Mac locked",
                Reason::SessionInactive => "user session inactive",
                Reason::Screensaver => "screensaver",
                Reason::SecureInput => "secure input",
            }
        }
    }

    /// Which notification centre posts a name.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Center {
        Workspace,
        Distributed,
    }

    pub struct Entry {
        pub center: Center,
        pub name: &'static str,
        pub reason: Reason,
        /// True when the notification starts the reason, false when it ends it.
        pub on: bool,
    }

    const fn e(center: Center, name: &'static str, reason: Reason, on: bool) -> Entry {
        Entry { center, name, reason, on }
    }

    /// Every notification seam listens to.
    pub const ENTRIES: &[Entry] = &[
        e(Center::Workspace, "NSWorkspaceWillSleepNotification", Reason::Sleep, true),
        e(Center::Workspace, "NSWorkspaceDidWakeNotification", Reason::Sleep, false),
        e(Center::Workspace, "NSWorkspaceScreensDidSleepNotification", Reason::ScreensSleep, true),
        e(Center::Workspace, "NSWorkspaceScreensDidWakeNotification", Reason::ScreensSleep, false),
        e(Center::Workspace, "NSWorkspaceSessionDidResignActiveNotification", Reason::SessionInactive, true),
        e(Center::Workspace, "NSWorkspaceSessionDidBecomeActiveNotification", Reason::SessionInactive, false),
        e(Center::Distributed, "com.apple.screenIsLocked", Reason::Locked, true),
        e(Center::Distributed, "com.apple.screenIsUnlocked", Reason::Locked, false),
        e(Center::Distributed, "com.apple.screensaver.didstart", Reason::Screensaver, true),
        e(Center::Distributed, "com.apple.screensaver.didstop", Reason::Screensaver, false),
        e(Center::Distributed, "com.apple.screensaver.willstop", Reason::Screensaver, false),
    ];

    /// The shared "is the Mac away" state. Cheap to read from the event tap.
    pub struct Away {
        mask: AtomicU8,
        /// The bit of the reason that started most recently.
        last_started: AtomicU8,
        /// Bumped each time an edge hit is refused because of secure input.
        refused: watch::Sender<u64>,
        /// Bumped each time a reason starts, never when one ends. The session
        /// loop gives up remote focus on every bump, even if the Mac woke
        /// again before the loop got to run.
        started: watch::Sender<u64>,
    }

    impl Away {
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                mask: AtomicU8::new(0),
                last_started: AtomicU8::new(0),
                refused: watch::channel(0).0,
                started: watch::channel(0).0,
            })
        }

        pub fn is_away(&self) -> bool {
            self.mask.load(Ordering::SeqCst) != 0
        }

        pub fn has(&self, reason: Reason) -> bool {
            self.mask.load(Ordering::SeqCst) & reason as u8 != 0
        }

        /// The reason that started most recently, even if it has ended since.
        pub fn last_started(&self) -> Option<Reason> {
            let bit = self.last_started.load(Ordering::SeqCst);
            Reason::ALL.into_iter().find(|r| *r as u8 == bit)
        }

        /// Records an edge hit that was refused for secure input. Called from the tap.
        pub fn note_refused(&self) {
            self.refused.send_modify(|n| *n += 1);
        }

        pub fn subscribe_refused(&self) -> watch::Receiver<u64> {
            self.refused.subscribe()
        }

        #[cfg(test)]
        pub fn reasons(&self) -> u8 {
            self.mask.load(Ordering::SeqCst)
        }

        pub fn subscribe(&self) -> watch::Receiver<u64> {
            self.started.subscribe()
        }

        pub fn set(&self, reason: Reason, on: bool) {
            let bit = reason as u8;
            if on {
                let before = self.mask.fetch_or(bit, Ordering::SeqCst);
                if before & bit == 0 {
                    self.last_started.store(bit, Ordering::SeqCst);
                    info!(?reason, "Mac is away; remote focus is released and the edge is disabled");
                    self.started.send_modify(|n| *n += 1);
                }
            } else {
                let before = self.mask.fetch_and(!bit, Ordering::SeqCst);
                if before & bit != 0 {
                    info!(?reason, away = self.is_away(), "Mac reason ended");
                }
            }
        }
    }

    struct ObserverIvars {
        entries: &'static [Entry],
        away: Arc<Away>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and the class has no Drop.
        #[unsafe(super = NSObject)]
        #[ivars = ObserverIvars]
        struct Observer;

        unsafe impl NSObjectProtocol for Observer {}

        impl Observer {
            #[unsafe(method(seamNotified:))]
            fn notified(&self, n: &NSNotification) {
                let name = n.name().to_string();
                let iv = self.ivars();
                for entry in iv.entries.iter().filter(|e| e.name == name) {
                    iv.away.set(entry.reason, entry.on);
                }
            }
        }
    );

    impl Observer {
        fn new(entries: &'static [Entry], away: Arc<Away>) -> Retained<Self> {
            let this = Self::alloc().set_ivars(ObserverIvars { entries, away });
            unsafe { msg_send![super(this), init] }
        }
    }

    /// Registers `entries` and runs a run loop for them on a new thread. The
    /// notification centres deliver to the thread's run loop, so the tokio
    /// runtime cannot host this. (The distributed centre ignores the
    /// block-based observer API, so this uses a selector observer.)
    pub fn watch(entries: &'static [Entry], away: Arc<Away>) -> std::io::Result<()> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("seam-lifecycle".into()).spawn(move || {
            let observer = Observer::new(entries, away);
            let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
            let distributed = NSDistributedNotificationCenter::defaultCenter();
            for entry in entries {
                let name = NSString::from_str(entry.name);
                // SAFETY: `seamNotified:` exists on Observer and takes one NSNotification.
                unsafe {
                    match entry.center {
                        Center::Workspace => workspace.addObserver_selector_name_object(
                            &observer,
                            sel!(seamNotified:),
                            Some(&name),
                            None,
                        ),
                        Center::Distributed => distributed.addObserver_selector_name_object_suspensionBehavior(
                            &observer,
                            sel!(seamNotified:),
                            Some(&name),
                            None,
                            NSNotificationSuspensionBehavior::DeliverImmediately,
                        ),
                    }
                }
            }
            let _ = ready_tx.send(());
            // The centres do not retain their observers: keep it alive for
            // the life of the process.
            let _observer = observer;
            loop {
                // Returns at once while the run loop has no source yet.
                CFRunLoop::run_current();
                std::thread::sleep(Duration::from_millis(200));
            }
        })?;
        let _ = ready_rx.recv();
        Ok(())
    }

    /// Starts the production watcher: notifications plus a slow poll of the
    /// session dictionary, so a lost "unlocked" notification cannot leave the
    /// edge disabled for good.
    pub fn start(away: Arc<Away>) -> std::io::Result<()> {
        watch(ENTRIES, away.clone())?;
        std::thread::Builder::new().name("seam-session-poll".into()).spawn(move || {
            let mut poll = Poll::default();
            loop {
                if let Some(s) = session_state() {
                    poll.apply(&away, &s);
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        })?;
        Ok(())
    }

    /// What the poll itself has set. It clears only that, so it can never
    /// undo a reason a notification set before the session dictionary shows it.
    #[derive(Default)]
    struct Poll {
        locked: bool,
        inactive: bool,
    }

    impl Poll {
        fn apply(&mut self, away: &Away, s: &SessionState) {
            let inactive = !s.on_console;
            if s.locked != self.locked {
                self.locked = s.locked;
                away.set(Reason::Locked, s.locked);
            }
            if inactive != self.inactive {
                self.inactive = inactive;
                away.set(Reason::SessionInactive, inactive);
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct SessionState {
        pub locked: bool,
        pub on_console: bool,
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }

    /// Reads the login session's lock and console flags. None when there is
    /// no window-server session (for example over ssh).
    pub fn session_state() -> Option<SessionState> {
        let raw = unsafe { CGSessionCopyCurrentDictionary() };
        if raw.is_null() {
            warn_once();
            return None;
        }
        let dict: CFDictionary<CFString, core_foundation::base::CFType> =
            unsafe { CFDictionary::wrap_under_create_rule(raw) };
        let flag = |key: &str| dict.find(CFString::new(key)).and_then(|v| v.downcast::<CFBoolean>()).map(bool::from);
        Some(SessionState {
            locked: flag("CGSSessionScreenIsLocked").unwrap_or(false),
            on_console: flag("kCGSSessionOnConsoleKey").unwrap_or(true),
        })
    }

    /// The pid of the process holding Secure Event Input, when the session
    /// dictionary names one.
    pub fn secure_input_pid() -> Option<i32> {
        let raw = unsafe { CGSessionCopyCurrentDictionary() };
        if raw.is_null() {
            return None;
        }
        let dict: CFDictionary<CFString, core_foundation::base::CFType> =
            unsafe { CFDictionary::wrap_under_create_rule(raw) };
        let v = dict.find(CFString::new("kCGSSessionSecureInputPID"))?;
        v.downcast::<core_foundation::number::CFNumber>()?.to_i32().filter(|p| *p > 0)
    }

    fn warn_once() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| warn!("no window-server session; lock state is tracked from notifications only"));
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use objc2_foundation::NSNotificationName;

        #[test]
        fn reasons_are_independent_and_bump_only_on_start() {
            let away = Away::new();
            let rx = away.subscribe();
            assert!(!away.is_away());
            away.set(Reason::Locked, true);
            away.set(Reason::Sleep, true);
            assert!(away.is_away());
            assert_eq!(*rx.borrow(), 2);
            // A repeated start is not a new event.
            away.set(Reason::Sleep, true);
            assert_eq!(*rx.borrow(), 2);
            away.set(Reason::Sleep, false);
            assert!(away.is_away(), "still locked");
            away.set(Reason::Locked, false);
            assert!(!away.is_away());
            assert_eq!(*rx.borrow(), 2, "ending a reason does not bump");
        }

        #[test]
        fn poll_never_clears_what_a_notification_set() {
            let away = Away::new();
            let mut poll = Poll::default();
            let calm = SessionState { locked: false, on_console: true };
            let locked = SessionState { locked: true, on_console: true };
            // A notification locks before the dictionary shows it.
            away.set(Reason::Locked, true);
            poll.apply(&away, &calm);
            assert!(away.is_away(), "poll must not clear the notification's lock");
            // Once the poll has seen the lock itself, it may clear it.
            poll.apply(&away, &locked);
            poll.apply(&away, &calm);
            assert!(!away.is_away());
            // A fast user switch seen only by the poll is cleared by the poll.
            poll.apply(&away, &SessionState { locked: false, on_console: false });
            assert_eq!(away.reasons(), Reason::SessionInactive as u8);
            poll.apply(&away, &calm);
            assert!(!away.is_away());
        }

        #[test]
        fn production_names_are_the_documented_ones() {
            let names: Vec<_> = ENTRIES.iter().map(|e| e.name).collect();
            for n in [
                "NSWorkspaceWillSleepNotification",
                "NSWorkspaceScreensDidSleepNotification",
                "NSWorkspaceSessionDidResignActiveNotification",
                "com.apple.screenIsLocked",
                "com.apple.screenIsUnlocked",
                "com.apple.screensaver.didstart",
            ] {
                assert!(names.contains(&n), "{n}");
            }
            // Every start has a matching end.
            for reason in
                [Reason::Sleep, Reason::ScreensSleep, Reason::Locked, Reason::SessionInactive, Reason::Screensaver]
            {
                assert!(ENTRIES.iter().any(|e| e.reason == reason && e.on));
                assert!(ENTRIES.iter().any(|e| e.reason == reason && !e.on));
            }
        }

        fn wait_for(f: impl Fn() -> bool) -> bool {
            for _ in 0..100 {
                if f() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        }

        /// Posts the real NSWorkspace names to this process's own workspace
        /// centre. Nothing outside this process hears them, so no sleep or
        /// lock happens and no other app reacts.
        #[test]
        fn workspace_notifications_drive_the_state() {
            let away = Away::new();
            watch(ENTRIES, away.clone()).unwrap();
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            let post = |name: &str| {
                let n: &NSNotificationName = &NSString::from_str(name);
                unsafe { center.postNotificationName_object(n, None) };
            };
            post("NSWorkspaceWillSleepNotification");
            assert!(wait_for(|| away.reasons() == Reason::Sleep as u8));
            post("NSWorkspaceDidWakeNotification");
            assert!(wait_for(|| !away.is_away()));
            post("NSWorkspaceSessionDidResignActiveNotification");
            assert!(wait_for(|| away.reasons() == Reason::SessionInactive as u8));
            post("NSWorkspaceSessionDidBecomeActiveNotification");
            assert!(wait_for(|| !away.is_away()));
            post("NSWorkspaceScreensDidSleepNotification");
            assert!(wait_for(|| away.reasons() == Reason::ScreensSleep as u8));
            post("NSWorkspaceScreensDidWakeNotification");
            assert!(wait_for(|| !away.is_away()));
        }

        #[test]
        fn session_dictionary_is_readable() {
            // Read only. The value depends on whether this runs in a GUI session.
            let s = session_state();
            println!("{s:?}");
        }
    }
}

/// Media keys (volume, mute, play/pause, track skip) are not key events on
/// macOS: they arrive as NSSystemDefined events (CGEventType 14) that the
/// `core-graphics` enum cannot represent, so they get their own raw tap.
pub mod media {
    use super::{CapEvent, TapState, lock};
    use objc2::encode::{Encode, Encoding, RefEncode};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{msg_send, rc::Retained};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    pub const NS_SYSTEM_DEFINED: u32 = 14;
    const SUBTYPE_AUX_CONTROL_BUTTONS: i16 = 8;
    const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    // NX_KEYTYPE_* (IOKit ev_keymap.h).
    const NX_SOUND_UP: u32 = 0;
    const NX_SOUND_DOWN: u32 = 1;
    const NX_MUTE: u32 = 7;
    const NX_PLAY: u32 = 16;
    const NX_NEXT: u32 = 17;
    const NX_PREVIOUS: u32 = 18;
    const NX_FAST: u32 = 19;
    const NX_REWIND: u32 = 20;

    #[derive(Debug, PartialEq, Eq)]
    pub struct MediaKey {
        pub nx: u32,
        pub down: bool,
        pub repeat: bool,
    }

    /// Decodes the subtype and `data1` of an NSSystemDefined event.
    /// `data1` is `keyCode << 16 | keyFlags`; flags bit 0 is auto-repeat and
    /// bits 8..16 are the key state (0xA down, 0xB up).
    pub fn decode(subtype: i16, data1: isize) -> Option<MediaKey> {
        if subtype != SUBTYPE_AUX_CONTROL_BUTTONS {
            return None;
        }
        let data = data1 as u32;
        let flags = data & 0xFFFF;
        let down = match (flags & 0xFF00) >> 8 {
            0xA => true,
            0xB => false,
            _ => return None,
        };
        Some(MediaKey { nx: (data & 0xFFFF_0000) >> 16, down, repeat: flags & 1 != 0 })
    }

    /// Linux evdev code for an NX media key. Brightness and keyboard
    /// backlight keys have no entry: they stay on this Mac.
    pub fn nx_to_evdev(nx: u32) -> Option<u16> {
        Some(match nx {
            NX_SOUND_UP => 115,             // KEY_VOLUMEUP
            NX_SOUND_DOWN => 114,           // KEY_VOLUMEDOWN
            NX_MUTE => 113,                 // KEY_MUTE
            NX_PLAY => 164,                 // KEY_PLAYPAUSE
            NX_NEXT | NX_FAST => 163,       // KEY_NEXTSONG
            NX_PREVIOUS | NX_REWIND => 165, // KEY_PREVIOUSSONG
            _ => return None,
        })
    }

    #[repr(C)]
    struct OpaqueCGEvent {
        _p: [u8; 0],
    }
    // SAFETY: matches the encoding of CGEventRef, `^{__CGEvent=}`.
    unsafe impl Encode for OpaqueCGEvent {
        const ENCODING: Encoding = Encoding::Struct("__CGEvent", &[]);
    }
    unsafe impl RefEncode for OpaqueCGEvent {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
    }

    /// Reads the subtype and `data1` of a CGEvent through NSEvent.
    fn ns_fields(ev: *mut c_void) -> Option<(i16, isize)> {
        objc2::rc::autoreleasepool(|_| {
            let cls = AnyClass::get(c"NSEvent")?;
            let ns: Option<Retained<AnyObject>> = unsafe { msg_send![cls, eventWithCGEvent: ev as *mut OpaqueCGEvent] };
            let ns = ns?;
            let subtype: i16 = unsafe { msg_send![&*ns, subtype] };
            let data1: isize = unsafe { msg_send![&*ns, data1] };
            Some((subtype, data1))
        })
    }

    /// Decodes a raw CGEvent of type 14.
    pub fn decode_cg_event(ev: *mut c_void) -> Option<MediaKey> {
        let (subtype, data1) = ns_fields(ev)?;
        decode(subtype, data1)
    }

    /// What the tap callback needs. Leaked at start: the tap lives as long as
    /// the process.
    pub(super) struct Ctx {
        pub(super) remote: Arc<AtomicBool>,
        pub(super) state: Arc<Mutex<TapState>>,
        pub(super) tx: mpsc::UnboundedSender<CapEvent>,
    }

    /// Returns true when the event must be swallowed.
    fn handle(ctx: &Ctx, ev: *mut c_void) -> bool {
        if !ctx.remote.load(Ordering::SeqCst) {
            return false;
        }
        let Some(key) = decode_cg_event(ev) else { return false };
        let Some(code) = nx_to_evdev(key.nx) else { return false };
        let mut st = lock(&ctx.state);
        if st.mac_target {
            return false;
        }
        if key.down {
            if key.repeat {
                return true; // the receiving side repeats on its own
            }
            st.media_forwarded.insert(code);
        } else if !st.media_forwarded.remove(&code) {
            return false; // pressed before focus left: release it here
        }
        let _ = ctx.tx.send(CapEvent::Key { code, down: key.down });
        true
    }

    pub static PORT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

    pub unsafe extern "C" fn callback(
        _proxy: *const c_void,
        ty: u32,
        ev: *mut c_void,
        info: *mut c_void,
    ) -> *mut c_void {
        if ty == TAP_DISABLED_BY_TIMEOUT || ty == TAP_DISABLED_BY_USER_INPUT {
            let port = PORT.load(Ordering::SeqCst);
            if !port.is_null() {
                unsafe { super::CGEventTapEnable(port, true) };
            }
            return ev;
        }
        if ty != NS_SYSTEM_DEFINED || info.is_null() {
            return ev;
        }
        let ctx = unsafe { &*(info as *const Ctx) };
        // A panic must not unwind into CoreGraphics.
        let swallow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(ctx, ev))).unwrap_or(false);
        if swallow { std::ptr::null_mut() } else { ev }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn data1(nx: u32, state: u32, repeat: bool) -> isize {
            ((nx << 16) | (state << 8) | repeat as u32) as isize
        }

        #[test]
        fn decodes_down_up_and_repeat() {
            assert_eq!(decode(8, data1(NX_SOUND_UP, 0xA, false)), Some(MediaKey { nx: 0, down: true, repeat: false }));
            assert_eq!(decode(8, data1(NX_PLAY, 0xB, false)), Some(MediaKey { nx: 16, down: false, repeat: false }));
            assert_eq!(decode(8, data1(NX_SOUND_DOWN, 0xA, true)), Some(MediaKey { nx: 1, down: true, repeat: true }));
        }

        #[test]
        fn ignores_other_subtypes_and_states() {
            assert_eq!(decode(1, data1(NX_PLAY, 0xA, false)), None); // power key subtype
            assert_eq!(decode(8, data1(NX_PLAY, 0x3, false)), None);
        }

        #[test]
        fn maps_to_evdev() {
            assert_eq!(nx_to_evdev(NX_SOUND_UP), Some(115));
            assert_eq!(nx_to_evdev(NX_SOUND_DOWN), Some(114));
            assert_eq!(nx_to_evdev(NX_MUTE), Some(113));
            assert_eq!(nx_to_evdev(NX_PLAY), Some(164));
            assert_eq!(nx_to_evdev(NX_NEXT), Some(163));
            assert_eq!(nx_to_evdev(NX_FAST), Some(163));
            assert_eq!(nx_to_evdev(NX_PREVIOUS), Some(165));
            assert_eq!(nx_to_evdev(NX_REWIND), Some(165));
            assert_eq!(nx_to_evdev(2), None); // brightness up stays on the Mac
        }

        /// Builds a real NSEvent, takes its CGEvent and decodes it, the same
        /// path the tap uses. Nothing is posted, so no key reaches the system.
        #[test]
        fn decodes_a_real_cg_event() {
            use objc2_foundation::NSPoint;
            for (nx, state, expect_down) in [(NX_SOUND_UP, 0xAu32, true), (NX_PLAY, 0xB, false)] {
                objc2::rc::autoreleasepool(|_| {
                    let cls = AnyClass::get(c"NSEvent").expect("NSEvent class (AppKit not linked?)");
                    let ns: Option<Retained<AnyObject>> = unsafe {
                        msg_send![cls,
                            otherEventWithType: 14usize,
                            location: NSPoint::new(0.0, 0.0),
                            modifierFlags: 0usize,
                            timestamp: 0.0f64,
                            windowNumber: 0isize,
                            context: std::ptr::null::<AnyObject>(),
                            subtype: 8i16,
                            data1: data1(nx, state, false),
                            data2: -1isize]
                    };
                    let ns = ns.expect("NSEvent");
                    let cg: *mut OpaqueCGEvent = unsafe { msg_send![&*ns, CGEvent] };
                    assert!(!cg.is_null());
                    let key = decode_cg_event(cg as *mut c_void).expect("decoded");
                    assert_eq!((key.nx, key.down), (nx, expect_down));
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Edge;

    fn mon(id: &str, x: f64, y: f64, w: f64, h: f64) -> Monitor {
        Monitor { id: id.into(), name: id.into(), x, y, width: w, height: h, scale: 1.0, primary: x == 0.0 && y == 0.0 }
    }

    fn peer(edge: Edge) -> Peer {
        Peer {
            allow_control: false,
            name: "linux-box".into(),
            fingerprint: "aa".repeat(32),
            addr: Some("192.0.2.5:7461".parse().unwrap()),
            edge: Some(edge),
        }
    }

    #[test]
    fn right_edge_only_at_outer_edge() {
        let ds = vec![mon("a", 0.0, 0.0, 1000.0, 800.0), mon("b", 1000.0, 0.0, 500.0, 900.0)];
        let peers = vec![peer(Edge::Right)];
        // Inner edge between the two displays: no crossing.
        assert!(detect_crossing(&ds, &peers, &[], |_, _| true, (999.5, 100.0), (3.0, 0.0)).is_none());
        // Outer right edge of the second display: crossing.
        assert!(detect_crossing(&ds, &peers, &[], |_, _| true, (1499.5, 100.0), (3.0, 0.0)).is_some());
        // Moving left at the outer edge: no crossing.
        assert!(detect_crossing(&ds, &peers, &[], |_, _| true, (1499.5, 100.0), (-3.0, 0.0)).is_none());
        // Part of the first display's right edge below the second display is outer.
        let ds2 = vec![mon("a", 0.0, 0.0, 1000.0, 800.0), mon("b", 1000.0, 0.0, 500.0, 400.0)];
        assert!(detect_crossing(&ds2, &peers, &[], |_, _| true, (999.5, 600.0), (3.0, 0.0)).is_some());
    }

    #[test]
    fn left_edge() {
        let ds = vec![mon("a", 0.0, 0.0, 1000.0, 800.0)];
        assert!(detect_crossing(&ds, &[peer(Edge::Left)], &[], |_, _| true, (0.0, 10.0), (-2.0, 0.0)).is_some());
        assert!(detect_crossing(&ds, &[peer(Edge::Right)], &[], |_, _| true, (0.0, 10.0), (-2.0, 0.0)).is_none());
    }

    #[test]
    fn active_monitors_list_is_readable() {
        // Read-only check against CoreGraphics on this Mac.
        let list = monitors();
        for m in &list {
            assert!(!m.id.is_empty());
            assert!(m.width >= 1.0 && m.height >= 1.0);
            assert!(m.scale >= 0.5);
        }
    }

    fn idle_capture() -> Arc<Capture> {
        Arc::new(Capture {
            remote: Arc::new(AtomicBool::new(false)),
            peer_ready: Arc::new(AtomicBool::new(false)),
            away: lifecycle::Away::new(),
            routing: Arc::new(RwLock::new(Routing {
                displays: Vec::new(),
                peers: Vec::new(),
                seams: Vec::new(),
                ready: HashMap::new(),
                visitor: None,
            })),
            state: Arc::new(Mutex::new(TapState {
                forwarded: HashSet::new(),
                held_at_enter: HashSet::new(),
                caps: None,
                media_forwarded: HashSet::new(),
                mac_target: false,
                park: CGPoint::new(0.0, 0.0),
            })),
            cursor_hidden: Mutex::new(false),
            born: Instant::now(),
            checkin_ms: AtomicU64::new(0),
        })
    }

    #[test]
    fn physical_input_cancels_the_only_visit_before_queued_replay() {
        use crate::proto::Msg;
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
        let cap = idle_capture();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let event = || {
            CGEvent::new_keyboard_event(CGEventSource::new(CGEventSourceStateID::Private).unwrap(), 0, true).unwrap()
        };
        let tap = |event: &CGEvent| {
            handle(
                CGEventType::KeyDown,
                event,
                &cap.remote,
                (&cap.peer_ready, &cap.away),
                &cap.state,
                &cap.routing,
                &tx,
            )
        };
        let visitor = || Replay::simulated(|_| {});
        cap.remote.store(true, Ordering::SeqCst);
        assert!(!cap.accept(visitor(), 4., 5.));
        cap.remote.store(false, Ordering::SeqCst);
        assert!(cap.accept(visitor(), 4., 5.));
        assert!(!cap.accept(visitor(), 4., 5.));
        cap.replay(|v| v.apply(Msg::Key { code: 125, down: true })).unwrap();
        let injected = event();
        injected.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED);
        assert!(matches!(tap(&injected), CallbackResult::Keep));
        assert!(cap.visiting());
        let physical = event();
        assert_ne!(physical.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA), INJECTED);
        assert!(matches!(tap(&physical), CallbackResult::Keep));
        assert!(!cap.visiting());
        assert!(cap.replay(|_| panic!("late event")).is_err());
        assert!(matches!(rx.try_recv(), Ok(CapEvent::TookOver)));
    }

    #[test]
    fn watchdog_restores_input_only_when_the_loop_stalls() {
        let cap = idle_capture();
        spawn_watchdog(cap.clone(), Duration::from_millis(150), Duration::from_millis(20)).unwrap();
        // A loop that keeps checking in keeps focus remote.
        cap.remote.store(true, Ordering::SeqCst);
        for _ in 0..15 {
            cap.checkin();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(cap.is_remote());
        // A stalled loop gets input restored within a few polls, and the edge
        // is disarmed so nothing captures again until the loop is back.
        cap.peer_ready.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(400));
        assert!(!cap.is_remote());
        assert!(!cap.peer_ready.load(Ordering::SeqCst));
    }

    #[test]
    fn with_main_loop_returns_the_result_and_survives_a_panic() {
        // The CF run loop must be serviced from the thread that calls it; the
        // test thread works for this because no source needs the main loop.
        assert!(with_main_loop(|| Ok(())).is_ok());
        assert!(with_main_loop(|| Err(anyhow!("boom"))).is_err());
        let caught = std::panic::catch_unwind(|| with_main_loop(|| panic!("worker panic")));
        assert!(caught.is_err(), "a worker panic must reach the caller, not hang it");
    }

    #[test]
    fn modifier_bits() {
        assert_eq!(modifier_down(0x38, 0x2), Some(true));
        assert_eq!(modifier_down(0x38, 0x4), Some(false)); // right shift held, left released
        assert_eq!(modifier_down(0x00, 0xffff), None);
    }

    #[test]
    fn force_local_hotkey() {
        let none = HashSet::new();
        let both = FLAG_CONTROL | FLAG_OPTION;
        assert!(is_force_local(KVK_ESCAPE, true, both, &none));
        assert!(!is_force_local(KVK_ESCAPE, false, both, &none), "key-up is not the hotkey");
        assert!(!is_force_local(KVK_ESCAPE, true, FLAG_CONTROL, &none));
        assert!(!is_force_local(0x0E, true, both, &none), "Control+Option+E is not the hotkey");
        // The flags lack the modifiers, but seam forwarded them down (right
        // Control, left Option): still the hotkey.
        assert!(is_force_local(KVK_ESCAPE, true, 0, &HashSet::from([0x3E, 0x3A])));
        assert!(is_force_local(KVK_ESCAPE, true, FLAG_OPTION, &HashSet::from([0x3B])));
        assert!(!is_force_local(KVK_ESCAPE, true, 0, &HashSet::from([0x3B, 0x38])), "Control+Shift is not enough");
    }
}
