//! macOS call detection through CoreAudio process objects (macOS 14+): every
//! process with an audio client is an object, and `IsRunningInput` says whether
//! it is recording right now. Read-only: nothing here starts, stops or routes
//! audio.

use anyhow::{Result, bail};
use core_foundation::base::TCFType;
use core_foundation::string::{CFString, CFStringRef};
use std::ffi::c_void;

use super::{Activity, Probe};

const SYSTEM_OBJECT: u32 = 1;
const GLOBAL: u32 = fourcc(*b"glob");
const MAIN: u32 = 0;
const PROCESS_LIST: u32 = fourcc(*b"prs#");
const PID: u32 = fourcc(*b"ppid");
const BUNDLE_ID: u32 = fourcc(*b"pbid");
const RUNNING_INPUT: u32 = fourcc(*b"piri");
const RUNNING_OUTPUT: u32 = fourcc(*b"piro");

const fn fourcc(b: [u8; 4]) -> u32 {
    u32::from_be_bytes(b)
}

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

fn addr(selector: u32) -> Address {
    Address { selector, scope: GLOBAL, element: MAIN }
}

/// Reads one fixed-size property. `None` when the object lacks it or died.
fn get<T: Copy + Default>(object: u32, selector: u32) -> Option<T> {
    let a = addr(selector);
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: `value` is a valid T-sized buffer and `size` matches it.
    let status =
        unsafe { AudioObjectGetPropertyData(object, &a, 0, std::ptr::null(), &mut size, (&raw mut value).cast()) };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

fn process_objects() -> Result<Vec<u32>> {
    let a = addr(PROCESS_LIST);
    let mut size = 0u32;
    // SAFETY: out-pointer is a valid u32.
    let s = unsafe { AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &a, 0, std::ptr::null(), &mut size) };
    if s != 0 {
        bail!("CoreAudio process list size failed ({s}); needs macOS 14 or later");
    }
    let mut ids = vec![0u32; size as usize / size_of::<u32>()];
    let mut size = (ids.len() * size_of::<u32>()) as u32;
    // SAFETY: `ids` holds `size` bytes.
    let s = unsafe {
        AudioObjectGetPropertyData(SYSTEM_OBJECT, &a, 0, std::ptr::null(), &mut size, ids.as_mut_ptr().cast())
    };
    if s != 0 {
        bail!("CoreAudio process list failed ({s})");
    }
    ids.truncate(size as usize / size_of::<u32>());
    Ok(ids)
}

fn bundle_id(object: u32) -> String {
    let a = addr(BUNDLE_ID);
    let mut s: CFStringRef = std::ptr::null();
    let mut size = size_of::<CFStringRef>() as u32;
    // SAFETY: the property returns one retained CFString, which we own.
    let status = unsafe { AudioObjectGetPropertyData(object, &a, 0, std::ptr::null(), &mut size, (&raw mut s).cast()) };
    if status != 0 || s.is_null() {
        return String::new();
    }
    // SAFETY: non-null, returned under the create rule.
    unsafe { CFString::wrap_under_create_rule(s) }.to_string()
}

fn exe_path(pid: i32) -> String {
    let mut buf = [0u8; 4096];
    // SAFETY: buf is valid for its length.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

/// Whether a process is a seam binary or the seam app: the detector must not
/// see our own mic capture, or the other seam daemon's, as a call.
fn is_seam(bundle: &str, path: &str) -> bool {
    let exe = path.rsplit('/').next().unwrap_or("").to_lowercase();
    bundle.starts_with("dev.seam") || exe == "seam" || path.contains("/Seam.app/")
}

/// Chrome and others record from helper processes; show the app instead.
/// WebKit's and Firefox's helpers have bundle ids of their own, so they are
/// aliased to the browser. (A WebKit helper serving another app's web view
/// is also read as Safari. That is an accepted approximation.)
fn parent_bundle(bundle: &str) -> &str {
    if bundle.starts_with("com.apple.WebKit.") {
        return "com.apple.Safari";
    }
    if bundle == "org.mozilla.plugincontainer" {
        return "org.mozilla.firefox";
    }
    match bundle.find(".helper") {
        Some(i) => &bundle[..i],
        None => bundle,
    }
}

/// (id, group) for one process. The id is what the voice-app list and the
/// ignore list match: the parent bundle id, or the executable name when there
/// is no bundle. The group says which processes are one app: the parent
/// bundle, or the pid for a bundle-less process, so two unrelated `python3`
/// or `ffmpeg` processes never combine into a call.
fn identify(bundle: &str, path: &str, pid: i32) -> (String, String) {
    if bundle.is_empty() {
        let exe = path.rsplit('/').next().unwrap_or("").to_owned();
        (exe, format!("pid {pid}"))
    } else {
        let id = parent_bundle(bundle).to_owned();
        (id.clone(), id)
    }
}

fn app_name(pid: i32, bundle: &str, path: &str) -> String {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;
    let by_bundle = |b: &str| {
        let ns = NSString::from_str(b);
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&ns)
            .firstObject()
            .and_then(|a| a.localizedName())
            .map(|n| n.to_string())
    };
    let own = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|a| a.localizedName())
        .map(|n| n.to_string())
        .filter(|n| !n.contains("Helper"));
    own.or_else(|| (!bundle.is_empty()).then(|| by_bundle(parent_bundle(bundle))).flatten())
        .or_else(|| (!bundle.is_empty()).then(|| parent_bundle(bundle).to_owned()))
        .or_else(|| path.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| format!("pid {pid}"))
}

pub struct MacProbe {
    me: i32,
}

impl MacProbe {
    pub fn new() -> Self {
        Self { me: std::process::id() as i32 }
    }
}

impl Probe for MacProbe {
    fn activity(&mut self) -> Result<Vec<Activity>> {
        // The polling thread has no run loop to drain the Objective-C
        // objects `NSRunningApplication` hands back every second.
        objc2::rc::autoreleasepool(|_| self.poll())
    }
}

impl MacProbe {
    fn poll(&self) -> Result<Vec<Activity>> {
        let mut out = Vec::new();
        for obj in process_objects()? {
            let recording = get::<u32>(obj, RUNNING_INPUT).unwrap_or(0) != 0;
            let playing = get::<u32>(obj, RUNNING_OUTPUT).unwrap_or(0) != 0;
            if !recording && !playing {
                continue;
            }
            let pid = get::<i32>(obj, PID).unwrap_or(-1);
            if pid == self.me {
                continue;
            }
            let bundle = bundle_id(obj);
            let path = if pid > 0 { exe_path(pid) } else { String::new() };
            if is_seam(&bundle, &path) {
                continue;
            }
            // Helper processes (Chrome's audio and renderer helpers) are
            // judged as their parent app.
            let (id, group) = identify(&bundle, &path, pid);
            out.push(Activity { name: app_name(pid, &bundle, &path), id, group, recording, playing });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seam_processes_are_recognised() {
        assert!(is_seam("dev.seam.Seam", ""));
        assert!(is_seam("", "/Applications/Seam.app/Contents/MacOS/seam"));
        assert!(is_seam("", "/Users/x/repos/seam/target/debug/seam"));
        assert!(!is_seam("us.zoom.xos", "/Applications/zoom.us.app/Contents/MacOS/zoom.us"));
        assert!(!is_seam("", "/usr/bin/seamless"));
    }

    #[test]
    fn helper_bundles_map_to_their_app() {
        assert_eq!(parent_bundle("com.google.Chrome.helper.Renderer"), "com.google.Chrome");
        assert_eq!(parent_bundle("us.zoom.xos"), "us.zoom.xos");
        assert_eq!(parent_bundle("com.apple.WebKit.WebContent"), "com.apple.Safari");
        assert_eq!(parent_bundle("com.apple.WebKit.GPU"), "com.apple.Safari");
        assert_eq!(parent_bundle("org.mozilla.plugincontainer"), "org.mozilla.firefox");
    }

    #[test]
    fn bundle_less_processes_group_by_pid_and_keep_the_exe_for_matching() {
        let (id, g1) = identify("", "/opt/homebrew/bin/ffmpeg", 10);
        assert_eq!(id, "ffmpeg");
        let (_, g2) = identify("", "/opt/homebrew/bin/ffmpeg", 11);
        assert_ne!(g1, g2, "two ffmpeg processes are two apps");
        let (id, g) = identify("com.google.Chrome.helper.Renderer", "/x/Chrome Helper", 5);
        assert_eq!((id.as_str(), g.as_str()), ("com.google.Chrome", "com.google.Chrome"));
        let (_, a) = identify("com.google.Chrome.helper", "/x", 5);
        let (_, b) = identify("com.google.Chrome.helper.Renderer", "/x", 6);
        assert_eq!(a, b, "helpers of one app share a group");
    }

    /// Prints what is recording or playing now. Run by hand:
    /// `cargo test --lib calls::mac::tests::live -- --ignored --nocapture`
    #[test]
    #[ignore = "reads the live audio system"]
    fn live() {
        let r = MacProbe::new().activity().unwrap();
        println!("activity: {r:?}");
    }
}
