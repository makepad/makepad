#![forbid(unsafe_code)]
//! Media resource selection, `<track>` loading and cue order, and media element reflection.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

fn page() -> PageSession {
    page_with_config(RuntimeConfig::default())
}

fn page_with_config(config: RuntimeConfig) -> PageSession {
    let mut page = PageSession::new(Size::new(400., 200.), config);
    page.handle_command(PageCommand::Navigate { url: "data:text/html,<body>".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    value.expect("eval result")
}

#[test]
fn inserting_a_source_selects_a_resource_at_a_stable_state() {
    let mut page = page();
    let source = "globalThis.v = document.createElement('video'); globalThis.log = [v.networkState];
        v.onloadstart = () => log.push('loadstart');
        v.appendChild(document.createElement('source')); log.push(v.networkState); log.join()";
    assert_eq!(eval(&mut page, source), "0,3");
    assert_eq!(eval(&mut page, "log.join()"), "0,3,loadstart");
}

#[test]
fn load_without_a_source_is_empty_again_after_the_script() {
    let mut page = page();
    let source = "globalThis.v = document.createElement('audio'); v.load(); v.networkState";
    assert_eq!(eval(&mut page, source), "3");
    assert_eq!(eval(&mut page, "v.networkState"), "0");
}

#[test]
fn playback_rate_reflects_what_was_set() {
    let mut page = page();
    let source = "const a = new Audio(); [0, -3, 100].map(r => (a.playbackRate = r, a.playbackRate)).join()";
    assert_eq!(eval(&mut page, source), "0,-3,100");
}

#[test]
fn a_track_loads_after_the_script_and_keeps_cue_addition_order() {
    let (wake, ready) = mpsc::sync_channel(1);
    let mut page = page_with_config(RuntimeConfig {
        wake: Some(Arc::new(move || { let _ = wake.try_send(()); })),
        ..RuntimeConfig::default()
    });
    let source = "const video = document.body.appendChild(document.createElement('video'));
        globalThis.t = document.createElement('track');
        globalThis.loads = [];
        t.addEventListener('load', () => loads.push(t.readyState));
        t.src = 'data:text/vtt,WEBVTT%0A%0ANOTE x%0A00:00.000 --> 00:01.000%0Aa';
        t.default = true; video.appendChild(t);
        const list = video.textTracks.length;
        const added = video.addTextTrack('subtitles');
        for (const text of ['1', '2', '3']) added.addCue(new VTTCue(2, 5, text));
        added.cues[0].startTime = 4;
        const retimed = Array.from(added.cues, c => c.text).join('');
        added.cues[2].startTime = 2;
        added.cues[0] = 'ignored';
        [list, t.readyState, HTMLTrackElement.NONE, retimed, Array.from(added.cues, c => c.text).join('')].join()";
    assert_eq!(eval(&mut page, source), "1,0,0,231,123");
    // Navigation has finished. The track's fetch wakes the page separately.
    let deadline = Instant::now() + WAIT;
    while eval(&mut page, "t.readyState") == "1" {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero() && ready.recv_timeout(left).is_ok(), "track fetch did not finish");
        page.poll(&mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut page, "[t.readyState, t.track.mode, t.track.cues.length].join()"), "2,showing,1");
    assert_eq!(eval(&mut page, "loads.join()"), "2");
}
