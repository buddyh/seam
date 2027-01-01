//! Quartz replay. All state belongs to one accepted focus epoch.
use crate::keymap::MAC_TO_EVDEV;
use crate::layout::{Monitor, MonitorLayout};
use crate::proto::Msg;
use core_graphics::display::CGPoint;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType as Kind, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::macos::INJECTED;

/// Quartz can place displays above and left of (0,0). Wire coordinates
/// are relative to the upper left corner of the desktop bounding box.
pub fn desktop(mut displays: Vec<Monitor>) -> (MonitorLayout, (f64, f64)) {
    let x = displays.iter().map(|m| m.x).fold(0., f64::min);
    let y = displays.iter().map(|m| m.y).fold(0., f64::min);
    let (mut width, mut height) = (1, 1);
    for m in &mut displays {
        m.x -= x;
        m.y -= y;
        width = width.max((m.x + m.width).ceil() as u32);
        height = height.max((m.y + m.height).ceil() as u32);
    }
    (MonitorLayout { width, height, monitors: displays }, (x, y))
}

/// Keep movement out of gaps in an irregular display arrangement.
pub fn nearest(layout: &MonitorLayout, x: f64, y: f64) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    layout
        .monitors
        .iter()
        .map(|m| (x.clamp(m.x, m.x + m.width - 1.), y.clamp(m.y, m.y + m.height - 1.)))
        .min_by(|a, b| (a.0 - x).hypot(a.1 - y).total_cmp(&(b.0 - x).hypot(b.1 - y)))
}

fn modifier(code: u16) -> u64 {
    match code {
        42 => 0x20002,
        54 => 0x20004,
        29 => 0x40001,
        97 => 0x42000,
        56 => 0x80020,
        100 => 0x80040,
        125 => 0x100008,
        126 => 0x100010,
        464 => 0x800000,
        _ => 0,
    }
}

pub struct Replay {
    layout: MonitorLayout,
    origin: (f64, f64),
    point: CGPoint,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    click: Option<(u16, CGPoint, Instant, i64)>,
    post: fn(&CGEvent),
}

impl Replay {
    pub fn new(displays: Vec<Monitor>) -> Self {
        let (layout, origin) = desktop(displays);
        Self {
            layout,
            origin,
            point: CGPoint::new(0., 0.),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            click: None,
            post: |e| e.post(CGEventTapLocation::HID),
        }
    }

    #[cfg(test)]
    pub fn simulated(post: fn(&CGEvent)) -> Self {
        let mut replay = Self::new(MonitorLayout::single("panel", 200, 100).monitors);
        replay.post = post;
        replay
    }

    fn emit(&self, event: CGEvent) {
        let flags = self.keys.iter().fold(0, |bits, &k| bits | modifier(k));
        event.set_flags(CGEventFlags::from_bits_retain(flags));
        event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED);
        (self.post)(&event);
    }

    fn key(&mut self, code: u16, down: bool, repeat: bool) -> Result<(), ()> {
        let Some(&(kvk, _)) = MAC_TO_EVDEV.iter().find(|(_, ev)| *ev == code) else { return Ok(()) };
        if repeat && !self.keys.contains(&code) || !repeat && self.keys.contains(&code) == down {
            return Ok(());
        }
        let event = CGEvent::new_keyboard_event(source()?, kvk, down)?;
        if down {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
        if modifier(code) != 0 {
            event.set_type(Kind::FlagsChanged);
        }
        if repeat {
            event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
        }
        self.emit(event);
        Ok(())
    }

    fn mouse(&mut self, button: u16, down: Option<bool>) -> Result<(), ()> {
        use Kind::*;
        let (btn, press, release, drag) = match button {
            0 => (CGMouseButton::Left, LeftMouseDown, LeftMouseUp, LeftMouseDragged),
            1 => (CGMouseButton::Right, RightMouseDown, RightMouseUp, RightMouseDragged),
            _ => (CGMouseButton::Center, OtherMouseDown, OtherMouseUp, OtherMouseDragged),
        };
        let ty = match down {
            Some(true) => press,
            Some(false) => release,
            None if self.buttons.is_empty() => MouseMoved,
            None => drag,
        };
        let event = CGEvent::new_mouse_event(source()?, ty, self.point, btn)?;
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button.into());
        if let Some(pressed) = down {
            if pressed {
                let count = self
                    .click
                    .filter(|(b, p, t, _)| {
                        *b == button
                            && t.elapsed() < Duration::from_millis(500)
                            && (p.x - self.point.x).hypot(p.y - self.point.y) < 4.
                    })
                    .map_or(1, |c| c.3 + 1);
                self.click = Some((button, self.point, Instant::now(), count));
                self.buttons.insert(button);
            } else {
                self.buttons.remove(&button);
            }
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, self.click.map_or(1, |c| c.3));
        }
        self.emit(event);
        Ok(())
    }

    pub fn motion(&mut self, x: f64, y: f64) -> Result<(), ()> {
        let (x, y) = nearest(&self.layout, x, y).ok_or(())?;
        self.point = CGPoint::new(x + self.origin.0, y + self.origin.1);
        self.mouse(self.buttons.first().copied().unwrap_or(0), None)
    }

    pub fn apply(&mut self, msg: Msg) -> Result<(), ()> {
        match msg {
            Msg::Key { code, down } => self.key(code, down, false)?,
            Msg::MacRepeat { code } => self.key(code, true, true)?,
            Msg::Button { code: code @ 0x110..=0x117, down, x, y } => {
                let button = code - 0x110;
                if self.buttons.contains(&button) != down {
                    self.motion(x, y)?;
                    self.mouse(button, Some(down))?;
                }
            }
            Msg::Scroll { dx, dy, discrete_x, discrete_y } if dx.is_finite() && dy.is_finite() => {
                let (units, x, y) = if discrete_x != 0 || discrete_y != 0 {
                    (ScrollEventUnit::LINE, discrete_x, discrete_y)
                } else {
                    (ScrollEventUnit::PIXEL, dx.round() as i32, dy.round() as i32)
                };
                let event = CGEvent::new_scroll_event(
                    source()?,
                    units,
                    2,
                    -y.clamp(-10000, 10000),
                    -x.clamp(-10000, 10000),
                    0,
                )?;
                event.set_location(self.point);
                self.emit(event);
            }
            Msg::ReleaseAll => self.release(),
            _ => {}
        }
        Ok(())
    }

    fn release(&mut self) {
        for b in self.buttons.clone() {
            let _ = self.mouse(b, Some(false));
        }
        let mut keys: Vec<_> = self.keys.iter().copied().collect();
        keys.sort_by_key(|&k| modifier(k) != 0);
        for k in keys {
            let _ = self.key(k, false, false);
        }
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.release();
    }
}

fn source() -> Result<CGEventSource, ()> {
    CGEventSource::new(CGEventSourceStateID::Private)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_tags_events_and_releases_drag_and_modifiers_on_drop() {
        use std::cell::RefCell;
        thread_local! { static LOG: RefCell<Vec<(Kind,u64)>> = const { RefCell::new(Vec::new()) }; }
        let mut r = Replay::new(MonitorLayout::single("panel", 200, 100).monitors);
        r.post = |e| {
            assert_eq!(e.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA), INJECTED);
            LOG.with(|log| log.borrow_mut().push((e.get_type(), e.get_flags().bits())));
        };
        r.apply(Msg::Key { code: 125, down: true }).unwrap();
        r.apply(Msg::Key { code: 30, down: true }).unwrap();
        r.apply(Msg::Button { code: 0x110, down: true, x: 20., y: 30. }).unwrap();
        r.motion(60., 70.).unwrap();
        drop(r);
        LOG.with(|log| {
            let log = log.borrow();
            assert!(matches!(log[1].0, Kind::KeyDown));
            assert_ne!(log[1].1 & 0x100000, 0);
            assert!(matches!(log[4].0, Kind::LeftMouseDragged));
            assert!(matches!(log[5].0, Kind::LeftMouseUp));
            assert!(matches!(log[6].0, Kind::KeyUp));
            assert!(matches!(log[7], (Kind::FlagsChanged, 0)));
        });
    }

    #[test]
    fn normalizes_displays_and_skips_gaps() {
        let mut ds = MonitorLayout::single("main", 100, 200).monitors;
        let mut left = ds[0].clone();
        left.x = -100.;
        left.y = -100.;
        ds.push(left);
        let (layout, origin) = desktop(ds);
        assert_eq!(origin, (-100., -100.));
        assert_eq!((layout.width, layout.height), (200, 300));
        assert_eq!(nearest(&layout, 90., 280.), Some((100., 280.)));
        assert_eq!(nearest(&layout, f64::NAN, 10.), None);
    }
}
