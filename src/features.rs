//! Per-connection channels beside input: clipboard, speakers, mic. Each runs
//! as tasks tied to one connection and stops when it ends.

use std::sync::Arc;
use tokio::sync::watch;

use crate::audio::AudioEnv;
use crate::clipboard::Clips;

use crate::config::Features;
use crate::link::{Router, Tasks};

/// Daemon-wide state the channels read. It outlives any one connection.
#[derive(Clone)]
pub struct Env {
    /// Which channels are on. A channel must follow changes while it runs.
    pub features: watch::Receiver<Features>,
    /// True while the keyboard and mouse drive the receiving (Linux) machine.
    /// Both ends use this same meaning.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub remote_active: watch::Receiver<bool>,
    /// The clipboard history the clipboard channel records into.
    pub clips: Arc<Clips>,
    /// How the audio channels switch (`[audio]`), and where they report.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub audio: AudioEnv,
    /// Call state on this machine and on the peer.
    pub calls: crate::calls::Calls,
}

impl Env {
    /// Fixed state for tools and tests that change nothing at runtime.
    #[cfg(test)]
    pub fn fixed(features: Features, remote_active: bool) -> Self {
        Self {
            features: watch::channel(features).1,
            remote_active: watch::channel(remote_active).1,
            clips: Clips::new(crate::clipboard::history::DEFAULT_LIMIT, "this"),
            audio: AudioEnv::fixed(Default::default()),
            calls: crate::calls::Calls::new(),
        }
    }
}

/// What a channel gets for one connection.
#[derive(Clone)]
pub struct Ctx {
    pub conn: quinn::Connection,
    /// The peer's name from its Hello.
    pub peer: String,
    pub env: Env,
}

/// Registers every channel on `router` and spawns its tasks. Call this before
/// `Router::start`, so an early stream never finds its channel missing.
/// Channels register even while disabled and watch `env.features`, so a
/// toggle (from the control API) takes effect without reconnecting.
pub fn start(ctx: &Ctx, router: &mut Router) -> Tasks {
    let mut tasks = clipboard(ctx, router);
    audio(ctx, router, &mut tasks);
    tasks
}

pub fn clipboard(ctx: &Ctx, router: &mut Router) -> Tasks {
    let mut tasks = Tasks::default();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let streams = router.streams(crate::proto::stream::CLIPBOARD);
        let (conn, features) = (ctx.conn.clone(), ctx.env.features.clone());
        let rec = crate::clipboard::Recorder { clips: ctx.env.clips.clone(), peer: ctx.peer.clone() };
        tasks.push(tokio::spawn(crate::clipboard::run_platform(conn, features, streams, rec)));
    }
    tasks
}

pub fn audio(ctx: &Ctx, router: &mut Router, tasks: &mut Tasks) {
    crate::calls::start(ctx, router, tasks);
    crate::mic::start(ctx, router, tasks);
    crate::speakers::start(ctx, router, tasks);
}
