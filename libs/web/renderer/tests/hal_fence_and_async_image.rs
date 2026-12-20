#![forbid(unsafe_code)]
//! A video picture goes back to its decoder only behind the draws that sampled it, and a page's
//! pictures decode on workers: a paint never waits for one, and uploads what the workers
//! finished a bounded number of bytes at a time.

use makepad_web_renderer::makepad_widgets;
use makepad_web_renderer::wt::media::{FrameLease, FrameRelease, VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};
use makepad_web_renderer::wt::{Color, DisplayItem, DisplayList, ImageHandle, Rect, Size, VideoHandle};
use makepad_web_renderer::{DisplayListPainter, WebResourceStore};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use makepad_widgets::*;
use std::sync::Arc;
use std::time::Duration;

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

const SIDE: u32 = 4;
/// The decoded bytes of one test picture.
const PICTURE: usize = (SIDE * SIDE * 4) as usize;

/// A flat picture whose colour names `n`.
fn pixels(n: u32) -> Vec<u8> {
    [(n >> 8) as u8, n as u8, 77, 255].repeat((SIDE * SIDE) as usize)
}

fn encoded(n: u32) -> Vec<u8> {
    makepad_image_decode::encode_qoi_rgba(SIDE, SIDE, &pixels(n)).unwrap()
}

/// Whether the picture `id` is on the GPU with the pixels of `n`.
fn shows(cx: &mut Cx, store: &WebResourceStore, id: u64, n: u32) -> bool {
    let Some(texture) = store.image(ImageHandle(id)).map(|image| image.texture.clone()) else { return false };
    let px = pixels(n);
    let expected = u32::from_be_bytes([px[3], px[0], px[1], px[2]]);
    let data: &[u32] = match texture.get_format(cx) {
        TextureFormat::VecBGRAu8_32 { data: Some(data), .. } => data,
        TextureFormat::VecMipBGRAu8_32 { data: Some(data), .. } => data,
        _ => return false,
    };
    data[..(SIDE * SIDE) as usize].iter().all(|&p| p == expected)
}

/// A pass that records what a painter draws, with no GPU behind it.
struct Screen {
    painter: DisplayListPainter,
    pass: DrawPass,
    draws: DrawList2d,
}

impl Screen {
    fn new(cx: &mut Cx) -> Self {
        let painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let pass = DrawPass::new(cx);
        pass.set_size(cx, dvec2(16., 16.));
        Self { painter, pass, draws: DrawList2d::new(cx) }
    }

    /// Paints `items` once; the draws that found no picture.
    fn paint(&mut self, cx: &mut Cx, store: &mut WebResourceStore, items: &[DisplayItem]) -> usize {
        let mut list = DisplayList::new(Size::new(16., 16.), Size::new(16., 16.), Color::WHITE);
        for item in items {
            list.push(item.clone());
        }
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut drawing = Cx2d::new(&mut draw);
        drawing.begin_pass(&self.pass, None);
        self.draws.begin_always(&mut drawing);
        drawing.begin_root_turtle(dvec2(16., 16.), Layout::flow_down());
        self.painter.paint(&mut drawing, dvec2(0., 0.), &list, store);
        drawing.end_pass_sized_turtle();
        self.draws.end(&mut drawing);
        drawing.end_pass(&self.pass);
        self.painter.missing_resources
    }
}

#[test]
fn an_evicted_picture_back_in_view_decodes_on_a_worker_and_draws_once_uploaded() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut screen = Screen::new(&mut cx);
        let mut store = WebResourceStore::new();
        let id = ImageHandle(7);
        store.put_image_rgba_with_encoded(&mut cx, id, SIDE, SIDE, &pixels(7), &encoded(7), 0).unwrap();
        let generation = store.image(id).unwrap().generation;
        let draw = |x: f32, y: f32| DisplayItem::DrawImage { rect: Rect::new(x, y, 4., 4.), image: id };
        assert_eq!(screen.paint(&mut cx, &mut store, &[draw(0., 0.)]), 0);

        // It scrolls away and its texture is evicted; then three draws show it again.
        assert_eq!(store.shed_background_memory(), PICTURE);
        let missing = screen.paint(&mut cx, &mut store, &[draw(0., 0.), draw(6., 0.), draw(0., 6.)]);
        let work = store.image_work_stats();
        assert_eq!((missing, work.ui_decodes, work.dispatched, work.uploaded), (3, 0, 1, 0),
            "the paint draws without the picture and asks one worker for it");
        assert!(store.image(id).is_none(), "the paint that asked put the picture on the GPU");

        // A paint after the worker finished uploads the picture and draws it.
        while screen.paint(&mut cx, &mut store, &[draw(0., 0.)]) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let work = store.image_work_stats();
        assert_eq!((work.ui_decodes, work.dispatched, work.uploaded, work.failed, work.pending), (0, 1, 1, 0, 0));
        assert_eq!(store.image(id).map(|image| image.generation), Some(generation), "the caches keyed by its generation lost it");
        assert!(shows(&mut cx, &store, 7, 7));
        assert_eq!(store.image_restorations(), 1);

        // Bytes that do not decode leave their picture undrawn and are asked for once.
        let broken = ImageHandle(8);
        store.put_image_encoded(&mut cx, broken, SIDE, SIDE, b"qoif, but not a picture", 0).unwrap();
        let lost = DisplayItem::DrawImage { rect: Rect::new(6., 6., 4., 4.), image: broken };
        while { screen.paint(&mut cx, &mut store, &[lost.clone()]); store.image_work_stats().failed == 0 } {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(screen.paint(&mut cx, &mut store, &[lost]), 1);
        let work = store.image_work_stats();
        assert_eq!((work.ui_decodes, work.dispatched, work.failed, work.pending), (0, 2, 1, 0));
    });
}

#[test]
fn a_burst_of_fifty_decoded_pictures_uploads_a_bounded_share_each_paint_and_drops_none() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let decoded = |store: &mut WebResourceStore, cx: &mut Cx, pictures: usize| {
            while { store.poll_image_work(cx); store.image_work_stats().decoded_waiting < pictures } {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // A paint may upload four of these pictures.
        store.set_image_upload_bytes(4 * PICTURE);
        for n in 0..50 {
            store.put_image_encoded(&mut cx, ImageHandle(n as u64), SIDE, SIDE, &encoded(n), 0).unwrap();
        }
        // The workers decode all fifty. Nothing is uploaded between paints.
        decoded(&mut store, &mut cx, 50);
        assert_eq!(store.image_memory_stats().resident_textures, 0);

        let mut paints = Vec::new();
        while store.image_work_stats().pending > 0 {
            paints.push(store.upload_decoded_images(&mut cx));
        }
        assert_eq!(paints, [[4; 12].as_slice(), &[2]].concat(), "a paint uploads its share and leaves the rest to the next");
        let work = store.image_work_stats();
        assert_eq!((work.uploaded, work.most_uploads_in_a_paint, work.failed, work.discarded, work.ui_decodes), (50, 4, 0, 0, 0));
        for n in 0..50 {
            assert!(shows(&mut cx, &store, n as u64, n), "picture {n} was dropped or took another's pixels");
        }

        // A picture larger than a paint's whole share still goes up: one a paint.
        store.set_image_upload_bytes(1);
        for n in 50..53 {
            store.put_image_encoded(&mut cx, ImageHandle(n as u64), SIDE, SIDE, &encoded(n), 0).unwrap();
        }
        decoded(&mut store, &mut cx, 3);
        let paints: Vec<usize> = (0..3).map(|_| store.upload_decoded_images(&mut cx)).collect();
        assert_eq!((paints, store.image_work_stats().pending), (vec![1, 1, 1], 0));
        assert!((50..53).all(|n| shows(&mut cx, &store, n as u64, n)));
    });
}

#[test]
fn five_thousand_pictures_evict_in_use_order_within_the_byte_budget_at_constant_cost() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        const KEPT: usize = 64;
        const PICTURES: usize = 5000;
        store.set_image_budget_bytes(KEPT * PICTURE);
        let (rgba, bytes) = (pixels(1), encoded(1));
        // The tick of each picture's last use, as the store should remember it.
        let mut last_use = vec![0u64; PICTURES];
        let mut uses = 0;
        for n in 0..PICTURES {
            store.put_image_rgba_with_encoded(&mut cx, ImageHandle(n as u64), SIDE, SIDE, &rgba, &bytes, 0).unwrap();
            uses += 1;
            last_use[n] = uses;
            // Scrolling back and forth uses older pictures again, out of order.
            if n % 3 == 0 {
                for back in [n / 2, n.saturating_sub(7), n.saturating_sub(40)] {
                    if store.image(ImageHandle(back as u64)).is_some() {
                        uses += 1;
                        last_use[back] = uses;
                    }
                }
            }
            let held = store.image_memory_stats().resident_bytes;
            assert!(held <= KEPT * PICTURE, "after picture {n} the GPU holds {held} bytes");
        }
        let stats = store.image_memory_stats();
        assert_eq!((stats.resident_textures, stats.evicted_backed, stats.evictions), (KEPT, PICTURES - KEPT, (PICTURES - KEPT) as u64));
        let steps = store.image_work_stats().lru_steps;
        assert!(steps >= stats.evictions && steps <= 2 * uses, "eviction looked at {steps} use items for {uses} uses");

        // What stayed is what was used last.
        let mut order: Vec<usize> = (0..PICTURES).collect();
        order.sort_unstable_by_key(|&n| std::cmp::Reverse(last_use[n]));
        for (rank, &n) in order.iter().enumerate() {
            assert_eq!(store.image(ImageHandle(n as u64)).is_some(), rank < KEPT, "picture {n}, number {rank} by last use");
        }
    });
}

#[test]
fn pixels_put_without_encoded_bytes_leave_the_gpu_once_a_worker_encoded_them() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        const BUDGET: usize = 2 * PICTURE;
        store.set_image_budget_bytes(BUDGET);
        for n in 0..6 {
            store.put_image_rgba(&mut cx, ImageHandle(n as u64), SIDE, SIDE, &pixels(n)).unwrap();
        }
        let stats = store.image_memory_stats();
        assert_eq!((stats.resident_bytes, stats.evictions, stats.compressed_bytes), (6 * PICTURE, 0, 0),
            "a picture was dropped before it could decode again");

        // Paints come and go: workers encode the least recently used pictures, which then leave.
        let settle = |store: &mut WebResourceStore, cx: &mut Cx| {
            while {
                store.upload_decoded_images(cx);
                let work = store.image_work_stats();
                work.pending + work.encoding > 0 || store.image_memory_stats().resident_bytes > BUDGET
            } {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        settle(&mut store, &mut cx);
        let stats = store.image_memory_stats();
        assert_eq!((stats.resident_textures, stats.evicted_backed, stats.evictions), (2, 4, 4));
        let work = store.image_work_stats();
        assert!(work.backed >= 4 && work.ui_decodes == 0, "{work:?}");

        // Drawn again, each comes back with the pixels it was put with, within the budget.
        for n in 0..6 {
            if store.image(ImageHandle(n as u64)).is_none() {
                assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(n as u64)).is_none(), "a paint waited for picture {n}");
                settle(&mut store, &mut cx);
            }
            assert!(shows(&mut cx, &store, n as u64, n), "picture {n} lost its pixels");
        }
        assert_eq!(store.image_work_stats().ui_decodes, 0);
    });
}

struct Decoder;
impl FrameRelease for Decoder {}

/// A decoded picture in GPU memory, leased from `decoder`.
fn picture(frame_id: u64, decoder: &Arc<Decoder>) -> VideoFrameSurface {
    VideoFrameSurface {
        frame_id, pts_ns: 0, duration_ns: 1, width: 4, height: 2, orientation: Default::default(),
        color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarNv12,
        backing: VideoFrameBacking::GpuHandle { handle: frame_id, full_chroma: false, scanout_capable: false },
        lease: Some(FrameLease::new(decoder.clone())),
    }
}

/// Whether the decoder has its picture back: no lease on it is left.
fn returned(decoder: &Arc<Decoder>) -> bool {
    Arc::strong_count(decoder) == 1
}

#[test]
fn a_video_picture_goes_back_to_its_decoder_only_behind_the_draws_that_sampled_it() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut screen = Screen::new(&mut cx);
        let mut store = WebResourceStore::new();
        let video = VideoHandle(1);
        let decoders: Vec<Arc<Decoder>> = (0..4).map(|_| Arc::new(Decoder)).collect();
        let quad = DisplayItem::DrawVideo { rect: Rect::new(1., 1., 8., 8.), video };

        // A picture no draw sampled goes back the moment the next one is shown.
        store.put_video_frame(&mut cx, video, picture(1, &decoders[0]));
        store.put_video_frame(&mut cx, video, picture(2, &decoders[1]));
        assert!(returned(&decoders[0]) && !returned(&decoders[1]));
        assert_eq!(WebResourceStore::poll_surface_retirement(&mut cx), 0);

        // One a recording sampled stays leased while that recording names it,
        assert_eq!(screen.paint(&mut cx, &mut store, &[quad.clone()]), 0);
        store.put_video_frame(&mut cx, video, picture(3, &decoders[2]));
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[1])), (1, false), "a recorded draw still samples the picture");
        // and goes back once the recording names the next picture and no submitted frame is left to read it.
        assert_eq!(screen.paint(&mut cx, &mut store, &[quad.clone()]), 0);
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[1])), (0, true));

        // The stream ends with its picture in a recording: the Cx keeps the picture.
        store.remove_video(video);
        assert!(store.video(video).is_none());
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[2])), (1, false), "ending the stream released a picture a recorded draw samples");
        assert_eq!(screen.paint(&mut cx, &mut store, &[quad.clone()]), 1);
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[2])), (0, true));

        // A page closed with a drawn picture leaves it to the Cx as well.
        store.put_video_frame(&mut cx, video, picture(4, &decoders[3]));
        assert_eq!(screen.paint(&mut cx, &mut store, &[quad]), 0);
        drop(store);
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[3])), (1, false), "closing the page released a picture a recorded draw samples");
        assert_eq!(screen.paint(&mut cx, &mut WebResourceStore::new(), &[]), 0);
        assert_eq!((WebResourceStore::poll_surface_retirement(&mut cx), returned(&decoders[3])), (0, true));
    });
}
