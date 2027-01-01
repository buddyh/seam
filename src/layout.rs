//! Monitor geometry and granular seam routing.
//!
//! Each machine exposes its online displays as `Monitor` rectangles in logical
//! coordinates (top-left origin). A `SeamRule` maps a normalized segment
//! `[start, end]` along one edge of a local monitor to a normalized segment
//! `[peer_start, peer_end]` along an edge of a peer's monitor (or whole screen
//! layout). When no explicit `[[seams]]` exist for a peer, the peer's legacy
//! `edge` field provides a full-edge fallback on outer edges facing that side.

// Source-side edge crossing helpers are only called on macOS (and in unit tests
// on every platform).
#![cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{Edge, Peer};

/// Maximum monitors accepted in one layout snapshot from a peer.
pub const MAX_MONITORS: usize = 32;
/// Maximum configured seam rules.
pub const MAX_SEAMS: usize = 64;
/// Maximum framed byte length for a `stream::MONITORS` payload.
pub const MAX_LAYOUT_FRAME: usize = 16 * 1024;
/// Minimum normalized width of a seam segment (2% of an edge).
pub const MIN_SPAN: f64 = 0.02;
/// Floating-point tolerance when comparing touching vs overlapping segments.
const SPAN_EPS: f64 = 1e-6;
/// Margin (in logical points) inside a local monitor edge where the pointer is
/// placed when returning from a peer, so it does not re-cross immediately.
pub const RETURN_INSET: f64 = 2.0;
/// Margin (in logical points) inside a destination monitor edge on entry, so
/// diagonal or non-opposite crossings do not immediately bounce back.
pub const ENTRY_INSET: f64 = 2.0;
/// Logical-point threshold from an edge that counts as pressing against it.
const EDGE_SLOP_MIN: f64 = 0.5;
const EDGE_SLOP_MAX: f64 = 1.0;

fn default_scale() -> f64 {
    1.0
}

fn default_zero() -> f64 {
    0.0
}

fn default_one() -> f64 {
    1.0
}

/// One online display in logical coordinates (top-left origin).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    /// Stable display identifier (e.g. `cg:1111:2222:aaaa0001` on macOS,
    /// `HDMI-A-1` on Hyprland).
    pub id: String,
    /// Human-readable label (e.g. `Ultrawide 40"`, `Portable 15"`).
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub primary: bool,
}

impl Monitor {
    /// True when `(x, y)` lies inside this monitor's half-open rectangle.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    /// True when `(x, y)` lies on or inside this monitor's closed rectangle.
    pub fn contains_inclusive(&self, x: f64, y: f64) -> bool {
        x >= self.x && x <= self.x + self.width && y >= self.y && y <= self.y + self.height
    }

    /// Fraction in `[0.0, 1.0]` of `(x, y)` along `edge`
    /// (left-to-right for `Top`/`Bottom`, top-to-bottom for `Left`/`Right`).
    pub fn edge_fraction(&self, edge: Edge, x: f64, y: f64) -> f64 {
        match edge {
            Edge::Top | Edge::Bottom => ((x - self.x) / self.width.max(1.0)).clamp(0.0, 1.0),
            Edge::Left | Edge::Right => ((y - self.y) / self.height.max(1.0)).clamp(0.0, 1.0),
        }
    }

    /// Point on `edge` at normalized `frac`, moved inward by `inset` points.
    pub fn point_on_edge(&self, edge: Edge, frac: f64, inset: f64) -> (f64, f64) {
        let f = frac.clamp(0.0, 1.0);
        let max_x = (self.width - 1.0).max(0.0);
        let max_y = (self.height - 1.0).max(0.0);
        let inset_x = inset.max(0.0).min(max_x);
        let inset_y = inset.max(0.0).min(max_y);
        match edge {
            Edge::Top => (self.x + f * max_x, self.y + inset_y),
            Edge::Bottom => (self.x + f * max_x, (self.y + max_y - inset_y).max(self.y)),
            Edge::Left => (self.x + inset_x, self.y + f * max_y),
            Edge::Right => ((self.x + max_x - inset_x).max(self.x), self.y + f * max_y),
        }
    }
}

/// Complete monitor layout of one machine, normalized to `(0, 0)..(width, height)`
/// when sent by the Linux sink so coordinates match `Motion { x, y }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorLayout {
    pub width: u32,
    pub height: u32,
    pub monitors: Vec<Monitor>,
}

impl MonitorLayout {
    /// Synthesizes a single-monitor layout from a legacy `Msg::Screen`.
    pub fn single(name: &str, width: u32, height: u32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            monitors: vec![Monitor {
                id: "default".into(),
                name: clean_label(name),
                x: 0.0,
                y: 0.0,
                width: f64::from(w),
                height: f64::from(h),
                scale: 1.0,
                primary: true,
            }],
        }
    }

    /// Whole-layout bounding box as a virtual `Monitor`.
    pub fn bounds_monitor(&self) -> Monitor {
        Monitor {
            id: "layout".into(),
            name: "All displays".into(),
            x: 0.0,
            y: 0.0,
            width: f64::from(self.width.max(1)),
            height: f64::from(self.height.max(1)),
            scale: 1.0,
            primary: true,
        }
    }

    /// Validates and sanitizes a peer-supplied layout before trusting it.
    pub fn sanitize(self) -> Result<Self> {
        if self.monitors.is_empty() || self.monitors.len() > MAX_MONITORS {
            bail!("monitor count {} out of range (1..={MAX_MONITORS})", self.monitors.len());
        }
        if !(1..=65535).contains(&self.width) || !(1..=65535).contains(&self.height) {
            bail!("layout extent {}x{} out of range", self.width, self.height);
        }
        let mut out = Vec::with_capacity(self.monitors.len());
        for m in self.monitors {
            if !m.x.is_finite()
                || !m.y.is_finite()
                || !m.width.is_finite()
                || !m.height.is_finite()
                || !m.scale.is_finite()
            {
                bail!("non-finite monitor geometry");
            }
            if !(-65535.0..=65535.0).contains(&m.x)
                || !(-65535.0..=65535.0).contains(&m.y)
                || !(1.0..=65535.0).contains(&m.width)
                || !(1.0..=65535.0).contains(&m.height)
                || !(0.1..=16.0).contains(&m.scale)
            {
                bail!("implausible monitor geometry: {}x{} at ({}, {})", m.width, m.height, m.x, m.y);
            }
            let id = clean_id(&m.id);
            if id.is_empty() {
                bail!("empty monitor id");
            }
            out.push(Monitor {
                id,
                name: clean_label(&m.name),
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
                scale: m.scale,
                primary: m.primary,
            });
        }
        Ok(Self { width: self.width, height: self.height, monitors: out })
    }
}

/// Strips control/format characters and trims a monitor id.
pub fn clean_id(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !c.is_whitespace()).take(128).collect()
}

/// Strips control/format characters and caps the length of a monitor label.
pub fn clean_label(s: &str) -> String {
    let t: String = s
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c as u32,
                    0x00AD
                        | 0x0600..=0x0605
                        | 0x061C
                        | 0x06DD
                        | 0x070F
                        | 0x08E2
                        | 0x180E
                        | 0x200B..=0x200F
                        | 0x202A..=0x202E
                        | 0x2060..=0x2064
                        | 0x2066..=0x206F
                        | 0xFEFF
                        | 0xFFF9..=0xFFFB
                        | 0xE0001
                        | 0xE0020..=0xE007F
                        | 0x2028
                        | 0x2029
                )
        })
        .collect();
    let t: String = t.trim().chars().take(64).collect();
    let t = t.trim();
    if t.is_empty() { "Display".into() } else { t.to_string() }
}

/// Writes a length-prefixed postcard `MonitorLayout` to a uni stream.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
pub async fn write_layout<W: AsyncWriteExt + Unpin>(w: &mut W, layout: &MonitorLayout) -> Result<()> {
    let body = postcard::to_allocvec(layout)?;
    if body.len() > MAX_LAYOUT_FRAME {
        bail!("monitor layout frame ({} bytes) exceeds limit", body.len());
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame).await?;
    Ok(())
}

/// Reads and sanitizes a length-prefixed postcard `MonitorLayout` from a uni stream.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
pub async fn read_layout<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<MonitorLayout> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.context("truncated monitor layout length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_LAYOUT_FRAME {
        bail!("monitor layout frame of {len} bytes is out of bounds");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context("truncated monitor layout body")?;
    let raw: MonitorLayout = postcard::from_bytes(&body).context("bad monitor layout payload")?;
    raw.sanitize()
}

/// A persisted transition rule linking an edge segment of a local monitor to
/// an edge segment of a peer's monitor (or whole screen layout).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeamRule {
    /// Local monitor id (e.g. `cg:1111:2222:aaaa0001`), or `"main"`.
    pub monitor: String,
    /// Optional remembered display label for showing offline monitors in UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_name: Option<String>,
    /// Which edge of `monitor` crosses to `peer`.
    pub edge: Edge,
    /// Normalized start along `edge` in `[0.0, 1.0)`.
    #[serde(default = "default_zero")]
    pub start: f64,
    /// Normalized end along `edge` in `(start, 1.0]`.
    #[serde(default = "default_one")]
    pub end: f64,
    /// Destination peer name (from `[[peers]]`).
    pub peer: String,
    /// Optional destination monitor id on `peer`; `None` means the whole peer layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_monitor: Option<String>,
    /// Optional remembered label for the destination monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_monitor_name: Option<String>,
    /// Destination edge on `peer`; `None` defaults to `edge.opposite()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_edge: Option<Edge>,
    /// Normalized start along the destination edge in `[0.0, 1.0)`.
    #[serde(default = "default_zero")]
    pub peer_start: f64,
    /// Normalized end along the destination edge in `(peer_start, 1.0]`.
    #[serde(default = "default_one")]
    pub peer_end: f64,
}

impl SeamRule {
    pub fn effective_peer_edge(&self) -> Edge {
        self.peer_edge.unwrap_or_else(|| self.edge.opposite())
    }
}

/// Live resolution status of one `SeamRule`, reported in `status.seams`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamStatus {
    Active,
    SourceDisconnected,
    PeerOffline,
    InputOff,
    TargetDisconnected,
}

impl SeamStatus {
    pub fn is_active(self) -> bool {
        matches!(self, SeamStatus::Active)
    }
}

/// Evaluates whether a configured rule can currently be used.
pub fn rule_status(
    rule: &SeamRule,
    local_displays: &[Monitor],
    peer_connected: bool,
    peer_layout: Option<&MonitorLayout>,
) -> SeamStatus {
    if resolve_local_monitor(local_displays, &rule.monitor).is_none() {
        return SeamStatus::SourceDisconnected;
    }
    if !peer_connected {
        return SeamStatus::PeerOffline;
    }
    if let Some(layout) = peer_layout
        && resolve_remote_monitor(layout, rule.peer_monitor.as_deref()).is_none()
    {
        return SeamStatus::TargetDisconnected;
    }
    SeamStatus::Active
}

fn spans_overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> bool {
    a_start < b_end - SPAN_EPS && b_start < a_end - SPAN_EPS
}

fn validate_span(start: f64, end: f64, label: &str) -> Result<()> {
    if !start.is_finite() || !end.is_finite() {
        bail!("{label} span must be finite");
    }
    if !(0.0..=1.0).contains(&start) || !(0.0..=1.0).contains(&end) {
        bail!("{label} span ({start:.2}..{end:.2}) must be within 0.0..=1.0");
    }
    if end - start < MIN_SPAN - SPAN_EPS {
        bail!("{label} span ({start:.2}..{end:.2}) must be at least {:.0}% wide", MIN_SPAN * 100.0);
    }
    Ok(())
}

/// Canonicalizes a local monitor selector for overlap comparison.
/// When `local_displays` is non-empty, `"main"`/`"primary"` resolves to the
/// concrete primary display ID so aliases cannot overlap concrete IDs.
fn canonical_local_monitor(selector: &str, local_displays: &[Monitor]) -> String {
    if selector.eq_ignore_ascii_case("main") || selector.eq_ignore_ascii_case("primary") {
        if let Some(p) = local_displays.iter().find(|d| d.primary).or_else(|| local_displays.first()) {
            return p.id.clone();
        }
        return "main".into();
    }
    selector.to_string()
}

/// Canonicalizes a remote monitor selector: `None`, empty, `"any"`, `"layout"`,
/// or `"default"` all map to `None` (whole peer layout).
fn canonical_remote_monitor(selector: Option<&str>) -> Option<String> {
    match selector {
        None | Some("") => None,
        Some(s)
            if s.eq_ignore_ascii_case("any")
                || s.eq_ignore_ascii_case("layout")
                || s.eq_ignore_ascii_case("default") =>
        {
            None
        }
        Some(s) if s.eq_ignore_ascii_case("main") || s.eq_ignore_ascii_case("primary") => Some("main".into()),
        Some(s) => Some(s.to_string()),
    }
}

/// Validates all configured seams against `peers` and rejects overlapping
/// source or return segments.
pub fn validate_seams(seams: &[SeamRule], peers: &[Peer]) -> Result<()> {
    validate_seams_with_displays(seams, peers, &[])
}

/// Validates seams, also resolving `"main"`/`"primary"` against `local_displays`
/// to catch alias-vs-concrete overlaps.
pub fn validate_seams_with_displays(seams: &[SeamRule], peers: &[Peer], local_displays: &[Monitor]) -> Result<()> {
    if seams.len() > MAX_SEAMS {
        bail!("too many seams ({}; limit is {MAX_SEAMS})", seams.len());
    }
    for (i, s) in seams.iter().enumerate() {
        let idx = i + 1;
        let mon = s.monitor.trim();
        if mon.is_empty() || mon.len() > 128 {
            bail!("seam {idx}: monitor id must be 1..=128 characters");
        }
        if !peers.iter().any(|p| p.name == s.peer) {
            bail!("seam {idx}: unknown peer {:?}", s.peer);
        }
        if let Some(pm) = &s.peer_monitor
            && (pm.trim().is_empty() || pm.len() > 128)
        {
            bail!("seam {idx}: peer_monitor id must be 1..=128 characters");
        }
        validate_span(s.start, s.end, &format!("seam {idx} source"))?;
        validate_span(s.peer_start, s.peer_end, &format!("seam {idx} peer"))?;
    }
    for i in 0..seams.len() {
        for j in (i + 1)..seams.len() {
            let (a, b) = (&seams[i], &seams[j]);
            let a_mon = canonical_local_monitor(&a.monitor, local_displays);
            let b_mon = canonical_local_monitor(&b.monitor, local_displays);
            if a_mon == b_mon && a.edge == b.edge && spans_overlap(a.start, a.end, b.start, b.end) {
                bail!(
                    "seam {} ({:.0}%..{:.0}%) overlaps seam {} ({:.0}%..{:.0}%) on monitor {:?} {} edge",
                    j + 1,
                    b.start * 100.0,
                    b.end * 100.0,
                    i + 1,
                    a.start * 100.0,
                    a.end * 100.0,
                    a.monitor,
                    a.edge,
                );
            }
            let a_pm = canonical_remote_monitor(a.peer_monitor.as_deref());
            let b_pm = canonical_remote_monitor(b.peer_monitor.as_deref());
            let same_target_surface = a.peer == b.peer
                && a.effective_peer_edge() == b.effective_peer_edge()
                && (a_pm == b_pm || a_pm.is_none() || b_pm.is_none());
            if same_target_surface && spans_overlap(a.peer_start, a.peer_end, b.peer_start, b.peer_end) {
                bail!(
                    "seam {} return segment ({:.0}%..{:.0}%) overlaps seam {} ({:.0}%..{:.0}%) on peer {:?} {} edge",
                    j + 1,
                    b.peer_start * 100.0,
                    b.peer_end * 100.0,
                    i + 1,
                    a.peer_start * 100.0,
                    a.peer_end * 100.0,
                    a.peer,
                    a.effective_peer_edge(),
                );
            }
        }
    }
    Ok(())
}

/// Resolves a local monitor selector (`"main"`, `"primary"`, or exact id) against
/// the currently online displays.
pub fn resolve_local_monitor<'a>(displays: &'a [Monitor], selector: &str) -> Option<&'a Monitor> {
    if selector.eq_ignore_ascii_case("main") || selector.eq_ignore_ascii_case("primary") {
        return displays.iter().find(|d| d.primary).or_else(|| displays.first());
    }
    displays.iter().find(|d| d.id == selector)
}

/// Resolves a remote monitor selector (`None` / `"any"` / `"layout"` /
/// `"default"` = whole bounding box, `"main"` / `"primary"` = primary monitor,
/// else exact id).
pub fn resolve_remote_monitor(layout: &MonitorLayout, selector: Option<&str>) -> Option<Monitor> {
    match selector {
        None | Some("") => Some(layout.bounds_monitor()),
        Some(s)
            if s.eq_ignore_ascii_case("any")
                || s.eq_ignore_ascii_case("layout")
                || s.eq_ignore_ascii_case("default") =>
        {
            Some(layout.bounds_monitor())
        }
        Some(s) if s.eq_ignore_ascii_case("main") || s.eq_ignore_ascii_case("primary") => {
            layout.monitors.iter().find(|m| m.primary).or_else(|| layout.monitors.first()).cloned()
        }
        Some(id) => layout.monitors.iter().find(|m| m.id == id).cloned(),
    }
}

/// True when another display in `displays` sits immediately outside `edge` of
/// `displays[mon_idx]` at `(x, y)`.
pub fn has_neighbor(displays: &[Monitor], mon_idx: usize, edge: Edge, x: f64, y: f64) -> bool {
    let mon = &displays[mon_idx];
    let (px, py) = match edge {
        Edge::Right => (mon.x + mon.width + 0.5, y),
        Edge::Left => (mon.x - 0.5, y),
        Edge::Bottom => (x, mon.y + mon.height + 0.5),
        Edge::Top => (x, mon.y - 0.5),
    };
    displays.iter().enumerate().any(|(i, o)| i != mon_idx && o.contains(px, py))
}

/// Snapshot of a matched crossing from a local monitor to a peer.
#[derive(Debug, Clone, PartialEq)]
pub struct Crossing {
    pub peer: String,
    pub source_monitor_id: String,
    pub source_monitor: Monitor,
    pub source_edge: Edge,
    pub source_start: f64,
    pub source_end: f64,
    /// Normalized position in `[0.0, 1.0]` within `[source_start, source_end]`.
    pub segment_t: f64,
    pub target_monitor: Option<String>,
    pub target_edge: Edge,
    pub target_start: f64,
    pub target_end: f64,
}

/// Finds the display containing `(x, y)`, preferring strict half-open containment
/// before falling back to inclusive edges.
fn display_at(displays: &[Monitor], x: f64, y: f64) -> Option<usize> {
    displays.iter().position(|d| d.contains(x, y)).or_else(|| displays.iter().position(|d| d.contains_inclusive(x, y)))
}

/// Edges of `displays[idx]` that the pointer at `(x, y)` with `(dx, dy)` is
/// pushing against, ordered with the stronger axis first.
fn pushed_outer_edges(displays: &[Monitor], idx: usize, x: f64, y: f64, dx: f64, dy: f64) -> Vec<Edge> {
    let d = &displays[idx];
    let horiz = if dx > 0.0 && x >= d.x + d.width - EDGE_SLOP_MAX && !has_neighbor(displays, idx, Edge::Right, x, y) {
        Some(Edge::Right)
    } else if dx < 0.0 && x <= d.x + EDGE_SLOP_MIN && !has_neighbor(displays, idx, Edge::Left, x, y) {
        Some(Edge::Left)
    } else {
        None
    };
    let vert = if dy > 0.0 && y >= d.y + d.height - EDGE_SLOP_MAX && !has_neighbor(displays, idx, Edge::Bottom, x, y) {
        Some(Edge::Bottom)
    } else if dy < 0.0 && y <= d.y + EDGE_SLOP_MIN && !has_neighbor(displays, idx, Edge::Top, x, y) {
        Some(Edge::Top)
    } else {
        None
    };
    let mut edges = Vec::with_capacity(2);
    if dx.abs() >= dy.abs() {
        if let Some(e) = horiz {
            edges.push(e);
        }
        if let Some(e) = vert {
            edges.push(e);
        }
    } else {
        if let Some(e) = vert {
            edges.push(e);
        }
        if let Some(e) = horiz {
            edges.push(e);
        }
    }
    edges
}

/// Checks whether a span `[start, end]` matches `frac`. When two adjacent spans
/// meet at `0.5`, the earlier span owns `[start, end)` while the last span up
/// to `1.0` (or one with no touching successor) owns its end endpoint too.
fn span_contains(frac: f64, start: f64, end: f64, has_touching_next: bool) -> bool {
    if frac < start - SPAN_EPS {
        return false;
    }
    if has_touching_next { frac < end - SPAN_EPS } else { frac <= end + SPAN_EPS }
}

/// Checks whether pushing the pointer at `(x, y)` by `(dx, dy)` triggers any
/// configured seam (or legacy peer edge) toward a peer + optional remote
/// monitor for which `target_ready` returns true.
pub fn detect_crossing(
    displays: &[Monitor],
    peers: &[Peer],
    seams: &[SeamRule],
    target_ready: impl Fn(&str, Option<&str>) -> bool,
    (x, y): (f64, f64),
    (dx, dy): (f64, f64),
) -> Option<Crossing> {
    let idx = display_at(displays, x, y)?;
    let d = &displays[idx];
    let primary_id = displays.iter().find(|m| m.primary).or_else(|| displays.first()).map(|m| m.id.as_str());

    for edge in pushed_outer_edges(displays, idx, x, y, dx, dy) {
        let frac = d.edge_fraction(edge, x, y);

        // 1. Explicit seams matching this monitor and edge (exact monitor id
        //    takes precedence over `"main"`).
        let mut candidates: Vec<(bool, &SeamRule)> = seams
            .iter()
            .filter(|r| r.edge == edge && target_ready(&r.peer, r.peer_monitor.as_deref()))
            .filter_map(|r| {
                if r.monitor == d.id {
                    Some((true, r))
                } else if (r.monitor.eq_ignore_ascii_case("main") || r.monitor.eq_ignore_ascii_case("primary"))
                    && primary_id == Some(d.id.as_str())
                {
                    Some((false, r))
                } else {
                    None
                }
            })
            .collect();
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| a.1.start.partial_cmp(&b.1.start).unwrap_or(std::cmp::Ordering::Equal))
        });

        for (pos, &(_, rule)) in candidates.iter().enumerate() {
            let has_touching_next =
                candidates[pos + 1..].iter().any(|&(_, other)| (other.start - rule.end).abs() <= SPAN_EPS);
            if span_contains(frac, rule.start, rule.end, has_touching_next) {
                let segment_t = ((frac - rule.start) / (rule.end - rule.start)).clamp(0.0, 1.0);
                return Some(Crossing {
                    peer: rule.peer.clone(),
                    source_monitor_id: d.id.clone(),
                    source_monitor: d.clone(),
                    source_edge: edge,
                    source_start: rule.start,
                    source_end: rule.end,
                    segment_t,
                    target_monitor: rule.peer_monitor.clone(),
                    target_edge: rule.effective_peer_edge(),
                    target_start: rule.peer_start,
                    target_end: rule.peer_end,
                });
            }
        }

        // 2. Legacy fallback: peers with `edge = Some(edge)` and NO explicit
        //    seams configured for that peer.
        for peer in peers {
            if peer.edge != Some(edge) || !target_ready(&peer.name, None) {
                continue;
            }
            if seams.iter().any(|r| r.peer == peer.name) {
                continue;
            }
            return Some(Crossing {
                peer: peer.name.clone(),
                source_monitor_id: d.id.clone(),
                source_monitor: d.clone(),
                source_edge: edge,
                source_start: 0.0,
                source_end: 1.0,
                segment_t: frac,
                target_monitor: None,
                target_edge: edge.opposite(),
                target_start: 0.0,
                target_end: 1.0,
            });
        }
    }
    None
}

/// Maps a `Crossing` onto an absolute `(x, y)` entry coordinate in the peer's
/// monitor layout, inset slightly from the edge so diagonal or non-opposite
/// crossings do not immediately bounce back. Returns `None` if the requested
/// target monitor is currently disconnected on the peer.
pub fn entry_point(crossing: &Crossing, remote_layout: &MonitorLayout) -> Option<(f64, f64)> {
    let dst = resolve_remote_monitor(remote_layout, crossing.target_monitor.as_deref())?;
    let target_frac = crossing.target_start + crossing.segment_t * (crossing.target_end - crossing.target_start);
    Some(dst.point_on_edge(crossing.target_edge, target_frac, ENTRY_INSET))
}

/// Computes the local Mac return point when leaving a peer via `rule` (or
/// fallback) at `remote_frac` along the remote segment. If the original Mac
/// monitor disconnected while focus was remote, falls back to the main online
/// display so the pointer is never stranded off-screen.
pub fn local_return_point(
    local_displays: &[Monitor],
    monitor_selector: &str,
    fallback_display: &Monitor,
    local_edge: Edge,
    local_start: f64,
    local_end: f64,
    segment_t: f64,
) -> (f64, f64) {
    let target_mon = resolve_local_monitor(local_displays, monitor_selector)
        .or_else(|| local_displays.iter().find(|d| d.primary))
        .or_else(|| local_displays.first())
        .unwrap_or(fallback_display);
    let local_frac = local_start + segment_t.clamp(0.0, 1.0) * (local_end - local_start);
    target_mon.point_on_edge(local_edge, local_frac, RETURN_INSET)
}

/// Checks whether moving from `(rx, ry)` by `(dx, dy)` on `peer` crosses a
/// return edge back to this Mac, returning the Mac pointer coordinates to warp
/// to if so.
#[allow(clippy::too_many_arguments)]
pub fn detect_return(
    peer: &str,
    remote_layout: &MonitorLayout,
    local_displays: &[Monitor],
    peers: &[Peer],
    seams: &[SeamRule],
    entry: &Crossing,
    (rx, ry): (f64, f64),
    (dx, dy): (f64, f64),
) -> Option<(f64, f64)> {
    let nx = rx + dx;
    let ny = ry + dy;
    // Resolve each target once, independently of motion direction. Even
    // one connected target disables the legacy fallback on ALL edges.
    let resolved: Vec<_> = seams
        .iter()
        .filter(|rule| rule.peer == peer)
        .filter_map(|rule| {
            let rect = resolve_remote_monitor(remote_layout, rule.peer_monitor.as_deref())?;
            Some((rule, rect))
        })
        .collect();

    // Determine which remote monitor (if any) the cursor currently sits on.
    let active_idx = display_at(&remote_layout.monitors, rx, ry);

    // Helper: check if `(nx, ny)` crosses `edge` of `rect` and no neighbor
    // remote monitor sits past that edge.
    let crosses_rect_edge = |rect: &Monitor, mon_idx: Option<usize>, edge: Edge| -> bool {
        let crossed = match edge {
            Edge::Left => dx < 0.0 && nx < rect.x,
            Edge::Right => dx > 0.0 && nx > rect.x + rect.width - 1.0,
            Edge::Top => dy < 0.0 && ny < rect.y,
            Edge::Bottom => dy > 0.0 && ny > rect.y + rect.height - 1.0,
        };
        if !crossed {
            return false;
        }
        if let Some(i) = mon_idx {
            let cx = nx.clamp(rect.x, rect.x + rect.width - 1.0);
            let cy = ny.clamp(rect.y, rect.y + rect.height - 1.0);
            !has_neighbor(&remote_layout.monitors, i, edge, cx, cy)
        } else {
            true
        }
    };

    // Order candidate edges by dominant motion axis.
    let mut edge_order = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
    if dy.abs() > dx.abs() {
        edge_order = [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right];
    }

    if !resolved.is_empty() {
        for ret_edge in edge_order {
            let mut matching = Vec::new();
            for &(rule, ref rect) in &resolved {
                if rule.effective_peer_edge() != ret_edge {
                    continue;
                }
                let mon_idx = canonical_remote_monitor(rule.peer_monitor.as_deref())
                    .and_then(|_| remote_layout.monitors.iter().position(|m| m.id == rect.id));
                // For monitor-specific rules, the pointer must actually be on
                // that monitor (never in multi-monitor L-shaped dead space).
                if let Some(mi) = mon_idx
                    && active_idx != Some(mi)
                {
                    continue;
                }
                if crosses_rect_edge(rect, mon_idx, ret_edge) {
                    matching.push((rule, rect));
                }
            }
            matching.sort_by(|a, b| a.0.peer_start.partial_cmp(&b.0.peer_start).unwrap_or(std::cmp::Ordering::Equal));
            for (pos, (rule, rect)) in matching.iter().enumerate() {
                let cx = nx.clamp(rect.x, rect.x + (rect.width - 1.0).max(0.0));
                let cy = ny.clamp(rect.y, rect.y + (rect.height - 1.0).max(0.0));
                let r_frac = rect.edge_fraction(ret_edge, cx, cy);
                let has_touching_next =
                    matching[pos + 1..].iter().any(|(other, _)| (other.peer_start - rule.peer_end).abs() <= SPAN_EPS);
                if span_contains(r_frac, rule.peer_start, rule.peer_end, has_touching_next) {
                    let t = ((r_frac - rule.peer_start) / (rule.peer_end - rule.peer_start)).clamp(0.0, 1.0);
                    return Some(local_return_point(
                        local_displays,
                        &rule.monitor,
                        &entry.source_monitor,
                        rule.edge,
                        rule.start,
                        rule.end,
                        t,
                    ));
                }
            }
        }
        return None;
    }

    // Legacy / fallback return: use peer.edge if present, otherwise the entry
    // crossing itself so removing a rule mid-session can never strand focus.
    let bounds = remote_layout.bounds_monitor();
    let (ret_edge, local_edge, local_start, local_end, peer_start, peer_end) =
        match peers.iter().find(|p| p.name == peer).and_then(|p| p.edge) {
            Some(e) => (e.opposite(), e, 0.0, 1.0, 0.0, 1.0),
            None => (
                entry.target_edge,
                entry.source_edge,
                entry.source_start,
                entry.source_end,
                entry.target_start,
                entry.target_end,
            ),
        };
    if crosses_rect_edge(&bounds, None, ret_edge) {
        let cx = nx.clamp(bounds.x, bounds.x + (bounds.width - 1.0).max(0.0));
        let cy = ny.clamp(bounds.y, bounds.y + (bounds.height - 1.0).max(0.0));
        let r_frac = bounds.edge_fraction(ret_edge, cx, cy);
        if span_contains(r_frac, peer_start, peer_end, false) {
            let t = ((r_frac - peer_start) / (peer_end - peer_start).max(SPAN_EPS)).clamp(0.0, 1.0);
            return Some(local_return_point(
                local_displays,
                &entry.source_monitor_id,
                &entry.source_monitor,
                local_edge,
                local_start,
                local_end,
                t,
            ));
        }
    }
    None
}

/// Computes a safe local return point when leaving for a non-edge reason
/// (hotkey, control API, watchdog, peer silent, away).
pub fn fallback_return_point(
    local_displays: &[Monitor],
    remote_layout: &MonitorLayout,
    entry: &Crossing,
    (rx, ry): (f64, f64),
) -> (f64, f64) {
    let dst = resolve_remote_monitor(remote_layout, entry.target_monitor.as_deref())
        .unwrap_or_else(|| remote_layout.bounds_monitor());
    let r_frac = dst.edge_fraction(entry.target_edge, rx, ry);
    let t = ((r_frac - entry.target_start) / (entry.target_end - entry.target_start).max(SPAN_EPS)).clamp(0.0, 1.0);
    local_return_point(
        local_displays,
        &entry.source_monitor_id,
        &entry.source_monitor,
        entry.source_edge,
        entry.source_start,
        entry.source_end,
        t,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac_displays() -> Vec<Monitor> {
        // A 40" ultrawide with a 27" portrait display on its right.
        vec![
            Monitor {
                id: "cg:1111:2222:aaaa0001".into(),
                name: "Ultrawide 40\"".into(),
                x: 0.0,
                y: 0.0,
                width: 3840.0,
                height: 1600.0,
                scale: 1.0,
                primary: true,
            },
            Monitor {
                id: "cg:1111:3333:aaaa0002".into(),
                name: "Side Display 27\"".into(),
                x: 3840.0,
                y: 0.0,
                width: 1440.0,
                height: 2560.0,
                scale: 1.0,
                primary: false,
            },
        ]
    }

    fn linux_box_layout() -> MonitorLayout {
        MonitorLayout {
            width: 1920,
            height: 1080,
            monitors: vec![Monitor {
                id: "HDMI-A-1".into(),
                name: "Portable 15\"".into(),
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
                primary: true,
            }],
        }
    }

    fn peer(name: &str, edge: Option<Edge>) -> Peer {
        Peer {
            allow_control: false,
            name: name.into(),
            fingerprint: "cd".repeat(32),
            addr: Some("192.0.2.10:7461".parse().unwrap()),
            edge,
        }
    }

    fn bottom_center_seam() -> SeamRule {
        SeamRule {
            monitor: "cg:1111:2222:aaaa0001".into(),
            monitor_name: Some("Ultrawide 40\"".into()),
            edge: Edge::Bottom,
            start: 0.25,
            end: 0.75,
            peer: "linux-box".into(),
            peer_monitor: Some("HDMI-A-1".into()),
            peer_monitor_name: Some("Portable 15\"".into()),
            peer_edge: Some(Edge::Top),
            peer_start: 0.0,
            peer_end: 1.0,
        }
    }

    #[test]
    fn center_bottom_seam_enters_and_returns_symmetrically() {
        let displays = mac_displays();
        let peers = vec![peer("linux-box", Some(Edge::Right))];
        let seams = vec![bottom_center_seam()];
        let remote = linux_box_layout();

        // Outside the center segment (left 25% and right 25% of the ultrawide's bottom): no crossing.
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (500.0, 1599.5), (0.0, 4.0)).is_none());
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (3400.0, 1599.5), (0.0, 4.0)).is_none());
        // Legacy right edge on the portrait display is disabled by the explicit seam.
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (5279.5, 1000.0), (4.0, 0.0)).is_none());
        // Moving upward at the bottom edge does not cross.
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (1920.0, 1599.5), (0.0, -4.0)).is_none());

        // Exact center of the ultrawide's bottom edge -> exact center of the peer's top edge (inset by ENTRY_INSET).
        let c = detect_crossing(&displays, &peers, &seams, |_, _| true, (1920.0, 1599.5), (0.0, 4.0)).unwrap();
        assert_eq!(c.peer, "linux-box");
        assert_eq!(c.source_edge, Edge::Bottom);
        assert_eq!(c.target_edge, Edge::Top);
        assert!((c.segment_t - 0.5).abs() < 1e-3, "t={}", c.segment_t);

        let (ex, ey) = entry_point(&c, &remote).unwrap();
        assert!((ex - 959.5).abs() < 1.0, "ex={ex}");
        assert_eq!(ey, ENTRY_INSET);

        // Returning upward from the peer center lands at the ultrawide's bottom center, inset by RETURN_INSET.
        let (rx, ry) =
            detect_return("linux-box", &remote, &displays, &peers, &seams, &c, (ex, 0.0), (0.0, -5.0)).unwrap();
        assert!((rx - 1919.5).abs() < 2.0, "rx={rx}");
        assert_eq!(ry, 1600.0 - 1.0 - RETURN_INSET);

        // Returning upward from the right end of the peer's top edge lands 75% across the ultrawide.
        let (rx2, ry2) =
            detect_return("linux-box", &remote, &displays, &peers, &seams, &c, (1919.0, 0.0), (0.0, -5.0)).unwrap();
        assert!((rx2 - 3839.0 * 0.75).abs() < 2.0, "rx2={rx2}");
        assert_eq!(ry2, 1600.0 - 1.0 - RETURN_INSET);

        // Pushing through the other three edges stays on the peer.
        assert!(
            detect_return("linux-box", &remote, &displays, &peers, &seams, &c, (0.0, 500.0), (-5.0, 0.0)).is_none()
        );
        assert!(
            detect_return("linux-box", &remote, &displays, &peers, &seams, &c, (1919.0, 500.0), (5.0, 0.0)).is_none()
        );
        assert!(
            detect_return("linux-box", &remote, &displays, &peers, &seams, &c, (500.0, 1079.0), (0.0, 5.0)).is_none()
        );
    }

    #[test]
    fn legacy_return_requires_every_explicit_target_to_be_offline() {
        let displays = mac_displays();
        let peers = [peer("linux-box", Some(Edge::Right))];
        let remote = linux_box_layout();
        let mut missing = bottom_center_seam();
        missing.peer_monitor = Some("missing".into());
        missing.peer_edge = Some(Edge::Left);
        let rules = [missing, bottom_center_seam()];
        let entry = detect_crossing(&displays, &peers, &rules[1..], |_, _| true, (1920.0, 1599.5), (0.0, 4.0)).unwrap();
        let push_left = |seams: &[SeamRule]| {
            detect_return("linux-box", &remote, &displays, &peers, seams, &entry, (0.0, 500.0), (-5.0, 0.0))
        };
        assert!(push_left(&rules).is_none());
        assert!(push_left(&rules[..1]).is_some());
    }

    #[test]
    fn legacy_peer_edge_preserved_when_no_seams_configured() {
        let displays = mac_displays();
        let peers = vec![peer("linux-box", Some(Edge::Right))];
        let remote = linux_box_layout();

        // The portrait display blocks the ultrawide's right edge.
        assert!(detect_crossing(&displays, &peers, &[], |_, _| true, (3839.5, 500.0), (4.0, 0.0)).is_none());
        // The portrait display's outer right edge still crosses.
        let c = detect_crossing(&displays, &peers, &[], |_, _| true, (5279.5, 1280.0), (4.0, 0.0)).unwrap();
        assert_eq!(c.source_monitor_id, "cg:1111:3333:aaaa0002");
        assert_eq!(c.target_edge, Edge::Left);
        let (ex, ey) = entry_point(&c, &remote).unwrap();
        assert_eq!(ex, ENTRY_INSET);
        assert!((ey - 539.5).abs() < 1.0);
        // Returning left from the peer lands at the portrait display's right edge.
        let (rx, ry) = detect_return("linux-box", &remote, &displays, &peers, &[], &c, (0.0, ey), (-4.0, 0.0)).unwrap();
        assert_eq!(rx, 3840.0 + 1440.0 - 1.0 - RETURN_INSET);
        assert!((ry - 1279.5).abs() < 2.0);
    }

    #[test]
    fn inner_edge_between_stacked_local_monitors_is_blocked() {
        let displays = vec![
            Monitor {
                id: "top".into(),
                name: "Top".into(),
                x: 0.0,
                y: 0.0,
                width: 2000.0,
                height: 1000.0,
                scale: 2.0,
                primary: true,
            },
            Monitor {
                id: "bot".into(),
                name: "Bottom".into(),
                x: 500.0,
                y: 1000.0,
                width: 1000.0,
                height: 800.0,
                scale: 1.0,
                primary: false,
            },
        ];
        let peers = vec![peer("linux-box", None)];
        let seams = vec![SeamRule {
            monitor: "top".into(),
            monitor_name: None,
            edge: Edge::Bottom,
            start: 0.0,
            end: 1.0,
            peer: "linux-box".into(),
            peer_monitor: None,
            peer_monitor_name: None,
            peer_edge: None,
            peer_start: 0.0,
            peer_end: 1.0,
        }];
        // Middle of Top's bottom edge touches Bottom monitor -> stays local.
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (1000.0, 999.5), (0.0, 5.0)).is_none());
        // Left exposed overhang (x = 200) -> crosses to linux-box.
        assert!(detect_crossing(&displays, &peers, &seams, |_, _| true, (200.0, 999.5), (0.0, 5.0)).is_some());
    }

    #[test]
    fn negative_monitor_coordinates_and_scaled_resolutions_map_accurately() {
        let displays = vec![
            Monitor {
                id: "left-retina".into(),
                name: "MacBook".into(),
                x: -1512.0,
                y: 200.0,
                width: 1512.0,
                height: 982.0,
                scale: 2.0,
                primary: false,
            },
            Monitor {
                id: "main".into(),
                name: "Studio".into(),
                x: 0.0,
                y: 0.0,
                width: 2560.0,
                height: 1440.0,
                scale: 2.0,
                primary: true,
            },
        ];
        let peers = vec![peer("linux", None)];
        let seams = vec![SeamRule {
            monitor: "left-retina".into(),
            monitor_name: None,
            edge: Edge::Top,
            start: 0.2,
            end: 0.8,
            peer: "linux".into(),
            peer_monitor: Some("DP-2".into()),
            peer_monitor_name: None,
            peer_edge: Some(Edge::Bottom),
            peer_start: 0.0,
            peer_end: 1.0,
        }];
        let remote = MonitorLayout {
            width: 3840,
            height: 1440,
            monitors: vec![
                Monitor {
                    id: "DP-1".into(),
                    name: "Left Linux".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.25,
                    primary: true,
                },
                Monitor {
                    id: "DP-2".into(),
                    name: "Right Linux".into(),
                    x: 1920.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1440.0,
                    scale: 1.5,
                    primary: false,
                },
            ],
        };
        // Cross upward from center of left-retina (x = -1512 + 756 = -756, y = 200).
        let c = detect_crossing(&displays, &peers, &seams, |_, _| true, (-756.0, 200.0), (0.0, -4.0)).unwrap();
        let (ex, ey) = entry_point(&c, &remote).unwrap();
        assert!((ex - (1920.0 + 959.5)).abs() < 1.0, "ex={ex}");
        assert_eq!(ey, 1439.0 - ENTRY_INSET);

        // Return downward from DP-1 does NOT trigger (rule is on DP-2 only).
        assert!(detect_return("linux", &remote, &displays, &peers, &seams, &c, (960.0, 1079.0), (0.0, 5.0)).is_none());
        // Motion in L-shaped dead space below DP-1 (y = 1439, x = 500) must NOT trigger DP-2's return.
        assert!(detect_return("linux", &remote, &displays, &peers, &seams, &c, (500.0, 1439.0), (0.0, 5.0)).is_none());
        // Return downward from DP-2 center returns to left-retina top center.
        let (rx, ry) =
            detect_return("linux", &remote, &displays, &peers, &seams, &c, (1920.0 + 959.5, 1439.0), (0.0, 5.0))
                .unwrap();
        assert!((rx - (-756.5)).abs() < 2.0, "rx={rx}");
        assert_eq!(ry, 200.0 + RETURN_INSET);
    }

    #[test]
    fn disconnected_monitors_are_handled_safely_on_enter_and_return() {
        let displays = mac_displays();
        let peers = vec![peer("linux-box", None)];
        let remote = linux_box_layout();

        // Seam referencing a disconnected local monitor is inactive and ignored.
        let mut offline_local = bottom_center_seam();
        offline_local.monitor = "cg:9999:9999:99999999".into();
        assert_eq!(rule_status(&offline_local, &displays, true, Some(&remote)), SeamStatus::SourceDisconnected);
        assert!(
            detect_crossing(&displays, &peers, &[offline_local], |_, _| true, (1920.0, 1599.5), (0.0, 5.0)).is_none()
        );

        // Seam referencing a disconnected remote monitor is refused on entry_point and skipped by target_ready.
        let mut offline_remote = bottom_center_seam();
        offline_remote.peer_monitor = Some("DP-9".into());
        assert_eq!(rule_status(&offline_remote, &displays, true, Some(&remote)), SeamStatus::TargetDisconnected);
        assert!(
            detect_crossing(
                &displays,
                &peers,
                &[offline_remote.clone()],
                |_, pm| resolve_remote_monitor(&remote, pm).is_some(),
                (1920.0, 1599.5),
                (0.0, 5.0),
            )
            .is_none()
        );
        let c_bad =
            detect_crossing(&displays, &peers, &[offline_remote], |_, _| true, (1920.0, 1599.5), (0.0, 5.0)).unwrap();
        assert!(entry_point(&c_bad, &remote).is_none());

        // Legacy "default" peer_monitor still resolves after Linux upgrades to real connector IDs.
        assert!(resolve_remote_monitor(&remote, Some("default")).is_some());

        // If the Mac display we entered from disconnects while remote, return falls back to an online display.
        let seams = vec![bottom_center_seam()];
        let c = detect_crossing(&displays, &peers, &seams, |_, _| true, (1920.0, 1599.5), (0.0, 5.0)).unwrap();
        let only_portrait = vec![displays[1].clone()];
        let (rx, ry) =
            detect_return("linux-box", &remote, &only_portrait, &peers, &seams, &c, (960.0, 0.0), (0.0, -5.0)).unwrap();
        assert!(only_portrait[0].contains_inclusive(rx, ry), "must land on an online display: ({rx}, {ry})");

        // If the remote target monitor disconnects mid-session, detect_return falls back to entry edge.
        let swapped_remote = MonitorLayout {
            width: 1920,
            height: 1080,
            monitors: vec![Monitor {
                id: "DP-3".into(),
                name: "Backup".into(),
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
                primary: true,
            }],
        };
        assert!(
            detect_return("linux-box", &swapped_remote, &displays, &peers, &seams, &c, (960.0, 0.0), (0.0, -5.0))
                .is_some()
        );

        // Non-edge leave (hotkey / away / watchdog) maps back to the entry monitor,
        // or falls back to an online display if the entry monitor disconnected.
        let (fx, fy) = fallback_return_point(&displays, &remote, &c, (960.0, 500.0));
        assert!((fx - 1919.5).abs() < 2.0 && fy == 1600.0 - 1.0 - RETURN_INSET);
        let (fx2, fy2) = fallback_return_point(&only_portrait, &remote, &c, (960.0, 500.0));
        assert!(only_portrait[0].contains_inclusive(fx2, fy2));
    }

    #[test]
    fn alias_overlap_between_main_and_concrete_primary_is_rejected() {
        let displays = mac_displays();
        let peers = vec![peer("linux-box", None), peer("workstation", None)];
        let concrete = bottom_center_seam();
        let mut alias = concrete.clone();
        alias.monitor = "main".into();
        alias.peer = "workstation".into();
        assert!(validate_seams_with_displays(&[concrete, alias], &peers, &displays).is_err());

        // "any" and concrete peer_monitor on same peer+edge also overlap.
        let a = bottom_center_seam();
        let mut b = bottom_center_seam();
        b.monitor = displays[1].id.clone();
        b.peer_monitor = Some("any".into());
        assert!(validate_seams_with_displays(&[a, b], &peers, &displays).is_err());
    }

    #[test]
    fn rejects_overlapping_seams_and_allows_touching_splits() {
        let peers = vec![peer("linux-box", None), peer("workstation", None)];
        let left_half = SeamRule {
            monitor: "main".into(),
            monitor_name: None,
            edge: Edge::Bottom,
            start: 0.0,
            end: 0.5,
            peer: "linux-box".into(),
            peer_monitor: None,
            peer_monitor_name: None,
            peer_edge: Some(Edge::Top),
            peer_start: 0.0,
            peer_end: 1.0,
        };
        let right_half = SeamRule {
            monitor: "main".into(),
            monitor_name: None,
            edge: Edge::Bottom,
            start: 0.5,
            end: 1.0,
            peer: "workstation".into(),
            peer_monitor: None,
            peer_monitor_name: None,
            peer_edge: Some(Edge::Top),
            peer_start: 0.0,
            peer_end: 1.0,
        };
        // Touching at 0.5 is valid.
        validate_seams(&[left_half.clone(), right_half.clone()], &peers).unwrap();

        // Overlapping source segment is rejected.
        let mut bad_src = right_half.clone();
        bad_src.start = 0.4;
        assert!(validate_seams(&[left_half.clone(), bad_src], &peers).unwrap_err().to_string().contains("overlaps"));

        // Overlapping return segment on the same peer + edge is rejected.
        let mut bad_ret = right_half;
        bad_ret.peer = "linux-box".into();
        assert!(
            validate_seams(&[left_half.clone(), bad_ret], &peers).unwrap_err().to_string().contains("return segment")
        );

        // Too narrow or out of range is rejected.
        let mut tiny = left_half;
        tiny.end = 0.005;
        assert!(validate_seams(&[tiny], &peers).is_err());
    }

    #[test]
    fn touching_split_routes_both_halves_cleanly() {
        let displays = mac_displays();
        let peers = vec![peer("linux-box", None), peer("workstation", None)];
        let seams = vec![
            SeamRule {
                monitor: "main".into(),
                monitor_name: None,
                edge: Edge::Bottom,
                start: 0.0,
                end: 0.5,
                peer: "linux-box".into(),
                peer_monitor: None,
                peer_monitor_name: None,
                peer_edge: None,
                peer_start: 0.0,
                peer_end: 1.0,
            },
            SeamRule {
                monitor: "main".into(),
                monitor_name: None,
                edge: Edge::Bottom,
                start: 0.5,
                end: 1.0,
                peer: "workstation".into(),
                peer_monitor: None,
                peer_monitor_name: None,
                peer_edge: None,
                peer_start: 0.0,
                peer_end: 1.0,
            },
        ];
        let a = detect_crossing(&displays, &peers, &seams, |_, _| true, (1000.0, 1599.5), (0.0, 5.0)).unwrap();
        assert_eq!(a.peer, "linux-box");
        let b = detect_crossing(&displays, &peers, &seams, |_, _| true, (1920.0, 1599.5), (0.0, 5.0)).unwrap();
        assert_eq!(b.peer, "workstation");
    }

    #[tokio::test]
    async fn layout_frame_round_trips_and_fuzz_never_panics() {
        use crate::fuzz::{ROUNDS, Rng};
        let layout = linux_box_layout();
        let mut buf = Vec::new();
        write_layout(&mut buf, &layout).await.unwrap();
        let decoded = read_layout(&mut buf.as_slice()).await.unwrap();
        assert_eq!(decoded, layout);

        let mut rng = Rng::new(19);
        for _ in 0..ROUNDS {
            let bytes = if rng.below(2) == 0 { rng.bytes(128) } else { rng.mutate(&buf) };
            let _ = read_layout(&mut bytes.as_slice()).await;
        }
    }
}
