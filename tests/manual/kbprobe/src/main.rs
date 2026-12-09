//! Test probe: takes exclusive keyboard focus with a 1x1 overlay layer surface
//! and prints every wl_keyboard event with a timestamp, for N seconds.
use std::io::Write;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

struct St { t0: Instant, configured: bool, kb: Option<wl_keyboard::WlKeyboard> }
macro_rules! out { ($s:expr, $($a:tt)*) => { { println!("{:8.3}s {}", $s.t0.elapsed().as_secs_f64(), format!($($a)*)); let _ = std::io::stdout().flush(); } } }

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for St {
    fn event(s: &mut Self, ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, e: zwlr_layer_surface_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = e { ls.ack_configure(serial); s.configured = true; }
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for St {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e
            && c.contains(wl_seat::Capability::Keyboard) && s.kb.is_none() { s.kb = Some(seat.get_keyboard(qh, ())); }
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for St {
    fn event(s: &mut Self, _: &wl_keyboard::WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_keyboard::Event::*;
        match e {
            Enter { .. } => out!(s, "kb Enter (focus gained)"),
            Leave { .. } => out!(s, "kb Leave"),
            Key { key, state, .. } => out!(s, "kb Key code={key} state={state:?}"),
            Modifiers { mods_depressed, mods_latched, mods_locked, .. } => out!(s, "kb Modifiers depressed={mods_depressed:#x} latched={mods_latched:#x} locked={mods_locked:#x}"),
            _ => {}
        }
    }
}
delegate_noop!(St: wl_compositor::WlCompositor);
delegate_noop!(St: ignore wl_surface::WlSurface);
delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: wl_shm_pool::WlShmPool);
delegate_noop!(St: ignore wl_buffer::WlBuffer);
delegate_noop!(St: zwlr_layer_shell_v1::ZwlrLayerShellV1);

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    let conn = Connection::connect_to_env().unwrap();
    let (g, mut q) = registry_queue_init::<St>(&conn).unwrap();
    let qh = q.handle();
    let comp: wl_compositor::WlCompositor = g.bind(&qh, 1..=4, ()).unwrap();
    let shm: wl_shm::WlShm = g.bind(&qh, 1..=1, ()).unwrap();
    let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = g.bind(&qh, 1..=4, ()).unwrap();
    let seat: wl_seat::WlSeat = g.bind(&qh, 1..=7, ()).unwrap();
    let _ = &seat;
    let surf = comp.create_surface(&qh, ());
    let ls = shell.get_layer_surface(&surf, None, zwlr_layer_shell_v1::Layer::Overlay, "kbprobe".into(), &qh, ());
    ls.set_size(1, 1);
    ls.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
    surf.commit();
    let mut st = St { t0: Instant::now(), configured: false, kb: None };
    while !st.configured { q.blocking_dispatch(&mut st).unwrap(); }
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let path = format!("{dir}/kbprobe-{}", std::process::id());
    let mut f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
    f.write_all(&[0u8; 4]).unwrap();
    std::fs::remove_file(&path).unwrap();
    let pool = shm.create_pool(f.as_fd(), 4, &qh, ());
    let buf = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());
    surf.attach(Some(&buf), 0, 0);
    surf.commit();
    out!(st, "probe mapped; listening for {secs}s");
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        q.flush().ok();
        if let Some(guard) = q.prepare_read() {
            std::thread::sleep(Duration::from_millis(5));
            let _ = guard.read();
        }
        q.dispatch_pending(&mut st).unwrap();
    }
    out!(st, "probe done");
}
