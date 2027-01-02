#![forbid(unsafe_code)]
//! Pages on their sites' threads: moving between sites, busy and broken sites, closing tabs.

use super::tests::wait_for;
use super::*;
use crate::webview::{WebView, WebViewAction};
use makepad_web_runtime::{DevToolsDomSnapshot, FaviconImage, ResourceOp, RuntimeEvent, SiteError, SiteEvent, SiteReply};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Instant;

/// A presenting end the page has withdrawn.
struct Withdrawn;

impl wt::media::VideoSurfaceSource for Withdrawn {
    fn take_due(&mut self, _: u64, _: Option<wt::media::AudioClockSnapshot>)
        -> Option<(wt::media::VideoFrameStamp, Arc<wt::media::VideoFrameSurface>)> { None }
    fn presented(&mut self, _: wt::media::VideoPresentedMeta) {}
    fn retired(&self) -> bool { true }
}

#[test]
fn a_withdrawn_video_source_needs_neither_a_wakeup_nor_a_site_render() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://video.test/", "<body>idle</body>");
        let native = view.native.as_mut().unwrap();
        assert!(!native.has_pending_raf(&view.native_surface));
        let cycle = native.render_cycle;
        // A source can be withdrawn between the UI wake and the actual tick.
        native.tabs.get_mut(&id).unwrap().video_sources.insert(wt::VideoHandle(1), Box::new(Withdrawn));
        assert!(!native.has_pending_raf(&view.native_surface));
        assert_eq!(native.next_video_due(), None);
        native.render_frame(cx, &mut view.native_surface, 1);
        assert_eq!(native.render_cycle, cycle);
        assert!(native.tabs[&id].video_sources.is_empty(), "the withdrawn source was pruned");
        assert!(!native.has_pending_raf(&view.native_surface));
    });
}

#[test]
fn a_busy_site_wakes_the_display_only_after_acknowledging_the_outstanding_cycle() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://animation.test/", "<body>ready</body>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.tabs.get_mut(&id).unwrap().needs_raf = true;
        assert!(native.has_pending_raf(surface));
        let epoch = surface.compositor().current_nav_epoch;
        surface.compositor_mut().in_flight_cycle = Some((4, Instant::now()));
        assert!(!native.has_pending_raf(surface));
        surface.compositor_mut().on_render_ack(epoch, 3);
        assert!(!native.has_pending_raf(surface));
        surface.compositor_mut().on_render_ack(epoch, 4);
        assert!(native.has_pending_raf(surface));
    });
}

#[test]
fn display_ticks_during_a_busy_turn_coalesce_until_the_matching_ack() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://animation.test/", "<body>ready</body>");
        let native = view.native.as_mut().unwrap();
        native.settle_each_turn = false;
        let surface = &mut view.native_surface;
        let epoch = surface.compositor().current_nav_epoch;
        let key = native.tabs[&id].site_key.clone();
        let tab_id = native.tabs[&id].wire_id;
        native.tabs.get_mut(&id).unwrap().needs_raf = true;
        native.render_frame(cx, surface, 10);
        let first = native.render_cycle;
        native.render_frame(cx, surface, 20);
        native.render_frame(cx, surface, 30);
        surface.compositor_mut().on_render_ack(epoch, first - 1);
        native.resume_render(cx, surface);
        assert_eq!(native.render_cycle, first);
        surface.compositor_mut().on_render_ack(epoch, first);
        native.resume_render(cx, surface);
        assert_eq!((native.render_cycle, native.last_vsync_ns), (first + 1, 30));
        surface.compositor_mut().on_render_ack(epoch, first + 1);
        native.resume_render(cx, surface);
        assert_eq!(native.render_cycle, first + 1, "the two ticks buy just one cycle");

        native.render_frame(cx, surface, 40);
        native.render_frame(cx, surface, 50);
        surface.compositor_mut().on_render_ack(epoch, first + 2);
        native.site_event(cx, surface, &key, SiteEvent::NeedsRender { tab_id, has_raf: false, next_wakeup_ms: None });
        native.resume_render(cx, surface);
        assert_eq!(native.render_cycle, first + 2, "the page stopped requesting frames");
    });
}

#[test]
fn video_selects_the_picture_for_its_reported_display_time() {
    use wt::media::{AudioClockSnapshot, VideoFrameBacking, VideoFrameStamp, VideoFrameSurface, VideoPixelLayout,
        VideoPresentedMeta, VideoSurfaceSource};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Clock(Arc<AtomicBool>);
    impl VideoSurfaceSource for Clock {
        fn take_due(&mut self, time: u64, _: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
            let stamp = VideoFrameStamp { placement_id: 1, load_gen: 1, seek_gen: 1, config_gen: 1, presentation_id: 1 };
            Some((stamp, Arc::new(VideoFrameSurface {
                frame_id: 1, pts_ns: time as i64, duration_ns: 1, width: 2, height: 2, orientation: Default::default(),
                layout: VideoPixelLayout::CpuNv12, color: Default::default(),
                backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])), lease: None,
            })))
        }
        fn presented(&mut self, meta: VideoPresentedMeta) {
            assert_eq!(meta.expected_display_host_ns, meta.media_time_ns as u64);
            assert!(meta.expected_display_host_ns > meta.presented_host_ns);
            self.0.store(true, Ordering::Relaxed);
        }
    }
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://video.test/", "<body>idle</body>");
        let native = view.native.as_mut().unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        native.tabs.get_mut(&id).unwrap().video_sources.insert(wt::VideoHandle(1), Box::new(Clock(seen.clone())));
        native.render_frame(cx, &mut view.native_surface, 1);
        assert!(seen.load(Ordering::Relaxed));
    });
}

#[test]
fn a_video_source_advances_on_display_ticks_while_the_site_is_idle() {
    use makepad_web_media_host::sink::{SinkWakes, VideoSurface};
    use wt::media::{SinkClockMode, VideoFrameBacking, VideoFrameStamp, VideoFrameSurface, VideoPixelLayout, VideoSurfaceControl, VideoSurfaceSink};
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://video.test/", "<body>idle</body>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let cycle = native.render_cycle;
        let handle = wt::VideoHandle(1);
        let playback = VideoFrameStamp { placement_id: 1, load_gen: 1, seek_gen: 1, config_gen: 1, presentation_id: 0 };
        let VideoSurface { mut sink, source, mut control } = VideoSurface::new(playback, SinkClockMode::Live, SinkWakes::none());
        native.tabs.get_mut(&id).unwrap().video_sources.insert(handle, Box::new(source));
        assert_eq!(native.next_video_due(), None, "nothing decoded yet");
        // The decoder keeps publishing while the site runs one long task and renders nothing.
        for i in 0..6u64 {
            let picture = VideoFrameSurface {
                frame_id: 100 + i, pts_ns: i as i64 * 40_000_000, duration_ns: 40_000_000, width: 2, height: 2,
                orientation: Default::default(), layout: VideoPixelLayout::CpuNv12, color: Default::default(),
                backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])), lease: None,
            };
            sink.publish(VideoFrameStamp { presentation_id: i, ..playback }, Arc::new(picture)).unwrap();
            assert!(native.next_video_due().is_some(), "a decoded picture asks for a display tick");
            native.render_frame(cx, surface, (i + 1) * 16_666_667);
            assert_eq!(surface.resources().video(handle).map(|v| v.frame_id), Some(100 + i));
            let record = control.presented_after(i).expect("the display reported the handoff");
            assert_eq!((record.stamp.presentation_id, record.presented_frames, record.media_time_ns), (i, i + 1, i as i64 * 40_000_000));
            assert!(record.presented_host_ns <= record.expected_display_host_ns);
        }
        assert_eq!(native.next_video_due(), None);
        assert_eq!(native.render_cycle, cycle, "the site rendered nothing");
        drop(control);
        native.render_frame(cx, surface, 7 * 16_666_667);
        assert!(native.tabs[&id].video_sources.is_empty(), "a source whose page withdrew it is dropped");
    });
}

#[test]
fn an_inactive_video_releases_its_old_queue_without_drawing_or_taking_a_new_picture() {
    use makepad_web_media_host::sink::{SinkWakes, VideoSurface};
    use wt::media::{SinkClockMode, VideoFrameBacking, VideoFrameStamp, VideoFrameSurface, VideoPixelLayout,
        VideoSurfaceControl, VideoSurfaceSink, VideoSurfaceSource};
    with_native(|cx, view| {
        let shown = view.new_tab(cx, "about:blank", true);
        let hidden = view.new_tab(cx, "about:blank", false);
        load(cx, view, hidden, "https://video.test/", "<body>idle</body>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let cycle = native.render_cycle;
        let handle = wt::VideoHandle(1);
        let playback = VideoFrameStamp { placement_id: 1, load_gen: 1, seek_gen: 1, config_gen: 1, presentation_id: 0 };
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(playback, SinkClockMode::Live, SinkWakes::none());
        let picture = |id| Arc::new(VideoFrameSurface {
            frame_id: id, pts_ns: 0, duration_ns: 40_000_000, width: 2, height: 2,
            orientation: Default::default(), layout: VideoPixelLayout::CpuNv12, color: Default::default(),
            backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])), lease: None,
        });
        for i in 0..6 {
            sink.publish(VideoFrameStamp { presentation_id: i, ..playback }, picture(i)).unwrap();
        }
        assert_eq!(sink.credit(), 0);
        assert_eq!(source.next_due_ns(0, None), Some(0), "one pending, five queued");
        let tab = native.tabs.get_mut(&hidden).unwrap();
        tab.video_sources.insert(handle, Box::new(source));
        let key = tab.site_key.clone();
        let idle = SiteEvent::NeedsRender { tab_id: tab.wire_id, has_raf: false, next_wakeup_ms: None };
        control.start(playback, SinkClockMode::Held { media_ns: 0 });
        native.site_event(cx, surface, &key, idle.clone());
        assert_eq!(control.counts().discarded, 6);
        assert_eq!(sink.credit(), 6);
        sink.publish(playback, picture(7)).unwrap();
        native.site_event(cx, surface, &key, idle);
        let tab = native.tabs.get_mut(&hidden).unwrap();
        assert!(tab.resources.video(handle).is_none());
        assert_eq!(tab.video_sources.get_mut(&handle).unwrap().take_due(0, None).unwrap().1.frame_id, 7);
        assert_eq!(control.counts().presented, 0);
        assert_eq!(native.active, Some(shown));
        assert_eq!(native.render_cycle, cycle);
    });
}

#[test]
fn sites_browse_under_the_browsers_own_name() {
    with_native(|_, view| {
        let services = view.native.as_ref().unwrap().services();
        let profile = services.config.client_profile();
        assert_eq!(profile.wire_profile, makepad_web_net::WireProfile::ChromiumMacOs);
        assert_eq!(services.config.effective_user_agent(), makepad_web_net::BROWSER_USER_AGENT);
        assert!(profile.ua_client_hints.is_some() && profile.send_fetch_metadata);
    });
}

#[test]
fn replacing_a_document_forgets_its_video_sources() {
    let mut tab = NativeTab::new();
    tab.video_sources.insert(wt::VideoHandle(1), Box::new(Withdrawn));
    tab.reset_document();
    assert!(tab.video_sources.is_empty());
}

#[test]
fn opacity_commit_reuses_the_shown_list_until_its_base_changes() {
    use makepad_web_runtime::CommittedFrame;
    use wt::DisplayItem::*;
    with_native(|cx, view| {
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let id = TabId(1);
        native.tabs.insert(id, NativeTab::new());
        native.show(cx, surface, Some(id));
        let viewport = wt::Size::new(80., 60.);
        let rect = wt::Rect::new(0., 0., 30., 20.);
        let radii = wt::BorderRadii::ZERO;
        let mut items = vec![PushClip { rect, radii }, PushOpacity(0.2)];
        items.extend(vec![FillRect { rect, radii, color: wt::Color::BLACK }; 256]);
        items.extend([PopOpacity, PopClip]);
        let base = Arc::new(wt::DisplayList { viewport, items, ..Default::default() });
        let frame = |rev, opacity| CommittedFrame {
            frame_rev: rev, structure_gen: rev, nav_epoch: 1, viewport, dpi: 1.,
            display_list: base.clone(), opacity, ..Default::default()
        };
        assert!(native.show_frame(cx, surface, id, frame(1, vec![])));
        let first = Rc::as_ptr(surface.display_list().unwrap());
        assert!(!surface.patch_display_list_opacity(cx, 1, 1., &[(1, 0.4), (0, 0.9)]));
        assert_eq!(surface.display_list().unwrap().items[1], PushOpacity(0.2), "a clip invalidates the whole patch");
        // Revision two was skipped by the compositor.
        assert!(native.show_frame(cx, surface, id, frame(3, vec![(1, 0.6)])));
        assert_eq!(first, Rc::as_ptr(surface.display_list().unwrap()));
        assert_eq!(surface.spatial_reuse_count(), 1);
        assert!(!native.show_frame(cx, surface, id, frame(2, vec![(1, 0.4)])));
        assert_eq!(surface.display_list().unwrap().items[1], PushOpacity(0.6));
        assert_eq!(base.items[1], PushOpacity(0.2));

        native.set_zoom(cx, surface, id, 2.);
        assert_eq!(surface.display_list().unwrap().items[2], PushOpacity(0.6));
        let zoomed = Rc::as_ptr(surface.display_list().unwrap());
        assert!(native.show_frame(cx, surface, id, frame(4, vec![(1, 0.8)])));
        assert_eq!(zoomed, Rc::as_ptr(surface.display_list().unwrap()));
        assert_eq!(surface.display_list().unwrap().items[2], PushOpacity(0.8));
        native.show(cx, surface, None);
        assert!(native.show_frame(cx, surface, id, frame(5, vec![(1, 0.3)])));
        native.show(cx, surface, Some(id));
        assert_eq!(surface.display_list().unwrap().items[2], PushOpacity(0.3));

        let before = surface.spatial_reuse_count();
        let mut clipped = frame(6, vec![]);
        let clip = PushClip { rect: wt::Rect { x: 0.25, ..rect }, radii };
        Arc::make_mut(&mut clipped.display_list).items[0] = clip.clone();
        assert!(native.show_frame(cx, surface, id, clipped));
        assert_eq!(surface.spatial_reuse_count(), before);
        assert_eq!(surface.display_list().unwrap().items[1], clip);
        assert_eq!(surface.display_list().unwrap().items[2], PushOpacity(0.2));
    });
}

/// A page area on the native engine; every site's thread ends with the test.
fn with_native(f: impl FnOnce(&mut Cx, &mut WebView)) {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
        f(cx, view);
        view.shutdown_all(cx);
    }).unwrap();
}

fn load(cx: &mut Cx, view: &mut WebView, id: TabId, base_url: &str, html: &str) {
    let native = view.native.as_mut().unwrap();
    let command = wt::PageCommand::LoadHtml { base_url: base_url.into(), html: html.into() };
    native.command(cx, &mut view.native_surface, id, command);
}

#[test]
fn first_viewport_reaches_startup_scripts_without_a_resize() {
    with_native(|cx, view| {
        view.native.as_mut().unwrap().wait_for_first_viewport();
        let url = "data:text/html,<script>console.log([innerWidth,innerHeight,devicePixelRatio].join('-'))</script>";
        let id = view.new_tab(cx, url, true);
        let other = view.new_tab(cx, "about:blank", false);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.set_zoom(cx, surface, other, 2.);
        native.drain_events(cx, surface);
        assert!(matches!(native.tabs[&id].retry.front(), Some(SiteCommand::PlaceTab { .. })));
        let size = dvec2(1032., 648.);
        native.sync_viewport(cx, surface, size, 2.);
        native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
        assert!(page_logged(native, id, "1032-648-2"), "first script sees the measured page");
        assert_eq!(native.tabs[&other].viewport, Some((516., 324., 4.)));

        // A queued command keeps any subsequent Resize observable before the next drain.
        let tab = native.tabs.get_mut(&id).unwrap();
        tab.retry.push_back(SiteCommand::SetVisible { tab_id: tab.wire_id, visible: true });
        native.sync_viewport(cx, surface, size, 2.);
        assert_eq!(native.tabs[&id].retry.len(), 1);
        native.sync_viewport(cx, surface, size, 1.5);
        native.sync_viewport(cx, surface, size, 1.5);
        assert_eq!(native.tabs[&id].retry.len(), 2);
        assert!(matches!(native.tabs[&id].retry.back(), Some(SiteCommand::Resize { dpi: 1.5, .. })));
    });
}

#[test]
fn input_after_resize_hits_the_new_layout_before_the_frame_arrives() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://resize.test/", r#"
            <style>body{margin:0;height:2500px}#right{margin-left:50vw;height:100px}</style>
            <div id="right"></div><script>
                var hits = [], right = document.getElementById('right');
                right.addEventListener('mousedown', e => hits.push(e.clientX));
                right.addEventListener('wheel', e => { hits.push(e.clientX); e.preventDefault() }, {passive:false});
            </script>"#);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.sync_viewport(cx, surface, dvec2(800., 600.), 1.);
        native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
        native.settle_each_turn = false;
        native.sync_viewport(cx, surface, dvec2(1600., 600.), 1.);
        assert!(native.resize_pending());
        native.input(cx, surface, wt::WebInputEvent::MouseDown { x: 1400., y: 40., button: 0, clicks: 1 });
        native.input(cx, surface, wt::WebInputEvent::MouseUp { x: 1400., y: 40., button: 0 });
        native.wheel_scroll(cx, surface, 1400., 40., 0., 32.);
        assert_eq!(surface.compositor().pending_wheel_seq, 1);
        native.settle_each_turn = true;
        native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
        assert_eq!(ask(cx, native, surface, id, "[innerWidth,hits.join(','),scrollY].join('/')"), "1600/1400,1400/0");
        assert!(!native.resize_pending());
        native.settle_each_turn = false;
        native.sync_viewport(cx, surface, dvec2(1600., 600.), 2.);
        assert!(native.resize_pending(), "resolution media queries can also move wheel targets");
        native.settle_each_turn = true;
        native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
        assert!(!native.resize_pending());
    });
}

#[test]
fn live_resize_reflows_the_scene_and_the_windowed_list_to_the_last_viewport() {
    for scenes in [false, true] {
        with_native(|cx, view| {
            view.native.as_mut().unwrap().scenes = scenes;
            let id = view.new_tab(cx, "about:blank", true);
            load(cx, view, id, "https://resize.test/", r#"
                <style>body{margin:0}main{width:100vw;height:100vh;background:#123456}</style>
                <main id="box"></main><div style="height:2000px"></div>
                <script>
                    var width = 0, height = 0;
                    addEventListener('resize', () => width = innerWidth);
                    new ResizeObserver(entries => height = entries[0].contentRect.height).observe(box);
                </script>"#);
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
            for (w, h) in [(640, 480), (960, 720), (720, 540)] {
                native.settle_each_turn = false;
                for step in (0..60).rev() {
                    native.sync_viewport(cx, surface, dvec2((w - step) as f64, (h - step) as f64), 1.);
                }
                native.settle_each_turn = true;
                native.settle_idle(cx, surface, id, PAGE_TIMEOUT);
                let viewport = wt::Size::new(w as f32, h as f32);
                let dims = ask(cx, native, surface, id, "[innerWidth,innerHeight,width,height,box.offsetWidth,box.offsetHeight].join(',')");
                assert_eq!(dims, format!("{w},{h},{w},{h},{w},{h}"));
                assert_eq!(surface.compositor().committed.as_ref().unwrap().viewport, viewport);
                let list = surface.display_list().unwrap();
                assert_eq!(list.viewport, viewport);
                assert!(list.items.iter().any(|i| matches!(i, wt::DisplayItem::FillRect { rect, color, .. }
                    if *color == wt::Color::rgb(0x12, 0x34, 0x56) && rect.width == viewport.width && rect.height == viewport.height)));
                if scenes {
                    let scene = native.tabs[&id].scene.as_ref().unwrap();
                    assert!(scene.shows());
                    assert_eq!(scene.compositor().culler().scene().viewport, viewport);
                }
            }
        });
    }
}

#[test]
fn first_viewport_falls_back_when_the_drawable_size_is_unknown() {
    with_native(|cx, view| {
        view.native.as_mut().unwrap().wait_for_first_viewport();
        let id = view.new_tab(cx, "about:blank", true);
        let native = view.native.as_mut().unwrap();
        native.sync_viewport(cx, &mut view.native_surface, dvec2(0., f64::NAN), 0.);
        assert_eq!(native.tabs[&id].viewport, Some(FALLBACK_VIEWPORT));
        assert!(native.tabs[&id].retry.is_empty());
    });
}

fn chrome(tab_id: u64, title: &str) -> SiteEvent {
    SiteEvent::ChromeSnapshot { tab_id, url: "https://one.test/".into(), title: title.into(), loading: false,
        can_go_back: false, can_go_forward: false, stats: PageStats::default() }
}

#[test]
fn cross_site_loads_move_the_tab_and_drop_the_old_pages_news() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://one.test/", "<title>one</title>");
        load(cx, view, b, "https://one.test/b", "<p>b</p>");
        let (one, two) = (SiteKey::from_url("https://one.test/"), SiteKey::from_url("https://two.test/"));
        let native = view.native.as_mut().unwrap();
        assert_eq!(native.tabs[&a].site_key, one);
        assert_eq!(native.transports[&one].tabs, HashSet::from([a, b]), "same-site tabs share one thread");
        assert_eq!(native.transports.len(), 1, "the blank pages' own threads ended when their tabs moved");
        let first = native.tabs[&a].wire_id;

        load(cx, view, a, "https://two.test/", "<title>two</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let second = native.tabs[&a].wire_id;
        assert_eq!(native.tabs[&a].site_key, two);
        assert_ne!(second, first, "the moved page has a new wire");
        assert!(!native.wire_to_tab.contains_key(&first), "the old page's wire is gone");
        assert_eq!(native.transports[&one].tabs, HashSet::from([b]), "the other tab stays on its site");
        assert_eq!(native.tabs[&a].chrome.title, "two");
        native.site_event(cx, surface, &one, chrome(first, "late news of the old page"));
        native.site_event(cx, surface, &one, chrome(second, "the right wire from the wrong site"));
        assert_eq!(native.tabs[&a].chrome.title, "two", "news the tab no longer shows is dropped");
        // A page is parked once it has been shown.
        wait_for(cx, native, surface, "the second page's frame", |n| n.tabs[&a].latest_frame.is_some());

        load(cx, view, a, "https://one.test/again", "<title>again</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let third = native.tabs[&a].wire_id;
        assert!(third != first && third != second, "coming back is a new page, never the old wire");
        assert_eq!(native.transports[&one].tabs, HashSet::from([a, b]));
        let left = &native.transports[&two];
        assert!(left.tabs.is_empty() && left.parked_wires == HashSet::from([second]), "the left site's thread keeps only its parked page");
        assert_eq!(native.tabs[&a].chrome.title, "again");
        native.site_event(cx, surface, &one, chrome(first, "the first page, back from the dead"));
        assert_eq!(native.tabs[&a].chrome.title, "again", "an old wire of the same site stays dead");
    });
}

#[test]
fn a_page_stuck_in_script_never_blocks_the_ui_or_other_sites() {
    with_native(|cx, view| {
        let busy = view.new_tab(cx, "about:blank", true);
        let calm = view.new_tab(cx, "about:blank", false);
        load(cx, view, busy, "https://busy.test/", "<p>busy</p>");
        load(cx, view, calm, "https://calm.test/", "<p>needle and needle</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        // An endless script would hold the UI forever if anything here waited on its site.
        native.eval_js(cx, surface, busy, "for (;;) {}".into());
        native.input(cx, surface, wt::WebInputEvent::MouseMove { x: 5., y: 5. });
        native.drain_events(cx, surface);
        native.render_frame(cx, surface, 1);

        // Questions return at once; each page's answer comes with its site's news.
        let answers: Rc<RefCell<Vec<(TabId, Result<SiteReply, SiteError>)>>> = Default::default();
        let ask = |cx: &mut Cx, view: &mut WebView, id: TabId, query: SiteQuery| {
            let answers = answers.clone();
            view.ask(cx, id, query, move |_, _, reply| answers.borrow_mut().push((id, reply)));
        };
        ask(cx, view, busy, SiteQuery::A11yPageState);
        ask(cx, view, calm, SiteQuery::FindInPage { query: "needle".into() });
        assert!(answers.borrow().is_empty(), "nobody waited for a page");
        wait_view(cx, view, "the calm page's answer", |_| !answers.borrow().is_empty());
        let (from, found) = answers.borrow_mut().remove(0);
        assert!(from == calm && matches!(&found, Ok(SiteReply::FindInPage(rects)) if rects.len() == 2), "another site answers: {found:?}");
        assert!(answers.borrow().is_empty(), "the busy page has not answered");

        let native = view.native.as_mut().unwrap();
        native.terminate_site(cx, &mut view.native_surface, busy);
        assert_eq!(native.site_status(busy).as_deref(), Some("Page terminated while unresponsive"));
        assert!(native.query_tab(calm, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the calm site keeps running");
        view.after_native(cx);
        assert!(matches!(answers.borrow_mut().pop(), Some((id, Err(SiteError::Crashed(_)))) if id == busy), "who asked hears the page is gone");
        ask(cx, view, busy, SiteQuery::A11yPageState);
        assert!(matches!(answers.borrow_mut().pop(), Some((_, Err(SiteError::Crashed(_))))), "and at once from then on");
        ask(cx, view, calm, SiteQuery::A11yPageState);
        view.close_tab(cx, calm);
        view.after_native(cx);
        assert_eq!(answers.borrow_mut().pop().map(|(id, reply)| (id, reply.err())), Some((calm, Some(SiteError::Disconnected))),
            "a closed tab answers nothing more");
    });
}

/// Takes the sites' news as the app does until `done` holds.
fn wait_view(cx: &mut Cx, view: &mut WebView, what: &str, done: impl Fn(&WebView) -> bool) {
    let start = Instant::now();
    loop {
        view.native.as_mut().unwrap().drain_events(cx, &mut view.native_surface);
        view.after_native(cx);
        if done(view) { return; }
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn find_and_devtools_follow_the_pages_answers() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://find.test/", "<p id=first>needle</p><p>needle</p><p>needle haystack</p>");
        view.native.as_mut().unwrap().settle_each_turn = false;

        view.find(cx, "needle");
        view.find_step(cx, true);
        view.find_step(cx, true);
        assert_eq!(view.find.label(), "", "the bar is ready for more before the page answers");
        let actions = cx.capture_actions(|cx| wait_view(cx, view, "the matches", |v| !v.find.matches.is_empty()));
        assert_eq!(view.find.label(), "3 / 3", "steps taken meanwhile count");
        assert!(actions.iter().filter_map(|a| a.as_widget_action()).any(|a| matches!(a.cast(), WebViewAction::FindChanged)));
        view.find_step(cx, true);
        assert_eq!(view.find.label(), "1 / 3", "known matches step at once");
        for query in ["h", "ha", "hay"] { view.find(cx, query); }
        wait_view(cx, view, "the newest query", |v| v.find.query == "hay");
        assert_eq!(view.find.label(), "1 / 1");
        view.find(cx, "needle");
        view.find_clear(cx);
        view.native.as_mut().unwrap().settle_tab(cx, &mut view.native_surface, id);
        view.after_native(cx);
        assert_eq!((view.find.label(), view.find.matches.len()), (String::new(), 0), "a closed search stays closed");

        let style = |dom: &DevToolsDomSnapshot| dom.nodes.iter().find(|n| n.id_attr == "first")
            .map(|n| (n.node_id, n.attrs.iter().find(|(k, _)| k == "style").map(|(_, v)| v.clone())));
        assert!(view.devtools_dom_snapshot(cx, 64).is_none(), "a pane shows nothing it has no answer for");
        let actions = cx.capture_actions(|cx| wait_view(cx, view, "the tree", |v| v.native.as_ref().unwrap().replies.is_empty()));
        assert!(actions.iter().filter_map(|a| a.as_widget_action()).any(|a| matches!(a.cast(), WebViewAction::DevToolsChanged)),
            "the pane is told to take up the answer");
        let dom = view.devtools_dom_snapshot(cx, 64).expect("the answer is kept");
        assert!(view.native.as_ref().unwrap().replies.is_empty(), "and not asked for again without news");
        let (node, None) = style(&dom).unwrap() else { panic!("no style yet") };
        view.set_inline_style(cx, node, "color: red;");
        assert!(view.devtools_dom_snapshot(cx, 64).is_none(), "an answer from before an edit is not shown again");
        wait_view(cx, view, "the edited tree", |v| v.native.as_ref().unwrap().replies.is_empty());
        let dom = view.devtools_dom_snapshot(cx, 64).unwrap();
        assert_eq!(style(&dom), Some((node, Some("color: red;".into()))));
    });
}

/// A page left for another site stays parked on its thread: Back and Forward thaw it on its own
/// wire with its realm, and an entry dropped from the history or the tab's close lets it go.
#[test]
fn cross_site_back_and_forward_thaw_parked_pages() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        let (one, two) = ("https://one.test/", "https://two.test/");
        let page = "<script>window.seen = []; onpageshow = e => seen.push(e.persisted)</script>";
        let shown = |n: &NativeBackend| n.tabs[&id].latest_frame.is_some();
        load(cx, view, id, one, &format!("<title>one</title>{page}"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let first = native.tabs[&id].wire_id;
        native.eval_js(cx, surface, id, "window.kept = 41".into());
        wait_for(cx, native, surface, "the first page's frame", shown);
        load(cx, view, id, two, &format!("<title>two</title>{page}"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let second = native.tabs[&id].wire_id;
        wait_for(cx, native, surface, "the second page's frame", shown);
        let (one_key, two_key) = (SiteKey::from_url(one), SiteKey::from_url(two));
        assert_eq!(native.parked_placements().0, 1);
        assert!(native.transports[&one_key].tabs.is_empty() && native.transports[&one_key].parked_wires.contains(&first));
        let shows = |n: &NativeBackend, url: &str| {
            let tab = &n.tabs[&id];
            tab.chrome.url == url && !tab.chrome.loading && tab.history.current().is_some_and(|e| e.url == url)
        };
        native.command(cx, surface, id, wt::PageCommand::Back);
        wait_for(cx, native, surface, "the parked page", |n| shows(n, one));
        assert_eq!(native.tabs[&id].wire_id, first, "thawed on its own wire");
        assert_eq!(ask(cx, native, surface, id, "[window.kept, seen.join()].join()"), "41,false,true");
        assert!(native.transports[&two_key].parked_wires.contains(&second), "the page it left is parked in turn");
        native.command(cx, surface, id, wt::PageCommand::Forward);
        wait_for(cx, native, surface, "the next page", |n| shows(n, two));
        assert_eq!(native.tabs[&id].wire_id, second);
        native.command(cx, surface, id, wt::PageCommand::Back);
        wait_for(cx, native, surface, "the parked page again", |n| shows(n, one));
        // A new entry drops the one ahead of it: its page goes, and its thread with its last page.
        load(cx, view, id, "https://three.test/", "<title>three</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        wait_for(cx, native, surface, "the dropped entry's page let go", |n| !n.transports.contains_key(&two_key));
        assert_eq!(native.parked_placements().0, 1, "only the page left behind stays parked");
        assert!(native.transports[&one_key].parked_wires.contains(&first));
        view.close_tab(cx, id);
        let native = view.native.as_ref().unwrap();
        assert_eq!(native.parked_placements(), (0, 0));
        assert!(!native.transports.contains_key(&one_key), "closing the tab lets its parked pages go");
    });
}

#[test]
fn closing_a_sites_last_tab_retires_its_thread() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://shared.test/a", "<p>a</p>");
        load(cx, view, b, "https://shared.test/b", "<p>b</p>");
        let key = SiteKey::from_url("https://shared.test/");
        let native = view.native.as_mut().unwrap();
        let wire = native.tabs[&a].wire_id;
        let pending = native.alloc_req(a);

        view.close_tab(cx, a);
        let native = view.native.as_ref().unwrap();
        assert!(!native.tabs.contains_key(&a) && !native.wire_to_tab.contains_key(&wire), "the tab and its wire are gone");
        assert!(!native.replies.contains_key(&pending), "its unanswered requests are dropped");
        assert_eq!(native.transports[&key].tabs, HashSet::from([b]), "the site keeps running for its other tab");
        assert!(native.query_tab(b, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        view.close_tab(cx, b);
        assert!(!view.native.as_ref().unwrap().transports.contains_key(&key), "the last tab's close retires the thread");
    });
}

#[test]
fn a_crashed_or_stuck_site_is_contained_and_reload_recovers_it() {
    with_native(|cx, view| {
        let stuck = view.new_tab(cx, "about:blank", true);
        let other = view.new_tab(cx, "about:blank", false);
        load(cx, view, other, "https://safe.test/", "<p>safe</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let key = native.tabs[&stuck].site_key.clone();
        assert!(key.0.starts_with("opaque:"), "a blank page has a thread of its own: {}", key.0);

        native.site_event(cx, surface, &key, SiteEvent::Crashed { tab_id: 0, reason: "test fault".into() });
        assert_eq!(native.site_status(stuck).as_deref(), Some("Page crashed — test fault"));
        assert!(!native.transports.contains_key(&key), "the crashed site's thread is retired");
        assert!(matches!(native.query_tab(stuck, SiteQuery::A11yPageState, PAGE_TIMEOUT), Err(SiteError::Crashed(_))));
        assert!(native.query_tab(other, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the other site keeps running");

        // Reload starts a fresh thread; this one reports a stuck turn quickly.
        native.unresponsive_threshold = Duration::from_millis(200);
        native.command(cx, surface, stuck, wt::PageCommand::Reload);
        assert_eq!(native.site_status(stuck), None, "reload recovers the crashed page");
        assert!(native.query_tab(stuck, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        native.settle_each_turn = false;
        native.eval_js(cx, surface, stuck, "for (;;) {}".into());
        wait_for(cx, native, surface, "the watchdog", |n| n.tabs[&stuck].unresponsive_ms.is_some());
        assert!(native.tabs[&other].unresponsive_ms.is_none(), "other sites are not affected");
        view.after_native(cx);
        let info = view.active_status_info();
        assert_eq!(info.site_status.as_deref(), Some("Page unresponsive — click Stop to terminate"));
        assert!(info.can_stop && !info.loading, "Stop is offered for the stuck page, which is not loading");

        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.command(cx, surface, stuck, wt::PageCommand::Stop);
        assert_eq!(native.site_status(stuck).as_deref(), Some("Page terminated while unresponsive"));
        native.settle_each_turn = true;
        native.command(cx, surface, stuck, wt::PageCommand::Reload);
        assert_eq!(native.site_status(stuck), None);
        assert!(native.query_tab(stuck, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the page runs again");
    });
}

#[test]
fn dead_site_replacement_never_orphans_sibling_tabs_and_retry_blocks_overtaking_queries() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://shared-crash.test/a", "<p>a</p>");
        load(cx, view, b, "https://shared-crash.test/b", "<p>b</p>");
        let key = SiteKey::from_url("https://shared-crash.test/");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;

        // Kill the shared transport before UI drains its Crashed event, then reload tab `a`.
        native.transports[&key].transport.terminate();
        native.command(cx, surface, a, wt::PageCommand::Reload);
        assert_eq!(native.site_status(a), None, "reloaded tab starts on a fresh site transport");
        assert!(native.tabs[&b].crashed.is_some(), "sibling tab is marked crashed instead of orphaned");
        assert!(native.query_tab(a, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        // Reloading the sibling tab recovers it onto the live shared transport cleanly.
        native.command(cx, surface, b, wt::PageCommand::Reload);
        assert_eq!(native.site_status(b), None);
        assert!(native.query_tab(b, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        // A queued command in `tab.retry` blocks queries from overtaking it.
        native.settle_each_turn = false;
        let wire_a = native.tabs[&a].wire_id;
        native.tabs.get_mut(&a).unwrap().retry.push_back(SiteCommand::SetVisible { tab_id: wire_a, visible: true });
        view.ask(cx, a, SiteQuery::A11yPageState, |_, _, reply| assert!(reply.is_ok()));
        let retry = &view.native.as_ref().unwrap().tabs[&a].retry;
        assert!(matches!(retry.iter().collect::<Vec<_>>()[..], [SiteCommand::SetVisible { .. }, SiteCommand::Query { .. }]));
        wait_view(cx, view, "the answer behind the queued command", |v| v.native.as_ref().unwrap().replies.is_empty());
        assert!(view.native.as_ref().unwrap().tabs[&a].retry.is_empty());
    });
}

/// A page of 400 shaded rows, 40 px each, under `head`, shown and settled; its frame must be
/// one the compositor can scroll by itself.
fn scroll_page(cx: &mut Cx, view: &mut WebView, head: &str) -> TabId {
    let id = view.new_tab(cx, "about:blank", true);
    let rows = "<div class=r>row</div>".repeat(400);
    load(cx, view, id, "https://scroll.test/", &format!("<style>body{{margin:0}}.r{{height:40px;background:#eee}}</style>{head}{rows}"));
    view.native.as_mut().unwrap().settle_idle(cx, &mut view.native_surface, id, Duration::from_secs(2));
    let tab = &view.native.as_ref().unwrap().tabs[&id];
    if let Some(scene) = &tab.scene {
        assert!(scene.shows());
        let root = scene.compositor().culler().scene().paint_coverage.iter().find(|c| c.key.scroll_node == 0).unwrap();
        assert!(root.covered.height >= 16000., "the scene covers every row: {root:?}");
        let frame = tab.latest_frame.as_ref().unwrap();
        assert!(frame.non_passive_wheel_rects.is_empty() && frame.nested_scroll_rects.is_empty());
    } else {
        let frame = view.native_surface.compositor().committed.as_ref().map(|f| (f.can_shift_scroll, f.viewport, f.overscan_rect));
        assert!(frame.is_some_and(|(shift, view, rect)| shift && rect.height > view.height), "a shiftable frame wider than its viewport: {frame:?}");
    }
    id
}

/// Exercises the windowed compositor's shift plan, layer slots and overscan.
fn windowed_scroll_page(cx: &mut Cx, view: &mut WebView, head: &str) -> TabId {
    view.native.as_mut().unwrap().scenes = false;
    let id = scroll_page(cx, view, head);
    assert!(view.native.as_ref().unwrap().tabs[&id].scene.is_none());
    id
}

/// The root scroll of the list the surface shows (CSS px at 100%).
fn shown(surface: &WebSurface) -> f32 {
    makepad_web_renderer::web_surface::scroll_offset_of(surface.display_list().unwrap()).y
}

/// Inspect the wheel regions of the compositor that will route the event.
fn listener_rects(native: &NativeBackend, id: TabId, surface: &WebSurface) -> Vec<wt::Rect> {
    let Some(view) = native.tabs[&id].scene.as_ref().filter(|v| v.shows()) else {
        return surface.compositor().committed.as_ref().unwrap().non_passive_wheel_rects.clone();
    };
    let spatial = view.compositor().spatial();
    spatial.scene().wheel_regions.iter().filter(|r| r.handling == wt::WheelHandling::Cancelable)
        .map(|r| makepad_web_paint::projected_bounds(&spatial.space(r.property.transform), r.rect).unwrap()).collect()
}

fn page_logged(native: &NativeBackend, id: TabId, text: &str) -> bool {
    native.tabs[&id].log.iter().any(|e| e.from_page && e.text.as_ref() == text)
}

/// The page's answer to `expr`, logged by its console (the turn settles).
fn ask(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId, expr: &str) -> String {
    let prefix = format!("test reply {} ", native.next_eval + 1);
    native.eval_js(cx, surface, id, format!("console.log('{prefix}'+({expr}))"));
    native.tabs[&id].log.iter().rev().filter(|e| e.from_page)
        .find_map(|e| e.text.strip_prefix(&prefix)).expect("evaluation reply").to_owned()
}

/// Whether the shown list paints a row (a shaded 40 px band) under the viewport's top and
/// bottom edges at the scroll it is shown at: content, read from the list, not its window.
fn paints_viewport(surface: &WebSurface) -> bool {
    let list = surface.display_list().unwrap();
    let top = shown(surface);
    let row_at = |y: f32| list.items.iter().any(|item| matches!(item,
        wt::DisplayItem::FillRect { rect, .. } if rect.height <= 40.0 && rect.y <= y && rect.bottom() > y));
    row_at(top) && row_at(top + list.viewport.height - 1.0)
}

/// Prints p50/p95/p99 of `ticks` in µs.
fn report(what: &str, ticks: &[Duration]) {
    let mut ns: Vec<u128> = ticks.iter().map(|t| t.as_nanos()).collect();
    ns.sort_unstable();
    let at = |p: usize| ns[(ns.len() - 1) * p / 100] as f64 / 1000.0;
    println!("{what}: n={} p50={:.2}us p95={:.2}us p99={:.2}us max={:.2}us", ns.len(), at(50), at(95), at(99), at(100));
}

/// Takes the site's news one event at a time until `done`, checking `each` after every one.
fn pump(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId,
    done: impl Fn(&WebSurface) -> bool, each: impl Fn(&WebSurface)) {
    let (key, start) = (native.tabs[&id].site_key.clone(), Instant::now());
    while !done(surface) {
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for the site");
        native.retry_sends(surface);
        match native.transports.get(&key).and_then(|e| e.transport.try_recv()) {
            Some(event) => { native.site_event(cx, surface, &key, event); each(surface); }
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// While the page's script holds its site for 200 ms (the site answers no question), every
/// 120 Hz wheel moves the shown list at once, in place, the stalled site acknowledging none; a
/// frame the page made before them shows at the compositor's scroll, and the site takes the
/// newest scroll when it is free, the view never moving back. Then 3,500 px more at 120 Hz,
/// with the site refilling, never shows a viewport the list does not paint.
#[test]
fn compositor_scrolls_at_120hz_while_js_blocked_200ms() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        native.eval_js(cx, surface, id, "const t = Date.now(); while (Date.now() - t < 200) {} console.log('unblocked')".into());
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        let probe = native.transports[&key].transport.query_sync(wire, SiteQuery::A11yPageState, Duration::from_millis(30));
        assert!(matches!(probe, Err(SiteError::Timeout)), "the site is held in the script: {probe:?}");
        let (list, mut ticks) = (Rc::as_ptr(surface.display_list().unwrap()), Vec::new());
        let reused = surface.scene_reuse_count();
        for tick in 1..=24u64 {
            let at = Instant::now();
            native.wheel_scroll(cx, surface, 200., 300., 0., 10.);
            ticks.push(at.elapsed());
            native.drain_events(cx, surface);
            let c = surface.compositor();
            assert_eq!((c.latest_scroll_seq, shown(surface), c.committed.as_ref().unwrap().ack_scroll_seq), (tick, 10. * tick as f32, 0),
                "tick {tick} shows at once, the stalled site acknowledging nothing");
        }
        assert!(!page_logged(native, id, "unblocked"), "every wheel ran while the script held the site");
        report("wheel during the 200 ms JS stall", &ticks);
        // The first wheel may compile its code under the JIT; every later one fits a 120 Hz frame.
        let worst = ticks[1..].iter().max().copied().unwrap_or_default();
        assert!(worst < Duration::from_micros(8_333), "each wheel fits a 120 Hz frame: worst {worst:?}");
        assert_eq!(Rc::as_ptr(surface.display_list().unwrap()), list, "the shown list scrolled in place, never copied");
        if native.tabs[&id].scene.is_some() {
            assert_eq!(surface.scene_reuse_count() - reused, 24, "every move reused the visible blocks");
        }
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (24, 0), "all on the compositor");

        // A frame the page committed before the wheels arrives late: shown at 240, not at its own 0.
        let mut late = native.tabs[&id].latest_frame.clone().unwrap();
        (late.scroll_offset, late.display_list) = (wt::Point::ZERO, Arc::new((*late.display_list).clone()));
        native.site_event(cx, surface, &key, SiteEvent::Frame(late));
        assert_eq!(shown(surface), 240., "a late commit never snaps the view back");

        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == 24),
            |s| assert_eq!(shown(s), 240., "the view holds while the site catches up"));
        assert_eq!(surface.compositor().committed.as_ref().unwrap().scroll_offset.y, 240., "the site took the newest scroll");
        native.settle_tab(cx, surface, id);
        assert!(page_logged(native, id, "unblocked"));

        // 3,500 px at 120 Hz, the UI taking the site's news every frame as its loop does.
        let (start, mut ticks) = (Instant::now(), Vec::new());
        for tick in 1..=140u32 {
            let at = Instant::now();
            native.wheel_scroll(cx, surface, 200., 300., 0., 25.);
            ticks.push(at.elapsed());
            native.drain_events(cx, surface);
            assert!(paints_viewport(surface), "tick {tick}: rows under the viewport at {}", shown(surface));
            if let Some(wait) = (start + Duration::from_micros(8_333 * tick as u64)).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        report("wheel during a 3,500 px scroll at 120 Hz", &ticks);
        let c = surface.compositor();
        println!("3,500 px scroll: async={} fallback={} shown={} target={}", c.async_scroll_hits - 24, c.fallback_scroll_hits,
            c.displayed_scroll.y, c.local_scroll.y);
        assert_eq!(c.local_scroll.y, 3740., "every wheel counted");
        let latest = c.latest_scroll_seq;
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == latest), |_| {});
        native.settle_tab(cx, surface, id);
        assert_eq!((shown(surface), surface.compositor().displayed_scroll.y), (3740., 3740.), "the site caught up");
    });
}

/// The page's own `scrollTo` is the truth once its site has taken every scroll the user made;
/// one the user's later wheel overtook never reaches the screen.
#[test]
fn programmatic_window_scroll_to_takes_effect_when_seq_matches() {
    with_native(|cx, view| {
        let id = windowed_scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 200., 300., 0., 120.);
        assert_eq!(surface.compositor().committed.as_ref().unwrap().ack_scroll_seq, 1, "settled: the site took scroll 1");
        native.eval_js(cx, surface, id, "scrollTo(0, 2000)".into());
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (2000., 2000.), "window.scrollTo shows");

        native.settle_each_turn = false;
        native.eval_js(cx, surface, id, "scrollTo(0, 500)".into());
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        assert_eq!(shown(surface), 2040.);
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == 2),
            |s| assert_eq!(shown(s), 2040., "the overtaken scrollTo(0, 500) never shows"));
        assert_eq!(surface.compositor().committed.as_ref().unwrap().scroll_offset.y, 2040.);

        native.settle_each_turn = true;
        native.eval_js(cx, surface, id, "scrollBy(0, -1000)".into());
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (1040., 1040.), "and the page's next scroll shows again");
    });
}

/// A scene names the document scroll it was predicted on. A script moving
/// the same document advances that epoch before the site's next wheel.
#[test]
fn a_script_scroll_retires_predictions_on_the_previous_scene() {
    with_native(|cx, view| {
        view.native.as_mut().unwrap().scenes = true;
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 200., 300., 0., 120.);
        native.eval_js(cx, surface, id, "scrollTo(0, 2000)".into());
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (2000., 2000.));
        native.settle_each_turn = false;
        native.eval_js(cx, surface, id, "scrollTo(0, 500)".into());
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        assert_eq!(shown(surface), 2040., "the moved scene is visible immediately");
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == 2), |_| {});
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (500., 500.));
        native.settle_each_turn = true;
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        assert_eq!(ask(cx, native, surface, id, "scrollY"), "540");
        assert_eq!(shown(surface), 540.);
    });
}

#[test]
fn a_lost_scene_keeps_the_last_frame_until_the_full_scene_is_installed() {
    with_native(|cx, view| {
        view.native.as_mut().unwrap().scenes = true;
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        let tab = &native.tabs[&id];
        let key = tab.site_key.clone();
        let head = tab.scene.as_ref().unwrap().compositor().culler().head();
        let mut frame = tab.latest_frame.as_ref().unwrap().clone();
        let old = surface.display_list().cloned().unwrap();
        assert!(frame.scene_required && !old.items.is_empty());
        let svg = wt::display_list::SvgHandle(1 << 40);
        surface.resources().put_svg(svg, "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>").unwrap();
        frame.frame_rev += 1;
        native.tabs.get_mut(&id).unwrap().deferred_retires.push(ResourceOp::RemoveSvg { handle: svg });
        native.site_event(cx, surface, &key, SiteEvent::Frame(frame.clone()));
        assert!(Rc::ptr_eq(&old, surface.display_list().unwrap()));
        assert!(surface.resources().svg(svg).is_some());
        // A delta that needs the missing base asks the site for a whole scene.
        frame.scene = Some(Arc::new(wt::SceneCommit {
            placement_id: head.placement_id, surface_id: head.surface_id, doc_incarnation: head.doc_incarnation,
            nav_epoch: head.nav_epoch, base_scene_rev: head.scene_rev + 1, new_scene_rev: head.scene_rev + 2,
            resource_rev: head.resource_rev, render_cycle: frame.cycle_id, ack_scroll_seq: frame.ack_scroll_seq,
            ack_wheel_seq: frame.ack_wheel_seq, scroll_epoch: 0,
            delta: wt::SceneDelta::PropertiesOnly { transform_updates: vec![], clip_updates: vec![],
                effect_updates: vec![], scroll_updates: vec![], anim_tracks: None },
        }));
        native.site_event(cx, surface, &key, SiteEvent::Frame(frame));
        assert!(native.tabs[&id].scene_asked);
        assert!(Rc::ptr_eq(&old, surface.display_list().unwrap()));
        assert!(surface.resources().svg(svg).is_some());
        wait_for(cx, native, surface, "scene resynchronization", |n| {
            let tab = &n.tabs[&id];
            !tab.scene_asked && tab.scene.as_ref().is_some_and(|view| view.shows()
                && view.compositor().culler().head().scene_rev > head.scene_rev)
        });
        assert!(surface.resources().svg(svg).is_none());
        assert!(native.tabs[&id].deferred_retires.is_empty());
        assert_eq!(surface.display_list().unwrap().items, old.items);
    });
}

/// A wheel listener may cancel the wheels over its element, so the page gets those:
/// `preventDefault()` keeps the page still; off the element the compositor scrolls the page.
#[test]
fn non_passive_wheel_listener_dispatches_to_site_for_prevent_default() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "<div id=pad style='height:200px'>pad</div><script>
            document.getElementById('pad').addEventListener('wheel', e => { e.preventDefault(); console.log('wheel ' + e.deltaY) });
            </script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let reach: Vec<_> = listener_rects(native, id, surface).iter().map(|r| (r.y, r.height)).collect();
        assert_eq!(reach, vec![(0., 200.)], "the frame marks the listener's reach: its element");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert!(page_logged(native, id, "wheel 40"), "the page's listener got the wheel");
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (0., 0.), "preventDefault() kept the page still");
        native.wheel_scroll(cx, surface, 100., 500., 0., 40.);
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (40., 40.), "off the listener the compositor scrolled the page");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, c.latest_scroll_seq), (1, 1, 1), "only the wheel over the element went to the page");
    });
}

/// The site answers at a quarter of the wheel's rate, and still the shown list covers the
/// viewport on every wheel: the site moves its window once half its margin is used.
#[test]
fn preemptive_overscan_refill_prevents_checkerboarding_during_long_scroll() {
    with_native(|cx, view| {
        let id = windowed_scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        let mut windows = HashSet::new();
        for tick in 1..=120u32 {
            native.wheel_scroll(cx, surface, 200., 300., 0., 60.);
            let c = surface.compositor();
            let frame = c.committed.as_ref().unwrap();
            assert!(frame.covers(c.local_scroll), "tick {tick}: the shown list covers the viewport at {:?}", c.local_scroll);
            assert!(paints_viewport(surface), "tick {tick}: rows under the viewport at {}", shown(surface));
            windows.insert(frame.overscan_rect.y.to_bits());
            if tick % 4 == 0 { native.settle_tab(cx, surface, id); }
        }
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, c.local_scroll.y), (120, 0, 7200.), "every wheel on the compositor");
        assert!(windows.len() >= 8, "the site moved its window ahead of the scroll: {} windows", windows.len());
        assert_eq!(shown(surface), 7200.);
        // Rows 87 and 88 (3,480..3,560 px) are painted once the view is there.
        native.scroll_page_to(cx, surface, 0., 3500.);
        native.settle_tab(cx, surface, id);
        assert!(shown(surface) == 3500. && paints_viewport(surface), "rows at 3,500 px, painted");
    });
}

/// Covered wheels move the inner layer immediately. The site takes a wheel beyond
/// coverage, then the compositor can chain the next one to the root.
#[test]
fn nested_scroll_container_routes_wheel_without_corrupting_root_scroll() {
    with_native(|cx, view| {
        // Numbered rows, so every scroll of the inner box paints something new.
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = windowed_scroll_page(cx, view, &format!("<div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let state = |cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, want: &str| {
            assert_eq!(ask(cx, native, surface, id, "document.getElementById('inner').scrollTop + ',' + scrollY"),
                want, "inner scrollTop, root scrollY");
            (shown(surface), surface.compositor().local_scroll.y)
        };
        let node = surface.compositor().committed.as_ref().unwrap().display_list.layer_slots.iter()
            .find(|slot| matches!(slot.property, makepad_web_renderer::LayerProperty::Scroll(_))).unwrap().node;
        let inner = |s: &WebSurface| s.compositor().layer_scroll(makepad_web_renderer::LayoutNodeId(node)).unwrap().y;
        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!((inner(surface), shown(surface)), (40., 0.), "immediate layer shift");
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().unwrap().ack_scroll_seq == 1,
            |s| assert_eq!((inner(s), shown(s)), (40., 0.), "no snap-back during site reconciliation"));
        native.settle_each_turn = true;
        assert_eq!(state(cx, native, surface, "40,0"), (0., 0.), "the inner scroller took it");
        native.wheel_scroll(cx, surface, 100., 500., 0., 40.);
        assert_eq!(state(cx, native, surface, "40,40"), (40., 40.), "below it the compositor scrolled the root");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!(state(cx, native, surface, "80,40"), (40., 40.), "the scroller, moved up by the root scroll, still takes it");
        native.wheel_scroll(cx, surface, 100., 100., 0., 1720.);
        assert_eq!(state(cx, native, surface, "1800,40"), (40., 40.), "a wheel to exactly the end leaves the root alone");
        let c = surface.compositor();
        let frame = c.committed.as_ref().map(|f| f.nested_scroll_rects.clone());
        assert_eq!(c.can_async_scroll(100., 100., 0., 40.).map(|(to, _)| to.y), Ok(80.), "the scroller at its end leaves the wheel to the compositor: {frame:?}");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!(state(cx, native, surface, "1800,80"), (80., 80.), "at its end it passes the wheel to the root");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (4, 1));

        native.eval_js(cx, surface, id, "document.getElementById('inner').scrollTop=80; scrollTo(0,40)".into());
        assert_eq!(state(cx, native, surface, "80,40"), (40., 40.));
        native.wheel_scroll(cx, surface, 100., 100., 0., 4000.);
        assert_eq!(state(cx, native, surface, "1800,2320"), (2320., 2320.),
            "a wheel beyond coverage chains the unused 2280px on the site just as on the compositor");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (4, 2));
    });
}

#[test]
fn nested_scroll_ack_cannot_roll_back_the_root_remainder() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view,
            "<div id=inner style='height:100px;overflow:auto'><div style='height:120px'>row</div></div>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 50., 50., 0., 50.);
        assert_eq!((surface.compositor().async_scroll_hits, shown(surface)), (1, 30.));
        let latest = surface.compositor().latest_scroll_seq;
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().unwrap().ack_scroll_seq == latest,
            |s| assert_eq!((s.compositor().local_scroll.y, shown(s)), (30., 30.)));
        native.settle_each_turn = true;
        assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "20,30");
    });
}

/// A picture the page lets go of stays while the shown frame may draw it: its removal arrives
/// with a frame the compositor defers (behind its scroll, covering nothing near the view), and
/// goes once the site's next frame is installed.
#[test]
fn removed_svg_stays_until_a_frame_without_it_is_installed() {
    with_native(|cx, view| {
        let id = windowed_scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        let svg = wt::display_list::SvgHandle(1 << 40);
        surface.resources().put_svg(svg, "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>").unwrap();
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        let frame = |native: &NativeBackend, dy: f32| {
            let mut f = native.tabs[&id].latest_frame.clone().unwrap();
            (f.overscan_rect.y, f.ack_scroll_seq, f.display_list) = (f.overscan_rect.y + dy, 0, Arc::new((*f.display_list).clone()));
            SiteEvent::Frame(f)
        };
        let (far, near) = (frame(native, 5000.), frame(native, 0.));
        native.site_event(cx, surface, &key, SiteEvent::Resources { tab_id: wire, nav_epoch: 1, frame_rev: 1, ops: vec![ResourceOp::RemoveSvg { handle: svg }] });
        native.site_event(cx, surface, &key, far);
        assert!(surface.resources().svg(svg).is_some(), "the shown frame stays, and so does the picture it may draw");
        assert_eq!(native.tabs[&id].deferred_retires.len(), 1);
        native.site_event(cx, surface, &key, near);
        assert!(surface.resources().svg(svg).is_none() && native.tabs[&id].deferred_retires.is_empty(), "gone with the next installed frame");
        assert_eq!(shown(surface), 40., "shown at the compositor's scroll");
    });
}

#[test]
fn passive_listeners_observe_each_compositor_wheel_without_a_second_scroll() {
    for scenes in [true, false] {
        with_native(|cx, view| {
            view.native.as_mut().unwrap().scenes = scenes;
            let id = scroll_page(cx, view, "");
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.eval_js(cx, surface, id, "
                window.seen = [];
                window.observe = e => {
                    e.preventDefault();
                    seen.push([e.deltaY, scrollY, e.cancelable, e.defaultPrevented].join('/'));
                };
                window.addEventListener('wheel', observe, {passive:true});
            ".into());
            let observes = |n: &NativeBackend| {
                let tab = &n.tabs[&id];
                if let Some(view) = &tab.scene {
                    view.compositor().culler().scene().wheel_regions.iter().any(|r| r.handling == wt::WheelHandling::Observed)
                } else { tab.latest_frame.as_ref().unwrap().observes_wheel }
            };
            assert!(observes(native), "a listener added without new pixels reaches the compositor");
            native.settle_each_turn = false;
            for dy in [15., 20., 30.] { native.wheel_scroll(cx, surface, 100., 100., 0., dy); }
            let c = surface.compositor();
            assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, shown(surface)), (3, 0, 65.));
            native.settle_each_turn = true;
            native.settle_tab(cx, surface, id);
            assert_eq!(ask(cx, native, surface, id, "seen.join(',') + ',' + scrollY"),
                "15/0/false/false,20/15/false/false,30/35/false/false,65", "scenes={scenes}");
            native.eval_js(cx, surface, id,
                "window.addEventListener('wheel', e => e.preventDefault(), {passive:false,once:true});".into());
            native.wheel_scroll(cx, surface, 100., 100., 0., 10.);
            assert_eq!(ask(cx, native, surface, id, "seen.length + ',' + scrollY"), "4,65", "the cancelable wheel is delivered once");
            native.eval_js(cx, surface, id, "window.removeEventListener('wheel', observe);".into());
            assert!(!observes(native), "the last passive listener was removed");
        });
    }
}

/// A reversal before the site answers uses the current layer offset for both wheels.
#[test]
fn rapid_wheel_reversal_over_an_inner_scroller_keeps_the_root_scroll() {
    with_native(|cx, view| {
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = scroll_page(cx, view, &format!("<div style='height:300px'></div><div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 100., 600., 0., 200.);
        assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "0,200", "the root took the wheel below the box");
        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 100., 150., 0., 40.);
        native.wheel_scroll(cx, surface, 100., 150., 0., -40.);
        let c = surface.compositor();
        assert_eq!((c.pending_wheel_seq, c.local_scroll.y, shown(surface)), (0, 200., 200.), "both wheels stayed local");
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "0,200", "the box went down and back, the root stayed");
        let c = surface.compositor();
        assert_eq!((c.committed.as_ref().unwrap().ack_scroll_seq, c.async_scroll_hits, c.fallback_scroll_hits), (3, 3, 0));
        if let Some(view) = &native.tabs[&id].scene {
            assert!(view.compositor().live().scrolls.is_empty(), "the two opposing moves were settled");
        }
    });
}

/// Zoomed (150%, 200%) on a 2x display: a wheel in surface points moves an inner scroller
/// in its CSS px, one beside it scrolls the root by its CSS length, and a scroll
/// bar drag in surface points lands at the CSS scroll it shows, after which the box, scrolled
/// out of view, no longer takes the wheel.
#[test]
fn zoomed_wheels_scrollbar_drags_and_inner_scrollers_share_one_coordinate_space() {
    with_native(|cx, view| {
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = scroll_page(cx, view, &format!("<div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.sync_viewport(cx, surface, dvec2(1280., 770.), 2.0);
        for z in [1.5f32, 2.0] {
            native.set_zoom(cx, surface, id, z);
            assert_eq!(ask(cx, native, surface, id, "(inner.scrollTop = 0, scrollTo(0, 0), scrollY)"), "0", "a fresh start at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "40,0", "the box took it at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 300. * z, 0., 60. * z);
            let c = surface.compositor();
            assert_eq!((c.local_scroll.y, shown(surface)), (60., 60. * z), "the root moved 60 CSS px at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "80,60", "the box, 60 px up, still takes it at {z}");
            native.scroll_to(cx, surface, 0., 900.);
            native.settle_tab(cx, surface, id);
            assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (900. / z, 900.), "the drag shows where it went at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (900. / z + 40., 900. + 40. * z), "the root takes it at {z}");
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), format!("80,{}", 900. / z + 40.));
        }
    });
}

#[test]
fn wheel_returning_after_a_compositor_only_move_hits_the_new_element() {
    for scenes in [false, true] {
        with_native(|cx, view| {
            view.native.as_mut().unwrap().scenes = scenes;
            let id = scroll_page(cx, view, "<div id=a style='height:100px;width:100px'></div>
                <div id=b style='height:100px;width:100px'></div><script>
                var calls='';
                document.getElementById('a').addEventListener('wheel',()=>calls+='a',{passive:false});
                document.getElementById('b').addEventListener('wheel',e=>{calls+='b';e.preventDefault()},{passive:false});
                </script>");
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.wheel_scroll(cx, surface, 60., 80., 0., 40.);
            assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "a/40");
            native.wheel_scroll(cx, surface, 200., 80., 0., 10.);
            assert_eq!(surface.compositor().async_scroll_hits, 1);
            assert!(native.tabs[&id].wheel_site.is_none(), "no extra wheel sent to the site");
            native.wheel_scroll(cx, surface, 60., 80., 0., 30.);
            assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "ab/50");
            // A long gap in physical input starts a fresh target even if
            // the site is processing the events back to back.
            native.scroll_page_to(cx, surface, 0., 0.);
            surface.compositor_mut().last_wheel = Some(Instant::now() - Duration::from_secs(1));
            native.wheel_scroll(cx, surface, 60., 80., 0., 40.);
            assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "aba/40");
            native.show(cx, surface, None);
            assert!(native.tabs[&id].wheel_site.is_none());
            assert!(native.tabs[&id].compositor.cancelable_wheel.is_none());
            native.show(cx, surface, Some(id));
        });
    }
}

#[test]
fn a_predicted_list_wheel_keeps_the_movement_of_an_unacknowledged_wheel() {
    with_native(|cx, view| {
        let id = windowed_scroll_page(cx, view, "<div id=a style='height:100px;width:100px'></div>
            <script>document.getElementById('a').addEventListener('wheel',()=>{}, {passive:false})</script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 60., 80., 0., 20.);
        native.wheel_scroll(cx, surface, 200., 80., 0., 30.);
        assert_eq!(shown(surface), 30., "the unblocked hit moves immediately");
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        assert_eq!(ask(cx, native, surface, id, "scrollY"), "50");
        assert_eq!(shown(surface), 50.);
        let c = surface.compositor();
        assert_eq!(c.committed.as_ref().unwrap().ack_scroll_seq, c.latest_scroll_seq);
    });
}

#[test]
fn passive_wheel_target_can_start_canceling_after_it_scrolls_away() {
    for scenes in [false, true] {
        for once in [false, true] {
            with_native(|cx, view| {
                view.native.as_mut().unwrap().scenes = scenes;
                let id = scroll_page(cx, view, &format!("<div id=pad style='width:100px'><div id=leaf style='height:100px'></div></div>
                    <script>var calls = '';
                    function block(e) {{ calls += e.cancelable ? 'c' : 'n'; e.preventDefault(); }}
                    document.getElementById('leaf').addEventListener('wheel', () => {{
                        calls += 'p';
                        document.getElementById('pad').addEventListener('wheel', block, {{passive:false}});
                    }}, {{passive:true,once:{once}}});</script>"));
                let native = view.native.as_mut().unwrap();
                let surface = &mut view.native_surface;
                native.wheel_scroll(cx, surface, 60., 80., 0., 40.);
                // The new listener hears the same noncancelable event as it bubbles.
                assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "pn/40");
                assert!(listener_rects(native, id, surface).iter().all(|r| r.bottom() <= 60.));
                native.wheel_scroll(cx, surface, 60., 80., 0., 30.);
                assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), if once { "pnc/40" } else { "pnpc/40" });
                native.wheel_scroll(cx, surface, 200., 80., 0., 10.);
                assert_eq!((shown(surface), surface.compositor().async_scroll_hits), (50., 2),
                    "the listener leaves other targets on the compositor");
                assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), if once { "pnc/50" } else { "pnpc/50" });
            });
        }
    }
}

#[test]
fn wheel_transaction_keeps_a_cancelable_target_that_scrolled_away() {
    for scenes in [false, true] {
        with_native(|cx, view| {
            view.native.as_mut().unwrap().scenes = scenes;
            let id = scroll_page(cx, view, "<div id=box style='position:relative;height:100px;overflow:hidden'>
                <div style='height:1000px'>scroll</div></div><script>
                var calls = 0;
                document.getElementById('box').addEventListener('wheel', e => {
                    if (++calls === 2) e.preventDefault();
                }, {passive:false});
                </script>");
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.wheel_scroll(cx, surface, 60., 80., 0., 40.);
            assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "1/40");
            let at = wt::Point::new(60., 80.);
            assert!(surface.compositor().in_wheel_transaction(at));
            assert!(listener_rects(native, id, surface).iter().all(|r| r.bottom() <= 60.));
            native.wheel_scroll(cx, surface, at.x, at.y, 0., 40.);
            assert_eq!(ask(cx, native, surface, id, "calls + '/' + scrollY"), "2/40");
            assert_eq!(shown(surface), 40.);
            native.wheel_scroll(cx, surface, 60., 150., 0., 40.);
            assert_eq!(shown(surface), 80.);
            assert_eq!(surface.compositor().async_scroll_hits, 1);
        });
    }
}

/// A 300x250 map whose wheel listener is not passive takes only the wheels over it: the page's
/// passive window listener leaves the rest to the compositor, which scrolls the page by itself
/// beside and below the map, at 100% and zoomed alike (the rects are CSS px).
#[test]
fn localized_non_passive_map_widget_only_blocks_async_scroll_inside_map_rect() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "<div id=map style='margin-left:50px;width:300px;height:250px;overflow:hidden'>map</div><script>
            document.getElementById('map').addEventListener('wheel', e => { e.preventDefault(); console.log('map ' + e.deltaY) }, { passive: false });
            addEventListener('wheel', e => e.preventDefault(), { passive: true });
            </script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        assert_eq!(listener_rects(native, id, surface), vec![wt::Rect::new(50., 0., 300., 250.)], "the map's box, nothing else");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert!(page_logged(native, id, "map 40"), "the map's listener got the wheel over it");
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (0., 0.), "and its preventDefault() kept the page still");
        native.wheel_scroll(cx, surface, 100., 400., 0., 40.);
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (40., 40.), "below the map the compositor scrolled");
        assert_eq!(listener_rects(native, id, surface), vec![wt::Rect::new(50., -40., 300., 250.)], "the map moved up with the page");
        native.wheel_scroll(cx, surface, 400., 100., 0., 40.);
        assert_eq!(surface.compositor().local_scroll.y, 80., "beside the map too");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (2, 1), "only the wheel over the map went to the page");

        let z = 1.5;
        native.sync_viewport(cx, surface, dvec2(1280., 770.), 2.0);
        native.set_zoom(cx, surface, id, z);
        assert_eq!(ask(cx, native, surface, id, "(scrollTo(0, 0), scrollY)"), "0", "a fresh start at {z}");
        assert_eq!(listener_rects(native, id, surface), vec![wt::Rect::new(50., 0., 300., 250.)], "the map's box in CSS px at {z}");
        native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 30. * z);
        assert!(page_logged(native, id, "map 30"), "a wheel over the zoomed map is the map's");
        assert_eq!(surface.compositor().local_scroll.y, 0.);
        native.wheel_scroll(cx, surface, 400. * z, 100. * z, 0., 60. * z);
        assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (60., 60. * z), "beside it the root moved 60 CSS px at {z}");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (3, 2), "the zoomed wheels split the same way");
    });
}

/// The compositor scrolls the page 300 px by itself with no frame from the site: both an
/// on-screen map and an offscreen-in-overscan map move 300 px up with the page, so a wheel over
/// either where the user sees it goes to the page while where the map was stays on the 120 Hz
/// fast path. The site's next frame, at the new scroll, has both maps where they are shown.
#[test]
fn compositor_offsets_localized_non_passive_wheel_rect_during_async_scroll() {
    with_native(|cx, view| {
        let id = windowed_scroll_page(cx, view, "<div style='height:400px'>top</div>
            <div id=map style='margin-left:50px;width:300px;height:250px;overflow:hidden'>map</div>
            <div style='height:250px'>mid</div>
            <div id=lower style='margin-left:50px;width:300px;height:200px;overflow:hidden'>lower</div><script>
            document.getElementById('map').addEventListener('wheel', e => { e.preventDefault(); console.log('map ' + e.deltaY) }, { passive: false });
            document.getElementById('lower').addEventListener('wheel', e => { e.preventDefault(); console.log('lower ' + e.deltaY) }, { passive: false });
            </script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let committed = |s: &WebSurface| s.compositor().committed.as_ref().map(|f| (f.scroll_offset.y, f.non_passive_wheel_rects.clone())).unwrap();
        assert_eq!(committed(surface), (0., vec![wt::Rect::new(50., 400., 300., 250.), wt::Rect::new(50., 900., 300., 200.)]),
            "both maps, including the lower map offscreen inside overscan");

        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 600., 100., 0., 300.);
        let c = surface.compositor();
        assert_eq!((c.displayed_scroll.y, c.async_scroll_hits), (300., 1), "the compositor scrolled 300 px by itself");
        assert_eq!(committed(surface).0, 0., "with no frame from the site since");
        assert_eq!(c.can_async_scroll(100., 200., 0., 40.), Err(ScrollFallbackReason::NonPassiveWheel),
            "the map shows at 100..350 now: a wheel over it is the page's");
        assert_eq!(c.can_async_scroll(100., 680., 0., 40.), Err(ScrollFallbackReason::NonPassiveWheel),
            "the offscreen-in-overscan lower map scrolled into 600..800 and blocks async scroll too");
        assert!(c.can_async_scroll(100., 500., 0., 40.).is_ok(), "where the map was, the compositor scrolls");

        native.wheel_scroll(cx, surface, 100., 200., 0., 40.);
        let c = surface.compositor();
        assert_eq!((c.local_scroll.y, c.fallback_scroll_hits, c.pending_wheel_seq), (300., 1, 1), "the wheel over the shown map went to the page");
        native.wheel_scroll(cx, surface, 100., 500., 0., 40.);
        let c = surface.compositor();
        assert_eq!((c.displayed_scroll.y, c.async_scroll_hits, c.fallback_scroll_hits), (340., 2, 1), "the old spot stays on the fast path");
        assert_eq!(committed(surface).0, 0., "all before the site's next frame");

        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        assert!(page_logged(native, id, "map 40"), "the map's listener got the wheel over it");
        assert_eq!(committed(surface), (340., vec![wt::Rect::new(50., 60., 300., 250.), wt::Rect::new(50., 560., 300., 200.)]),
            "the next frame has both maps where they were shown");
        assert_eq!(shown(surface), 340., "and its preventDefault() left the page where the compositor had it");
    });
}

/// A favicon belongs to its origin: a navigation to another one drops it at once, before the
/// new page has an icon, whether a load starts it or the site reports the commit; one of the
/// same origin keeps it; the new origin's own icon survives the chrome snapshot of its commit.
#[test]
fn cross_origin_navigation_clears_stale_tab_favicon() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://one.test/", "<title>one</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let icon = |native: &NativeBackend| SiteEvent::Runtime { tab_id: native.tabs[&id].wire_id,
            event: RuntimeEvent::FaviconChanged(Some(FaviconImage::Rgba { width: 1, height: 1, rgba: vec![200, 0, 0, 255] })) };
        let key = native.tabs[&id].site_key.clone();
        native.site_event(cx, surface, &key, icon(native));
        assert!(native.tabs[&id].favicon.is_some(), "one.test shows its icon");

        // The site's own reset of a new document's icon waits: only the browser's view counts here.
        native.settle_each_turn = false;
        load(cx, view, id, "https://one.test/next", "<title>next</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        assert!(native.tabs[&id].favicon.is_some(), "a page of the same origin keeps it");
        // The next page settles (its site idle before the tab leaves it) and gets its icon.
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        native.site_event(cx, surface, &key, icon(native));
        native.settle_each_turn = false;
        load(cx, view, id, "https://two.test/", "<title>two</title>");
        assert!(view.native.as_ref().unwrap().tabs[&id].favicon.is_none(), "a load of another origin drops it at once");

        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        native.site_event(cx, surface, &key, icon(native));
        assert!(native.tabs[&id].favicon.is_some(), "two.test shows its own icon");
        let snapshot = |url: &str| SiteEvent::ChromeSnapshot { tab_id: wire, url: url.into(), title: "t".into(), loading: false,
            can_go_back: false, can_go_forward: false, stats: PageStats::default() };
        native.site_event(cx, surface, &key, snapshot("https://two.test/#more"));
        assert!(native.tabs[&id].favicon.is_some(), "a commit on the same origin keeps it");

        // A commit the site reports, in one batch: the URL, the new origin's icon, the snapshot.
        native.site_event(cx, surface, &key, SiteEvent::Page { tab_id: wire, event: wt::PageEvent::UrlChanged("https://three.test/".into()) });
        assert!(native.tabs[&id].favicon.is_none(), "a commit to another origin drops it before that page has an icon");
        native.site_event(cx, surface, &key, icon(native));
        native.site_event(cx, surface, &key, snapshot("https://three.test/"));
        assert!(native.tabs[&id].favicon.is_some(), "three.test's own icon outlives the snapshot of its commit");
        native.site_event(cx, surface, &key, snapshot("https://four.test/"));
        assert!(native.tabs[&id].favicon.is_none(), "a snapshot alone of another origin drops it too");

        native.site_event(cx, surface, &key, icon(native));
        native.settle_each_turn = false;
        native.open(cx, surface, id, "data:text/html,<title>data</title>", None);
        assert!(native.tabs[&id].favicon.is_none(), "opening an opaque page drops four.test's icon at once");
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
    });
}

/// A tab left in the background sheds its pictures' textures and its site the page's frame
/// caches; brought back, it shows the list it kept at once, decodes its pictures again for the
/// paint, and the site paints the page afresh with its script state intact.
#[test]
fn background_tab_hibernation_sheds_gpu_and_display_list_and_restores_seamlessly_on_foreground() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://keep.test/", "<script>window.state = 41</script><p id=p>kept</p>");
        load(cx, view, b, "https://other.test/", "<p>other</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_idle(cx, surface, a, Duration::from_secs(2));
        let gen = native.tabs[&a].structure_gen();
        assert!(gen != 0 && surface.display_list().is_some(), "a shows its first frame");
        // A picture that decodes again (a 2x2 QOI file): what a background tab sheds.
        let picture = wt::ImageHandle(1 << 40);
        let qoi = [&b"qoif"[..], &[0, 0, 0, 2, 0, 0, 0, 2, 4, 0], &[0xff, 200, 10, 10, 255].repeat(4), &[0, 0, 0, 0, 0, 0, 0, 1]].concat();
        assert_eq!(surface.resources().put_encoded_image(cx, picture, &qoi), Ok((2, 2)));

        native.show(cx, surface, Some(b));
        native.settle_tab(cx, surface, a);
        let stats = native.tabs[&a].resources.image_memory_stats();
        assert_eq!((stats.resident_textures, stats.evicted_backed), (0, 1), "its picture left the GPU");
        assert!(native.tabs[&a].resources.image(picture).is_none());
        assert_eq!(native.tabs[&a].structure_gen(), gen, "the hidden page painted nothing");
        let kept = native.tabs[&a].display_list.clone().expect("the hidden tab keeps the list it showed");
        if let Some(view) = &native.tabs[&a].scene {
            assert!(!view.shows() && view.compositor().culler().scene().blocks.is_empty(), "the hidden scene released its blocks");
        }

        // Shown before the site answers: the list the tab kept is up at once.
        native.settle_each_turn = false;
        native.show(cx, surface, Some(a));
        assert!(surface.display_list().is_some_and(|list| Rc::ptr_eq(list, &kept)), "shown at once with the list it kept");
        assert!(surface.resources().ensure_image_for_paint(cx, picture).is_none(), "a paint waited for the picture to decode");
        while surface.resources().upload_decoded_images(cx) == 0 { std::thread::sleep(Duration::from_millis(1)); }
        let texture = surface.resources().image(picture).map(|t| (t.width, t.height));
        assert_eq!((texture, surface.resources().image_restorations()), (Some((2, 2)), 1), "the picture decodes again for its paint");
        // Only a page whose frame caches were dropped builds a new list structure on show.
        native.settle_each_turn = true;
        wait_for(cx, native, surface, "the woken page's repaint", |n| n.tabs[&a].structure_gen() != gen);
        let fresh = surface.display_list().unwrap();
        assert!(!Rc::ptr_eq(fresh, &kept) && fresh.items.len() == kept.items.len(), "the same page, painted afresh");
        if let Some(view) = &native.tabs[&a].scene {
            assert!(view.shows() && !view.compositor().culler().scene().blocks.is_empty(), "the woken scene is complete");
        }
        assert_eq!(ask(cx, native, surface, a, "window.state + 1 + document.getElementById('p').textContent"), "42kept");
    });
}

#[test]
fn a_hibernated_scene_keeps_only_its_zoomable_snapshot_until_wake() {
    with_native(|cx, view| {
        view.native.as_mut().unwrap().scenes = true;
        let a = scroll_page(cx, view, "");
        let b = view.new_tab(cx, "about:blank", false);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 100., 100., 0., 120.);
        native.settle_idle(cx, surface, a, Duration::from_secs(2));
        let original = surface.display_list().cloned().unwrap();
        assert!(original.text_runs().any(|r| r.text == "row"));
        let tab = &native.tabs[&a];
        let c = tab.scene.as_ref().unwrap().compositor();
        let head = c.culler().head();
        let mut late = tab.latest_frame.as_ref().unwrap().clone();
        late.frame_rev += 1;
        late.scene = Some(Arc::new(wt::SceneCommit {
            placement_id: head.placement_id, surface_id: head.surface_id, doc_incarnation: head.doc_incarnation,
            nav_epoch: head.nav_epoch, base_scene_rev: 0, new_scene_rev: head.scene_rev + 1,
            resource_rev: head.resource_rev, render_cycle: late.cycle_id, ack_scroll_seq: late.ack_scroll_seq,
            ack_wheel_seq: late.ack_wheel_seq, scroll_epoch: c.scrolls().scroll_epoch(),
            delta: wt::SceneDelta::Full(Arc::new(c.culler().scene().clone())),
        }));
        native.show(cx, surface, Some(b));
        native.settle_tab(cx, surface, a);
        assert!(!native.show_frame(cx, surface, a, late), "an in-flight full scene cannot undo hibernation");
        assert!(native.tabs[&a].scene.as_ref().unwrap().compositor().culler().scene().blocks.is_empty());
        assert!(Rc::ptr_eq(native.tabs[&a].display_list.as_ref().unwrap(), &original));
        native.set_zoom(cx, surface, a, 1.5);
        native.settle_each_turn = false;
        native.show(cx, surface, Some(a));
        assert!(surface.display_list().unwrap().items == crate::zoom::zoomed_list(&original, 1.5).items);
        native.set_zoom(cx, surface, a, 1.25);
        assert!(surface.display_list().unwrap().items == crate::zoom::zoomed_list(&original, 1.25).items);
        native.set_zoom(cx, surface, a, 1.);
        assert!(surface.display_list().unwrap().items == original.items);
        native.settle_each_turn = true;
        wait_for(cx, native, surface, "scene after wake", |n| n.tabs[&a].scene.as_ref().unwrap().shows());
        assert_eq!(shown(surface), 120.);
    });
}

/// Real multi-turn, scroll, resource put/deferred-retire, accepted vs rejected `show_frame`,
/// rAF, and same-site + cross-site navigation traffic through `NativeBackend` with `TraceRecorder`
/// enabled must pass all six compositor invariants with 0 violations, while deliberately invalid
/// traces must fail the checker (proving the check is non-vacuous).
#[test]
fn protocol_trace_checker_passes_zero_violations_across_scroll_raf_resources_and_navigations() {
    use makepad_web_runtime::protocol_check::{Invariant, ProtocolEvent, ResourceId, TraceRecorder};
    with_native(|cx, view| {
        view.native.as_mut().unwrap().enable_trace_check();
        let tab = view.new_tab(cx, "about:blank", true);
        let rows = "<div class=r>row</div>".repeat(300);
        let page1 = format!(r#"<!doctype html><style>body{{margin:0}}.r{{height:40px;background:#eee}}</style>
            <canvas id="c" width="32" height="32"></canvas>
            <svg id="s" width="24" height="24"><rect width="24" height="24" fill="green"/></svg>
            {rows}
            <script>
                const ctx = document.getElementById('c').getContext('2d');
                ctx.fillStyle = 'red'; ctx.fillRect(0, 0, 32, 32);
                window.__ticks = 0;
                function step() {{ if (++window.__ticks < 3) requestAnimationFrame(step); }}
                requestAnimationFrame(step);
            </script>"#);
        load(cx, view, tab, "https://trace-site.test/page1", &page1);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_idle(cx, surface, tab, Duration::from_secs(2));

        // Present initial frame + drive rAF render opportunities across multiple vsync beats.
        for beat in 1..=4u64 {
            native.render_frame(cx, surface, beat * 16_000_000);
            native.settle_tab(cx, surface, tab);
        }
        let stale_page1_frame = native.tabs[&tab].latest_frame.clone().expect("installed page1 frame");

        // Scroll asynchronously via wheel and programmatic scroll_page_to with interleaved presents.
        native.settle_each_turn = false;
        for step in 1..=5u64 {
            native.wheel_scroll(cx, surface, 100.0, 100.0, 0.0, 80.0);
            native.render_frame(cx, surface, (4 + step) * 16_000_000);
        }
        native.scroll_page_to(cx, surface, 0.0, 900.0);
        native.render_frame(cx, surface, 10 * 16_000_000);
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, tab);
        native.render_frame(cx, surface, 11 * 16_000_000);
        native.record_quiescent(tab);

        // Mutate DOM to retire the canvas & SVG resources, verifying deferred retirement
        // (Remove* waits until the replacement frame installs before emitting ResourceFreed).
        native.eval_js(cx, surface, tab, "document.getElementById('c').remove(); document.getElementById('s').remove();".into());
        native.render_frame(cx, surface, 12 * 16_000_000);
        native.record_quiescent(tab);

        // Same-site navigation (fences nav_epoch + clears resources) + accepted vs rejected show_frame.
        let page2 = format!("<!doctype html><style>body{{margin:0}}.r{{height:40px}}</style>{rows}");
        load(cx, view, tab, "https://trace-site.test/page2", &page2);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_idle(cx, surface, tab, Duration::from_secs(2));
        let accepted_page2_frame = native.tabs[&tab].latest_frame.clone().expect("installed page2 frame");
        assert!(accepted_page2_frame.nav_epoch > stale_page1_frame.nav_epoch, "navigation advanced nav_epoch");
        assert!(
            !native.show_frame(cx, surface, tab, stale_page1_frame),
            "compositor must reject a stale-epoch CommittedFrame"
        );
        assert!(
            native.show_frame(cx, surface, tab, accepted_page2_frame),
            "compositor must accept a current-epoch CommittedFrame"
        );
        native.render_frame(cx, surface, 13 * 16_000_000);
        native.scroll_page_to(cx, surface, 0.0, 240.0);
        native.render_frame(cx, surface, 14 * 16_000_000);
        native.record_quiescent(tab);

        // Cross-site navigation (new site transport & wire_id) + present.
        load(cx, view, tab, "https://other-trace-site.test/", "<!doctype html><p>cross-site</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_idle(cx, surface, tab, Duration::from_secs(2));
        native.render_frame(cx, surface, 15 * 16_000_000);
        native.record_quiescent(tab);

        let events = native.protocol_trace_events();
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::SendScroll { .. })), "recorded scrolls");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::SendRenderOpp { .. })), "recorded render opportunities");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::SiteCommit { .. })), "recorded frame commits");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::NavCommit { .. })), "recorded nav commits");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::ResourcePut { .. })), "recorded resource puts");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::ResourceRetire { .. })), "recorded deferred resource retires");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::ResourceFreed { .. })), "recorded resource frees");
        assert!(events.iter().any(|e| matches!(e, ProtocolEvent::DeadlinePresent { .. })), "recorded deadline presents");
        assert_eq!(native.check_protocol_trace(), Ok(()), "production protocol trace must have 0 violations");

        // Negative assertions proving TraceRecorder catches real protocol bugs (non-vacuous).
        let mut stale_nav = TraceRecorder::new(true);
        stale_nav.record(ProtocolEvent::NavCommit { tab_id: 1, nav_epoch: 2 });
        stale_nav.record(ProtocolEvent::DeadlinePresent { tab_id: 1, nav_epoch: Some(1), scroll_y: 0.0, resources: vec![] });
        let err = stale_nav.check().expect_err("stale nav_epoch present must fail invariant 2");
        assert_eq!(err.invariant, Invariant::NoStaleNavFrame);

        let mut early_free = TraceRecorder::new(true);
        let res = ResourceId::Canvas(42);
        early_free.record(ProtocolEvent::ResourcePut { tab_id: 1, id: res });
        early_free.record(ProtocolEvent::SiteCommit { tab_id: 1, nav_epoch: 0, cycle_id: 0, ack_scroll_seq: 0, scroll_y: 0.0 });
        early_free.record(ProtocolEvent::DeadlinePresent { tab_id: 1, nav_epoch: Some(0), scroll_y: 0.0, resources: vec![res] });
        early_free.record(ProtocolEvent::ResourceRetire { tab_id: 1, id: Some(res) });
        early_free.record(ProtocolEvent::ResourceFreed { tab_id: 1, id: res });
        let err = early_free.check().expect_err("freeing resource while GPU frame is in flight must fail invariant 3");
        assert_eq!(err.invariant, Invariant::NoUseAfterRetire);

        let mut overlap = TraceRecorder::new(true);
        overlap.record(ProtocolEvent::SendRenderOpp { tab_id: 1, cycle_id: 1 });
        overlap.record(ProtocolEvent::SendRenderOpp { tab_id: 1, cycle_id: 2 });
        let err = overlap.check().expect_err("overlapping RenderOpportunity must fail invariant 4");
        assert_eq!(err.invariant, Invariant::SingleInFlightRenderCycle);
    });
}

/// Only the HTTP exchanges are fixtures. The tab, placements, site threads, render cycles,
/// script realms and protocol recorder are the ones used by the browser.
#[test]
fn one_tab_keeps_history_window_identity_and_child_animation_across_sites() {
    use makepad_web_net::{MockTransport, RawHttpResponse, Url};
    use makepad_web_runtime::protocol_check::ProtocolEvent;

    const A: &str = "https://first.test/";
    const B: &str = "https://second.test/";
    const C: &str = "https://third.test/";
    const END: &str = "https://fourth.test/";
    fn session(viewport: wt::Size, config: makepad_web_runtime::RuntimeConfig) -> PageSession {
        let mut http = MockTransport::default();
        for (url, html) in [
            (A, "<title>first</title>"),
            (B, "<title>second</title><a id=next href='https://third.test/'>Next</a><form method=post action='https://first.test/posted'><input name=q value=yes></form>"),
            (C, "<title>third</title><a id=next href='/redirect'>Next</a>"),
            (END, "<title>fourth</title><iframe id=f></iframe>"),
            ("https://fourth.test/child", "<title>child</title>"),
            ("https://second.test/child", "<script>onmessage=e=>e.source.postMessage(e.data, e.origin); parent.postMessage('ready','*')</script>"),
            ("https://fourth.test/anim", "<style>@keyframes tint{from{background-color:red}to{background-color:blue}}#box{width:40px;height:24px;animation:tint 10000ms linear both paused}</style><div id=box></div>"),
        ] {
            let mut response = RawHttpResponse::new(200, html.as_bytes());
            response.headers.push(("Content-Type".into(), "text/html".into()));
            http.insert("GET", &Url::parse(url).unwrap(), response);
        }
        let mut posted = RawHttpResponse::new(200, "<title>posted</title>");
        posted.headers.push(("Content-Type".into(), "text/html".into()));
        http.insert("POST", &Url::parse("https://first.test/posted").unwrap(), posted);
        let mut redirect = RawHttpResponse::new(302, Vec::new());
        redirect.headers.push(("Location".into(), END.into()));
        http.insert("GET", &Url::parse("https://third.test/redirect").unwrap(), redirect);
        PageSession::with_transport(viewport, config, http)
    }

    with_native(|cx, view| {
        let native = view.native.as_mut().unwrap();
        native.create_session = session;
        native.enable_trace_check();
        let id = view.new_tab(cx, A, true);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let arrive = |cx: &mut Cx, n: &mut NativeBackend, s: &mut WebSurface, url: &str, index, length| {
            wait_for(cx, n, s, url, |n| {
                let tab = &n.tabs[&id];
                tab.chrome.url == url && !tab.chrome.loading && tab.latest_frame.is_some()
                    && tab.history.current().is_some_and(|e| e.url == url)
            });
            let tab = &n.tabs[&id];
            assert_eq!(tab.site_key, SiteKey::from_url(url));
            assert!(n.transports[&tab.site_key].tabs.contains(&id));
            assert_eq!((tab.history.cursor(), tab.history.len()), (index, length));
            assert_eq!((tab.chrome.can_go_back, tab.chrome.can_go_forward), (index > 0, index + 1 < length));
            tab.wire_id
        };
        // A page left for another site is parked: Back and Forward thaw it on its own wire.
        let mut wires = HashSet::new();
        let first = arrive(cx, native, surface, A, 0, 1);
        assert!(wires.insert(first));
        native.eval_js(cx, surface, id, "history.replaceState({proof:'first'},'',location.href); window.realm = 'first'".into());
        native.open(cx, surface, id, B, None);
        let second = arrive(cx, native, surface, B, 1, 2);
        assert!(wires.insert(second));
        native.eval_js(cx, surface, id, "document.getElementById('next').click()".into());
        let third = arrive(cx, native, surface, C, 2, 3);
        assert!(wires.insert(third));
        native.eval_js(cx, surface, id, "document.getElementById('next').click()".into());
        let fourth = arrive(cx, native, surface, END, 3, 4);
        assert!(wires.insert(fourth));
        for (url, index, wire) in [(C, 2, third), (B, 1, second), (A, 0, first)] {
            native.eval_js(cx, surface, id, "history.back()".into());
            assert_eq!(arrive(cx, native, surface, url, index, 4), wire);
        }
        assert_eq!(ask(cx, native, surface, id, "history.state.proof + ' ' + window.realm"), "first first");
        for (url, index, wire) in [(B, 1, second), (C, 2, third), (END, 3, fourth)] {
            native.command(cx, surface, id, wt::PageCommand::Forward);
            assert_eq!(arrive(cx, native, surface, url, index, 4), wire);
        }
        assert_eq!(ask(cx, native, surface, id, "history.length"), "4");

        native.eval_js(cx, surface, id, "const f=document.querySelector('iframe'); const w=f.contentWindow; f.src='/child'".into());
        native.settle_idle(cx, surface, id, Duration::from_secs(3));
        assert_eq!(ask(cx, native, surface, id, "w === f.contentWindow && w.document.title === 'child'"), "true");
        native.eval_js(cx, surface, id, r#"onmessage=e=>{
            if(e.source===w && e.origin==='https://second.test') {
                if(e.data==='ready') w.postMessage('echo',e.origin);
                else console.log(e.data);
            }
        }; f.src='https://second.test/child'"#.into());
        wait_for(cx, native, surface, "cross-origin message reply", |n| page_logged(n, id, "echo"));
        assert_eq!(ask(cx, native, surface, id, "w === f.contentWindow && f.contentDocument === null"), "true");
        assert_eq!(ask(cx, native, surface, id, "(()=>{try{return w.document.title}catch(e){return e.name}})()"), "SecurityError");
        native.eval_js(cx, surface, id, "f.src='/anim'".into());
        native.settle_idle(cx, surface, id, Duration::from_secs(3));
        assert_eq!(ask(cx, native, surface, id, "w === f.contentWindow && !!w.document.getElementById('box')"), "true");
        let before = native.latest_frame(id).unwrap();
        let (layout, revision) = (before.layout_gen, before.frame_rev);
        native.eval_js(cx, surface, id, "w.document.getElementById('box').getAnimations()[0].currentTime=5000".into());
        native.offer_render(cx, surface, id, 16_000_000);
        wait_for(cx, native, surface, "child animation paint", |n| {
            let f = n.latest_frame(id).unwrap();
            f.frame_rev > revision && n.tabs[&id].paint_items().any(|i| matches!(i,
                wt::DisplayItem::FillRect {color, ..} if color.r > 0 && color.b > 0 && color.g == 0))
        });
        assert_eq!(native.latest_frame(id).unwrap().layout_gen, layout);
        native.render_frame(cx, surface, 32_000_000);
        native.settle_tab(cx, surface, id);
        native.record_quiescent(id);

        // The frame's two later documents are steps of the tab's history: Back walks them first.
        for index in [4, 3] {
            native.command(cx, surface, id, wt::PageCommand::Back);
            wait_for(cx, native, surface, "the frame's earlier document", |n| n.tabs[&id].history.cursor() == index);
        }
        native.settle_idle(cx, surface, id, Duration::from_secs(3));
        assert_eq!(ask(cx, native, surface, id, "w === f.contentWindow && w.document.title === 'child'"), "true");
        // The child frame is back on the same origin (no remote child site), so leaving END parks
        // it too, and both Back to C and Forward back to END thaw on their original wires.
        native.command(cx, surface, id, wt::PageCommand::Back);
        assert_eq!(arrive(cx, native, surface, C, 2, 6), third);
        native.replace(cx, surface, id, A);
        assert!(wires.insert(arrive(cx, native, surface, A, 2, 6)));
        native.eval_js(cx, surface, id, "history.forward()".into());
        let end = arrive(cx, native, surface, END, 3, 6);
        assert_eq!(end, fourth);
        native.eval_js(cx, surface, id, "location.href='https://second.test/'".into());
        assert!(wires.insert(arrive(cx, native, surface, B, 4, 5)));
        native.eval_js(cx, surface, id, "document.querySelector('form').submit()".into());
        assert!(wires.insert(arrive(cx, native, surface, "https://first.test/posted", 5, 6)));
        assert_eq!(native.tabs[&id].chrome.title, "posted");
        native.settle_each_turn = false;
        native.command(cx, surface, id, wt::PageCommand::Back);
        native.command(cx, surface, id, wt::PageCommand::Back);
        assert_eq!(arrive(cx, native, surface, END, 3, 6), end);
        native.settle_each_turn = true;
        native.open(cx, surface, id, C, None);
        assert!(wires.insert(arrive(cx, native, surface, C, 4, 5)));
        for wire in wires {
            assert!(native.protocol_trace_events().iter().any(|e| matches!(e, ProtocolEvent::NavCommit { tab_id, .. } if *tab_id == wire)));
        }
        assert!(native.protocol_trace_events().iter().any(|e| matches!(e, ProtocolEvent::DeadlinePresent { .. })));
        assert_eq!(native.check_protocol_trace(), Ok(()));
    });
}

#[test]
fn w2a_nested_frame_routes_pointer_and_chains_wheel() {
    fn session(viewport: wt::Size, config: makepad_web_runtime::RuntimeConfig) -> PageSession {
        use makepad_web_net::{MockTransport, RawHttpResponse, Url};
        let mut http = MockTransport::default();
        for (host, body) in [
            ("outer", r#"<style>body{height:2000px}</style>
                <script>onmessage=e=>console.log(e.data)</script>
                <iframe width=200 height=150 src="https://middle.test/"></iframe>"#),
            ("middle", r#"<script>onmessage=e=>parent.postMessage(e.data,'*');
                addEventListener('wheel',e=>parent.postMessage('middle '+e.clientX+' '+e.clientY+' '+e.deltaY,'*'),{passive:false});
                </script>
                <iframe width=80 height=60 style="transform:translateX(10px)" src="https://inner.test/"></iframe>"#),
            ("inner", r#"<body><div id="hit" style="width:80px;height:60px">target</div><script>
                onmousedown=e=>parent.postMessage('hit '+e.clientX+' '+e.clientY,'*');
                var hits=0, box=document.getElementById('hit');
                addEventListener('wheel',e=>{
                    if (++hits>2) return;
                    e.preventDefault();
                    parent.postMessage(e.target===box?'on box':'off box','*');
                    box.style.pointerEvents='none';
                },{passive:false});
                parent.postMessage('ready','*')</script>"#),
        ] {
            let html = format!("<style>*{{margin:0;padding:0;border:0}}iframe{{display:block}}</style>{body}");
            let mut response = RawHttpResponse::new(200, html.as_bytes());
            response.headers.push(("Content-Type".into(), "text/html".into()));
            http.insert("GET", &Url::parse(&format!("https://{host}.test/")).unwrap(), response);
        }
        PageSession::with_transport(viewport, config, http)
    }
    with_native(|cx, view| {
        view.native.as_mut().unwrap().create_session = session;
        let id = view.new_tab(cx, "https://outer.test/", true);
        let at = wt::Point::new(35., 30.);
        wait_view(cx, view, "nested input placement", |v| {
            let n = v.native.as_ref().unwrap();
            page_logged(n, id, "ready") && v.native_surface.hit_surface(at).is_some_and(|hit| {
                let first = hit.id;
                n.tabs[&id].pointer_target(hit).is_some_and(|(wire, _)| wire != first)
            })
        });
        let n = view.native.as_mut().unwrap();
        let s = &mut view.native_surface;
        let (_, point) = n.tabs[&id].pointer_target(s.hit_surface(at).unwrap()).unwrap();
        assert_eq!(point, wt::Point::new(25., 30.));
        n.input(cx, s, wt::WebInputEvent::MouseDown { x: at.x, y: at.y, button: 0, clicks: 1 });
        wait_for(cx, n, s, "inner DOM coordinates", |n|
            n.tabs[&id].log.iter().any(|e| e.from_page && e.text.starts_with("hit ")));
        assert!(page_logged(n, id, "hit 25 30"), "{:?}", n.tabs[&id].log.iter().map(|e| &e.text).collect::<Vec<_>>());
        n.input(cx, s, wt::WebInputEvent::MouseUp { x: at.x, y: at.y, button: 0 });
        n.wheel_scroll(cx, s, at.x, at.y, 0., 10.);
        wait_for(cx, n, s, "first child wheel", |n| page_logged(n, id, "on box"));
        n.wheel_scroll(cx, s, 250., 30., 0., -10.);
        n.wheel_scroll(cx, s, at.x, at.y, 0., 10.);
        wait_for(cx, n, s, "fresh child hit after a parent wheel", |n| page_logged(n, id, "off box"));
        // The middle page's new viewport is queued, while the visible
        // placement of its child still belongs to the old 200 x 150 one.
        let middle = s.hit_surface(at).unwrap().id;
        n.tabs.get_mut(&id).unwrap().embedded.get_mut(&middle).unwrap().resize(Some(wt::Size::new(400., 75.)), 1.);
        n.wheel_scroll(cx, s, at.x, at.y, 0., 80.);
        wait_for(cx, n, s, "remainder in the original CSS coordinates", |n| page_logged(n, id, "middle 35 30 80"));
        wait_view(cx, view, "remainder at root", |v| v.native_surface.compositor().local_scroll.y == 80.);
    });
}

/// Only HTTP is mocked. The child paints and runs script on its own serialized site.
#[test]
fn embedded_surface_input_repaint_retirement_and_partitioned_storage() {
    use makepad_web_net::{MockTransport, RawHttpResponse, Url};
    use makepad_web_runtime::protocol_check::ProtocolEvent;
    const A: &str = "https://site-a.test/";
    const B: &str = "https://site-b.test/";
    const CHILD: &str = "https://embed.test/doc";
    const PARENT: &str = r#"<style>*{margin:0;padding:0}body{height:2000px}
        #clip{position:absolute;left:40px;top:30px;width:80px;height:60px;overflow:hidden;border-radius:12px;background:red;filter:url(#green)}
        iframe{width:100px;height:70px;border:0;transform:translateX(5px)}</style>
        <script>onmessage=e=>{if(e.origin==='https://embed.test')console.log(e.data)}</script>
        <svg width=0 height=0><defs><filter id="green"><feColorMatrix type="matrix"
        values="0 0 0 0 0  1 0 0 0 0  0 0 0 0 0  0 0 0 1 0"/></filter></defs></svg>
        <div id=clip><iframe id=f src='https://embed.test/doc'></iframe></div>
        <div style='position:absolute;left:75px;top:45px;width:10px;height:20px;z-index:2'></div>
        <div style='position:absolute;left:60px;top:45px;width:10px;height:20px;z-index:2;pointer-events:none'></div>"#;
    const DOCUMENT: &str = r#"<style>*{margin:0;padding:0}body{height:350px}
        @keyframes tint{from{background-color:red}to{background-color:blue}}
        #box{width:100px;height:70px;animation:tint 10000ms linear both paused}</style>
        <div id=box></div><canvas width=2 height=2 id=cv></canvas>
        <script>
        document.querySelector('canvas').getContext('2d').fillRect(0,0,2,2);
        const tell=s=>parent.postMessage(s,'*');
        onmousedown=e=>tell('point '+e.clientX+' '+e.clientY);
        onmessage=e=>{
            if(e.data==='paint'){document.querySelector('#box').getAnimations()[0].currentTime=5000; tell('painted')}
            if(e.data==='write'){localStorage.setItem('proof','local');sessionStorage.setItem('proof','session');tell('saved')}
            if(e.data==='navigate')location.href='/again';
            if(e.data==='read')tell('stores '+localStorage.getItem('proof')+' '+sessionStorage.getItem('proof'));
        }; tell('ready')</script>"#;
    fn session(viewport: wt::Size, config: makepad_web_runtime::RuntimeConfig) -> PageSession {
        let mut http = MockTransport::default();
        for (url, html) in [(A, PARENT), (B, PARENT), (CHILD, DOCUMENT), ("https://embed.test/again", DOCUMENT)] {
            let mut response = RawHttpResponse::new(200, html.as_bytes());
            response.headers.push(("Content-Type".into(), "text/html".into()));
            http.insert("GET", &Url::parse(url).unwrap(), response);
        }
        PageSession::with_transport(viewport, config, http)
    }
    fn work(n: &NativeBackend, id: TabId) -> (usize,usize) {
        let SiteReply::RenderWork(stats) = n.query_tab(id, SiteQuery::RenderWork, PAGE_TIMEOUT).unwrap() else { panic!("render counters") };
        (stats.boxes_laid_out, stats.display_lists_rebuilt)
    }
    fn send(cx: &mut Cx, n: &mut NativeBackend, s: &mut WebSurface, id: TabId, msg: &str) {
        n.eval_js(cx, s, id, format!("document.querySelector('iframe').contentWindow.postMessage('{msg}','https://embed.test')"));
    }
    fn until(cx: &mut Cx, n: &mut NativeBackend, s: &mut WebSurface, what: &str,
        ready: impl Fn(&NativeBackend, &mut WebSurface) -> bool) {
        let start = Instant::now();
        loop {
            n.drain_events(cx, s);
            if ready(n, s) { return; }
            assert!(start.elapsed() < Duration::from_secs(5), "{what}: active {:?}, tabs {:?}, shown {:?}",
                n.active, n.tabs.iter().map(|(id,t)| (id,&t.chrome.url,t.embedded.len(),t.latest_frame.as_ref().map(|f|
                    f.display_list.items.iter().filter(|i| matches!(i, wt::DisplayItem::EmbedSurface {..})).count()),
                    t.log.iter().map(|e| &e.text).collect::<Vec<_>>())).collect::<Vec<_>>(),
                s.display_list().map(|l| (l.viewport,l.items.len())));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    with_native(|cx, view| {
        let n = view.native.as_mut().unwrap();
        n.create_session = session;
        n.enable_trace_check();
        let id = view.new_tab(cx, A, true);
        let n = view.native.as_mut().unwrap();
        let s = &mut view.native_surface;
        let at = wt::Point::new(66., 50.);
        until(cx, n, s, "bound and displayed child", |n,s| page_logged(n,id,"ready") && s.hit_surface(at).is_some());
        let hit = s.hit_surface(at).unwrap();
        assert_eq!(hit.point, wt::Point::new(21.,20.));
        assert!(s.hit_surface(wt::Point::new(80., 50.)).is_none(), "transparent parent overlay receives input");
        assert!(s.hit_surface(wt::Point::new(128., 50.)).is_none());
        assert!(s.hit_surface(wt::Point::new(46., 30.)).is_none());
        let wire = hit.id;
        let parent = n.latest_frame(id).unwrap();
        let (revision, layout) = (parent.frame_rev, parent.layout_gen);
        let list = s.display_list().cloned().expect("the parent's displayed list");
        let mut pixels = makepad_web_paint::SoftwareResources::default();
        for item in &list.items {
            if let wt::DisplayItem::PushSvgFilter(f) = item {
                pixels.put_svg_doc(f.svg, s.resources().svg(f.svg).expect("parent SVG filter resource").doc.clone());
            }
        }
        let child = &s.resources().surface_compositor(wire).unwrap().committed.as_ref().unwrap().display_list;
        pixels.surfaces.insert(wire, Arc::new(makepad_web_paint::rasterize_surface(child, &Default::default())));
        let rendered = makepad_web_paint::rasterize_display_list(&list, &pixels);
        assert_eq!(rendered.pixel(43,50),wt::Color::rgb(0,255,0), "filter applies to the parent's red background");
        assert_eq!(rendered.pixel(66,50),wt::Color::rgb(255,0,0), "cross-origin surface retains its own red");
        assert_eq!(rendered.pixel(128,50),wt::Color::WHITE, "parent clips the transformed child");
        assert_eq!(rendered.pixel(46,30),wt::Color::WHITE, "rounded ancestor clips the corner");
        let child_revision = s.resources().surface_compositor(wire).unwrap().committed.as_ref().unwrap().frame_rev;
        let before = work(n,id);
        send(cx,n,s,id,"paint");
        until(cx,n,s,"independent animation sample", |_,s| s.resources().surface_compositor(wire)
            .and_then(|c| c.committed.as_ref()).is_some_and(|f| f.frame_rev > child_revision && f.display_list.items.iter()
                .any(|i| matches!(i, wt::DisplayItem::FillRect {color,..} if color.r>0 && color.b>0 && color.g==0))));
        let parent = n.latest_frame(id).unwrap();
        assert_eq!((parent.frame_rev, parent.layout_gen), (revision,layout));
        assert!(Rc::ptr_eq(&list, s.display_list().unwrap()));
        assert_eq!(work(n,id), before, "child animation did no parent layout or display-list rebuild");
        n.input(cx,s,wt::WebInputEvent::MouseDown {x:at.x,y:at.y,button:0,clicks:1});
        wait_for(cx,n,s,"child DOM coordinates", |n| page_logged(n,id,"point 21 20"));
        n.input(cx,s,wt::WebInputEvent::MouseUp {x:at.x,y:at.y,button:0});
        n.wheel_scroll(cx,s,at.x,at.y,0.,20.);
        until(cx,n,s,"child scroll", |_,s| s.resources().surface_compositor(wire).unwrap().displayed_scroll.y == 20.);
        assert_eq!(s.compositor().displayed_scroll.y,0.);
        n.wheel_scroll(cx,s,at.x,at.y,0.,500.);
        until(cx,n,s,"remaining scroll chained to parent", |_,s| s.compositor().local_scroll.y > 0.);
        assert!(s.hit_surface(at).is_none());
        n.scroll_page_to(cx,s,0.,0.);
        // A parent can cancel the child's unused delta. Reversing at the
        // same point must still go to the child, where there is room again.
        n.eval_js(cx,s,id,"addEventListener('wheel',e=>{e.preventDefault();console.log('blocked chain')},{passive:false})".into());
        until(cx,n,s,"parent wheel listener", |n,s| s.hit_surface(at).is_some() && !listener_rects(n,id,s).is_empty());
        n.wheel_scroll(cx,s,at.x,at.y,0.,20.);
        wait_for(cx,n,s,"parent canceled remainder", |n| page_logged(n,id,"blocked chain"));
        assert!(s.compositor().cancelable_wheel.is_none());
        let bottom = s.resources().surface_compositor(wire).unwrap().displayed_scroll.y;
        n.wheel_scroll(cx,s,at.x,at.y,0.,-20.);
        until(cx,n,s,"child takes reversal", |_,s| s.resources().surface_compositor(wire).unwrap().displayed_scroll.y == bottom - 20.);
        assert_eq!(s.compositor().local_scroll.y,0.);
        // A smooth notch over the child: its site hears it, then takes the glide's steps.
        let notch = wt::Point::new(0.,-20.);
        assert_eq!(n.start_glide(s,at,notch), crate::scroll_coalesce::WheelStart::Ask);
        n.wheel_step(cx,s,at.x,at.y,0.,-20.,Some(notch),WheelAct::Ask);
        let mut allowed = None;
        for _ in 0..500 {
            allowed = n.next_allowed_wheel(s);
            if allowed.is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
            n.drain_events(cx,s);
        }
        let (w,_) = allowed.expect("child lets the notch through");
        assert_eq!((w.x,w.y,w.dx,w.dy), (at.x,at.y,0.,-20.));
        assert_eq!(s.resources().surface_compositor(wire).unwrap().displayed_scroll.y, bottom - 20., "asking scrolls nothing");
        for _ in 0..4 { n.glide_step(cx,s,crate::scroll_coalesce::PendingWheel { dy: -5., ..w },None); }
        until(cx,n,s,"child glides", |_,s| s.resources().surface_compositor(wire).unwrap().displayed_scroll.y == bottom - 40.);
        assert_eq!(s.compositor().local_scroll.y,0.);
        send(cx,n,s,id,"write");
        wait_for(cx,n,s,"storage write", |n| page_logged(n,id,"saved"));
        n.render_frame(cx,s,16_000_000);
        send(cx,n,s,id,"navigate");
        until(cx,n,s,"replacement child", |_,s| s.hit_surface(at).is_some_and(|h| h.id != wire));
        assert!(s.resources().surface_compositor(wire).is_none());
        send(cx,n,s,id,"read");
        wait_for(cx,n,s,"same partition", |n| page_logged(n,id,"stores local session"));
        let second = view.new_tab(cx,B,true);
        let n = view.native.as_mut().unwrap();
        let s = &mut view.native_surface;
        until(cx,n,s,"second embed", |n,s| page_logged(n,second,"ready") && s.hit_surface(at).is_some());
        send(cx,n,s,second,"read");
        wait_for(cx,n,s,"other partition", |n| page_logged(n,second,"stores null null"));
        let other_tab = view.new_tab(cx,A,true);
        let n = view.native.as_mut().unwrap();
        let s = &mut view.native_surface;
        until(cx,n,s,"same-site second tab", |n,s| page_logged(n,other_tab,"ready") && s.hit_surface(at).is_some());
        send(cx,n,s,other_tab,"read");
        wait_for(cx,n,s,"shared local and separate session", |n| page_logged(n,other_tab,"stores local null"));
        n.sync_viewport(cx,s,dvec2(1280.,770.),1.);
        n.set_zoom(cx,s,other_tab,2.);
        let at_zoom = wt::Point::new(136.,100.);
        let child = n.tabs[&other_tab].embedded.keys().copied().next().unwrap();
        until(cx,n,s,"child pixel density after zoom", |_,s| s.resources().surface_compositor(child)
            .and_then(|c| c.committed.as_ref()).is_some_and(|f| f.dpi == 2.));
        assert_eq!(s.hit_surface(at_zoom).map(|h| (h.id,h.point)), Some((child,wt::Point::new(23.,20.))));
        n.input(cx,s,wt::WebInputEvent::MouseDown { x:at_zoom.x,y:at_zoom.y,button:0,clicks:1 });
        wait_for(cx,n,s,"zoomed DOM coordinates", |n| page_logged(n,other_tab,"point 23 20"));
        n.input(cx,s,wt::WebInputEvent::MouseUp { x:at_zoom.x,y:at_zoom.y,button:0 });
        // Queue input after the child resize but before installing its new frame.
        n.tabs.get_mut(&other_tab).unwrap().embedded.get_mut(&child).unwrap().resize(Some(wt::Size::new(200.,35.)),2.);
        n.input(cx,s,wt::WebInputEvent::MouseDown { x:at_zoom.x,y:at_zoom.y,button:0,clicks:1 });
        n.wheel_scroll(cx,s,at_zoom.x,at_zoom.y,0.,40.);
        until(cx,n,s,"a child resize preserves CSS coordinates and wheel deltas", |n,s|
            n.tabs[&other_tab].log.iter().filter(|e| e.from_page && e.text.as_ref() == "point 23 20").count() == 2
            && s.resources().surface_compositor(child).unwrap().displayed_scroll.y == 20.);
        let site = n.tabs[&other_tab].site_key.clone();
        n.tabs.get_mut(&other_tab).unwrap().video_sources.insert(wt::VideoHandle(1), Box::new(Withdrawn));
        n.site_gone(cx,s,&site,"parent stopped".into());
        assert!(n.tabs[&other_tab].video_sources.is_empty());
        assert!(n.tabs[&other_tab].embedded.is_empty());
        assert!(s.resources().surface_compositor(child).is_none());
        assert!(s.hit_surface(at_zoom).is_none());
        assert!(n.protocol_trace_events().iter().any(|e| matches!(e,ProtocolEvent::DeadlinePresent {tab_id,..} if *tab_id==wire.0)));
        assert!(n.protocol_trace_events().iter().any(|e| matches!(e,ProtocolEvent::ResourceFreed {tab_id,
            id: makepad_web_runtime::protocol_check::ResourceId::Canvas(_)} if *tab_id==wire.0)));
        assert_eq!(n.check_protocol_trace(), Ok(()));
    });
}

#[test]
fn a_rejected_retry_does_not_strand_the_next_render() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct BusyThenReject(Arc<AtomicUsize>);
    impl makepad_web_runtime::SiteTransport for BusyThenReject {
        fn send(&self, cmd: SiteCommand) -> Result<(), SiteError> {
            match self.0.fetch_add(1, Ordering::Relaxed) {
                0 | 3 => Err(SiteError::Busy),
                1 | 4 => Err(SiteError::InvalidMessage("refused".into())),
                2 => { assert!(matches!(cmd, SiteCommand::RenderOpportunity { .. })); Ok(()) }
                _ => Ok(()),
            }
        }
        fn try_recv(&self) -> Option<SiteEvent> { None }
        fn query_sync(&self, _: u64, _: SiteQuery, _: Duration) -> Result<SiteReply, SiteError> { Err(SiteError::Timeout) }
        fn terminate(&self) {}
        fn is_alive(&self) -> bool { true }
    }
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://animation.test/", "<body>ready</body>");
        let native = view.native.as_mut().unwrap();
        native.settle_each_turn = false;
        let surface = &mut view.native_surface;
        let key = native.tabs[&id].site_key.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let transport = &mut native.transports.get_mut(&key).unwrap().transport;
        let live = std::mem::replace(transport, Box::new(BusyThenReject(calls.clone())));
        native.send_tab(cx, surface, id, |tab_id| SiteCommand::RequestFullScene { tab_id });
        native.offer_render(cx, surface, id, 11);
        assert_eq!(native.tabs[&id].retry.len(), 2);
        native.retry_sends(surface);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert!(native.tabs[&id].retry.is_empty());
        let c = surface.compositor_mut();
        c.on_render_ack(c.current_nav_epoch, c.in_flight_cycle.unwrap().0);
        native.offer_render(cx, surface, id, 12);
        assert!(surface.compositor().in_flight_cycle.is_some());
        native.retry_sends(surface);
        assert!(surface.compositor().in_flight_cycle.is_none());
        native.transports.get_mut(&key).unwrap().transport = live;
    });
}

/// A redirect to another site brings the open response along: what has arrived shows there while
/// the server still writes, as the one navigation it is.
#[test]
fn a_redirected_page_shows_in_its_own_site_while_its_body_still_arrives() {
    use makepad_web_net::{BodyWriter, CancelToken, IncomingBody, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse,
        StreamHead, StreamRequest, StreamResponse};
    use std::sync::{mpsc, Mutex};

    static OPENED: Mutex<Option<mpsc::Sender<(BodyWriter, CancelToken)>>> = Mutex::new(None);
    struct Server;
    impl NetTransport for Server {
        fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> { Err(NetError::NoMockRoute) }

        fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
            let (writer, body) = IncomingBody::pipe(req.window, cancel.clone())?;
            let (status, field) = match req.url.as_str().as_str() {
                "http://bare.test/" => (302, ("Location", "https://www.bare.test/")),
                "https://www.bare.test/" => (200, ("Content-Type", "text/html;charset=utf-8")),
                _ => return Err(NetError::NoMockRoute),
            };
            if status == 200 { OPENED.lock().unwrap().as_ref().unwrap().send((writer, cancel)).unwrap(); } else { writer.finish(Vec::new())?; }
            let headers = vec![(field.0.into(), field.1.into())];
            Ok(StreamResponse { head: StreamHead { status, status_text: None, headers, peer_ip: None }, body })
        }
    }

    let (sender, opened) = mpsc::channel();
    *OPENED.lock().unwrap() = Some(sender);
    with_native(|cx, view| {
        view.native.as_mut().unwrap().create_session = |size, config| PageSession::with_transport(size, config, Server);
        let mut open = |view: &mut WebView| {
            let id = view.new_tab(cx, "http://bare.test/", true);
            let native = view.native.as_mut().unwrap();
            let generation = native.tabs[&id].navigation.generation;
            let (mut writer, cancel) = opened.recv_timeout(Duration::from_secs(5)).unwrap();
            writer.write(b"<!doctype html><title>half</title><p>First paragraph</p>").unwrap();
            wait_for(cx, native, &mut view.native_surface, "the first half", |n| {
                n.tabs[&id].chrome.title == "half" && n.tabs[&id].latest_frame.is_some()
            });
            let tab = &native.tabs[&id];
            assert_eq!((tab.chrome.url.as_str(), &tab.site_key), ("https://www.bare.test/", &SiteKey::from_url("https://www.bare.test/")));
            assert!(tab.loading(), "the server has not finished");
            assert_eq!(tab.navigation.generation, generation, "one navigation, whichever site shows it");
            (id, writer, cancel)
        };
        let (whole, mut writer, _) = open(view);
        let (stopped, _open, cancel) = open(view);
        let (left, _open, gone) = open(view);

        let native = view.native.as_mut().unwrap();
        writer.write(b"<p>Second</p><script>document.title = document.querySelectorAll('p').length</script>").unwrap();
        writer.finish(Vec::new()).unwrap();
        native.command(cx, &mut view.native_surface, stopped, wt::PageCommand::Stop);
        wait_for(cx, native, &mut view.native_surface, "the end of both", |n| {
            !n.tabs[&whole].loading() && n.tabs[&whole].chrome.title == "2" && !n.tabs[&stopped].loading() && cancel.is_cancelled()
        });
        assert!(!gone.is_cancelled());
        view.close_tab(cx, left);
        let native = view.native.as_mut().unwrap();
        wait_for(cx, native, &mut view.native_surface, "the closed tab's response", |_| gone.is_cancelled());
        assert!(opened.try_recv().is_err(), "no document was asked for twice");
    });
}
