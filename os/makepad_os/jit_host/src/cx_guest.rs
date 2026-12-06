//! A natively linked Cx driven by the resident image's channel session.
use crate::{hal_nv::Direct3dChannel, nv_bridge};
use makepad_hal::{backend_id, dialect, Hal, OpenReq};
use makepad_os_core::abi::KernelPalTable;
use makepad_os_nv::gfx_bin::NvDrawBinary;
use makepad_platform::DrawShaderId;
use makepad_widgets::*;
use std::{cell::{Cell, RefCell}, rc::Rc, time::{Duration, Instant}};

pub(crate) const FONT_IBM_PLEX_SANS_TEXT: &[u8] =
    include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf");
pub(crate) const FONT_NOTO_SANS_REGULAR: &[u8] =
    include_bytes!("../../../../widgets/resources/NotoSans-Regular.ttf");
pub(crate) const FONT_JETBRAINS_MONO: &[u8] =
    include_bytes!("../../../../widgets/resources/jetbrains_mono_variable.ttf");

thread_local! {
    static SASS_TIME: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

#[derive(Default)]
struct App {
    ui: WidgetRef,
    clicks: usize,
    session: u32,
    window: Option<(makepad_hal::Id, u64)>,
    window_selected: bool,
    frames_before_select: u64,
    shaders: Vec<DrawShaderId>,
    startup_error: Option<String>,
}

impl App {
    fn startup(&mut self, cx: &mut Cx) -> Result<(), String> {
        cx.with_vm(|vm| {
            makepad_platform::script::script_mod(vm);
            makepad_widgets::script_mod(vm);
        });
        // Apply the same stock Splash objects that supply the widgets' draw fields. This
        // puts them in Cx's normal shader cache and schedules their HAL pipelines.
        macro_rules! reference {
            ($name:literal, $shader:ty, $source:literal) => {{
                let started = SASS_TIME.with(Cell::get);
                let id = cx.with_vm(|vm| {
                    let value = vm.eval(makepad_platform::makepad_script::ScriptMod::new(
                        "", "", $name, 0, 0, $source, &[],
                    ));
                    <$shader>::script_from_value(vm, value).draw_vars.draw_shader_id
                }).ok_or_else(|| format!("{} has no compiled shader", $name))?;
                let micros = (SASS_TIME.with(Cell::get) - started).as_micros();
                if micros == 0 { return Err(format!("{} reused a cached pipeline before its compile measurement", $name)); }
                let code = cx.draw_shaders.shaders[id.index].mapping.hal_code.as_deref()
                    .ok_or_else(|| format!("{} has no SASS container", $name))?;
                let host = std::fs::read(concat!("/s6e/", $name, ".gfx"))
                    .map_err(|e| format!("{}: {e}", $name))?;
                if code != host {
                    let difference = code.iter().zip(&host).position(|(a, b)| a != b);
                    return Err(format!("{}: image {} bytes, host {} bytes, first difference {:?}",
                        $name, code.len(), host.len(), difference));
                }
                let binary = NvDrawBinary::decode(code).map_err(|e| e.to_string())?;
                println!("[cx-guest] {}: {} us, {} bytes identical to host, vertex {} registers, fragment {} registers",
                    $name, micros, code.len(), binary.vertex.reg_count, binary.fragment.reg_count);
                self.shaders.push(id);
            }};
        }
        reference!("DrawQuad", DrawQuad, "mod.draw.DrawQuad{}");
        reference!("DrawColor", DrawColor, "mod.draw.DrawColor{}");
        reference!("DrawText", DrawText, "mod.draw.DrawText{}");
        reference!("ButtonFace", DrawQuad, "mod.widgets.Button.draw_bg");
        reference!("ButtonText", DrawText, "mod.widgets.Button.draw_text");
        reference!("LabelText", DrawText, "mod.widgets.Label.draw_text");
        reference!("DrawSvg", DrawSvg, "mod.draw.DrawSvg{}");
        self.ui = cx.with_vm(|vm| {
            vm.capture_errors();
            let value = script_eval!(vm, {
                use mod.prelude.widgets.*
                Root{
                    main := Window{
                        window.inner_size: vec2(640, 480)
                        show_caption_bar: false
                        body +: {
                            flow: Down
                            padding: Inset{left: 24 top: 20}
                            spacing: 12
                            increment := Button{width: 120 height: 40 text: "Increment"}
                            count := Label{text: "clicks: 0"}
                        }
                    }
                }
            });
            let root = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            if errors.is_empty() { Ok(root) } else { Err(errors.join("\n")) }
        })?;
        let button = self.ui.button(cx, ids!(increment));
        let button = button.borrow().ok_or("missing stock Button")?;
        let label = self.ui.label(cx, ids!(count));
        let label = label.borrow().ok_or("missing stock Label")?;
        for (name, id) in [("button face", button.draw_bg.draw_vars.draw_shader_id),
            ("button text", button.draw_text.draw_vars.draw_shader_id), ("leading icon", button.draw_icon.draw_vars.draw_shader_id),
            ("trailing icon", button.draw_icon_end.draw_vars.draw_shader_id), ("label text", label.draw_text.draw_vars.draw_shader_id)] {
            if !id.is_some_and(|id| self.shaders.contains(&id)) { return Err(format!("{name} uses an unverified stock pipeline {id:?}")); }
        }
        set_ui_root(cx, &self.ui);
        let window = self.ui.window(cx, ids!(main)).window_id().ok_or("missing guest window")?;
        self.window = Some((makepad_hal::Id::new(window.0 as u32, window.1 as u32),
            Duration::from_secs_f64(cx.display_frame_interval()).as_nanos() as u64));
        cx.redraw_all();
        Ok(())
    }

    fn event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event, Event::Startup) {
            self.startup_error = self.startup(cx).err();
        }
        if let Event::Actions(actions) = event {
            if self.ui.button(cx, ids!(increment)).clicked(actions) {
                self.clicks += 1;
                self.ui.label(cx, ids!(count)).set_text(cx, &format!("clicks: {}", self.clicks));
            }
        }
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}

struct CxGuest {
    cx: Cx,
    app: Rc<RefCell<App>>,
    sid: u32,
}

impl CxGuest {
    fn open(app_key: u64) -> Result<Self, String> {
        let app = Rc::new(RefCell::new(App::default()));
        let events = app.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| events.borrow_mut().event(cx, event)));
        cx.init_cx_os();
        cx.provide_dependency("makepad_widgets/resources/IBMPlexSans-Text.ttf", Rc::new(FONT_IBM_PLEX_SANS_TEXT.to_vec()));
        #[cfg(not(target_arch = "aarch64"))]
        cx.provide_dependency(
            "makepad_widgets/resources/LXGWWenKaiRegular.ttf",
            Rc::new(include_bytes!("../../../../widgets/resources/LXGWWenKaiRegular.ttf").to_vec()),
        );
        #[cfg(not(target_arch = "aarch64"))]
        cx.provide_dependency(
            "makepad_widgets/resources/NotoColorEmoji.ttf",
            Rc::new(include_bytes!("../../../../widgets/resources/NotoColorEmoji.ttf").to_vec()),
        );
        cx.provide_dependency("makepad_widgets/resources/NotoSans-Regular.ttf", Rc::new(FONT_NOTO_SANS_REGULAR.to_vec()));
        cx.provide_dependency("makepad_widgets/resources/jetbrains_mono_variable.ttf", Rc::new(FONT_JETBRAINS_MONO.to_vec()));
        cx.set_shader_const_table_mode(false);
        cx.register_draw_dialect(dialect::SASS, |out, ir, types| {
            let start = Instant::now();
            let code = NvDrawBinary::compile_dialect(out, ir, types);
            SASS_TIME.with(|t| t.set(t.get() + start.elapsed()));
            code
        });
        let hal = Hal::global();
        let info = hal.open(&OpenReq { backend: backend_id::NVCHANNEL, app_key, flags: 0, dpi_hint: 1.0, parent: 0 });
        if info.session == 0 || info.backend != backend_id::NVCHANNEL || info.dialect != dialect::SASS {
            if info.session != 0 { hal.close(info.session); }
            return Err(format!("channel session refused: backend {}, dialect {}", info.backend, info.dialect));
        }
        app.borrow_mut().session = info.session;
        cx.hal_attach_session(info);
        Ok(Self { cx, app, sid: info.session })
    }

    fn turn(&mut self) -> Result<(), String> {
        let alive = self.cx.hal_session_turn(1_000_000, true);
        if let Some(reason) = self.app.borrow_mut().startup_error.take() { return Err(reason); }
        if !alive { return Err("guest session ended".into()); }
        Ok(())
    }

    fn ready(&mut self) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            self.turn()?;
            let select = {
                let app = self.app.borrow();
                if !app.window_selected && crate::hal_nv::session_info(self.sid).and_then(|s| s.chid).is_some() {
                    app.window
                } else { None }
            };
            if let Some((window, beat_ns)) = select {
                nv_bridge::select_screen_window(crate::hal_nv::owner_of(self.sid), window, beat_ns)?;
                let before = self.presented().unwrap_or(0);
                let mut app = self.app.borrow_mut();
                app.window_selected = true;
                app.frames_before_select = before;
                drop(app);
                self.cx.redraw_all();
            }
            let app = self.app.borrow();
            if app.window_selected && app.shaders.len() == 7 && app.shaders.iter().all(|&id| self.cx.draw_shader_ready(id, false))
                && self.cx.frame_completion_serial() != 0
                && nv_bridge::window_flip_progress()?.is_some_and(|(live, count, sent, done)| live && count > 0 && done == sent) {
                return Ok("seven host-identical Splash pipelines ready, first window flip completed".into());
            }
        }
        Err("timed out waiting for the seven guest pipelines and the window frame".into())
    }

    fn presented(&self) -> Result<u64, String> {
        crate::hal_nv::session_info(self.sid).map(|s| s.frames_shown)
            .ok_or_else(|| format!("no GPU session for {}", self.sid))
    }

    fn redraw(&mut self) -> Result<makepad_hal::Pixels, String> {
        let before = self.presented()?;
        let sent = self.cx.frame_submission_serial();
        let start = Instant::now();
        self.cx.redraw_all();
        while self.cx.frame_submission_serial() == sent {
            self.turn()?;
            if start.elapsed() >= Duration::from_secs(30) { return Err("Cx did not submit the requested redraw".into()); }
        }
        let requested = self.cx.frame_submission_serial();
        // This readback names one submitted repaint. Consume FrameDone without
        // scheduling additional animation frames over its render target.
        while self.cx.frame_completion_serial() < requested {
            if !self.cx.hal_session_turn(1_000_000, false) {
                return Err(format!("guest closed before completing redraw {requested}"));
            }
            if start.elapsed() >= Duration::from_secs(30) { return Err(format!("Cx did not complete redraw {requested}")); }
        }
        self.next_window(before)
    }

    fn next_window(&mut self, before: u64) -> Result<makepad_hal::Pixels, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.presented()? == before {
            self.turn()?;
            if Instant::now() >= deadline {
                return Err(format!("redraw timed out after presented frame {before}"));
            }
        }
        self.window_pixels(deadline)
    }

    fn window_pixels(&self, deadline: Instant) -> Result<makepad_hal::Pixels, String> {
        let hal = Hal::global();
        loop {
            let jobs = crate::hal_nv::stats().jobs_done;
            if let Some(px) = hal.window_pixels(self.sid, None) {
                if (px.w, px.h, px.rgba.len()) != (640, 480, 640 * 480 * 4) {
                    return Err(format!("window readback {}x{}, {} bytes", px.w, px.h, px.rgba.len()));
                }
                return Ok(px);
            }
            if !hal.wait_until(deadline.saturating_duration_since(Instant::now()),
                |_| crate::hal_nv::stats().jobs_done != jobs) {
                return Err("window readback timed out".into());
            }
        }
    }

    fn layout(&mut self) -> Result<Layout, String> {
        let ui = &self.app.borrow().ui;
        let button = ui.button(&mut self.cx, ids!(increment));
        let button = button.borrow().ok_or("button not found")?;
        let label = ui.label(&mut self.cx, ids!(count));
        let label = label.borrow().ok_or("label not found")?;
        let area = button.draw_bg.draw_vars.area;
        let list = area.draw_list_id().ok_or("button has no draw list")?;
        let pass = self.cx.draw_lists[list].draw_pass_id.ok_or("button has no draw pass")?;
        let clear = self.cx.passes[pass].clear_color;
        let mut layout = Layout {
            button: area.rect(&self.cx), label: label.area().rect(&self.cx),
            clear: [clear.x, clear.y, clear.z, clear.w],
            face: [f32::NAN; 4], hover: [f32::NAN; 4], linear: self.cx.passes[pass].holds_linear_light(),
        };
        button.draw_bg.get_uniform(&mut self.cx, live_id!(color), &mut layout.face);
        button.draw_bg.get_uniform(&mut self.cx, live_id!(color_hover), &mut layout.hover);
        Ok(layout)
    }

    /// Rasterize the same shaped glyphs from their outlines in CPU memory. Use half coverage
    /// on both images so transparent antialiasing fringes do not count as solid ink.
    fn label_ink(&mut self, pixels: &makepad_hal::Pixels, layout: &Layout, text: &str, slug: bool) -> Result<String, String> {
        use makepad_draw::text::{fonts::Fonts, geom::{Rect as FontRect, Size}, image::{Image, R}};
        let label = self.app.borrow().ui.label(&mut self.cx, ids!(count));
        if label.text() != text { return Err(format!("label reads {:?}, expected {text:?}", label.text())); }
        let label = label.borrow().ok_or("missing label")?;
        let draw = &label.draw_text;
        let size = draw.text_style.font_size * 96.0 / 72.0 * draw.font_scale;
        let fonts = self.cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let family = fonts.borrow_mut().get_or_load_font_family(draw.text_style.font_family_id());
        let shaped = family.get_or_shape(text.into());
        let mut cpu = 0;
        for g in &shaped.glyphs {
            if let Some(outline) = g.font.glyph_outline(g.id) {
                let ems = outline.size_in_ems();
                let dims = Size::new((ems.width * size).ceil() as usize, (ems.height * size).ceil() as usize);
                if dims.width == 0 || dims.height == 0 { continue; }
                let mut glyph = Image::<R>::new(dims);
                outline.rasterize(size, &mut glyph.subimage_mut(FontRect::from(dims)));
                cpu += glyph.as_pixels().iter().filter(|v| v.r() >= 128).count();
            }
        }
        let ground = layout.clear[0];
        let fg = if layout.linear { draw.color.x.powf(2.2) } else { draw.color.x };
        let contrast = (fg - ground) * draw.color.w;
        if contrast.abs() < 1.0 / 255.0 { return Err("label has no measurable red-channel contrast".into()); }
        let mut levels = [false; 256];
        let mut gpu = 0;
        for (i, p) in pixels.rgba.chunks_exact(4).enumerate() {
            let at = dvec2((i % pixels.w as usize) as f64 + 0.5, (i / pixels.w as usize) as f64 + 0.5);
            if layout.label.contains(at) {
                levels[usize::from(p[0])] = true;
                if (f32::from(p[0]) / 255.0 - ground) / contrast >= 0.5 { gpu += 1; }
            } else if !layout.button.contains(at) && p != layout.clear.map(|v| (v * 255.0).round() as u8) {
                return Err(format!("ink outside widget rectangles at {at:?}: {p:?}"));
            }
        }
        let levels = levels.into_iter().filter(|b| *b).count();
        let stats = Hal::global().font_stats();
        let correct_path = if slug { draw.texture_index == 3.0 && stats.slug_glyphs > 0 }
            else { (0.0..=2.0).contains(&draw.texture_index) && stats.raster_slots > 0 };
        let delta = 100.0 * (gpu as f64 - cpu as f64) / cpu as f64;
        let detail = format!("{text:?}, {} dpx/em, GPU {gpu}, CPU {cpu}, delta {delta:+.3}%, {levels} levels, texture index {}, raster slots {}, slug glyphs {}",
            size, draw.texture_index, stats.raster_slots, stats.slug_glyphs);
        if cpu == 0 || levels < 8 || delta.abs() > 15.0 || !correct_path { return Err(detail); }
        Ok(detail)
    }

    fn window(&mut self) -> Result<makepad_hal::Id, String> {
        let id = self.app.borrow().ui.window(&mut self.cx, ids!(main)).window_id().ok_or("lost window")?;
        Ok(makepad_hal::Id::new(id.0 as u32, id.1 as u32))
    }

    fn change_atlas_texel(&mut self, baseline: &makepad_hal::Pixels) -> Result<String, String> {
        use makepad_hal::{buffers::CmdWriter, session::HOST, types::format};
        let (pos, size, min, max, baseline_y) = {
            let label = self.app.borrow().ui.label(&mut self.cx, ids!(count));
            let label = label.borrow().ok_or("missing label")?;
            let vars = &label.draw_text.draw_vars;
            let pair = |id| {
                let mut value = [0.0; 2];
                vars.get_instance_on_area(&self.cx, id, &mut value).then_some(value).ok_or("missing first glyph instance")
            };
            (pair(live_id!(rect_pos))?, pair(live_id!(rect_size))?, pair(live_id!(atlas_min))?,
                pair(live_id!(atlas_max))?, pair(live_id!(baseline_y))?[0])
        };
        let y0 = pos[1] + (pos[1] + baseline_y).round() - (pos[1] + baseline_y);
        let layout = self.layout()?;
        let ground = (layout.clear[0] * 255.0).round() as u8;
        let mut candidate = None;
        for sy in y0.ceil().max(0.0) as u32..((y0 + size[1]).floor() as u32).min(baseline.h) {
            for sx in pos[0].ceil().max(0.0) as u32..((pos[0] + size[0]).floor() as u32).min(baseline.w) {
                let red = baseline.rgba[((sy * baseline.w + sx) * 4) as usize];
                if red.abs_diff(ground) < 2 { continue; }
                let u = min[0] + (max[0] - min[0]) * (sx as f32 + 0.5 - pos[0]) / size[0];
                let v = min[1] + (max[1] - min[1]) * (sy as f32 + 0.5 - y0) / size[1];
                // Pick an ink pixel sampled nearest a texel centre, so a one-texel edit
                // has the greatest weight in the bilinear filter.
                let distance = (u.fract() - 0.5).abs() + (v.fract() - 0.5).abs();
                if candidate.is_none_or(|(best, _, _, _, _)| distance < best) {
                    candidate = Some((distance, u.floor() as u32, v.floor() as u32, sx, sy));
                }
            }
        }
        let (_, x, y, sx, sy) = candidate.ok_or_else(|| format!("no ink samples in glyph {pos:?} + {size:?} (baseline {baseline_y})"))?;
        let rect = [x, y, 1, 1];
        let hal = Hal::global();
        let sid = self.sid;
        let copy = makepad_hal::Id::new(makepad_hal::types::LENT_BASE - 1, 1);
        let (alias, width, height, old) = hal.with_world(|world| -> Result<_, String> {
            let session = world.session(sid).ok_or("no guest")?;
            if session.textures.keys_of(sid).iter().any(|id| id.index == copy.index) {
                return Err("atlas control texture slot already in use".into());
            }
            let (alias, width, height) = session.textures.iter_of(sid)
                .find_map(|(id, e)| e.val.lent.filter(|r| r.child == HOST && r.window.is_none() && e.val.format == format::BGRA8)
                    .map(|_| (id, e.val.w, e.val.h))).ok_or("no lent BGRA8 atlas")?;
            let old = world.font_service().raster_rect_bytes(rect).ok_or("missing atlas texel")?;
            Ok((alias, width, height, old))
        })?;
        // The font service owns its atlas. Bind a guest-owned copy for the control, verify
        // an identical window, and send both one-texel updates through the normal owner API.
        let mut upload = CmdWriter::new(sid);
        upload.texture_create(copy, makepad_hal::types::usage::SAMPLED, format::BGRA8, width, height, [1, 1], Default::default());
        let rows = (65536 / (width * 4)).max(1);
        for y in (0..height).step_by(rows as usize) {
            let band = [0, y, width, rows.min(height - y)];
            let bytes = hal.with_world(|w| w.font_service().raster_rect_bytes(band)).ok_or("lost font atlas")?;
            upload.texture_update_owned(copy, 0, band, 0, bytes);
        }
        hal.submit(&upload.buf());
        drop(upload);
        let fonts = self.cx.get_global::<Rc<RefCell<makepad_draw::text::fonts::Fonts>>>().clone();
        let texture = fonts.borrow().grayscale_texture().clone();
        texture.set_hal_lent(&mut self.cx, LentId { index: copy.index, gen: copy.gen });
        let result = (|| {
            if self.redraw()?.rgba != baseline.rgba { return Err("owned atlas copy changed the unmodified picture".to_string()); }
            let write = |bytes| {
                let mut w = CmdWriter::new(sid);
                w.texture_update_owned(copy, 0, rect, 0, bytes);
                hal.submit(&w.buf());
            };
            write(old.iter().map(|b| b ^ 0x80).collect());
            let changed = self.redraw()?;
            write(old.clone());
            Ok((changed, self.redraw()?))
        })();
        texture.set_hal_lent(&mut self.cx, LentId { index: alias.index, gen: alias.gen });
        let mut retire = CmdWriter::new(sid);
        retire.texture_destroy(copy);
        hal.submit(&retire.buf());
        let (changed, restored) = result?;
        let count = changed.rgba.chunks_exact(4).zip(baseline.rgba.chunks_exact(4)).filter(|(a,b)| a != b).count();
        if count == 0 || restored.rgba != baseline.rgba {
            return Err(format!("atlas ({x},{y}), original {old:?}, sample ({sx},{sy}), glyph {pos:?} + {size:?}, UV {min:?}..{max:?}: {count} changed pixels, restored {}", restored.rgba == baseline.rgba));
        }
        Ok(format!("flipping atlas texel ({x},{y}) changed {count} window pixels; restored exactly"))
    }

    fn hover(&mut self, layout: &Layout, baseline: &makepad_hal::Pixels) -> Result<String, String> {
        let hal = Hal::global();
        let window = self.window()?;
        let centre = layout.button.pos + layout.button.size * 0.5;
        let before = self.presented()?;
        hal.inject(self.sid, makepad_hal::RawEvent::mouse_move(window, centre.x, centre.y, 0.0, 0.0, 0));
        let mut cursor = before;
        let detail = loop {
            let frame = self.next_window(cursor)?;
            cursor = self.presented()?;
            let check = layout.check(&frame, true);
            if cursor > before + 2 { return Err(format!("hover took {} presentations", cursor - before)); }
            if check.is_ok() || cursor == before + 2 { break check?; }
        };
        if layout.hover == layout.face { return Err("theme colours at rest and on hover are identical".into()); }
        hal.inject(self.sid, makepad_hal::RawEvent::mouse_move(window, 0.0, 0.0, 0.0, 0.0, 0));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let image = self.next_window(cursor)?;
            if image.rgba == baseline.rgba { return Ok(detail); }
            cursor = self.presented()?;
            if Instant::now() >= deadline { return Err("hover-out did not restore the window".into()); }
        }
    }

    fn click(&mut self, layout: &Layout, baseline: &makepad_hal::Pixels) -> Result<String, String> {
        use makepad_hal::RawEvent;
        let hal = Hal::global();
        let window = self.window()?;
        let at = layout.button.pos + layout.button.size * 0.5;
        let mut before = self.presented()?;
        hal.inject(self.sid, RawEvent::mouse_move(window, at.x, at.y, 0.0, 0.0, 0));
        hal.inject(self.sid, RawEvent::mouse_down(window, at.x, at.y, 1, 0));
        hal.inject(self.sid, RawEvent::mouse_up(window, at.x, at.y, 1, 0));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let image = self.next_window(before)?;
            before = self.presented()?;
            let clicks = self.app.borrow().clicks;
            if clicks > 1 { return Err(format!("one click incremented the counter to {clicks}")); }
            if clicks == 1 {
                let current = self.layout()?;
                let different = image.rgba.chunks_exact(4).zip(baseline.rgba.chunks_exact(4)).enumerate().any(|(i, (a, b))| {
                    let p = dvec2((i % image.w as usize) as f64 + 0.5, (i / image.w as usize) as f64 + 0.5);
                    (current.label.contains(p) || layout.label.contains(p)) && a != b
                });
                if different { return self.label_ink(&image, &current, "clicks: 1", true); }
            }
            if Instant::now() >= deadline { return Err(format!("after click, counter {clicks}, label ink unchanged")); }
        }
    }

    fn heavy_frame(&mut self) -> Result<String, String> {
        use makepad_draw::text::fonts::{set_glyph_rendering, GlyphRendering};
        use makepad_os_nv::eng3d::{NVCE97_SET_DRAW_CONTROL_A, NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX,
            NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A, NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST,
            NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT, NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE};
        use makepad_os_nv::pushbuf::{decode_header, decode_methods, SECOP_IMMD, SECOP_INC, SUBCH_3D};
        let label = self.app.borrow().ui.label(&mut self.cx, ids!(count));
        let original_size = {
            let mut l = label.borrow_mut().ok_or("missing label")?;
            std::mem::replace(&mut l.draw_text.text_style.font_size, 3.0)
        };
        // Forty short rows fit inside the window at 4 device px per em.
        let row = "i".repeat(100);
        label.set_text(&mut self.cx, &vec![row; 40].join("\n"));
        set_glyph_rendering(&mut self.cx, GlyphRendering::Atlas);
        crate::hal_nv::capture_window_ring(self.sid);
        let frame = self.redraw();
        let ring = crate::hal_nv::take_window_ring();
        frame?;
        let (submissions, words) = ring.ok_or("no submitted window ring")?;
        let (mut i, mut last, mut instances, mut draws, mut max_words, mut per_instance) = (0, 0, 0, 0, 0, 0);
        let mut max_single_draw_instances = 0;
        let legacy_instance_methods = decode_methods(&words)?.into_iter().filter(|&(subch, method, _)|
            subch == SUBCH_3D && matches!(method, NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST |
                NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT)).count();
        while i < words.len() {
            let (op, n, subch, method) = decode_header(words[i]);
            let n = if op == SECOP_IMMD { 0 } else { n as usize };
            let end = i + n + 1;
            let data = words.get(i + 1..end).ok_or("short method in captured window frame")?;
            if method == NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX {
                last = i;
            } else if subch == SUBCH_3D && method == NVCE97_SET_DRAW_CONTROL_A {
                if op != SECOP_INC || n != 2 && n != 4 || data[0] & NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE == 0 {
                    return Err(format!("invalid hardware instance iteration at method word {i}"));
                }
                let length = if n == 4 { end - last } else {
                    if end >= words.len() || decode_header(words[end]).3 != NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A {
                        return Err("unindexed draw missing vertex range".into());
                    }
                    end + 1 + decode_header(words[end]).1 as usize - last
                };
                max_single_draw_instances = max_single_draw_instances.max(data[1]);
                instances += data[1] as usize;
                draws += 1;
                max_words = max_words.max(length);
                per_instance += length.saturating_sub(if n == 4 { 7 } else { 8 });
            }
            i = end;
        }
        let label_instances = label.borrow().and_then(|l| l.draw_text.draw_vars.area.valid_instance(&self.cx).map(|a| a.instance_count));
        let detail = format!("label {label_instances:?} glyphs, {instances} total instances in {draws} draws, {submissions} ring submission, largest draw {max_single_draw_instances}, legacy methods {legacy_instance_methods}, instance_words={per_instance}, max draw words={max_words}");
        if submissions != 1 || label_instances != Some(4000) || max_single_draw_instances < 4000 || draws > 8 ||
            legacy_instance_methods != 0 || max_words > 8 || per_instance != 0 { return Err(detail); }
        label.borrow_mut().ok_or("missing label")?.draw_text.text_style.font_size = original_size;
        label.set_text(&mut self.cx, "clicks: 1");
        set_glyph_rendering(&mut self.cx, GlyphRendering::Slug);
        self.redraw()?;
        Ok(detail)
    }

    fn other_session(&mut self, runaway: bool) -> Result<String, String> {
        use makepad_hal::{buffers::CmdWriter, types::{buffer_kind, Attr}};
        let hal = Hal::global();
        let scene = crate::s6c_scene("ui")?;
        let program = if runaway { Some(crate::s6c_read(crate::S6C_RUNAWAY, "gfx")?) } else { None };
        let mut peer = crate::S6cApp::open(hal, &scene, "peer", 0x6e03, program.as_deref())?;
        let result = (|| {
            let id = crate::s6c_id(0);
            peer.pump(hal, "peer PipelineReady", |p| p.ready.contains(&id) || p.failed.contains(&id))?;
            if !peer.ready.contains(&id) { return Err("peer pipeline failed".into()); }
            let info = |sid| crate::hal_nv::session_info(sid).ok_or("lost channel session");
            let guest_before = info(self.sid)?;
            if runaway {
                crate::hal_nv::watch_frame(self.sid);
                peer.submit_frame(hal, &scene, 0);
                self.redraw()?;
                let turns = crate::hal_nv::ready_frame_turns().ok_or("no observed guest FrameDone")?;
                peer.pump(hal, "peer fault", |p| p.frames_done == 1)?;
                let fault = info(peer.sid)?;
                let guest = info(self.sid)?;
                let stats = crate::hal_nv::stats();
                if turns > 1 || fault.fault.is_none() || fault.frames_shown != 0 || fault.chid == guest.chid
                    || guest.frames_shown <= guest_before.frames_shown || stats.waits_under_lock != 0 || stats.waits_under_bridge != 0 {
                    return Err(format!("ready turns {turns}, peer {fault:?}, guest {guest:?}, waits {stats:?}"));
                }
                Ok(format!("guest FrameDone after {turns} ready worker turns; peer fault isolated; waits under both locks zero"))
            } else {
                // PipelineReady may precede the scene's three queued setup uploads.
                peer.exact(hal, &scene, 0)?;
                let mut idle = Duration::ZERO;
                for _ in 0..3 {
                    let start = Instant::now();
                    self.redraw()?;
                    idle = idle.max(start.elapsed());
                }
                let initial = info(peer.sid)?;
                let id = crate::s6c_id(23);
                let mut w = CmdWriter::new(peer.sid);
                let row = 16 * 1024;
                let count = initial.host_soft / row + 1;
                w.buffer_create(id, buffer_kind::VERTEX, row, Attr::default());
                for i in 0..count { w.buffer_update_owned(id, 0, vec![i as u8; row as usize]); }
                hal.submit(&w.buf());
                let peak = info(peer.sid)?.host_bytes;
                if peak <= initial.host_soft { return Err(format!("producer queued only {peak}, budget {}", initial.host_soft)); }
                let peer_sid = peer.sid;
                let elapsed = std::thread::scope(|scope| -> Result<_, String> {
                    // Only the producer thread owns its backpressured submission.
                    scope.spawn(move || hal.submit(&CmdWriter::new(peer_sid).buf()));
                    let start = Instant::now();
                    self.redraw()?;
                    Ok(start.elapsed())
                })?;
                let start = Instant::now();
                while info(peer.sid)?.host_bytes != 0 {
                    if start.elapsed() >= Duration::from_secs(30) { return Err("queued uploads did not drain".into()); }
                    hal.pump(1_000_000, &mut peer.store.buf());
                }
                let after = info(peer.sid)?;
                let guest = info(self.sid)?;
                if after.buffer_uploads != initial.buffer_uploads + count || after.slowed_batches <= initial.slowed_batches
                    || guest.slowed_batches != guest_before.slowed_batches || guest.frames_shown <= guest_before.frames_shown {
                    return Err(format!("producer {initial:?} -> {after:?}; guest {guest_before:?} -> {guest:?}"));
                }
                let beat = Duration::from_secs_f64(self.cx.display_frame_interval());
                if elapsed > idle + beat {
                    return Err(format!("guest frame {} us while flooding, slowest idle {} us, one display interval {} us", elapsed.as_micros(), idle.as_micros(), beat.as_micros()));
                }
                peer.window_flood(hal)?;
                Ok(format!("{count} uploads delivered, guest {} us under load, {} us idle, superseded frames answered undrawn", elapsed.as_micros(), idle.as_micros()))
            }
        })();
        hal.close(peer.sid);
        result
    }

    fn latched(&mut self) -> Result<(u64, u64), String> {
        let start = Instant::now();
        let before_select = self.app.borrow().frames_before_select;
        loop {
            let shown = self.presented()?;
            if let Some((live, submitted, sent, done)) = nv_bridge::window_flip_progress()? {
                if live && submitted != 0 && shown.saturating_sub(before_select) == submitted && done == sent { return Ok((shown, done)); }
                if start.elapsed() >= Duration::from_secs(30) {
                    return Err(format!("display live {live}, frames {shown} (before select {before_select}), flips submitted {submitted}, sent {sent}, done {done}"));
                }
            } else if start.elapsed() >= Duration::from_secs(30) {
                return Err("display bridge did not become available".into());
            }
            self.turn()?;
        }
    }

    fn flip_burst(&mut self) -> Result<String, String> {
        let (shown, done) = self.latched()?;
        // Schedule successive UI draws without waiting for any intervening render or display fence.
        let start = self.cx.frame_submission_serial();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut in_flight = 0;
        while self.cx.frame_submission_serial() < start + 4 {
            self.cx.redraw_all();
            self.turn()?;
            in_flight = in_flight.max(self.cx.frame_submission_serial().saturating_sub(self.cx.frame_completion_serial()));
            if Instant::now() >= deadline { return Err("window burst did not submit four frames".into()); }
        }
        let submitted = self.cx.frame_submission_serial();
        while self.cx.frame_completion_serial() < submitted {
            self.turn()?;
            if Instant::now() >= deadline { return Err("burst did not finish its last frame".into()); }
        }
        let (end_frames, end_flips) = self.latched()?;
        let frames = end_frames - shown;
        if frames < 2 || in_flight < 2 || end_flips - done != frames { return Err(format!("{frames} presented frames, {} display latches, peak {in_flight} frames in flight", end_flips - done)); }
        let hash = nv_bridge::display_gate::check_window_scan(self.window_pixels(deadline)?)?;
        Ok(format!("{frames} frames in burst, peak {in_flight} in flight, scanout Live and flip_completed advanced from {done} to {end_flips}, scanned VRAM hash {hash:016x}"))
    }

    fn degraded_redraw(&mut self) -> Result<String, String> {
        self.ready()?;
        let initial = self.redraw()?;
        self.latched()?;
        let mut previous = nv_bridge::display_gate::check_window_scan(initial)?;
        nv_bridge::display_gate::stop_window_channel()?;
        // This last accepted flip cannot latch. Both of the guest's swap buffers
        // now have display sequences, so its next render requires scratch.
        self.redraw()?;
        nv_bridge::display_gate::check_window_stalled()?;
        for text in ["display stopped", "still redrawing"] {
            self.app.borrow().ui.label(&mut self.cx, ids!(count)).set_text(&mut self.cx, text);
            let pixels = self.redraw()?;
            let layout = self.layout()?;
            self.label_ink(&pixels, &layout, text, true)?;
            let hash = nv_bridge::display_gate::check_window_scan(pixels)?;
            if hash == previous { return Err(format!("new label {text:?} left the scanned hash at {hash:016x}")); }
            previous = hash;
        }
        Ok(format!("both swap targets held, two scratch redraws reached VRAM scanout, final hash {previous:016x}"))
    }

    fn grow_atlas(&mut self) -> Result<String, String> {
        use makepad_draw::text::font_face::{FontData, FontFace};
        use makepad_hal::font::{request_kind, FontSource};
        let bytes = self.cx.get_dependency("makepad_widgets/resources/NotoColorEmoji.ttf")?;
        let face = FontFace::from_data_and_index(FontData::from_vec(bytes.to_vec()), 0).ok_or("invalid emoji font")?;
        let glyphs = face.with_ttf_parser_face(|face| {
            (0x1f300..0x1fb00).filter_map(char::from_u32).filter_map(|ch| face.glyph_index(ch))
                .map(|glyph| u32::from(glyph.0)).collect::<std::collections::BTreeSet<_>>()
        });
        // Use the Cx session's own font wire, as a scrolling emoji gallery does.
        let font = u32::MAX - 1;
        self.cx.hal_font_open(font, 0, &[], FontSource::Bytes(&bytes));
        let hal = Hal::global();
        let initial = hal.font_stats();
        let mut glyphs = glyphs.into_iter();
        while hal.font_stats().growths == initial.growths {
            let batch: Vec<_> = glyphs.by_ref().take(32).map(|id| (id, 96.0)).collect();
            if batch.is_empty() { return Err(format!("emoji glyphs exhausted: {:?}", hal.font_stats())); }
            let expected = hal.font_session_stats(self.sid).delivered + batch.len() as u64;
            self.cx.hal_glyph_request_background(font, request_kind::AUTO, &batch);
            let start = Instant::now();
            while hal.font_session_stats(self.sid).delivered < expected {
                self.turn()?;
                if start.elapsed() >= Duration::from_secs(30) {
                    return Err(format!("atlas requests stalled: {:?}", hal.font_stats()));
                }
            }
        }
        let grown = hal.font_stats();
        if grown.raster_bytes != 2 * initial.raster_bytes || grown.no_room != initial.no_room {
            return Err(format!("atlas growth: {initial:?} -> {grown:?}"));
        }
        let frame = self.redraw()?;
        let layout = self.layout()?;
        layout.check(&frame, false)?;
        self.label_ink(&frame, &layout, "clicks: 0", true)?;
        Ok(format!("raster atlas {} to {} bytes", initial.raster_bytes, grown.raster_bytes))
    }

}

struct Layout {
    button: Rect,
    label: Rect,
    clear: [f32; 4],
    face: [f32; 4],
    hover: [f32; 4],
    linear: bool,
}

impl Layout {
    fn check(&self, image: &makepad_hal::Pixels, hover: bool) -> Result<String, String> {
        let button = self.button;
        let label = self.label;
        if button.size.x != 120.0 || button.size.y != 40.0 || label.size.x <= 0.0 || label.size.y <= 0.0
            || button.pos.y + button.size.y > label.pos.y {
            return Err(format!("invalid layout: button {button:?}, label {label:?}"));
        }
        let color = if hover { self.hover } else { self.face };
        if !color.iter().all(|v| v.is_finite()) { return Err("missing stock face uniform".into()); }
        let mut blended = self.clear;
        for i in 0..3 {
            let value = if self.linear { color[i].powf(2.2) } else { color[i] };
            blended[i] = value * color[3] + self.clear[i] * (1.0 - color[3]);
        }
        blended[3] = color[3] + self.clear[3] * (1.0 - color[3]);
        let rgba8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let foreground = blended.map(rgba8);
        let clear = self.clear.map(rgba8);
        if foreground == clear { return Err(format!("indistinguishable button and ground: {clear:?}")); }
        let mut face_count = 0;
        for (index, pixel) in image.rgba.chunks_exact(4).enumerate() {
            let x = (index % image.w as usize) as f64 + 0.5;
            let y = (index / image.w as usize) as f64 + 0.5;
            let point = dvec2(x, y);
            let expected = if x >= button.pos.x + 8.0 && x < button.pos.x + 12.0
                && y >= button.pos.y + 8.0 && y < button.pos.y + button.size.y - 8.0 {
                face_count += 1;
                foreground
            } else if !button.contains(point) && !label.contains(point) {
                clear
            } else { continue };
            if pixel.iter().zip(expected).any(|(&actual, want)| actual.abs_diff(want) > 1) {
                return Err(format!("({x},{y}) shows {pixel:?}, expected {expected:?}; button {button:?}, label {label:?}, face {foreground:?}, clear {clear:?}, linear {}", self.linear));
            }
        }
        if face_count == 0 { return Err("button has no interior samples".into()); }
        Ok(format!("{face_count} button pixels {foreground:?}, outside {clear:?}, button {button:?}, label {label:?}"))
    }
}

impl Drop for CxGuest {
    fn drop(&mut self) {
        self.cx.hal_close_session();
        Hal::global().close(self.sid);
    }
}

fn check_refusals() -> Result<String, String> {
    let hal = Hal::global();
    let mut scene = crate::s6c_scene("ui")?;
    let mut app = crate::S6cApp::open(hal, &scene, "bounds", 0x6e02, None)?;
    let result = (|| {
        app.exact(hal, &scene, 0)?;
        let counters = || hal.with_world(|world| world.session(app.sid).map(|s| (s.stats.bad_args, s.stats.skipped_draws)));
        let (bad, skipped) = counters().ok_or("lost bounds session")?;
        let draws = &mut scene.frames[0].draws;
        let original = draws.len();
        let base = draws.iter().find(|d| d.inst[0] != crate::S6C_NO_BUFFER && d.ib != crate::S6C_NO_BUFFER)
            .ok_or("reference scene has no indexed, instanced draw")?.clone();
        let mut too_many = base.clone();
        too_many.ranges.clear();
        too_many.inst[2] = u32::MAX;
        let mut bad_range = base.clone();
        bad_range.ranges = vec![[u32::MAX, 1]];
        let mut bad_index = base;
        bad_index.index = [u32::MAX, 1];
        draws.extend([too_many, bad_range, bad_index]);
        app.exact(hal, &scene, 0)?;
        let after = hal.with_world(|world| world.session(app.sid).map(|s| (s.stats.bad_args, s.stats.skipped_draws)));
        if after != Some((bad + 3, skipped + 3)) {
            return Err(format!("invalid draws: bad/skipped changed from ({bad},{skipped}) to {after:?}"));
        }
        scene.frames[0].draws.truncate(original);
        app.refuse_containers(hal, &scene).map(|detail| format!("three out-of-bounds draws skipped; {detail}"))
    })();
    hal.close(app.sid);
    result
}

pub fn run(pal: &'static KernelPalTable) -> bool {
    use std::panic::AssertUnwindSafe;
    let degraded = std::fs::read_to_string("/s6e/verify").is_ok_and(|s| s.trim() == "degraded");
    let result = (|| -> Result<bool, String> {
        let initial = nv_bridge::s6c_boot(pal)?;
        Direct3dChannel::register_global();
        if degraded {
            return Ok(crate::step("s6e_window_degraded_ok", AssertUnwindSafe(|| {
                if nv_bridge::open_screen()?.is_some() { return Err("display presenter fell back to firmware".into()); }
                let mut guest = CxGuest::open(0x6e04)?;
                let detail = guest.degraded_redraw()?;
                nv_bridge::close_screen()?;
                drop(guest);
                crate::s6c_jobs_settled()?;
                Hal::global().before_exit();
                let live = nv_bridge::s6c_live()?;
                let mut expected = initial;
                expected[0] += 2;
                expected[4] += 2;
                if live != expected { return Err(format!("permanent stop: resources {live:?}, expected {expected:?}")); }
                Ok(format!("{detail}, only the two possible scanout allocations quarantined"))
            })));
        }
        if !crate::step("s6e_hostile_draws_refused_ok", check_refusals) { return Ok(false); }
        if nv_bridge::open_screen()?.is_some() { return Err("display presenter fell back to firmware".into()); }
        let mut guest = CxGuest::open(0x6e01)?;
        let ready = crate::step("s6e_shaders_compiled_in_image_ok", AssertUnwindSafe(|| guest.ready()));
        if !ready { return Ok(false); }
        let mut baseline = None;
        let first = crate::step("s6e_first_frame_pixels_ok", AssertUnwindSafe(|| {
            let image = guest.redraw()?;
            let layout = guest.layout()?;
            let detail = layout.check(&image, false)?;
            baseline = Some((image, layout));
            Ok(detail)
        }));
        if !first { return Ok(false); }
        let (image, layout) = baseline.ok_or("no first frame")?;
        let mut raster = None;
        let glyphs = crate::step("s6e_glyphs_rasterised_ok", AssertUnwindSafe(|| {
            use makepad_draw::text::fonts::{set_glyph_rendering, GlyphRendering};
            let slug = guest.label_ink(&image, &layout, "clicks: 0", true)?;
            set_glyph_rendering(&mut guest.cx, GlyphRendering::Atlas);
            let raster_frame = guest.redraw()?;
            let atlas = guest.label_ink(&raster_frame, &layout, "clicks: 0", false)?;
            raster = Some(raster_frame);
            Ok(format!("Slug: {slug}; raster: {atlas}"))
        }));
        if !glyphs { return Ok(false); }
        let stable = crate::step("s6e_frame_deterministic_ok", AssertUnwindSafe(|| {
            use makepad_draw::text::fonts::{set_glyph_rendering, GlyphRendering};
            let raster = raster.ok_or("no raster frame")?;
            if guest.redraw()?.rgba != raster.rgba { return Err("two raster frames differ".into()); }
            let detail = guest.change_atlas_texel(&raster)?;
            set_glyph_rendering(&mut guest.cx, GlyphRendering::Slug);
            if guest.redraw()?.rgba != image.rgba { return Err("two Slug frames differ".into()); }
            Ok(detail)
        }));
        let mut passed = stable;
        if !stable {
            makepad_draw::text::fonts::set_glyph_rendering(&mut guest.cx, makepad_draw::text::fonts::GlyphRendering::Slug);
            if guest.redraw()?.rgba != image.rgba { return Ok(false); }
        }
        passed &= crate::step("s6e_hover_redraw_ok", AssertUnwindSafe(|| guest.hover(&layout, &image)));
        passed &= crate::step("s6e_click_state_transition_ok", AssertUnwindSafe(|| guest.click(&layout, &image)));
        passed &= crate::step("s6e_text_heavy_frame_one_ring_ok", AssertUnwindSafe(|| guest.heavy_frame()));
        passed &= crate::step("s6e_no_wait_under_locks_ok", AssertUnwindSafe(|| guest.other_session(true)));
        passed &= crate::step("s6e_scanout_flip_ok", AssertUnwindSafe(|| guest.flip_burst()));
        passed &= crate::step("s6e_backpressure_ok", AssertUnwindSafe(|| guest.other_session(false)));
        passed &= crate::step("s6e_teardown_zero_leak_ok", AssertUnwindSafe(|| {
            guest.latched()?;
            nv_bridge::close_screen()?;
            drop(guest);
            crate::s6c_jobs_settled()?;
            let warm = nv_bridge::s6c_live()?;
            let mut growth = String::new();
            for cycle in 2..=3 {
                if nv_bridge::open_screen()?.is_some() { return Err(format!("no direct screen on cycle {cycle}")); }
                let screen_warm = nv_bridge::s6c_live()?;
                let mut next = CxGuest::open(0x6e00 + cycle)?;
                next.ready()?;
                let image = next.redraw()?;
                next.layout()?.check(&image, false)?;
                if cycle == 3 { growth = next.grow_atlas()?; }
                next.latched()?;
                if cycle == 3 { nv_bridge::close_screen()?; }
                drop(next);
                crate::s6c_jobs_settled()?;
                if cycle == 2 {
                    nv_bridge::display_gate::check_compositor_handback(pal)?;
                    let live = nv_bridge::s6c_live()?;
                    if live != screen_warm || live[4] != 0 {
                        return Err(format!("after hand-back: {live:?}, expected {screen_warm:?}"));
                    }
                    nv_bridge::close_screen()?;
                }
                let closed = nv_bridge::s6c_live()?;
                if closed != warm { return Err(format!("cycle {cycle}: closed {closed:?}, persistent HOST baseline {warm:?}")); }
            }
            Hal::global().before_exit();
            let live = nv_bridge::s6c_live()?;
            if live != initial || live[4] != 0 { return Err(format!("after HOST release {live:?}, initial {initial:?}")); }
            Ok(format!("three cycles, {growth}, post-close {warm:?}, after HOST release {live:?}"))
        }));
        Ok(passed)
    })();
    let closed = nv_bridge::close_screen();
    Hal::global().before_exit();
    let shutdown = nv_bridge::s6c_shutdown();
    match result.and_then(|passed| { closed?; shutdown?; Ok(passed) }) {
        Ok(true) => {
            let stats = crate::hal_nv::stats();
            if stats.waits_under_lock != 0 || stats.waits_under_bridge != 0 {
                println!("[FAIL] final fence wait accounting: {stats:?}");
                return false;
            }
            if degraded {
                println!("MAKEPADOS_SLICE6E_DEGRADED_PASS waits_under_hal_lock={} waits_under_bridge={}", stats.waits_under_lock, stats.waits_under_bridge);
                return true;
            }
            println!("MAKEPADOS_SLICE6E_PASS: cx=in_image shaders=3_compiled_in_image widgets=real frame=pixels_ok glyphs=ink_ok hover=ok click=ok instancing=o1 waits_under_hal_lock={} waits_under_bridge={} scanout=flip leak=0", stats.waits_under_lock, stats.waits_under_bridge);
            true
        }
        Ok(false) => false,
        Err(reason) => { println!("[FAIL] cx_guest: {reason}"); false }
    }
}
