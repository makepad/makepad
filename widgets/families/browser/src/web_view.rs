//! One web-view API for OS-composited content and the engine host's textures.

use crate::{image::DrawImage, makepad_derive_widget::*, makepad_draw::*, textured::TexturedWebView, widget::*};
use crate::makepad_platform::native_layer::NativeLayerOperation;
use crate::makepad_platform::web_reach::{WebLoad, WebReach};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct WebViewAttachments {
    redraw: u64,
    passes: HashMap<DrawPassId, HashSet<DrawListId>>,
}

pub(crate) fn area_is_drawn(cx: &mut Cx, area: Area) -> bool {
    if !area.is_valid(cx) { return false; }
    let clip = area.clipped_rect(cx);
    if clip.size.x <= 0.0 || clip.size.y <= 0.0 { return false; }
    let Some(pass) = area.draw_list_id().and_then(|list| cx.draw_lists[list].draw_pass_id) else { return false };
    if cx.pass_attachment_is_stale(pass) { return false; }
    let redraw = cx.redraw_id;
    let cache = cx.global::<WebViewAttachments>();
    if cache.redraw != redraw {
        cache.redraw = redraw;
        cache.passes.clear();
    }
    if !cache.passes.contains_key(&pass) {
        let attached = cx.attached_draw_lists(pass);
        cx.global::<WebViewAttachments>().passes.insert(pass, attached);
    }
    area.is_attached(cx, &cx.get_global_ref::<WebViewAttachments>().unwrap().passes[&pass])
}

script_mod! {
    use mod.prelude.widgets_internal.*

    set_type_default() do #(DrawWebViewBg::script_shader(vm)){
        ..mod.draw.DrawColor
        border_radius: 0.0
        opacity: 1.0
        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.border_radius)
            sdf.fill(vec4(self.color.xyz, self.color.w * self.opacity))
            return sdf.result
        }
    }

    mod.widgets.WebViewBase = #(WebView::register_widget(vm))
    mod.widgets.WebView = set_type_default() do mod.widgets.WebViewBase{
        width: Fill
        height: Fill
        draw_bg +: {color: theme.color_bg_app}
        // The frame ring (and HAL texture aliases) already contain premultiplied
        // pixels. Keep their RGB intact; only coverage and opacity scale them.
        draw_image +: {
            pixel: fn() {
                let picture = self.get_color() * self.opacity
                if self.border_radius <= 0.0 { return picture }
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.border_radius)
                sdf.fill_keep_premul(picture)
                return sdf.result
            }
        }
        draw_placeholder +: {
            color: theme.color_label_outer
            text_style: theme.font_regular{font_size: 11}
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawWebViewBg {
    #[deref]
    draw_super: DrawColor,
    #[live]
    border_radius: f32,
    #[live(1.0)]
    opacity: f32,
}

/// Both realizations publish the same content and focus events.
#[derive(Clone, Debug, Default)]
pub enum WebViewAction {
    #[default]
    None,
    Realized(WebViewMode),
    Title(String),
    Url(String),
    Loading(bool),
    Nav { can_back: bool, can_forward: bool },
    FocusIn,
    FocusOut,
    Cursor(u32),
    Crashed(String),
    /// The page was to go to this address, which is outside its [`WebReach`]; it stays where it is.
    Refused(String),
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebViewMode {
    #[default]
    Pending,
    Composited,
    Textured,
    Unsupported,
}

#[derive(Clone, Debug, Default)]
pub struct WebViewState {
    pub mode: WebViewMode,
    pub title: String,
    pub url: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub error: Option<String>,
}

#[derive(Script, ScriptHook, Widget)]
pub struct WebView {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawWebViewBg,
    #[live]
    draw_image: DrawImage,
    #[live]
    draw_placeholder: DrawText,
    #[live]
    url: ArcStringMut,
    #[live]
    border_radius: f64,
    #[live(1.0)]
    opacity: f64,
    #[live]
    input_passthrough: bool,
    /// Use the capture/effects-compatible engine-host texture even when the
    /// OS supports compositing. Once textured, a page stays so until closed.
    #[live]
    prefer_textured: bool,
    #[visible]
    #[live(true)]
    visible: bool,
    #[rust]
    last_url: String,
    #[rust]
    layer: Option<NativeLayer>,
    #[rust]
    textured: TexturedWebView,
    #[rust]
    fallback: bool,
    #[rust]
    closed: bool,
    #[rust]
    focused: bool,
    #[rust]
    pending: Vec<NativeLayerOperation>,
    #[rust]
    reach: WebReach,
    #[rust]
    state: WebViewState,
}

impl WebView {
    fn use_textured(&mut self, cx: &mut Cx) {
        self.fallback = true;
        if let Some(layer) = self.layer.take() {
            cx.native_layer(layer.id()).close();
        }
        self.textured.open(cx, self.url.as_ref(), &self.reach);
        if !self.textured.is_open() {
            self.content_event(cx, NativeLayerEventKind::Realized(NativeLayerMode::Unsupported));
        }
        self.last_url = self.url.as_ref().to_owned();
        self.pending.retain(|op| !matches!(op, NativeLayerOperation::Navigate { .. }));
        if self.focused {
            self.textured.send(&NativeLayerOperation::Focus);
        }
    }

    fn sync_layer(&mut self, cx: &mut Cx) {
        if self.closed { return; }
        // Only the engine host keeps a page within its reach.
        if !self.fallback && (self.prefer_textured || self.reach != WebReach::Any || self.layer.as_ref().is_some_and(|layer| matches!(layer.mode(cx), NativeLayerMode::Unsupported))) {
            self.use_textured(cx);
        }
        if !self.fallback && self.layer.is_none() {
            self.layer = Some(cx.native_layer_new(NativeContent::Web { url: self.url.as_ref().to_owned() }));
            self.last_url = self.url.as_ref().to_owned();
        }
        if self.last_url != self.url.as_ref() {
            self.send(cx, NativeLayerOperation::Navigate { url: self.url.as_ref().to_owned(), replace: false });
            self.last_url = self.url.as_ref().to_owned();
        }
        let ready = self.textured.is_open() || self.layer.as_ref().is_some_and(|layer| !matches!(layer.mode(cx), NativeLayerMode::Pending));
        if ready {
            for op in std::mem::take(&mut self.pending) { self.send(cx, op); }
        }
    }

    fn send(&mut self, cx: &mut Cx, op: NativeLayerOperation) {
        if self.textured.is_open() {
            self.textured.send(&op);
        } else if let Some(layer) = &self.layer {
            if matches!(layer.mode(cx), NativeLayerMode::Pending | NativeLayerMode::Unsupported) {
                self.pending.push(op);
                return;
            }
            let mut layer = cx.native_layer(layer.id());
            match op {
                NativeLayerOperation::Navigate { url, replace } => layer.navigate(&url, replace),
                NativeLayerOperation::History(delta) => layer.history(delta),
                NativeLayerOperation::Reload => layer.reload(),
                NativeLayerOperation::Stop => layer.stop(),
                NativeLayerOperation::Focus => layer.focus(),
                NativeLayerOperation::Blur => layer.blur(),
                _ => {}
            }
        } else if !self.closed && !self.fallback {
            self.pending.push(op);
        }
    }

    fn content_event(&mut self, cx: &mut Cx, kind: NativeLayerEventKind) {
        match &kind {
            NativeLayerEventKind::Title(title) => self.state.title.clone_from(title),
            NativeLayerEventKind::Url(url) => {
                self.state.url.clone_from(url);
                self.url.set(url);
                self.last_url.clone_from(url);
            }
            NativeLayerEventKind::Loading(loading) => self.state.loading = *loading,
            NativeLayerEventKind::Nav { can_back, can_forward } => {
                self.state.can_go_back = *can_back;
                self.state.can_go_forward = *can_forward;
            }
            NativeLayerEventKind::Crashed(error) => self.state.error = Some(error.clone()),
            NativeLayerEventKind::Closed => {
                self.closed = true;
                // Nothing of this page is true of the next one, except why it went.
                self.state = WebViewState { error: self.state.error.take(), ..WebViewState::default() };
            }
            NativeLayerEventKind::FocusIn => {
                self.focused = true;
                cx.set_key_focus(self.draw_bg.area());
            }
            NativeLayerEventKind::FocusOut => {
                self.focused = false;
                if cx.has_key_focus(self.draw_bg.area()) { cx.set_key_focus(Area::Empty); }
            }
            _ => {}
        }
        let action = match kind {
            NativeLayerEventKind::Realized(mode) => {
                self.state.mode = match mode {
                    NativeLayerMode::Pending => WebViewMode::Pending,
                    NativeLayerMode::Composited => WebViewMode::Composited,
                    NativeLayerMode::Textured(_) => WebViewMode::Textured,
                    NativeLayerMode::Unsupported => WebViewMode::Unsupported,
                };
                WebViewAction::Realized(self.state.mode)
            }
            NativeLayerEventKind::Title(title) => WebViewAction::Title(title),
            NativeLayerEventKind::Url(url) => WebViewAction::Url(url),
            NativeLayerEventKind::Loading(loading) => WebViewAction::Loading(loading),
            NativeLayerEventKind::Nav { can_back, can_forward } => WebViewAction::Nav { can_back, can_forward },
            NativeLayerEventKind::FocusIn => WebViewAction::FocusIn,
            NativeLayerEventKind::FocusOut => WebViewAction::FocusOut,
            NativeLayerEventKind::Cursor(cursor) => WebViewAction::Cursor(cursor),
            NativeLayerEventKind::Crashed(error) => WebViewAction::Crashed(error),
            NativeLayerEventKind::Closed => WebViewAction::Closed,
        };
        cx.widget_action(self.uid, action);
    }

    /// The reach of a page is fixed when it opens: another one needs another page.
    fn set_reach(&mut self, cx: &mut Cx, reach: WebReach) {
        if self.reach != reach {
            if self.layer.is_some() || self.textured.is_open() { self.close(cx); }
            self.reach = reach;
        }
    }

    fn set_url_internal(&mut self, cx: &mut Cx, url: &str) {
        if !self.reach.allows(url, WebLoad::Page) {
            cx.widget_action(self.uid, WebViewAction::Refused(url.to_owned()));
            return;
        }
        if self.closed {
            self.closed = false;
            self.fallback = false;
        }
        self.url.set(url);
        self.state.error = None;
        self.last_url = url.to_owned();
        if self.layer.is_some() || self.textured.is_open() {
            self.send(cx, NativeLayerOperation::Navigate { url: url.to_owned(), replace: false });
        }
        self.redraw(cx);
    }

    fn set_visible_internal(&mut self, cx: &mut Cx, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            self.textured.set_hidden(!visible);
            if !visible { self.set_focus(cx, false); }
            self.redraw(cx);
        }
    }

    fn set_focus(&mut self, cx: &mut Cx, focus: bool) {
        let was_focused = self.focused;
        self.send(cx, if focus { NativeLayerOperation::Focus } else { NativeLayerOperation::Blur });
        if self.focused != focus {
            self.content_event(cx, if focus { NativeLayerEventKind::FocusIn } else { NativeLayerEventKind::FocusOut });
        }
        if self.textured.is_open() {
            if focus { self.show_ime(cx); } else if was_focused { cx.hide_text_ime(); }
        }
    }

    fn show_ime(&self, cx: &mut Cx) {
        let area = self.draw_bg.area();
        if area.is_valid(cx) && cx.has_key_focus(area) {
            // The current engine host exposes committed text input but no
            // caret rectangle. Anchor to the widget until it reports one.
            cx.show_text_ime_with_config(area, Rect { pos: dvec2(0.0, 0.0), size: area.rect(cx).size }, TextInputConfig::default());
        }
    }

    fn close(&mut self, cx: &mut Cx) {
        self.set_focus(cx, false);
        self.textured.close(cx);
        if let Some(layer) = self.layer.take() { cx.native_layer(layer.id()).close(); }
        self.pending.clear();
        self.closed = true;
        self.content_event(cx, NativeLayerEventKind::Closed);
        self.redraw(cx);
    }
}

impl Widget for WebView {
    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::Document;
        makepad_platform::a11y::set_string(&mut node.class, "WebView");
        makepad_platform::a11y::set_string(
            &mut node.name,
            if self.state.title.is_empty() { self.url.as_ref() } else { &self.state.title },
        );
        node.states.set(a11y_tree::States::BUSY, self.state.loading);
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if let Event::Shutdown = event {
            self.close(cx);
            return;
        }
        if let Event::NativeLayer(event) = event {
            if self.layer.as_ref().is_some_and(|layer| layer.id() == event.layer) {
                if matches!(event.kind, NativeLayerEventKind::Realized(NativeLayerMode::Unsupported)) {
                    self.use_textured(cx);
                } else {
                    self.content_event(cx, event.kind.clone());
                    if matches!(event.kind, NativeLayerEventKind::Closed) {
                        self.layer = None;
                    }
                }
                self.redraw(cx);
            }
        }
        if self.textured.handle_event(cx, event) {
            for kind in self.textured.events(&self.state) { self.content_event(cx, kind); }
            for url in self.textured.take_refused() { cx.widget_action(self.uid, WebViewAction::Refused(url)); }
            self.redraw(cx);
        }
        if matches!(event, Event::WindowGeomChange(_)) { self.redraw(cx); }
        if self.closed { return; }
        let area = self.draw_bg.area();
        let visible = self.visible && area_is_drawn(cx, area);
        self.textured.set_hidden(!visible);
        // Focus loss must reach the page even after it has been hidden or
        // switched to input passthrough.
        if self.focused && (!visible || self.input_passthrough) {
            self.set_focus(cx, false);
        }
        if !visible || self.input_passthrough { return; }
        let rect = area.rect(cx);
        let radius = self.border_radius.max(0.0).min(rect.size.x.min(rect.size.y) * 0.5);
        let hit = event.hits_with_options_and_test(cx, area, HitOptions::new(), |abs, clip, _| {
            if rect.size.x <= 0.0 || rect.size.y <= 0.0 || !clip.contains(abs) { return false; }
            let p = abs - rect.pos;
            let corner = dvec2(p.x.clamp(radius, rect.size.x - radius), p.y.clamp(radius, rect.size.y - radius));
            (p - corner).length() <= radius
        });
        match &hit {
            Hit::KeyFocus(_) => {
                // a focused page takes its own keys
                cx.set_key_focus_takes_text(area, true);
                self.set_focus(cx, true);
            }
            Hit::KeyFocusLost(_) => self.set_focus(cx, false),
            Hit::KeyDown(key) if key.key_code == KeyCode::Escape && self.textured.is_open() => {
                self.set_focus(cx, false);
                return;
            }
            Hit::FingerDown(_) if self.textured.is_open() => {
                cx.set_key_focus_from_user(area);
                self.set_focus(cx, true);
            }
            _ => {}
        }
        if self.textured.is_open() && area.is_valid(cx) {
            if let (Hit::FingerScroll(scroll), Event::Scroll(event)) = (&hit, event) {
                let mut scroll = scroll.clone();
                if event.handled_x.replace(true) { scroll.scroll.x = 0.0; }
                if event.handled_y.replace(true) { scroll.scroll.y = 0.0; }
                self.textured.forward_hit(cx, &Hit::FingerScroll(scroll), rect);
            } else {
                self.textured.forward_hit(cx, &hit, rect);
            }
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            self.textured.set_hidden(true);
            return DrawStep::done();
        }
        self.sync_layer(cx);
        self.draw_bg.border_radius = self.border_radius as f32;
        self.draw_bg.opacity = self.opacity as f32;
        let rect = self.draw_bg.draw_walk(cx, walk);
        if self.closed { return DrawStep::done(); }
        let style = NativeLayerStyle {
            radius: [self.border_radius; 4], opacity: self.opacity, input_passthrough: self.input_passthrough,
        };
        let mode = self.layer.as_ref().map_or(NativeLayerMode::Unsupported, |layer| layer.draw(cx, rect, style));
        if matches!(mode, NativeLayerMode::Unsupported) && !self.fallback {
            self.use_textured(cx);
        }
        self.textured.set_hidden(false);
        let dpi = cx.current_dpi_factor();
        let frame = if self.fallback {
            self.textured.frame(cx, rect.size, dpi)
        } else if let NativeLayerMode::Textured(texture) = mode {
            Some(crate::textured::WebFrame { texture, scale: vec2(1.0, 1.0) })
        } else { None };
        if let Some(frame) = frame {
            self.draw_image.border_radius = self.border_radius as f32;
            self.draw_image.opacity = self.opacity as f32;
            self.draw_image.image_scale = frame.scale;
            self.draw_image.draw_vars.set_texture(0, &frame.texture);
            self.draw_image.draw_abs(cx, rect);
        } else if self.fallback {
            let text = if self.textured.is_open() && self.state.error.is_none() { "Loading web view…" } else { "Web view not available on this platform" };
            self.draw_placeholder.draw_walk(cx, Walk::fixed(rect.size.x, rect.size.y).with_abs_pos(rect.pos), Align { x: 0.5, y: 0.5 }, text);
        }
        if !self.input_passthrough { cx.add_nav_stop(self.draw_bg.area(), NavRole::TextInput, Inset::default()); }
        if self.focused && self.textured.is_open() { self.show_ime(cx); }
        DrawStep::done()
    }
}

impl WebViewRef {
    pub fn navigate(&self, cx: &mut Cx, url: &str) {
        self.set_url(cx, url);
    }
    pub fn set_url(&self, cx: &mut Cx, url: &str) {
        if let Some(mut inner) = self.borrow_mut() { inner.set_url_internal(cx, url); }
    }
    /// [`Self::set_url`] for a page that stays within `reach`: none of its documents, redirects, new
    /// windows and requests goes elsewhere. Later addresses are held to the same reach.
    pub fn set_url_within(&self, cx: &mut Cx, url: &str, reach: WebReach) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_reach(cx, reach);
            inner.set_url_internal(cx, url);
        }
    }
    pub fn set_visible(&self, cx: &mut Cx, visible: bool) {
        if let Some(mut inner) = self.borrow_mut() { inner.set_visible_internal(cx, visible); }
    }
    pub fn state(&self) -> WebViewState {
        self.borrow().map(|inner| inner.state.clone()).unwrap_or_default()
    }
    pub fn history(&self, cx: &mut Cx, delta: i32) {
        if let Some(mut inner) = self.borrow_mut() { inner.send(cx, NativeLayerOperation::History(delta)); }
    }
    pub fn reload(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() { inner.send(cx, NativeLayerOperation::Reload); }
    }
    pub fn stop(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() { inner.send(cx, NativeLayerOperation::Stop); }
    }
    pub fn focus(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() { inner.set_focus(cx, true); }
    }
    pub fn blur(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() { inner.set_focus(cx, false); }
    }
    pub fn close(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() { inner.close(cx); }
    }
}

#[cfg(test)]
mod g1_guard_tests {
    use super::*;
    use crate::{widget_async::with_isolate, CxSplashVmExt, HostGrants, WindowFamilies};

    #[test]
    fn a_closed_view_says_nothing_of_its_last_page_and_a_bound_one_goes_nowhere_else() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| makepad_widgets_core::script_mod_with(vm, WindowFamilies::default(), &[crate::browser_mod]));
        let root = cx.with_vm(|vm| {
            let v = crate::script_eval!(vm, {use mod.widgets.* View{web := WebView{}}});
            WidgetRef::script_from_value(vm, v)
        });
        let web = root.child(id!(web)).as_web_view();
        web.set_url_within(&mut cx, "https://example.com/", WebReach::Public);
        {
            let mut inner = web.borrow_mut().unwrap();
            inner.content_event(&mut cx, NativeLayerEventKind::Realized(NativeLayerMode::Composited));
            inner.content_event(&mut cx, NativeLayerEventKind::Url("https://example.com/second".into()));
            inner.content_event(&mut cx, NativeLayerEventKind::Title("Second".into()));
        }
        let state = web.state();
        assert_eq!((state.url.as_str(), state.mode), ("https://example.com/second", WebViewMode::Composited));
        let refused = |cx: &mut Cx, url: &str| {
            let actions = cx.capture_actions(|cx| web.set_url(cx, url));
            let refused = actions.filter_widget_actions(web.widget_uid()).any(|action| matches!(action.cast(), WebViewAction::Refused(at) if at == url));
            refused
        };
        assert!(refused(&mut cx, "http://127.0.0.1:8124/") && !refused(&mut cx, "https://example.org/"));
        assert_eq!(web.borrow().unwrap().url.as_ref(), "https://example.org/");
        web.close(&mut cx);
        let state = web.state();
        assert_eq!((state.url.as_str(), state.title.as_str(), state.mode), ("", "", WebViewMode::Pending));
    }

    #[test]
    fn web_view_and_native_app_view_blocked_in_default_isolate_and_allowed_when_granted() {
        const URL: &str = "https://example.invalid/";
        const BODY: &str = r#"flow: Down
            web := WebView{ width: 80 height: 30 url: "https://example.invalid/" }
            app := NativeAppView{ width: 80 height: 30 app: "wl.foot" }"#;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| makepad_widgets_core::script_mod_with(vm, WindowFamilies::default(), &[crate::browser_mod]));
        cx.global::<crate::widget_hooks::IsolateFamilies>().0.push(crate::browser_mod);
        let window = WindowHandle::new(&mut cx);
        let pass = DrawPass::new(&mut cx);
        window.set_pass(&mut cx, &pass);
        pass.set_size(&mut cx, dvec2(100., 80.));
        let mut list = DrawList2d::new(&mut cx);
        let mut draw = |cx: &mut Cx, root: &WidgetRef, allowed: bool| {
            let _ = cx.take_platform_ops();
            {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(cx, &event);
                let mut cx = Cx2d::new(&mut draw);
                cx.begin_pass(&pass, None);
                list.begin_always(&mut cx);
                cx.begin_root_turtle(dvec2(100., 80.), Layout::flow_down());
                root.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fixed(100., 80.));
                cx.end_pass_sized_turtle();
                list.end(&mut cx);
                cx.end_pass(&pass);
            }
            let web_ref = root.child(id!(web));
            let web = web_ref.borrow::<WebView>().expect("the WebView must be mounted");
            assert!(web.area().is_valid(cx), "WebView drew a real area");
            assert!(root.child(id!(app)).area().is_valid(cx), "NativeAppView drew a real area");
            assert!(!web.textured.is_open(), "headless draw must never open a browser backend");
            assert!(!web.textured.was_attempted(), "headless draw must never attempt to open the textured browser backend");
            let ops = cx.take_platform_ops();
            if allowed {
                let layer = web.layer.as_ref().expect("granted WebView retained its window layer");
                assert_eq!(layer.mode(cx), NativeLayerMode::Pending, "granted WebView awaits realization");
                assert!(ops.iter().any(|op| matches!(op, CxOsOp::NativeLayerCreate { id, content: NativeContent::Web { url } }
                    if *id == layer.id() && url == URL)), "WebView requested its native layer");
                let app_id = ops.iter().find_map(|op| match op {
                    CxOsOp::NativeLayerCreate { id, content: NativeContent::WaylandApp { app } } if app == "wl.foot" => Some(*id),
                    _ => None,
                }).expect("granted NativeAppView requested its app layer");
                assert!(ops.iter().any(|op| matches!(op, CxOsOp::NativeLayerOp { id, op: NativeLayerOperation::Size { .. } }
                    if *id == app_id)), "NativeAppView sized its own layer");
            } else {
                assert_eq!(web.state.mode, WebViewMode::Unsupported, "denied WebView reported unsupported");
                assert!(!ops.iter().any(|op| matches!(op, CxOsOp::NativeLayerCreate { .. } | CxOsOp::NativeLayerOp { .. })),
                    "ungranted draw must enqueue no native layer creations or operations");
            }
        };

        for allowed in [false, true] {
            let vm_id = if allowed { cx.alloc_splash_vm_with_grants(HostGrants::NATIVE_LAYERS, None) } else { cx.alloc_splash_vm() };
            with_isolate(&mut cx, vm_id, |cx| {
                let root = cx.with_vm(|vm| {
                    let v = crate::script_eval!(vm, {use mod.prelude.widgets.* View{
                        flow: Down
                        web := WebView{width: 80 height: 30 url: "https://example.invalid/"}
                        app := NativeAppView{width: 80 height: 30 app: "wl.foot"}
                    }});
                    WidgetRef::script_from_value(vm, v)
                });
                if !allowed {
                    let mut textured = TexturedWebView::default();
                    textured.open(cx, URL, &WebReach::Any);
                    assert!(!textured.is_open(), "direct textured open was denied");
                    assert!(!textured.was_attempted(), "ungranted textured open must stop before accessing the browser host");
                }
                draw(cx, &root, allowed);
            });
            cx.free_splash_vm(vm_id);
        }

        let splash = cx.with_vm(|vm| {
            let v = crate::script_eval!(vm, {use mod.widgets.* Splash{}});
            WidgetRef::script_from_value(vm, v)
        });
        splash.set_text(&mut cx, BODY);
        draw(&mut cx, &splash, false);
    }
}
