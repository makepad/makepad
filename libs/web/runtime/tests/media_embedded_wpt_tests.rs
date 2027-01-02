//! HTML media element, `<img>` source selection and MSE behaviour from web-platform-tests.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::media::{
    CodecCapability, MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoHandle,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::Duration;

/// Claims every codec and decodes nothing: element state comes from the demuxer alone.
struct Demuxed;

impl MediaDecodeBackend for Demuxed {
    fn capabilities(&self) -> MediaCodecSupport {
        let video = CodecCapability { supported: true, hardware: false, max_width: 3840, max_height: 2160, ten_bit: false };
        MediaCodecSupport {
            h264: video.clone(), hevc: CodecCapability::default(), vp8: CodecCapability::default(), vp9: video, av1: CodecCapability::default(),
            aac: true, opus: true, vorbis: true, mp3: true, flac: true,
        }
    }
    fn create_session(&self, _: VideoHandle, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Err(MediaDecodeError::Closed)
    }
}

fn session(body: &str) -> PageSession {
    let config = RuntimeConfig { media_backend: Some(Arc::new(Demuxed)), ..RuntimeConfig::default() };
    let mut page = PageSession::new(Size::new(800.0, 600.0), config);
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://media.test/".into(), html: format!("<!DOCTYPE html><body>{body}</body>").into() },
        &mut FixedTextMeasurer,
    );
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "script threw: {value}\n{source}");
            return value;
        }
    }
    panic!("no result for {source}");
}

fn settle(page: &mut PageSession) {
    for _ in 0..20 {
        page.advance_time(Duration::from_millis(16), false, &mut FixedTextMeasurer);
    }
}

#[test]
fn sizes_picks_the_first_matching_source_size() {
    let mut page = session(concat!(
        "<img id=calc srcset='a.png 400w, b.png 800w' sizes='(max-width: 100px) 10px, calc(100vw / 2)'>",
        "<img id=and srcset='a.png 400w, b.png 800w' sizes='(min-width: 1px) and (max-width: 9999px) 700px, 1px'>",
        "<img id=bad srcset='a.png 400w, b.png 800w' sizes='-5px, nonsense, 300px'>",
        "<img id=nbsp srcset='\u{a0}c.png 1x'>",
        "<img id=eof srcset='a.png 400w, b.png 800w' sizes='min(1px, 200vw'>",
    ));
    settle(&mut page);
    let got = eval(&mut page, "['calc', 'and', 'bad', 'nbsp', 'eof'].map(id => document.getElementById(id).currentSrc.slice(19)).join()");
    assert_eq!(got, "a.png,b.png,a.png,%C2%A0c.png,a.png");
}

#[test]
fn source_children_are_tried_in_order() {
    // The unsupported type is skipped unfetched; the second is fetched (and
    // fails whenever the network gets round to it, having no server).
    let mut page = session("");
    eval(&mut page, r#"
        globalThis.log = [];
        const v = globalThis.v = document.createElement('video');
        for (const [src, type] of [['a', 'video/x-nope'], ['b', 'video/mp4']]) {
            const s = document.createElement('source'); s.src = src + '.mp4'; s.type = type;
            s.onerror = () => log.push('error ' + src);
            v.appendChild(s);
        }
        v.onloadstart = () => log.push('loadstart');
        v.load();
        log.push(v.networkState + ' ' + v.currentSrc);
    "#);
    settle(&mut page);
    assert_eq!(eval(&mut page, "log.filter(e => e !== 'error b').join('|') + '|' + v.currentSrc.slice(19)"), "3 |loadstart|error a|b.mp4");
}

#[test]
fn element_settings_are_validated_and_survive_load() {
    let mut page = session("<video preload=junk crossorigin=junk></video>");
    let got = eval(&mut page, r#"
        const v = document.querySelector('video'), out = [];
        const threw = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        out.push(v.preload, v.crossOrigin);
        out.push(threw(() => v.volume = 2), threw(() => v.volume = NaN), threw(() => v.defaultPlaybackRate = Infinity));
        v.volume = 0.25; v.defaultPlaybackRate = 2; v.load();
        out.push(v.volume, v.defaultPlaybackRate, v.playbackRate);
        out.join()
    "#);
    assert_eq!(got, "metadata,anonymous,IndexSizeError,TypeError,TypeError,0.25,2,2");
}

#[test]
fn mime_parameters_and_bare_webm_change_type() {
    let mut page = session("");
    let got = eval(&mut page, r#"
        const v = document.createElement('video');
        [v.canPlayType('video/mp4; codecs=""'), v.canPlayType('audio/mp4; codecs="mp4a.67"'),
         v.canPlayType('video/mp4; junk'), MediaSource.isTypeSupported('video/webm')].join()
    "#);
    assert_eq!(got, "maybe,probably,maybe,false");
    eval(&mut page, r#"
        const ms = new MediaSource(), video = document.createElement('video');
        ms.onsourceopen = () => {
            const sb = ms.addSourceBuffer('video/webm; codecs="vp9"');
            try { sb.changeType('video/webm'); globalThis.changed = 'ok'; } catch (e) { globalThis.changed = e.name; }
        };
        video.src = URL.createObjectURL(ms);
    "#);
    settle(&mut page);
    assert_eq!(eval(&mut page, "changed"), "ok");
}

/// Turns the page until `condition` holds, for work that answers from another thread.
fn settle_until(page: &mut PageSession, condition: &str) {
    for _ in 0..500 {
        settle(page);
        if eval(page, &format!("String(!!({condition}))")) == "true" { return; }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat()
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// A fragmented MP4 holding one second of Opus.
fn opus_second() -> Vec<u8> {
    let mut entry = vec![0u8; 28];
    entry[16..18].copy_from_slice(&2u16.to_be_bytes());
    entry[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
    entry.extend(boxed(b"dOps", &[0, 2, 0, 0, 0, 0, 0xbb, 0x80, 0, 0, 0]));
    let stsd = boxed(b"stsd", &[words(&[0, 1]), boxed(b"Opus", &entry)].concat());
    let mut tkhd = words(&[1, 0, 0, 1]);
    tkhd.resize(84, 0);
    let mdhd = boxed(b"mdhd", &words(&[0, 0, 0, 48_000, 0, 0]));
    let hdlr = boxed(b"hdlr", &[&words(&[0, 0])[..], b"soun", &[0; 13]].concat());
    let mdia = boxed(b"mdia", &[mdhd, hdlr, boxed(b"minf", &boxed(b"stbl", &stsd))].concat());
    let trak = boxed(b"trak", &[boxed(b"tkhd", &tkhd), mdia].concat());
    let mut mvhd = words(&[0, 0, 0, 1000, 1000]);
    mvhd.resize(100, 0);
    let mvex = boxed(b"mvex", &boxed(b"trex", &words(&[0, 1, 1, 960, 0, 0])));
    let init = [boxed(b"ftyp", b"iso5\0\0\0\x01iso5"), boxed(b"moov", &[boxed(b"mvhd", &mvhd), trak, mvex].concat())].concat();
    const SAMPLES: u32 = 50;
    let moof = |data_offset: u32| {
        let mut run = words(&[0x0000_0201, SAMPLES, data_offset]);
        run.extend(words(&[4; SAMPLES as usize]));
        let traf = [boxed(b"tfhd", &words(&[0x0002_0000, 1])), boxed(b"tfdt", &words(&[0, 0])), boxed(b"trun", &run)].concat();
        boxed(b"moof", &[boxed(b"mfhd", &words(&[0, 1])), boxed(b"traf", &traf)].concat())
    };
    let offset = moof(0).len() as u32 + 8;
    [init, moof(offset), boxed(b"mdat", &[0xfc; 4 * SAMPLES as usize])].concat()
}

#[test]
fn autoplay_starts_once_enough_data_unless_paused() {
    let mut page = session("<video id=auto autoplay muted></video><video id=held autoplay muted></video>");
    let bytes = opus_second().iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    eval(&mut page, &format!(r#"
        globalThis.log = [];
        for (const v of document.querySelectorAll('video')) {{
            for (const type of ['play', 'playing']) v.addEventListener(type, () => log.push(v.id + ' ' + type));
            const ms = new MediaSource();
            ms.onsourceopen = () => {{
                const sb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
                sb.onupdateend = () => ms.endOfStream();
                sb.appendBuffer(new Uint8Array([{bytes}]));
            }};
            v.src = URL.createObjectURL(ms);
        }}
        document.getElementById('held').pause();
    "#));
    settle(&mut page);
    let got = eval(&mut page, "[...document.querySelectorAll('video')].map(v => v.readyState + ' ' + v.paused).join() + '|' + log.join()");
    assert_eq!(got, "4 false,4 true|auto play,auto playing");
}

#[test]
fn managed_source_streams_until_everything_is_buffered() {
    let mut page = session("<video></video>");
    let bytes = opus_second().iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    eval(&mut page, &format!(r#"
        globalThis.log = [];
        const ms = new ManagedMediaSource();
        ms.onstartstreaming = e => log.push(e.type + ' ' + e.isTrusted + ' ' + ms.streaming);
        ms.onendstreaming = e => log.push(e.type + ' ' + ms.streaming);
        ms.onsourceopen = () => {{
            const sb = ms.addSourceBuffer('audio/mp4; codecs="opus"');
            log.push((sb instanceof ManagedSourceBuffer) + ' ' + (ms instanceof MediaSource));
            sb.onbufferedchange = e => {{
                log.push((e instanceof BufferedChangeEvent) + ' +' + e.addedRanges.length + ' -' + e.removedRanges.length);
                if (e.addedRanges.length) setTimeout(() => sb.remove(0, Infinity));
            }};
            sb.appendBuffer(new Uint8Array([{bytes}]));
        }};
        document.querySelector('video').src = URL.createObjectURL(ms);
    "#));
    settle(&mut page);
    assert_eq!(
        eval(&mut page, "log.join()"),
        "startstreaming true true,true true,true +1 -0,endstreaming false,true +0 -1,startstreaming true true"
    );
}

#[test]
fn an_object_url_revoked_after_src_still_opens() {
    let mut page = session("<video></video>");
    eval(&mut page, r#"
        const ms = new MediaSource(), url = URL.createObjectURL(ms);
        ms.onsourceopen = () => { globalThis.opened = true; };
        document.querySelector('video').src = url;
        URL.revokeObjectURL(url);
    "#);
    settle(&mut page);
    assert_eq!(eval(&mut page, "String(globalThis.opened)"), "true");
}

#[test]
fn text_tracks_hold_cues_from_script_and_webvtt() {
    let mut page = session("<video id=v><track default src='data:text/vtt,WEBVTT%0A%0Afirst%0A00:00.000 --> 00:02.000 align:start line:40%25%0AHi <b>there</b>%0A'></video>");
    settle_until(&mut page, "document.querySelector('track').readyState === 2");
    let got = eval(&mut page, r#"
        const v = document.getElementById('v'), t = document.querySelector('track'), c = t.track.cues[0];
        const own = v.addTextTrack('captions', 'Mine', 'en');
        own.addCue(new VTTCue(5, 6, 'late'));
        own.addCue(new VTTCue(1, 2, 'early'));
        [t.readyState, t.kind, t.track.mode, c.id, c.endTime, c.align, c.line, c.snapToLines, c.getCueAsHTML().textContent,
         v.textTracks.length, v.textTracks[1] === own, own.mode, own.cues[0].text].join()
    "#);
    assert_eq!(got, "2,subtitles,showing,first,2,start,40,false,Hi there,2,true,hidden,early");
}

#[test]
fn cues_become_active_once_playback_begins() {
    let mut page = session("<video id=v></video>");
    eval(&mut page, r#"
        globalThis.log = [];
        const v = document.getElementById('v'), t = v.addTextTrack('captions');
        Object.defineProperty(v, 'readyState', { value: 4 });
        t.oncuechange = () => log.push(t.activeCues.length);
        t.addCue(new VTTCue(0, 2, 'x'));
        setTimeout(() => { log.push('play'); v.dispatchEvent(new Event('play')); }, 0);
    "#);
    settle_until(&mut page, "log.length > 1");
    assert_eq!(eval(&mut page, "log.join()"), "play,1");
}

#[test]
fn a_track_built_by_script_loads_once_it_is_in_a_media_element() {
    let mut page = session("");
    eval(&mut page, r#"
        globalThis.log = [];
        const v = document.createElement('video'), t = document.createElement('track');
        t.onload = e => log.push('load ' + e.isTrusted + ' ' + t.track.cues.length);
        t.src = 'data:text/vtt,WEBVTT%0A%0A00:00.000 --> 00:01.000%0Ax';
        t.default = true;
        v.appendChild(t);
    "#);
    settle_until(&mut page, "log.length");
    assert_eq!(eval(&mut page, "log.join()"), "load true 1");
}

#[test]
fn cue_lists_stay_in_time_order() {
    let mut page = session("<video></video>");
    let got = eval(&mut page, r#"
        const t = document.querySelector('video').addTextTrack('metadata');
        for (const [start, end, name] of [[5, 6, 'c'], [1, 2, 'b'], [1, 3, 'a'], [9, 10, 'd']]) t.addCue(new VTTCue(start, end, name));
        t.cues[3].startTime = 0;
        t.removeCue(t.cues[2]);
        [t.cues.length, ...Array.from(t.cues, c => c.text), t.activeCues.length].join()
    "#);
    assert_eq!(got, "3,d,a,c,0");
}

#[test]
fn svg_images_without_natural_dimensions_take_the_default_size() {
    let svg = |attrs: &str| format!("src=\"data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' {attrs}></svg>\"");
    let mut page = session(&format!(
        "<img {}><img {}><img {}><img srcset=\"data:image/svg+xml,<svg%20xmlns='http://www.w3.org/2000/svg'%20width='60'></svg> 2x\">",
        svg(""), svg("viewBox='0 0 600 200'"), svg("height='60' viewBox='0 0 600 200'"),
    ));
    settle(&mut page);
    let got = eval(&mut page, "Array.from(document.images, i => i.naturalWidth + 'x' + i.naturalHeight).join()");
    assert_eq!(got, "300x150,300x100,180x60,30x150");
}

#[test]
fn image_data_updates_on_relevant_mutations() {
    let pixel = "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='2' height='2'></svg>";
    let mut page = session(&format!(
        "<img id=a src=\"{pixel}\"><picture><img id=b src=\"{pixel}\"></picture><img id=c src=\"{pixel}\">",
    ));
    settle(&mut page);
    eval(&mut page, r#"
        globalThis.log = [];
        for (const i of document.images) i.onload = () => log.push(i.id);
        const a = document.getElementById('a'), b = document.getElementById('b'), c = document.getElementById('c');
        a.src = a.getAttribute('src');
        b.parentNode.insertBefore(document.createElement('source'), b);
        c.alt = 'x';
        c.removeAttribute('crossorigin');
    "#);
    settle(&mut page);
    assert_eq!(eval(&mut page, "log.sort().join()"), "a,b");
}

#[test]
fn image_map_areas_are_hit() {
    let pixel = "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='300' height='300'></svg>";
    let mut page = session(&format!(
        "<style>body{{margin:0}}</style><img id=i usemap='#m' src=\"{pixel}\"><map name=m>\
<area id=rect coords='10,10,2,2'><area id=circle shape=CIRC coords='50;50;10'><area id=poly shape=poly coords='100 100 120 100 100 120 7'></map>",
    ));
    settle(&mut page);
    let got = eval(&mut page, "[[3, 3], [50, 45], [105, 105], [200, 200]].map(([x, y]) => document.elementFromPoint(x, y).id).join()");
    assert_eq!(got, "rect,circle,poly,i");
    assert_eq!(eval(&mut page, "document.getElementById('i').useMap"), "#m");
}

#[test]
fn zero_slot_and_negative_calc_sizes() {
    let mut page = session(concat!(
        "<img id=calc srcset='a.png 50w, b.png 51w' sizes='min(-100px, 1px)'>",
        "<img id=not srcset='a.png 50w, b.png 51w' sizes='not print 100vw, 1px'>",
    ));
    settle(&mut page);
    assert_eq!(eval(&mut page, "['calc', 'not'].map(id => document.getElementById(id).currentSrc.slice(19)).join()"), "a.png,a.png");
}

#[test]
fn a_click_on_an_image_map_reaches_the_area() {
    let pixel = "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='300' height='300'></svg>";
    let mut page = session(&format!(
        "<style>body{{margin:0}}</style><img usemap='#m' src=\"{pixel}\"><map id=m><area id=a coords='0,0,100,100'></map>",
    ));
    settle(&mut page);
    eval(&mut page, "globalThis.log = []; addEventListener('click', e => log.push(e.target.id || e.target.tagName), true)");
    for (x, y) in [(50.0, 50.0), (200.0, 200.0)] {
        for event in [
            WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 },
            WebInputEvent::MouseUp { x, y, button: 0 },
        ] {
            page.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
        }
    }
    assert_eq!(eval(&mut page, "log.join()"), "a,IMG");
}

#[test]
fn elements_have_their_html_interfaces() {
    let mut page = session("");
    let got = eval(&mut page, "['menu', 'picture', 'marquee', 'basefont', 'bgsound', 'isindex', 'spacer'].map(t => document.createElement(t).constructor.name).join()");
    assert_eq!(got, "HTMLMenuElement,HTMLPictureElement,HTMLMarqueeElement,HTMLElement,HTMLUnknownElement,HTMLUnknownElement,HTMLUnknownElement");
}

#[test]
fn fitted_source_sizes_follow_each_candidate_shape() {
    let mut page = session(concat!(
        "<img id=contain srcset='a.png 50w 50h, b.png 51w 51h' sizes='contain 10px 1000px'>",
        "<img id=cover srcset='a.png 50w 50h, b.png 51w 51h' sizes='cover 10px calc(500px + 500px)'>",
        "<img id=attrs width=1 height=1 srcset='a.png 50w, b.png 51w' sizes='cover 10px 1000px'>",
        "<img id=bare srcset='a.png 50w, b.png 51w' sizes='cover 10px 1000px'>",
        "<img id=bad srcset='a.png 50w 1h, b.png 51w 1h' sizes='contain 1000px, 1px'>",
        "<picture><source srcset='a.png 50w, b.png 800w'><img id=shared sizes='10px'></picture>",
    ));
    settle(&mut page);
    assert_eq!(eval(&mut page, r#"['contain','cover','attrs','bare','bad','shared']
        .map(id => document.getElementById(id).currentSrc.slice(-5)).join()"#),
        "a.png,b.png,b.png,a.png,a.png,a.png");
}

#[test]
fn image_map_areas_reflect_their_shape() {
    let mut page = session(concat!(
        "<style>body{margin:0}img{display:block}</style><img width=100 height=100 usemap=#m>",
        "<map name=m><area id=a href='https://a.test/'></map>",
    ));
    settle(&mut page);
    assert_eq!(eval(&mut page, r#"var a = document.getElementById('a');
        a.shape = 'circle'; a.coords = '20,20,10'; a.noHref = false;
        var hit = () => document.elementFromPoint(20, 20).localName;
        var out = [a.getAttribute('coords'), hit()];
        a.coords = '60,60,5'; out.push(hit());
        Object.defineProperty(a, 'href', {value: 'other'}); out.push(String(a));
        a.shape = 'poly'; a.coords = '10,10,30,10,10,30'; out.push(document.elementFromPoint(20, 20).localName);
        try { HTMLAreaElement.prototype.toString.call(document.body) } catch (e) { out.push(e.name) }
        out.join('|')"#), "20,20,10|area|img|https://a.test/|area|TypeError");
}
