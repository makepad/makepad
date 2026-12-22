#[cfg(target_arch = "wasm32")]
use crate::os::web::CxOsPass;
use crate::{
    area::Area,
    cx::Cx,
    draw_list::DrawListId,
    event::DisplayRotation,
    id_pool::*,
    makepad_math::*,
    //makepad_live_id::*,
    makepad_script::*,
    script::vm::*,
    texture::{Texture, TextureFormat},
    window::WindowId,
};
use crate::makepad_network::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::{
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

/// The UI owns the receiver; only the bounded sender crosses to completion
/// callbacks. Cloned pass descriptions remain on the UI thread.
#[derive(Clone)]
pub(crate) struct GpuTimeQuery {
    pub(crate) recorder: GpuTimeRecorder,
    receiver: Rc<Receiver<(u64, f64)>>,
    breakdown: Rc<Receiver<(u64, String)>>,
}
#[derive(Clone)]
pub(crate) struct GpuTimeRecorder {
    sender: SyncSender<(u64, f64)>,
    breakdown: SyncSender<(u64, String)>,
    tag: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}
impl Default for GpuTimeQuery {
    fn default() -> Self {
        let (sender, receiver) = sync_channel(1024);
        let (breakdown_sender, breakdown) = sync_channel(8);
        Self {
            recorder: GpuTimeRecorder {
                sender,
                breakdown: breakdown_sender,
                tag: Arc::new(AtomicU64::new(0)),
                dropped: Arc::new(AtomicU64::new(0)),
            },
            receiver: Rc::new(receiver),
            breakdown: Rc::new(breakdown),
        }
    }
}
// The HAL's `FrameDone` feeds the recording half (`PendingGpuTimes`); the web
// backend takes no pass timing yet.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl GpuTimeRecorder {
    /// A sample the backend could not take (no free query, an unreliable
    /// clock) counts like one the full queue refused.
    pub(crate) fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
    // no backend reports a per-pass breakdown under the HAL yet
    #[allow(dead_code)]
    pub(crate) fn record_breakdown(&self, tag: u64, line: String) {
        if self.breakdown.try_send((tag, line)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub(crate) fn record_seconds_tagged(&self, tag: u64, seconds: f64) {
        let ms = seconds * 1000.0;
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if matches!(self.sender.try_send((tag, ms)), Err(TrySendError::Full(_))) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub(crate) fn current_tag(&self) -> u64 {
        self.tag.load(Ordering::Relaxed)
    }
}
/// Packets still on the GPU that paint a pass with GPU timing on
/// (`set_gpu_timing_enabled`): each pass is a packet of its own, so the GPU time
/// its `FrameDone` carries (the backend's timestamps around the packet) is the
/// pass's, and it goes to the pass's samples under the tag the pass had when it
/// was built.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) struct PendingGpuTimes(std::collections::VecDeque<(u64, GpuTimeRecorder, u64)>);
#[cfg(not(target_arch = "wasm32"))]
impl PendingGpuTimes {
    /// Packets kept waiting at most; an older one is forgotten and counts as a
    /// dropped sample (a frame the HAL never answers).
    const PENDING: usize = 256;
    /// Packet `serial` paints `pass`.
    pub(crate) fn painted(&mut self, serial: u64, pass: &CxDrawPass) {
        let Some(query) = pass.gpu_time_query.as_ref() else { return };
        if self.0.len() >= Self::PENDING {
            if let Some((_, recorder, _)) = self.0.pop_front() {
                recorder.record_dropped();
            }
        }
        self.0.push_back((serial, query.recorder.clone(), query.recorder.current_tag()));
    }
    /// Packet `serial` is done on the GPU after `gpu_ns` (0: not measured).
    pub(crate) fn done(&mut self, serial: u64, gpu_ns: u64) {
        let Some(i) = self.0.iter().position(|(s, ..)| *s == serial) else { return };
        let (_, recorder, tag) = self.0.remove(i).unwrap();
        if gpu_ns > 0 {
            recorder.record_seconds_tagged(tag, gpu_ns as f64 * 1e-9);
        } else {
            recorder.record_dropped();
        }
    }
}

impl GpuTimeQuery {
    fn set_tag(&self, tag: u64) {
        self.recorder.tag.store(tag, Ordering::Relaxed);
    }
    fn take_tagged_samples(&self) -> Vec<(u64, f64)> {
        self.receiver.try_iter().collect()
    }
}

#[derive(Debug)]
pub struct DrawPass(PoolId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DrawPassId(pub(crate) usize);

impl DrawPassId {
    /// Read the same paint receipt as a pass handle when walking a recorded pass chain.
    pub fn holds_whole_paint_since(self, cx: &Cx, repaint: u64, asked: u64) -> bool {
        let p = &cx.passes[self];
        !p.incomplete
            && p.painted_serial >= repaint
            && p.painted_frame != 0
            && p.painted_frame <= asked
            && cx.textures.1.serials.completed.load(std::sync::atomic::Ordering::Acquire) >= p.painted_frame
            && !cx.frames_partial(p.painted_frame, p.painted_frame)
    }

    /// [`DrawPass::painted_whole_once_since`] for a pass handle: whether some whole paint of a
    /// recording made at or after `repaint` completed on the GPU, even if the pass painted again
    /// since. A pass that paints every frame keeps its latest paint in flight, so a confirmation
    /// asked of the latest paint ([`Self::holds_whole_paint_since`]) can wait forever.
    pub fn painted_whole_once_since(self, cx: &Cx, repaint: u64) -> bool {
        let completed = cx.textures.1.serials.completed.load(std::sync::atomic::Ordering::Acquire);
        !cx.draw_shaders_pending()
            && cx.passes[self].whole_paints.iter().any(|&(serial, frame)| {
                serial >= repaint && frame != 0 && frame <= completed && !cx.frames_partial(frame, frame)
            })
    }
}

#[cfg(not(target_arch = "wasm32"))]
type LayoutKey = makepad_hal::cmds::PipelineLayout;
#[cfg(target_arch = "wasm32")]
type LayoutKey = ();

/// The colour formats, depth format, sample count and view count a pass's pipelines
/// are keyed on. A window's layout comes only from its pass, via [`Cx::pass_layout`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PassLayout(pub(crate) LayoutKey);

impl PassLayout {
    /// The layout of a single-sample, single-view offscreen pass, in colour attachment
    /// order. Texture sizes do not affect pipeline readiness.
    pub fn offscreen(colors: &[TextureFormat], depth: Option<&TextureFormat>) -> Self {
        debug_assert!(colors.len() <= 4, "a pass has at most four colour attachments");
        #[cfg(not(target_arch = "wasm32"))]
        {
            use crate::frame_build::attachment_format;
            let mut formats = [LayoutKey::ABSENT; 4];
            for (slot, color) in formats.iter_mut().zip(colors) {
                *slot = attachment_format(color, false, None);
            }
            Self(LayoutKey {
                window: makepad_hal::Id::NONE,
                colors: formats,
                depth: depth.map_or(LayoutKey::ABSENT, |fmt| attachment_format(fmt, true, None)),
                samples: 1,
                views: 1,
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = depth;
            Self(())
        }
    }
}

#[derive(Default)]
pub struct CxDrawPassPool(pub(crate) IdPool<CxDrawPass>);
impl CxDrawPassPool {
    fn alloc(&mut self) -> DrawPass {
        DrawPass(self.0.alloc())
    }

    pub fn id_iter(&self) -> DrawPassIterator {
        DrawPassIterator {
            cur: 0,
            len: self.0.pool.len(),
        }
    }
}

pub struct DrawPassIterator {
    cur: usize,
    len: usize,
}

impl Iterator for DrawPassIterator {
    type Item = DrawPassId;
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.len {
            return None;
        }
        let cur = self.cur;
        self.cur += 1;
        Some(DrawPassId(cur))
    }
}

impl std::ops::Index<DrawPassId> for CxDrawPassPool {
    type Output = CxDrawPass;
    fn index(&self, index: DrawPassId) -> &Self::Output {
        &self.0.pool[index.0].item
    }
}

impl std::ops::IndexMut<DrawPassId> for CxDrawPassPool {
    fn index_mut(&mut self, index: DrawPassId) -> &mut Self::Output {
        &mut self.0.pool[index.0].item
    }
}

impl ScriptHook for DrawPass {}
impl ScriptNew for DrawPass {
    fn script_type_id_static() -> ScriptTypeId {
        const ID: ScriptTypeId = ScriptTypeId::of_path(concat!(module_path!(), "::DrawPass"));
        ID
    }
    fn script_new(vm: &mut ScriptVm) -> Self {
        Self::new(vm.cx_mut())
    }
}
impl ScriptApply for DrawPass {
    fn script_apply(
        &mut self,
        _vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
    }
}

impl DrawPass {
    pub fn new(cx: &mut Cx) -> Self {
        let uniforms_gen = cx.next_uniform_gen();
        let pass = cx.passes.alloc();
        // A recycled capture pass can carry a window-local transform and
        // frozen attachments. A new owner must start with a clean pass.
        cx.passes[pass.draw_pass_id()] = CxDrawPass {
            pass_uniforms_gen: uniforms_gen,
            ..Default::default()
        };
        pass
    }
}

#[derive(Script)]
pub struct ScriptDrawPass {
    #[rust(DrawPass::new(vm.cx_mut()))]
    pub handle: DrawPass,
    #[live]
    pub clear_color: Vec4f,
    #[live]
    pub dont_clear: bool,
    #[live]
    pub keep_camera_matrix: bool,
}

impl std::ops::Deref for ScriptDrawPass {
    type Target = DrawPass;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl ScriptHook for ScriptDrawPass {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        vm.host.cx_mut().passes[self.handle.draw_pass_id()].clear_color = self.clear_color;
        vm.host.cx_mut().passes[self.handle.draw_pass_id()].dont_clear = self.dont_clear;
        vm.host.cx_mut().passes[self.handle.draw_pass_id()].keep_camera_matrix =
            self.keep_camera_matrix;
    }
}

/*
impl LiveHook for DrawPass {}
impl LiveNew for DrawPass {
    fn live_design_with(_cx:&mut Cx){}
    fn new(cx: &mut Cx) -> Self {
        let pass = cx.passes.alloc();
        pass
    }

    fn live_type_info(_cx: &mut Cx) -> LiveTypeInfo {
        LiveTypeInfo {
            module_id: LiveModuleId::from_str(&module_path!()).unwrap(),
            live_type: LiveType::of::<Self>(),
            fields: Vec::new(),
            live_ignore: true,
            //kind: LiveTypeKind::Object,
            type_name: id_lut!(DrawPass)
        }
    }
}

impl LiveApply for DrawPass {

    fn apply(&mut self, cx: &mut Cx, apply: &Apply, start_index: usize, nodes: &[LiveNode]) -> usize {

        if !nodes[start_index].value.is_structy_type() {
            cx.apply_error_wrong_type_for_struct(live_error_origin!(), start_index, nodes, live_id!(View));
            return nodes.skip_node(start_index);
        }

        let mut index = start_index + 1;
        loop {
            if nodes[index].value.is_close() {
                index += 1;
                break;
            }
            match nodes[index].id {
                live_id!(clear_color) => cx.passes[self.draw_pass_id()].clear_color = LiveNew::new_apply_mut_index(cx, apply, &mut index, nodes),
                live_id!(dont_clear) => cx.passes[self.draw_pass_id()].dont_clear = LiveNew::new_apply_mut_index(cx, apply, &mut index, nodes),
                _ => {
                    cx.apply_error_no_matching_field(live_error_origin!(), index, nodes);
                    index = nodes.skip_node(index);
                }
            }
        }
        return index;
    }
}*/

impl DrawPass {
    pub fn id_equals(&self, id: usize) -> bool {
        self.0.id == id
    }

    pub fn new_with_name(cx: &mut Cx, name: &str) -> Self {
        let pass = Self::new(cx);
        pass.set_pass_name(cx, name);
        pass
    }

    pub fn draw_pass_id(&self) -> DrawPassId {
        DrawPassId(self.0.id)
    }

    pub fn set_as_xr_pass(&self, cx: &mut Cx) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.parent = CxDrawPassParent::Xr;
    }

    /// Give `draw_pass.time` the owner's clock. The recording repaints when its owner
    /// records it again, or supplies a different time while its last paint drew a shader
    /// that reads the clock. The platform neither stamps the frame clock into this pass
    /// nor requests frames for its time-driven shaders. `None` puts the pass back on the
    /// frame clock.
    pub fn set_own_time(&self, cx: &mut Cx, time: Option<f32>) {
        let pass = &mut cx.passes[self.draw_pass_id()];
        if pass.own_time != time {
            pass.own_time = time;
            // A cached picture no shader of which reads the clock is the same at any time.
            if pass.reads_time {
                pass.paint_dirty = true;
            }
        }
    }

    /// Whether this pass's colour target holds linear light (`DrawPassUniforms::linear_light`).
    /// Every shader still writes display colour (gamma 2.2); in such a pass each draw's colour
    /// is decoded to linear as it is written (the shaders' shared output epilogue), so the
    /// target blends and its MSAA resolve averages in linear light, and whatever shows the
    /// target encodes it once. Give it a float target (RGBA16F): 8 bits of linear light band in
    /// the darks. Off by default: a pass without it is drawn as ever.
    pub fn set_linear_light(&self, cx: &mut Cx, on: bool) {
        let uniforms_gen = cx.next_uniform_gen();
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.pass_uniforms.linear_light = if on { 1.0 } else { 0.0 };
        cxpass.mark_pass_uniforms_dirty(uniforms_gen);
    }

    /// Whether this pass holds linear light ([`Self::set_linear_light`]).
    pub fn linear_light(&self, cx: &Cx) -> bool {
        cx.passes[self.draw_pass_id()].holds_linear_light()
    }

    /// Paint this pass before `parent` (which samples its output), without
    /// changing what attached it ([`Cx::set_pass_parent`]).
    pub fn set_pass_parent(&self, cx: &mut Cx, parent: DrawPassId) {
        cx.set_pass_parent(self.draw_pass_id(), parent);
    }

    /// Put this pass between `producer` and what `producer` paints for:
    /// this pass takes `producer`'s parent, and `producer` now paints for
    /// this pass (which samples its output).
    pub fn insert_after(&self, cx: &mut Cx, producer: DrawPassId) {
        let parent = cx.passes[producer].parent.clone();
        cx.passes[self.draw_pass_id()].parent = parent;
        cx.set_pass_parent(producer, self.draw_pass_id());
    }

    /// Take this pass out of the paint tree (no parent, nothing attaching
    /// it) until something attaches it again; its draw list stays.
    pub fn detach(&self, cx: &mut Cx) {
        let pass = &mut cx.passes[self.draw_pass_id()];
        pass.parent = CxDrawPassParent::None;
        pass.attached_by = None;
        pass.readers.clear();
    }

    /// Stop painting this pass until it is attached and recorded again: no
    /// parent, nothing attaching it, no draw list, nothing dirty. Its
    /// attachments stay.
    pub fn withdraw(&self, cx: &mut Cx) {
        let pass = &mut cx.passes[self.draw_pass_id()];
        pass.main_draw_list_id = None;
        pass.parent = CxDrawPassParent::None;
        pass.attached_by = None;
        pass.readers.clear();
        pass.paint_dirty = false;
        // nothing is drawn from it until it records again
        pass.incomplete = false;
        pass.left_out = false;
    }

    /// Render without a depth attachment.
    pub fn clear_depth_texture(&self, cx: &mut Cx) {
        cx.passes[self.draw_pass_id()].depth_texture = None;
    }

    /// Keep the camera this pass was given ([`Self::set_camera`]) when it is
    /// begun, instead of the 2D ortho matrix of its size.
    pub fn set_keep_camera_matrix(&self, cx: &mut Cx, keep: bool) {
        cx.passes[self.draw_pass_id()].keep_camera_matrix = keep;
    }

    /// The camera every draw in this pass sees: `view` and `projection`
    /// (and the inverse view), also as the depth camera.
    pub fn set_camera(&self, cx: &mut Cx, view: Mat4f, projection: Mat4f) {
        let camera_inv = view.invert();
        let uniforms_gen = cx.next_uniform_gen();
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        let u = &mut cxpass.pass_uniforms;
        u.camera_projection = projection;
        u.camera_projection_r = projection;
        u.camera_view = view;
        u.camera_view_r = view;
        u.depth_projection = projection;
        u.depth_projection_r = projection;
        u.depth_view = view;
        u.depth_view_r = view;
        u.camera_inv = camera_inv;
        u.camera_inv_r = camera_inv;
        cxpass.mark_pass_uniforms_dirty(uniforms_gen);
    }

    /// The projection [`Self::set_camera`] gave this pass.
    pub fn camera_projection(&self, cx: &Cx) -> Mat4f {
        cx.passes[self.draw_pass_id()].pass_uniforms.camera_projection
    }

    /// What this pass paints for (a window, another pass, nothing).
    pub fn parent(&self, cx: &Cx) -> CxDrawPassParent {
        cx.passes[self.draw_pass_id()].parent.clone()
    }

    pub fn set_pass_name(&self, cx: &mut Cx, name: &str) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.debug_name = name.to_string();
    }

    pub fn pass_name<'a>(&self, cx: &'a mut Cx) -> &'a str {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        &cxpass.debug_name
    }

    /// This pass re-encodes whenever its consumer repaints (see
    /// `CxDrawPass::live_with_parent`).
    pub fn set_live_with_parent(&self, cx: &mut Cx, on: bool) {
        cx.passes[self.draw_pass_id()].live_with_parent = on;
    }

    /// Long work no window frame waits for, such as one step of a progressive render. The
    /// pass runs after every other pass of its repaint, so the windows' frames go to the GPU,
    /// and to the display, ahead of it and the work fills the time to the next frame. A pass
    /// that samples its targets in the same repaint reads what they held before (one step
    /// older) and paints again after it, as it does for any producer still to paint. It paints
    /// in every repaint it is dirty in, whether or not its window may show a frame then: what
    /// paces it is its producer, not the window's display.
    pub fn set_background(&self, cx: &mut Cx, background: bool) {
        cx.passes[self.draw_pass_id()].background = background;
    }

    pub fn set_size(&self, cx: &mut Cx, pass_size: Vec2d) {
        let mut pass_size = pass_size;
        if pass_size.x < 1.0 {
            pass_size.x = 1.0
        };
        if pass_size.y < 1.0 {
            pass_size.y = 1.0
        };
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.pass_rect = Some(CxDrawPassRect::Size(pass_size));
    }

    pub fn size(&self, cx: &mut Cx) -> Option<Vec2d> {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        if let Some(CxDrawPassRect::Size(size)) = &cxpass.pass_rect {
            return Some(*size);
        }
        None
    }

    pub fn set_window_clear_color(&self, cx: &mut Cx, clear_color: Vec4f) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.clear_color = clear_color;
    }

    pub fn clear_color_textures(&self, cx: &mut Cx) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.color_textures.truncate(0);
    }

    pub fn add_color_texture(
        &self,
        cx: &mut Cx,
        texture: &Texture,
        clear_color: DrawPassClearColor,
    ) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.color_textures.push(CxDrawPassColorTexture {
            texture: texture.clone(),
            clear_color: clear_color,
            cube_face: None,
        })
    }

    pub fn add_color_texture_face(
        &self,
        cx: &mut Cx,
        texture: &Texture,
        cube_face: u32,
        clear_color: DrawPassClearColor,
    ) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.color_textures.push(CxDrawPassColorTexture {
            texture: texture.clone(),
            clear_color,
            cube_face: Some(cube_face),
        })
    }

    pub fn set_color_texture(
        &self,
        cx: &mut Cx,
        texture: &Texture,
        clear_color: DrawPassClearColor,
    ) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        if cxpass.color_textures.len() != 0 {
            cxpass.color_textures[0] = CxDrawPassColorTexture {
                texture: texture.clone(),
                clear_color: clear_color,
                cube_face: None,
            }
        } else {
            cxpass.color_textures.push(CxDrawPassColorTexture {
                texture: texture.clone(),
                clear_color: clear_color,
                cube_face: None,
            })
        }
    }

    pub fn set_color_texture_face(
        &self,
        cx: &mut Cx,
        texture: &Texture,
        cube_face: u32,
        clear_color: DrawPassClearColor,
    ) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        if cxpass.color_textures.len() != 0 {
            cxpass.color_textures[0] = CxDrawPassColorTexture {
                texture: texture.clone(),
                clear_color,
                cube_face: Some(cube_face),
            }
        } else {
            cxpass.color_textures.push(CxDrawPassColorTexture {
                texture: texture.clone(),
                clear_color,
                cube_face: Some(cube_face),
            })
        }
    }

    pub fn set_depth_texture(
        &self,
        cx: &mut Cx,
        texture: &Texture,
        clear_depth: DrawPassClearDepth,
    ) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.depth_texture = Some(texture.clone());
        cxpass.clear_depth = clear_depth;
    }

    /// Nothing reads this pass's colour targets: it renders for its depth
    /// (a shadow map whose pipeline still writes a colour). A tile GPU then
    /// neither loads nor stores them (Metal: DontCare), which on a shadow
    /// atlas is half of the pass's memory traffic. Their contents after the
    /// pass are undefined.
    pub fn set_color_scratch(&self, cx: &mut Cx, scratch: bool) {
        cx.passes[self.draw_pass_id()].color_scratch = scratch;
    }

    pub fn set_debug(&mut self, cx: &mut Cx, debug: bool) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.debug = debug;
    }

    pub fn set_dpi_factor(&mut self, cx: &mut Cx, dpi: f64) {
        let cxpass = &mut cx.passes[self.draw_pass_id()];
        cxpass.dpi_factor = Some(dpi);
    }

    /// Enable asynchronous backend GPU timing for this pass. Metal records
    /// the command buffer's GPUStartTime/GPUEndTime; D3D11 brackets the
    /// pass with timestamp queries, polled without waiting. Unsupported
    /// backends simply leave the sample queue empty.
    pub fn set_gpu_timing_enabled(&self, cx: &mut Cx, enabled: bool) {
        cx.passes[self.draw_pass_id()].set_gpu_timing_enabled(enabled);
    }

    /// Drain completed command-buffer durations without blocking for work
    /// that is still in flight.
    /// Whether the GPU has drawn this pass whole from a recording made at or after `repaint`
    /// (`Cx::repaint_id` read right after recording it): every pipeline was ready, nothing it
    /// sampled was unfinished, the frame completed on the GPU and the backend left no draw out.
    /// What an incremental producer (a bake into a kept atlas) waits for before it records
    /// the next step; until then it keeps the pass attached without recording it again, and
    /// the same recording is painted when the pipelines are ready.
    pub fn painted_whole_since(&self, cx: &Cx, repaint: u64) -> bool {
        !cx.draw_shaders_pending() && !cx.passes[self.draw_pass_id()].paint_dirty && self.holds_whole_paint_since(cx, repaint, u64::MAX)
    }

    /// Whether a read of the pass's targets asked once frame `asked` had been submitted
    /// (`Cx::frame_submission_serial` then; `u64::MAX`: a read asked now) returns a whole paint of
    /// a recording made at or after `repaint` (`Cx::repaint_id` read right after recording it),
    /// complete on the GPU: the read follows the frames submitted before it, so the paint it
    /// shows is the latest of those; one made after it (a paint put off while a pipeline
    /// compiled) is not what the read returned. Unlike [`Self::painted_whole_since`] it does not
    /// ask whether the pass would paint again (marked dirty since, shaders still compiling
    /// elsewhere): a producer that reads each recording back once asks this when the read has
    /// come back.
    pub fn holds_whole_paint_since(&self, cx: &Cx, repaint: u64, asked: u64) -> bool {
        self.draw_pass_id().holds_whole_paint_since(cx, repaint, asked)
    }

    /// Whether a paint of a recording made at or after `repaint` completed whole on the GPU,
    /// though the pass may have painted again since, or be about to. A producer whose next
    /// recording only needs the last one to have landed once (a progressive render's step:
    /// painting a step again writes the same picture) asks this: [`Self::painted_whole_since`]
    /// asks it of the latest paint, and a pass painted again every frame (every pass paints
    /// again for a buffer the GPU evicted or a pipeline that became ready) has its latest paint
    /// on the GPU at every draw, so that answer never comes.
    pub fn painted_whole_once_since(&self, cx: &Cx, repaint: u64) -> bool {
        self.draw_pass_id().painted_whole_once_since(cx, repaint)
    }

    pub fn take_gpu_times_ms(&self, cx: &Cx) -> Vec<f64> {
        self.gpu_times_ms(cx).collect()
    }

    /// Consume completed durations in arrival order, without collecting them.
    pub fn gpu_times_ms<'a>(&self, cx: &'a Cx) -> impl Iterator<Item = f64> + 'a {
        cx.passes[self.draw_pass_id()].gpu_time_query.iter()
            .flat_map(|query| query.receiver.try_iter().map(|(_, ms)| ms))
    }

    /// Label the pass's CURRENT content; every completion sample encoded
    /// from now on carries this tag (`take_gpu_time_samples`). Repaints
    /// replay a pass without its owner rebuilding it, so arrival order can
    /// never identify what a duration measured — the tag can.
    pub fn set_gpu_time_tag(&self, cx: &Cx, tag: u64) {
        if let Some(q) = cx.passes[self.draw_pass_id()].gpu_time_query.as_ref() {
            q.set_tag(tag);
        }
    }

    /// Drain completed (tag, duration ms) samples.
    pub fn take_gpu_time_samples(&self, cx: &Cx) -> Vec<(u64, f64)> {
        cx.passes[self.draw_pass_id()]
            .gpu_time_query
            .as_ref()
            .map_or_else(Vec::new, GpuTimeQuery::take_tagged_samples)
    }
}

#[derive(Clone)]
pub enum DrawPassClearColor {
    InitWith(Vec4f),
    ClearWith(Vec4f),
}

impl Default for DrawPassClearColor {
    fn default() -> Self {
        Self::ClearWith(Vec4f::default())
    }
}

#[derive(Clone)]
pub enum DrawPassClearDepth {
    InitWith(f32),
    ClearWith(f32),
}

#[derive(Clone)]
pub struct CxDrawPassColorTexture {
    pub clear_color: DrawPassClearColor,
    pub texture: Texture,
    pub cube_face: Option<u32>,
}

#[derive(Default, Clone, Script, ScriptHook, Copy)]
#[repr(C)]
pub struct DrawPassUniforms {
    #[live]
    pub camera_projection: Mat4f,
    #[live]
    pub camera_projection_r: Mat4f,
    #[live]
    pub camera_view: Mat4f,
    #[live]
    pub camera_view_r: Mat4f,
    #[live]
    pub depth_projection: Mat4f,
    #[live]
    pub depth_projection_r: Mat4f,
    #[live]
    pub depth_view: Mat4f,
    #[live]
    pub depth_view_r: Mat4f,
    #[live]
    pub camera_inv: Mat4f,
    #[live]
    pub camera_inv_r: Mat4f,
    #[live]
    pub dpi_factor: f32,
    #[live]
    pub dpi_dilate: f32,
    /// The density the pass is shown at: `dpi_factor` for a pass painted
    /// where it is displayed; for a pass rasterised at another density (a
    /// cache sheet displayed scaled) the density of its display, so that a
    /// shader's screen-space decisions do not follow the raster.
    #[live]
    pub display_dpi_factor: f32,
    #[live]
    pub time: f32,
    /// App-controlled clock shared by every map draw in this pass. This is
    /// deliberately separate from `time`: reading that field makes the
    /// shader's static `uses_time` scan repaint the pass at display rate.
    #[live]
    pub shiny_time: f32,
    /// Samples per pixel of the pass (2, 4, 8: an MSAA pass, its opaque draws' alpha is their
    /// coverage; 0 or 1: single sampled).
    #[live]
    pub msaa_samples: f32,
    /// 1: the pass's colour target holds linear light (`DrawPass::set_linear_light`): the
    /// shaders' output epilogue decodes each draw's display colour as it is written. 0: as ever.
    #[live]
    pub linear_light: f32,
    // std140: the block ends on a vec4 boundary
    #[live]
    pub pad2: f32,
}

crate::makepad_math::impl_gpu_pod!(DrawPassUniforms,
    camera_projection: Mat4f,
    camera_projection_r: Mat4f,
    camera_view: Mat4f,
    camera_view_r: Mat4f,
    depth_projection: Mat4f,
    depth_projection_r: Mat4f,
    depth_view: Mat4f,
    depth_view_r: Mat4f,
    camera_inv: Mat4f,
    camera_inv_r: Mat4f,
    dpi_factor: f32,
    dpi_dilate: f32,
    display_dpi_factor: f32,
    time: f32,
    shiny_time: f32,
    msaa_samples: f32,
    linear_light: f32,
    pad2: f32,
);

impl DrawPassUniforms {
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<DrawPassUniforms>() >> 2] {
        crate::makepad_math::bytemuck::cast_ref(self)
    }

    /// These uniforms as a window pass draws them on a display that turns its picture by
    /// `rotation`: each eye's projection turned in clip space (`DisplayRotation::ndc_matrix`),
    /// so every vertex lands turned while the drawable keeps its size. All else stays the
    /// picture's: a depth projection or a view matrix looks up textures painted upright.
    pub fn on_display(&self, rotation: DisplayRotation) -> Self {
        let mut uniforms = *self;
        if rotation != DisplayRotation::Upright {
            let turn = rotation.ndc_matrix();
            uniforms.camera_projection = Mat4f::mul(&turn, &self.camera_projection);
            uniforms.camera_projection_r = Mat4f::mul(&turn, &self.camera_projection_r);
        }
        uniforms
    }
}

#[derive(Clone, Debug)]
pub enum CxDrawPassRect {
    Area(Area),
    AreaOrigin(Area, Vec2d),
    Size(Vec2d),
}

/// The clock `time_fps` frames run on, which `Cx::compute_pass_repaint_order` sets for the paint after it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TimeFpsClock {
    pub(crate) frame_time: f64,
    /// Half the time between presents, so a frame takes the present nearest its due.
    pub(crate) tolerance: f64,
    /// When the soonest `time_fps` frame is due, which the paint's own requests keep current.
    pub(crate) next_due: Option<f64>,
}

/// A pass's `time_fps` frames, which keep coming till a paint of the pass draws no `time_fps` shader.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TimeFpsFrames {
    pub(crate) due: Option<f64>,
    /// Whether a `time_fps` shader asked since the pass was last queued.
    pub(crate) asked: bool,
    /// The shortest frame period any `time_fps` shader in the pass asked for in its latest paint.
    period: f64,
    /// The due and period this paint started from.
    due_before: Option<f64>,
    period_before: f64,
}

/// The display ticks a backend paints on, as it learns them from the ticks themselves.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TickClock {
    /// When the last tick came, in the clock the backend runs `time_fps` frames on.
    pub(crate) last: f64,
    /// The median of the last three gaps between ticks in a row, or 0 till there are three.
    pub(crate) interval: f64,
    gaps: [f64; 3],
    gap_count: usize,
    in_a_row: bool,
}

#[cfg(target_arch = "wasm32")]
impl TickClock {
    /// The ticks stopped, so the next one doesn't count as following the last.
    pub(crate) fn pause(&mut self) {
        self.in_a_row = false;
    }

    pub(crate) fn tick(&mut self, time: f64) {
        // A browser can serve two ticks from one display frame with the same stamp, which is no gap at all.
        if std::mem::replace(&mut self.in_a_row, true) && time > self.last {
            self.gaps[self.gap_count % 3] = time - self.last;
            self.gap_count += 1;
            if self.gap_count >= 3 {
                let [a, b, c] = self.gaps;
                self.interval = a.min(b).max(a.max(b).min(c));
            }
        }
        self.last = time;
    }
}

/// A pass that samples a producer, and the recording that declared the read.
#[derive(Clone, Copy)]
pub(crate) struct PassReader {
    pub(crate) pass: DrawPassId,
    /// DrawPassId names a pool slot, which a new reader can reuse.
    pub(crate) generation: u64,
    pub(crate) declared_by: Option<(DrawListId, u64)>,
}

#[derive(Clone)]
pub struct CxDrawPass {
    pub debug: bool,
    pub debug_name: String,
    pub color_textures: Vec<CxDrawPassColorTexture>,
    pub depth_texture: Option<Texture>,
    pub clear_depth: DrawPassClearDepth,
    pub dont_clear: bool,
    /// The colour targets are scratch (see `DrawPass::set_color_scratch`).
    pub color_scratch: bool,
    pub keep_camera_matrix: bool,
    pub depth_init: f64,
    pub clear_color: Vec4f,
    pub dpi_factor: Option<f64>,
    /// The display density of a pass rasterised at another density (see
    /// `DrawPassUniforms::display_dpi_factor`); `None` = shown as painted.
    pub display_dpi_factor: Option<f64>,
    pub main_draw_list_id: Option<DrawListId>,
    pub parent: CxDrawPassParent,
    pub paint_dirty: bool,
    /// An owner can advance the recorded shaders independently of the frame clock.
    pub own_time: Option<f32>,
    /// The last paint drew a shader that reads `draw_pass.time` (set by `request_time_repaint`,
    /// cleared when the pass is queued to paint).
    pub reads_time: bool,
    /// Opt-in liveness: when this pass's CONSUMER (its parent) repaints,
    /// this pass re-encodes too. The gauss blur chain lives on it — glass
    /// blurs the world in realtime instead of holding the last rebuild —
    /// while texture caches, which exist to NOT re-render, stay untouched.
    pub live_with_parent: bool,
    /// Long work no window frame waits for (see `DrawPass::set_background`): the pass runs
    /// after every other pass of its repaint.
    pub background: bool,
    /// The draw list that last declared this pass a dependency through
    /// `make_child_pass`, with that list's redraw id at the time. The parent
    /// link above outlives the frame that made it, but the pass's output is
    /// only consumed while the list that attached it still stands: once that
    /// list is recorded again without re-attaching — the window stopped
    /// capturing the gauss scene, the map stopped baking its shadow mask —
    /// the pass is orphaned and must not be painted (see
    /// `Cx::pass_attachment_is_stale`). `None` for a pass parented by a window
    /// or by hand (`set_pass_parent`, a hand-built chain); those never go
    /// stale.
    pub attached_by: Option<(DrawListId, u64)>,
    /// Consumers declared with `Cx::add_pass_reader`, in addition to the parent.
    pub(crate) readers: Vec<PassReader>,
    /// Set by `Cx::repaint_pass`: the caller asked for this pass by name, so
    /// it paints once even while orphaned (a thumbnail sheet re-executed for
    /// a texture readback). Cleared when the repaint order is computed.
    pub repaint_requested: bool,
    /// Set by a backend while painting this pass when something in it needs the next frame
    /// too: a shader that reads `draw_pass.time` and wants every frame, or a draw call it had to skip.
    pub repaint_next: bool,
    /// This pass still has a time-driven frame to paint, so the pass clock can't rebase.
    pub(crate) time_owed: bool,
    pub(crate) time_fps_frames: TimeFpsFrames,
    /// The repaint that last painted this pass whole (0 before the first).
    /// A repaint the backend stopped — instances or uniforms not resident,
    /// the submitter saturated — leaves it as it was, so a producer that
    /// must know its output exists before using it (the map's tile bake
    /// lands its cells only once its sheet was painted) compares this with
    /// the value it saw when it attached the pass.
    pub painted_serial: u64,
    /// Its picture is not yet the whole of what it last recorded: a draw of
    /// it was left out while its pipeline compiled, it kept an older picture
    /// for one, or it was drawn from such a picture. A pass that samples it
    /// is not painted whole either; its next whole paint clears it.
    pub(crate) incomplete: bool,
    /// Of `incomplete`, what its own paint caused: a draw of it left out, or an older picture
    /// kept, while a pipeline compiled. Not set for a paint that only sampled an unfinished
    /// picture ([`crate::os::cx_shared::sampled_picture`]).
    pub(crate) left_out: bool,
    /// The frame serial of the paint that last moved `painted_serial`, and its value before
    /// that paint: a frame the backend completes with draws left out (`FramePartial`: a
    /// pipeline variant for this target layout still compiling) takes the paint back.
    pub(crate) painted_frame: u64,
    pub(crate) painted_before: u64,
    /// Its latest whole paints, newest first, as (`painted_serial`, frame serial): a paint
    /// that went to the GPU stays known when the pass paints again before it completes
    /// ([`DrawPass::painted_whole_once_since`]). A frame completed with draws left out drops
    /// its entry.
    pub(crate) whole_paints: [(u64, u64); 4],
    /// The repaint (`Cx::repaint_id`) that last painted it, whole or not (0 before the first):
    /// in that repaint its targets hold its picture for the passes painted after it.
    pub(crate) painted_repaint: u64,
    /// Kept attached although its attaching list was recorded again without
    /// it: a drawing recorded it, the frame was drawn again before it painted
    /// whole, and the later drawing did not record it again (`Cx::frame_drawn_again`).
    /// Cleared once it has painted whole.
    pub(crate) kept_recording: bool,
    pub pass_rect: Option<CxDrawPassRect>,
    pub view_shift: Vec2d,
    pub view_scale: Vec2d,
    pub pass_uniforms: DrawPassUniforms,
    /// Replaced with a process-wide generation whenever the pass block changes.
    pub pass_uniforms_gen: u64,
    pub zbias_step: f32,
    /// Set while the exploded z-layer view is up on this pass; `None` is
    /// ordinary flat 2D and leaves `camera_view` the identity it always was.
    pub sploded: Option<crate::sploded::SplodedParams>,
    #[cfg(target_arch = "wasm32")]
    pub os: CxOsPass,
    pub(crate) gpu_time_query: Option<GpuTimeQuery>,
}

impl CxDrawPass {
    /// A paint of it is done: whole (every draw it recorded drew, from whole
    /// pictures) moves `painted_serial` to `repaint`; one that left a draw
    /// out or sampled an unfinished picture leaves it, and the passes that
    /// sample this one are not whole either until it paints whole. `drew_all`:
    /// no draw of its own was left out (whatever it sampled).
    pub(crate) fn painted(&mut self, whole: bool, drew_all: bool, repaint: u64) {
        self.incomplete = !whole;
        self.left_out = !drew_all;
        self.painted_repaint = repaint;
        if whole {
            self.painted_serial = repaint;
        }
    }

    /// Its whole paint went to the GPU in frame `frame`; `painted_serial` was `before`.
    pub(crate) fn painted_whole_in(&mut self, frame: u64, before: u64) {
        self.painted_frame = frame;
        self.painted_before = before;
        self.whole_paints.rotate_right(1);
        self.whole_paints[0] = (self.painted_serial, frame);
    }

    /// The backend completed `frame` with draws left out (`FramePartial`): a paint of it in
    /// that frame was not whole after all.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn frame_left_out(&mut self, frame: u64) {
        if self.painted_frame == frame {
            self.painted_serial = self.painted_before;
            self.incomplete = true;
            self.left_out = true;
        }
        for paint in &mut self.whole_paints {
            if paint.1 == frame {
                *paint = (0, 0);
            }
        }
    }

    /// It keeps its older picture while a pipeline its draws use compiles
    /// (the pipeline's answer repaints it): nothing to paint until then, but
    /// what it shows is not what it recorded.
    #[allow(dead_code)]
    pub(crate) fn hold_picture(&mut self) {
        self.paint_dirty = false;
        self.incomplete = true;
        self.left_out = true;
    }

    /// Opt in when a widget borrows its containing pass. No OS/GPU wait.
    pub fn set_gpu_timing_enabled(&mut self, enabled: bool) {
        if enabled {
            self.gpu_time_query
                .get_or_insert_with(GpuTimeQuery::default);
        } else {
            self.gpu_time_query = None;
        }
    }
    pub fn set_gpu_time_tag(&self, tag: u64) {
        if let Some(query) = &self.gpu_time_query {
            query.set_tag(tag);
        }
    }
    /// Drain completed samples into reusable caller storage. The queue is
    /// bounded; missing samples remain missing rather than blocking a frame.
    pub fn drain_gpu_time_samples(&self, out: &mut Vec<(u64, f64)>) {
        if let Some(query) = &self.gpu_time_query {
            out.extend(query.receiver.try_iter());
        }
    }
    pub fn gpu_time_samples_dropped(&self) -> u64 {
        self.gpu_time_query
            .as_ref()
            .map_or(0, |q| q.recorder.dropped.load(Ordering::Relaxed))
    }
    pub fn drain_gpu_breakdown(&self, out: &mut Vec<(u64, String)>) {
        if let Some(query) = &self.gpu_time_query {
            out.extend(query.breakdown.try_iter());
        }
    }

    /// A backend calls this for each draw it paints whose shader reads `draw_pass.time`, and ORs what it
    /// returns into `Cx::demo_time_repaint`: true when the draw wants every frame.
    pub(crate) fn request_time_repaint(&mut self, time_fps: f64, clock: &mut TimeFpsClock) -> bool {
        self.reads_time = true;
        if self.own_time.is_some() {
            return false;
        }
        // A rate nearer every frame than every other frame repaints every frame like 0 does, since the
        // display's own ticks pace it anyway and their measured interval jitters.
        let period = 1.0 / time_fps;
        if !(period > 0.0 && period.is_finite() && period >= 3.0 * clock.tolerance) {
            self.repaint_next = true;
            return true;
        }
        let frames = &mut self.time_fps_frames;
        // The first `time_fps` draw of a paint works the pass's next frame out from the due it had.
        if !frames.asked {
            frames.asked = true;
            frames.due_before = frames.due;
            frames.period_before = frames.period;
            frames.period = f64::INFINITY;
        }
        // Each `time_fps` shader in the paint picks its next frame, and the pass takes the soonest.
        let earlier = if frames.period.is_finite() { frames.due } else { None };
        frames.period = frames.period.min(period);
        let now = clock.frame_time;
        let due = match frames.due_before {
            // This paint is the frame that came due, so the next is a step on, at the pass's own pace unless a
            // faster shader joined. After a stall we skip the steps it missed, keeping the phase so it can't burst.
            Some(due) if now >= due - clock.tolerance => {
                let step = period.min(frames.period_before);
                due + (((now + clock.tolerance - due) / step).floor() + 1.0) * step
            }
            // It painted early for something else, so the due stays, unless a faster shader needs it sooner.
            Some(due) if period < frames.period_before => due.min(now + period),
            Some(due) => due,
            None => now + period,
        };
        let due = earlier.map_or(due, |earlier| earlier.min(due));
        frames.due = Some(due);
        clock.next_due = Some(clock.next_due.map_or(due, |next_due| next_due.min(due)));
        false
    }
}

impl Default for CxDrawPass {
    fn default() -> Self {
        CxDrawPass {
            debug: false,
            dont_clear: false,
            keep_camera_matrix: false,
            debug_name: String::new(),
            zbias_step: 0.001,
            sploded: None,
            pass_uniforms: DrawPassUniforms::default(),
            pass_uniforms_gen: 0,
            color_textures: Vec::new(),
            depth_texture: None,
            dpi_factor: None,
            display_dpi_factor: None,
            clear_depth: DrawPassClearDepth::ClearWith(1.0),
            clear_color: Vec4f::default(),
            color_scratch: false,
            depth_init: 1.0,
            main_draw_list_id: None,
            view_shift: dvec2(0.0, 0.0),
            view_scale: dvec2(1.0, 1.0),
            parent: CxDrawPassParent::None,
            paint_dirty: false,
            own_time: None,
            reads_time: false,
            live_with_parent: false,
            background: false,
            attached_by: None,
            readers: Vec::new(),
            repaint_requested: false,
            repaint_next: false,
            time_owed: false,
            time_fps_frames: TimeFpsFrames::default(),
            painted_serial: 0,
            incomplete: false,
            left_out: false,
            painted_frame: 0,
            painted_before: 0,
            whole_paints: [(0, 0); 4],
            painted_repaint: 0,
            kept_recording: false,
            pass_rect: None,
            #[cfg(target_arch = "wasm32")]
            os: CxOsPass::default(),
            gpu_time_query: None,
        }
    }
}

/// The smallest rect holding both.
pub fn union_rects(a: Rect, b: Rect) -> Rect {
    let x0 = a.pos.x.min(b.pos.x);
    let y0 = a.pos.y.min(b.pos.y);
    let x1 = (a.pos.x + a.size.x).max(b.pos.x + b.size.x);
    let y1 = (a.pos.y + a.size.y).max(b.pos.y + b.size.y);
    Rect { pos: dvec2(x0, y0), size: dvec2(x1 - x0, y1 - y0) }
}

#[derive(Clone, Debug)]
pub enum CxDrawPassParent {
    Xr,
    Window(WindowId),
    DrawPass(DrawPassId),
    None,
}

impl CxDrawPass {
    /// Whether the pass's colour target holds linear light (`DrawPass::set_linear_light`).
    pub fn holds_linear_light(&self) -> bool {
        self.pass_uniforms.linear_light > 0.5
    }

    #[inline]
    pub fn mark_pass_uniforms_dirty(&mut self, uniforms_gen: u64) {
        debug_assert_ne!(uniforms_gen, 0);
        self.pass_uniforms_gen = uniforms_gen;
    }

    pub fn set_time(&mut self, time: f32, uniforms_gen: u64) {
        self.pass_uniforms.time = self.own_time.unwrap_or(time);
        self.mark_pass_uniforms_dirty(uniforms_gen);
    }

    pub fn set_dpi_factor(&mut self, dpi_factor: f64, uniforms_gen: u64) {
        let dpi_dilate = (2. - dpi_factor).max(0.).min(1.);
        self.pass_uniforms.dpi_factor = dpi_factor as f32;
        self.pass_uniforms.dpi_dilate = dpi_dilate as f32;
        self.pass_uniforms.display_dpi_factor = self.display_dpi_factor.unwrap_or(dpi_factor) as f32;
        self.mark_pass_uniforms_dirty(uniforms_gen);
    }

    /// The display density of a pass rasterised at another density; `None`
    /// returns the pass to "shown as painted".
    pub fn set_display_dpi_factor(&mut self, display: Option<f64>, uniforms_gen: u64) {
        self.display_dpi_factor = display;
        self.pass_uniforms.display_dpi_factor =
            display.unwrap_or(self.pass_uniforms.dpi_factor as f64) as f32;
        self.mark_pass_uniforms_dirty(uniforms_gen);
    }

    pub fn set_ortho_matrix(&mut self, offset: Vec2d, size: Vec2d, uniforms_gen: u64) {
        let offset = offset + self.view_shift;
        let size = size * self.view_scale;
        let zero = Mat4f { v: [0.0; 16] };

        let ortho = Mat4f::ortho(
            offset.x as f32,
            (offset.x + size.x) as f32,
            offset.y as f32,
            (offset.y + size.y) as f32,
            100.,
            -100.,
            1.0,
            1.0,
        );
        self.pass_uniforms.camera_projection = ortho;
        // The exploded z-layer view is exactly this one substitution: every 2D
        // vertex ends in `camera_projection * (camera_view * world)`, so a
        // non-identity `camera_view` tilts the whole window's draw-call stack
        // without a single shader edit. See `crate::sploded`.
        self.pass_uniforms.camera_view = match &self.sploded {
            Some(params) => params.camera_view(offset, size),
            None => Mat4f::identity(),
        };
        // Regular 2D passes don't participate in XR scene-depth clipping.
        self.pass_uniforms.depth_projection = zero;
        self.pass_uniforms.depth_projection_r = zero;
        self.pass_uniforms.depth_view = zero;
        self.pass_uniforms.depth_view_r = zero;
        self.pass_uniforms.camera_inv = Mat4f::identity();
        self.pass_uniforms.camera_inv_r = Mat4f::identity();
        self.mark_pass_uniforms_dirty(uniforms_gen);
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;

    #[test]
    fn a_recycled_capture_does_not_shift_the_next_compositor_pass() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let capture = DrawPass::new(&mut cx);
        let id = capture.draw_pass_id();
        let generation = cx.passes[id].pass_uniforms_gen;
        cx.passes[id].view_shift = dvec2(82.0, 104.0);
        cx.passes[id].view_scale = dvec2(0.5, 0.5);
        cx.passes[id].pass_rect = Some(CxDrawPassRect::Size(dvec2(994.0, 644.0)));
        cx.passes[id].keep_camera_matrix = true;
        cx.passes[id].dont_clear = true;
        drop(capture);

        let scene = DrawPass::new(&mut cx);
        assert_eq!(scene.draw_pass_id(), id);
        let pass = &cx.passes[id];
        assert_eq!(pass.view_shift, dvec2(0.0, 0.0));
        assert_eq!(pass.view_scale, dvec2(1.0, 1.0));
        assert!(pass.pass_rect.is_none());
        assert!(!pass.keep_camera_matrix && !pass.dont_clear);
        assert_ne!(pass.pass_uniforms_gen, generation);
    }
}

#[cfg(test)]
mod gpu_time_tests {
    use super::*;
    #[test]
    fn bounded_completion_samples_preserve_tags_and_report_full_queue() {
        let mut pass = CxDrawPass::default();
        pass.set_gpu_timing_enabled(true);
        let recorder = pass.gpu_time_query.as_ref().unwrap().recorder.clone();
        pass.set_gpu_time_tag(17);
        let captured = recorder.current_tag();
        pass.set_gpu_time_tag(18);
        std::thread::spawn(move || {
            for index in 0..1025 {
                recorder.record_seconds_tagged(captured, index as f64 / 1000.0);
            }
            for invalid in [f64::NAN, f64::INFINITY, -1.0] {
                recorder.record_seconds_tagged(99, invalid);
            }
        })
        .join()
        .unwrap();
        assert_eq!(pass.gpu_time_samples_dropped(), 1);
        let mut samples = Vec::with_capacity(1024);
        pass.drain_gpu_time_samples(&mut samples);
        assert_eq!(samples.len(), 1024);
        for (index, (tag, ms)) in samples.iter().enumerate() {
            assert_eq!(*tag, 17);
            assert!((*ms - index as f64).abs() < 1e-9);
        }
        samples.clear();
        pass.drain_gpu_time_samples(&mut samples);
        assert!(samples.is_empty());
        pass.set_gpu_timing_enabled(false);
        assert_eq!(pass.gpu_time_samples_dropped(), 0);
    }
}

#[cfg(test)]
mod display_rotation_tests {
    use super::*;

    const TURNS: [DisplayRotation; 4] = [
        DisplayRotation::Upright,
        DisplayRotation::Clockwise90,
        DisplayRotation::Clockwise180,
        DisplayRotation::Clockwise270,
    ];

    fn near(a: Vec4f, b: Vec4f) -> bool {
        (a.x - b.x).abs() < 1e-5 && (a.y - b.y).abs() < 1e-5 && (a.z - b.z).abs() < 1e-5 && (a.w - b.w).abs() < 1e-5
    }

    #[test]
    fn ndc_matrix_turns_each_corner_clockwise_and_keeps_winding() {
        // NDC corners: +x right, +y up. A clockwise quarter turn moves top-left to top-right.
        let (tl, tr, br, bl) = (vec2(-1.0, 1.0), vec2(1.0, 1.0), vec2(1.0, -1.0), vec2(-1.0, -1.0));
        let expect = [
            [tl, tr, br, bl],
            [tr, br, bl, tl],
            [br, bl, tl, tr],
            [bl, tl, tr, br],
        ];
        for (turn, corners) in TURNS.into_iter().zip(expect) {
            let m = turn.ndc_matrix();
            for (from, to) in [tl, tr, br, bl].into_iter().zip(corners) {
                let got = m.transform_vec4(vec4(from.x, from.y, 0.25, 1.0));
                assert!(near(got, vec4(to.x, to.y, 0.25, 1.0)), "{turn:?}: {from:?} went to {got:?}, not {to:?}");
            }
            // The 2x2 part's determinant: +1 keeps every triangle's winding (and its culling).
            let v = &m.v;
            assert_eq!(v[0] * v[5] - v[4] * v[1], 1.0, "{turn:?}");
            // Depth and w pass through untouched.
            assert!(near(m.transform_vec4(vec4(0.0, 0.0, 0.7, 2.0)), vec4(0.0, 0.0, 0.7, 2.0)));
        }
        // Clockwise quarter turns compose: four of them are no turn at all.
        let quarter = DisplayRotation::Clockwise90.ndc_matrix();
        let mut m = Mat4f::identity();
        for (k, turn) in TURNS.into_iter().enumerate() {
            assert!(m.v.iter().zip(turn.ndc_matrix().v).all(|(a, b)| (a - b).abs() < 1e-6), "{k} quarter turns");
            m = Mat4f::mul(&quarter, &m);
        }
        assert!(m.v.iter().zip(Mat4f::identity().v).all(|(a, b)| (a - b).abs() < 1e-6));
    }

    /// The picture's `(x, y)` on a `w x h` display (CSS px, top-left origin) as the spec
    /// writes it, for the picture's own size (`h x w` when the turn swaps the axes).
    fn on_display(turn: DisplayRotation, (x, y): (f32, f32), (w, h): (f32, f32)) -> (f32, f32) {
        match turn {
            DisplayRotation::Upright => (x, y),
            DisplayRotation::Clockwise90 => (w - y, x),
            DisplayRotation::Clockwise180 => (w - x, h - y),
            DisplayRotation::Clockwise270 => (y, h - x),
        }
    }

    #[test]
    fn a_window_ortho_turned_lands_the_pictures_corners_on_the_displays() {
        // A 390 x 844 portrait display; turned a quarter, the picture is 844 x 390.
        let display = (390.0f32, 844.0f32);
        for turn in TURNS {
            let picture = if turn.swaps_axes() { (display.1, display.0) } else { display };
            let mut pass = CxDrawPass::default();
            pass.set_ortho_matrix(dvec2(0.0, 0.0), dvec2(picture.0 as f64, picture.1 as f64), 1);
            let stored = pass.pass_uniforms.camera_projection;
            let uniforms = pass.pass_uniforms.on_display(turn);
            // The pass keeps the picture's projection for its next paint.
            assert_eq!(pass.pass_uniforms.camera_projection.v, stored.v);
            for point in [(0.0, 0.0), (picture.0, 0.0), (0.0, picture.1), (picture.0, picture.1), (100.0, 30.0)] {
                let clip = uniforms.camera_projection.transform_vec4(vec4(point.0, point.1, 0.0, 1.0));
                let (px, py) = on_display(turn, point, display);
                let ndc = vec2(px / display.0 * 2.0 - 1.0, 1.0 - py / display.1 * 2.0);
                assert!((clip.x / clip.w - ndc.x).abs() < 1e-5 && (clip.y / clip.w - ndc.y).abs() < 1e-5,
                    "{turn:?}: picture {point:?} at NDC {clip:?}, display wants {ndc:?}");
            }
        }
    }

    #[test]
    fn a_kept_camera_turns_its_projection_only() {
        let mut uniforms = DrawPassUniforms::default();
        let projection = Mat4f::perspective(60.0, 2.0, 0.1, 100.0);
        let right_eye = Mat4f::mul(&Mat4f::translation(vec3(-0.1, 0.0, 0.0)), &projection);
        uniforms.camera_projection = projection;
        uniforms.camera_projection_r = right_eye;
        uniforms.depth_projection = projection;
        uniforms.camera_view = Mat4f::translation(vec3(1.0, 2.0, 3.0));
        let turned = uniforms.on_display(DisplayRotation::Clockwise270);
        let p = vec4(0.3, -0.2, -5.0, 1.0);
        // Each eye: (x, y) -> (-y, x) in clip space, depth and w as they were.
        for (eye, turned_eye) in [(projection, turned.camera_projection), (right_eye, turned.camera_projection_r)] {
            let (clip, turned_clip) = (eye.transform_vec4(p), turned_eye.transform_vec4(p));
            assert!(near(turned_clip, vec4(-clip.y, clip.x, clip.z, clip.w)));
        }
        assert_eq!(turned.depth_projection.v, projection.v);
        assert_eq!(turned.camera_view.v, uniforms.camera_view.v);
        assert_eq!(uniforms.on_display(DisplayRotation::Upright).as_slice(), uniforms.as_slice());
    }
}
