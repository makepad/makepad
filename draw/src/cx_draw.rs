use {
    crate::{
        makepad_math::{dvec2, Vec2d},
        makepad_platform::{
            Area, Cx, CxDrawPassParent, CxDrawPassRect, DrawEvent, DrawListId, DrawPass,
            DrawPassId, WindowId,
        },
        nav::CxNavTreeRc,
        text::{fonts::Fonts, layouter, loader::FontFamilyDefinition},
    },
    rustybuzz::UnicodeBuffer,
    std::{cell::RefCell, ops::Deref, ops::DerefMut, rc::Rc},
};

pub struct PassStackItem {
    pub pass_id: DrawPassId,
    dpi_factor: f64,
    draw_list_stack_len: usize,
    //turtles_len: usize
}

pub struct CxDraw<'a> {
    pub cx: &'a mut Cx,
    pub draw_event: &'a DrawEvent,
    pub(crate) pass_stack: Vec<PassStackItem>,
    pub draw_list_stack: Vec<DrawListId>,
    pub fonts: Rc<RefCell<Fonts>>,
    pub nav_tree_rc: CxNavTreeRc,
    pub rustybuzz_buffer: Option<UnicodeBuffer>,
}

#[derive(Default)]
struct CxDrawScratch {
    pass_stack: Vec<PassStackItem>,
    draw_list_stack: Vec<DrawListId>,
    rustybuzz_buffer: Option<UnicodeBuffer>,
}

// Each nested context checks out its own storage. Capacity survives the
// frame, including the pool inventory once its nesting high-water is known.
#[derive(Default)]
struct CxDrawScratchPool(Vec<CxDrawScratch>);

impl<'a> Deref for CxDraw<'a> {
    type Target = Cx;
    fn deref(&self) -> &Self::Target {
        self.cx
    }
}
impl<'a> DerefMut for CxDraw<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.cx
    }
}

impl<'a> Drop for CxDraw<'a> {
    fn drop(&mut self) {
        self.cx.is_in_draw_walk = false;
        if !self.fonts.borrow_mut().prepare_textures(self.cx) {
            self.cx.redraw_all();
        }
        // A glyph miss may ask for the installed-font index, built in the background.
        if self.fonts.borrow_mut().take_system_index_request() {
            crate::text::system_faces::start_prewarm(self.cx);
        }
        self.pass_stack.clear();
        self.draw_list_stack.clear();
        self.cx.global::<CxDrawScratchPool>().0.push(CxDrawScratch {
            pass_stack: std::mem::take(&mut self.pass_stack),
            draw_list_stack: std::mem::take(&mut self.draw_list_stack),
            rustybuzz_buffer: self.rustybuzz_buffer.take(),
        });
    }
}

impl<'a> CxDraw<'a> {
    pub fn new(cx: &'a mut Cx, draw_event: &'a DrawEvent) -> Self {
        cx.is_in_draw_walk = true;
        Self::lazy_construct_fonts(cx);
        Self::lazy_construct_nav_tree(cx);
        cx.begin_draw_context();
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        fonts.borrow_mut().prepare_atlases_if_needed(cx, draw_event);
        let nav_tree_rc = cx.get_global::<CxNavTreeRc>().clone();
        let mut scratch = cx.global::<CxDrawScratchPool>().0.pop().unwrap_or_default();
        scratch.pass_stack.reserve(16);
        scratch.draw_list_stack.reserve(64);
        let rustybuzz_buffer = scratch.rustybuzz_buffer.take().or_else(|| Some(UnicodeBuffer::new()));
        Self {
            fonts,
            cx,
            draw_event,
            pass_stack: scratch.pass_stack,
            draw_list_stack: scratch.draw_list_stack,
            nav_tree_rc,
            rustybuzz_buffer,
        }
    }
}

impl<'a> CxDraw<'a> {
    /// Returns the time from the current draw event
    pub fn time(&self) -> f64 {
        self.draw_event.time
    }

    pub fn lazy_construct_fonts(cx: &mut Cx) -> bool {
        if cx.has_global::<Rc<RefCell<Fonts>>>() {
            return false;
        }
        let mut fonts = Fonts::new(cx, layouter::Settings::default());
        fonts.set_system_fonts_first(cx.font_set().prefers_system_fonts());
        crate::text::scan::start(cx, &mut fonts);
        fonts.define_font_family(
            0.into(),
            FontFamilyDefinition {
                font_ids: vec![],
                expected_member_count: 0,
                diagnostics: Default::default(),
            },
        );
        cx.set_global(Rc::new(RefCell::new(fonts)));
        // A `System` font set asks the OS before any bundled face: its font
        // index is built from now on, in the background, so the first miss
        // finds it ready. (Other sets start it on a miss that wants it.)
        if cx.font_set().prefers_system_fonts() {
            crate::text::system_faces::start_prewarm(cx);
        }
        // a finished glyph upgrade (MSDF worker) raises the UI signal: redraw so the next draw
        // applies it, instead of keeping the stand-in glyphs until unrelated input
        cx.signal_hooks.push(|cx| {
            // ... and a finished system font lookup (or the index build its text waited for)
            // completes its families
            // (fonts borrowed elsewhere count as waited for: the index's news is not lost)
            let state = cx
                .get_global_ref::<Rc<RefCell<Fonts>>>()
                .map(|fonts| fonts.try_borrow().map(|fonts| (fonts.msdf_results_waiting(), fonts.system_index_waited())));
            let (msdf, index_waited) = match state {
                Some(Ok(state)) => state,
                Some(Err(_)) => (false, true),
                None => (false, false),
            };
            let waiting = msdf | crate::text::system_faces::has_news(cx, index_waited);
            if waiting {
                cx.redraw_all();
            }
        });
        #[cfg(target_arch = "wasm32")]
        cx.event_hooks.push(Fonts::handle_event);
        #[cfg(target_arch = "wasm32")]
        cx.register_async_load_probe("glyph", |cx| {
            cx.get_global_ref::<Rc<RefCell<Fonts>>>()
                .and_then(|fonts| fonts.try_borrow().ok().map(|fonts| fonts.pending_glyph_rasters()))
                .unwrap_or(0)
        });
        // natively the HAL's "glyph" probe counts the requests it sent; this draw's own requests
        // reach it only at the draw's end, so it asks for those here
        #[cfg(not(target_arch = "wasm32"))]
        cx.hal_count_queued_glyph_requests(|cx| {
            cx.get_global_ref::<Rc<RefCell<Fonts>>>()
                .and_then(|fonts| fonts.try_borrow().ok().map(|fonts| fonts.queued_glyph_requests()))
                .unwrap_or(0)
        });
        true
    }

    pub fn get_current_window_id(&self) -> Option<WindowId> {
        self.cx
            .get_pass_window_id(self.pass_stack.last().unwrap().pass_id)
    }

    pub fn current_dpi_factor(&self) -> f64 {
        self.pass_stack.last().unwrap().dpi_factor
    }

    /// Re-target the current pass to rasterise at `dpi_factor`: the pass's
    /// own density and the recording stack's dpi both change (an XR panel
    /// drawing 2D children at its own density). Distinct from
    /// `set_current_pass_display_dpi_factor`, which leaves the raster density
    /// alone and only changes what screen-space decisions read.
    pub fn set_current_pass_dpi_factor(&mut self, dpi_factor: f64) {
        if let Some(pass_id) = self.pass_stack.last().map(|stack_item| stack_item.pass_id) {
            if let Some(stack_item) = self.pass_stack.last_mut() {
                stack_item.dpi_factor = dpi_factor;
            }
            let uniforms_gen = self.cx.next_uniform_gen();
            let cxpass = &mut self.passes[pass_id];
            cxpass.dpi_factor = Some(dpi_factor);
            cxpass.set_dpi_factor(dpi_factor, uniforms_gen);
        }
    }

    /// The current pass is rasterised at its own density but displayed at
    /// `display`: `current_dpi_factor()` and the pass uniform
    /// `display_dpi_factor` read the display density from here to the end
    /// of the pass, the raster keeps the pass density. Every screen-space
    /// decision (LOD, fades, minimum widths) taken while recording into
    /// such a pass then matches the pass it is composited into.
    pub fn set_current_pass_display_dpi_factor(&mut self, display: f64) {
        if let Some(stack_item) = self.pass_stack.last_mut() {
            stack_item.dpi_factor = display;
            let pass_id = stack_item.pass_id;
            let uniforms_gen = self.cx.next_uniform_gen();
            self.passes[pass_id].set_display_dpi_factor(Some(display), uniforms_gen);
        }
    }

    pub fn inside_pass(&self) -> bool {
        !self.pass_stack.is_empty()
    }

    /// Declare `pass` a dependency of the pass being drawn, on behalf of the
    /// draw list being recorded: call it on every draw that consumes the
    /// pass's texture, whether or not the pass is begun again. A list that is
    /// recorded again without it orphans the pass, which then stops painting
    /// (`Cx::pass_attachment_is_stale`).
    pub fn make_child_pass(&mut self, pass: &DrawPass) {
        self.make_child_pass_id(pass.draw_pass_id());
    }

    /// Attach a pass by id, with the same per-draw ownership as [`Self::make_child_pass`].
    pub fn make_child_pass_id(&mut self, id: DrawPassId) {
        let parent = self.pass_stack.last().unwrap().pass_id;
        let attached_by = self.draw_list_stack.last().cloned();
        self.cx.attach_child_pass(id, parent, attached_by);
    }

    /// Declare that the pass being drawn samples `pass`'s output, on behalf
    /// of the draw list being recorded. Call it on every draw that samples
    /// the output so the read stays current when the list is recorded again.
    pub fn read_pass(&mut self, pass: &DrawPass) {
        self.read_pass_id(pass.draw_pass_id());
    }

    /// Declare a read by pass id, with the same per-draw ownership as [`Self::read_pass`].
    pub fn read_pass_id(&mut self, id: DrawPassId) {
        let reader = self.pass_stack.last().unwrap().pass_id;
        let declared_by = self.draw_list_stack.last().copied();
        self.cx.add_pass_reader(id, reader, declared_by);
    }

    pub fn begin_pass(&mut self, pass: &DrawPass, dpi_override: Option<f64>) {
        let cxpass = &mut self.passes[pass.draw_pass_id()];
        cxpass.main_draw_list_id = None;
        let dpi_factor = if let Some(dpi_override) = dpi_override {
            dpi_override
        } else {
            match cxpass.parent {
                CxDrawPassParent::Window(window_id) => {
                    self.passes[pass.draw_pass_id()].pass_rect = Some(CxDrawPassRect::Size(
                        self.windows[window_id].get_inner_size(),
                    ));
                    self.get_delegated_dpi_factor(pass.draw_pass_id())
                }
                CxDrawPassParent::DrawPass(pass_id) => {
                    self.passes[pass.draw_pass_id()].pass_rect =
                        self.passes[pass_id].pass_rect.clone();
                    self.get_delegated_dpi_factor(pass_id)
                }
                _ => 1.0,
            }
        };
        self.passes[pass.draw_pass_id()].dpi_factor = Some(dpi_factor);
        if self.passes[pass.draw_pass_id()].display_dpi_factor.is_some() {
            let uniforms_gen = self.cx.next_uniform_gen();
            self.passes[pass.draw_pass_id()].set_display_dpi_factor(None, uniforms_gen);
        }

        self.pass_stack.push(PassStackItem {
            dpi_factor,
            draw_list_stack_len: self.draw_list_stack.len(),
            //turtles_len: self.turtles.len(),
            pass_id: pass.draw_pass_id(),
        });
    }

    pub fn end_pass(&mut self, pass: &DrawPass) {
        let stack_item = self.pass_stack.pop().unwrap();
        if stack_item.pass_id != pass.draw_pass_id() {
            panic!();
        }

        if self.draw_list_stack.len() != stack_item.draw_list_stack_len {
            panic!("Draw list stack disaligned, forgot an end_view(cx)");
        }
        //if self.turtles.len() != stack_item.turtles_len {
        //    panic!("Turtle stack disaligned, forgot an end_turtle()");
        //}
    }

    pub fn set_pass_area(&mut self, pass: &DrawPass, area: Area) {
        self.passes[pass.draw_pass_id()].pass_rect = Some(CxDrawPassRect::Area(area));
    }

    pub fn set_pass_area_with_origin(&mut self, pass: &DrawPass, area: Area, origin: Vec2d) {
        self.passes[pass.draw_pass_id()].pass_rect = Some(CxDrawPassRect::AreaOrigin(area, origin));
    }

    pub fn set_pass_shift_scale(&mut self, pass: &DrawPass, shift: Vec2d, scale: Vec2d) {
        self.passes[pass.draw_pass_id()].view_shift = shift;
        self.passes[pass.draw_pass_id()].view_scale = scale;
    }

    /*
    pub fn set_pass_scaled_area(&mut self, pass: &Pass, area: Area, scale:f64) {
        self.passes[pass.pass_id()].pass_rect = Some(CxPassRect::ScaledArea(area, scale));
    }   */

    /// The pass being drawn (the parent of any pass a draw declares with
    /// [`CxDraw::make_child_pass`]).
    pub fn current_pass_id(&self) -> DrawPassId {
        self.pass_stack.last().unwrap().pass_id
    }

    /// Asks [`Cx::draw_shader_ready_in`] between beginning and ending the current pass.
    pub fn draw_shader_ready_here(&self, shader: crate::makepad_platform::DrawShaderId) -> bool {
        self.cx.draw_shader_ready_in(shader, self.current_pass_id())
    }

    pub fn current_pass_size(&self) -> Vec2d {
        self.cx
            .get_pass_rect(
                self.pass_stack.last().unwrap().pass_id,
                self.current_dpi_factor(),
            )
            .map(|v| v.size)
            .unwrap_or(dvec2(0.0, 0.0))
    }

    /// Returns the owning window's inner size in layout points. Texture and
    /// cache passes deliberately walk through their parent-pass chain instead
    /// of exposing their render-target size as viewport units. A pass tree
    /// without a window uses its root pass rectangle.
    pub fn owning_window_or_root_pass_size(&self) -> Vec2d {
        let Some(stack_item) = self.pass_stack.last() else {
            return dvec2(f64::NAN, f64::NAN);
        };
        let mut pass_id = stack_item.pass_id;
        for _ in 0..25 {
            match self.passes[pass_id].parent {
                CxDrawPassParent::Window(window_id) => {
                    return self.windows[window_id].get_inner_size();
                }
                CxDrawPassParent::DrawPass(parent) => pass_id = parent,
                _ => {
                    return self
                        .get_pass_rect(pass_id, self.current_dpi_factor())
                        .map(|rect| rect.size)
                        .unwrap_or(dvec2(f64::NAN, f64::NAN));
                }
            }
        }
        dvec2(f64::NAN, f64::NAN)
    }

    /// The density of the window the current pass draws for (`owning_window_or_root_pass_size`'s
    /// window): what content laid out in that window's points rasterises at, whatever pass it is
    /// nested in. A pixel-addressed target (a `RenderTarget`, dpi 1) in between does not change
    /// it: a window's content drawn into a pass under one is still drawn at the window's dpi.
    /// Without a window, the current pass's dpi.
    pub fn owning_window_dpi_factor(&self) -> f64 {
        let Some(stack_item) = self.pass_stack.last() else {
            return 1.0;
        };
        let mut pass_id = stack_item.pass_id;
        for _ in 0..25 {
            match self.passes[pass_id].parent {
                CxDrawPassParent::Window(window_id) => {
                    let dpi = self.windows[window_id].window_geom.dpi_factor;
                    return if dpi.is_finite() && dpi > 0.0 { dpi } else { self.current_dpi_factor() };
                }
                CxDrawPassParent::DrawPass(parent) => pass_id = parent,
                _ => break,
            }
        }
        self.current_dpi_factor()
    }

    /// The paint-order depth the current pass adds per draw call: what a
    /// drawer that splits one call into several must take back off through
    /// `draw_depth` for its later calls to keep the depth of the one call.
    pub fn current_pass_zbias_step(&self) -> f32 {
        self.cx.passes[self.pass_stack.last().unwrap().pass_id].zbias_step
    }


    /*pub fn set_sweep_lock(&mut self, lock:Area){
        *self.overlay_sweep_lock.as_ref().unwrap().borrow_mut() = lock;
    }

    pub fn clear_sweep_lock(&mut self, lock:Area){
        let mut sweep_lock = self.overlay_sweep_lock.as_ref().unwrap().borrow_mut();
        if *sweep_lock == lock{
            *sweep_lock = Area::Empty
        }
    }*/
}
