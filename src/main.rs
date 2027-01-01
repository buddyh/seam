mod audio;
mod calls;
mod clipboard;
mod config;
mod control;
mod features;
#[cfg(test)]
mod fuzz;
#[cfg(target_os = "macos")]
mod inject;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod keymap;
mod layout;
mod link;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(test)]
mod loopback;
#[cfg(target_os = "macos")]
mod macos;
mod mic;
mod net;
mod pair;
mod paircli;
mod proto;
mod secure_input;
#[cfg(target_os = "linux")]
mod shutdown;
#[cfg(target_os = "linux")]
mod sink;
mod source;
mod speakers;
mod state;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::net::SocketAddr;

use config::{Config, Edge, Peer};
use net::Identity;

#[derive(Parser)]
#[command(name = "seam", version, about = "Share keyboard, mouse, clipboard, and audio across Mac and Linux machines")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create this machine's identity and config, then print its fingerprint.
    Init {
        #[arg(long)]
        name: Option<String>,
    },
    /// Print this machine's fingerprint.
    Fingerprint,
    /// Add or replace a paired peer.
    PeerAdd {
        #[arg(long)]
        name: String,
        #[arg(long)]
        fingerprint: String,
        /// Address to dial (set this on the machine whose keyboard you use).
        #[arg(long)]
        addr: Option<SocketAddr>,
        /// Which side of this machine's screens the peer is on.
        #[arg(long, value_parser = parse_edge)]
        edge: Option<Edge>,
    },
    /// Run the daemon. A Mac shares its keyboard and mouse; Linux receives.
    Run {
        /// Connect and run the other channels, but capture or replay no input.
        #[arg(long)]
        no_input: bool,
        /// Shut down like SIGTERM when the parent process exits. For a
        /// supervisor (the Mac app) that may be killed without a chance to
        /// stop its child.
        #[arg(long)]
        exit_with_parent: bool,
    },
    /// Connect to the peer and move its pointer in a circle for 2 seconds.
    SendTest {
        /// Debug: hold these Linux evdev key codes down on the peer instead of
        /// drawing the circle, until the time runs out, the peer takes focus
        /// back, or this process is killed. Example: 42,194 (Shift, F24).
        #[arg(long, value_delimiter = ',')]
        hold: Vec<u16>,
        /// How long `--hold` waits, in seconds.
        #[arg(long, default_value_t = 30)]
        hold_secs: u64,
    },
    /// Escape hatch. On the Linux receiver: release every held key and button
    /// and hand focus back to the source (bind it in Hyprland). On the Mac:
    /// re-attach the mouse to the cursor.
    Release,
    /// Check permissions and config.
    Doctor,
    /// Ask the running daemon for its status over the control socket.
    Status {
        /// Print the raw JSON instead of a summary.
        #[arg(long)]
        json: bool,
    },
    /// Pair with another machine: dial it (`seam pair <addr>`) or open a
    /// pairing window and wait to be dialled (`seam pair --accept`). Both
    /// screens show a code; confirm it on both. Needs a running daemon.
    Pair {
        /// The other machine, `host` or `host:port` (its seam port, default 7461).
        addr: Option<String>,
        /// Wait for the other machine to dial this one.
        #[arg(long, conflicts_with_all = ["addr", "cancel"], required_unless_present_any = ["addr", "cancel"])]
        accept: bool,
        /// Close a pairing window that is still open (for example one left by
        /// a client that vanished) and exit.
        #[arg(long, conflicts_with_all = ["addr", "accept", "name"])]
        cancel: bool,
        /// What to call the other machine here (default: the name it gives).
        #[arg(long)]
        name: Option<String>,
        /// Which side of this machine's screens the other machine is on.
        #[arg(long, value_parser = parse_edge, default_value = "right")]
        edge: Edge,
    },
    /// Send one JSON request to the control socket and print the reply
    /// (a `subscribe` keeps printing events).
    Ctl { request: String },
    /// The running daemon's clipboard history: recent items from this
    /// machine and its peer.
    Clip {
        #[command(subcommand)]
        cmd: ClipCommand,
    },
}

#[derive(Subcommand)]
enum ClipCommand {
    /// List recent items, newest first.
    List {
        /// Print the raw JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Print a text item, or save an item to a file with --out.
    Get {
        id: u64,
        /// Write the item here (required for an image).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Put an item back on this machine's clipboard. It syncs to the peer
    /// like any copy.
    Copy { id: u64 },
    /// Forget every item.
    Clear,
}

fn parse_edge(s: &str) -> Result<Edge, String> {
    match s {
        "right" => Ok(Edge::Right),
        "left" => Ok(Edge::Left),
        "top" => Ok(Edge::Top),
        "bottom" => Ok(Edge::Bottom),
        _ => Err("edge must be right, left, top, or bottom".into()),
    }
}

fn main() -> Result<()> {
    // Read before any slow startup work, so a supervisor that dies early is
    // still noticed.
    let parent = unsafe { libc::getppid() };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,quinn=warn,rustls=warn".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Command::Init { name } => {
            let id = Identity::load_or_create()?;
            if !config::path()?.exists() {
                Config {
                    name: name.unwrap_or_else(net::hostname),
                    listen: SocketAddr::from(([0, 0, 0, 0], config::DEFAULT_PORT)),
                    features: Default::default(),
                    clipboard: Default::default(),
                    audio: Default::default(),
                    peers: vec![],
                    seams: vec![],
                }
                .save()?;
            }
            println!("{}", id.fingerprint());
            Ok(())
        }
        Command::Fingerprint => {
            println!("{}", Identity::load_or_create()?.fingerprint());
            Ok(())
        }
        Command::PeerAdd { name, fingerprint, addr, edge } => {
            let mut cfg = Config::load()?;
            cfg.peers.retain(|p| p.name != name);
            cfg.peers.push(Peer {
                allow_control: false,
                name,
                fingerprint: fingerprint.to_ascii_lowercase(),
                addr,
                edge,
            });
            cfg.validate()?;
            cfg.save()
        }
        Command::Run { no_input, exit_with_parent } => {
            let cfg = Config::load()?;
            let id = Identity::load_or_create()?;
            let daemon = state::Daemon::new(ROLE, cfg.clone(), id.fingerprint(), !no_input, config::path()?);
            daemon.set_identity(id.clone());
            let work = move || {
                runtime()?.block_on(async {
                    if exit_with_parent {
                        watch_parent(parent);
                    }
                    run(cfg, id, daemon).await
                })
            };
            // The Mac's lock and screensaver notifications need the main thread's run loop.
            #[cfg(target_os = "macos")]
            return macos::with_main_loop(work);
            #[cfg(not(target_os = "macos"))]
            work()
        }
        Command::SendTest { hold, hold_secs } => {
            let cfg = Config::load()?;
            let id = Identity::load_or_create()?;
            runtime()?.block_on(source::send_test(cfg, id, hold, hold_secs))
        }
        Command::Release => release(),
        Command::Doctor => doctor(),
        Command::Status { json } => control::status(json),
        Command::Ctl { request } => control::ctl(&request),
        Command::Clip { cmd } => match cmd {
            ClipCommand::List { json } => control::clip_list(json),
            ClipCommand::Get { id, out } => control::clip_get(id, out.as_deref()),
            ClipCommand::Copy { id } => control::clip_copy(id),
            ClipCommand::Clear => control::clip_clear(),
        },
        Command::Pair { cancel: true, .. } => paircli::cancel(),
        Command::Pair { addr, name, edge, .. } => paircli::run(addr, name, edge),
    }
}

#[cfg(target_os = "linux")]
fn release() -> Result<()> {
    sink::request_release()?;
    println!("release sent");
    Ok(())
}

#[cfg(target_os = "macos")]
fn release() -> Result<()> {
    macos::restore_local_input();
    println!(
        "mouse re-attached to the cursor. This only helps after seam was killed or crashed; to return focus from a running seam use Control+Option+Escape"
    );
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn release() -> Result<()> {
    anyhow::bail!("this platform is not supported yet")
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    let mut b = tokio::runtime::Builder::new_multi_thread();
    b.enable_all();
    #[cfg(target_os = "macos")]
    b.on_thread_start(speakers::boost_current_thread);
    Ok(b.build()?)
}

#[cfg(target_os = "macos")]
const ROLE: state::Role = state::Role::Source;
#[cfg(not(target_os = "macos"))]
const ROLE: state::Role = state::Role::Sink;

/// Sends this process SIGTERM once its parent (`parent`, read at the top of
/// `main`) is gone, so the normal shutdown path runs. Polls once a second.
fn watch_parent(parent: libc::pid_t) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tick.tick().await;
            if unsafe { libc::getppid() } != parent {
                tracing::info!(parent, "parent process exited; shutting down");
                unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
                return;
            }
        }
    });
}

/// On SIGTERM, SIGINT or SIGHUP (its terminal closed) the Mac source gives
/// the pointer back and exits. macOS shows a hidden cursor again by itself
/// when the process ends, but a detached mouse stays detached.
#[cfg(target_os = "macos")]
async fn shutdown_signal() -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {}, _ = hup.recv() => {} }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn run(cfg: Config, id: Identity, daemon: std::sync::Arc<state::Daemon>) -> Result<()> {
    control::spawn(daemon.clone());
    daemon.start_calls();
    // Dropping the session releases injected keys before the runtime exits.
    let input = daemon.input;
    let result = tokio::select! {
        r = shutdown_signal() => r,
        r = source::run(cfg, id, daemon) => r,
    };
    if input {
        macos::restore_local_input();
    }
    result
}

#[cfg(target_os = "linux")]
async fn run(cfg: Config, id: Identity, daemon: std::sync::Arc<state::Daemon>) -> Result<()> {
    speakers::recover_stale();
    control::spawn(daemon.clone());
    daemon.start_calls();
    sink::run(cfg, id, daemon).await
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
async fn run(_: Config, _: Identity, _: std::sync::Arc<state::Daemon>) -> Result<()> {
    anyhow::bail!("this platform is not supported yet")
}

fn doctor() -> Result<()> {
    let id = Identity::load_or_create()?;
    println!("fingerprint: {}", id.fingerprint());
    match Config::load() {
        Ok(cfg) => {
            println!("config: {} ({} peers, {} seams)", config::path()?.display(), cfg.peers.len(), cfg.seams.len());
            for p in &cfg.peers {
                println!("  peer {} addr={:?} edge={:?}", p.name, p.addr, p.edge);
            }
            for s in &cfg.seams {
                println!(
                    "  seam {} {} {:.0}%..{:.0}% -> {} ({} {} {:.0}%..{:.0}%)",
                    s.monitor,
                    s.edge,
                    s.start * 100.0,
                    s.end * 100.0,
                    s.peer,
                    s.peer_monitor.as_deref().unwrap_or("all"),
                    s.effective_peer_edge(),
                    s.peer_start * 100.0,
                    s.peer_end * 100.0,
                );
            }
        }
        Err(e) => println!("config: {e:#}"),
    }
    #[cfg(target_os = "macos")]
    {
        println!("accessibility: {}", if macos::accessibility_granted() { "granted" } else { "MISSING" });
        let mons = macos::monitors();
        println!("displays: {}", mons.len());
        for m in mons {
            println!(
                "  {} ({}) {}x{} at ({},{}) scale={:.2}{}",
                m.id,
                m.name,
                m.width as i64,
                m.height as i64,
                m.x as i64,
                m.y as i64,
                m.scale,
                if m.primary { " [main]" } else { "" }
            );
        }
    }
    #[cfg(target_os = "linux")]
    match linux::screen_layout() {
        Ok(layout) => {
            println!("screen layout: {}x{} ({} monitors)", layout.width, layout.height, layout.monitors.len());
            for m in layout.monitors {
                println!(
                    "  {} ({}) {}x{} at ({},{}) scale={:.2}{}",
                    m.id,
                    m.name,
                    m.width as i64,
                    m.height as i64,
                    m.x as i64,
                    m.y as i64,
                    m.scale,
                    if m.primary { " [primary]" } else { "" }
                );
            }
        }
        Err(e) => println!("screen layout: {e:#}"),
    }
    Ok(())
}
