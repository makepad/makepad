    use super::*;
    use crate::instance_store::Generation;

    #[test]
    fn volume_region() {
        use crate::texture::{VolumeDesc, VolumeFormat, VolumeTextureError};
        use makepad_hal::HalCmd;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let desc = VolumeDesc { extent: [23, 13, 12], format: VolumeFormat::R8Unorm };
        let info = HalInfo { volume_formats: 1 << format::R8, max_volume_dimension: 32, ..Default::default() };
        assert_eq!(HalInfo::from_bytes(&info.to_bytes()), Some(info));
        cx.hal_take_info(info);
        assert_eq!(Texture::new_volume(&mut cx, VolumeDesc { format: VolumeFormat::Rgba8Unorm, ..desc }, vec![]), Err(VolumeTextureError::UnsupportedFormat));
        assert_eq!(Texture::new_volume(&mut cx, VolumeDesc { extent: [4, 4, 33], ..desc }, vec![]), Err(VolumeTextureError::InvalidExtent));
        assert_eq!(Texture::new_volume(&mut cx, desc, vec![]), Err(VolumeTextureError::InvalidLayout));

        let mut expected: Vec<u8> = (0..23 * 13 * 12).map(|i| (i % 251) as u8).collect();
        let tex = Texture::new_volume(&mut cx, desc, expected.clone()).unwrap();
        assert_eq!(tex.uploaded_texel_generation(&cx), None, "the first upload is pending");
        let id = tex.texture_id();
        let mut fb = FrameBuilder::default();
        fb.open(1, info);
        let first = cx.fb_sampled(&mut fb, id);
        assert_ne!(first, Id::NONE);
        let uploads = |fb: &FrameBuilder| fb.w.cmds().iter().filter_map(|cmd| match cmd.decode(fb.w.arena()) {
            Some(HalCmd::TextureUpdate3d { xywh, z_depth, bytes, .. }) => {
                // SAFETY: the writer and source volume are alive and unchanged while decoding.
                Some((xywh, z_depth, unsafe { bytes.as_bytes() }.to_vec()))
            }
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(uploads(&fb), vec![([0, 0, 23, 13], [0, 12], expected.clone())], "initial image");
        let initial = tex.uploaded_texel_generation(&cx).expect("the whole image was uploaded");
        fb.submitted();

        // The last row has no trailing padding. Guard bytes differ from every intended texel.
        let (row, plane) = (11, 91);
        let mut boxes = Vec::new();
        for (x0, seed) in [(1, 10), (12, 80)] {
            let region = VolumeRegion { origin: [x0, 2, 3], extent: [8; 3] };
            let mut pitched = vec![255; 7 * plane + 7 * row + 8];
            let mut tight = Vec::new();
            for z in 0..8 {
                for y in 0..8 {
                    for x in 0..8 {
                        let val = (seed + x + 2 * y + 3 * z) as u8;
                        pitched[z * plane + y * row + x] = val;
                        expected[((3 + z) * 13 + 2 + y) * 23 + x0 as usize + x] = val;
                        tight.push(val);
                    }
                }
            }
            tex.update_volume(&mut cx, region, row, plane, &pitched).unwrap();
            assert_eq!(tex.uploaded_texel_generation(&cx), None, "a CPU write invalidates sampled results immediately");
            boxes.push(([x0, 2, 8, 8], [3, 8], tight));
        }
        let region = VolumeRegion { origin: [1, 2, 3], extent: [8; 3] };
        for (rp, sp, bytes) in [(8, 64, 511), (7, 64, 512), (8, 63, 512), (usize::MAX, usize::MAX, 512)] {
            assert_eq!(tex.update_volume(&mut cx, region, rp, sp, &vec![0; bytes]), Err(VolumeTextureError::InvalidLayout));
        }
        assert_eq!(tex.update_volume(&mut cx, VolumeRegion { origin: [0, 0, u32::MAX], ..region }, 8, 64, &[0; 512]), Err(VolumeTextureError::InvalidExtent));
        let before = fb.stats.bytes_uploaded;
        assert_eq!(cx.fb_sampled(&mut fb, id), first);
        assert_eq!(uploads(&fb), boxes, "only the two valid boxes, tightly packed");
        let edited = tex.uploaded_texel_generation(&cx).expect("both edits were uploaded");
        assert_ne!(edited, initial);
        assert_eq!(fb.stats.bytes_uploaded - before, 1024);
        assert_eq!(fb.stats.texture_creates, 1);
        fb.submitted();
        cx.fb_sampled(&mut fb, id);
        assert!(fb.w.cmds().is_empty(), "a clean volume emits no commands");
        assert_eq!(tex.uploaded_texel_generation(&cx), Some(edited));

        // Stage a multi-plane overwrite a row at a time, then restore the entire edited image.
        tex.set_staged_upload(&mut cx, true);
        let small = VolumeRegion { origin: [2, 3, 4], extent: [2, 2, 2] };
        tex.update_volume(&mut cx, small, 2, 4, &[254; 8]).unwrap();
        for z in 4..6 {
            for y in 3..5 {
                fb.staged_left = 2;
                assert_eq!(tex.uploaded_texel_generation(&cx), None, "rows still await upload");
                cx.fb_sampled(&mut fb, id);
                assert_eq!(uploads(&fb), vec![([2, y, 2, 1], [z, 1], vec![254; 2])]);
                let i = (usize::from(z) * 13 + y as usize) * 23 + 2;
                expected[i..i + 2].fill(254);
                fb.submitted();
            }
        }
        assert!(!tex.upload_pending(&cx));
        assert_ne!(tex.uploaded_texel_generation(&cx).expect("all rows uploaded"), edited);
        fb.device_reset(|_, _| true);
        tex.set_staged_upload(&mut cx, false);
        assert_ne!(cx.fb_sampled(&mut fb, id), first);
        assert_eq!(uploads(&fb), vec![([0, 0, 23, 13], [0, 12], expected)], "restore includes every edit");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn volume_region_allocations() {
        use crate::{makepad_script::ScriptNew, test_alloc::measured, texture::{VolumeDesc, VolumeFormat}};
        use makepad_hal::HalCmd;

        // Four long z-runs and one tile span more than one writer chunk.
        const K: usize = 5;
        const DEPTH: usize = 256;
        const ROW: usize = 8 * 4;
        const PLANE: usize = 8 * ROW;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let info = HalInfo { volume_formats: 1 << format::RGBA8, max_volume_dimension: 512, ..Default::default() };
        cx.hal_take_info(info);
        let desc = VolumeDesc { extent: [(8 * K + 1) as u32, 10, DEPTH as u32 + 1], format: VolumeFormat::Rgba8Unorm };
        let volume = Texture::new_volume(&mut cx, desc, vec![0; desc.extent.iter().product::<u32>() as usize * 4]).unwrap();
        let mut fb = FrameBuilder::default();
        fb.open(1, info);
        let id = cx.fb_sampled(&mut fb, volume.texture_id());
        assert_ne!(id, Id::NONE);
        fb.submitted();
        volume.set_staged_upload(&mut cx, true);

        let regions: [VolumeRegion; K] = std::array::from_fn(|i| VolumeRegion {
            origin: [(i * 8) as u32, 1, 1], extent: [8, 8, if i + 1 == K { 8 } else { DEPTH as u32 }],
        });
        let payloads: [Vec<u8>; K] = std::array::from_fn(|i| (0..PLANE * DEPTH)
            .map(|n| ((i * 31 + n / PLANE * 13 + n % PLANE) % 251) as u8).collect());
        let mut vars = cx.with_vm(|vm| crate::DrawVars::script_new(vm));
        let mut round = |turn: usize, count: usize| {
            vars.set_texture(0, &volume);
            assert_eq!(vars.texture_slots[0].as_ref().unwrap().texture_id(), volume.texture_id());
            let edits = (0..count).map(|i| {
                let region = regions[(i + turn) % K];
                let len = PLANE * region.extent[2] as usize;
                (region, &payloads[(i + 2 * turn) % K][..len])
            });
            for (region, data) in edits.clone() {
                volume.update_volume(&mut cx, region, ROW, PLANE, data).unwrap();
            }
            // With no draw passes, the normal frame build emits just the staged edits.
            assert!(cx.fb_build(&mut fb, &[], 0.0, 0).is_empty());
            assert_eq!(fb.w.cmds().len(), count, "one command per box, including a whole z-run");
            for (cmd, (region, data)) in fb.w.cmds().iter().zip(edits) {
                let Some(HalCmd::TextureUpdate3d { id: target, xywh, z_depth, bytes }) = cmd.decode(fb.w.arena()) else {
                    panic!("expected a volume upload");
                };
                assert_eq!(target, id);
                assert_eq!(xywh, [region.origin[0], 1, 8, 8]);
                assert_eq!(z_depth, [1, region.extent[2] as u16]);
                // SAFETY: all packed runs belong to this still-live submission.
                assert_eq!(unsafe { bytes.as_bytes() }, data, "x-fastest rows across all z tiles");
            }
            fb.submitted();
        };
        round(0, K);
        let mut allocations = [0; 4];
        for (i, count) in [1, 0, 3, K].into_iter().enumerate() {
            let turn = i + 1;
            allocations[i] = measured(|| round(turn, count));
            eprintln!("volume_region round {turn}: {count} boxes, {} allocations", allocations[i]);
        }
        assert_eq!(allocations, [0; 4], "allocations per round after warming {K} boxes");
    }

    /// Read every texel of both formats through a real Metal draw. The readback is a 2D
    /// contact sheet: the two formats side by side and successive z slices stacked vertically.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn volume_region_metal() {
        use crate::texture::{VolumeDesc, VolumeFormat};
        use crate::draw_list::{CxDrawCall, CxDrawKind};
        use crate::makepad_script::{apply::Apply, ScriptMod, ScriptNew};
        use makepad_hal::{backend_id, open_flags, readback, EventStore, Hal, HalEvent, OpenReq};
        let hal = Hal::new();
        let info = hal.open(&OpenReq { backend: backend_id::METAL, flags: open_flags::OFFSCREEN_WINDOWS, ..Default::default() });
        assert_eq!(info.backend, backend_id::METAL);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.hal_take_info(info);
        let mut fb = FrameBuilder::default();
        fb.open(info.session, info);
        const SIDE: usize = 7;
        const DEPTH: usize = 6;
        let r8: Vec<u8> = (0..SIDE * SIDE * DEPTH).map(|i| (i % 251) as u8).collect();
        let rgba: Vec<u8> = r8.iter().flat_map(|&v| [v, 129, 255 - v, 255]).collect();
        let desc = VolumeDesc { extent: [SIDE as u32, SIDE as u32, DEPTH as u32], format: VolumeFormat::R8Unorm };
        let red = Texture::new_volume(&mut cx, desc, r8.clone()).unwrap();
        let color = Texture::new_volume(&mut cx, VolumeDesc { format: VolumeFormat::Rgba8Unorm, ..desc }, rgba.clone()).unwrap();
        let red_id = cx.fb_sampled(&mut fb, red.texture_id());
        let color_id = cx.fb_sampled(&mut fb, color.texture_id());

        const PROBE: &str = r#"
use mod.pod.*
use mod.math.*
use mod.shader
{
    geom: shader.vertex_buffer(vec2f, nil)
    z: shader.instance(0.0)
    vertex_pos: shader.vertex_position(vec4f)
    at: shader.fragment_position()
    pixel: shader.fragment_output(0, vec4f)
    red: shader.texture_3d(float)
    color: shader.texture_3d(float)
    empty: shader.texture_3d(float)
    vertex: fn() { self.vertex_pos = vec4(self.geom.x, self.geom.y, self.z, 1.0) }
    fragment: fn() {
        let size = self.red.size()
        let w = i32(size.x)
        let h = i32(size.y)
        let x = i32(self.at.x)
        let y = i32(self.at.y)
        if x == w * 2i {
            if y == 0i { self.pixel = vec4(size / 255.0, 1.0) }
            else {
                let fallback = self.empty.load(vec3i(0i, 0i, 0i))
                self.pixel = vec4(self.empty.size() / 255.0 + fallback.rgb, 1.0 - fallback.a)
            }
        } else {
            let xyz = vec3i(x % w, y % h, y / h)
            if x < w {
                let r = self.red.load(xyz).r
                self.pixel = vec4(r, r, r, 1.0)
            } else { self.pixel = self.color.load(xyz) }
        }
    }
}
"#;
        let (width, height) = (2 * SIDE + 1, SIDE * DEPTH);
        let (pass, list, target) = sized_texture_pass(&mut cx, width, height);
        let geometry = crate::geometry::Geometry::new(&mut cx);
        geometry.update(&mut cx, vec![0, 1, 2], vec![-1., -1., 3., -1., -1., 3.]);
        let mut vars = cx.with_vm(|vm| {
            vm.capture_errors();
            let value = vm.eval(ScriptMod::new("", "", "volume_probe", 0, 0, PROBE, &[]));
            let mut vars = crate::DrawVars::script_new(vm);
            vars.compile_shader(vm, &Apply::New, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
            vars
        });
        let shader = vars.draw_shader_id.expect("Splash volume probe compiled").index;
        vars.geometry_id = Some(geometry.geometry_id());
        let uniforms_gen = cx.next_uniform_gen();
        let mapping = &cx.draw_shaders[shader].mapping;
        let slot = |name| mapping.textures.iter().position(|t| t.id == name).expect("reflected texture slot");
        vars.set_texture(slot(id!(red)), &red);
        vars.set_texture(slot(id!(color)), &color);
        let call = CxDrawCall::new(mapping, &vars, 0.0, uniforms_gen);
        let slots = call.total_instance_slots;
        assert!(slots > 0);
        let redraw = cx.redraw_id;
        let recording_gen = cx.next_uniform_gen();
        let items = &mut cx.draw_lists[list.id()];
        items.clear_draw_items(redraw, recording_gen, uniforms_gen);
        let item = items.draw_items.push_item(redraw, CxDrawKind::DrawCall(call));
        item.instances.as_mut().unwrap().resize(slots, 0.0);
        items.draw_items.finish_recording();

        cx.fb_compile_shaders(&mut fb);
        let pipeline = fb.pipes[cx.draw_shaders[shader].pipeline_id.unwrap()].id;
        hal.submit(&fb.w.buf());
        fb.submitted();

        let mut store = EventStore::new(info.session, 64, 1 << 16);
        let mut wait = |accept: &mut dyn FnMut(HalEvent<'_>) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                assert!(std::time::Instant::now() < deadline, "Metal volume probe timed out");
                let mut buf = store.buf();
                let n = hal.pump(10_000_000, &mut buf);
                for (_, e) in store.reader(n, buf.arena_len) {
                    if let HalEvent::PipelineFailed { log, .. } = e { panic!("Metal probe: {}", String::from_utf8_lossy(log)); }
                    if accept(e) { return; }
                }
            }
        };
        wait(&mut |e| matches!(e, HalEvent::PipelineReady { pipeline: p } if p == pipeline));
        fb.pipeline_ready(pipeline);
        // The HAL also admits raw writers. Reject malformed boxes before a blit, even for
        // an allocated volume, and preserve its untouched texels for the probe below.
        let bad_before = hal.with_world(|world| world.session(info.session).unwrap().stats.bad_args);
        // A 2D update addresses a single volume slice. Exercise both sides of the Z bound.
        fb.w.texture_update(red_id, 0, [0, 0, 1, 1], DEPTH as u32 - 1, &[255]);
        fb.w.texture_update(red_id, 0, [0, 0, 1, 1], DEPTH as u32, &[255]);
        fb.w.texture_update_3d(red_id, [0, 0, 2, 1], [0, 1], &[255]);
        fb.w.texture_update_3d(red_id, [0, 0, 1, 1], [DEPTH as u16, 1], &[255]);
        hal.submit(&fb.w.buf());
        fb.submitted();
        assert_eq!(hal.with_world(|world| world.session(info.session).unwrap().stats.bad_args) - bad_before, 3);
        let region = VolumeRegion { origin: [1, 2, 3], extent: [3, 2, 2] };
        red.update_volume(&mut cx, region, 3, 6, &[254; 12]).unwrap();
        color.update_volume(&mut cx, region, 12, 24, &[4, 32, 219, 255].repeat(12)).unwrap();
        let frames = cx.fb_build(&mut fb, &[pass.draw_pass_id()], 0.0, 0);
        assert_eq!(frames.len(), 1);
        for (texture, original) in [(&red, red_id), (&color, color_id)] {
            let id = texture.texture_id();
            assert_eq!(fb.texture_hal_id(id.0, id.generation()), Some(original), "region edits reuse the bound volume");
        }
        let target_id = target.texture_id();
        let target_id = fb.texture_hal_id(target_id.0, target_id.generation()).unwrap();
        hal.submit(&fb.w.buf());
        wait(&mut |e| matches!(e, HalEvent::FrameDone { frame, .. } if frame == frames[0]));
        fb.submitted();
        fb.w.texture_readback(target_id, 1, [0, 0, width as u32, height as u32]);
        hal.submit(&fb.w.buf());
        wait(&mut |e| {
            let HalEvent::Readback { req: 1, status, lease, .. } = e else { return false };
            assert_eq!(status, readback::OK);
            // SAFETY: this session takes its readback lease exactly once.
            let pixels = unsafe { makepad_hal::lease::Held::from_payload(lease) }.unwrap();
            for i in 0..r8.len() {
                let (x, y, z) = (i % SIDE, i / SIDE % SIDE, i / (SIDE * SIDE));
                let edited = (1..4).contains(&x) && (2..4).contains(&y) && (3..5).contains(&z);
                let r = if edited { 254 } else if (x, y, z) == (0, 0, DEPTH - 1) { 255 } else { r8[i] };
                let output = ((z * SIDE + y) * width + x) * 4;
                assert_eq!(pixels[output..output + 4], [r, r, r, 255], "R8 ({x},{y},{z})");
                let output = output + SIDE * 4;
                let want = if edited { &[4, 32, 219, 255][..] } else { &rgba[i * 4..i * 4 + 4] };
                assert_eq!(&pixels[output..output + 4], want, "RGBA8 ({x},{y},{z})");
            }
            let size_pixel = 2 * SIDE * 4;
            assert_eq!(&pixels[size_pixel..size_pixel + 4], &[SIDE as u8, SIDE as u8, DEPTH as u8, 255], "volume size in xyz");
            let empty_pixel = size_pixel + width * 4;
            assert_eq!(&pixels[empty_pixel..empty_pixel + 4], &[1, 1, 1, 255], "unbound slot reads a transparent 1x1x1 volume");
            true
        });
        assert!(hal.close(info.session));
    }

    /// A fresh Cx repaints in full: partial repainting is off until an app opts in, and opting out resets it.
    #[test]
    fn partial_repainting_is_off_until_an_app_opts_in() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(!cx.draw_damage.is_enabled, "a fresh Cx must not repaint partially");
        cx.set_partial_repainting(true);
        assert!(cx.draw_damage.is_enabled, "set_partial_repainting(true) must opt in");
        cx.set_partial_repainting(false);
        assert!(!cx.draw_damage.is_enabled, "set_partial_repainting(false) must opt out again");
    }

    /// A retained draw's bounds come from the item's memo only under the key they were walked
    /// for: every key part changed alone gives exactly what a fresh walk of the contiguous rows
    /// gives (and differs from the bounds before, so a memo that ignored that part would fail),
    /// and a repeated key walks nothing.
    #[test]
    fn retained_bounds_memo_gives_the_walks_bounds_for_every_key_change() {
        use crate::retained_instances::{InstanceSegment, RetainedInstances};
        use std::cell::Cell;
        // rows: rect (x, y, w, h) at 0, a second rect at 4, a clip (x0, y0, x1, y1) at 8
        const SLOTS: usize = 12;
        let row = |x: f32, y: f32, clip: [f32; 4]| [x, y, 10.0, 5.0, x + 1.0, y - 2.0, 4.0, 9.0, clip[0], clip[1], clip[2], clip[3]];
        let open = [-1e9, -1e9, 1e9, 1e9];
        let rows: Vec<[f32; SLOTS]> = vec![
            row(0.0, 0.0, open), row(20.0, 3.0, open), row(-7.0, 40.0, [-5.0, 0.0, 1e9, 1e9]),
            row(55.0, -9.0, open), row(30.0, 70.0, [0.0, 0.0, 34.0, 72.0]),
        ];
        let seg = |r: &[[f32; SLOTS]]| InstanceSegment::new(r.iter().flatten().copied().collect::<Vec<_>>().into());
        let publication = RetainedInstances::from_segments(SLOTS, vec![seg(&rows[..3]), seg(&rows[3..])]).unwrap();
        let other = RetainedInstances::from_segments(SLOTS, vec![seg(&rows[..4])]).unwrap();

        // the walk as it was: the contiguous rows, rect, clip, list shift and clip, pass px
        fn reference(data: &[f32], slots: usize, instances: usize, f: &RectFrame) -> [f32; 4] {
            let (ox, oy, dpi) = f.pass_px;
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for inst in data.chunks_exact(slots).take(instances) {
                let (mut a, mut b) = (inst[f.rect_pos], inst[f.rect_pos + 1]);
                let (mut c, mut d) = (a + inst[f.rect_size], b + inst[f.rect_size + 1]);
                if let Some(k) = f.draw_clip {
                    a = a.max(inst[k]); b = b.max(inst[k + 1]);
                    c = c.min(inst[k + 2]); d = d.min(inst[k + 3]);
                }
                a = (a + f.view_shift[0]).max(f.view_clip[0]);
                b = (b + f.view_shift[1]).max(f.view_clip[1]);
                c = (c + f.view_shift[0]).min(f.view_clip[2]);
                d = (d + f.view_shift[1]).min(f.view_clip[3]);
                if c > a && d > b {
                    let r = [(a - ox) * dpi, (b - oy) * dpi, (c - a) * dpi, (d - b) * dpi];
                    x0 = x0.min(r[0]); y0 = y0.min(r[1]);
                    x1 = x1.max(r[0] + r[2]); y1 = y1.max(r[1] + r[3]);
                }
            }
            if x1 <= x0 || y1 <= y0 { return [0.0; 4]; }
            [x0, y0, x1 - x0, y1 - y0]
        }

        let base = RectFrame { rect_pos: 0, rect_size: 2, draw_clip: Some(8), view_shift: [0.0, 0.0], view_clip: [-1e9, -1e9, 1e9, 1e9], pass_px: (0.0, 0.0, 1.0) };
        let key = |id, region| RetainedBoundsKey::of(id, region, SLOTS, [0, 5], &base);
        assert_ne!(key(1, false), key(1, true), "a publication and a region can share the numeric id");
        assert_ne!(key(1, true), key(1 | (1 << 63), true), "the tag preserves the full region generation");
        assert_ne!(key(1, false), RetainedBoundsKey::of(1, false, SLOTS, [4, 5], &base),
            "changing the first row of a shared slice invalidates its cached bounds");
        let segmented: Vec<&[f32]> = Records::of_publication(&publication, SLOTS, 5).collect();
        let contiguous: Vec<&[f32]> = publication.data().chunks_exact(SLOTS).collect();
        assert_eq!(segmented, contiguous, "segment records are the contiguous rows, in order");

        let memo = Cell::new(None);
        let walks = Cell::new(0);
        let bounds = |p: &RetainedInstances, instances: usize, f: RectFrame| {
            let key = RetainedBoundsKey::of(p.id(), false, SLOTS, [0, instances as u32], &f);
            let got = memo_bounds(&memo, key, || {
                walks.set(walks.get() + 1);
                rects_union(f.rects(Records::of_publication(p, SLOTS, instances)))
            });
            (got, reference(p.data(), SLOTS, instances, &f))
        };
        let (first, want) = bounds(&publication, 5, base);
        assert_eq!(first, want, "a first walk is the reference walk");
        assert_eq!(bounds(&publication, 5, base).0, want, "a repeated key keeps the bounds");
        assert_eq!(walks.get(), 1, "a repeated key walks nothing");

        let changes: [(&str, &RetainedInstances, usize, RectFrame); 9] = [
            ("publication", &other, 4, base),
            ("instances", &publication, 3, base),
            ("rect_pos", &publication, 3, RectFrame { rect_pos: 4, ..base }),
            ("rect_size", &publication, 3, RectFrame { rect_pos: 4, rect_size: 6, ..base }),
            ("draw_clip", &publication, 5, RectFrame { draw_clip: None, ..base }),
            ("view_shift", &publication, 5, RectFrame { view_shift: [3.0, -4.0], ..base }),
            ("view_clip", &publication, 5, RectFrame { view_clip: [2.0, 1.0, 60.0, 50.0], ..base }),
            ("pass origin", &publication, 5, RectFrame { pass_px: (5.0, 6.0, 1.0), ..base }),
            ("pass dpi", &publication, 5, RectFrame { pass_px: (0.0, 0.0, 2.0), ..base }),
        ];
        let mut before = want;
        for (i, (part, p, instances, f)) in changes.into_iter().enumerate() {
            let (got, want) = bounds(p, instances, f);
            assert_eq!(got, want, "{part}: the memo gives the walk's bounds");
            assert_ne!(want, before, "{part}: the change moves the bounds (the case proves the key part)");
            assert_eq!(walks.get(), i + 2, "{part}: a changed key walks again");
            before = want;
        }
    }

    #[test]
    fn a_staged_upload_sends_the_rows_its_budget_holds_and_keeps_the_rest() {
        // a 4096-wide one-byte page, 1 MB a frame: 256 rows go, the rest waits
        let (band, rest) = staged_band([0, 0, 4096, 4096], 1, 1 << 20);
        assert_eq!(band, [0, 0, 4096, 256]);
        assert_eq!(rest, Some([0, 256, 4096, 3840]));
        // the last band fits: nothing waits
        let (band, rest) = staged_band([0, 3840, 4096, 256], 1, 1 << 20);
        assert_eq!(band, [0, 3840, 4096, 256]);
        assert_eq!(rest, None);
        // a spent budget sends nothing and keeps all of it
        let (band, rest) = staged_band([8, 16, 128, 64], 2, 100);
        assert_eq!(band[3], 0);
        assert_eq!(rest, Some([8, 16, 128, 64]));
    }

    #[test]
    fn buffer_ids_reuse_a_slot_with_a_new_generation() {
        let mut ids = BufIds::default();
        let a = ids.alloc();
        let b = ids.alloc();
        assert_ne!(a.index, b.index);
        ids.release(a);
        let c = ids.alloc();
        assert_eq!(c.index, a.index);
        assert_eq!(c.gen, a.gen + 1);
    }

    #[test]
    fn draw_items_drawing_one_publication_share_its_region() {
        let mut fb = FrameBuilder::default();
        let p = RetainedInstances::new(1, vec![0.0; 16].into()).unwrap();
        let (aux, lit, moved) = ((1, 7), (2, 7), (2, 9));
        let a = fb.inst_use(aux, 1, &p, None, 16, 1);
        let b = fb.inst_use(lit, 1, &p, None, 16, 1);
        assert_eq!(a.region, b.region, "the second pass draws the first one's region");
        assert_eq!(fb.inst_use(moved, 1, &p, None, 16, 1).region, a.region, "an item that moved keeps it too");
        assert_eq!(fb.stats.bytes_uploaded, 64, "all three users share one upload");
        fb.inst_release(moved);
        let prefix = fb.inst_use(aux, 1, &p, None, 8, 1);
        assert_ne!(prefix.region, a.region, "another prefix has its own region");
        assert_eq!(prefix.slab, a.slab, "both prefixes share a slab");
        assert_eq!(fb.regions.inst[&(p.id(), 64)].users, 1, "the aux item let go of the whole prefix");
        fb.inst_release(lit);
        assert!(!fb.regions.store.is_valid(a.region), "the last user released its region");
        assert_eq!(fb.inst_use(lit, 1, &p, None, 8, 1).region, prefix.region, "both remaining items draw the shorter prefix");

        // Close the mostly empty slab, then draw both users through its evacuation.
        let other = fb.regions.store.alloc(64 * 1024, 4, Generation::Old);
        fb.regions.store.release(other.region);
        fb.regions.store.end_frame(2, 1);
        let c = fb.inst_use(lit, 1, &p, None, 8, 1);
        assert_ne!(prefix.region, c.region, "the first user evacuates the prefix");
        assert_eq!(fb.inst_use(aux, 1, &p, None, 8, 1).region, c.region, "the second user follows the move");
        assert_eq!(fb.stats.bytes_uploaded, 64 + 32 + 32, "evacuation uploads the prefix just once");
        assert_eq!(fb.regions.inst[&(p.id(), 32)].users, 2, "both users survive the move");
        assert_eq!(fb.instance_bytes().collect::<Vec<_>>(), [(aux.0, 32)], "the creating list accounts for the live prefix once");
        let full = fb.inst_use(moved, 1, &p, None, 16, 1);
        assert_eq!(full.slab, c.slab, "the eviction covers multiple publication records");
        let mut evicted = fb.buffer_evicted(fb.slabs[c.slab as usize]).unwrap();
        evicted.sort_unstable();
        assert_eq!(evicted, [aux, lit, moved], "eviction identifies every item on that slab");
        assert!(fb.regions.inst.is_empty() && fb.regions.inst_items.is_empty(), "eviction forgets all invalid publication records");
        let restored = fb.inst_use(lit, 2, &p, None, 8, 1);
        assert_ne!(restored.region, c.region, "eviction is restored with a new region");
        let latest = fb.inst_use(lit, 3, &p, None, 8, 1);
        assert_ne!(latest.region, restored.region, "a new list generation drops the last reference");
        fb.backend_changed(fb.info);
        let reuploaded = fb.inst_use(lit, 3, &p, None, 8, 1);
        assert_ne!(reuploaded.region, latest.region, "a cached item recovers when its recorded region is gone");
        assert_eq!(fb.regions.inst[&(p.id(), 32)].users, 1, "restoring the region preserves its user count");
        assert_eq!(fb.device_reset(|_, _| false), [lit], "reset reports the remaining user");
        assert!(fb.regions.inst.is_empty() && fb.regions.inst_items.is_empty() && fb.regions.inst_top.is_empty(), "reset clears publication bookkeeping");
    }

    #[test]
    fn partial_rects_repack_to_tight_rows() {
        // a 4x3 image of 2-byte texels, rect x1 y1 w2 h2
        let img: Vec<u8> = (0..24).collect();
        let packed = pack_rect(&img, 4, 2, [1, 1, 2, 2]);
        assert_eq!(packed, vec![10, 11, 12, 13, 18, 19, 20, 21]);
    }

    #[test]
    fn pipelines_pending_counter_tracks_every_transition() {
        let mut fb = FrameBuilder::default();
        let scan = |fb: &FrameBuilder| fb.pipes.iter().filter(|p| !p.ready && !p.failed).count();
        let (gfx, compute, pre_ready, pre_failed) = (Id::new(0, 1), Id::new(1, 1), Id::new(2, 1), Id::new(3, 1));
        fb.push_pipe(PipeRec::new(gfx, 0));
        fb.push_pipe(PipeRec::new(compute, usize::MAX));
        fb.push_pipe(PipeRec { ready: true, ..PipeRec::new(pre_ready, 1) });
        fb.push_pipe(PipeRec { failed: true, ..PipeRec::new(pre_failed, 2) });
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (2, 2));

        fb.pipeline_ready(gfx);
        fb.pipeline_ready(gfx); // repeat ready
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (1, 1));

        fb.pipeline_failed(gfx, "withdrawn"); // ready -> failed
        fb.pipeline_failed(gfx, "duplicate"); // repeat failed
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (1, 1));

        fb.pipeline_ready(gfx); // failed -> ready recovery
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (1, 1));

        fb.pipeline_ready(compute);
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (0, 0));

        let _ = fb.device_reset(|_, _| false); // compute resets to pending; graphics keeps ready
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (1, 1));

        fb.pipeline_failed(compute, "oom");
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (0, 0));
        let _ = fb.device_reset(|_, _| false); // failed compute resets to pending too
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (1, 1));

        fb.backend_changed(fb.info);
        assert_eq!((fb.pipelines_pending(), scan(&fb)), (0, 0));
    }

    /// A live shader edit: the pass keeps its last picture while the new pipeline compiles,
    /// paints again when it is ready, and is not held by one that failed.
    #[test]
    fn a_compiling_pipeline_holds_the_picture_and_its_answer_repaints() {
        let mut fb = FrameBuilder::default();
        let new_id = Id::new(0, 1);
        let bad_id = Id::new(1, 1);
        fb.push_pipe(PipeRec::new(new_id, 0));
        fb.push_pipe(PipeRec::new(bad_id, 1));
        assert_eq!(fb.pipelines_pending(), 2);
        // compiling: the pass waits for it (keeps its picture) and its answer repaints
        assert!(fb.pipeline_waited_for(0));
        // an app asked about it and was told "not yet" (`Cx::draw_shader_ready`)
        fb.asked_unready();
        assert!(!fb.take_answer(), "no answer yet: no DrawShadersReady");
        assert!(fb.pipeline_ready(new_id), "PipelineReady repaints the held pass");
        assert!(fb.take_answer(), "the app told not yet hears the answer");
        assert!(!fb.take_answer(), "once");
        assert!(!fb.pipeline_waited_for(0), "ready: nothing to wait for");
        // a pipeline that fails: the pass that waited paints again, and nobody waits for it after
        assert!(fb.pipeline_waited_for(1));
        assert_eq!(fb.pipeline_failed(bad_id, "line 3: no such function"), Some((1, true)));
        assert_eq!(fb.pipeline_failure(1), Some("line 3: no such function"), "the HAL's log stays with its pipeline");
        assert_eq!(fb.pipeline_failure(0), None, "a pipeline that built has none");
        assert!(!fb.take_answer(), "an answer nobody waited for sends nothing");
        fb.asked_unready();
        assert!(!fb.take_answer(), "a later not-yet waits for the next answer");
        assert!(!fb.pipeline_waited_for(1), "a failed pipeline never holds a picture");
        assert_eq!(fb.pipelines_pending(), 0);
    }

    #[test]
    fn a_draw_whose_pipeline_compiles_leaves_the_paint_not_whole() {
        let mut fb = FrameBuilder::default();
        let rec = |id: Id, ready: bool, failed: bool| PipeRec { ready, failed, ..PipeRec::new(id, 0) };
        fb.push_pipe(rec(Id::new(0, 1), true, false));
        fb.push_pipe(rec(Id::new(1, 1), false, false));
        fb.push_pipe(rec(Id::new(2, 1), false, true));
        fb.pass_whole = true;
        assert!(fb.draw_with(0));
        assert!(fb.pass_whole);
        assert!(!fb.draw_with(2), "a failed pipeline is never drawn");
        assert!(fb.pass_whole, "and the picture is final without it");
        assert!(fb.draw_with(1), "sent; the HAL skips it until it is ready");
        assert!(!fb.pass_whole);
        assert!(fb.pipeline_ready(Id::new(1, 1)), "its answer repaints");
        // a draw whose shader is still queued for compilation
        fb.pass_whole = true;
        fb.left_out();
        assert!(!fb.pass_whole);
    }

    #[test]
    fn a_picture_still_to_paint_costs_no_wholeness_and_an_unfinished_one_does() {
        use crate::os::cx_shared::SampledPicture;
        let picture = |to_paint, unfinished| SampledPicture { to_paint, unfinished };
        let mut fb = FrameBuilder::default();
        fb.pass_whole = true;
        fb.sampled(picture(false, false), true);
        assert!(fb.pass_whole);
        // a producer that paints after this pass (a sibling, another window's
        // beat): what it painted last, a frame older, as before; an animating
        // one would otherwise keep this pass from ever being whole
        fb.sampled(picture(true, false), true);
        assert!(fb.pass_whole);
        // nothing there yet where a picture is still to come
        fb.sampled(picture(true, false), false);
        assert!(!fb.pass_whole);
        // an unfinished picture, whether or not its producer paints again
        for to_paint in [false, true] {
            fb.pass_whole = true;
            fb.sampled(picture(to_paint, true), true);
            assert!(!fb.pass_whole);
        }
    }

    /// A texture pass of 4 x 4 pixels with its own list, ready for `fb_pass` (no window: it
    /// paints whenever it is built).
    fn texture_pass(cx: &mut Cx) -> (crate::draw_pass::DrawPass, crate::draw_list::DrawList, crate::texture::Texture) {
        sized_texture_pass(cx, 4, 4)
    }

    fn sized_texture_pass(cx: &mut Cx, width: usize, height: usize) -> (crate::draw_pass::DrawPass, crate::draw_list::DrawList, crate::texture::Texture) {
        use crate::draw_pass::{CxDrawPassRect, DrawPassClearColor};
        use crate::texture::{TextureFormat, TextureSize};
        let pass = crate::draw_pass::DrawPass::new(cx);
        let list = crate::draw_list::DrawList::new(cx);
        let target = Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 { size: TextureSize::Fixed { width, height }, initial: true });
        pass.set_color_texture(cx, &target, DrawPassClearColor::ClearWith(crate::makepad_math::vec4(0.0, 0.0, 0.0, 0.0)));
        let id = pass.draw_pass_id();
        cx.passes[id].main_draw_list_id = Some(list.id());
        cx.passes[id].dpi_factor = Some(1.0);
        cx.passes[id].pass_rect = Some(CxDrawPassRect::Size(crate::makepad_math::dvec2(width as f64, height as f64)));
        (pass, list, target)
    }

    /// A draw shader with no code, compiled to `pipeline` (None: still queued for compilation).
    fn shader(cx: &mut Cx, pipeline: Option<usize>) -> usize {
        let mapping = cx.with_vm(|vm| {
            let object = vm.new_object();
            let source = vm.new_object_ref(object);
            crate::draw_shader::CxDrawShaderMapping::from_desc(
                source,
                crate::draw_shader::CxDrawShaderCode::Combined { code: String::new() },
                vm,
                &crate::makepad_script::shader_reflection::DrawShaderDesc::default(),
            )
        });
        let index = cx.draw_shaders.shaders.len();
        cx.draw_shaders.shaders.push(crate::draw_shader::CxDrawShader { debug_id: LiveId(0), pipeline_id: pipeline, mapping, options: Default::default() });
        if pipeline.is_none() {
            cx.draw_shaders.compile_set.insert(index);
        }
        index
    }

    /// One draw call of `shader` recorded into `list`.
    fn record_draw(cx: &mut Cx, list: &crate::draw_list::DrawList, shader: usize) {
        use crate::draw_list::{CxDrawCall, CxDrawKind, DrawCallUniforms};
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        let redraw = cx.redraw_id;
        let items = &mut cx.draw_lists[list.id()];
        items.clear_draw_items(redraw, recording_gen, uniforms_gen);
        items.draw_items.push_item(redraw, CxDrawKind::DrawCall(CxDrawCall {
            draw_shader_id: crate::draw_shader::DrawShaderId { index: shader },
            options: crate::draw_shader::CxDrawShaderOptions::default(),
            append_group_id: 0,
            total_instance_slots: 0,
            draw_call_uniforms: DrawCallUniforms::default(),
            geometry_id: None,
            dyn_uniforms: vec![0.0; 4],
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            texture_slots: Default::default(),
            uniform_buffer_slots: Default::default(),
            instance_dirty: true,
            uniforms_dirty: true,
            uniforms_gen,
            turtle_depth: 0.0,
            pick_id: 0,
        }));
        items.draw_items.finish_recording();
    }

    #[test]
    fn a_hard_clipped_list_scissors_its_draws_and_its_sub_lists() {
        use crate::draw_list::DrawList;
        use crate::makepad_math::{dvec2, vec3, Mat4f, Rect};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, root, _target) = sized_texture_pass(&mut cx, 512, 384);
        let id = pass.draw_pass_id();
        cx.passes[id].dpi_factor = Some(2.0);
        let [parent, child, own, sibling, outside] = std::array::from_fn(|_| DrawList::new(&mut cx));
        let clip = Rect { pos: dvec2(10.0, 10.0), size: dvec2(100.0, 50.0) };
        cx.draw_lists[parent.id()].hard_clip = Some(clip);
        cx.draw_lists[parent.id()].draw_list_uniforms.view_transform =
            Mat4f::scaled_translation(2.0, vec3(30.0, 40.0, 0.0));
        cx.draw_lists[outside.id()].hard_clip = Some(Rect { pos: dvec2(1000.0, 1000.0), ..clip });

        let geom = crate::geometry::Geometry::new(&mut cx);
        geom.update(&mut cx, vec![0, 1, 2], vec![0.0; 6]);
        let ready = shader(&mut cx, Some(0));
        let mapping = &mut cx.draw_shaders.shaders[ready].mapping;
        mapping.instances.total_slots = 4;
        mapping.rect_pos = Some(0);
        mapping.rect_size = Some(2);
        mapping.stock_rect_geometry = Some(geom.geometry_id());
        mapping.vertex_extent = crate::draw_shader::VertexExtent::Rect;
        fb.push_pipe(PipeRec { ready: true, ..PipeRec::new(Id::new(0, 1), ready) });
        for list in [&parent, &child, &own, &sibling, &outside] {
            record_draw(&mut cx, list, ready);
            let item = &mut cx.draw_lists[list.id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().geometry_id = Some(geom.geometry_id());
            item.instances.as_mut().unwrap().extend_from_slice(&[190.0, 80.0, 20.0, 10.0]);
        }
        cx.draw_lists[own.id()].draw_items[0].kind.draw_call_mut().unwrap().options.scissor =
            Some([80, 160, 70, 200]);
        let redraw = cx.redraw_id;
        for (host, sub) in [(&root, &parent), (&parent, &child), (&parent, &own),
                            (&root, &sibling), (&root, &outside)] {
            cx.draw_lists[host.id()].append_sub_list(redraw, sub.id());
        }

        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        let buf = fb.w.buf();
        // SAFETY: the writer is borrowed for the lifetime of the packet view.
        let packet = unsafe { buf.view() }.unwrap();
        assert_eq!(packet.draws.len(), 5, "even the fully clipped draw stays in the packet");
        let scissor = |i: usize| packet.draws[i].scissor;
        assert_eq!(scissor(0), [100.0, 120.0, 400.0, 200.0], "transformed parent at dpi 2");
        assert_eq!(scissor(1), scissor(0), "the child inherits the pixel clip");
        assert_eq!(scissor(2), [100.0, 160.0, 50.0, 160.0], "the call also applies its own scissor");
        assert!(scissor(3).iter().all(|n| n.is_nan()), "the sibling has no scissor");
        assert!(scissor(4)[2] == 0.0 || scissor(4)[3] == 0.0, "the clip misses the target");

        // Keep the child's recording in a partially repainted window. Only the child's
        // effective scissor changes: the parent has no ink, and the call's own clip still fits.
        let window = crate::window::WindowHandle::new(&mut cx);
        let wid = window.window_id();
        cx.windows[wid].window_geom.inner_size = dvec2(256.0, 192.0);
        cx.hal.windows.entry(wid.0).or_default().confirmed = true;
        cx.passes[id].parent = CxDrawPassParent::Window(wid);
        cx.hal.info = Some(makepad_hal::HalInfo { flags: makepad_hal::info_flags::PARTIAL_REPAINT, ..Default::default() });
        cx.set_partial_repainting(true);
        cx.draw_lists[parent.id()].draw_items[0].instances.as_mut().unwrap().clear();
        let repaint = |cx: &mut Cx, fb: &mut FrameBuilder| {
            fb.submitted();
            cx.repaint_id += 1;
            cx.fb_pass(fb, id, 0).expect("window repaint");
            let buf = fb.w.buf();
            // SAFETY: the writer is borrowed until the rects and scissor have been copied.
            let packet = unsafe { buf.view() }.unwrap();
            let pass = &packet.passes[0];
            (pass.damage_since, makepad_hal::buffers::read_rects(packet.arena, pass.damage).collect::<Vec<_>>(),
             packet.draws[0].scissor)
        };
        assert_eq!(repaint(&mut cx, &mut fb).0, 0, "first paint covers the window");
        let (since, rects, _) = repaint(&mut cx, &mut fb);
        assert!(since != 0 && rects.is_empty(), "an unchanged clip leaves the retained frame clean");
        cx.draw_lists[parent.id()].hard_clip.as_mut().unwrap().size.x = 25.0;
        let (since, rects, child_scissor) = repaint(&mut cx, &mut fb);
        assert_ne!(since, 0, "the shrink can repaint partially");
        assert_eq!(child_scissor, [100.0, 120.0, 100.0, 200.0], "the retained draw gets the new clip");
        assert!(rects.iter().any(|&[x, y, w, h]| x <= 380.0 && x + w >= 420.0 && y <= 160.0 && y + h >= 180.0),
            "the child's old pixels must be cleared: {rects:?}");

        // Opposite corners alone miss the horizontal extremes of this rotated child.
        let list = &mut cx.draw_lists[child.id()];
        list.hard_clip = Some(Rect { pos: dvec2(10.0, 10.0), size: dvec2(20.0, 10.0) });
        list.draw_list_uniforms.view_shift = crate::makepad_math::vec2(3.0, -1.0);
        let mut transform = Mat4f::scaled_translation(1.0, vec3(55.0, 55.0, 0.0));
        transform.v[1] = 1.0;
        transform.v[4] = -1.0;
        list.draw_list_uniforms.view_transform = transform;
        assert_eq!(repaint(&mut cx, &mut fb).2, [100.0, 154.0, 58.0, 60.0],
            "all four shifted child corners are mapped, then clipped to the parent");
    }

    #[test]
    fn a_hard_clipped_list_resets_depth_to_far_inside_its_scissor_at_its_exit() {
        use crate::draw_list::DrawList;
        use crate::makepad_math::{dvec2, Rect};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, root, _target) = sized_texture_pass(&mut cx, 80, 60);
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32 {
            size: crate::texture::TextureSize::Auto, initial: true,
        });
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        let [outer, inner, tail, host, reset] = std::array::from_fn(|_| DrawList::new(&mut cx));
        let geom = crate::geometry::Geometry::new(&mut cx);
        geom.update(&mut cx, vec![0, 1, 2, 2, 3, 0], vec![0.0; 8]);
        let [ink_pipe, reset_pipe] = std::array::from_fn(|i| {
            let shader = shader(&mut cx, Some(i));
            let mapping = &mut cx.draw_shaders.shaders[shader].mapping;
            if i == 0 {
                mapping.instances.total_slots = 4;
                mapping.rect_pos = Some(0);
                mapping.rect_size = Some(2);
                mapping.stock_rect_geometry = Some(geom.geometry_id());
                mapping.vertex_extent = crate::draw_shader::VertexExtent::Rect;
            } else {
                mapping.instances.total_slots = 1;
            }
            fb.push_pipe(PipeRec { ready: true, ..PipeRec::new(Id::new(i as u32, 1), shader) });
            shader
        });
        for (list, shader) in [(&outer, ink_pipe), (&inner, ink_pipe), (&tail, ink_pipe),
                               (&host, ink_pipe), (&reset, reset_pipe)] {
            record_draw(&mut cx, list, shader);
            let item = &mut cx.draw_lists[list.id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().geometry_id = Some(geom.geometry_id());
            let row: &[f32] = if shader == reset_pipe { &[1.0] } else { &[14., 16., 4., 4.] };
            item.instances.as_mut().unwrap().extend_from_slice(row);
        }
        cx.draw_lists[reset.id()].draw_items[0].kind.draw_call_mut().unwrap().options.depth_test_greater = true;
        cx.depth_reset_list = Some(reset);
        let host_options = &mut cx.draw_lists[host.id()].draw_items[0].kind.draw_call_mut().unwrap().options;
        host_options.scissor = Some([2, 3, 12, 9]);
        host_options.depth_write = false;
        cx.draw_lists[outer.id()].hard_clip = Some(Rect { pos: dvec2(10., 10.), size: dvec2(40., 30.) });
        cx.draw_lists[outer.id()].zbias_hold = Some(4);
        cx.draw_lists[inner.id()].hard_clip = Some(Rect { pos: dvec2(5., 15.), size: dvec2(25., 10.) });
        cx.draw_lists[inner.id()].reset_zbias = true;
        let redraw = cx.redraw_id;
        for (parent, child) in [(&root, &outer), (&outer, &inner), (&outer, &tail), (&root, &host)] {
            cx.draw_lists[parent.id()].append_sub_list(redraw, child.id());
        }

        cx.fb_pass(&mut fb, pass.draw_pass_id(), 0).expect("paint");
        let buf = fb.w.buf();
        // SAFETY: the writer remains borrowed for the packet view.
        let packet = unsafe { buf.view() }.unwrap();
        let ink = Draw::INDEX_U32 | Draw::DEPTH_WRITE | Draw::BLEND;
        let reset = ink | Draw::DEPTH_GREATER;
        let outer = [10., 10., 40., 30.];
        let inner = [10., 15., 20., 10.];
        let expected = [
            (0, ink, outer),
            (0, ink, inner),
            (1, reset, inner),
            (0, ink, outer),
            (1, reset, outer),
            (0, Draw::INDEX_U32 | Draw::BLEND, [2., 3., 12., 9.]),
        ];
        let draws: Vec<_> = packet.draws.iter().map(|d| (d.pipeline.index, d.flags, d.scissor)).collect();
        assert_eq!(draws, expected, "one reset per hard clip, after its contents, with the enclosing draw state restored");

        let no_reset = |cx: &mut Cx, fb: &mut FrameBuilder| {
            fb.submitted();
            cx.repaint_id += 1;
            cx.fb_pass(fb, pass.draw_pass_id(), 0).expect("repaint");
            let buf = fb.w.buf();
            // SAFETY: the packet is inspected while the writer is borrowed.
            let packet = unsafe { buf.view() }.unwrap();
            assert_eq!(packet.draws.len(), 4);
            assert!(packet.draws.iter().all(|d| d.pipeline.index == 0));
        };
        cx.passes[pass.draw_pass_id()].depth_texture = None;
        no_reset(&mut cx, &mut fb);
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        let mask = Texture::new_with_format(&mut cx, TextureFormat::RenderRu8 {
            size: crate::texture::TextureSize::Auto, initial: true,
        });
        // Even a second attachment rules out the reset if over-blending is unavailable.
        pass.add_color_texture(&mut cx, &mask, DrawPassClearColor::ClearWith(Default::default()));
        no_reset(&mut cx, &mut fb);

        let id = pass.draw_pass_id();
        let window = crate::window::WindowHandle::new(&mut cx);
        let wid = window.window_id();
        cx.windows[wid].window_geom.inner_size = dvec2(80., 60.);
        cx.hal.windows.entry(wid.0).or_default().confirmed = true;
        cx.passes[id].parent = CxDrawPassParent::Window(wid);
        cx.passes[id].color_textures.clear();
        cx.hal.info = Some(HalInfo { flags: makepad_hal::info_flags::PARTIAL_REPAINT, ..Default::default() });
        cx.set_partial_repainting(true);
        fb.submitted();
        cx.repaint_id += 1;
        cx.fb_pass(&mut fb, id, 0).expect("first window paint");
        let item = &mut cx.draw_lists[tail.id()].draw_items[0];
        item.instances.as_mut().unwrap()[0] += 1.;
        item.kind.draw_call_mut().unwrap().instance_dirty = true;
        fb.submitted();
        cx.repaint_id += 1;
        cx.fb_pass(&mut fb, id, 0).expect("partial window paint");
        let buf = fb.w.buf();
        // SAFETY: the writer remains borrowed while the packet is inspected.
        let packet = unsafe { buf.view() }.unwrap();
        assert_ne!(packet.passes[0].damage_since, 0, "repaint used the damage walk");
        assert_ne!(packet.draws[1].damage, 0, "the inner draw touches the damaged area");
        assert_eq!(packet.draws.len(), expected.len());
        for (i, expected_scissor) in [(2, inner), (4, outer)] {
            assert_eq!(packet.draws[i].scissor, expected_scissor);
            assert_eq!(packet.draws[i].damage, packet.draws[i-1].damage, "reset covers the same damage");
        }
    }

    #[test]
    fn failed_pipeline_draw_writes_no_uniforms() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, _target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        let geom = crate::geometry::Geometry::new(&mut cx);
        geom.update(&mut cx, vec![0, 1, 2], vec![0.0; 6]);

        let record = |cx: &mut Cx, pipeline| {
            let s = shader(cx, pipeline);
            let mapping = &mut cx.draw_shaders.shaders[s].mapping;
            mapping.instances.total_slots = 4;
            mapping.scope_uniforms_buf = vec![1.0; 4];
            mapping.scope_uniforms_gen = 1;
            record_draw(cx, &list, s);
            let item = &mut cx.draw_lists[list.id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().geometry_id = Some(geom.geometry_id());
            item.instances.as_mut().unwrap().extend_from_slice(&[1.0; 4]);
            s
        };
        let draws_and_bytes = |fb: &FrameBuilder| {
            let buf = fb.w.buf();
            // SAFETY: the writer is borrowed for the duration of the read.
            let view = unsafe { buf.view() }.expect("the built packet");
            (view.draws.len(), view.frames[0].uniforms.len as usize)
        };
        let align = 256usize;
        let padded = |floats: usize| (4 * floats).next_multiple_of(align);
        let pass_padded = padded(cx.passes[id].pass_uniforms.as_slice().len());
        let list_padded = padded(cx.draw_lists[list.id()].draw_list_uniforms.as_slice().len());
        let call_padded = std::mem::size_of::<crate::draw_list::DrawCallUniforms>().next_multiple_of(align);
        let dyn_padded = padded(4);
        let scope_padded = padded(4);

        fb.push_pipe(PipeRec { failed: true, ..PipeRec::new(Id::new(0, 1), 0) });
        record(&mut cx, Some(0));
        cx.repaint_id = 1;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(draws_and_bytes(&fb), (0, pass_padded), "a failed HAL pipeline only writes pass uniforms");
        assert!(fb.pass_whole, "the pipeline failure is final");
        fb.submitted();

        record(&mut cx, None);
        assert_eq!(fb.pipelines_pending(), 0);
        cx.repaint_id = 2;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(draws_and_bytes(&fb), (0, pass_padded), "a queued shader only writes pass uniforms");
        assert!(!fb.pass_whole, "the queued shader still owes a draw");
        fb.submitted();

        let compiling = record(&mut cx, Some(1));
        fb.push_pipe(PipeRec::new(Id::new(1, 1), compiling));
        // A distinct first word in each block, to find it by its slot. The draw call's is its
        // zbias, which the paint-order counter sets: 0 for the first draw.
        cx.draw_lists[list.id()].draw_list_uniforms.view_transform.v[0] = 22.0;
        cx.draw_shaders.shaders[compiling].mapping.scope_uniforms_buf[0] = 44.0;
        {
            let call = cx.draw_lists[list.id()].draw_items[0].kind.draw_call_mut().unwrap();
            call.dyn_uniforms[0] = 33.0;
        }
        cx.passes[id].painted_serial = 0;
        cx.repaint_id = 3;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(draws_and_bytes(&fb), (1, pass_padded + list_padded + call_padded + dyn_padded + scope_padded),
            "a first paint with a compiling HAL pipeline emits one draw with all four blocks");
        {
            use makepad_hal::uniform_slot;
            let buf = fb.w.buf();
            // SAFETY: the writer is borrowed for the duration of the read.
            let view = unsafe { buf.view() }.expect("the built packet");
            let base = view.frames[0].uniforms.off as usize;
            let first_word = |slot: usize| {
                let off = base + view.draws[0].uniforms[slot].off as usize;
                f32::from_le_bytes(view.uniforms[off..off + 4].try_into().unwrap())
            };
            for (slot, name, want) in [
                (uniform_slot::DRAW_CALL, "DRAW_CALL", 0.0),
                (uniform_slot::DRAW_LIST, "DRAW_LIST", 22.0),
                (uniform_slot::DYN, "DYN", 33.0),
                (uniform_slot::SCOPE, "SCOPE", 44.0),
            ] {
                assert_eq!(first_word(slot), want, "the {name} block's first word lands in uniform_slot::{name}");
            }
        }
        assert!(!fb.pass_whole, "the pipeline is still compiling");
        assert!(fb.pipes[1].drawn_unready, "the first paint requested the compiling pipeline");
    }

    /// A window's first frame waits for the pipelines it draws, not for every pipeline made:
    /// with the one it draws ready it presents while one nothing draws still compiles. The one
    /// it draws was wanted while it compiled (it jumps the HAL's compile queue); one a caller
    /// with a fallback asked for counts as drawn.
    #[test]
    fn a_first_frame_waits_only_for_the_pipelines_it_draws() {
        use makepad_hal::{HalCmd, HalEvent};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, target) = texture_pass(&mut cx);
        fb.push_pipe(PipeRec::new(Id::new(0, 1), 0));
        fb.push_pipe(PipeRec::new(Id::new(1, 1), 1));
        let drawn = shader(&mut cx, Some(0));
        let probed = crate::draw_shader::DrawShaderId { index: shader(&mut cx, Some(1)) };
        record_draw(&mut cx, &list, drawn);
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 1, "the one it draws, compiling");
        assert!(fb.pipes[0].wanted && !fb.pipes[1].wanted, "only what it draws jumps the queue");
        fb.pipeline_ready(Id::new(0, 1));
        assert_eq!(fb.pipelines_pending(), 1, "the other still compiles");
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 0, "and the frame presents without it");
        fb.probed_unready(1);
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 1, "a probed one would be drawn");
        assert!(fb.pipes[1].wanted);

        fb.submitted();
        assert!(!fb.take_answer(), "no app waited for the first pipeline");
        cx.hal.frames = fb;
        let pass_id = pass.draw_pass_id();
        let hdr = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: crate::texture::TextureSize::Auto, initial: true });
        pass.add_color_texture(&mut cx, &hdr, DrawPassClearColor::ClearWith(Default::default()));
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32 { size: crate::texture::TextureSize::Auto, initial: true });
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::InitWith(1.0));
        let offscreen = crate::PassLayout::offscreen(
            &[cx.textures[target.texture_id()].format.clone(), cx.textures[hdr.texture_id()].format.clone()],
            Some(&cx.textures[depth.texture_id()].format),
        );
        assert_eq!(cx.pass_layout(pass_id), Some(offscreen), "the declared formats match the attached colour and depth targets");
        assert!(!cx.draw_shader_ready_for(probed, &offscreen), "the explicit layout waits for the same pipeline");
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "a compiling pipeline cannot draw in the layout");
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "two probes before submit share a request");
        cx.hal.frames.want_probed();
        let writer = &cx.hal.frames.w;
        let [cmd] = writer.cmds() else { panic!("expected exactly one layout request") };
        let Some(HalCmd::PipelineWantedIn { id: pipeline, layout, window, colors, depth, samples_views }) = cmd.decode(writer.arena()) else {
            panic!("expected PipelineWantedIn");
        };
        assert_eq!((pipeline, window), (Id::new(1, 1), Id::NONE));
        assert_eq!(colors, [format::BGRA8, format::RGBA16F, PipelineLayout::ABSENT, PipelineLayout::ABSENT], "attachment order before first draw");
        assert_eq!((depth, samples_views.to_le_bytes()), (format::DEPTH32F, [1, 1]));
        cx.hal.frames.submitted();
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "still waiting across submits");
        cx.hal.frames.want_probed();
        assert!(cx.hal.frames.w.is_empty(), "the next submit sends nothing for the same pair");
        cx.hal_intake(0, HalEvent::PipelineLayoutReady { pipeline, layout });
        assert!(cx.hal.frames.take_answer(), "the layout answer wakes the caller");
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "the base pipeline still compiles");
        cx.hal_intake(0, HalEvent::PipelineReady { pipeline });
        assert!(cx.hal.frames.take_answer(), "the base answer wakes the caller again");
        assert!(cx.draw_shader_ready_in(probed, pass_id), "both answers allow the draw");

        let window = crate::window::WindowId(2, 1);
        cx.passes[pass_id].parent = CxDrawPassParent::Window(window);
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "a ready offscreen layout cannot answer for a window");
        cx.hal.frames.want_probed();
        let writer = &cx.hal.frames.w;
        let [cmd] = writer.cmds() else { panic!("expected one request for the window") };
        let Some(HalCmd::PipelineWantedIn { layout, window, colors, .. }) = cmd.decode(writer.arena()) else { panic!("expected PipelineWantedIn") };
        assert_eq!(window, Id::new(2, 1));
        assert_eq!(colors, [format::WINDOW_TARGET, PipelineLayout::ABSENT, PipelineLayout::ABSENT, PipelineLayout::ABSENT]);
        cx.hal_intake(0, HalEvent::PipelineLayoutReady { pipeline, layout });
        assert!(cx.draw_shader_ready_in(probed, pass_id), "the window's own layout answered");
        cx.passes[pass_id].parent = CxDrawPassParent::Window(crate::window::WindowId(2, 2));
        let diagnostic = "Metal rejected the fragment output for this attachment";
        cx.hal_intake(0, HalEvent::PipelineLayoutFailed {
            pipeline, layout: PipelineLayout::UNPROBED, log: diagnostic.as_bytes(),
        });
        // The first draw can fail without a logical layout id. Querying
        // its reason alone asks the HAL to match its retained driver result.
        assert_eq!(cx.draw_shader_failure_in(probed, pass_id), None);
        cx.hal.frames.submitted();
        cx.hal.frames.want_probed();
        let writer = &cx.hal.frames.w;
        let [want] = writer.cmds() else { panic!("expected one probe of the failed variant") };
        let Some(HalCmd::PipelineWantedIn { layout: rejected_layout, .. }) = want.decode(writer.arena()) else { panic!("expected a layout probe") };
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "a new window in the same slot needs its own state");
        cx.hal_intake(0, HalEvent::PipelineLayoutFailed {
            pipeline, layout: rejected_layout, log: diagnostic.as_bytes(),
        });
        assert!(cx.hal.frames.take_answer(), "a failure wakes the host waiting on this pass");
        cx.hal_intake(0, HalEvent::PipelineReady { pipeline });
        cx.hal_intake(0, HalEvent::PipelineLayoutReady { pipeline, layout: rejected_layout });
        assert_eq!(cx.draw_shader_failure_in(probed, pass_id), Some(diagnostic));
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "later completions cannot revive a rejected layout");
        assert_eq!(cx.draw_shader_failure(probed), None, "the base pipeline is still usable");
        cx.passes[pass_id].parent = CxDrawPassParent::Window(crate::window::WindowId(2, 1));
        assert_eq!(cx.draw_shader_failure_in(probed, pass_id), None);
        assert!(cx.draw_shader_ready_in(probed, pass_id), "the original layout still draws");
        cx.hal.frames.submitted();
        let _ = cx.hal.frames.device_reset(|_, _| false);
        cx.passes[pass_id].parent = CxDrawPassParent::None;
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "reset invalidates the offscreen layout too");
        cx.hal.frames.want_probed();
        assert_eq!(cx.hal.frames.w.cmds().len(), 1, "reset discards old wants and permits a fresh one");
        let writer = &cx.hal.frames.w;
        let Some(HalCmd::PipelineWantedIn { layout, .. }) = writer.cmds()[0].decode(writer.arena()) else { panic!("expected a fresh layout request") };
        cx.hal_intake(0, HalEvent::PipelineLayoutReady { pipeline, layout });
        assert!(!cx.draw_shader_ready_in(probed, pass_id), "the old device's base answer cannot make the new layout ready");
        cx.hal_intake(0, HalEvent::PipelineReady { pipeline });
        assert!(cx.draw_shader_ready_in(probed, pass_id), "both answers came from the replacement device");
        cx.passes[pass_id].parent = CxDrawPassParent::Window(crate::window::WindowId(2, 2));
        assert_eq!(cx.draw_shader_failure_in(probed, pass_id), None, "the old device's rejection has expired");
        let unsupported = "volume textures aren't available on Vulkan yet";
        assert!(cx.hal.frames.pipeline_failed(pipeline, unsupported).is_some_and(|(_, repaint)| repaint),
            "a base refusal withdraws an earlier ready picture");
        assert!(!cx.draw_shader_ready(probed, false), "a failed base must not remain ready");
        assert!(!cx.draw_shader_ready_in(probed, pass_id));
        assert_eq!(cx.draw_shader_failure_in(probed, pass_id), Some(unsupported), "every pass sees the capability reason");
        assert!(cx.hal.frames.pipeline_layout_failed(pipeline, PipelineLayout::UNPROBED, unsupported).is_none(),
            "the accompanying layout refusal must not trigger another repaint");
    }

    /// A window's first frame that is drawn, with every glyph there, waits in place for the
    /// pipelines it draws (`Cx::first_frame_pipeline_wait`): one draw event across the hold, where
    /// each beat of the hold used to draw the whole frame again. (A warm start of a large app drew
    /// its viewport three times before its first present.)
    #[test]
    fn first_frame_hold_waits_without_redraw_when_only_pipelines_pending() {
        use makepad_hal::HalEvent;
        use std::time::{Duration, Instant};

        let draws = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = draws.clone();
        let mut cx = Cx::new(Box::new(move |_, event| if matches!(event, crate::event::Event::Draw(_)) { seen.set(seen.get() + 1) }));
        let (_pass, list, _target) = texture_pass(&mut cx);
        let second = crate::draw_list::DrawList::new(&mut cx);
        let mut fb = FrameBuilder::default();
        for pipe in 0..4usize {
            fb.push_pipe(PipeRec::new(Id::new(pipe as u32, 1), pipe));
        }
        let shaders: Vec<usize> = (0..4usize).map(|pipe| shader(&mut cx, Some(pipe))).collect();
        record_draw(&mut cx, &list, shaders[0]);
        record_draw(&mut cx, &second, shaders[1]);
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 2, "the held drawing draws two compiling pipelines");
        cx.hal.frames = fb;
        assert!(!cx.need_redrawing(), "the drawing is done: nothing asks for another");

        // the HAL answers one pipeline per turn of the wait, in its own order: an undrawn one first
        let answers = [2u32, 0, 1];
        let mut turns = 0;
        let hold = cx.first_frame_pipeline_wait(Instant::now() + Duration::from_secs(60), |cx, timeout_ns| {
            assert!(timeout_ns > 0, "each turn waits within the budget");
            assert!(cx.hal_intake(0, HalEvent::PipelineReady { pipeline: Id::new(answers[turns], 1) }));
            turns += 1;
            Some(false)
        });
        assert_eq!(hold.ready(), Some(false), "every drawn pipeline answered: the held drawing is the frame");
        assert_eq!(turns, 3, "it waited for both pipelines it draws");
        assert_eq!(cx.hal.frames.pipelines_pending(), 1, "and not for the one nothing draws: it compiles on behind the frame");
        assert!(!cx.need_redrawing(), "no redraw was asked for across the hold");
        assert_eq!(draws.get(), 0, "and no draw event ran in it: the one before the hold is the only one");

        // a caller with a fallback heard `DrawShadersReady` in the wait: its drawing may show the
        // fallback, so the frame is drawn once more before it goes (never a partial first frame)
        let mut fb = std::mem::take(&mut cx.hal.frames);
        fb.push_pipe(PipeRec::new(Id::new(4, 1), 4));
        let late = shader(&mut cx, Some(4));
        record_draw(&mut cx, &second, late);
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 1);
        cx.hal.frames = fb;
        let hold = cx.first_frame_pipeline_wait(Instant::now() + Duration::from_secs(60), |cx, _| {
            assert!(cx.hal_intake(0, HalEvent::PipelineReady { pipeline: Id::new(4, 1) }));
            Some(true)
        });
        assert_eq!(hold.ready(), Some(true), "an answered fallback draws the frame once more");

        // past its budget with a pipeline still compiling: drawn again on a later beat, as before
        let mut fb = std::mem::take(&mut cx.hal.frames);
        fb.push_pipe(PipeRec::new(Id::new(5, 1), 5));
        let slow = shader(&mut cx, Some(5));
        record_draw(&mut cx, &second, slow);
        assert_eq!(cx.fb_frame_pipelines_pending(&mut fb), 1);
        cx.hal.frames = fb;
        let hold = cx.first_frame_pipeline_wait(Instant::now(), |_, _| panic!("no turn past the budget"));
        assert!(hold.ready().is_none() && !hold.quit(), "timed out: the beat's redraw path takes over");
        let mut slow_turns = 0;
        let hold = cx.first_frame_pipeline_wait(Instant::now() + Duration::from_millis(20), |_, timeout_ns| {
            slow_turns += 1;
            std::thread::sleep(Duration::from_nanos(timeout_ns));
            Some(false)
        });
        assert!(hold.ready().is_none() && !hold.quit() && slow_turns >= 1, "a pipeline that does not answer ends the wait at its budget");
        // the app quits in the wait
        let hold = cx.first_frame_pipeline_wait(Instant::now() + Duration::from_secs(60), |_, _| None);
        assert!(hold.quit(), "a quit in the wait ends the beat");
    }

    /// The pipelines of the shaders the app's Startup handler instantiated go into a batch when
    /// the handler returns (`Cx::hal_startup_shaders`), before any draw event: they compile while
    /// the windows open and the first frame is drawn. The whole queued set goes, and the first
    /// draw's own pass over the queue sends nothing twice.
    #[test]
    fn startup_compile_set_is_submitted_before_first_draw() {
        use makepad_hal::HalCmd;

        let draws = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = draws.clone();
        let mut cx = Cx::new(Box::new(move |_, event| if matches!(event, crate::event::Event::Draw(_)) { seen.set(seen.get() + 1) }));
        assert!(!cx.hal_compile_queued_shaders(), "nothing queued: nothing to send, no batch");
        assert!(cx.hal.frames.w.is_empty());
        let queued = [shader(&mut cx, None), shader(&mut cx, None)];
        assert!(cx.hal_compile_queued_shaders(), "the start's shaders were queued");
        assert_eq!(draws.get(), 0, "no draw event ran before their pipelines were asked for");
        assert!(cx.draw_shaders.compile_set.is_empty(), "the whole queued set went");
        assert!(queued.iter().all(|s| cx.draw_shaders.shaders[*s].pipeline_id.is_some()), "each shader has its pipeline");
        let writer = &cx.hal.frames.w;
        let creates = writer.cmds().iter().filter(|cmd| matches!(cmd.decode(writer.arena()), Some(HalCmd::PipelineCreate { .. }))).count();
        assert!(creates >= 1, "the batch carries the pipeline requests");
        assert_eq!(cx.hal.frames.pipelines_pending(), creates, "and the HAL compiles them from here on");
        assert!(!cx.hal_compile_queued_shaders(), "the first draw's pass over the queue finds nothing to send twice");
        let writer = &cx.hal.frames.w;
        assert_eq!(writer.cmds().iter().filter(|cmd| matches!(cmd.decode(writer.arena()), Some(HalCmd::PipelineCreate { .. }))).count(), creates);
    }

    #[test]
    fn a_pick_waits_for_its_layout_and_finishes_on_an_incomplete_replay() {
        use makepad_hal::{readback, HalCmd};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, target) = texture_pass(&mut cx);
        let hdr = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: crate::texture::TextureSize::Auto, initial: true });
        pass.add_color_texture(&mut cx, &hdr, DrawPassClearColor::ClearWith(Default::default()));
        let shader = shader(&mut cx, Some(0));
        record_draw(&mut cx, &list, shader);
        let pick = Id::new(1, 1);
        fb.push_pipe(PipeRec::new(Id::new(0, 1), shader));
        fb.push_pipe(PipeRec::new(pick, shader));
        fb.pipes[0].pick = Some(1);
        fb.pipeline_ready(pick);
        cx.enable_pick_variants();
        let ticket = cx.request_pick(&target);
        cx.fb_picks(&mut fb);
        fb.want_probed();
        let layout = fb.w.cmds().iter().find_map(|c| match c.decode(fb.w.arena()) {
            Some(HalCmd::PipelineWantedIn { id, layout, colors, .. }) if id == pick => {
                assert_eq!(colors, [format::BGRA8, format::BGRA8, PipelineLayout::ABSENT, PipelineLayout::ABSENT], "pick twins determine the MRT layout");
                Some(layout)
            }
            _ => None,
        }).expect("the ready base still needs a layout probe");
        assert_eq!(cx.pick.requests.len(), 1, "the ticket waits for the layout answer");
        fb.pipeline_layout_ready(pick, layout);
        cx.fb_picks(&mut fb);
        let req = fb.w.cmds().iter().find_map(|c| match c.decode(fb.w.arena()) {
            Some(HalCmd::TextureReadback { req, .. }) => Some(req), _ => None,
        }).expect("layout readiness releases the replay");
        cx.hal_readback(req, readback::INCOMPLETE, [0; 4], None);
        assert!(matches!(cx.take_pick(ticket), Some(Err(crate::pick::PickError::Failed))), "an unencodable draw fails the ticket");
        assert!(cx.pick.requests.is_empty(), "an incomplete readback must not schedule another replay");

        fb.pipeline_layout_failed(pick, layout, "layout rejected");
        let ticket = cx.request_pick(&target);
        cx.fb_picks(&mut fb);
        assert!(matches!(cx.take_pick(ticket), Some(Err(crate::pick::PickError::Failed))), "a rejected layout fails before readback");
    }

    #[test]
    fn a_pick_waits_for_a_sampled_picture_until_its_producer_has_painted() {
        use makepad_hal::HalCmd;
        fn replay(fb: &FrameBuilder) -> Vec<(&'static str, Id)> {
            fb.w.cmds().iter().filter_map(|cmd| match cmd.decode(fb.w.arena()) {
                Some(HalCmd::Frame { kind, target, .. }) if kind & makepad_hal::target::PICK != 0 => Some(("pick", target)),
                Some(HalCmd::TextureReadback { id, .. }) => Some(("readback", id)),
                _ => None,
            }).collect()
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (source, _source_list, picture) = texture_pass(&mut cx);
        let (consumer, list, target) = texture_pass(&mut cx);
        picture.set_transient(&mut cx, true);
        let producer = source.draw_pass_id();
        let shader = shader(&mut cx, Some(0));
        cx.draw_shaders[shader].mapping.textures.push(crate::draw_shader::DrawShaderTextureInput {
            id: LiveId(0), tex_type: crate::makepad_script::shader::TextureType::Texture2d,
        });
        record_draw(&mut cx, &list, shader);
        cx.draw_lists[list.id()].draw_items[0].kind.draw_call_mut().unwrap().texture_slots[0] = Some(picture.clone());
        let (base, pick) = (Id::new(0, 1), Id::new(1, 1));
        fb.push_pipe(PipeRec::new(base, shader));
        fb.push_pipe(PipeRec::new(pick, shader));
        fb.pipes[0].pick = Some(1);
        fb.pipeline_ready(base);
        fb.pipeline_ready(pick);
        fb.pipeline_ready_in(1, cx.fb_pass_layout(consumer.draw_pass_id()).unwrap());
        fb.want_probed();
        let layout = fb.w.cmds().iter().find_map(|cmd| match cmd.decode(fb.w.arena()) {
            Some(HalCmd::PipelineWantedIn { id, layout, .. }) if id == pick => Some(layout),
            _ => None,
        }).expect("the fixture requests the single BGRA pick layout");
        fb.pipeline_layout_ready(pick, layout);
        cx.enable_pick_variants();

        cx.repaint_id = 5;
        cx.passes[producer].painted(true, true, 4);
        cx.passes[producer].paint_dirty = false;
        let ticket = cx.request_pick(&target);
        cx.fb_picks(&mut fb);
        assert!(replay(&fb).is_empty(), "an absent picture holds both the PICK frames and the readback");
        assert!(cx.passes[producer].paint_dirty, "the pick requests a paint from the missing picture's producer");
        assert_eq!(cx.pick.requests.first().map(|r| r.ticket), Some(ticket), "the waiting ticket stays at the head of the queue");

        cx.repaint_id += 1;
        let first_frame = cx.fb_pass(&mut fb, producer, 0).expect("the producer paints into its transient storage");
        cx.fb_picks(&mut fb);
        let [source_id, target_id] = [&picture, &target].map(|original| {
            let id = cx.pick.twins[&original.texture_id()].texture_id();
            fb.texture_hal_id(id.0, id.generation()).expect("each replay pass has an id target")
        });
        let expected = [("pick", source_id), ("pick", target_id), ("readback", target_id)];
        assert_eq!(replay(&fb), expected, "a whole picture releases the feeder, the consumer, then the consumer's readback");
        fb.submitted();

        cx.passes[producer].frame_left_out(first_frame);
        cx.request_pick(&target);
        cx.fb_picks(&mut fb);
        assert!(replay(&fb).is_empty(), "existing storage with an unfinished paint still owes a retry");
        cx.repaint_id += 1;
        let frame = cx.fb_pass(&mut fb, producer, 0).expect("the producer repaints for the second request");
        cx.passes[producer].frame_left_out(frame);
        assert!(cx.passes[producer].incomplete, "the producer's latest paint left a draw out");
        cx.fb_picks(&mut fb);
        assert_eq!(replay(&fb), expected, "a partial paint after the request releases the replay for the HAL to judge");
        fb.submitted();

        fb.texture_destroy(picture.texture_id().0);
        cx.passes[producer].main_draw_list_id = None;
        cx.request_pick(&target);
        cx.fb_picks(&mut fb);
        assert_eq!(replay(&fb), [("pick", target_id), ("readback", target_id)], "a withdrawn producer cannot hold the consumer's pick");
    }

    #[test]
    fn fb_pass_moves_painted_serial_only_when_no_draw_was_left_out() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, _target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        // nothing left out: whole
        cx.repaint_id = 4;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(cx.passes[id].painted_serial, 4);
        assert!(!cx.passes[id].incomplete);
        // a draw whose shader is still queued for compilation: painted, not whole
        let queued = shader(&mut cx, None);
        record_draw(&mut cx, &list, queued);
        cx.repaint_id = 5;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(cx.passes[id].painted_serial, 4, "the paint left a draw out");
        assert!(cx.passes[id].incomplete);
        assert!(cx.passes[id].paint_dirty, "and paints again");
    }

    #[test]
    fn compositor_inputs_follow_the_stereo_pass() {
        use crate::texture::{TextureFormat, TextureSize};
        use makepad_hal::{buffers::Wire, cmds::HalCmd, xr_layers::Layers};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        cx.hal.info = Some(makepad_hal::HalInfo { flags: makepad_hal::info_flags::XR | makepad_hal::info_flags::MULTIVIEW, ..Default::default() });
        cx.hal_xr_start();
        let window = cx.hal.xr.as_ref().unwrap().window;
        cx.windows[window].window_geom.inner_size = crate::makepad_math::dvec2(16.0, 8.0);
        cx.hal.xr.as_mut().unwrap().frame = Some(makepad_hal::XrFrame::default());
        let (card, _card_list, texture) = texture_pass(&mut cx);
        let (pass, _list, _target) = texture_pass(&mut cx);
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        let id = pass.draw_pass_id();
        cx.passes[id].parent = CxDrawPassParent::Xr;
        let mut pose = [0., 0., -1., 0., 0., 0., 1.];
        cx.xr_present_depth(&depth, 0.02, 50.);
        cx.xr_set_quad(7, &texture, pose, [0.2, 0.1], true, true);
        let inputs = |fb: &FrameBuilder| fb.w.cmds().iter().find_map(|cmd| match cmd.decode(fb.w.arena()) {
            Some(HalCmd::XrLayers { layers, .. }) => Some(Layers::read(layers)),
            _ => None,
        });
        cx.repaint_id = 3;
        assert!(cx.fb_pass(&mut fb, card.draw_pass_id(), 0).is_some());
        assert!(inputs(&fb).is_none());
        let submit = |cx: &mut Cx, fb: &mut FrameBuilder| {
            let hw = cx.hal.windows.get_mut(&window.0).unwrap();
            (hw.confirmed, hw.credit) = (true, true);
            cx.repaint_id += 1;
            assert!(cx.fb_pass(fb, id, 0).is_some());
            let frame = inputs(fb);
            fb.submitted();
            frame
        };
        let first = submit(&mut cx, &mut fb).unwrap();
        assert_eq!(first.planes, [0.02, 50.]);
        assert!(!first.depth.is_none() && !first.quads[7].texture.is_none());
        pose[1] = 0.25;
        cx.xr_set_quad(7, &texture, pose, [0.2, 0.1], true, false);
        let moved = submit(&mut cx, &mut fb).unwrap();
        assert!(moved.depth.is_none());
        assert_eq!(moved.quads[7].pose, pose);
        assert_eq!(first.quads[7].revision, moved.quads[7].revision);
        cx.xr_set_quad(7, &texture, pose, [0.2, 0.1], true, true);
        assert_ne!(submit(&mut cx, &mut fb).unwrap().quads[7].revision, first.quads[7].revision);
        cx.xr_hide_quad(7);
        assert!(submit(&mut cx, &mut fb).is_none());
    }

    /// An offscreen XR display's pass (both eyes side by side in one target) is one pass with two
    /// views (`Pass::view_rects`): the whole target its viewport, each eye's half a rect, each
    /// eye's pass uniforms a block, the depth cleared once; its draw list is walked once for both.
    #[test]
    fn an_offscreen_xr_pass_is_one_pass_with_a_view_per_eye() {
        use crate::texture::{TextureFormat, TextureSize};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        cx.hal.info = Some(makepad_hal::HalInfo { flags: makepad_hal::info_flags::XR | makepad_hal::info_flags::XR_OFFSCREEN, ..Default::default() });
        cx.hal_xr_start();
        let window = cx.hal.xr.as_ref().expect("the XR window").window;
        cx.windows[window].window_geom.inner_size = crate::makepad_math::dvec2(16.0, 8.0);
        let hw = cx.hal.windows.get_mut(&window.0).expect("its HAL window");
        (hw.confirmed, hw.credit) = (true, true);
        let xr = cx.hal.xr.as_mut().unwrap();
        (xr.frame, xr.msaa) = (Some(makepad_hal::XrFrame::default()), 4);
        let (pass, _list, _target) = texture_pass(&mut cx);
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32 { size: TextureSize::Fixed { width: 16, height: 8 }, initial: true });
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::InitWith(1.0));
        let id = pass.draw_pass_id();
        cx.passes[id].parent = CxDrawPassParent::Xr;
        cx.repaint_id = 3;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some(), "the XR pass was built");
        let buf = fb.w.buf();
        // SAFETY: the writer is not changed while the view is read
        let view = unsafe { buf.view() }.expect("the built commands");
        assert_eq!(view.passes.len(), 1, "both eyes in one pass");
        let p = &view.passes[0];
        assert_eq!(p.viewport, [0.0, 0.0, 16.0, 8.0], "the pass's viewport is the whole target");
        let rects: Vec<[f32; 4]> = makepad_hal::buffers::read_rects(view.arena, p.view_rects).collect();
        assert_eq!(rects, vec![[0.0, 0.0, 8.0, 8.0], [8.0, 0.0, 8.0, 8.0]], "a view per eye, side by side");
        let block = std::mem::size_of::<crate::draw_pass::DrawPassUniforms>();
        assert_eq!(p.uniforms.len as usize, block, "one block per eye");
        assert_eq!(p.uniform_stride as usize, block.next_multiple_of(256));
        assert!((p.uniforms.off + p.uniform_stride + p.uniforms.len) <= view.frames[0].uniforms.len);
        assert_eq!((p.views, p.samples, p.load[4]), (0, 4, load::CLEAR), "not multiview, the XR samples, depth cleared once");
    }

    #[test]
    fn a_one_view_offscreen_xr_pass_covers_the_whole_target() {
        use crate::texture::{TextureFormat, TextureSize};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        cx.hal.info = Some(makepad_hal::HalInfo { flags: makepad_hal::info_flags::XR | makepad_hal::info_flags::XR_OFFSCREEN, ..Default::default() });
        cx.hal_xr_start();
        cx.hal_xr_display(1, makepad_hal::xr_display_kind::WORN);
        let window = cx.hal.xr.as_ref().expect("the XR window").window;
        cx.windows[window].window_geom.inner_size = crate::makepad_math::dvec2(8.0, 8.0);
        let hw = cx.hal.windows.get_mut(&window.0).expect("its HAL window");
        (hw.confirmed, hw.credit) = (true, true);
        let xr = cx.hal.xr.as_mut().unwrap();
        (xr.frame, xr.msaa) = (Some(makepad_hal::XrFrame::default()), 4);
        let (pass, _list, _target) = texture_pass(&mut cx);
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32 { size: TextureSize::Fixed { width: 8, height: 8 }, initial: true });
        pass.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::InitWith(1.0));
        let id = pass.draw_pass_id();
        cx.passes[id].parent = CxDrawPassParent::Xr;
        cx.repaint_id = 3;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some(), "the XR pass was built");
        let buf = fb.w.buf();
        // SAFETY: the writer is not changed while the view is read
        let view = unsafe { buf.view() }.expect("the built commands");
        assert_eq!(view.passes.len(), 1, "one XR pass");
        let p = &view.passes[0];
        assert_eq!(p.viewport, [0.0, 0.0, 8.0, 8.0], "the pass's viewport is the whole target");
        let rects: Vec<[f32; 4]> = makepad_hal::buffers::read_rects(view.arena, p.view_rects).collect();
        assert_eq!(rects, vec![[0.0, 0.0, 8.0, 8.0]], "one full-width view");
        assert_eq!(p.uniforms.len as usize, std::mem::size_of::<crate::draw_pass::DrawPassUniforms>(), "one block of pass uniforms");
        assert_eq!((p.views, p.samples, p.load[4]), (0, 4, load::CLEAR), "one rect, the XR samples, depth cleared once");
    }

    #[test]
    fn fb_pass_holding_its_picture_for_a_compiling_pipeline_leaves_it_unfinished() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, _target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        cx.repaint_id = 4;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert_eq!(cx.passes[id].painted_serial, 4);
        // recorded again with a draw whose pipeline the HAL is compiling
        fb.push_pipe(PipeRec::new(Id::new(0, 1), 0));
        let compiling = shader(&mut cx, Some(0));
        record_draw(&mut cx, &list, compiling);
        cx.passes[id].paint_dirty = true;
        cx.repaint_id = 5;
        assert!(cx.fb_pass(&mut fb, id, 0).is_none(), "it keeps its picture");
        assert!(cx.passes[id].incomplete);
        assert!(!cx.passes[id].paint_dirty);
        assert_eq!(cx.passes[id].painted_serial, 4);
    }

    /// A grab is of a whole paint: a window frame that left out a draw whose shader is queued, or
    /// whose pipeline the HAL still compiles, is not grabbed (the grab waits), and the paint the
    /// answer brings takes it.
    #[test]
    fn a_grab_waits_for_a_paint_that_skipped_no_draw() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, _target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        let window = crate::window::WindowId(0, 0);
        let grab = makepad_studio_protocol::ScreenshotRequest { request_id: 1, kind_id: 0 };
        // a paint that left out a draw whose shader is still queued for compilation
        cx.screenshot_requests.push(grab.clone());
        let queued = shader(&mut cx, None);
        record_draw(&mut cx, &list, queued);
        cx.repaint_id = 4;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some(), "the paint goes ahead without the draw");
        cx.hal_window_readbacks(&mut fb, window, 4, 4);
        assert_eq!(cx.screenshot_requests.len(), 1, "the grab waits");
        // the shader compiled and its pipeline is ready: the next paint is whole and is grabbed
        cx.draw_shaders.compile_set.remove(&queued);
        cx.draw_shaders.shaders[queued].pipeline_id = Some(0);
        fb.push_pipe(PipeRec { ready: true, ..PipeRec::new(Id::new(0, 1), queued) });
        cx.repaint_id = 5;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        cx.hal_window_readbacks(&mut fb, window, 4, 4);
        assert!(cx.screenshot_requests.is_empty(), "the whole paint is grabbed");
        // the same for a draw sent while the HAL compiles its pipeline (the HAL skips it)
        cx.screenshot_requests.push(grab);
        fb.push_pipe(PipeRec::new(Id::new(1, 1), queued));
        assert!(fb.draw_with(1));
        cx.hal_window_readbacks(&mut fb, window, 4, 4);
        assert_eq!(cx.screenshot_requests.len(), 1, "the grab waits for the pipeline");
        assert!(fb.pipeline_ready(Id::new(1, 1)), "its answer repaints");
        cx.repaint_id = 6;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        cx.hal_window_readbacks(&mut fb, window, 4, 4);
        assert!(cx.screenshot_requests.is_empty(), "the whole paint is grabbed");
    }

    /// A pass whose compute waits for a pipeline keeps its older picture, unfinished: what samples
    /// it is not whole either, so no grab takes it. (An app's march and its grabs went on over a part's
    /// field whose bake waited for its kernel, and the part was missing from a "whole" frame.)
    #[test]
    fn a_pass_waiting_for_its_compute_keeps_an_unfinished_picture() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, _list, target) = texture_pass(&mut cx);
        let (consumer, _consumer_list, _consumer_target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        cx.repaint_id = 4;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        cx.passes[id].paint_dirty = false;
        assert!(!cx.passes[id].incomplete);
        // an unattached compute pass still queued: it was held for a pipeline, and the pass
        // attached behind it waits with it
        crate::gpu_compute::ComputePass::new("held", None).submit(&mut cx);
        crate::gpu_compute::ComputePass::new("bake", Some(id)).submit(&mut cx);
        assert!(cx.fb_pass(&mut fb, id, 0).is_none(), "no paint before its compute");
        assert!(cx.passes[id].incomplete, "the picture it keeps is not what it recorded");
        let picture = crate::os::cx_shared::sampled_picture(&cx.passes, &cx.textures, target.texture_id(), consumer.draw_pass_id(), cx.repaint_id);
        assert!(picture.unfinished, "and what samples it is not whole");
    }

    /// A list recorded again holds only what it draws: a slot that drew a retained publication
    /// and now draws nothing, and a slot past a shorter recording (a spare), let go of their
    /// regions. (An app showed its timed preview while the live tiles it replaced stayed
    /// resident, and two previews of one part at once.)
    #[test]
    fn slots_that_stop_drawing_a_publication_let_go_of_its_region() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fb = FrameBuilder::default();
        let (pass, list, _target) = texture_pass(&mut cx);
        let id = pass.draw_pass_id();
        fb.push_pipe(PipeRec { ready: true, ..PipeRec::new(Id::new(0, 1), 0) });
        let ready = shader(&mut cx, Some(0));
        // one draw of no instances, where the last recording's two slots drew publications
        record_draw(&mut cx, &list, ready);
        let (index, gen) = (list.id().index(), list.id().generation());
        let p = RetainedInstances::new(1, vec![0.0; 16].into()).unwrap();
        fb.inst_use((index, 0), gen, &p, None, 16, 1);
        fb.inst_use((index, 1), gen, &p, None, 8, 1);
        cx.repaint_id = 4;
        assert!(cx.fb_pass(&mut fb, id, 0).is_some());
        assert!(!fb.regions.inst_items.contains_key(&(index, 0)), "the slot that draws nothing now let go");
        assert!(!fb.regions.inst_items.contains_key(&(index, 1)), "the spare let go");
        assert!(fb.regions.inst.is_empty() && fb.regions.store.stats().live_bytes == 0, "both publication regions were released");

        // A slab holding just recordings has no publication users to name on eviction.
        cx.draw_lists[list.id()].draw_items[0].instances.as_mut().unwrap().extend_from_slice(&[3.0, 4.0]);
        let first = cx.fb_instances(&mut fb, list.id(), 0, 2, 1, 5).unwrap();
        fb.submitted();
        cx.hal.frames = fb;
        cx.passes[id].paint_dirty = false;
        cx.hal_intake(0, makepad_hal::HalEvent::BufferEvicted { buffer: first.id });
        assert!(cx.passes[id].paint_dirty, "a slab eviction repaints clean draws");
        let mut fb = std::mem::take(&mut cx.hal.frames);
        let before = fb.stats.bytes_uploaded;
        let restored = cx.fb_instances(&mut fb, list.id(), 0, 2, 1, 6).unwrap();
        assert_ne!(restored.id, first.id, "the draw gets fresh backing");
        assert_eq!(fb.stats.bytes_uploaded - before, 8, "the clean CPU row restores the slab");
        fb.submitted();
        record_draw(&mut cx, &list, ready);
        assert!(!cx.fb_build(&mut fb, &[id], 0.0, 0).is_empty(), "the replacement recording paints");
        assert_eq!(fb.stats.live_bytes, 0, "reusing the slot for an empty draw releases its region");

        // Replacing the publication keeps the item's requested count from the longer stream.
        let previous = RetainedInstances::new(2, vec![1.0; 8].into()).unwrap();
        let shorter = RetainedInstances::new(2, vec![2.0; 4].into()).unwrap();
        cx.draw_lists.set_retained_publication(list.id(), 0, &previous);
        cx.draw_lists[list.id()].draw_items[0].retained_instance_count = previous.count();
        cx.draw_lists.set_retained_publication(list.id(), 0, &shorter);
        let requested = cx.draw_lists[list.id()].draw_items[0].retained_instance_count;
        let before = fb.stats.bytes_uploaded;
        let resident = cx.fb_instances(&mut fb, list.id(), 0, shorter.slots(), requested, 7).unwrap();
        assert_eq!(resident.count as usize, shorter.count(), "resident rows stop at the shorter publication");
        assert_eq!(fb.stats.bytes_uploaded - before, shorter.byte_len() as u64, "only the resident rows count as uploaded bytes");

        // The first segment fills two rows; only the first row of the second segment is drawn.
        fb.flush_inst_runs();
        let segmented = shorter.append(&[3.0, 4.0, 5.0, 6.0]).unwrap();
        let prefix = fb.inst_use((index, 0), gen, &segmented, None, 3, 2);
        let base = u64::from(prefix.first_row) * u64::from(prefix.stride);
        assert!(base > 0, "the segmented prefix follows an earlier allocation in the slab");
        let parts: Vec<_> = fb.inst_runs[prefix.slab as usize].iter().map(|(offset, part)| {
            // SAFETY: segmented owns both immutable slices throughout this assertion.
            (*offset, unsafe { part.as_bytes() })
        }).collect();
        assert_eq!(parts, [(base, as_bytes(&[2.0f32; 4])), (base + 16, as_bytes(&[3.0f32, 4.0]))],
            "each part starts at the region base plus its byte offset and ends at the requested prefix");
    }

    #[test]
    fn strings_are_defined_once() {
        let mut fb = FrameBuilder::default();
        let a = fb.intern("main/calculator");
        let b = fb.intern("main/calculator");
        let c = fb.intern("other");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(fb.intern(""), 0);
        assert_eq!(fb.w.len(), 2, "one StrDef per distinct string");
    }

    #[test]
    fn a_recreated_texture_slot_takes_a_newer_generation() {
        // the HAL treats a destroyed id's generation as stale for good
        let mut fb = FrameBuilder::default();
        let a = fb.next_tex_id(7);
        let b = fb.next_tex_id(7);
        let c = fb.next_tex_id(8);
        assert_eq!((a.index, b.index, c.index), (7, 7, 8));
        assert!(b.gen > a.gen);
        assert_eq!(c.gen, 1);
    }
