#![forbid(unsafe_code)]

use super::lru::{ImageEntry, ImageState};
use super::*;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    crate::script_mod(vm);
}

fn put_picture(store: &mut WebResourceStore, cx: &mut Cx, frame_id: u64, handle: u64, size: [u32; 2], full_chroma: bool) -> (Texture, Texture) {
    let id = VideoHandle(1);
    store.put_video_frame(cx, id, VideoFrameSurface {
        frame_id, pts_ns: frame_id as i64, duration_ns: 1, width: size[0], height: size[1],
        orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarNv12,
        backing: VideoFrameBacking::GpuHandle { handle, full_chroma, scanout_capable: false }, lease: None,
    });
    let WebVideoTextures::BiplanarGpu { y, uv, .. } = &store.video(id).unwrap().textures else { panic!("expected planes") };
    (y.clone(), uv.clone())
}

#[test]
fn document_surfaces_pin_recordings_and_retry_after_receipts() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let video = VideoHandle(1);
        let baseline = WebResourceStore::surface_retirement_stats(&cx);
        let mut draws = Vec::new();
        let last = crate::FRAMES_BEHIND as u64 + 1;
        // Keep both planes of every draw alive without submitting any GPU work.
        for id in 1..=last {
            assert!(store.video_admits(&mut cx, video));
            draws.push(put_picture(&mut store, &mut cx, id, id, [4, 2], false));
            store.surface_drawn(ExternalSurfaceId::Video(video));
        }
        assert_eq!(WebResourceStore::poll_surface_retirement(&mut cx), crate::FRAMES_BEHIND);
        let counts = store.surface_table_stats();
        assert_eq!((counts.video_pictures, counts.peak_video_pictures), (last, last));
        assert_eq!((counts.video_coded_bytes, counts.peak_video_coded_bytes), (last * 12, last * 12));
        assert!(!store.video_admits(&mut cx, video));
        assert!(store.video_admits(&mut cx, VideoHandle(2)), "pressure belongs to the stream");
        let refused = put_picture(&mut store, &mut cx, last + 1, last + 1, [4, 2], false);
        assert_eq!(refused.0.texture_id(), draws.last().unwrap().0.texture_id());
        assert_eq!(store.video(video).unwrap().frame_id, last);
        drop(refused);
        let (y, uv) = draws.remove(0);
        drop(y);
        assert!(!store.video_admits(&mut cx, video), "the chroma draw is still live");
        drop(uv);
        assert!(store.video_admits(&mut cx, video));
        // A superseded picture that never reached a recording goes straight back.
        drop(put_picture(&mut store, &mut cx, last + 1, last + 1, [4, 2], false));
        store.remove_video(video);
        let stats = WebResourceStore::surface_retirement_stats(&cx);
        assert_eq!(stats.taken - baseline.taken, last + 1);
        assert_eq!(stats.returned - baseline.returned, 2);
        assert_eq!(stats.waiting, crate::FRAMES_BEHIND as u64);
        let counts = store.surface_table_stats();
        assert_eq!(counts.video_pictures, stats.waiting);
        assert_eq!((counts.video_coded_bytes, counts.peak_video_coded_bytes), (stats.waiting * 12, last * 12));
        drop(store);
        assert_eq!(WebResourceStore::poll_surface_retirement(&mut cx), crate::FRAMES_BEHIND);
        drop(draws);
        assert_eq!(WebResourceStore::poll_surface_retirement(&mut cx), 0);
        let stats = WebResourceStore::surface_retirement_stats(&cx);
        assert_eq!(stats.returned - baseline.returned, last + 1);
        assert_eq!((stats.leaked_leases, stats.forced_evictions), (0, 0));
    });
}

#[test]
fn deferred_pictures_charge_the_known_layout_until_superseded() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let video = VideoHandle(1);
        for (frame_id, width, height, layout, full_chroma, coded) in [
            (1, 1920, 1080, VideoPixelLayout::GpuBiplanarNv12, false, 3_110_400),
            (2, 3840, 2160, VideoPixelLayout::GpuBiplanarNv12, false, 12_441_600),
            (3, 3840, 2160, VideoPixelLayout::GpuBiplanarP010, false, 24_883_200),
            (4, 3840, 2160, VideoPixelLayout::GpuBiplanarP010, true, 49_766_400),
            (5, 1920, 1080, VideoPixelLayout::GpuExternalVideo, false, 0),
        ] {
            assert!(store.defer_video_frame(&mut cx, video, VideoFrameSurface {
                frame_id, pts_ns: frame_id as i64, duration_ns: 1, width, height,
                orientation: Default::default(), color: VideoColorSpace::BT709, layout,
                backing: VideoFrameBacking::GpuHandle { handle: frame_id, full_chroma, scanout_capable: false }, lease: None,
            }));
            let stats = store.surface_table_stats();
            assert_eq!((stats.video_pictures, stats.peak_video_pictures), (1, 1));
            assert_eq!((stats.video_coded_bytes, stats.video_unknown_size), (coded, u64::from(coded == 0)));
        }
        store.remove_video(video);
        let stats = store.surface_table_stats();
        assert_eq!((stats.video_pictures, stats.video_coded_bytes, stats.video_unknown_size), (0, 0, 0));
        assert_eq!(stats.peak_video_coded_bytes, 49_766_400);
    });
}

#[test]
fn video_transfers_count_real_imports_and_even_failed_readbacks() {
    use crate::wt::media::FrameRelease;
    struct Readback(AtomicU64);
    impl FrameRelease for Readback {
        fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
            (self.0.fetch_add(1, Ordering::Relaxed) == 0).then(|| (1, 1, vec![30, 66, 94, 255]))
        }
    }
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let id = VideoHandle(1);
        let actual = Arc::new(Readback(AtomicU64::new(0)));
        let picture = |frame_id| VideoFrameSurface {
            frame_id, pts_ns: frame_id as i64, duration_ns: 1, width: 4, height: 2,
            orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarNv12,
            backing: VideoFrameBacking::HostRef(frame_id), lease: Some(FrameLease::new(actual.clone())),
        };
        assert!(store.put_video_frame(&mut cx, id, picture(1)));
        assert!(store.put_video_frame(&mut cx, id, picture(1)), "same picture must not read twice");
        assert!(!store.put_video_frame(&mut cx, id, picture(2)));
        assert_eq!(store.video(id).unwrap().frame_id, 1, "an unusable input did not replace the picture");
        let mut direct = picture(3);
        direct.backing = VideoFrameBacking::GpuHandle { handle: 3, full_chroma: false, scanout_capable: false };
        assert!(store.defer_video_frame(&mut cx, id, direct));
        assert_eq!(store.surface_table_stats().video_gpu_imports, 0);
        for _ in 0..2 {
            assert_eq!(store.video_for_paint(&mut cx, id).unwrap().frame_id, 3);
        }
        let stats = store.surface_table_stats();
        assert_eq!((stats.video_gpu_imports, stats.video_cpu_uploads, stats.video_deferred), (1, 1, 1));
        assert_eq!((stats.video_rejected, stats.backpressured), (1, 0));
        assert_eq!(stats.video_readback_requests, 2);
        assert_eq!(stats.video_readback_requests, actual.0.load(Ordering::Relaxed));
    });
}

#[test]
fn shared_canvas_reuses_an_import_only_after_the_recorded_slot_is_returned() {
    use crate::wt::{GpuFenceToken, GpuSurfaceBroker, GpuTextureFormat, InMemorySurfaceBroker, LeaseError,
        SurfacePlaneLayout, SurfaceProducerKind, SurfaceSlotSpec, SurfaceSlotState};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let canvas = CanvasHandle(20);
        let broker = Arc::new(InMemorySurfaceBroker::new());
        let slots = (1..=2).map(|backing_alloc| SurfaceSlotSpec {
            backing_alloc, vram_bytes: 64, width: 4, height: 4,
            format: GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8,
        }).collect();
        let (surface, _) = broker.create_surface(9, 7, SurfaceProducerKind::WebGpu, slots).unwrap();
        let picture = || {
            let token = broker.acquire_for_producer(surface, 7).unwrap();
            broker.submit_frame(token, GpuFenceToken(0)).unwrap();
            let lease = GpuSurfaceLease::acquire(broker.clone(), surface, None).unwrap();
            GpuCanvasSurface {
                frame_id: token.frame_seq, width: 4, height: 4, lease: Some(lease),
                backing: GpuCanvasBacking::SharedNative { handle: token.backing_alloc, flip_y: true },
            }
        };
        assert!(store.put_canvas_gpu(&mut cx, canvas, picture()));
        store.surface_drawn(ExternalSurfaceId::Canvas(canvas));
        let first = store.canvas_lease(canvas).unwrap().token().slot;
        let recording = store.canvas(canvas).unwrap().texture.clone();
        let imported = recording.texture_id();
        assert!(store.put_canvas_gpu(&mut cx, canvas, picture()));
        let queue = cx.global::<SurfaceRetirement<SurfacePicture>>().clone();
        assert_eq!(queue.poll(FrameSerials { submitted: 5, completed: 5 }), 1);
        assert_eq!(broker.acquire_for_producer(surface, 7), Err(LeaseError::Backpressure));
        drop(recording);
        assert_eq!(queue.poll(FrameSerials { submitted: 8, completed: 7 }), 1);
        assert!(matches!(broker.state(first), Some(SurfaceSlotState::CompositorOwned { .. })));
        assert_eq!(queue.poll(FrameSerials { submitted: 9, completed: 8 }), 0);
        assert_eq!(broker.state(first), Some(SurfaceSlotState::Free));
        assert!(store.put_canvas_gpu(&mut cx, canvas, picture()));
        assert_eq!(store.canvas_lease(canvas).unwrap().token().slot, first);
        assert_eq!(store.canvas(canvas).unwrap().texture.texture_id(), imported);
        store.shed_background_memory();
        assert!(store.imports.is_empty());
        assert_eq!(store.canvas(canvas).unwrap().texture.texture_id(), imported);
        // A CPU canvas must never treat an imported texture as an upload buffer.
        store.surface_drawn(ExternalSurfaceId::Canvas(canvas));
        store.put_rgba(&mut cx, canvas, 4, 4, &[115; 64]);
        assert_ne!(store.canvas(canvas).unwrap().texture.texture_id(), imported);
        assert!(store.canvas_lease(canvas).is_none());
        assert_eq!(queue.poll(FrameSerials { submitted: 9, completed: 9 }), 0);
        assert_eq!(broker.state(first), Some(SurfaceSlotState::Free));

        let hidden = picture();
        let hidden_slot = hidden.lease_token().unwrap().slot;
        store.defer_canvas_gpu(canvas, hidden);
        assert!(store.canvas(canvas).is_none());
        assert!(store.imports.is_empty(), "a hidden slot must not be imported");
        let latest = picture();
        let slot = latest.lease_token().unwrap().slot;
        store.defer_canvas_gpu(canvas, latest);
        assert_eq!(broker.state(hidden_slot), Some(SurfaceSlotState::Free));
        assert!(store.canvas_for_paint(&mut cx, canvas).is_some());
        assert_eq!(store.canvas_lease(canvas).unwrap().token().slot, slot);
        store.remove_canvas(canvas);
        assert_eq!(broker.state(slot), Some(SurfaceSlotState::Free));
    });
}

#[test]
fn video_pictures_are_imported_for_one_showing_each() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        for n in [8, 64] {
            let mut store = WebResourceStore::new();
            let mut ids = std::collections::HashSet::new();
            // A decoder cycles through `n` surfaces: none stays imported after its picture left.
            for i in 0..10 * n {
                let (y, uv) = put_picture(&mut store, &mut cx, i + 1, i % n, [4, 2], false);
                ids.insert(y.texture_id());
                ids.insert(uv.texture_id());
            }
            assert_eq!(ids.len() as u64, 2 * 10 * n);
        }
    });
}

#[test]
fn video_picture_imports_follow_the_stream_and_its_format() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        let mut previous = put_picture(&mut store, &mut cx, 1, 7, [4, 2], false);
        for (frame, size, full) in [(2, [8, 2], false), (3, [8, 4], false), (4, [8, 4], true)] {
            let next = put_picture(&mut store, &mut cx, frame, 7, size, full);
            assert_ne!(previous.0, next.0);
            assert_ne!(previous.1, next.1);
            assert_eq!(previous.0.readers(), 1);
            previous = next;
        }
        let id = VideoHandle(1);
        store.remove_video(id);
        assert!(store.video(id).is_none());
        assert_eq!((previous.0.readers(), previous.1.readers()), (1, 1));
        let (y, uv) = put_picture(&mut store, &mut cx, 5, 7, [8, 4], true);
        assert_ne!(y, previous.0);
        assert_ne!(uv, previous.1);
        store.clear();
        assert_eq!((y.readers(), uv.readers()), (1, 1));
    });
}

/// A QOI file of `width x height` RGBA pixels, each stored whole (`QOI_OP_RGBA`).
fn encode_qoi(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = b"qoif".to_vec();
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[4, 0]);
    for px in rgba.chunks_exact(4) {
        out.push(0xff);
        out.extend_from_slice(px);
    }
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    out
}

fn solid(width: u32, height: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat(width as usize * height as usize)
}

fn resident(store: &WebResourceStore, id: u64) -> bool {
    store.images.get(&ImageHandle(id)).is_some_and(|entry| entry.texture().is_some())
}

fn evicted(store: &WebResourceStore, id: u64) -> bool {
    matches!(store.images.get(&ImageHandle(id)).map(|entry| &entry.state), Some(ImageState::Evicted { .. }))
}

/// Uploads, as paints do, until the decodes asked of workers are on the GPU.
fn settle(store: &mut WebResourceStore, cx: &mut Cx) {
    while { store.upload_decoded_images(cx); store.image_work_stats().pending > 0 } {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The store's counts against the ones recomputed from its entries.
fn assert_accounting(store: &WebResourceStore, step: &str) {
    let textures: Vec<&WebTexture> = store.images.values().filter_map(ImageEntry::texture).collect();
    let stats = store.image_memory_stats();
    assert_eq!(stats.resident_textures, textures.len(), "{step}: the resident texture count drifted");
    let bytes = textures.iter().map(|t| u64::from(t.width) * u64::from(t.height) * 4).sum::<u64>();
    assert_eq!(stats.resident_bytes, usize::try_from(bytes).unwrap_or(usize::MAX), "{step}: the resident byte count drifted");
    let compressed = store.images.values().filter_map(ImageEntry::compressed).map(|b| b.len()).sum::<usize>();
    assert_eq!(stats.compressed_bytes, compressed, "{step}: the compressed byte count drifted");
    assert_eq!(store.image_cache_counter().entries as usize, textures.len(), "{step}: the cache counter's entries are not the resident textures");
    let evictable = store.images.values().filter(|entry| entry.is_evictable()).count();
    assert_eq!(store.lru.evictable_textures, evictable, "{step}: the evictable texture count drifted");
}

#[test]
fn image_lru_evicts_oldest_textures_within_budget_and_preserves_compressed_backing() {
    let defaults = WebResourceStore::default();
    assert_eq!(defaults.lru.image_budget_bytes, DEFAULT_IMAGE_BUDGET_BYTES, "a default store must not budget zero bytes");
    assert_eq!(defaults.lru.compressed_budget_bytes, DEFAULT_COMPRESSED_BUDGET_BYTES);
    assert_eq!((DEFAULT_IMAGE_BUDGET_BYTES, DEFAULT_COMPRESSED_BUDGET_BYTES), (64 << 20, 32 << 20));
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        const PICTURE: usize = 4 * 4 * 4;
        let qoi = |shade: u8| encode_qoi(4, 4, &solid(4, 4, [shade, 0, 0, 255]));
        let qoi_len = qoi(0).len();

        // Three pictures fit; 1 has no encoded bytes. Looking 1 up makes it the most recent: 2, 3, 1.
        let mut store = WebResourceStore::new();
        store.set_image_budget_bytes(3 * PICTURE);
        store.put_image_rgba(&mut cx, ImageHandle(1), 4, 4, &solid(4, 4, [0, 0, 0, 255])).unwrap();
        for id in [2, 3] {
            assert_eq!(store.put_encoded_image(&mut cx, ImageHandle(id), &qoi(id as u8)), Ok((4, 4)));
        }
        assert!(store.image(ImageHandle(1)).is_some());
        let generation_2 = store.images[&ImageHandle(2)].texture().unwrap().generation;
        store.put_encoded_image(&mut cx, ImageHandle(4), &qoi(4)).unwrap();
        assert!(evicted(&store, 2), "the least recently used texture was not evicted to its encoded bytes");
        assert!([1, 3, 4].iter().all(|&id| resident(&store, id)), "a more recently used texture was evicted");
        assert!(store.image(ImageHandle(2)).is_none(), "image() cannot decode an evicted picture again");
        let stats = ImageMemoryStats { resident_textures: 3, resident_bytes: 3 * PICTURE, evicted_backed: 1, compressed_bytes: 3 * qoi_len, evictions: 1 };
        assert_eq!(store.image_memory_stats(), stats);
        assert_accounting(&store, "first eviction");

        // Lookups make 1 the oldest, but without encoded bytes it cannot decode again: it stays
        // on the GPU, and the oldest picture that can (3) is evicted instead.
        assert!(store.image(ImageHandle(3)).is_some() && store.image(ImageHandle(4)).is_some());
        store.put_encoded_image(&mut cx, ImageHandle(5), &qoi(5)).unwrap();
        assert!(resident(&store, 1), "eviction dropped a picture without encoded bytes");
        assert!(evicted(&store, 3) && [4, 5].iter().all(|&id| resident(&store, id)), "the oldest backed texture was not the one evicted");
        assert_eq!(store.image_memory_stats().evictions, 2);
        assert_accounting(&store, "keeping an unbacked picture");

        // Scrolling back to 2 decodes it again with its generation, evicting the oldest other
        // backed picture (4, as 3 is already off the GPU); 1 stays.
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(2)).is_none(), "a paint waited for a decode");
        settle(&mut store, &mut cx);
        let texture = store.image(ImageHandle(2)).expect("an evicted picture with encoded bytes decodes again");
        assert_eq!((texture.width, texture.height, texture.generation), (4, 4, generation_2));
        assert!([3, 4].iter().all(|&id| evicted(&store, id)) && [1, 2, 5].iter().all(|&id| resident(&store, id)));
        assert_eq!(store.image_memory_stats().evictions, 3);
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(5)).is_some(), "a resident picture is returned as it is");
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(1)).is_some(), "a resident picture without encoded bytes is returned as it is");
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(99)).is_none());
        assert_eq!(store.image_memory_stats().evictions, 3, "ensuring resident pictures evicted another");
        assert_accounting(&store, "decoding again");

        // A picture larger than the whole budget stays: every backed picture is evicted for it,
        // and the unbacked ones (1, 6) stay on the GPU over the budget, never dropped.
        store.put_image_rgba(&mut cx, ImageHandle(6), 16, 16, &solid(16, 16, [9, 9, 9, 255])).unwrap();
        assert!([1, 6].iter().all(|&id| resident(&store, id)), "eviction dropped a picture without encoded bytes");
        assert!([2, 3, 4, 5].iter().all(|&id| evicted(&store, id)), "a backed texture stayed over the budget");
        assert_eq!(store.image_memory_stats().evictions, 5);
        assert_eq!(store.lru.evictable_textures, 0);
        assert_accounting(&store, "an oversized picture");
        store.set_image_budget_bytes(3 * PICTURE);
        assert!([1, 6].iter().all(|&id| resident(&store, id)), "setting the budget dropped a picture without encoded bytes");
        assert_eq!(store.image_memory_stats().evictions, 5, "setting the budget evicted with nothing evictable");
        assert_accounting(&store, "a budget only unbacked pictures pass");
        // Replacing a stub, removing pictures and clearing all keep the counts exact. The new 2
        // is the only evictable picture and is kept, so nothing is evicted for it.
        store.put_encoded_image(&mut cx, ImageHandle(2), &encode_qoi(2, 2, &solid(2, 2, [7, 7, 7, 255]))).unwrap();
        assert!(resident(&store, 2));
        assert_eq!(store.image_memory_stats().evictions, 5, "the picture just put was evicted");
        assert_accounting(&store, "replacing a stub");
        store.remove_image(ImageHandle(2));
        store.remove_image(ImageHandle(3));
        assert_accounting(&store, "removing");
        let evictions_before_clear = store.image_memory_stats().evictions;
        store.clear();
        assert_eq!(store.image_memory_stats(), ImageMemoryStats { evictions: evictions_before_clear, ..Default::default() });

        // Discriminating recency test on backed entries: touching the older backed entry via
        // `image()` makes the newer backed entry the LRU victim when a third backed entry arrives.
        let mut lru_store = WebResourceStore::new();
        lru_store.set_image_budget_bytes(2 * PICTURE);
        lru_store.put_encoded_image(&mut cx, ImageHandle(20), &qoi(20)).unwrap();
        lru_store.put_encoded_image(&mut cx, ImageHandle(21), &qoi(21)).unwrap();
        assert!(lru_store.image(ImageHandle(20)).is_some());
        lru_store.put_encoded_image(&mut cx, ImageHandle(22), &qoi(22)).unwrap();
        assert!(evicted(&lru_store, 21), "image() touch did not refresh recency of backed entry 20");
        assert!(resident(&lru_store, 20) && resident(&lru_store, 22));
        assert_accounting(&lru_store, "discriminating backed recency");

        // Under pressure an evicted picture keeps its sole copy. Resident
        // pictures may give up their redundant copies.
        let mut store = WebResourceStore::new();
        store.set_compressed_budget_bytes(2 * qoi_len);
        store.set_image_budget_bytes(PICTURE);
        for id in [10, 11, 12] {
            store.put_encoded_image(&mut cx, ImageHandle(id), &qoi(id as u8)).unwrap();
        }
        assert!(evicted(&store, 10) && resident(&store, 11) && resident(&store, 12));
        assert!(store.images[&ImageHandle(11)].compressed().is_none(), "the oldest resident picture should only lose its encoded bytes");
        assert_eq!(store.image_memory_stats().compressed_bytes, 2 * qoi_len);
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(10)).is_none());
        settle(&mut store, &mut cx);
        assert!(resident(&store, 10));
        store.remove_image(ImageHandle(10));
        store.set_image_budget_bytes(8 * PICTURE);
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(11)).is_some());
        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(12)).is_none());
        settle(&mut store, &mut cx);
        assert!(resident(&store, 12));
        store.put_encoded_image(&mut cx, ImageHandle(13), &qoi(13)).unwrap();
        assert!(resident(&store, 11) && store.images[&ImageHandle(11)].compressed().is_none());
        assert!([12, 13].iter().all(|id| store.images[&ImageHandle(*id)].compressed().is_some()));
        assert_accounting(&store, "compressed budget");
        store.set_compressed_budget_bytes(qoi_len - 1);
        store.put_encoded_image(&mut cx, ImageHandle(14), &qoi(14)).unwrap();
        assert!(store.images[&ImageHandle(14)].compressed().is_none(), "bytes larger than their whole budget were kept");
        assert_accounting(&store, "bytes over their budget");
    });
}

#[test]
fn image_budgets_follow_the_hardware_until_set_explicitly() {
    use makepad_widgets::makepad_platform::{GpuDeviceKind, HardwareBudgets, HardwareCaps, PlatformClass};
    const MIB: usize = 1 << 20;
    const GIB: u64 = 1 << 30;
    let machine = |ram: u64, working_set: u64, kind: GpuDeviceKind, unified: bool, cores: usize| HardwareBudgets::from_caps(&HardwareCaps {
        physical_memory_bytes: ram, gpu_working_set_bytes: working_set, gpu_device_kind: kind,
        high_bandwidth_unified_gpu: unified, cpu_cores: cores, ..HardwareCaps::unknown(PlatformClass::Desktop)
    });
    let mac = machine(64 * GIB, 48 * GIB, GpuDeviceKind::Integrated, true, 12);
    let low = machine(8 * GIB, 2 * GIB, GpuDeviceKind::Discrete, false, 4);
    let limits = |store: &WebResourceStore| (store.lru.image_budget_bytes, store.lru.compressed_budget_bytes,
        store.work.upload_budget() as usize, store.work.decodes_in_flight(), store.work.decoded_waiting_bytes() as usize, store.work.encodes_in_flight());

    // Made before the GPU reported itself, a store holds the fixed budgets; then each paint
    // takes the hardware's, larger or smaller.
    let mut store = WebResourceStore::new();
    assert_eq!(limits(&store), (DEFAULT_IMAGE_BUDGET_BYTES, DEFAULT_COMPRESSED_BUDGET_BYTES, DEFAULT_IMAGE_UPLOAD_BYTES, 4, 32 * MIB, 2));
    store.follow_hardware(mac);
    assert_eq!(limits(&store), (512 * MIB, 256 * MIB, 128 * MIB, 8, 256 * MIB, 4), "a unified-memory Mac");
    store.follow_hardware(low);
    assert_eq!(limits(&store), (64 * MIB, 32 * MIB, 8 * MIB, 2, 32 * MIB, 1), "a small discrete GPU");

    // A paint frame lifts the image budget and puts the hardware's back, still followed.
    store.begin_paint_frame();
    store.follow_hardware(mac);
    assert_eq!(store.lru.image_budget_bytes, usize::MAX, "the hardware's budget took force inside a frame");
    store.end_paint_frame();
    assert_eq!(store.lru.image_budget_bytes, 512 * MIB);
    store.follow_hardware(low);
    assert_eq!(store.lru.image_budget_bytes, 64 * MIB, "ending a frame froze the hardware's budget");

    // Explicit budgets win over every later hardware reading; the rest still follow it.
    store.set_image_budget_bytes(3 * MIB);
    store.set_compressed_budget_bytes(5 * MIB);
    store.set_image_upload_bytes(7 * MIB);
    store.follow_hardware(mac);
    assert_eq!(limits(&store), (3 * MIB, 5 * MIB, 7 * MIB, 8, 256 * MIB, 4));
    store.begin_paint_frame();
    store.end_paint_frame();
    store.follow_hardware(low);
    assert_eq!(limits(&store), (3 * MIB, 5 * MIB, 7 * MIB, 2, 32 * MIB, 1));

    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        const PICTURE: usize = 4 * 4 * 4;
        let qoi = |shade: u8| encode_qoi(4, 4, &solid(4, 4, [shade, 0, 0, 255]));
        // A paint reads the Cx's budgets.
        let mut store = WebResourceStore::new();
        store.upload_decoded_images(&mut cx);
        let budgets = cx.hardware_budgets();
        assert_eq!((store.lru.image_budget_bytes, store.work.upload_budget() as usize), (budgets.texture_cache_bytes, budgets.texture_upload_bytes_per_frame));
        // A smaller hardware budget evicts now, least recently used first.
        for id in [1, 2, 3] {
            store.put_encoded_image(&mut cx, ImageHandle(id), &qoi(id as u8)).unwrap();
        }
        store.follow_hardware(HardwareBudgets { texture_cache_bytes: 2 * PICTURE, ..budgets });
        assert!(evicted(&store, 1) && resident(&store, 2) && resident(&store, 3), "a smaller hardware budget did not evict the oldest picture");
        assert_accounting(&store, "a smaller hardware budget");
    });
}

#[test]
fn decode_image_bounded_downscales_preserving_aspect_ratio_and_color() {
    let colour = [10, 200, 30, 255];
    let wide = encode_qoi(300, 100, &solid(300, 100, colour));
    let image = decode_image_bounded(&wide, 64).unwrap();
    assert_eq!((image.width, image.height, image.rgba.len()), (64, 21, 64 * 21 * 4), "300x100 into 64: the aspect ratio, rounded");
    assert!(image.rgba.chunks_exact(4).all(|px| px == colour), "a flat colour changed");
    let tall = decode_image_bounded(&encode_qoi(10, 40, &solid(10, 40, colour)), 8).unwrap();
    assert_eq!((tall.width, tall.height), (2, 8));
    let line = decode_image_bounded(&encode_qoi(300, 1, &solid(300, 1, colour)), 2).unwrap();
    assert_eq!((line.width, line.height), (2, 1), "a side went below one pixel");
    assert_eq!(decode_image_bounded(&wide, 0), decode_image(&wide), "no bound changed the picture");
    assert_eq!(decode_image_bounded(&wide, 300), decode_image(&wide), "a picture within its bound changed");

    // Area weights: [0, 90, 180] into two pixels of 1.5 each gives 90/2 / 1.5 = 30 and
    // (90/2 + 180) / 1.5 = 150.
    let ramp = [0, 0, 0, 255, 90, 90, 90, 255, 180, 180, 180, 255];
    let image = decode_image_bounded(&encode_qoi(3, 1, &ramp), 2).unwrap();
    assert_eq!(image.rgba, [30, 30, 30, 255, 150, 150, 150, 255]);
    // Colour is weighted by alpha: red beside transparent black is half-transparent red, not
    // dark red; transparent pixels average to transparent.
    let edge = [255, 0, 0, 255, 0, 0, 0, 0];
    assert_eq!(decode_image_bounded(&encode_qoi(2, 1, &edge), 1).unwrap().rgba, [255, 0, 0, 128]);
    let clear = [50, 60, 70, 0, 80, 90, 100, 0];
    assert_eq!(decode_image_bounded(&encode_qoi(2, 1, &clear), 1).unwrap().rgba, [0, 0, 0, 0]);
    assert!(decode_image_bounded(b"not a picture", 16).is_err());
}

#[test]
fn shed_background_memory_frees_resident_bytes_and_retains_evicted_stubs() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut store = WebResourceStore::new();
        // Grow the table and empty it again, so it has capacity to shed.
        for id in 100..200 {
            store.put_image_rgba(&mut cx, ImageHandle(id), 1, 1, &[0, 0, 0, 255]).unwrap();
        }
        for id in 100..200 {
            store.remove_image(ImageHandle(id));
        }
        let grown = store.images.capacity();
        let large = encode_qoi(40, 20, &solid(40, 20, [1, 2, 3, 255]));
        let small = encode_qoi(4, 4, &solid(4, 4, [4, 5, 6, 255]));
        assert_eq!(store.put_encoded_image_bounded(&mut cx, ImageHandle(1), &large, 10), Ok((10, 5)));
        assert_eq!(store.put_encoded_image(&mut cx, ImageHandle(2), &small), Ok((4, 4)));
        store.put_image_rgba(&mut cx, ImageHandle(3), 2, 2, &solid(2, 2, [7, 8, 9, 255])).unwrap();
        assert!(store.image(ImageHandle(1)).is_some() && store.image(ImageHandle(9)).is_none());

        assert_eq!(store.shed_background_memory(), 10 * 5 * 4 + 4 * 4 * 4, "the bytes of the pictures that decode again");
        let stats = ImageMemoryStats {
            resident_textures: 1, resident_bytes: 2 * 2 * 4, evicted_backed: 2,
            compressed_bytes: large.len() + small.len(), evictions: 2,
        };
        assert_eq!(store.image_memory_stats(), stats);
        assert!(evicted(&store, 1) && evicted(&store, 2) && resident(&store, 3), "a picture without encoded bytes was shed");
        let counter = store.image_cache_counter();
        assert_eq!((counter.hits, counter.misses, counter.entries), (0, 0, 1), "the lookups were not reset");
        assert!(store.images.capacity() < grown, "the image table kept its capacity ({grown})");
        assert_eq!(store.shed_background_memory(), 0, "a second shed freed bytes");
        assert_accounting(&store, "shed");

        assert!(store.ensure_image_for_paint(&mut cx, ImageHandle(1)).is_none());
        settle(&mut store, &mut cx);
        let texture = store.image(ImageHandle(1)).expect("a shed picture decodes again");
        assert_eq!((texture.width, texture.height), (10, 5), "it decoded again without the bound it was put with");
        assert_eq!(store.image_cache_counter().hits, 1);
        assert_accounting(&store, "decoding a shed picture again");
    });
}
