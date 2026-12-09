//! Secure Event Input tracking. While an app holds it (a password field, a
//! terminal with Secure Keyboard Entry), the Mac's event tap sees no keys:
//! text meant for the peer would land in the Mac's focused field. The
//! monitor turns a probe's readings into change events; the Mac source maps
//! them onto the "away" state and the control API.
//!
//! The probe is a trait so the logic is tested with a fake one.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::time::Duration;

/// How often to look while focus is on the peer. Short: keys typed into the
/// wrong place are the harm.
pub const POLL_REMOTE: Duration = Duration::from_millis(250);
/// How often to look while focus is on this Mac. Only the edge needs it.
pub const POLL_LOCAL: Duration = Duration::from_secs(1);

/// What is known while Secure Event Input is on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Holder {
    /// The app that holds it, when the system names one.
    pub app: Option<String>,
}

/// Reads whether Secure Event Input is on.
pub trait Probe {
    /// `Some` while it is on, `None` while it is off.
    fn read(&mut self) -> Option<Holder>;
}

/// Remembers the last reading and reports changes.
pub struct Monitor<P> {
    probe: P,
    last: Option<Holder>,
}

impl<P: Probe> Monitor<P> {
    pub fn new(probe: P) -> Self {
        Self { probe, last: None }
    }

    /// The last reading.
    pub fn current(&self) -> Option<&Holder> {
        self.last.as_ref()
    }

    /// Reads the probe. Returns the new state when it differs from the last
    /// one: it turned on, turned off, or the holding app changed.
    pub fn poll(&mut self) -> Option<Option<Holder>> {
        let now = self.probe.read();
        if now == self.last {
            return None;
        }
        self.last = now.clone();
        Some(now)
    }
}

/// The text for a menu or a log line. `None` while secure input is off.
pub fn notice(holder: Option<&Holder>) -> Option<String> {
    let h = holder?;
    Some(match h.app.as_deref() {
        Some(app) => format!("{app} is using secure input"),
        None => "An app is using secure input".to_string(),
    })
}

/// The real probe: `IsSecureEventInputEnabled`, with the holder's name from
/// the session dictionary's `kCGSSessionSecureInputPID`.
#[cfg(target_os = "macos")]
pub struct SystemProbe;

#[cfg(target_os = "macos")]
impl Probe for SystemProbe {
    fn read(&mut self) -> Option<Holder> {
        use crate::macos::{lifecycle, secure_input_enabled};
        if !secure_input_enabled() {
            return None;
        }
        let app = lifecycle::secure_input_pid().and_then(|pid| {
            let app = objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
            let name = app.localizedName()?.to_string();
            // The name is shown in a menu and a log line; strip what could forge one.
            (!name.trim().is_empty()).then(|| crate::pair::clean_name(&name))
        });
        Some(Holder { app })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Fake(VecDeque<Option<Holder>>);
    impl Probe for Fake {
        fn read(&mut self) -> Option<Holder> {
            self.0.pop_front().unwrap_or(None)
        }
    }

    fn holder(app: &str) -> Option<Holder> {
        Some(Holder { app: Some(app.into()) })
    }

    #[test]
    fn reports_only_changes() {
        let mut m = Monitor::new(Fake(
            [None, None, holder("Terminal"), holder("Terminal"), holder("1Password"), None, None].into(),
        ));
        assert_eq!(m.poll(), None, "off at the start is not a change");
        assert_eq!(m.poll(), None);
        assert_eq!(m.poll(), Some(holder("Terminal")));
        assert_eq!(m.poll(), None, "same holder again");
        assert_eq!(m.poll(), Some(holder("1Password")), "a new holder is a change");
        assert_eq!(m.poll(), Some(None), "turned off");
        assert_eq!(m.poll(), None);
    }

    #[test]
    fn an_unnamed_holder_still_counts() {
        let mut m = Monitor::new(Fake([Some(Holder::default())].into()));
        assert_eq!(m.poll(), Some(Some(Holder::default())));
    }

    #[test]
    fn notice_names_the_app_when_known() {
        assert_eq!(notice(None), None);
        assert_eq!(notice(holder("Terminal").as_ref()).unwrap(), "Terminal is using secure input");
        assert_eq!(notice(Some(&Holder::default())).unwrap(), "An app is using secure input");
    }
}
