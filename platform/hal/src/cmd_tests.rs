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
    // TrayRemove, WindowAtTray tag 154), 3 XR frame (XrFrameEyes 155, XrPoseLead 156, XrRefreshRate 157),
    // 4 accessibility (A11yUpdate 158, A11yActionDone 159, A11yLookupDone 168, InputRefused 175), 1 XR haptic (XrHaptic 163), 4 hosted (WindowScreenOrigin 28,
    // HostedPresented 29, HostedNativeBridge 33, HostedNativeIn 34), 2 GPU profiler readout (GpuProfQuery 35, GpuProfStop 37),
    // 1 hosted focus for accessibility (WindowA11yActive 36), 1 refresh rate (FrameRateBoost 165), 1 working-set reclaim (GpuReclaim 166),
    // 1 PDF print request (PrintPdf 167), 2 notifications (NotifyPost 169, NotifyRemove 170),
    // 1 notice window placement (WindowAtCorner 174), 1 app icon badge (AppBadge 176), 1 attention request (RequestAttention 177).
    // The media section (tags 120-129, backend/apple/media) has its own budget.
    let media = CMD_TABLE.iter().filter(|t| (120..130).contains(&t.0)).count();
    let fonts = CMD_TABLE.iter().filter(|t| (130..133).contains(&t.0)).count();
    assert_eq!(media, 9);
    assert_eq!(fonts, 3);
    assert!(media <= 15, "the media section is budgeted at 15 commands, it has {media}");
    assert_eq!(CMD_TABLE.len(), 62 + 6 + 4 + media + fonts + 8 + 2 + 4 + 1 + 3 + 3 + 3 + 4 + 1 + 4 + 2 + 1 + 1 + 1 + 1 + 1 + 2 + 2 + 1 + 1 + 1);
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
    w.texture_update_3d(Id::new(2, 1), [0, 0, 1, 1], [0, 1], &[0; 4]); // a 2D texture
    w.texture_create(Id::new(3, 1), usage::VOLUME | usage::SAMPLED, format::R8, 2, 2, [2, 1], Attr::default()); // unsupported on headless
    w.push(Cmd { tag: 9999, ..Default::default() });
    hal.submit(&w.buf());
    let st = hal.with_world(|w| w.session(s).unwrap().stats);
    assert_eq!((st.bad_args, st.unknown_cmds, st.stale_ids), (6, 1, 0));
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
        (ctx.notify)();
        (ctx.sessions)(0, false);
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
}
