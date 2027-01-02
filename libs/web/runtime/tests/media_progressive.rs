#![forbid(unsafe_code)]
//! Probe, tail index and seek through the real page fetch pool.
#[path = "media_progressive/fixture.rs"]
mod fixture;

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::ops::Range;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

struct RangeServer {
    file: Vec<u8>,
    reads: Arc<Mutex<Vec<Range<usize>>>>,
    reply: Reply,
}

#[derive(Clone, Copy)]
enum Reply { Partial, Mislabeled, Whole(&'static str) }

impl NetTransport for RangeServer {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        assert_eq!(req.url.path(), "/movie.mp4");
        let range = req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("range"))
            .expect("media must not fall back to a whole file request").1.strip_prefix("bytes=").unwrap();
        let (first, last) = range.split_once('-').unwrap();
        let start = first.parse::<usize>().unwrap();
        let end = (last.parse::<usize>().unwrap() + 1).min(self.file.len());
        self.reads.lock().unwrap().push(start..end);
        if let Reply::Whole(support) = self.reply {
            let mut response = RawHttpResponse::new(200, self.file.clone());
            response.headers = vec![
                ("Content-Type".into(), "video/mp4".into()),
                ("Accept-Ranges".into(), support.into()),
            ];
            return Ok(response);
        }
        let mut response = RawHttpResponse::new(206, self.file[start..end].to_vec());
        response.headers = vec![
            ("Content-Type".into(), "video/mp4".into()),
            ("Accept-Ranges".into(), "bytes".into()),
            ("Content-Range".into(), format!("bytes {}-{}/{}", start + usize::from(matches!(self.reply, Reply::Mislabeled)), end - 1, self.file.len()).into()),
        ];
        Ok(response)
    }
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "eval threw: {value}");
            Some(value)
        }
        _ => None,
    }).unwrap()
}

fn load(server: RangeServer) -> (PageSession, mpsc::Receiver<()>) {
    let (wake, rx) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        audio_autoplay: makepad_web_types::AudioAutoplayPolicy::Allow,
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, server);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://media.test/".into(),
        html: "<video id=v src=/movie.mp4 muted></video><script>window.movie=document.querySelector('video')</script>".into(),
    }, &mut FixedTextMeasurer);
    (page, rx)
}

fn await_media(page: &mut PageSession, wake: &mpsc::Receiver<()>, ready: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        page.poll(&mut FixedTextMeasurer);
        if eval(page, ready) == "true" { return; }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero() && wake.recv_timeout(remaining).is_ok(), "media did not settle: {}",
            eval(page, "[movie.error?.message,movie.readyState,movie.networkState,movie.currentTime,movie.duration].join()"));
    }
}

#[test]
fn tail_indexed_avc_aac_starts_and_seeks_without_reading_the_file() {
    let file = fixture::indexed_mp4(750);
    let len = file.len();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let (mut page, wake) = load(RangeServer { file, reads: reads.clone(), reply: Reply::Partial });
    await_media(&mut page, &wake, "movie.readyState >= 3 && movie.networkState === 1");
    assert_eq!(eval(&mut page, "[movie.duration,movie.videoWidth,movie.audioTracks.length,movie.videoTracks.length].join()"), "32,64,1,1");
    assert_eq!(eval(&mut page, "movie.buffered.start(0) === 0 && movie.buffered.end(0) < 1"), "true");
    let before = reads.lock().unwrap().clone();
    assert!(before.len() >= 2 && before[0].start == 0 && before[1].start > 3 * len / 4);
    let fetched_before_play: usize = before.iter().map(|r| r.len()).sum();
    assert!(fetched_before_play > 0 && fetched_before_play < len / 4);
    eval(&mut page, "movie.play(); movie.currentTime = 24; 1");
    await_media(&mut page, &wake, "!movie.seeking && movie.currentTime >= 24 && movie.readyState >= 3");
    assert_eq!(eval(&mut page, "movie.buffered.start(0) <= 24 && movie.buffered.start(0) > 23.95 && movie.buffered.end(0) > 24"), "true");
    let ranges = reads.lock().unwrap().clone();
    assert!(ranges[before.len()..].iter().all(|r| r.start > len / 2));
    let fetched: usize = ranges.iter().map(|r| r.len()).sum();
    assert!(fetched > fetched_before_play && fetched < len / 2);
    println!("file_bytes={len} fetched_before_play={fetched_before_play} fetched_after_seek={fetched} requests={ranges:?}");
}

#[test]
fn a_mislabeled_range_fails_without_retrying_a_full_download() {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let (mut page, wake) = load(RangeServer { file: fixture::indexed_mp4(4), reads: reads.clone(), reply: Reply::Mislabeled });
    await_media(&mut page, &wake, "movie.error?.code === 4");
    assert_eq!(reads.lock().unwrap().len(), 1);
    assert_eq!(eval(&mut page, "movie.readyState"), "0");
}

#[test]
fn whole_response_only_accepted_without_range_support() {
    for (support, ready) in [("none", "movie.readyState === 4"), ("bytes", "movie.error?.code === 4")] {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let (mut page, wake) = load(RangeServer {
            file: fixture::indexed_mp4(4), reads: reads.clone(), reply: Reply::Whole(support),
        });
        await_media(&mut page, &wake, ready);
        assert_eq!(reads.lock().unwrap().len(), 1);
    }
}
