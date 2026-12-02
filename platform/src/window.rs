use crate::{
    cx::Cx,
    cx_api::CxOsOp,
    draw_pass::{CxDrawPassParent, DrawPass, DrawPassId},
    event::{SafeAreaInsets, VirtualKeyboardEvent, WindowGeom},
    id_pool::*,
    makepad_error_log::*,
    makepad_math::*,
    //makepad_live_id::*,
    makepad_script::*,
    screen::{sanitize_window_geom, DEFAULT_WINDOW_SIZE},
    script::{vm::*, HostGrants},
};

#[cfg(any(target_arch = "wasm32", test))]
use crate::event::{Event, WindowGeomChangeEvent};

pub struct WindowHandle(PoolId);

#[derive(Clone, Debug, PartialEq, Copy)]
pub struct WindowId(pub usize, pub u64);

/// A corner of a screen's work area, inside the menu bar, Dock and taskbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum ScreenCorner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ScreenCorner {
    /// Where the desktop shows passing notices.
    pub fn desktop_default() -> Self {
        if cfg!(target_os = "windows") { Self::BottomRight } else { Self::TopRight }
    }
}

/// Places a notice inside a corner of the primary screen's work area, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoticePlace {
    pub corner: ScreenCorner,
    pub size: Vec2d,
    pub margin: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum WindowBackdrop {
    #[default]
    None,
    Auto,
    Mica,
    Acrylic,
    Vibrancy,
    Blur,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum MacosWindowKind {
    #[default]
    Standard,
    FloatingPanel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum MacosWindowChrome {
    #[default]
    Titled,
    Borderless,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum MacosWindowLevel {
    #[default]
    Normal,
    Floating,
    StatusBar,
}

/// The decoration mode a Wayland toplevel asks the compositor to use.
///
/// `ServerSide` requests compositor decorations, but the compositor may select
/// client-side mode instead. `ClientSide` explicitly uses Makepad's frame. If
/// xdg-decoration is unavailable, Makepad always uses client-side decorations.
/// `MAKEPAD_WAYLAND_DECORATION=client|server` can override it for all windows
/// in a process. `--wayland-decoration=client|server` is also recognized when
/// the application's own argument parser accepts framework arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Script, ScriptHook, Default)]
pub enum WaylandDecorationPreference {
    #[default]
    ServerSide,
    ClientSide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Script)]
pub struct MacosWindowConfig {
    #[live]
    pub kind: MacosWindowKind,
    #[live]
    pub chrome: MacosWindowChrome,
    #[live]
    pub level: MacosWindowLevel,
    #[live]
    pub non_activating: bool,
    #[live]
    pub closable: bool,
    #[live]
    pub miniaturizable: bool,
    #[live]
    pub resizable: bool,
    #[live]
    pub join_all_spaces: bool,
    #[live]
    pub full_screen_auxiliary: bool,
    #[live]
    pub becomes_key_only_if_needed: bool,
}

impl Default for MacosWindowConfig {
    fn default() -> Self {
        Self {
            kind: MacosWindowKind::Standard,
            chrome: MacosWindowChrome::Titled,
            level: MacosWindowLevel::Normal,
            non_activating: false,
            closable: true,
            miniaturizable: true,
            resizable: true,
            join_all_spaces: false,
            full_screen_auxiliary: false,
            becomes_key_only_if_needed: false,
        }
    }
}

impl MacosWindowConfig {
    pub fn floating_panel() -> Self {
        Self {
            kind: MacosWindowKind::FloatingPanel,
            chrome: MacosWindowChrome::Titled,
            level: MacosWindowLevel::Floating,
            non_activating: true,
            closable: true,
            miniaturizable: false,
            resizable: false,
            join_all_spaces: true,
            full_screen_auxiliary: true,
            becomes_key_only_if_needed: false,
        }
    }

    pub fn normalized(self) -> Self {
        self
    }
}

impl ScriptHook for MacosWindowConfig {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) {
        if self.kind != MacosWindowKind::FloatingPanel {
            return;
        }

        let mut has_level = false;
        let mut has_non_activating = false;
        let mut has_miniaturizable = false;
        let mut has_resizable = false;
        let mut has_join_all_spaces = false;
        let mut has_full_screen_auxiliary = false;

        if let Some(obj) = value.as_object() {
            for entry in vm.heap().map_entries(obj) {
                let key = entry.key;
                match key.as_id() {
                    Some(id!(level)) => has_level = true,
                    Some(id!(non_activating)) => has_non_activating = true,
                    Some(id!(miniaturizable)) => has_miniaturizable = true,
                    Some(id!(resizable)) => has_resizable = true,
                    Some(id!(join_all_spaces)) => has_join_all_spaces = true,
                    Some(id!(full_screen_auxiliary)) => has_full_screen_auxiliary = true,
                    _ => {}
                }
            }
        }

        if !has_level {
            self.level = MacosWindowLevel::Floating;
        }
        if !has_non_activating {
            self.non_activating = true;
        }
        if !has_miniaturizable {
            self.miniaturizable = false;
        }
        if !has_resizable {
            self.resizable = false;
        }
        if !has_join_all_spaces {
            self.join_all_spaces = true;
        }
        if !has_full_screen_auxiliary {
            self.full_screen_auxiliary = true;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowVisuals {
    pub transparent: bool,
    pub backdrop: WindowBackdrop,
    pub backdrop_intensity: f32,
}

impl Default for WindowVisuals {
    fn default() -> Self {
        Self {
            transparent: false,
            backdrop: WindowBackdrop::None,
            backdrop_intensity: 1.0,
        }
    }
}

impl WindowVisuals {
    pub fn normalized(mut self) -> Self {
        self.backdrop_intensity = self.backdrop_intensity.clamp(0.0, 1.0);
        self
    }
}

impl WindowId {
    pub fn id(&self) -> usize {
        self.0
    }
}

impl WindowHandle {
    pub fn window_id(&self) -> WindowId {
        WindowId(self.0.id, self.0.generation)
    }
}

#[derive(Default)]
pub struct CxWindowPool(IdPool<CxWindow>);
impl CxWindowPool {
    fn alloc(&mut self) -> WindowHandle {
        let window = WindowHandle(self.0.alloc());
        let id = window.window_id();
        self[id] = CxWindow::default();
        window
    }

    pub fn len(&self) -> usize {
        self.0.pool.len()
    }

    /// The window under a HOST pointer position (native points), and that
    /// window's origin in the same points. Compared in native points: a
    /// window with a `dpi_override` lays out in points of its own, and its
    /// stored size is in those.
    pub fn window_id_contains(&self, pos: Vec2d) -> (WindowId, Vec2d) {
        for (index, item) in self.0.pool.iter().enumerate() {
            let window = &item.item;
            // Position is already in native points; only the in-window size is scaled by
            // native_window_geom_to_layout (including for host-supplied geometry).
            let position = window.window_geom.position;
            let size = window.layout_vec2d_to_native_points(window.window_geom.inner_size);
            if pos.x >= position.x
                && pos.y >= position.y
                && pos.x <= position.x + size.x
                && pos.y <= position.y + size.y
            {
                return (WindowId(index, item.generation), position);
            }
        }
        let first = &self.0.pool[0];
        return (
            WindowId(0, first.generation),
            first.item.window_geom.position,
        );
    }

    /// Every allocated window slot, as a generation-correct `WindowId`.
    /// Callers usually want to skip the ones whose `is_created` is false.
    pub fn id_iter(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.0
            .pool
            .iter()
            .enumerate()
            .map(|(index, item)| WindowId(index, item.generation))
    }

    /// Returns physical slot zero with its current generation, if it exists.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn current_id_zero(&self) -> Option<WindowId> {
        self.id_iter().next()
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn web_resize_window_geom(
        &mut self,
        cached_native_geom: &mut WindowGeom,
        cached_window_zero_geom: &mut WindowGeom,
        new_native_geom: WindowGeom,
    ) -> Option<WindowGeomChangeEvent> {
        *cached_native_geom = new_native_geom.clone();
        let Some(window_id) = self.current_id_zero() else {
            *cached_window_zero_geom = new_native_geom;
            return None;
        };

        let window = &mut self[window_id];
        let old_geom = window.window_geom.clone();
        window.os_dpi_factor = Some(new_native_geom.dpi_factor);
        let new_geom = window.native_window_geom_to_layout(new_native_geom);
        if old_geom == new_geom {
            return None;
        }

        *cached_window_zero_geom = new_geom.clone();
        window.window_geom = new_geom.clone();
        Some(WindowGeomChangeEvent {
            window_id,
            old_geom,
            new_geom,
        })
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn web_create_window_geom(
        &mut self,
        window_id: WindowId,
        cached_native_geom: &WindowGeom,
        cached_window_zero_geom: &mut WindowGeom,
    ) -> crate::event::WindowGeomChangeEvent {
        let window = &mut self[window_id];
        window.os_dpi_factor = Some(cached_native_geom.dpi_factor);
        let new_geom = window.native_window_geom_to_layout(cached_native_geom.clone());
        window.window_geom = new_geom.clone();
        if window_id.0 == 0 {
            *cached_window_zero_geom = new_geom.clone();
        }
        WindowGeomChangeEvent {
            window_id,
            old_geom: new_geom.clone(),
            new_geom,
        }
    }

    pub fn is_valid(&self, v: WindowId) -> bool {
        if v.0 < self.0.pool.len() {
            if self.0.pool[v.0].generation == v.1 {
                return true;
            }
        }
        false
    }

    pub fn id_zero() -> WindowId {
        WindowId(0, 0)
    }

    pub fn from_usize(v: usize) -> WindowId {
        WindowId(v, 0)
    }
}

#[cfg(any(target_arch = "wasm32", test))]
impl Cx {
    pub(crate) fn call_window_zero_focus_event(&mut self, focused: bool) {
        let window_id = self
            .windows
            .current_id_zero()
            .unwrap_or_else(CxWindowPool::id_zero);
        let event = if focused {
            Event::WindowGotFocus(window_id)
        } else {
            Event::WindowLostFocus(window_id)
        };
        self.call_event_handler(&event);
    }
}

impl std::ops::Index<WindowId> for CxWindowPool {
    type Output = CxWindow;
    fn index(&self, index: WindowId) -> &Self::Output {
        let d = &self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Window id generation wrong {} {} {}",
                index.0, d.generation, index.1
            )
        }
        &d.item
    }
}

impl std::ops::IndexMut<WindowId> for CxWindowPool {
    fn index_mut(&mut self, index: WindowId) -> &mut Self::Output {
        let d = &mut self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Window id generation wrong {} {} {}",
                index.0, d.generation, index.1
            )
        }
        &mut d.item
    }
}

impl ScriptHook for WindowHandle {}
impl ScriptNew for WindowHandle {
    fn script_new(vm: &mut ScriptVm) -> Self {
        Self::new(vm.cx_mut())
    }
}
impl ScriptApply for WindowHandle {
    fn script_apply(
        &mut self,
        _vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
    }
}

/// Linux desktops match a window to its `.desktop` file by app id, and packagers
/// name that file after the binary, so that's the best default we have.
pub(crate) fn default_app_id() -> String {
    std::env::args_os()
        .next()
        .as_ref()
        .and_then(|arg0| std::path::Path::new(arg0).file_name())
        .and_then(|name| name.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "Makepad".to_string())
}

/// The lane a test instance runs for (`MAKEPAD_TEST_LANE`, set by devhub for every lane run).
pub fn test_lane() -> Option<&'static str> {
    static LANE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LANE.get_or_init(|| {
        let lane: String = std::env::var("MAKEPAD_TEST_LANE").ok()?.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).take(48).collect();
        (!lane.is_empty()).then_some(lane)
    })
    .as_deref()
}

/// A window's title as people see it: a lane's test instance says so first (`TEST: lane <name>`,
/// in the OS title and the app-drawn caption alike), an agent's `--remote` run says so last.
pub fn badge_window_title(title: String) -> String {
    let title = match test_lane() {
        Some(lane) => {
            let badge = format!("TEST: lane {lane} · ");
            if title.starts_with(&badge) { title } else { format!("{badge}{title}") }
        }
        None => title,
    };
    crate::remote::tag_window_title(title)
}

impl WindowHandle {
    pub fn new(cx: &mut Cx) -> Self {
        let window = cx.windows.alloc();
        let cxwindow = &mut cx.windows[window.window_id()];
        cxwindow.create_title = crate::window::badge_window_title("Makepad".to_string());
        cxwindow.create_app_id = default_app_id();
        if cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            cx.platform_ops.push_back(CxOsOp::CreateWindow(window.window_id()));
        }
        window
    }

    /// Cancels the create queued by [`Self::new`] while leaving the stable
    /// window slot available for an explicit later `CreateWindow`.
    ///
    /// This only affects a surface that has not been created yet and never
    /// closes an existing native window.
    pub fn cancel_initial_create(&self, cx: &mut Cx) -> bool {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return false;
        }
        let window_id = self.window_id();
        if cx.windows[window_id].is_created {
            return false;
        }
        let old_len = cx.platform_ops.len();
        cx.platform_ops
            .retain(|op| !matches!(op, CxOsOp::CreateWindow(id) if *id == window_id));
        cx.platform_ops.len() != old_len
    }

    /// Creates a popup window that must be explicitly closed by the app.
    ///
    /// The framework sends `Event::PopupDismissed` when the popup should be
    /// dismissed (outside click, focus loss, Escape). The app must handle that
    /// event and call `close()` on the window handle. The popup is **not**
    /// auto-closed by the framework.
    pub fn new_popup(cx: &mut Cx, parent: WindowId, position: Vec2d, size: Vec2d) -> Self {
        let window = cx.windows.alloc();
        let window_id = window.window_id();
        let grab_keyboard = {
            let cxwindow = &mut cx.windows[window_id];
            cxwindow.create_title = "Makepad Popup".to_string();
            cxwindow.create_inner_size = Some(size);
            cxwindow.create_position = Some(position);
            cxwindow.create_app_id = default_app_id();
            cxwindow.is_popup = true;
            cxwindow.popup_parent = Some(parent);
            cxwindow.popup_position = Some(position);
            cxwindow.popup_size = Some(size);
            cxwindow.popup_grab_keyboard
        };
        if cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            cx.platform_ops.push_back(CxOsOp::CreatePopupWindow {
                window_id,
                parent_window_id: parent,
                position,
                size,
                grab_keyboard,
            });
        }
        window
    }
}

#[derive(Script)]
pub struct ScriptWindowHandle {
    #[rust(WindowHandle::new(vm.cx_mut()))]
    pub handle: WindowHandle,
    #[live]
    pub title: String,
    /// Wayland `app_id` and X11 WM_CLASS; must match the installed `.desktop`
    /// file's basename or desktops can't find the app's icon. Defaults to argv[0].
    #[live]
    pub app_id: String,
    #[live]
    pub inner_size: Option<Vec2d>,
    #[live]
    pub position: Option<Vec2d>,
    #[live]
    pub kind_id: usize,
    #[live]
    pub dpi_override: Option<f64>,
    #[live]
    pub topmost: bool,
    #[live]
    pub transparent: bool,
    #[live(WindowBackdrop::None)]
    pub backdrop: WindowBackdrop,
    #[live(1.0)]
    pub backdrop_intensity: f32,
    #[live(MacosWindowConfig::default())]
    pub macos: MacosWindowConfig,
    /// A tray app's dropdown (`WindowHandle::configure_dropdown`); give it `create_on_start: false`
    /// on the `Window` and show it with `show_at_tray`.
    #[live]
    pub dropdown: bool,
    /// A notice window. Set `create_on_start: false` and show it with `show_notice`.
    #[live]
    pub notice: bool,
    /// Wayland only. Server-side decorations are requested by default; set
    /// this to `ClientSide` to explicitly use Makepad's window frame.
    #[live(WaylandDecorationPreference::ServerSide)]
    pub wayland_decorations: WaylandDecorationPreference,
    /// Optionally override the caption bar height.
    /// * If `None` (the default), the caption bar's height is based on a system-calculated height
    ///   derived from window chrome button geometry, which will make the window chrome buttons
    ///   nicely vertically centered within the caption bar on all platforms.
    /// * If `Some(value)`, the caption bar height is overridden with the specified fixed value.
    #[live]
    pub caption_bar_height_override: Option<f64>,
}

impl std::ops::Deref for ScriptWindowHandle {
    type Target = WindowHandle;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl ScriptHook for ScriptWindowHandle {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        _value: ScriptValue,
    ) {
        let cx = vm.host.cx_mut();
        let window_id = self.handle.window_id();
        if !self.title.is_empty() {
            self.handle.set_title(cx, self.title.clone());
        }
        if !self.app_id.is_empty() {
            cx.windows[window_id].create_app_id = self.app_id.clone();
        }
        if self.inner_size.is_some() {
            cx.windows[window_id].create_inner_size = self.inner_size;
        }
        if self.position.is_some() {
            cx.windows[window_id].create_position = self.position;
        }
        cx.windows[window_id].kind_id = self.kind_id;
        // `--window WxH@scale` sizes the first window before it exists, so its
        // first frame is already at the capture size. The native size here
        // assumes a display at scale 1; backends that know the display's
        // scale before creating the window (macOS) divide it out.
        if !cx.windows[window_id].is_created {
            if let Some(launch) = crate::remote::app_clock::launch_window_for(window_id.id()) {
                let (width, height) = launch.native_size(1.0);
                cx.windows[window_id].create_inner_size = Some(dvec2(width, height));
                self.dpi_override = Some(launch.scale);
            }
        }
        if self.dpi_override.is_some() {
            cx.windows[window_id].dpi_override = self.dpi_override;
        }
        let visuals = WindowVisuals {
            transparent: self.transparent,
            backdrop: self.backdrop,
            backdrop_intensity: self.backdrop_intensity,
        }
        .normalized();
        let macos = self.macos.normalized();
        cx.windows[window_id].macos = macos;
        if !cx.windows[window_id].is_created {
            cx.windows[window_id].dropdown = self.dropdown;
            if cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
                cx.windows[window_id].notice = self.notice;
            }
        }
        if !cx.windows[window_id].is_created {
            cx.windows[window_id].wayland_decorations = self.wayland_decorations;
        }
        if cx.windows[window_id].window_visuals() != visuals {
            cx.windows[window_id].transparent = visuals.transparent;
            cx.windows[window_id].backdrop = visuals.backdrop;
            cx.windows[window_id].backdrop_intensity = visuals.backdrop_intensity;
            if cx.windows[window_id].is_created && cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
                cx.push_unique_platform_op(CxOsOp::SetWindowVisuals(window_id, visuals));
            }
        }
        if self.topmost
            && !(matches!(cx.os_type(), crate::cx::OsType::Macos)
                && macos.level != MacosWindowLevel::Normal)
        {
            self.handle.set_topmost(cx, self.topmost);
        }
    }
}

impl WindowHandle {
    pub fn set_title(&self, cx: &mut Cx, title: String) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        let title = crate::window::badge_window_title(title);
        let window_id = self.window_id();
        if cx.windows[window_id].create_title == title {
            return;
        }
        cx.windows[window_id].create_title = title.clone();
        if cx.windows[window_id].is_created {
            cx.push_unique_platform_op(CxOsOp::SetWindowTitle(window_id, title));
        }
    }

    pub fn set_pass(&self, cx: &mut Cx, pass: &DrawPass) {
        cx.windows[self.window_id()].main_pass_id = Some(pass.draw_pass_id());
        cx.passes[pass.draw_pass_id()].parent = CxDrawPassParent::Window(self.window_id());
    }
    /// Startup-only: seeds what `CxOsOp::CreateWindow` builds the native window from.
    ///
    /// `is_fullscreen` creates the window fullscreen on every desktop backend (the same window
    /// state as `fullscreen()`). See `WindowRef::configure_window` for the full contract.
    pub fn configure_window(
        &mut self,
        cx: &mut Cx,
        inner_size: Vec2d,
        position: Vec2d,
        is_fullscreen: bool,
        title: String,
    ) {
        let window = &mut cx.windows[self.window_id()];
        window.create_title = crate::window::badge_window_title(title);
        window.create_position = Some(position);
        window.create_inner_size = Some(inner_size);
        window.is_fullscreen = is_fullscreen;
    }
    /// Makes this (not yet created) window a tray app's dropdown: borderless, not resizable,
    /// above the other windows, without a Dock / taskbar entry of its own. It is not created at
    /// start (`create_on_start: false` on a `Window`): `show_at_tray` creates it on first use.
    /// When it loses the focus (a click anywhere else) the app gets `Event::PopupDismissed`
    /// for it and hides it (`set_visible(cx, false)`); Esc is the app's to handle too.
    pub fn configure_dropdown(&mut self, cx: &mut Cx) {
        let window = &mut cx.windows[self.window_id()];
        if !window.is_created {
            window.dropdown = true;
        }
    }

    /// Configures a borderless window that can receive clicks without taking focus.
    /// Set `create_on_start: false` to defer creation until its first notice.
    pub fn configure_notice(&mut self, cx: &mut Cx) {
        if cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) && !cx.windows[self.window_id()].is_created {
            cx.windows[self.window_id()].notice = true;
        }
    }

    /// Shows or repositions the notice without activating the app. Hide it with
    /// `set_visible(cx, false)`. Requires a desktop that supports notice windows.
    pub fn show_notice(&mut self, cx: &mut Cx, place: NoticePlace) {
        if cx.desktop_has_notice_windows() {
            self.queue_notice(cx, place);
        }
    }

    fn queue_notice(&self, cx: &mut Cx, place: NoticePlace) {
        let id = self.window_id();
        if cx.windows[id].notice && cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            self.queue_placed_window(cx, place.size, CxOsOp::ShowWindowNotice(id, place));
        }
    }

    /// Shows dropdown window (`configure_dropdown`) at tray `tray`'s icon, `size` points large:
    /// under the macOS status item, next to the Windows notification icon, fitted into that
    /// screen's visible area, in front and with the focus. Again while it shows (a new size)
    /// re-places it. Creates the window the first time. Where the desktop has no tray
    /// (`Cx::has_tray` false) it shows the window where the window system puts it.
    pub fn show_at_tray(&mut self, cx: &mut Cx, tray: LiveId, size: Vec2d) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.queue_placed_window(cx, size, CxOsOp::ShowWindowAtTray(self.window_id(), tray, size));
    }

    fn queue_placed_window(&self, cx: &mut Cx, size: Vec2d, op: CxOsOp) {
        let id = self.window_id();
        if !cx.windows[id].is_created && !cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CreateWindow(w) if *w == id)) {
            cx.windows[id].create_inner_size = Some(size);
            cx.platform_ops.push_back(CxOsOp::CreateWindow(id));
        }
        self.queue_visibility(cx, op);
    }

    fn queue_visibility(&self, cx: &mut Cx, op: CxOsOp) {
        let id = self.window_id();
        cx.platform_ops.retain(|queued| !matches!(queued, CxOsOp::HideWindow(w) | CxOsOp::ShowWindow(w)
            | CxOsOp::ShowWindowAtTray(w, ..) | CxOsOp::ShowWindowNotice(w, ..) if *w == id));
        cx.platform_ops.push_back(op);
    }

    pub fn configure_macos_window(&mut self, cx: &mut Cx, config: MacosWindowConfig) {
        cx.windows[self.window_id()].macos = config.normalized();
    }

    /// Selects the decoration mode requested when a Wayland window is created.
    /// This has no effect after the native window has been created.
    pub fn configure_wayland_decorations(
        &mut self,
        cx: &mut Cx,
        preference: WaylandDecorationPreference,
    ) {
        let window = &mut cx.windows[self.window_id()];
        if !window.is_created {
            window.wayland_decorations = preference;
        }
    }
    pub fn get_inner_size(&self, cx: &Cx) -> Vec2d {
        cx.windows[self.window_id()].get_inner_size()
    }

    /// The window's top-left corner, in the space [`Self::reposition`] accepts: physical
    /// screen pixels on Windows and X11, points on macOS. Never scaled by the DPI factor.
    pub fn get_position(&self, cx: &Cx) -> Vec2d {
        cx.windows[self.window_id()].get_position()
    }

    pub fn is_popup(&self, cx: &Cx) -> bool {
        cx.windows[self.window_id()].is_popup
    }

    pub fn set_kind_id(&mut self, cx: &mut Cx, kind_id: usize) {
        cx.windows[self.window_id()].kind_id = kind_id;
    }

    pub fn minimize(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::MinimizeWindow(self.window_id()));
    }

    pub fn maximize(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::MaximizeWindow(self.window_id()));
    }

    pub fn fullscreen(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::FullscreenWindow(self.window_id()));
    }

    pub fn normal(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::NormalizeWindow(self.window_id()));
    }

    /// A double click on the window's caption makes it fullscreen (`true`) or maximises it
    /// (`false`, the default); see `CxWindow::double_click_fullscreen`.
    pub fn set_double_click_fullscreen(&self, cx: &mut Cx, on: bool) {
        cx.windows[self.window_id()].double_click_fullscreen = on;
    }

    pub fn can_fullscreen(&mut self, cx: &mut Cx) -> bool {
        cx.windows[self.window_id()].window_geom.can_fullscreen
    }

    pub fn is_fullscreen(&self, cx: &Cx) -> bool {
        cx.windows[self.window_id()].window_geom.is_fullscreen
    }

    pub fn is_maximized(&self, cx: &Cx) -> bool {
        cx.windows[self.window_id()].window_geom.is_maximized
    }

    /// Whether this window is using Makepad-drawn decorations: Wayland
    /// client-side decorations, or an X11 window created after
    /// `Cx::set_linux_custom_window_chrome(true)`.
    pub fn uses_wayland_client_side_decorations(&self, cx: &Cx) -> bool {
        cx.windows[self.window_id()].uses_client_side_decorations
    }

    /// Whether this Wayland window is in true compositor fullscreen, as
    /// `is_fullscreen` reports too (a maximized window is `is_maximized`).
    pub fn is_wayland_fullscreen(&self, cx: &Cx) -> bool {
        cx.windows[self.window_id()].wayland_is_fullscreen
    }

    pub fn xr_is_presenting(&mut self, cx: &mut Cx) -> bool {
        cx.windows[self.window_id()].window_geom.xr_is_presenting
    }

    pub fn is_topmost(&mut self, cx: &mut Cx) -> bool {
        cx.windows[self.window_id()].window_geom.is_topmost
    }

    pub fn set_topmost(&mut self, cx: &mut Cx, set_topmost: bool) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::SetTopmost(self.window_id(), set_topmost));
    }

    /// Windows only: a maximized window normally keeps a border/titlebar
    /// strip so its client area matches the monitor work area. Setting this
    /// drops that strip while maximized instead, so the window reads as a
    /// clean fullscreen picture (a projector output, say) rather than a
    /// decorated window pinned to the screen. Other backends ignore it.
    pub fn set_chromeless_when_maximized(&mut self, cx: &mut Cx, chromeless: bool) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::SetChromelessWhenMaximized(
            self.window_id(),
            chromeless,
        ));
    }

    pub fn set_window_visuals(&mut self, cx: &mut Cx, visuals: WindowVisuals) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        let visuals = visuals.normalized();
        let window_id = self.window_id();
        if cx.windows[window_id].window_visuals() != visuals {
            cx.windows[window_id].transparent = visuals.transparent;
            cx.windows[window_id].backdrop = visuals.backdrop;
            cx.windows[window_id].backdrop_intensity = visuals.backdrop_intensity;
            if cx.windows[window_id].is_created {
                cx.push_unique_platform_op(CxOsOp::SetWindowVisuals(window_id, visuals));
            }
        }
    }

    pub fn set_transparent(&mut self, cx: &mut Cx, transparent: bool) {
        let mut visuals = cx.windows[self.window_id()].window_visuals();
        visuals.transparent = transparent;
        self.set_window_visuals(cx, visuals);
    }

    pub fn set_backdrop(&mut self, cx: &mut Cx, backdrop: WindowBackdrop) {
        let mut visuals = cx.windows[self.window_id()].window_visuals();
        visuals.backdrop = backdrop;
        self.set_window_visuals(cx, visuals);
    }

    pub fn set_backdrop_intensity(&mut self, cx: &mut Cx, backdrop_intensity: f32) {
        let mut visuals = cx.windows[self.window_id()].window_visuals();
        visuals.backdrop_intensity = backdrop_intensity;
        self.set_window_visuals(cx, visuals);
    }

    pub fn resize(&self, cx: &mut Cx, size: Vec2d) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::ResizeWindow(self.window_id(), size));
    }

    /// Moves the window's top-left corner to `position`, in the same space
    /// [`Self::get_position`] reports: physical screen pixels on Windows and X11, points on
    /// macOS. Unlike [`Self::resize`], which takes a logical size that scales with the DPI, a
    /// position is never scaled — a screen coordinate spanning displays of different scales
    /// has no single factor to be logical in. Backends fit the request to the displays that
    /// are actually attached, so a window cannot be placed where it could not be reached.
    pub fn reposition(&self, cx: &mut Cx, position: Vec2d) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::RepositionWindow(self.window_id(), position));
    }

    pub fn restore(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        cx.push_unique_platform_op(CxOsOp::RestoreWindow(self.window_id()));
    }

    /// What the window's own close button does: the app is asked (`Event::WindowCloseRequested`,
    /// a tray app hides the window there) and the window closes when it accepts. `close` closes
    /// it without asking.
    #[track_caller]
    pub fn request_close(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        crate::log!("window {}: the app asks to close it at {}{}", self.window_id().id(), std::panic::Location::caller(), injected_note(cx));
        cx.push_unique_platform_op(CxOsOp::RequestCloseWindow(self.window_id()));
    }

    /// Closes the window without asking; the log names the caller (a close the person did not
    /// ask for is then the app's, 11-06).
    #[track_caller]
    pub fn close(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        if !cx.windows[self.window_id()].is_popup {
            crate::log!("window {}: the app closes it at {}{}", self.window_id().id(), std::panic::Location::caller(), injected_note(cx));
        }
        cx.push_unique_platform_op(CxOsOp::CloseWindow(self.window_id()));
    }

    /// Shows the window: made first when it is not yet (`create_on_start: false`), else shown
    /// again in front like `set_visible(cx, true)`. A tray app makes its regular window this way
    /// when the person asks for it.
    pub fn show(&mut self, cx: &mut Cx) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        let id = self.window_id();
        if !cx.windows[id].is_created {
            if !cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CreateWindow(w) if *w == id)) {
                cx.platform_ops.push_back(CxOsOp::CreateWindow(id));
            }
            return;
        }
        self.set_visible(cx, true);
    }

    /// Hides the window (it keeps its state and comes back with `set_visible(cx, true)`), or
    /// shows it again in front of the others with the app activated. A tray app hides its
    /// window on `WindowCloseRequested` (`accept_close.set(false)`) and shows it from its menu.
    pub fn set_visible(&mut self, cx: &mut Cx, visible: bool) {
        if !cx.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        let id = self.window_id();
        self.queue_visibility(cx, if visible { CxOsOp::ShowWindow(id) } else { CxOsOp::HideWindow(id) });
    }
}

/// A single RGBA8 pixel buffer for a window icon. Must be square.
#[derive(Clone, Debug)]
pub struct WindowIconBuffer {
    pub width: u32,
    pub height: u32,
    pub scale: i32,
    /// Row-major RGBA8 pixel data. Length must be `width * height * 4`.
    pub data: Vec<u8>,
}

/// Window icon descriptor with optional name and one or more pixel buffers.
#[derive(Clone, Debug, Default)]
pub struct WindowIcon {
    /// Optional human-readable name (used as Wayland `app_id` when set).
    pub name: Option<String>,
    /// Pixel buffers at various sizes/scales.
    pub buffers: Vec<WindowIconBuffer>,
}

#[derive(Clone)]
pub struct CxWindow {
    pub create_title: String,
    pub create_position: Option<Vec2d>,
    pub create_inner_size: Option<Vec2d>,
    pub create_icon: Option<WindowIcon>,
    pub create_app_id: String,
    pub kind_id: usize,
    pub dpi_override: Option<f64>,
    pub os_dpi_factor: Option<f64>,
    pub is_created: bool,
    pub window_geom: WindowGeom,
    pub main_pass_id: Option<DrawPassId>,
    /// Keep the last presented image until resumed or explicitly painted once.
    pub(crate) paint_paused: bool,
    pub(crate) paint_once: bool,
    pub is_fullscreen: bool,
    /// Startup-only, beside `is_fullscreen`: the window opens maximized (a restart in place
    /// reopens a maximized window so).
    pub(crate) create_maximized: bool,
    pub is_popup: bool,
    /// a tray app's dropdown (`WindowHandle::configure_dropdown`)
    pub dropdown: bool,
    /// A passing notice (`WindowHandle::configure_notice`).
    pub notice: bool,
    /// On screen as far as the app asked: made, shown, or shown at its tray, and not hidden since
    /// ([`Cx::show_to_person`] opens a tray app whose windows are all hidden)
    pub(crate) shown: bool,
    /// It has the keyboard focus (the window system's last focus event for it): `status` says so
    /// (`"key"`), as a shown app's start must not take it from the app the person types in.
    /// Only the remote endpoint reads it, and the web build has none.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) key: bool,
    pub popup_parent: Option<WindowId>,
    pub popup_position: Option<Vec2d>,
    pub popup_size: Option<Vec2d>,
    pub popup_grab_keyboard: bool,
    pub transparent: bool,
    pub backdrop: WindowBackdrop,
    pub backdrop_intensity: f32,
    pub macos: MacosWindowConfig,
    pub wayland_decorations: WaylandDecorationPreference,
    /// Effective decoration mode: selected by the Wayland compositor, or set
    /// on X11 when the app hides the WM decorations.
    pub(crate) uses_client_side_decorations: bool,
    /// True compositor fullscreen, kept separate so CSD remains visible when maximized.
    pub(crate) wayland_is_fullscreen: bool,
    /// Whether makepad draws this window's minimize/maximize/close buttons itself (Windows, Wayland CSD),
    /// so they keep their size in layout points, unlike the OS's own buttons.
    pub(crate) draws_chrome_buttons: bool,
    /// A double click on the window's caption (or anywhere, for a drag-anywhere window)
    /// makes it fullscreen on its screen instead of maximised; again restores it. A host
    /// window manager reads it from the drag query's answer (`makepad_studio_protocol::HostedDragAnswer`).
    pub double_click_fullscreen: bool,
    /// The host window manager shows this window fullscreen (`ime::HostedFullscreen`).
    pub(crate) hosted_fullscreen: bool,
    /// Last valid restored position and inner size, in the window system's points.
    pub(crate) windowed_frame: Option<(Vec2d, Vec2d)>,
}

impl Default for CxWindow {
    fn default() -> Self {
        Self {
            create_title: String::default(),
            create_position: None,
            create_inner_size: None,
            create_icon: None,
            create_app_id: String::default(),
            kind_id: 0,
            dpi_override: None,
            os_dpi_factor: None,
            is_created: false,
            window_geom: WindowGeom::default(),
            main_pass_id: None,
            paint_paused: false,
            paint_once: false,
            is_fullscreen: false,
            create_maximized: false,
            is_popup: false,
            dropdown: false,
            notice: false,
            shown: false,
            #[cfg(not(target_arch = "wasm32"))]
            key: false,
            popup_parent: None,
            popup_position: None,
            popup_size: None,
            popup_grab_keyboard: true,
            transparent: false,
            backdrop: WindowBackdrop::None,
            backdrop_intensity: 1.0,
            macos: MacosWindowConfig::default(),
            wayland_decorations: WaylandDecorationPreference::default(),
            uses_client_side_decorations: false,
            wayland_is_fullscreen: false,
            draws_chrome_buttons: false,
            double_click_fullscreen: false,
            hosted_fullscreen: false,
            windowed_frame: None,
        }
    }
}

impl CxWindow {
    /// The geometry to create this window with, reduced to values a windowing system can act
    /// on: a size no smaller than [`crate::screen::MIN_WINDOW_SIZE`], and a position that is
    /// either real coordinates or `None` for "the system places it".
    ///
    /// Every backend reads its creation geometry through here, so no request — a restored
    /// state file, a DSL literal, a computed popup rect — can reach a platform call carrying a
    /// size it will reject or a coordinate that is not a number. Placing the window on a
    /// display that exists is a separate, per-backend step; see
    /// [`crate::screen::fit_window_rect_to_screens`].
    pub fn create_geom(&self) -> (Option<Vec2d>, Vec2d) {
        sanitize_window_geom(
            self.create_position,
            self.create_inner_size.unwrap_or(DEFAULT_WINDOW_SIZE),
        )
    }

    pub(crate) fn valid_dpi_factor(dpi_factor: f64) -> Option<f64> {
        if dpi_factor.is_finite() && dpi_factor > 0.0 {
            Some(dpi_factor)
        } else {
            None
        }
    }

    pub(crate) fn scale_rect(mut rect: Rect, scale: f64) -> Rect {
        rect.pos *= scale;
        rect.size *= scale;
        rect
    }

    /// The size of the three 46 x 29 chrome buttons that makepad draws itself, in layout points.
    const DRAWN_CHROME_BUTTONS_SIZE: Vec2d = Vec2d { x: 138.0, y: 29.0 };

    /// Returns `geom` with all of its in-window lengths multiplied by `scale`, at `dpi_factor`.
    ///
    /// The OS's own chrome buttons scale too, but the ones we draw zoom along with the rest of our drawing,
    /// so they keep their size in layout points at the top right.
    pub(crate) fn scale_window_geom(&self, mut geom: WindowGeom, scale: f64, dpi_factor: f64) -> WindowGeom {
        geom.inner_size *= scale;
        geom.outer_size *= scale;
        geom.safe_area_insets = geom.safe_area_insets.scale(scale);
        geom.window_chrome_buttons = if self.draws_chrome_buttons {
            Rect {
                pos: dvec2(geom.inner_size.x - Self::DRAWN_CHROME_BUTTONS_SIZE.x, 0.0),
                size: Self::DRAWN_CHROME_BUTTONS_SIZE,
            }
        } else {
            Self::scale_rect(geom.window_chrome_buttons, scale)
        };
        geom.dpi_factor = dpi_factor;
        geom
    }

    pub fn window_visuals(&self) -> WindowVisuals {
        WindowVisuals {
            transparent: self.transparent,
            backdrop: self.backdrop,
            backdrop_intensity: self.backdrop_intensity,
        }
        .normalized()
    }

    /// Native OS scale factor reported by the platform before `dpi_override`.
    pub fn native_dpi_factor(&self) -> f64 {
        self.os_dpi_factor
            .and_then(Self::valid_dpi_factor)
            .or_else(|| Self::valid_dpi_factor(self.window_geom.dpi_factor))
            .unwrap_or(1.0)
    }

    /// Effective Makepad layout scale factor after applying `dpi_override`.
    pub fn effective_dpi_factor(&self) -> f64 {
        self.dpi_override
            .and_then(Self::valid_dpi_factor)
            .or_else(|| self.os_dpi_factor.and_then(Self::valid_dpi_factor))
            .or_else(|| Self::valid_dpi_factor(self.window_geom.dpi_factor))
            .unwrap_or(1.0)
    }

    /// Converts native OS logical points into Makepad layout points.
    ///
    /// Use this for values reported in UIKit/AppKit/window-system points, such
    /// as safe-area insets on iOS or OS-native window chrome geometry.
    pub fn native_points_to_layout(&self, value: f64) -> f64 {
        value * self.native_dpi_factor() / self.effective_dpi_factor()
    }

    pub fn native_vec2d_to_layout(&self, value: Vec2d) -> Vec2d {
        value * (self.native_dpi_factor() / self.effective_dpi_factor())
    }

    pub fn native_rect_to_layout(&self, rect: Rect) -> Rect {
        Self::scale_rect(rect, self.native_dpi_factor() / self.effective_dpi_factor())
    }

    pub fn native_safe_area_insets_to_layout(&self, insets: SafeAreaInsets) -> SafeAreaInsets {
        insets.scale(self.native_dpi_factor() / self.effective_dpi_factor())
    }

    /// Converts physical pixels into Makepad layout points.
    ///
    /// Use this for Android surface, touch, keyboard, and overlay values that
    /// arrive from the OS in raw pixels.
    pub fn physical_pixels_to_layout(&self, value: f64) -> f64 {
        value / self.effective_dpi_factor()
    }

    pub fn physical_vec2d_to_layout(&self, value: Vec2d) -> Vec2d {
        value / self.effective_dpi_factor()
    }

    pub fn physical_safe_area_insets_to_layout(&self, insets: SafeAreaInsets) -> SafeAreaInsets {
        insets.scale(1.0 / self.effective_dpi_factor())
    }

    /// Converts Makepad layout points back into native OS logical points.
    pub fn layout_points_to_native_points(&self, value: f64) -> f64 {
        value * self.effective_dpi_factor() / self.native_dpi_factor()
    }

    pub fn layout_vec2d_to_native_points(&self, value: Vec2d) -> Vec2d {
        value * (self.effective_dpi_factor() / self.native_dpi_factor())
    }

    pub fn layout_rect_to_native_points(&self, rect: Rect) -> Rect {
        Self::scale_rect(rect, self.effective_dpi_factor() / self.native_dpi_factor())
    }

    /// Converts Makepad layout points into physical pixels.
    pub fn layout_points_to_physical_pixels(&self, value: f64) -> f64 {
        value * self.effective_dpi_factor()
    }

    pub fn layout_vec2d_to_physical_pixels(&self, value: Vec2d) -> Vec2d {
        value * self.effective_dpi_factor()
    }

    pub fn layout_rect_to_physical_pixels(&self, rect: Rect) -> Rect {
        Self::scale_rect(rect, self.effective_dpi_factor())
    }

    pub fn native_virtual_keyboard_event_to_layout(
        &self,
        event: VirtualKeyboardEvent,
    ) -> VirtualKeyboardEvent {
        match event {
            VirtualKeyboardEvent::WillShow {
                time,
                height,
                duration,
                ease,
            } => VirtualKeyboardEvent::WillShow {
                time,
                height: self.native_points_to_layout(height),
                duration,
                ease,
            },
            VirtualKeyboardEvent::WillHide {
                time,
                height,
                duration,
                ease,
            } => VirtualKeyboardEvent::WillHide {
                time,
                height: self.native_points_to_layout(height),
                duration,
                ease,
            },
            VirtualKeyboardEvent::DidShow { time, height } => VirtualKeyboardEvent::DidShow {
                time,
                height: self.native_points_to_layout(height),
            },
            VirtualKeyboardEvent::DidHide { time } => VirtualKeyboardEvent::DidHide { time },
        }
    }

    /// Converts a `WindowGeom` reported in native OS points into Makepad layout
    /// points, applying any active `dpi_override` to every in-window metric.
    pub fn native_window_geom_to_layout(&self, geom: WindowGeom) -> WindowGeom {
        let native_dpi =
            Self::valid_dpi_factor(geom.dpi_factor).unwrap_or(self.native_dpi_factor());
        let effective_dpi =
            Self::valid_dpi_factor(self.dpi_override.unwrap_or(native_dpi)).unwrap_or(native_dpi);
        self.scale_window_geom(geom, native_dpi / effective_dpi, effective_dpi)
    }

    pub fn remap_dpi_override(&self, pos: Vec2d) -> Vec2d {
        self.native_vec2d_to_layout(pos)
    }

    pub fn get_inner_size(&self) -> Vec2d {
        self.window_geom.inner_size
    }

    pub fn get_position(&self) -> Vec2d {
        self.window_geom.position
    }

    /*
    pub fn get_dpi_factor(&mut self) -> Option<f32> {
        if self.is_created {
            Some(self.window_geom.dpi_factor)
        }
        else{
            None
        }
    }*/
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::script::vm::ScriptVmCx;
    use std::{cell::RefCell, rc::Rc};

    fn test_cx() -> Cx {
        Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}))
    }

    fn web_geom(dpi_factor: f64, width: f64, height: f64) -> WindowGeom {
        WindowGeom {
            dpi_factor,
            inner_size: dvec2(width, height),
            outer_size: dvec2(width, height),
            ..Default::default()
        }
    }

    #[test]
    fn a_reused_window_slot_starts_clean() {
        let mut windows = CxWindowPool::default();
        let first = windows.alloc();
        let first_id = first.window_id();
        let window = &mut windows[first_id];
        window.is_fullscreen = true;
        window.create_maximized = true;
        window.windowed_frame = Some((dvec2(10.0, 20.0), dvec2(640.0, 480.0)));
        drop(first);

        let next = windows.alloc();
        let next_id = next.window_id();
        assert_eq!(next_id.id(), first_id.id(), "the slot index must be reused");
        let window = &windows[next_id];
        assert!(!window.is_fullscreen, "is_fullscreen must reset to false");
        assert!(!window.create_maximized, "create_maximized must reset to false");
        assert_eq!(window.windowed_frame, None, "windowed_frame must reset to None");
    }

    #[test]
    fn web_cached_native_geometry_is_applied_when_window_zero_is_created() {
        let mut windows = CxWindowPool::default();
        let mut native_cache = WindowGeom::default();
        let mut window_zero_cache = WindowGeom::default();
        let native_geom = web_geom(3.0, 400.0, 300.0);

        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                native_geom.clone(),
            )
            .is_none());
        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);

        let event = windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );

        assert_eq!(native_cache, native_geom);
        assert_eq!(event.window_id, window_zero_id);
        assert_eq!(event.old_geom, event.new_geom);
        assert_eq!(event.new_geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(windows[window_zero_id].window_geom, event.new_geom);
        assert_eq!(window_zero_cache, event.new_geom);
    }

    #[test]
    fn web_resize_caches_before_creation_then_converts_and_emits_after() {
        let mut windows = CxWindowPool::default();
        let mut native_cache = WindowGeom::default();
        let mut window_zero_cache = WindowGeom::default();
        let first_native = web_geom(2.0, 100.0, 80.0);
        let replacement_native = web_geom(3.0, 120.0, 90.0);

        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                first_native,
            )
            .is_none());
        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                replacement_native.clone(),
            )
            .is_none());
        assert_eq!(native_cache, replacement_native);
        assert_eq!(window_zero_cache, replacement_native);

        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);
        windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );
        let old_window_geom = windows[window_zero_id].window_geom.clone();
        window_zero_cache = web_geom(9.0, 1.0, 1.0);
        let resized_native = web_geom(4.0, 200.0, 150.0);

        let event = windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                resized_native.clone(),
            )
            .unwrap();

        assert_eq!(event.window_id, window_zero_id);
        assert_eq!(event.old_geom, old_window_geom);
        assert_eq!(event.new_geom.inner_size, dvec2(400.0, 300.0));
        assert_eq!(native_cache, resized_native);
        assert_eq!(window_zero_cache, event.new_geom);
        assert_eq!(windows[window_zero_id].window_geom, event.new_geom);
    }

    #[test]
    fn web_focus_is_delivered_without_a_window_and_uses_current_generation() {
        let received = Rc::new(RefCell::new(Vec::new()));
        let received_by_handler = received.clone();
        let mut cx = Cx::new(Box::new(move |_cx, event| match event {
            Event::WindowGotFocus(window_id) => {
                received_by_handler.borrow_mut().push((true, *window_id));
            }
            Event::WindowLostFocus(window_id) => {
                received_by_handler
                    .borrow_mut()
                    .push((false, *window_id));
            }
            _ => {}
        }));

        assert!(cx.windows.current_id_zero().is_none());
        cx.call_window_zero_focus_event(true);
        cx.call_window_zero_focus_event(false);

        let first_window_zero = WindowHandle::new(&mut cx);
        drop(first_window_zero);
        let recycled_window_zero = WindowHandle::new(&mut cx);
        assert_eq!(recycled_window_zero.window_id(), WindowId(0, 1));
        cx.call_window_zero_focus_event(true);

        assert_eq!(
            *received.borrow(),
            vec![
                (true, WindowId(0, 0)),
                (false, WindowId(0, 0)),
                (true, recycled_window_zero.window_id()),
            ]
        );
    }

    #[test]
    fn web_nonzero_window_creation_preserves_window_zero_geometry() {
        let mut windows = CxWindowPool::default();
        let mut window_zero_cache = WindowGeom::default();
        let native_cache = web_geom(2.0, 100.0, 80.0);
        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);
        windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );
        let cached_before = window_zero_cache.clone();
        let window_zero_before = windows[window_zero_id].window_geom.clone();

        let second_window = windows.alloc();
        let second_window_id = second_window.window_id();
        windows[second_window_id].dpi_override = Some(1.0);
        let event = windows.web_create_window_geom(
            second_window_id,
            &native_cache,
            &mut window_zero_cache,
        );

        assert_eq!(event.new_geom.inner_size, dvec2(200.0, 160.0));
        assert_eq!(window_zero_cache, cached_before);
        assert_eq!(windows[window_zero_id].window_geom, window_zero_before);
    }

    #[test]
    fn window_visuals_defaults() {
        let mut cx = test_cx();
        let window = WindowHandle::new(&mut cx);
        let cx_window = &cx.windows[window.window_id()];
        assert!(!cx_window.transparent);
        assert_eq!(cx_window.backdrop, WindowBackdrop::None);
        assert_eq!(cx_window.backdrop_intensity, 1.0);
        assert_eq!(
            cx_window.wayland_decorations,
            WaylandDecorationPreference::ServerSide
        );
    }

    #[test]
    fn reused_window_slot_resets_wayland_decoration_state() {
        let mut cx = test_cx();
        let first = WindowHandle::new(&mut cx);
        let first_id = first.window_id();
        cx.windows[first_id].wayland_decorations = WaylandDecorationPreference::ClientSide;
        cx.windows[first_id].uses_client_side_decorations = true;
        cx.windows[first_id].wayland_is_fullscreen = true;
        drop(first);

        let second = WindowHandle::new(&mut cx);
        let second_id = second.window_id();
        assert_eq!(second_id.0, first_id.0);
        assert_ne!(second_id.1, first_id.1);
        assert_eq!(
            cx.windows[second_id].wayland_decorations,
            WaylandDecorationPreference::ServerSide
        );
        assert!(!cx.windows[second_id].uses_client_side_decorations);
        assert!(!cx.windows[second_id].wayland_is_fullscreen);
    }

    #[test]
    fn set_window_visuals_updates_and_dedups_platform_ops() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();

        cx.windows[window_id].is_created = true;
        cx.platform_ops.clear();

        window.set_backdrop(&mut cx, WindowBackdrop::Mica);
        assert_eq!(cx.platform_ops.len(), 1);
        assert!(matches!(
            cx.platform_ops[0],
            CxOsOp::SetWindowVisuals(
                _,
                WindowVisuals {
                    backdrop: WindowBackdrop::Mica,
                    ..
                }
            )
        ));

        cx.platform_ops.clear();
        window.set_backdrop(&mut cx, WindowBackdrop::Mica);
        assert!(cx.platform_ops.is_empty());

        window.set_backdrop_intensity(&mut cx, 0.25);
        assert_eq!(cx.platform_ops.len(), 1);
        assert!(matches!(
            cx.platform_ops[0],
            CxOsOp::SetWindowVisuals(
                _,
                WindowVisuals {
                    backdrop_intensity: 0.25,
                    ..
                }
            )
        ));
    }

    #[test]
    fn macos_window_config_default_preserves_standard_window_behavior() {
        assert_eq!(
            MacosWindowConfig::default(),
            MacosWindowConfig {
                kind: MacosWindowKind::Standard,
                chrome: MacosWindowChrome::Titled,
                level: MacosWindowLevel::Normal,
                non_activating: false,
                closable: true,
                miniaturizable: true,
                resizable: true,
                join_all_spaces: false,
                full_screen_auxiliary: false,
                becomes_key_only_if_needed: false,
            }
        );
    }

    #[test]
    fn macos_window_config_floating_panel_preset_matches_plan_defaults() {
        assert_eq!(
            MacosWindowConfig::floating_panel(),
            MacosWindowConfig {
                kind: MacosWindowKind::FloatingPanel,
                chrome: MacosWindowChrome::Titled,
                level: MacosWindowLevel::Floating,
                non_activating: true,
                closable: true,
                miniaturizable: false,
                resizable: false,
                join_all_spaces: true,
                full_screen_auxiliary: true,
                becomes_key_only_if_needed: false,
            }
        );
    }

    #[test]
    fn macos_window_config_script_hook_applies_floating_panel_defaults_only_when_missing() {
        let mut host = test_cx();
        let config = host.with_vm(|vm| {
            let obj = vm.heap_mut().new_object();
            vm.heap_mut().map_insert_own(obj, ScriptValue::from_id(id!(kind)), NIL);

            let mut config = MacosWindowConfig::default();
            config.kind = MacosWindowKind::FloatingPanel;
            config.on_after_apply(vm, &Apply::New, &mut Scope::empty(), obj.into());
            config
        });

        assert_eq!(config.level, MacosWindowLevel::Floating);
        assert!(config.non_activating);
        assert!(!config.miniaturizable);
        assert!(!config.resizable);
        assert!(config.join_all_spaces);
        assert!(config.full_screen_auxiliary);
    }

    #[test]
    fn configure_macos_window_preserves_explicit_floating_panel_overrides() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let config = MacosWindowConfig {
            kind: MacosWindowKind::FloatingPanel,
            chrome: MacosWindowChrome::Borderless,
            level: MacosWindowLevel::Normal,
            non_activating: false,
            closable: false,
            miniaturizable: true,
            resizable: true,
            join_all_spaces: false,
            full_screen_auxiliary: false,
            becomes_key_only_if_needed: true,
        };

        window.configure_macos_window(&mut cx, config);

        assert_eq!(cx.windows[window.window_id()].macos, config);
    }

    #[test]
    fn script_window_handle_on_after_apply_writes_macos_config_into_cx_window() {
        let mut host = test_cx();
        host.with_vm(|vm| {
            let handle = WindowHandle::new(vm.cx_mut());
            let window_id = handle.window_id();
            let mut script_window = ScriptWindowHandle {
                handle,
                title: "Floating Panel".to_string(),
                app_id: "floating-panel".to_string(),
                inner_size: Some(dvec2(320.0, 80.0)),
                position: Some(dvec2(40.0, 50.0)),
                kind_id: 7,
                dpi_override: Some(2.0),
                topmost: false,
                transparent: true,
                backdrop: WindowBackdrop::Blur,
                backdrop_intensity: 0.5,
                macos: MacosWindowConfig::floating_panel(),
                wayland_decorations: WaylandDecorationPreference::ClientSide,
                caption_bar_height_override: None,
                dropdown: false,
                notice: false,
            };

            script_window.on_after_apply(vm, &Apply::New, &mut Scope::empty(), NIL);

            let cx = vm.cx_mut();
            let cx_window = &cx.windows[window_id];
            assert_eq!(cx_window.create_title, badge_window_title("Floating Panel".to_string()));
            assert_eq!(cx_window.create_app_id, "floating-panel");
            assert_eq!(cx_window.create_inner_size, Some(dvec2(320.0, 80.0)));
            assert_eq!(cx_window.create_position, Some(dvec2(40.0, 50.0)));
            assert_eq!(cx_window.kind_id, 7);
            assert_eq!(cx_window.dpi_override, Some(2.0));
            assert_eq!(
                cx_window.window_visuals(),
                WindowVisuals {
                    transparent: true,
                    backdrop: WindowBackdrop::Blur,
                    backdrop_intensity: 0.5,
                }
            );
            assert_eq!(cx_window.macos, MacosWindowConfig::floating_panel());
            assert_eq!(
                cx_window.wayland_decorations,
                WaylandDecorationPreference::ClientSide
            );
        });
    }

    #[test]
    fn dpi_conversion_helpers_keep_native_geometry_physically_fixed() {
        let window = CxWindow {
            dpi_override: Some(2.0),
            os_dpi_factor: Some(3.0),
            window_geom: WindowGeom {
                dpi_factor: 3.0,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(window.native_points_to_layout(30.0), 45.0);
        assert_eq!(window.physical_pixels_to_layout(90.0), 45.0);
        assert_eq!(window.layout_points_to_native_points(45.0), 30.0);
        assert_eq!(window.layout_points_to_physical_pixels(45.0), 90.0);
        assert_eq!(
            window.native_safe_area_insets_to_layout(SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            }),
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
    }

    #[test]
    fn native_window_geom_to_layout_converts_every_in_window_metric() {
        let window = CxWindow {
            dpi_override: Some(2.0),
            os_dpi_factor: Some(3.0),
            ..Default::default()
        };

        let geom = window.native_window_geom_to_layout(WindowGeom {
            dpi_factor: 3.0,
            inner_size: dvec2(400.0, 300.0),
            outer_size: dvec2(420.0, 330.0),
            safe_area_insets: SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            },
            window_chrome_buttons: Rect {
                pos: dvec2(8.0, 6.0),
                size: dvec2(72.0, 24.0),
            },
            ..Default::default()
        });

        assert_eq!(geom.dpi_factor, 2.0);
        assert_eq!(geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(geom.outer_size, dvec2(630.0, 495.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(12.0, 9.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(108.0, 36.0));
    }

    #[test]
    fn dpi_factor_helpers_fall_back_past_invalid_stored_values() {
        let window = CxWindow {
            os_dpi_factor: Some(f64::NAN),
            dpi_override: None,
            window_geom: WindowGeom {
                dpi_factor: 3.0,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(window.native_dpi_factor(), 3.0);
        assert_eq!(window.effective_dpi_factor(), 3.0);

        let window = CxWindow {
            os_dpi_factor: Some(3.0),
            dpi_override: Some(f64::NAN),
            ..Default::default()
        };

        assert_eq!(window.native_dpi_factor(), 3.0);
        assert_eq!(window.effective_dpi_factor(), 3.0);
    }

    #[test]
    fn set_window_dpi_override_converts_every_in_window_metric() {
        let mut cx = test_cx();
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].os_dpi_factor = Some(3.0);
        cx.windows[window_id].window_geom = WindowGeom {
            dpi_factor: 3.0,
            inner_size: dvec2(400.0, 300.0),
            outer_size: dvec2(420.0, 330.0),
            safe_area_insets: SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            },
            window_chrome_buttons: Rect {
                pos: dvec2(8.0, 6.0),
                size: dvec2(72.0, 24.0),
            },
            ..Default::default()
        };

        cx.set_window_dpi_override(window_id, Some(2.0));

        let geom = &cx.windows[window_id].window_geom;
        assert_eq!(geom.dpi_factor, 2.0);
        assert_eq!(geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(geom.outer_size, dvec2(630.0, 495.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(12.0, 9.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(108.0, 36.0));
        assert_eq!(cx.pending_window_geom_changes.len(), 1);

        cx.set_window_dpi_override(window_id, None);

        let geom = &cx.windows[window_id].window_geom;
        assert_eq!(geom.dpi_factor, 3.0);
        assert_eq!(geom.inner_size, dvec2(400.0, 300.0));
        assert_eq!(geom.outer_size, dvec2(420.0, 330.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(8.0, 6.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(72.0, 24.0));
        assert_eq!(cx.pending_window_geom_changes.len(), 2);
    }

    #[test]
    fn show_notice_creates_then_places_fifo() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        assert!(window.cancel_initial_create(&mut cx));
        window.configure_notice(&mut cx);
        let place = NoticePlace { corner: ScreenCorner::TopRight, size: dvec2(300.0, 80.0), margin: 12.0 };
        window.show_notice(&mut cx, place);
        assert!(cx.windows[id].notice, "configured before its first show");
        let supported = cfg!(target_os = "macos") && !crate::app_main::hosted_by_window_manager();
        assert_eq!(cx.desktop_has_notice_windows(), supported);
        if !supported {
            assert!(cx.platform_ops.is_empty(), "an unsupported desktop must not create a window");
            // Exercise the supported desktop's queue even when the test runner has no notice UI.
            window.queue_notice(&mut cx, place);
        }
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::CreateWindow(id), CxOsOp::ShowWindowNotice(id, place)]);
        let larger = NoticePlace { size: dvec2(360.0, 96.0), ..place };
        if supported {
            window.show_notice(&mut cx, larger);
        } else {
            window.queue_notice(&mut cx, larger);
        }
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::CreateWindow(id), CxOsOp::ShowWindowNotice(id, larger)]);
        cx.platform_ops.pop_front();
        cx.windows[id].is_created = true;
        window.set_visible(&mut cx, false);
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::HideWindow(id)]);
    }

    #[test]
    fn create_window_then_set_topmost_queues_fifo() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        window.set_topmost(&mut cx, true);

        let first = cx.platform_ops.pop_front().unwrap();
        let second = cx.platform_ops.pop_front().unwrap();
        assert!(matches!(first, CxOsOp::CreateWindow(_)));
        assert!(matches!(second, CxOsOp::SetTopmost(_, true)));
        assert!(cx.platform_ops.is_empty());
    }

    /// An unnamed dispatch inherits its command's sender. A named inner dispatch uses its
    /// own sender until it returns. Only injected input without a named scope is anonymous.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_input_names_its_sender() {
        let cx = test_cx();
        assert_eq!(cx.injected_by(), None);
        {
            let _unnamed = crate::remote::remote_input_scope(&cx);
            assert_eq!(cx.injected_by().as_deref(), Some("a sender its connection does not name"));
        }
        assert_eq!(cx.injected_by(), None);
        {
            let _outer = crate::remote::remote_input_scope_by(&cx, "agent LANE7, pid 812 makepad");
            assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
            {
                let _inner = crate::remote::remote_input_scope(&cx);
                assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
            }
            {
                let _inner = crate::remote::remote_input_scope_by(&cx, "second");
                assert_eq!(cx.injected_by().as_deref(), Some("second"));
            }
            assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
        }
        assert_eq!(cx.injected_by(), None);
    }
}

/// A close log line's note of injected input: who sent the input that led to it (empty for the
/// window system's input).
fn injected_note(cx: &Cx) -> String {
    cx.injected_by().map_or(String::new(), |who| format!(" (in input injected by {who})"))
}
