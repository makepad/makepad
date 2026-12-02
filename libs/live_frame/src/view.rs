use crate::{FrameBinding, FrameRead, FrameSource, FrameViewStatus};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::{Rc, Weak};

script_mod! {
    use mod.prelude.widgets_internal.*
    set_type_default() do #(DrawFrame::script_shader(vm)) {
        ..mod.draw.DrawQuad
        // Each frame view records its own draw call, never batched with
        // another view's, so releasing one view's texture (see
        // `LiveFrameView::release_texture`) touches only that view.
        draw_call_always: true
        tex: texture_2d(float)
        cover: 0.0
        ready: 0.0
        border_radius: 0.0
        color: theme.color_inset
        frame_color: fn() -> vec4 {
            if self.ready < 0.5 { return self.color }
            let tex_size = max(self.tex.size(), vec2(1.0, 1.0))
            let scale = self.rect_size / tex_size
            let factor = mix(min(scale.x, scale.y), max(scale.x, scale.y), self.cover)
            let uv = (self.pos - vec2(0.5, 0.5)) * self.rect_size / (tex_size * factor) + vec2(0.5, 0.5)
            if uv.x < 0.0 || uv.y < 0.0 || uv.x > 1.0 || uv.y > 1.0 { return self.color }
            return self.tex.sample(uv)
        }
        pixel: fn() -> vec4 {
            let color = self.frame_color()
            if self.border_radius <= 0.0 { return color }
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.border_radius)
            sdf.fill(color)
            return sdf.result
        }
    }
    mod.widgets.FrameFit = #(FrameFit::script_api(vm))
    mod.widgets.LiveFrameView = set_type_default() do #(LiveFrameView::register_widget(vm)) {
        width: Fill height: Fill fit: mod.widgets.FrameFit.Contain
        status_align: Align{x: 0.0 y: 0.0}
        status_padding: 8
        status_wrap: false
        draw_status +: { text_style: theme.font_regular{font_size: 10} color: theme.color_text_disabled }
    }
}

#[derive(Clone, Copy, Debug, Default, Script, ScriptHook)]
pub enum FrameFit {
    #[default]
    Contain,
    Cover,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawFrame {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    cover: f32,
    #[live]
    ready: f32,
    #[live]
    border_radius: f32,
}

#[derive(Script, ScriptHook, WidgetRef, WidgetRegister)]
pub struct LiveFrameView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    draw_frame: DrawFrame,
    #[live]
    draw_status: DrawText,
    /// Placement within the padded frame; defaults preserve the top-left label.
    #[live]
    status_align: Align,
    #[live]
    status_padding: Inset,
    #[live]
    status_wrap: bool,
    #[live]
    fit: FrameFit,
    /// The surface binder resolves this separately from numeric endpoints.
    #[live]
    pub show: String,
    #[rust]
    frame: Option<(Rc<dyn FrameSource>, FrameBinding)>,
    #[rust]
    status: FrameViewStatus,
    #[rust]
    bind_error: Option<crate::FrameBindError>,
    /// What the last draw recorded, for [`refresh_shown_frames`].
    #[rust]
    shown: Rc<RefCell<Shown>>,
}

/// A bound frame view as its last draw recorded it: the binding, its draw
/// call's vars (area included), the status and texture that call shows.
#[derive(Default)]
struct Shown {
    frame: Option<(Rc<dyn FrameSource>, FrameBinding)>,
    vars: Option<DrawVars>,
    status: FrameViewStatus,
    texture: Option<TextureId>,
    listed: bool,
}

/// The bound frame views drawn so far (a view lists itself when it draws).
#[derive(Default)]
struct ShownFrames(Vec<Weak<RefCell<Shown>>>);

/// Call once the frame is drawn (during `Event::Draw`, after the windows
/// that show frames have drawn): every bound frame view still on screen
/// reads its source again -- reading is the demand that keeps a session
/// rendering -- and a new texture goes into the draw call it recorded, in
/// place. The view's draw list is not recorded again and nothing around it
/// draws, so a host whose producers animate redraws only its `FrameStage`
/// each frame, not the views (or the UI) that show the pictures. A view
/// whose status changed (pending, ready, an error) draws again next frame.
/// A view detached from its pass's main list releases its recorded picture
/// and leaves the list until its next draw. A view in a stale pass keeps its
/// picture and stays listed, since the pass may still paint its recording.
pub fn refresh_shown_frames(cx: &mut Cx) {
    let views = std::mem::take(&mut cx.global::<ShownFrames>().0);
    if views.is_empty() {
        return;
    }
    let mut attached: Vec<(DrawPassId, HashSet<DrawListId>)> = Vec::new();
    let mut kept = Vec::with_capacity(views.len());
    for view in views {
        let Some(shown) = view.upgrade() else { continue };
        let mut shown = shown.borrow_mut();
        match refresh_shown(cx, &mut shown, &mut attached) {
            Placed::OnScreen | Placed::StalePass => {
                kept.push(view);
                continue;
            }
            Placed::Detached => release_hidden(cx, &mut shown),
            Placed::Gone => (),
        }
        shown.listed = false;
        shown.vars = None;
    }
    cx.global::<ShownFrames>().0.append(&mut kept);
}

fn refresh_shown(cx: &mut Cx, shown: &mut Shown, attached: &mut Vec<(DrawPassId, HashSet<DrawListId>)>) -> Placed {
    let Shown { frame, vars, status, texture, .. } = shown;
    let (Some((source, binding)), Some(vars)) = (frame.as_ref(), vars.as_mut()) else { return Placed::Gone };
    let area = vars.area;
    let placed = on_screen(cx, area, attached);
    if !matches!(placed, Placed::OnScreen) {
        return placed;
    }
    let (now, picture) = match source.read(binding) {
        FrameRead::Ready(picture) => (FrameViewStatus::Ready, Some(picture)),
        FrameRead::Pending => (FrameViewStatus::Pending, None),
        FrameRead::Invalid(error) => (FrameViewStatus::Invalid(error), None),
    };
    if now != *status {
        cx.redraw_area_in_draw(area);
        return Placed::OnScreen;
    }
    if let Some(picture) = picture {
        if *texture != Some(picture.texture_id()) {
            vars.set_texture(0, &picture);
            if vars.update_uniforms_on_area(cx, area) {
                *texture = Some(picture.texture_id());
            } else {
                cx.redraw_area_in_draw(area);
            }
            vars.empty_texture(0);
        }
    }
    Placed::OnScreen
}

/// Release the detached call's picture. Even a view still waiting for a
/// picture must read its source and list itself when its list returns.
fn release_hidden(cx: &mut Cx, shown: &mut Shown) {
    let Some(vars) = &shown.vars else { return };
    cx.record_area_when_reached(vars.area);
    if shown.texture.is_some() {
        vars.update_uniforms_on_area(cx, vars.area);
        shown.texture = None;
    }
}

enum Placed {
    /// Reached from the main list of an attached pass.
    OnScreen,
    /// The attached pass no longer reaches the list.
    Detached,
    /// The pass may still paint an earlier recording.
    StalePass,
    /// The area, its list, or its pass is gone.
    Gone,
}

/// Walk each attached pass's lists once per refresh.
fn on_screen(cx: &Cx, area: Area, attached: &mut Vec<(DrawPassId, HashSet<DrawListId>)>) -> Placed {
    if !area.is_valid(cx) {
        return Placed::Gone;
    }
    let Some(list) = area.draw_list_id() else { return Placed::Gone };
    if cx.draw_lists.is_id_freed(list) {
        return Placed::Gone;
    }
    let Some(pass) = cx.draw_lists[list].draw_pass_id else { return Placed::Gone };
    if cx.pass_attachment_is_stale(pass) {
        return Placed::StalePass;
    }
    let reached = match attached.iter().find(|(id, _)| *id == pass) {
        Some((_, lists)) => lists.contains(&list),
        None => {
            let lists = cx.attached_draw_lists(pass);
            let reached = lists.contains(&list);
            attached.push((pass, lists));
            reached
        }
    };
    if reached { Placed::OnScreen } else { Placed::Detached }
}

impl WidgetNode for LiveFrameView {
    fn widget_uid(&self) -> WidgetUid {
        self.uid
    }
    fn walk(&mut self, _cx: &mut Cx) -> Walk {
        self.walk
    }
    fn area(&self) -> Area {
        self.draw_frame.area()
    }
    fn redraw(&mut self, cx: &mut Cx) {
        self.draw_frame.redraw(cx);
    }
}

impl Widget for LiveFrameView {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        self.draw_frame.ready = 0.0;
        self.status = match self
            .frame
            .as_ref()
            .map(|(source, binding)| source.read(binding))
        {
            None => self
                .bind_error
                .clone()
                .map(FrameViewStatus::Invalid)
                .unwrap_or_default(),
            Some(FrameRead::Pending) => FrameViewStatus::Pending,
            Some(FrameRead::Invalid(error)) => FrameViewStatus::Invalid(error),
            Some(FrameRead::Ready(texture)) => {
                self.draw_frame.draw_vars.set_texture(0, &texture);
                self.draw_frame.ready = 1.0;
                FrameViewStatus::Ready
            }
        };
        if !matches!(self.status, FrameViewStatus::Ready) {
            self.draw_frame.draw_vars.empty_texture(0);
        }
        self.draw_frame.cover = if matches!(self.fit, FrameFit::Cover) {
            1.0
        } else {
            0.0
        };
        self.draw_frame.draw_walk(cx, walk);
        self.note_shown(cx);
        let label = match &self.status {
            FrameViewStatus::Unbound => "",
            FrameViewStatus::Ready => "",
            FrameViewStatus::Pending => "Waiting for frame",
            FrameViewStatus::Invalid(crate::FrameBindError::NoSession) => "Flow is not running",
            FrameViewStatus::Invalid(crate::FrameBindError::NoSuchNode) => "Frame node not found",
            FrameViewStatus::Invalid(crate::FrameBindError::NotAFrameOutput) => {
                "Output is not a frame"
            }
            FrameViewStatus::Invalid(crate::FrameBindError::StaleBinding) => {
                "Frame binding has expired"
            }
        };
        if !label.is_empty() {
            let frame = self.draw_frame.area().rect(cx);
            let padding = self.status_padding;
            let inner = Rect {
                pos: frame.pos + dvec2(padding.left, padding.top),
                size: dvec2(
                    (frame.size.x - padding.left - padding.right).max(0.0),
                    (frame.size.y - padding.top - padding.bottom).max(0.0),
                ),
            };
            if inner.size.x > 0.0 && inner.size.y > 0.0 {
                let text = self.draw_status.layout(
                    cx,
                    0.0,
                    0.0,
                    self.status_wrap.then_some(inner.size.x as f32),
                    self.status_wrap,
                    Align::default(),
                    label,
                );
                let size = dvec2(
                    text.size_in_lpxs.width as f64,
                    text.size_in_lpxs.height as f64,
                );
                let pos = inner.pos
                    + dvec2(
                        (inner.size.x - size.x).max(0.0) * self.status_align.x,
                        (inner.size.y - size.y).max(0.0) * self.status_align.y,
                    );
                if self.status_wrap {
                    cx.push_clip_rect(inner);
                    self.draw_status.draw_walk_laidout(
                        cx,
                        Walk {
                            abs_pos: Some(pos),
                            width: Size::Fixed(size.x),
                            height: Size::Fixed(size.y),
                            ..Walk::default()
                        },
                        &text,
                    );
                    cx.pop_clip_rect();
                } else {
                    self.draw_status.draw_abs(cx, pos, label);
                }
            }
        }
        DrawStep::done()
    }
    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

impl LiveFrameView {
    /// Record what this draw showed, and list a bound view for
    /// [`refresh_shown_frames`].
    fn note_shown(&mut self, cx: &mut Cx) {
        let mut shown = self.shown.borrow_mut();
        if self.frame.is_none() {
            shown.frame = None;
            shown.vars = None;
            return;
        }
        shown.frame = self.frame.clone();
        shown.status = self.status.clone();
        shown.texture = self.draw_frame.draw_vars.texture_slots[0].as_ref().map(Texture::texture_id);
        // The staging and snapshot slots are temporary. Only the recorded
        // call keeps the view's texture between draws and refreshes.
        let mut vars = self.draw_frame.draw_vars.clone();
        vars.empty_texture(0);
        shown.vars = Some(vars);
        if !shown.listed {
            shown.listed = true;
            cx.global::<ShownFrames>().0.push(Rc::downgrade(&self.shown));
        }
        self.draw_frame.draw_vars.empty_texture(0);
    }

    /// Drop this view's own references to the frame texture now: the
    /// staging slot, and the slot of the draw call this view recorded (a
    /// recorded call keeps its own texture clone until it is recorded again,
    /// which a hidden view never does). Every frame view records its own
    /// call (`draw_call_always`), so only this view's call is touched, and
    /// only while its area is still valid and still this shader's call;
    /// other views showing the same texture keep theirs. The recorded call
    /// then also stops claiming a ready picture. This releases a GPU
    /// reference, not the provider's source or lease; the binding is kept.
    fn release_texture(&mut self, cx: &mut Cx) {
        // Not refreshed in place again until it draws.
        self.shown.borrow_mut().vars = None;
        self.draw_frame.draw_vars.empty_texture(0);
        self.draw_frame.ready = 0.0;
        let area = self.draw_frame.area();
        // The instance update checks only the area, so it runs only once
        // the uniform update proved the call is still exactly this shader's.
        if self.draw_frame.draw_vars.update_uniforms_on_area(cx, area) {
            self.draw_frame.draw_vars.update_instance_area_value(cx, &[live_id!(ready)]);
        }
    }
}

impl LiveFrameViewRef {
    /// Let go of the frame texture this view holds, at once, keeping its
    /// binding: the next draw reads the provider's current output afresh and
    /// sets the real status. For a view that is hidden (and so will not
    /// redraw) but may be shown again. It does not release the provider's
    /// source or budget; the provider does that when nothing holds its
    /// texture any more.
    pub fn release_frame_texture(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_texture(cx);
            if inner.frame.is_some() {
                inner.status = FrameViewStatus::Pending;
            }
            inner.draw_frame.redraw(cx);
        }
    }
    pub fn set_frame(&self, cx: &mut Cx, source: Rc<dyn FrameSource>, binding: FrameBinding) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_texture(cx);
            inner.frame = Some((source, binding));
            inner.bind_error = None;
            inner.status = FrameViewStatus::Pending;
            inner.draw_frame.redraw(cx);
        }
    }
    pub fn clear_frame(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_texture(cx);
            inner.frame = None;
            inner.bind_error = None;
            inner.status = FrameViewStatus::Unbound;
            inner.draw_frame.redraw(cx);
        }
    }
    pub fn status(&self) -> FrameViewStatus {
        self.borrow()
            .map(|inner| inner.status.clone())
            .unwrap_or_default()
    }
    pub fn set_bind_error(&self, cx: &mut Cx, error: crate::FrameBindError) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_texture(cx);
            inner.frame = None;
            inner.bind_error = Some(error.clone());
            inner.status = FrameViewStatus::Invalid(error);
            inner.draw_frame.redraw(cx);
        }
    }
    pub fn show(&self) -> String {
        self.borrow()
            .map(|inner| inner.show.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameBindError, FrameDemand, FrameProviderId};
    use std::cell::Cell;

    #[test]
    fn a_view_off_screen_lets_its_picture_go() {
        struct Picture {
            texture: RefCell<Texture>,
            reads: Cell<usize>,
        }
        impl FrameSource for Picture {
            fn bind(&self, _: &str, _: &str, _: &str) -> Result<FrameBinding, FrameBindError> {
                Ok(FrameBinding::new(&FrameProviderId::default(), ()))
            }
            fn read(&self, _: &FrameBinding) -> FrameRead {
                self.reads.set(self.reads.get() + 1);
                FrameRead::Ready(self.texture.borrow().clone())
            }
            fn hold(&self, _: &FrameBinding) -> Result<FrameDemand, FrameBindError> {
                Ok(FrameDemand::new(()))
            }
        }

        let mut cx = test_cx::checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let new_picture = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 1, height: 1 },
            initial: true,
        });
        let source = Rc::new(Picture { texture: RefCell::new(new_picture(&mut cx)), reads: Cell::new(0) });
        let mut view = cx.with_vm(LiveFrameView::script_new_with_default);
        view.frame = Some((source.clone(), source.bind("", "", "").unwrap()));
        let shown = view.shown.clone();
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(32.0, 32.0);
        pass.set_size(&mut cx, size);
        let mut root = DrawList2d::new(&mut cx);
        let mut page = DrawList2d::new(&mut cx);
        let page_id = page.id();
        let mut draw_page = |cx: &mut Cx, visible: bool| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, Some(1.0));
            root.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::default());
            let walk = Walk::fixed(size.x, size.y);
            if visible && page.begin(&mut cx, walk).is_redrawing() {
                view.draw_walk_all(&mut cx, &mut Scope::empty(), walk);
                page.end(&mut cx);
            }
            cx.end_pass_sized_turtle();
            root.end(&mut cx);
            cx.end_pass(&pass);
        };
        draw_page(&mut cx, true);
        assert_eq!(source.texture.borrow().readers(), 2, "only the source and the recorded call hold the picture");
        let old = source.texture.replace(new_picture(&mut cx));
        refresh_shown_frames(&mut cx);
        assert_eq!(old.readers(), 1, "refresh releases the previous picture");
        assert_eq!(source.texture.borrow().readers(), 2, "the snapshot releases the refreshed picture");

        let host = DrawPass::new(&mut cx);
        let owner = DrawList::new(&mut cx);
        cx.attach_child_pass(pass.draw_pass_id(), host.draw_pass_id(), Some(owner.id()));
        drop(owner);
        let reads = source.reads.get();
        for _ in 0..2 {
            refresh_shown_frames(&mut cx);
            assert_eq!(source.texture.borrow().readers(), 2, "a stale pass keeps its recorded picture");
            assert!(shown.borrow().listed, "the stale view stays listed");
            assert!(!cx.draw_lists[page_id].record_when_reached(), "the stale list stays unmarked");
        }
        assert_eq!(source.reads.get(), reads, "a stale pass does not request pictures");

        cx.attach_child_pass(pass.draw_pass_id(), host.draw_pass_id(), None);
        draw_page(&mut cx, false);
        refresh_shown_frames(&mut cx);
        assert_eq!(source.texture.borrow().readers(), 1, "the detached list releases its picture");
        assert!(!shown.borrow().listed, "the detached view leaves the refresh list");
        draw_page(&mut cx, true);
        assert_eq!(source.reads.get(), reads + 1, "reattachment alone makes draw_walk read the source");
        assert_eq!(source.texture.borrow().readers(), 2, "the new recording holds the picture");
        assert!(shown.borrow().listed, "the new recording lists the view again");
    }
}
