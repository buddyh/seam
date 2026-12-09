//! Linux call detection from `pactl`. Source outputs on a real (non-monitor)
//! source are recording; uncorked sink inputs are playing. Seam's own
//! streams, Lan Mic's loopback and peak meters are left out. A stream
//! recording `seam_mic` counts as recording: it is an app using the Mac's mic.
//! `calls.rs` decides which apps are in a call.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;

use super::{Activity, Probe};
use crate::mic::route::Pulse;

/// Apps that only draw level meters.
const METERS: &[&str] = &["pavucontrol", "pulseaudio volume control", "peak detect"];

pub struct PactlProbe<P: Pulse>(P);

#[cfg(target_os = "linux")]
impl PactlProbe<crate::mic::route::Pactl> {
    pub fn new() -> Self {
        Self(crate::mic::route::Pactl)
    }
}

impl<P: Pulse> Probe for PactlProbe<P> {
    fn activity(&mut self) -> Result<Vec<Activity>> {
        // Nothing records unless there is a live source output, so the usual
        // idle poll costs one `pactl` call instead of three.
        let outputs = self.0.call(&["-f", "json", "list", "source-outputs"])?;
        let live: Vec<Value> = serde_json::from_str(&outputs).context("parsing pactl source-outputs")?;
        if live.iter().all(|o| o["corked"] == true) {
            return Ok(Vec::new());
        }
        let sources = self.0.call(&["-f", "json", "list", "sources"])?;
        let inputs = self.0.call(&["-f", "json", "list", "sink-inputs"])?;
        parse(&sources, &outputs, &inputs)
    }
}

fn text<'a>(props: &'a Value, key: &str) -> &'a str {
    props.get(key).and_then(Value::as_str).unwrap_or("")
}

/// One stream's app, or `None` for seam's own streams, Lan Mic's loopback and
/// peak meters.
fn app(stream: &Value, recording: bool, playing: bool) -> Option<Activity> {
    let empty = Value::Null;
    let p = stream.get("properties").unwrap_or(&empty);
    let name = text(p, "application.name");
    let bin = text(p, "application.process.binary");
    let node = text(p, "node.name");
    let media = text(p, "media.name");
    let pid = text(p, "application.process.id");
    let lower = [name, bin, node, media].map(str::to_lowercase);
    let own = lower.iter().any(|s| s.starts_with("seam")) || node == "input.lan_mic";
    let meter = lower.iter().any(|s| METERS.contains(&s.as_str()));
    if own || meter {
        return None;
    }
    let shown = [name, bin, node, media].into_iter().find(|s| !s.is_empty()).unwrap_or("unknown app");
    let id = if bin.is_empty() { shown } else { bin };
    let group = [pid, bin, name, node, media].into_iter().find(|s| !s.is_empty()).unwrap_or("unknown app");
    Some(Activity { name: shown.to_owned(), id: id.to_owned(), group: group.to_owned(), recording, playing })
}

/// Pure so tests can feed captured `pactl` output. Recording streams are
/// those on a non-monitor source; playing streams are uncorked sink inputs.
pub(super) fn parse(sources: &str, outputs: &str, inputs: &str) -> Result<Vec<Activity>> {
    let sources: Vec<Value> = serde_json::from_str(sources).context("parsing pactl sources")?;
    let outputs: Vec<Value> = serde_json::from_str(outputs).context("parsing pactl source-outputs")?;
    let inputs: Vec<Value> = serde_json::from_str(inputs).context("parsing pactl sink-inputs")?;
    // Source index -> is it a monitor of a sink.
    let monitor: HashMap<u64, bool> = sources
        .iter()
        .filter_map(|s| {
            let idx = s["index"].as_u64()?;
            let is_monitor = s["name"].as_str().is_some_and(|n| n.ends_with(".monitor"))
                || s.get("monitor_of_sink").is_some_and(|m| !m.is_null());
            Some((idx, is_monitor))
        })
        .collect();
    let mut found = Vec::new();
    for o in outputs.iter().filter(|o| o["corked"] != true) {
        // Unknown source: be conservative and skip it rather than guess.
        let Some(src) = o["source"].as_u64() else { continue };
        if monitor.get(&src).copied().unwrap_or(true) {
            continue;
        }
        found.extend(app(o, true, false));
    }
    for i in inputs.iter().filter(|i| i["corked"] != true) {
        found.extend(app(i, false, true));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::Detector;
    use std::time::Instant;

    const SOURCES: &str = r#"[
      {"index":1,"name":"alsa_input.usb-mic","monitor_of_sink":null},
      {"index":2,"name":"alsa_output.hdmi.monitor","monitor_of_sink":7},
      {"index":3,"name":"seam_mic","monitor_of_sink":null},
      {"index":4,"name":"lan_mic_bridge.monitor","monitor_of_sink":null}
    ]"#;

    fn stream(src: Option<u32>, props: &str, corked: bool) -> String {
        let s = src.map(|s| format!(r#""source":{s},"#)).unwrap_or_default();
        format!(r#"{{"index":9,{s}"corked":{corked},"properties":{{{props}}}}}"#)
    }

    fn run(outs: &[String], ins: &[String]) -> Vec<Activity> {
        parse(SOURCES, &format!("[{}]", outs.join(",")), &format!("[{}]", ins.join(","))).unwrap()
    }

    /// What `Detector` makes of it.
    fn calls(outs: &[String], ins: &[String]) -> Vec<String> {
        Detector::new(&[], &[]).update(Instant::now(), run(outs, ins)).apps.clone()
    }

    #[test]
    fn a_browser_recording_and_playing_is_a_call() {
        let p =
            r#""application.name":"Google Chrome","application.process.binary":"chrome","application.process.id":"42""#;
        let (o, i) = (stream(Some(1), p, false), stream(None, p, false));
        assert_eq!(calls(std::slice::from_ref(&o), &[i]), ["Google Chrome"]);
        // Recording alone (ffmpeg, a transcriber) is not.
        assert!(calls(&[o], &[]).is_empty());
    }

    #[test]
    fn streams_group_by_process_id_not_by_app() {
        let rec = stream(Some(1), r#""application.name":"A","application.process.id":"1""#, false);
        let play = stream(None, r#""application.name":"B","application.process.id":"2""#, false);
        assert!(calls(&[rec], &[play]).is_empty());
        let rec = stream(Some(1), r#""application.name":"Chrome","application.process.id":"7""#, false);
        let play = stream(None, r#""application.name":"Chrome audio","application.process.id":"7""#, false);
        assert_eq!(calls(&[rec], &[play]).len(), 1);
    }

    #[test]
    fn a_corked_sink_input_is_not_playing() {
        let p = r#""application.name":"Firefox","application.process.id":"5""#;
        assert!(calls(&[stream(Some(1), p, false)], &[stream(None, p, true)]).is_empty());
    }

    #[test]
    fn a_known_voice_binary_counts_on_recording_alone() {
        let p = r#""application.name":"ZOOM VoiceEngine","application.process.binary":"zoom""#;
        assert_eq!(calls(&[stream(Some(1), p, false)], &[]), ["ZOOM VoiceEngine"]);
    }

    #[test]
    fn a_stream_on_seam_mic_is_a_call_using_the_mac_mic() {
        let p = r#""application.name":"Discord""#;
        let (o, i) = (stream(Some(3), p, false), stream(None, p, false));
        assert_eq!(calls(&[o], &[i]), ["Discord"]);
    }

    #[test]
    fn monitors_seam_lan_mic_and_meters_are_not_calls() {
        let outs = [
            stream(Some(2), r#""application.name":"OBS""#, false),
            stream(Some(1), r#""application.name":"seam-speakers","application.process.binary":"pacat""#, false),
            stream(Some(1), r#""application.process.binary":"seam""#, false),
            stream(Some(4), r#""node.name":"input.lan_mic","media.name":"Mac_Microphone input""#, false),
            stream(Some(1), r#""node.name":"input.lan_mic""#, false),
            stream(Some(1), r#""application.name":"PulseAudio Volume Control""#, false),
            stream(Some(1), r#""application.name":"pavucontrol""#, false),
            stream(Some(1), r#""application.name":"Firefox","media.name":"Peak detect""#, false),
        ];
        assert!(run(&outs, &[]).is_empty(), "{:?}", run(&outs, &[]));
    }

    #[test]
    fn a_stream_without_names_still_has_a_name() {
        let r = run(&[stream(Some(1), r#""node.name":"input.thing""#, false)], &[]);
        assert_eq!(r[0].name, "input.thing");
        let r = run(&[stream(Some(1), r#""x":"y""#, false)], &[]);
        assert_eq!(r[0].name, "unknown app");
    }

    #[test]
    fn an_unknown_source_or_bad_json_is_not_a_call() {
        assert!(run(&[stream(Some(99), r#""application.name":"X""#, false)], &[]).is_empty());
        assert!(parse(SOURCES, "not json", "[]").is_err());
        assert!(parse(SOURCES, "[]", "nope").is_err());
        assert!(parse("[]", "[]", "[]").unwrap().is_empty());
    }

    /// Records which `pactl` lists were asked for.
    struct Fake(Vec<String>, bool);
    impl Pulse for Fake {
        fn call(&mut self, args: &[&str]) -> Result<String> {
            self.0.push(args.last().unwrap().to_string());
            let p = r#""application.name":"Zoom","application.process.id":"3""#;
            Ok(match args {
                ["-f", "json", "list", "sources"] => SOURCES.to_owned(),
                ["-f", "json", "list", "source-outputs"] if self.1 => format!("[{}]", stream(Some(1), p, true)),
                ["-f", "json", "list", "source-outputs"] => format!("[{}]", stream(Some(1), p, false)),
                ["-f", "json", "list", "sink-inputs"] => format!("[{}]", stream(None, p, false)),
                other => anyhow::bail!("unexpected {other:?}"),
            })
        }
    }

    #[test]
    fn the_probe_only_lists() {
        let r = PactlProbe(Fake(Vec::new(), false)).activity().unwrap();
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|a| a.recording) && r.iter().any(|a| a.playing));
    }

    #[test]
    fn an_idle_poll_asks_pactl_once_and_a_corked_recorder_is_idle() {
        let mut p = PactlProbe(Fake(Vec::new(), true));
        assert!(p.activity().unwrap().is_empty());
        assert_eq!(p.0.0, ["source-outputs"]);
        let mut q = PactlProbe(Fake(Vec::new(), false));
        q.activity().unwrap();
        assert_eq!(q.0.0.len(), 3);
        // Corked recorders are skipped by the parser too.
        let p = r#""application.name":"X""#;
        assert!(run(&[stream(Some(1), p, true)], &[stream(None, p, false)]).iter().all(|a| !a.recording));
    }
}
