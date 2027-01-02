#![forbid(unsafe_code)]

//! Device-level tests of 2D canvases whose pixels live on the GPU (`canvas2d_execute`,
//! `canvas2d_draw_planar`, `upload_video_texture`). Pixels are read back from the GPU; a
//! headless session must refuse with `Unsupported`, and its pixel checks are skipped.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use makepad_web_gpu_core::{HalGpuBackend, HalGpuDevice, PlanarPicture, YuvColor, YuvMatrix};
use makepad_web_types::{
    CanvasSurfaceDesc, Color, FilterOp, GpuBackend, GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvas2dShadow,
    GpuCanvas2dSource, GpuCanvasBacking, GpuCommand, GpuCompositeOp, GpuDevice, GpuDeviceEvent, GpuError, GpuSurfaceId,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc, GpuTextureFormat, GpuTextureId, GpuTextureUsage,
    GpuTextureWriteDst, GpuUnpack, GpuUnpackColor, GpuUploadChannels, Point, ReadbackTarget, SurfacePlaneLayout,
    VideoTextureUploadDesc, Web3dApi,
};

const ORIGIN: &str = "https://canvas2d.test";
const RED: [f32; 4] = [1., 0., 0., 1.];
const BLUE: [f32; 4] = [0., 0., 1., 1.];
const WHITE: [f32; 4] = [1.; 4];
const CLEAR: Px = [0; 4];

type Px = [u8; 4];

/// A WebGPU device that draws 2D canvases, or `None` once a headless one refused honestly.
fn device(backend: &HalGpuBackend) -> Option<HalGpuDevice> {
    let mut dev = backend.create_hal_device(ORIGIN, Web3dApi::WebGpu).unwrap();
    eprintln!("canvas2d backend: {}", backend.stats_snapshot().backend_name);
    if dev.supports_canvas2d() { return Some(dev); }
    assert!(dev.is_headless(), "only a headless session refuses GPU canvases");
    let id = canvas(&mut dev, sized(4, 4));
    assert!(matches!(dev.canvas2d_execute(id, &[fill([0., 0., 1., 1.], RED)]), Err(GpuError::Unsupported(_))));
    None
}

fn sized(width: u32, height: u32) -> CanvasSurfaceDesc {
    CanvasSurfaceDesc { width, height, depth: false, antialias: false, ..CanvasSurfaceDesc::default() }
}

fn canvas(dev: &mut HalGpuDevice, desc: CanvasSurfaceDesc) -> GpuSurfaceId { dev.create_canvas2d_surface(desc).unwrap() }

fn fill(rect: [f32; 4], color: [f32; 4]) -> GpuCanvas2dOp { GpuCanvas2dOp::FillRect { rect, color, draw: GpuCanvas2dDraw::default() } }

fn clear(rect: [f32; 4], transform: [f32; 6]) -> GpuCanvas2dOp {
    GpuCanvas2dOp::FillRect { rect, color: [0.; 4], draw: GpuCanvas2dDraw { transform, composite: GpuCompositeOp::Clear, ..Default::default() } }
}

/// The AGX driver has no 16-bit integer formats, and keeps one level per texture.
fn is_agx(backend: &HalGpuBackend) -> bool { backend.backend_name() == "hal-agx" }

fn filtered(rect: [f32; 4], color: [f32; 4], filters: Vec<FilterOp>) -> GpuCanvas2dOp {
    GpuCanvas2dOp::FillRect { rect, color, draw: GpuCanvas2dDraw { filters, ..GpuCanvas2dDraw::default() } }
}

fn image(source: GpuCanvas2dSource, source_rect: [f32; 4], dest_rect: [f32; 4]) -> GpuCanvas2dOp {
    GpuCanvas2dOp::DrawImage { source, source_rect, dest_rect, smoothing: false, origin_clean: true, draw: GpuCanvas2dDraw::default() }
}

fn put(rect: [u32; 4], pixels: &[Px]) -> GpuCanvas2dOp {
    GpuCanvas2dOp::PutPixels { rect, rgba8: Arc::new(pixels.concat()) }
}

fn read(dev: &mut HalGpuDevice, id: GpuSurfaceId, rect: [u32; 4]) -> Vec<Px> {
    let bytes = dev.readback_texture(ReadbackTarget::Canvas(id), rect).unwrap();
    bytes.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]]).collect()
}

fn read_texture(dev: &mut HalGpuDevice, id: GpuTextureId, mip_level: u32, rect: [u32; 4]) -> Vec<Px> {
    let bytes = dev.readback_texture(ReadbackTarget::Texture { id, mip_level, array_layer: 0 }, rect).unwrap();
    bytes.chunks_exact(4).map(|p| [p[0], p[1], p[2], p[3]]).collect()
}

fn check(got: Px, want: Px, tolerance: u8, what: &str) {
    assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= tolerance), "{what}: {got:?}, want {want:?} (±{tolerance})");
}

fn premultiplied(p: Px) -> Px {
    let times_alpha = |c: u8| ((u32::from(c) * u32::from(p[3]) + 127) / 255) as u8;
    [times_alpha(p[0]), times_alpha(p[1]), times_alpha(p[2]), p[3]]
}

fn texture(dev: &mut HalGpuDevice, format: GpuTextureFormat, width: u32, height: u32, bytes: &[u8]) -> GpuTextureId {
    let usage = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST);
    let id = dev.create_texture(GpuTextureDesc { width, height, format, usage, ..GpuTextureDesc::default() }).unwrap();
    dev.write_texture(GpuTextureWriteDst { texture: id, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All }, bytes,
        GpuTexDataLayout {
            offset: 0, bytes_per_row: Some(bytes.len() as u32 / height), rows_per_image: Some(height), width, height,
            depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
        }).unwrap();
    id
}

/// Waits until the GPU completed everything submitted so far, as a page waits on a fence.
fn finish(dev: &mut HalGpuDevice) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let fence = NEXT.fetch_add(1, Ordering::Relaxed);
    dev.submit(&[GpuCommand::SignalFence(fence)]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dev.poll().iter().any(|e| matches!(e, GpuDeviceEvent::SubmissionComplete { fence_id } if *fence_id == fence)) {
        assert!(Instant::now() < deadline, "the GPU did not complete fence {fence}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn canvas2d_backing_survives_ring_rotation_without_cpu_pixels() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let id = canvas(&mut dev, sized(16, 8));
    dev.canvas2d_execute(id, &[fill([0., 0., 4., 4.], RED)]).unwrap();
    // Two frames stay with the compositor, so every present takes the next slot of the ring.
    let (mut held, mut slots) = (VecDeque::new(), HashSet::new());
    for i in 0..6 {
        if i == 1 { dev.canvas2d_execute(id, &[fill([8., 4., 4., 4.], BLUE)]).unwrap(); }
        let frame = dev.present_canvas(id).unwrap();
        assert!(matches!(frame.backing, GpuCanvasBacking::SharedNative { .. }), "a GPU canvas presents without CPU pixels");
        slots.insert(frame.lease_token().unwrap().slot.slot_index);
        held.push_back(frame);
        if held.len() == 3 { held.pop_front(); }
        finish(&mut dev);
    }
    assert_eq!(slots.len(), 3, "the frames went round the whole ring");
    let stats = dev.canvas2d_stats();
    assert_eq!((stats.read_texels, stats.put_texels, stats.draws), (0, 0, 2), "{stats:?}");
    assert_eq!(stats.backing_bytes, 16 * 8 * 4);
    let pixels = read(&mut dev, id, [0, 0, 16, 8]);
    for (i, px) in pixels.into_iter().enumerate() {
        let (x, y) = (i % 16, i / 16);
        let want = if x < 4 && y < 4 { [255, 0, 0, 255] } else if (8..12).contains(&x) && y >= 4 { [0, 0, 255, 255] } else { CLEAR };
        assert_eq!(px, want, "({x}, {y})");
    }
    assert_eq!(dev.canvas2d_stats().read_texels, 16 * 8, "only the explicit readback moved pixels to the CPU");
}

#[test]
fn canvas2d_empty_canvas_reads_opaque_black_without_alpha() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    for alpha in [false, true] {
        let id = canvas(&mut dev, CanvasSurfaceDesc { alpha, ..sized(8, 4) });
        let empty = if alpha { CLEAR } else { [0, 0, 0, 255] };
        assert!(read(&mut dev, id, [0, 0, 8, 4]).iter().all(|px| *px == empty), "alpha {alpha}: before any op");
        // The canvas's own texture starts as the empty canvas reads.
        dev.canvas2d_execute(id, &[fill([0., 0., 2., 2.], [1., 0., 0., 0.5])]).unwrap();
        for (i, px) in read(&mut dev, id, [0, 0, 8, 4]).into_iter().enumerate() {
            let (x, y) = (i % 8, i / 8);
            let covered = if alpha { [255, 0, 0, 128] } else { [128, 0, 0, 255] };
            check(px, if x < 2 && y < 2 { covered } else { empty }, 1, &format!("alpha {alpha} at ({x}, {y})"));
        }
    }
}

#[test]
fn canvas2d_premultiplied_backing_reads_straight_alpha() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    for format in [GpuTextureFormat::Bgra8Unorm, GpuTextureFormat::Rgba8Unorm] {
        let id = canvas(&mut dev, CanvasSurfaceDesc { format, ..sized(4, 2) });
        dev.canvas2d_execute(id, &[fill([0., 0., 2., 2.], [1., 0., 0., 0.5]), fill([2., 0., 2., 2.], [0.4, 0.2, 0.8, 0.5])]).unwrap();
        let px = read(&mut dev, id, [0, 0, 4, 2]);
        check(px[0], [255, 0, 0, 128], 1, &format!("{format:?} red"));
        check(px[7], [102, 51, 204, 128], 2, &format!("{format:?} violet"));
        // Rows from CPU memory are kept as they come and read back exactly.
        let rows: Vec<Px> = (0..8).map(|i| [30 * i, 255 - 20 * i, 7 * i, 255 - 25 * i]).collect();
        dev.canvas2d_execute(id, &[put([0, 0, 4, 2], &rows)]).unwrap();
        assert_eq!(read(&mut dev, id, [0, 0, 4, 2]), rows, "{format:?}");
        // A format the backend shares no image of presents through CPU memory, at once.
        let frame = dev.present_canvas(id).unwrap();
        if let GpuCanvasBacking::CpuRgba8 { pixels, .. } = &frame.backing {
            eprintln!("{format:?} canvases present through CPU memory on {}", backend.backend_name());
            for (i, (got, want)) in pixels.chunks_exact(4).zip(&rows).enumerate() {
                check([got[0], got[1], got[2], got[3]], premultiplied(*want), 1, &format!("{format:?} frame pixel {i}, colour times alpha"));
            }
        }
    }
}

#[test]
fn canvas2d_clear_rect_erases_its_own_pixels_and_no_others() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    for alpha in [true, false] {
        let gone = if alpha { CLEAR } else { [0, 0, 0, 255] };
        // As uploaded, straight alpha, or drawn, colour times alpha.
        for drawn in [false, true] {
            let id = canvas(&mut dev, CanvasSurfaceDesc { alpha, ..sized(4, 4) });
            let texel = if drawn { [255, 0, 0, 255] } else { [200, 100, 50, if alpha { 128 } else { 255 }] };
            let populate = if drawn { fill([0., 0., 4., 4.], RED) } else { put([0, 0, 4, 4], &[texel; 16]) };
            for (rect, transform) in [([1., 1., 2., 2.], [1., 0., 0., 1., 0., 0.]), ([3., 3., -2., -2.], [1., 0., 0., 1., 0., 0.]),
                ([0., 0., 1., 1.], [2., 0., 0., 2., 1., 1.])] {
                dev.canvas2d_execute(id, &[populate.clone(), clear(rect, transform)]).unwrap();
                for (i, px) in read(&mut dev, id, [0, 0, 4, 4]).into_iter().enumerate() {
                    let inside = (1..3).contains(&(i % 4)) && (1..3).contains(&(i / 4));
                    check(px, if inside { gone } else { texel }, 1, &format!("alpha {alpha} drawn {drawn} {rect:?} at ({}, {})", i % 4, i / 4));
                }
            }
            // Half of the pixels in columns 0 and 2 is covered, all of column 1 and none of column 3.
            dev.canvas2d_execute(id, &[populate, clear([0.5, 0., 2., 4.], [1., 0., 0., 1., 0., 0.])]).unwrap();
            for (i, px) in read(&mut dev, id, [0, 0, 4, 4]).into_iter().enumerate() {
                let half = if alpha { [texel[0], texel[1], texel[2], texel[3] / 2] } else { [texel[0] / 2, texel[1] / 2, texel[2] / 2, 255] };
                check(px, [half, gone, half, texel][i % 4], 3, &format!("alpha {alpha} drawn {drawn} fractional, pixel {i}"));
            }
        }
    }
}

#[test]
fn canvas2d_resize_resets_the_backing_and_returns_its_memory() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let vram = || backend.stats_snapshot().total_vram_bytes;
    let ring = |w: u64, h: u64| 3 * w * h * 4;
    let id = canvas(&mut dev, sized(16, 8));
    dev.canvas2d_execute(id, &[fill([0., 0., 16., 8.], RED)]).unwrap();
    assert_eq!(dev.canvas2d_stats().backing_bytes, 16 * 8 * 4);
    let drawn = vram();
    dev.resize_canvas_surface(id, 32, 4).unwrap();
    assert_eq!(dev.canvas2d_stats().backing_bytes, 0);
    assert_eq!(vram(), drawn - 16 * 8 * 4 - ring(16, 8) + ring(32, 4), "the old backing and ring are returned");
    assert!(read(&mut dev, id, [0, 0, 32, 4]).iter().all(|px| *px == CLEAR), "a resized canvas starts empty");
    dev.canvas2d_execute(id, &[fill([30., 0., 2., 4.], BLUE)]).unwrap();
    assert_eq!(dev.canvas2d_stats().backing_bytes, 32 * 4 * 4);
    assert_eq!(vram(), drawn - 16 * 8 * 4 - ring(16, 8) + ring(32, 4) + 32 * 4 * 4);
    for (i, px) in read(&mut dev, id, [0, 0, 32, 4]).into_iter().enumerate() {
        assert_eq!(px, if i % 32 >= 30 { [0, 0, 255, 255] } else { CLEAR }, "pixel {i}");
    }
    dev.destroy_canvas_surface(id);
    assert_eq!(dev.canvas2d_stats().backing_bytes, 0);
    drop(dev);
    assert_eq!(vram(), 0, "nothing of the device stays charged");
}

#[test]
fn canvas2d_device_loss_answers_lost_and_drops_every_read() {
    let backend = HalGpuBackend::new();
    let Some(mut x) = device(&backend) else { return };
    let mut y = device(&backend).unwrap();
    let source = canvas(&mut x, sized(4, 4));
    x.canvas2d_execute(source, &[fill([0., 0., 4., 4.], RED)]).unwrap();
    let frame = x.present_canvas(source).unwrap();
    let token = frame.lease_token().unwrap();
    let target = canvas(&mut y, sized(4, 4));
    let texture = texture(&mut y, GpuTextureFormat::Rgba8Unorm, 1, 1, &[0; 4]);
    y.canvas2d_execute(target, &[image(GpuCanvas2dSource::Lease(token), [0., 0., 4., 4.], [0., 0., 4., 4.])]).unwrap();
    assert_eq!(y.canvas2d_stats().pending_reads, 1, "the read waits on the queue for the draw");
    assert_eq!(backend.host_frames().live_reads(), 1);
    y.lose_context("test");
    assert!(matches!(y.canvas2d_execute(target, &[fill([0., 0., 1., 1.], RED)]), Err(GpuError::ContextLost(_))));
    let upload = VideoTextureUploadDesc {
        source: token, source_revision: token.frame_seq, source_rect: [0, 0, 4, 4], origin_clean: true,
        dst: GpuTextureWriteDst { texture, mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All }, dst_size: [1, 1],
        format: GpuTextureFormat::Rgba8Unorm, channels: GpuUploadChannels::Rgba, unpack: GpuUnpack::default(),
    };
    assert!(matches!(y.upload_video_texture(upload), Err(GpuError::ContextLost(_))));
    let picture = PlanarPicture { luma: texture, chroma: texture, layout: SurfacePlaneLayout::BiplanarNv12, color: YuvColor::default() };
    assert!(matches!(y.canvas2d_draw_planar(target, picture, [0.; 4], [0.; 4], false, true, &GpuCanvas2dDraw::default()),
        Err(GpuError::ContextLost(_))));
    let stats = y.canvas2d_stats();
    assert_eq!((stats.pending_reads, stats.backing_bytes), (0, 0), "{stats:?}");
    assert_eq!(backend.host_frames().live_reads(), 0, "a lost device reads no leased frame again");
    drop((frame, x, y));
    assert_eq!(backend.host_frames().live_reads(), 0);
    assert!(backend.host_frames().is_empty());
    assert_eq!(backend.stats_snapshot().total_vram_bytes, 0);
}

/// A uniform picture of 4×4 luma and 2×2 chroma codes: 8-bit, or 10-bit in the high bits.
fn picture(dev: &mut HalGpuDevice, layout: SurfacePlaneLayout, color: YuvColor, [y, cb, cr]: [u16; 3]) -> PlanarPicture {
    let deep = layout == SurfacePlaneLayout::BiplanarP010;
    let bytes = |codes: &[u16]| -> Vec<u8> {
        if deep { codes.iter().flat_map(|c| (c << 6).to_le_bytes()).collect() } else { codes.iter().map(|&c| c as u8).collect() }
    };
    let (luma, chroma) = if deep { (GpuTextureFormat::R16Uint, GpuTextureFormat::Rg16Uint) } else { (GpuTextureFormat::R8Unorm, GpuTextureFormat::Rg8Unorm) };
    let luma = texture(dev, luma, 4, 4, &bytes(&[y; 16]));
    let chroma = texture(dev, chroma, 2, 2, &bytes(&[cb, cr].repeat(4)));
    PlanarPicture { luma, chroma, layout, color }
}

#[test]
fn local_video_matches_a_decoded_rgba_image_before_filtering() {
    use makepad_web_types::gpu::GpuCanvas2dVideo;
    use makepad_web_types::media::{VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};

    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let target = canvas(&mut dev, sized(13, 9));
    let reference = canvas(&mut dev, sized(13, 9));
    let bytes: Vec<u8> = (0..72).map(|i| (i * 73 + 19) as u8).collect();
    let mut rgba = Vec::new();
    for (i, &y) in bytes[..48].iter().enumerate() {
        let uv = 48 + i / 16 * 8 + (i % 8 & !1);
        let (u, v) = (i32::from(bytes[uv]) - 128, i32::from(bytes[uv + 1]) - 128);
        let y = (i32::from(y) - 16) * 298 + 128;
        let channel = |delta: i32| ((y + delta) >> 8).clamp(0, 255) as u8;
        rgba.extend([channel(459 * v), channel(-55 * u - 136 * v), channel(541 * u), 255]);
    }
    let bitmap = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 8, 6, &rgba);
    let mut frame = VideoFrameSurface {
        frame_id: 1, pts_ns: 0, duration_ns: 1, width: 8, height: 6, orientation: Default::default(),
        layout: VideoPixelLayout::CpuNv12, color: VideoColorSpace::BT709, backing: VideoFrameBacking::CpuBytes(Arc::new(bytes)), lease: None,
    };
    let draw = GpuCanvas2dDraw { global_alpha: 0.75, ..Default::default() };
    let source_rect = [0.25, 0.5, 7.5, 4.75];
    let dest_rect = [0.5, 0., 12., 9.];
    for smoothing in [false, true] {
        let video = GpuCanvas2dVideo { frame: &frame, source_rect, dest_rect, smoothing, origin_clean: true, draw: &draw };
        assert!(dev.canvas2d_video(target, &video).unwrap());
        dev.canvas2d_execute(reference, &[GpuCanvas2dOp::DrawImage {
            source: GpuCanvas2dSource::Texture(bitmap), source_rect, dest_rect, smoothing, origin_clean: true, draw: draw.clone(),
        }]).unwrap();
        assert_eq!(read(&mut dev, target, [0, 0, 13, 9]), read(&mut dev, reference, [0, 0, 13, 9]), "smoothing {smoothing}");
    }
    assert_eq!(dev.canvas2d_origin_clean(target), Some(true));
    frame.backing = VideoFrameBacking::CpuBytes(Arc::new(vec![16; 24]));
    let video = GpuCanvas2dVideo { frame: &frame, source_rect, dest_rect, smoothing: true, origin_clean: false, draw: &draw };
    assert!(!dev.canvas2d_video(target, &video).unwrap());
    assert_eq!(dev.canvas2d_origin_clean(target), Some(true));
    assert_eq!(read(&mut dev, target, [0, 0, 13, 9]), read(&mut dev, reference, [0, 0, 13, 9]));
    frame.backing = VideoFrameBacking::CpuBytes(Arc::new(vec![128; 72]));
    let video = GpuCanvas2dVideo { frame: &frame, source_rect, dest_rect, smoothing: true, origin_clean: false, draw: &draw };
    assert!(dev.canvas2d_video(target, &video).unwrap());
    assert_eq!(dev.canvas2d_origin_clean(target), Some(false));
    finish(&mut dev);
}

#[test]
fn canvas2d_draws_nv12_and_p010_pictures_in_their_colours() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let id = canvas(&mut dev, sized(16, 4));
    let full = YuvColor { matrix: YuvMatrix::Bt709, full_range: true };
    let bt601 = YuvColor { matrix: YuvMatrix::Bt601, full_range: false };
    let cases = [
        ("BT.709 video red", SurfacePlaneLayout::BiplanarNv12, YuvColor::default(), [63, 102, 240], [255, 0, 0, 255]),
        ("10-bit BT.709 video red", SurfacePlaneLayout::BiplanarP010, YuvColor::default(), [63 * 4, 102 * 4, 240 * 4], [255, 0, 0, 255]),
        ("BT.709 full-range red", SurfacePlaneLayout::BiplanarNv12, full, [54, 99, 255], [254, 0, 0, 255]),
        ("BT.601 video blue", SurfacePlaneLayout::BiplanarNv12, bt601, [41, 240, 110], [0, 0, 255, 255]),
    ];
    for (i, (what, layout, color, codes, want)) in cases.into_iter().enumerate() {
        if layout == SurfacePlaneLayout::BiplanarP010 && is_agx(&backend) {
            for format in [GpuTextureFormat::R16Uint, GpuTextureFormat::Rg16Uint] {
                let plane = dev.create_texture(GpuTextureDesc { width: 4, height: 4, format, usage: GpuTextureUsage::TEXTURE_BINDING, ..Default::default() });
                assert!(matches!(plane, Err(GpuError::Unsupported(_))), "{format:?}: {plane:?}");
            }
            continue;
        }
        let picture = picture(&mut dev, layout, color, codes);
        let x = 4 * i as u32;
        dev.canvas2d_draw_planar(id, picture, [0., 0., 4., 4.], [x as f32, 0., 4., 4.], false, true, &GpuCanvas2dDraw::default()).unwrap();
        for px in read(&mut dev, id, [x, 0, 4, 4]) { check(px, want, 3, what); }
    }
    let wrong = PlanarPicture { layout: SurfacePlaneLayout::BiplanarP010, ..picture(&mut dev, SurfacePlaneLayout::BiplanarNv12, full, [0; 3]) };
    assert!(matches!(dev.canvas2d_draw_planar(id, wrong, [0., 0., 4., 4.], [0., 0., 4., 4.], false, true, &GpuCanvas2dDraw::default()),
        Err(GpuError::Validation(_))), "8-bit planes are no 10-bit picture");
}

fn erf(x: f32) -> f32 {
    // Abramowitz and Stegun 7.1.26, within 1.5e-7.
    let t = 1.0 / (1.0 + 0.3275911 * x.abs());
    let poly = t * (0.254829592 + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    (1.0 - poly * (-x * x).exp()).copysign(x)
}

#[test]
fn canvas2d_blur_spreads_symmetrically_and_keeps_the_alpha() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    // A square of `lo..hi` blurred: per axis, the share of a Gaussian that lands on it.
    let discrete = |sigma: f32, lo: i32, hi: i32, x: i32| {
        let radius = (sigma * 3.0).ceil() as i32;
        let w = |i: i32| (-0.5 * (i * i) as f32 / (sigma * sigma)).exp();
        let norm: f32 = (-radius..=radius).map(w).sum();
        (-radius..=radius).filter(|i| (lo..hi).contains(&(x + i))).map(w).sum::<f32>() / norm
    };
    let continuous = |sigma: f32, lo: i32, hi: i32, x: i32| {
        let (c, s) = (x as f32 + 0.5, sigma * std::f32::consts::SQRT_2);
        0.5 * (erf((hi as f32 - c) / s) - erf((lo as f32 - c) / s))
    };
    // Sigma 2 runs at full size; sigma 20 on a picture halved three times.
    for (sigma, size, lo, hi) in [(2.0f32, 64usize, 28, 36), (20.0, 160, 68, 92)] {
        let id = canvas(&mut dev, sized(size as u32, size as u32));
        let side = (hi - lo) as f32;
        dev.canvas2d_execute(id, &[filtered([lo as f32, lo as f32, side, side], WHITE, vec![FilterOp::Blur(sigma)])]).unwrap();
        let alpha: Vec<f32> = read(&mut dev, id, [0, 0, size as u32, size as u32]).iter().map(|p| f32::from(p[3]) / 255.0).collect();
        let at = |x: usize, y: usize| alpha[y * size + x];
        let mid = (lo + hi) as usize / 2;
        let slack = if sigma < 4.0 { 1.5 / 255.0 } else { 4.5 / 255.0 };
        for y in 0..size {
            for k in 0..mid {
                let (a, b) = (at(mid - 1 - k, y), at(mid + k, y));
                assert!((a - b).abs() <= slack, "sigma {sigma}: row {y} at ±{k}: {a} vs {b}");
                assert!((at(mid + k, y) - at(y, mid + k)).abs() <= slack, "sigma {sigma}: not the same both ways at ({}, {y})", mid + k);
            }
        }
        if sigma < 4.0 {
            for (i, a) in alpha.iter().enumerate() {
                let (x, y) = ((i % size) as i32, (i / size) as i32);
                let want = discrete(sigma, lo, hi, x) * discrete(sigma, lo, hi, y);
                assert!((a - want).abs() <= 4.0 / 255.0, "sigma {sigma} at ({x}, {y}): {a}, want {want}");
            }
        } else {
            for d in [0, 6, 12, 20, 30, 40, 50] {
                let x = (mid + d) as i32;
                let want = continuous(sigma, lo, hi, x) * continuous(sigma, lo, hi, mid as i32);
                let a = at(mid + d, mid);
                assert!((a - want).abs() <= 0.02 + 0.1 * want, "sigma {sigma} at +{d}: {a}, want {want}");
            }
            assert!(at(mid, mid) < 0.3 && at(mid + 50, mid) > 0.0, "sigma {sigma}: the square is spread over its tails");
        }
        let total: f32 = alpha.iter().sum();
        assert!((total - side * side).abs() <= 0.08 * side * side, "sigma {sigma}: alpha {total} of {}", side * side);
    }
}

#[test]
fn canvas2d_filter_chain_runs_in_order() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    // Red becomes one; green becomes red. They do not commute.
    let red_to_one = FilterOp::ColorMatrix([0., 0., 0., 0., 1., 0., 1., 0., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0., 1., 0.]);
    let green_from_red = FilterOp::ColorMatrix([1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0., 0., 1., 0., 0., 0., 0., 0., 1., 0.]);
    let id = canvas(&mut dev, sized(4, 2));
    let color = [0.2, 0.6, 0.4, 1.0];
    dev.canvas2d_execute(id, &[
        filtered([0., 0., 2., 2.], color, vec![red_to_one, green_from_red]),
        filtered([2., 0., 2., 2.], color, vec![green_from_red, red_to_one]),
    ]).unwrap();
    let px = read(&mut dev, id, [0, 0, 4, 2]);
    for y in 0..2 {
        check(px[y * 4], [255, 255, 102, 255], 1, "red to one, then green from red");
        check(px[y * 4 + 3], [255, 51, 102, 255], 1, "green from red, then red to one");
    }
}

#[test]
fn canvas2d_overlapping_self_copy_reads_what_was_there() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let (w, h) = (8usize, 4usize);
    let id = canvas(&mut dev, sized(w as u32, h as u32));
    let start: Vec<Px> = (0..w * h).map(|i| [(i % w) as u8 * 30, (i / w) as u8 * 80, 255 - (i % w) as u8 * 30, 255]).collect();
    dev.canvas2d_execute(id, &[put([0, 0, w as u32, h as u32], &start)]).unwrap();
    // One pixel right, from straight pixels; then one down, from colour times alpha.
    let canvas_source = GpuCanvas2dSource::Canvas(id);
    dev.canvas2d_execute(id, &[image(canvas_source, [0., 0., 7., 4.], [1., 0., 7., 4.])]).unwrap();
    let right: Vec<Px> = (0..w * h).map(|i| start[if i % w == 0 { i } else { i - 1 }]).collect();
    assert_eq!(read(&mut dev, id, [0, 0, w as u32, h as u32]), right, "shifted right without a smear");
    dev.canvas2d_execute(id, &[image(canvas_source, [0., 0., 8., 3.], [0., 1., 8., 3.])]).unwrap();
    let down: Vec<Px> = (0..w * h).map(|i| right[if i < w { i } else { i - w }]).collect();
    assert_eq!(read(&mut dev, id, [0, 0, w as u32, h as u32]), down, "shifted down without a smear");
    assert_eq!(dev.canvas2d_stats().put_texels, (w * h) as u64);
}

#[test]
fn canvas2d_draws_the_pinned_frame_of_a_lease_and_retires_its_read() {
    let backend = HalGpuBackend::new();
    let Some(mut x) = device(&backend) else { return };
    let mut y = device(&backend).unwrap();
    // Straight-alpha frames: the backing's colour times alpha is turned back as it presents.
    let source = canvas(&mut x, CanvasSurfaceDesc { premultiplied_alpha: false, ..sized(16, 4) });
    let (a, b): (Px, Px) = ([204, 51, 102, 128], [51, 102, 204, 128]);
    x.canvas2d_execute(source, &[fill([0., 0., 4., 4.], [0.8, 0.2, 0.4, 0.5])]).unwrap();
    let first = x.present_canvas(source).unwrap();
    x.canvas2d_execute(source, &[fill([8., 0., 4., 4.], [0.2, 0.4, 0.8, 0.5])]).unwrap();
    let second = x.present_canvas(source).unwrap();
    let (first_token, second_token) = (first.lease_token().unwrap(), second.lease_token().unwrap());
    let target = canvas(&mut y, sized(16, 8));
    let whole = [0., 0., 16., 4.];
    y.canvas2d_execute(target, &[
        image(GpuCanvas2dSource::Lease(first_token), whole, [0., 0., 16., 4.]),
        image(GpuCanvas2dSource::Lease(second_token), whole, [0., 4., 16., 4.]),
    ]).unwrap();
    assert_eq!(y.canvas2d_stats().pending_reads, 2, "each read waits for the pass that samples it");
    assert_eq!(backend.host_frames().live_reads(), 2);
    let drawn = read(&mut y, target, [0, 0, 16, 8]);
    for (i, px) in drawn.iter().enumerate() {
        let (px_x, row) = (i % 16, i / 16);
        // The first frame was pinned before the second stroke: it never shows it.
        let want = if px_x < 4 { a } else if (8..12).contains(&px_x) && row >= 4 { b } else { CLEAR };
        check(*px, want, 3, &format!("({px_x}, {row})"));
    }
    finish(&mut y);
    assert_eq!(y.canvas2d_stats().pending_reads, 0, "the completed draw released its reads");
    assert_eq!(backend.host_frames().live_reads(), 0);
    assert_eq!(y.canvas2d_stats().frames_sampled, 2);

    // Once X reuses the slot of the first frame, its token names a frame that is gone.
    drop(first);
    finish(&mut x);
    let mut reused = None;
    for _ in 0..3 {
        let frame = x.present_canvas(source).unwrap();
        finish(&mut x);
        if frame.lease_token().unwrap().slot == first_token.slot { reused = Some(frame); break; }
    }
    assert!(reused.is_some(), "X took the first frame's slot again");
    let stale = y.canvas2d_execute(target, &[image(GpuCanvas2dSource::Lease(first_token), whole, [0., 0., 16., 4.])]);
    assert!(matches!(stale, Err(GpuError::Validation(_))), "{stale:?}");
    assert_eq!(read(&mut y, target, [0, 0, 16, 8]), drawn, "a refused lease draws nothing");
    assert_eq!(y.canvas2d_stats().frames_sampled, 2);
    assert_eq!(backend.host_frames().live_reads(), 0);
    drop((second, reused, x, y));
    assert_eq!(backend.host_frames().live_reads(), 0, "no lease leaked");
    assert!(backend.host_frames().is_empty(), "every slot of X left the frame table");
}

#[test]
fn canvas2d_uploads_a_leased_frame_into_a_texture_as_declared() {
    let backend = HalGpuBackend::new();
    let Some(mut x) = device(&backend) else { return };
    let mut y = device(&backend).unwrap();
    // Frames with colour times alpha, of straight pixels from CPU memory.
    let source = canvas(&mut x, CanvasSurfaceDesc { premultiplied_alpha: true, ..sized(4, 4) });
    let pattern = |px: u32, py: u32| -> Px { [40 + 50 * px as u8, 30 + 60 * py as u8, 200 - 40 * px as u8, 255 - 32 * py as u8] };
    let rows: Vec<Px> = (0..16).map(|i| pattern(i % 4, i / 4)).collect();
    x.canvas2d_execute(source, &[put([0, 0, 4, 4], &rows)]).unwrap();
    let frame = x.present_canvas(source).unwrap();
    let token = frame.lease_token().unwrap();
    let usage = GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST).union(GpuTextureUsage::COPY_SRC)
        .union(GpuTextureUsage::RENDER_ATTACHMENT);
    let format = GpuTextureFormat::Rgba8Unorm;
    let texture = y.create_texture(GpuTextureDesc { width: 8, height: 8, mip_level_count: 2, format, usage, ..GpuTextureDesc::default() }).unwrap();
    // The only level AGX has takes both uploads, side by side.
    let agx = is_agx(&backend);
    let level = u32::from(!agx);
    let dst = |mip_level, origin| GpuTextureWriteDst { texture, mip_level, origin, aspect: GpuTextureAspect::All };
    let flipped = VideoTextureUploadDesc {
        source: token, source_revision: token.frame_seq, source_rect: [2, 1, 2, 2], origin_clean: true, dst: dst(level, [1, 1, 0]),
        dst_size: [2, 2], format, channels: GpuUploadChannels::Rgba,
        unpack: GpuUnpack { flip_y: true, premultiply_alpha: true, color: GpuUnpackColor::Srgb },
    };
    y.upload_video_texture(flipped).unwrap();
    let plain = VideoTextureUploadDesc { source_rect: [0, 0, 4, 4], dst: dst(0, [4, 4, 0]), dst_size: [4, 4], unpack: GpuUnpack::default(), ..flipped };
    y.upload_video_texture(plain).unwrap();
    let check_texture = |y: &mut HalGpuDevice| {
        // Rows land bottom first, colour times alpha.
        let turned = |tx: u32, ty: u32| {
            let inside = (1..3).contains(&tx) && (1..3).contains(&ty);
            if inside { premultiplied(pattern(2 + tx - 1, 1 + (2 - ty))) } else { CLEAR }
        };
        if !agx {
            for (i, px) in read_texture(y, texture, 1, [0, 0, 4, 4]).into_iter().enumerate() {
                let (tx, ty) = (i as u32 % 4, i as u32 / 4);
                check(px, turned(tx, ty), 2, &format!("level 1 at ({tx}, {ty})"));
            }
        }
        for (i, px) in read_texture(y, texture, 0, [0, 0, 8, 8]).into_iter().enumerate() {
            let (tx, ty) = (i as u32 % 8, i as u32 / 8);
            let want = if tx >= 4 && ty >= 4 { pattern(tx - 4, ty - 4) } else if agx { turned(tx, ty) } else { CLEAR };
            check(px, want, 2, &format!("level 0 at ({tx}, {ty})"));
        }
    };
    check_texture(&mut y);
    for (what, bad) in [
        ("another revision", VideoTextureUploadDesc { source_revision: token.frame_seq + 1, ..flipped }),
        ("outside the frame", VideoTextureUploadDesc { source_rect: [3, 0, 2, 2], ..flipped }),
        ("outside the level", VideoTextureUploadDesc { dst: dst(1, [3, 3, 0]), ..flipped }),
    ] {
        let refused = y.upload_video_texture(bad);
        assert!(matches!(refused, Err(GpuError::Validation(_))), "{what}: {refused:?}");
    }
    if agx {
        let refused = y.upload_video_texture(VideoTextureUploadDesc { dst: dst(1, [1, 1, 0]), ..flipped });
        assert!(matches!(refused, Err(GpuError::Unsupported(_))), "a level AGX does not keep: {refused:?}");
    }
    check_texture(&mut y);
    finish(&mut y);
    assert_eq!(backend.host_frames().live_reads(), 0);
    drop((frame, x, y));
    assert!(backend.host_frames().is_empty());
}

#[test]
fn canvas2d_taint_stays_with_the_canvas_until_it_is_destroyed() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let bitmap = texture(&mut dev, GpuTextureFormat::Rgba8Unorm, 2, 2, &[255; 16]);
    let (a, b) = (canvas(&mut dev, sized(4, 4)), canvas(&mut dev, sized(4, 4)));
    assert_eq!(dev.canvas2d_origin_clean(a), None, "no 2D op touched it");
    let from_bitmap = |origin_clean| GpuCanvas2dOp::DrawImage {
        source: GpuCanvas2dSource::Texture(bitmap), source_rect: [0., 0., 2., 2.], dest_rect: [0., 0., 2., 2.], smoothing: false,
        origin_clean, draw: GpuCanvas2dDraw::default(),
    };
    dev.canvas2d_execute(a, &[from_bitmap(true)]).unwrap();
    assert_eq!(dev.canvas2d_origin_clean(a), Some(true));
    dev.canvas2d_execute(a, &[from_bitmap(false)]).unwrap();
    assert_eq!(dev.canvas2d_origin_clean(a), Some(false));
    dev.canvas2d_execute(b, &[image(GpuCanvas2dSource::Canvas(a), [0., 0., 4., 4.], [0., 0., 4., 4.])]).unwrap();
    assert_eq!(dev.canvas2d_origin_clean(b), Some(false), "a copy of a tainted canvas is tainted");
    dev.resize_canvas_surface(a, 8, 8).unwrap();
    assert_eq!(dev.canvas2d_origin_clean(a), Some(false), "a resize clears the pixels, not the taint");
    dev.canvas2d_execute(a, &[fill([0., 0., 8., 8.], RED)]).unwrap();
    assert_eq!(dev.canvas2d_origin_clean(a), Some(false));
    dev.destroy_canvas_surface(a);
    assert_eq!(dev.canvas2d_origin_clean(a), None);
    assert_eq!(dev.canvas2d_origin_clean(b), Some(false));
}

#[test]
fn canvas2d_negative_image_rectangles_turn_around_without_mirroring() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let columns: Vec<Px> = (0..4).map(|i| [60 * i, 255 - 60 * i, 20, 255]).collect();
    let (source, target) = (canvas(&mut dev, sized(4, 1)), canvas(&mut dev, sized(4, 1)));
    dev.canvas2d_execute(source, &[put([0, 0, 4, 1], &columns)]).unwrap();
    let forward = [0., 0., 4., 1.];
    for (source_rect, dest_rect) in [(forward, [4., 0., -4., 1.]), ([4., 0., -4., 1.], forward), ([4., 1., -4., -1.], [4., 1., -4., -1.])] {
        dev.canvas2d_execute(target, &[fill(forward, WHITE), image(GpuCanvas2dSource::Canvas(source), source_rect, dest_rect)]).unwrap();
        assert_eq!(read(&mut dev, target, [0, 0, 4, 1]), columns, "{source_rect:?} into {dest_rect:?}");
    }
}

#[test]
fn canvas2d_shadow_blur_is_twice_its_deviation() {
    let backend = HalGpuBackend::new();
    let Some(mut dev) = device(&backend) else { return };
    let id = canvas(&mut dev, sized(96, 40));
    let shadow = GpuCanvas2dShadow { offset: [2., 2.], blur: 8., color: [0., 0., 0., 1.] };
    let with_shadow = GpuCanvas2dOp::FillRect {
        rect: [16., 12., 8., 8.], color: WHITE, draw: GpuCanvas2dDraw { shadow: Some(shadow), ..GpuCanvas2dDraw::default() },
    };
    let drop_shadow = FilterOp::DropShadow { offset: Point { x: 2., y: 2. }, blur: 4., color: Color { r: 0, g: 0, b: 0, a: 255 } };
    dev.canvas2d_execute(id, &[with_shadow, filtered([64., 12., 8., 8.], WHITE, vec![drop_shadow])]).unwrap();
    let px = read(&mut dev, id, [0, 0, 96, 40]);
    for y in 0..40 {
        for x in 0..48 { assert_eq!(px[y * 96 + x], px[y * 96 + x + 48], "({x}, {y}): shadowBlur 8 is the drop shadow of deviation 4"); }
    }
    let edge = px[16 * 96 + 27][3];
    assert!(edge > 0 && edge < 255, "the shadow is blurred beyond the square: {edge}");
}
