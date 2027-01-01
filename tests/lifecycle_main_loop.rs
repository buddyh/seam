//! Distributed notifications (screen lock, screensaver) reach only the main
//! thread's run loop. This test has no libtest harness, so `main` really is
//! the main thread, and it uses `with_main_loop` exactly like `seam run`.
//!
//! Test names stand in for com.apple.screenIsLocked, which other apps also
//! hear; posting the real one could trip their lock handling.
#![allow(dead_code, unused_imports)]

#[cfg(target_os = "macos")]
#[path = "../src/config.rs"]
mod config;
#[cfg(all(target_os = "macos", test))]
#[path = "../src/fuzz.rs"]
mod fuzz;
#[cfg(target_os = "macos")]
#[path = "../src/inject.rs"]
mod inject;
#[cfg(target_os = "macos")]
#[path = "../src/keymap.rs"]
mod keymap;
#[cfg(target_os = "macos")]
#[path = "../src/layout.rs"]
mod layout;
#[cfg(target_os = "macos")]
#[path = "../src/macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
#[path = "../src/proto.rs"]
mod proto;

#[cfg(target_os = "macos")]
use macos::lifecycle::{Away, Center, Entry, Reason, watch};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSDistributedNotificationCenter, NSString};
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
static ENTRIES: &[Entry] = &[
    Entry { center: Center::Distributed, name: "net.seam.test.lifecycle.locked", reason: Reason::Locked, on: true },
    Entry { center: Center::Distributed, name: "net.seam.test.lifecycle.unlocked", reason: Reason::Locked, on: false },
];

#[cfg(target_os = "macos")]
fn wait_for(f: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(target_os = "macos")]
fn main() {
    let away = Away::new();
    macos::with_main_loop(move || {
        watch(ENTRIES, away.clone())?;
        let center = NSDistributedNotificationCenter::defaultCenter();
        let post = |name: &str| {
            let n = NSString::from_str(name);
            unsafe { center.postNotificationName_object_userInfo_deliverImmediately(&n, None, None, true) };
        };
        post("net.seam.test.lifecycle.locked");
        assert!(wait_for(|| away.is_away()), "distributed notification never arrived");
        post("net.seam.test.lifecycle.unlocked");
        assert!(wait_for(|| !away.is_away()), "unlock never arrived");
        println!("lifecycle_main_loop: distributed notifications delivered via the main run loop: ok");
        Ok(())
    })
    .unwrap();
}

#[cfg(not(target_os = "macos"))]
fn main() {}
