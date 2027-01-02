use crate::cmds::{sample_cmds, CMD_TABLE};
use crate::*;

fn open(hal: &Hal, key: u64) -> u32 {
    let info = hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key: key, flags: 0, dpi_hint: 2.0, parent: 0 });
    assert_ne!(info.session, 0);
    assert_eq!(info.dpi, 2.0);
    assert_eq!((info.volume_formats, info.max_volume_dimension), (0, 0), "headless has no sampled volumes");
    info.session
}

#[test]
fn every_command_round_trips() {
    let mut w = CmdWriter::new(1);
    let expected = sample_cmds(&mut w);
    assert_eq!(expected.len(), CMD_TABLE.len());
    assert_eq!(w.cmds().len(), CMD_TABLE.len());
    // 62 core (including TextureUpdate3d, BufferUpdateParts, BufferReadbacks, PipelineWanted, PipelineWantedIn, ClipRead, GpuBudget, WindowChrome, WindowCaption and WindowDpiOverride, with
    // timer start/stop counted separately), 6 embedded, 4 domains, 9 media, 3 native layers, 3 accessibility, 3 fonts, 8 direct display/input
    // (incl. DirectDisplayArrangement, DirectDisplayPacing, DirectTapToClick, DirectDisplayVirtual tag 153), 2 GL interop, 3 mobile system UI (MobileUi,
    // SelectionHandles, Haptic), 1 system back (BackUnhandled), 1 font touch (GlyphTouch, tag 150), 3 tray (TraySet,
    // TrayRemove, WindowAtTray tag 154), 4 XR frame (XrFrameEyes 155, XrPoseLead 156, XrRefreshRate 157, XrLayers 185),
    // 4 accessibility (A11yUpdate 158, A11yActionDone 159, A11yLookupDone 168, InputRefused 175), 1 XR haptic (XrHaptic 163), 4 hosted (WindowScreenOrigin 28,
    // HostedPresented 29, HostedNativeBridge 33, HostedNativeIn 34), 2 GPU profiler readout (GpuProfQuery 35, GpuProfStop 37),
    // 1 hosted focus for accessibility (WindowA11yActive 36), 1 refresh rate (FrameRateBoost 165), 1 working-set reclaim (GpuReclaim 166),
    // 1 PDF print request (PrintPdf 167), 2 notifications (NotifyPost 169, NotifyRemove 170),
    // 1 notice window placement (WindowAtCorner 174), 1 app icon badge (AppBadge 176), 1 attention request (RequestAttention 177),
    // 2 cursor plane commands (CursorImage 183, CursorMove 184), 1 window activation (ActivateWindow 186).
    // The five GPU transfer commands include the stencil-plane upload.
    // The media section (tags 120-129, backend/apple/media) has its own budget.
    let media = CMD_TABLE.iter().filter(|t| (120..130).contains(&t.0)).count();
    let fonts = CMD_TABLE.iter().filter(|t| (130..133).contains(&t.0)).count();
    assert_eq!(media, 9);
    assert_eq!(fonts, 3);
    assert!(media <= 15, "the media section is budgeted at 15 commands, it has {media}");
    assert_eq!(CMD_TABLE.len(), 62 + 6 + 4 + media + fonts + 8 + 2 + 4 + 1 + 3 + 3 + 4 + 4 + 1 + 4 + 2 + 1 + 1 + 1 + 1 + 1 + 2 + 2 + 1 + 1 + 1 + 5 + 2 + 1);
    for ((cmd, want), (tag, name, _)) in w.cmds().iter().zip(&expected).zip(CMD_TABLE) {
        assert_eq!(cmd.tag, *tag, "{name}");
        let got = cmd.decode(w.arena()).unwrap_or_else(|| panic!("{name} does not decode"));
        assert_eq!(&format!("{got:?}"), want, "{name}");
    }
    let tags: std::collections::HashSet<u16> = CMD_TABLE.iter().map(|t| t.0).collect();
    assert_eq!(tags.len(), CMD_TABLE.len(), "tags are unique");
    assert!(Cmd { tag: 9999, ..Default::default() }.decode(&[]).is_none());
}

#[test]
fn hal_cmd_roundtrip_new_copy_cmds() {
    use crate::buffers::{draw_ext_for, pass_colors, pass_colors_valid, read_samplers, PipelineBlob, Wire};
    use crate::cmds::{cmd_tag, HalCmd};

    // 1. Command wire encode/decode round-trip for BufferCopy, BufferClear, TextureCopy, TextureGenerateMips.
    let mut w = CmdWriter::new(1);
    let src_buf = Id::new(1, 1);
    let dst_buf = Id::new(2, 1);
    let src_tex = Id::new(3, 1);
    let dst_tex = Id::new(4, 1);
    let copy_params = TextureCopyParams {
        src_mip: 1,
        src_layer: 2,
        src_origin: [4, 8, 0],
        dst_mip: 0,
        dst_layer: 1,
        dst_origin: [2, 2, 0],
        extent: [16, 16, 1],
    };
    w.buffer_copy(src_buf, dst_buf, 16, 32, 64);
    w.buffer_clear(dst_buf, 8, 24);
    w.texture_copy_params(src_tex, dst_tex, copy_params);
    w.texture_generate_mips(dst_tex);

    let cmds = w.cmds();
    let arena = w.arena();
    assert_eq!(cmds.len(), 4);
    assert_eq!(cmds[0].tag, cmd_tag::BufferCopy);
    assert_eq!(
        cmds[0].decode(arena),
        Some(HalCmd::BufferCopy { src: src_buf, dst: dst_buf, src_off: 16, dst_off: 32, len: 64 })
    );
    assert_eq!(cmds[1].tag, cmd_tag::BufferClear);
    assert_eq!(cmds[1].decode(arena), Some(HalCmd::BufferClear { id: dst_buf, off: 8, len: 24 }));
    assert_eq!(cmds[2].tag, cmd_tag::TextureCopy);
    match cmds[2].decode(arena) {
        Some(HalCmd::TextureCopy { src, dst, params }) => {
            assert_eq!((src, dst), (src_tex, dst_tex));
            assert_eq!(params.len(), TextureCopyParams::SIZE);
            assert_eq!(TextureCopyParams::read(params), copy_params);
        }
        other => panic!("unexpected decode: {other:?}"),
    }
    assert_eq!(cmds[3].tag, cmd_tag::TextureGenerateMips);
    assert_eq!(cmds[3].decode(arena), Some(HalCmd::TextureGenerateMips { id: dst_tex }));

    // 2. Extended RenderStateDesc + PipelineBlob round-trip.
    let rs = RenderStateDesc {
        topology: 4,
        front_face: 1,
        cull: 2,
        state_flags: render_state_flags::DEPTH_TEST | render_state_flags::DEPTH_WRITE | render_state_flags::STENCIL_TEST,
        depth_compare: 3,
        stencil_read_mask: 0xAA,
        stencil_write_mask: 0x55,
        _pad0: 0,
        stencil_front: [2, 0, 1, 2],
        stencil_back: [4, 3, 4, 5],
        depth_bias: -2,
        depth_bias_slope_bits: 1.5f32.to_bits(),
        depth_bias_clamp_bits: 0.25f32.to_bits(),
        color_write_mask: [0x0F, 0x07, 0x03, 0x01, 0x0F, 0x0E, 0x0C, 0x08],
        blend_enable: [1, 0, 1, 0, 0, 0, 0, 1],
        blend_params: [[4, 5, 0, 1, 5, 0], [1, 0, 0, 1, 0, 0], [11, 12, 1, 0, 1, 4], [1, 0, 0, 1, 0, 0],
            [1, 0, 0, 1, 0, 0], [1, 0, 0, 1, 0, 0], [1, 0, 0, 1, 0, 0], [2, 3, 4, 5, 6, 1]],
        sample_mask: 0xFFFF_FFFF,
        color_formats_extra: [format::RGBA8, format::R32F, 0, format::RGBA16_UINT],
    };
    let blob_bytes = CmdWriter::pipeline_blob_with_state(PipelineDesc::default(), b"code", &[0, 1, 2, 3, 4, 0], &[16], &rs);
    let parsed = PipelineBlob::parse(&blob_bytes).expect("valid extended pipeline blob");
    assert_eq!(parsed.render_state, Some(rs));
    assert_ne!(parsed.desc.flags & pipeline_flags::EXTENDED_STATE, 0);
    // An older capture's 72-byte record: four write masks, blend enables and blend parameters,
    // then the sample mask and eight bytes of padding.
    let state_at = blob_bytes.len() - RenderStateDesc::SIZE;
    let mut legacy = Vec::new();
    PipelineDesc { render_state: Range { off: state_at as u32, len: RenderStateDesc::LEGACY_SIZE as u32 }, ..parsed.desc }.write(&mut legacy);
    legacy.extend_from_slice(&blob_bytes[PipelineDesc::SIZE..state_at + 28]);
    legacy.extend_from_slice(&rs.color_write_mask[..4]);
    legacy.extend_from_slice(&rs.blend_enable[..4]);
    rs.blend_params[..4].iter().for_each(|p| legacy.extend_from_slice(p));
    legacy.extend_from_slice(&rs.sample_mask.to_le_bytes());
    legacy.extend_from_slice(&[0; 8]);
    let four = |a: [u8; 8]| [a[0], a[1], a[2], a[3], 0, 0, 0, 0];
    assert_eq!(
        PipelineBlob::parse(&legacy).expect("a pipeline with a 72-byte render state").render_state,
        Some(RenderStateDesc {
            color_write_mask: four(rs.color_write_mask),
            blend_enable: four(rs.blend_enable),
            blend_params: std::array::from_fn(|i| if i < 4 { rs.blend_params[i] } else { [0; 6] }),
            color_formats_extra: [0; 4],
            ..rs
        }),
        "an older capture replays with its four targets"
    );

    // 3. DrawExt + HalSamplerDesc round-trip through Pass::draw_exts.
    let mut fw = CmdWriter::new(1);
    let s0 = HalSamplerDesc {
        address_u: 1,
        address_v: 2,
        address_w: 0,
        filter_flags: 0b0111,
        compare: 3,
        max_anisotropy: 8,
        lod_min_q4: 16,
        lod_max_q2: 32,
    };
    let samplers_rng = fw.put_items(&[s0]);
    let extra_ubufs = fw.put_ids(&[Id::new(10, 1), Id::new(11, 2)]);
    let mut pass = Pass { clear_stencil: 0x7F, stencil_load: pass_stencil_load::CLEAR, ..Default::default() };
    let mut slots = [ColorSlot { id: Id::new(8, 1), ..Default::default() }; 6];
    slots[0].mip = 1;
    slots[4] = ColorSlot { id: Id::new(12, 1), load: pass_load::CLEAR, clear: [0.5, 0.25, 1.0, 0.0], layer: 3, mip: 0 };
    slots[5] = ColorSlot { id: Id::new(13, 1), load: pass_load::LOAD, mip: 2, ..Default::default() };
    fw.put_pass_colors(&mut pass, &slots);
    fw.frame_begin(1, FrameMeta::default());
    fw.pass(pass);
    fw.draw_ext(
        Draw { flags: Draw::NON_INDEXED, index: [0, 3], inst: Inst::none(1), ..Default::default() },
        DrawExt {
            draw_index: 0,
            flags: draw_ext_flags::HAS_BLEND_COLOR | draw_ext_flags::HAS_STENCIL_REF | draw_ext_flags::HAS_VIEWPORT | draw_ext_flags::HAS_DEPTH_RANGE | draw_ext_flags::HAS_BASE_VERTEX
                | draw_ext_flags::HAS_OCCLUSION_QUERY,
            ubufs_extra: extra_ubufs,
            samplers: samplers_rng,
            blend_color: [0.1, 0.2, 0.3, 0.4],
            stencil_ref: 42,
            viewport_override: [1.0, 2.0, 30.0, 40.0],
            depth_range: [0.1, 0.9],
            base_vertex: -3,
            occlusion_set: Id::new(14, 2),
            occlusion_query: 5,
        },
    );
    fw.frame_end(Id::new(9, 1), target::TEXTURE);
    let fbuf = fw.buf();
    let view = unsafe { fbuf.view().unwrap() };
    let pass = &view.passes[0];
    assert_eq!(pass.effective_stencil_load(), pass_load::CLEAR);
    let colors = pass_colors(view.arena, pass);
    assert_eq!(colors[..6], slots, "six colour attachments: four in the pass, two in its record");
    assert!(colors[6..].iter().all(|c| c.id.is_none()), "slots past the record's attachments are empty");
    let got_ext = draw_ext_for(view.arena, pass.draw_exts, 0).expect("draw ext");
    assert_eq!(got_ext.stencil_ref, 42);
    assert_eq!(got_ext.base_vertex, -3);
    assert_eq!(got_ext.blend_color, [0.1, 0.2, 0.3, 0.4]);
    assert_eq!((got_ext.occlusion_set, got_ext.occlusion_query), (Id::new(14, 2), 5), "the occlusion query rides the record");
    let got_samplers: Vec<_> = read_samplers(view.arena, got_ext.samplers).collect();
    assert_eq!(got_samplers, vec![s0]);
    // Written again with one attachment, the pass keeps none of the six before.
    let mut reused = Pass::default();
    let mut rw = CmdWriter::new(1);
    rw.put_pass_colors(&mut reused, &slots);
    rw.put_pass_colors(&mut reused, &slots[..1]);
    assert_eq!((reused.color, reused.color_extra), ([slots[0].id, Id::NONE, Id::NONE, Id::NONE], Range::default()));
    let partial = Pass { color_extra: Range { off: 0, len: 7 }, ..Default::default() };
    assert!(!pass_colors_valid(&[0; 64], &partial), "a record of the wrong size is malformed, not absent");
    assert!(pass_colors_valid(&[], &Pass::default()));

    // 4. End-to-end execution of BufferCopy, BufferClear, TextureCopy, TextureGenerateMips on Headless.
    let hal = Hal::new();
    let sid = open(&hal, 0);
    let mut ew = CmdWriter::new(sid);
    ew.buffer_create(src_buf, buffer_kind::STORAGE, 32, Attr::default());
    ew.buffer_create(dst_buf, buffer_kind::STORAGE, 32, Attr::default());
    ew.buffer_update_owned(src_buf, 0, (0u8..32).collect());
    ew.buffer_copy(src_buf, dst_buf, 4, 8, 16);
    ew.buffer_clear(dst_buf, 12, 4);
    ew.texture_create(src_tex, usage::SAMPLED | usage::RENDER_TARGET, format::RGBA8, 16, 16, [1, 4], Attr::default());
    ew.texture_create(dst_tex, usage::SAMPLED | usage::RENDER_TARGET, format::RGBA8, 16, 16, [1, 4], Attr::default());
    ew.texture_copy_params(
        src_tex,
        dst_tex,
        TextureCopyParams { src_mip: 0, src_layer: 0, src_origin: [0, 0, 0], dst_mip: 0, dst_layer: 0, dst_origin: [0, 0, 0], extent: [8, 8, 1] },
    );
    ew.texture_generate_mips(dst_tex);
    ew.read_buffers(7, &[BufferReadRange { id: dst_buf, offset: 0, len: 32 }]);
    hal.submit(&ew.buf());

    let mut store = EventStore::new(sid, 16, 1024);
    let mut got_bytes = None;
    store.pump_events(&hal, 0, |_, ev, held| {
        if let crate::events::HalEvent::BufferLeases { req: 7, status, .. } = ev {
            assert_eq!(status, readback::OK);
            got_bytes = Some(held[0].to_vec());
        }
    });
    let bytes = got_bytes.expect("BufferLeases event");
    let mut expected_bytes = vec![0u8; 32];
    expected_bytes[8..24].copy_from_slice(&(4u8..20).collect::<Vec<u8>>());
    expected_bytes[12..16].fill(0);
    assert_eq!(bytes, expected_bytes);
    let st = hal.with_world(|w| w.session(sid).unwrap().stats);
    assert_eq!((st.bad_args, st.stale_ids), (0, 0));
}

#[test]
fn bad_arguments_are_counted() {
    let hal = Hal::new();
    let s = open(&hal, 0);
    let mut w = CmdWriter::new(s);
    w.texture_create(Id::new(0, 1), usage::SAMPLED, 999, 16, 16, [1, 1], Attr::default());
    w.texture_create(Id::new(1, 1), usage::SAMPLED, format::RGBA8, 0, 16, [1, 1], Attr::default());
    w.texture_create(Id::new(2, 1), usage::SAMPLED, format::RGBA8, 4, 4, [1, 1], Attr::default());
    w.texture_update(Id::new(2, 1), 0, [2, 2, 4, 4], 0, &[0; 64]); // outside
    w.texture_update(Id::new(2, 1), 0, [0, 0, 4, 4], 0, &[0; 10]); // wrong length
    w.texture_update(Id::new(2, 1), 0, [0, 0, 4, 4], 0, &[0; 64]); // fine
    w.texture_update_stencil(Id::new(2, 1), 0, [0, 0, 4, 4], 0, &[0; 16]); // no stencil plane
    w.texture_update_3d(Id::new(2, 1), [0, 0, 1, 1], [0, 1], &[0; 4]); // a 2D texture
    w.texture_create(Id::new(3, 1), usage::VOLUME | usage::SAMPLED, format::R8, 2, 2, [2, 1], Attr::default()); // unsupported on headless
    w.push(Cmd { tag: 9999, ..Default::default() });
    hal.submit(&w.buf());
    let st = hal.with_world(|w| w.session(s).unwrap().stats);
    assert_eq!((st.bad_args, st.unknown_cmds, st.stale_ids), (7, 1, 0));
}

#[test]
fn a_readback_whose_end_overflows_never_reaches_the_backend() {
    let hal = Hal::new();
    let s = open(&hal, 0);
    let mut w = CmdWriter::new(s);
    w.texture_create(Id::new(0, 1), usage::SAMPLED, format::RGBA8, 4, 4, [1, 1], Attr::default());
    w.texture_readback(Id::new(0, 1), 1, [u32::MAX, 0, 2, 4]);
    w.texture_readback(Id::new(0, 1), 2, [0, 2, 4, u32::MAX]);
    w.texture_readback(Id::new(0, 1), 3, [0, 0, 4, 4]); // headless answers it itself
    hal.submit(&w.buf());
    let mut store = EventStore::new(s, 16, 1024);
    let mut got = Vec::new();
    store.pump_events(&hal, 0, |_, ev, _| {
        if let crate::events::HalEvent::Readback { req, status, .. } = ev { got.push((req, status)); }
    });
    assert_eq!(got, [(1, readback::FAILED), (2, readback::FAILED), (3, readback::NO_RASTER)]);
}

#[test]
fn the_four_ops_work_through_the_global_hal() {
    let info = hal_open(&OpenReq { backend: backend_id::HEADLESS, app_key: 0xfeed, flags: 0, dpi_hint: 0.0, parent: 0 });
    assert_ne!(info.session, 0);
    assert_eq!(hal_open(&OpenReq { backend: 77, ..Default::default() }).session, 0);
    let mut w = CmdWriter::new(info.session);
    w.window_create(Id::new(0, 1), window_kind::NORMAL, Id::NONE, [0.0, 0.0, 10.0, 10.0], false);
    w.frame_begin(1, FrameMeta::default());
    w.frame_end(Id::new(0, 1), target::WINDOW);
    hal_submit(&w.buf());
    hal_wake();
    // Other tests broadcast accessibility events to every session of the global HAL, so drain the
    // queue fully: FrameDone and Wake can sit behind a store's worth of them.
    let mut store = EventStore::new(info.session, 16, 256);
    let mut evs: Vec<String> = Vec::new();
    loop {
        let mut buf = store.buf();
        let n = hal_pump(0, &mut buf);
        if n == 0 {
            break;
        }
        evs.extend(store.reader(n, buf.arena_len).map(|e| format!("{:?}", e.1)));
    }
    assert!(evs.iter().any(|e| e.starts_with("FrameDone")) && evs.iter().any(|e| e.starts_with("Wake")), "{evs:?}");
    // a corrupt batch (misaligned element slice) is rejected whole and counted
    let bytes = [0u8; 13];
    // SAFETY: `bytes` outlives the submit
    let bad = CmdBuf { cmds: unsafe { Slice::from_bytes(&bytes) }, ..w.buf() };
    hal_submit(&bad);
    assert_eq!(Hal::global().with_world(|w| w.session(info.session).unwrap().stats.bad_bufs), 1);
}

#[test]
fn pump_hal_events_delivers_buffer_leases_without_hal_handle() {
    let info = hal_open(&OpenReq {
        backend: backend_id::HEADLESS,
        app_key: 0,
        flags: open_flags::AUXILIARY,
        dpi_hint: 0.0,
        parent: 0,
    });
    assert_ne!(info.session, 0);
    let sid = info.session;
    let buf = Id::new(1, 1);
    let payload: Vec<u8> = (10u8..26).collect();

    let mut w = CmdWriter::new(sid);
    w.buffer_create(buf, buffer_kind::STORAGE, payload.len() as u64, Attr::default());
    w.buffer_update_owned(buf, 0, payload.clone());
    w.read_buffers(11, &[BufferReadRange { id: buf, offset: 0, len: payload.len() as u64 }]);
    hal_submit(&w.buf());

    let mut store = EventStore::new(sid, 16, 4096);
    let mut got = None;
    loop {
        let n = store.pump_hal_events(0, |_, ev, held| {
            if let crate::events::HalEvent::BufferLeases { req: 11, status, .. } = ev {
                assert_eq!(status, readback::OK);
                got = Some(held[0].to_vec());
            }
        });
        if got.is_some() || n == 0 {
            break;
        }
    }
    assert_eq!(got.expect("BufferLeases event via pump_hal_events"), payload);

    let mut qw = CmdWriter::new(sid);
    qw.quit();
    hal_submit(&qw.buf());
    assert!(Hal::global().with_world(|w| w.session(sid).is_none()));
}

/// A backend made outside the crate: an open that names its id makes it once, with the open's
/// flags, and the session runs on it; an id nobody registered, or a factory that fails, is refused.
#[test]
fn registered_backend_is_opened_by_id() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    struct Outside { opened: Arc<AtomicU32>, submits: Arc<AtomicU32> }
    impl Backend for Outside {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::NVCHANNEL, dialect: dialect::SASS, formats: 1 << format::RGBA8, msaa: 1, dpi: 1.0, max_texture: 4096, ..Default::default() }
        }
        fn submit(&mut self, _world: &mut crate::session::World, _session: u32, _view: &crate::buffers::CmdView) {
            self.submits.fetch_add(1, Ordering::Relaxed);
        }
        fn step(&mut self, _world: &mut crate::session::World, _session: u32) {}
        fn next_due(&self, _world: &crate::session::World, _session: u32) -> Option<u64> { None }
        fn session_opened(&mut self, _world: &mut crate::session::World, _session: u32) {
            self.opened.fetch_add(1, Ordering::Relaxed);
        }
    }
    let (made, opened, submits, flags) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let hal = Hal::new();
    let req = OpenReq { backend: backend_id::NVCHANNEL, app_key: 1, flags: open_flags::OFFSCREEN_WINDOWS, dpi_hint: 1.0, parent: 0 };
    assert_eq!(hal.open(&req).session, 0, "an id nobody registered is refused");
    hal.register_backend(backend_id::NVCHANNEL, Box::new(|_ctx: &BackendCtx| Err("no device".to_string())));
    assert_eq!(hal.open(&req).session, 0, "a factory that fails is a refused open");
    assert_eq!(hal.backend_inits(), 0);
    let (m, o, s, f) = (made.clone(), opened.clone(), submits.clone(), flags.clone());
    hal.register_backend(backend_id::NVCHANNEL, Box::new(move |ctx: &BackendCtx| {
        m.fetch_add(1, Ordering::Relaxed);
        f.store(ctx.flags, Ordering::Relaxed);
        // the signals are the HAL's own: calling them from the factory must not deadlock an open
        ctx.notify.ring();
        ctx.sessions.ring(0, false);
        Ok(Box::new(Outside { opened: o.clone(), submits: s.clone() }) as Box<dyn Backend>)
    }));
    let first = hal.open(&req);
    assert_ne!(first.session, 0, "the registered id opens");
    assert_eq!((first.backend, first.dialect), (backend_id::NVCHANNEL, dialect::SASS), "the answer names the backend");
    assert_eq!(flags.load(Ordering::Relaxed), open_flags::OFFSCREEN_WINDOWS, "the factory gets the open's flags");
    let second = hal.open(&OpenReq { app_key: 2, ..req });
    assert_ne!(second.session, 0);
    assert_ne!(second.session, first.session);
    assert_eq!((made.load(Ordering::Relaxed), hal.backend_inits()), (1, 1), "one backend for every session");
    assert_eq!(opened.load(Ordering::Relaxed), 2, "each session is announced to the backend");
    assert_eq!(hal.open(&OpenReq { backend: backend_id::HEADLESS, app_key: 3, ..req }).session, 0, "the Hal keeps the backend it made");
    hal.submit(&CmdWriter::new(first.session).buf());
    assert_eq!(submits.load(Ordering::Relaxed), 1, "a session's batch reaches the registered backend");
    assert!(hal.close(first.session) && hal.close(second.session));
}

#[test]
fn mali_backend_and_midgard_dialect_ids() {
    assert_eq!(backend_id::MALI, 6);
    assert_eq!(dialect::MIDGARD, 6);
}

#[test]
fn amd_backend_and_amdgpu_dialect_ids() {
    assert_eq!(backend_id::AMD, 7);
    assert_eq!(dialect::AMDGPU, 7);
}

#[test]
fn intel_backend_and_intel_xe_dialect_ids() {
    assert_eq!(backend_id::INTEL, 8);
    assert_eq!(dialect::INTEL_XE, 8);
}

#[test]
fn agx_backend_and_dialect_ids() {
    assert_eq!(backend_id::AGX, 9);
    assert_eq!(dialect::AGX, 9);
}

#[cfg(makepad_os)]
#[test]
fn makepad_os_auto_prefers_registered_backend_then_headless() {
    struct MockMali;
    impl Backend for MockMali {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::MALI, dialect: dialect::MIDGARD, formats: 1 << format::RGBA8, msaa: 1, dpi: 1.0, max_texture: 4096, ..Default::default() }
        }
        fn submit(&mut self, _world: &mut crate::session::World, _session: u32, _view: &crate::buffers::CmdView) {}
        fn step(&mut self, _world: &mut crate::session::World, _session: u32) {}
        fn next_due(&self, _world: &crate::session::World, _session: u32) -> Option<u64> { None }
    }
    struct MockAmd;
    impl Backend for MockAmd {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::AMD, dialect: dialect::AMDGPU, formats: 1 << format::RGBA8, msaa: 1, dpi: 1.0, max_texture: 16384, ..Default::default() }
        }
        fn submit(&mut self, _world: &mut crate::session::World, _session: u32, _view: &crate::buffers::CmdView) {}
        fn step(&mut self, _world: &mut crate::session::World, _session: u32) {}
        fn next_due(&self, _world: &crate::session::World, _session: u32) -> Option<u64> { None }
    }
    struct MockIntel;
    impl Backend for MockIntel {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::INTEL, dialect: dialect::INTEL_XE, formats: 1 << format::RGBA8, msaa: 1, dpi: 1.0, max_texture: 16384, ..Default::default() }
        }
        fn submit(&mut self, _world: &mut crate::session::World, _session: u32, _view: &crate::buffers::CmdView) {}
        fn step(&mut self, _world: &mut crate::session::World, _session: u32) {}
        fn next_due(&self, _world: &crate::session::World, _session: u32) -> Option<u64> { None }
    }
    struct MockAgx;
    impl Backend for MockAgx {
        fn info(&self) -> HalInfo {
            HalInfo { backend: backend_id::AGX, dialect: dialect::AGX, formats: 1 << format::RGBA8, msaa: 1, dpi: 1.0, max_texture: 16384, ..Default::default() }
        }
        fn submit(&mut self, _world: &mut crate::session::World, _session: u32, _view: &crate::buffers::CmdView) {}
        fn step(&mut self, _world: &mut crate::session::World, _session: u32) {}
        fn next_due(&self, _world: &crate::session::World, _session: u32) -> Option<u64> { None }
    }

    // Without a registered backend, AUTO on MakepadOS falls back to HEADLESS.
    let hal_empty = Hal::new();
    let fallback = hal_empty.open(&OpenReq { backend: backend_id::AUTO, app_key: 1, flags: 0, dpi_hint: 1.0, parent: 0 });
    assert_ne!(fallback.session, 0);
    assert_eq!(fallback.backend, backend_id::HEADLESS);

    // With MALI registered, AUTO picks MALI and dialect MIDGARD.
    let hal_mali = Hal::new();
    hal_mali.register_backend(backend_id::MALI, Box::new(|_ctx: &BackendCtx| Ok(Box::new(MockMali) as Box<dyn Backend>)));
    let opened = hal_mali.open(&OpenReq { backend: backend_id::AUTO, app_key: 2, flags: 0, dpi_hint: 1.0, parent: 0 });
    assert_ne!(opened.session, 0);
    assert_eq!((opened.backend, opened.dialect), (backend_id::MALI, dialect::MIDGARD));

    // With AMD registered, AUTO picks AMD and dialect AMDGPU.
    let hal_amd = Hal::new();
    hal_amd.register_backend(backend_id::AMD, Box::new(|_ctx: &BackendCtx| Ok(Box::new(MockAmd) as Box<dyn Backend>)));
    let opened_amd = hal_amd.open(&OpenReq { backend: backend_id::AUTO, app_key: 3, flags: 0, dpi_hint: 1.0, parent: 0 });
    assert_ne!(opened_amd.session, 0);
    assert_eq!((opened_amd.backend, opened_amd.dialect), (backend_id::AMD, dialect::AMDGPU));

    // With INTEL registered, AUTO picks INTEL and dialect INTEL_XE.
    let hal_intel = Hal::new();
    hal_intel.register_backend(backend_id::INTEL, Box::new(|_ctx: &BackendCtx| Ok(Box::new(MockIntel) as Box<dyn Backend>)));
    let opened_intel = hal_intel.open(&OpenReq { backend: backend_id::AUTO, app_key: 4, flags: 0, dpi_hint: 1.0, parent: 0 });
    assert_ne!(opened_intel.session, 0);
    assert_eq!((opened_intel.backend, opened_intel.dialect), (backend_id::INTEL, dialect::INTEL_XE));

    // With AGX registered, AUTO picks AGX and dialect AGX.
    let hal_agx = Hal::new();
    hal_agx.register_backend(backend_id::AGX, Box::new(|_ctx: &BackendCtx| Ok(Box::new(MockAgx) as Box<dyn Backend>)));
    let opened_agx = hal_agx.open(&OpenReq { backend: backend_id::AUTO, app_key: 5, flags: 0, dpi_hint: 1.0, parent: 0 });
    assert_ne!(opened_agx.session, 0);
    assert_eq!((opened_agx.backend, opened_agx.dialect), (backend_id::AGX, dialect::AGX));
}

#[test]
fn headless_first_window_frame_callback_fires_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn on_first(_ns: u64) { CALLS.fetch_add(1, Ordering::Relaxed); }

    CALLS.store(0, Ordering::Relaxed);
    on_headless_first_frame_callback(on_first);
    let hal = Hal::new();
    let sid = open(&hal, 0xfeed_face);
    let win = Id::new(1, 1);
    let mut setup = CmdWriter::new(sid);
    setup.window_create(win, window_kind::NORMAL, Id::NONE, [0.0, 0.0, 640.0, 480.0], true);
    hal.submit(&setup.buf());

    for serial in 1..=2 {
        let mut cmd = CmdWriter::new(sid);
        cmd.frame_begin(serial, FrameMeta::default());
        cmd.pass(Pass { viewport: [0.0, 0.0, 640.0, 480.0], load: [pass_load::CLEAR; 5], ..Default::default() });
        cmd.frame_end(win, target::WINDOW);
        hal.submit(&cmd.buf());
    }
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    clear_headless_first_frame_callback();
}
