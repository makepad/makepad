#[path = "confirmation_sheet.rs"]
mod confirmation_sheet;
use confirmation_sheet::ConfirmationSheet;
use crate::gauss_stack::GaussStack;
use crate::{
    button::ButtonWidgetExt,
    desktop_button::{DesktopButtonWidgetExt, DesktopButtonWidgetRefExt},
    drag_visual::DragVisualState,
    widget_hooks::WidgetHooks,
    gauss_view::{
        begin_window_gauss_frame, finish_window_gauss_frame, window_wants_gauss_capture,
    },
    label::*,
    makepad_derive_widget::*,
    makepad_draw::shader::draw_sploded_hairline::DrawSplodedHairline,
    makepad_draw::*,
    makepad_platform::display_context::FoldHinge,
    live_annotate::{unix_now_ms, AppStatusWatcher, LiveAnnotate, TaskSnapshot},
    virtual_keyboard::{InterceptResult, VirtualKeyboard},
    nav_control::NavControl,
    screen_cap::ScreenCap,
    view::*,
    widget::*,
};
use unicode_segmentation::UnicodeSegmentation;

use makepad_platform::remote::synthetic_cursor::{synthetic_cursor, SyntheticCursorStyle};

/// The window chrome a theme declares for its windows (`chrome` on `Window`). A desktop
/// sheet and the plain theme follow the host; an app's own theme may name its chrome
/// (Stage's house theme: traffic lights) or draw its own (Amp's skins: a rail with its
/// own buttons, `set_drag_region`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Script, ScriptHook)]
#[repr(u32)]
pub enum WindowChrome {
    /// The host's: the WM's style under the WM, the OS's natively.
    #[pick]
    #[default]
    Follow = 0,
    /// Traffic lights at the caption's left (the system's own on macOS).
    Lights = 1,
    /// Minimise / maximise / close at the caption's right.
    Buttons = 2,
    /// The app draws its chrome and its window buttons (`set_drag_region`).
    Custom = 3,
    /// No chrome at all, in any state: a window an app makes chromeless (Stage's program
    /// output, Amp's party picture).
    None = 4,
}

/// Whether a window has the in-app developer tools (`dev_tools` on `Window`): the annotation
/// overlay and AI status (Shift+F10, `live_annotate.rs`), the issue report (Alt+F10), the
/// recording key (Ctrl+F10, `screen_cap.rs`) and the design tweaker's keys (F12). A window
/// without them takes none of those keys, watches no files and builds no overlay.
///
/// `WindowRef::set_dev_tools_enabled` sets it at run time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Script, ScriptHook)]
#[repr(u32)]
pub enum WindowDevTools {
    /// Only while the app is being developed: under `makepad run`, or started with
    /// `--devtools`, `MAKEPAD_DEVTOOLS=1` or `--remote`. `MAKEPAD_DEVTOOLS=0` says it is not.
    /// A shipped app has none.
    #[pick]
    #[default]
    Auto = 0,
    /// Always, in a shipped app too. The tweaker still asks for `--devtools`.
    On = 1,
    /// Never, during development either.
    Off = 2,
}

impl WindowDevTools {
    fn enabled(self, developing: bool) -> bool {
        match self {
            Self::Auto => developing,
            Self::On => true,
            Self::Off => false,
        }
    }
}

/// Whether this process is an app under development (`WindowDevTools::Auto`).
fn developing() -> bool {
    // A web app Relax compiled ahead of time is a shipped one.
    let under_makepad_run = makepad_platform::engine_request::available() && !cfg!(target_arch = "wasm32");
    // `devtools::enabled` reads the variable too, and an explicit "off" wins.
    makepad_platform::devtools::enabled() || (under_makepad_run && std::env::var_os("MAKEPAD_DEVTOOLS").is_none())
}

/// Hosted by the window manager: launched or adopted by it, or on a HAL shell that is its client
/// (`makepad run`), see `hosted_by_window_manager`.
pub fn under_wm(cx: &Cx) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(hosted) = cx.hal_window_manager_client() {
        return hosted || makepad_platform::launched_by_window_manager();
    }
    #[cfg(target_arch = "wasm32")]
    let _ = cx;
    makepad_platform::hosted_by_window_manager()
}

#[cfg(any(test, not(target_arch = "wasm32")))]
fn hosted_style(style: Option<crate::desktop_style::DesktopStyle>, domain: bool) -> Option<crate::desktop_style::DesktopStyle> {
    style.or_else(|| domain.then_some(crate::desktop_style::DesktopStyle::Macos))
}

/// Where a window can be dragged from (`drag` on `Window`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Script, ScriptHook)]
#[repr(u32)]
pub enum WindowDrag {
    /// Its caption's empty space (the stock caption, or the app's drag region).
    #[pick]
    #[default]
    Caption = 0,
    /// Drag from anywhere except widgets registered with [`WindowRef::set_drag_clients`].
    /// A double click outside those widgets does what `double_click` says.
    /// Fullscreen content receives every press and the window stays in place.
    Window = 1,
}

/// What a double click on the window's caption does (`double_click` on `Window`).
/// In a drag-anywhere window this applies anywhere outside its drag clients.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Script, ScriptHook)]
#[repr(u32)]
pub enum WindowDoubleClick {
    /// Maximise to the screen's work area (bars and dock stay); again restores.
    #[pick]
    #[default]
    Maximize = 0,
    /// Fullscreen on the window's screen, over bars and dock, no caption (a presenter's
    /// output on a second screen); a double click while fullscreen restores it exactly.
    /// Under the makepad WM a double click on a caption maximises and the green button is the
    /// full screen; a drag-anywhere window keeps this double click there too.
    Fullscreen = 1,
}

/// What a window draws for its chrome, decided in one place (`resolve_chrome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedChrome {
    /// The stock caption with traffic lights drawn by the window.
    Lights,
    /// The stock caption with the Windows buttons.
    Buttons,
    /// The app's own chrome (its drag region and its buttons).
    Custom,
    /// A caption without window controls: a tiling host has none, and natively the OS
    /// decorates the window.
    Bare,
    /// No caption at all (`WindowChrome::None`).
    None,
}

/// The chrome a window draws: what the theme declares, and for `Follow` the host's style
/// (`host`: the WM's family under a window manager, `None` natively, where the OS path
/// keeps its own rules and draws no lights of ours).
/// The family's controls are the platform's table (`makepad_hal::WindowControls`), which
/// `makepad run`'s load screen draws its caption by too.
pub fn resolve_chrome(declared: WindowChrome, has_drag_region: bool, host: Option<crate::desktop_style::DesktopStyle>) -> ResolvedChrome {
    use makepad_platform::window_controls::WindowControls;
    match declared {
        WindowChrome::None => ResolvedChrome::None,
        WindowChrome::Custom => ResolvedChrome::Custom,
        _ if has_drag_region => ResolvedChrome::Custom,
        WindowChrome::Lights => ResolvedChrome::Lights,
        WindowChrome::Buttons => ResolvedChrome::Buttons,
        WindowChrome::Follow => match host.map(|style| WindowControls::of_family(style.id())) {
            Some(WindowControls::Lights) => ResolvedChrome::Lights,
            Some(WindowControls::Buttons) => ResolvedChrome::Buttons,
            Some(WindowControls::None) | None => ResolvedChrome::Bare,
        },
    }
}

/// Whether a window under the WM, its chrome `chrome` and its own window controls shown now
/// (`controls`), leaves its window buttons to the WM: it shows none of its own (chromeless, or
/// in full screen with no caption, or a title-only caption there) and has no app-drawn chrome
/// with buttons of its own. The WM then gives a full-screen window its plain caption at the top
/// edge, which is the only way out of it by the mouse; a picture-only full-screen window had no
/// way out but keys (11-21).
pub fn leaves_buttons_to_wm(chrome: ResolvedChrome, controls: bool) -> bool {
    !controls && chrome != ResolvedChrome::Custom
}

/// Whether a WM's window that wants a caption shows the stock one.
fn shows_stock_caption(chrome: ResolvedChrome, fullscreen: bool, has_content: bool) -> bool {
    (!fullscreen || has_content) && match chrome {
        ResolvedChrome::Lights | ResolvedChrome::Buttons => true,
        // A tiling host has no window controls: the caption is the app's toolbar.
        ResolvedChrome::Bare => has_content,
        ResolvedChrome::Custom | ResolvedChrome::None => false,
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.View
    use mod.widgets.SolidView
    use mod.widgets.Label
    use mod.widgets.AppIcon
    use mod.widgets.DesktopButton
    use mod.widgets.DesktopButtonType
    use mod.widgets.KeyboardView
    use mod.widgets.WindowMenu
    use mod.widgets.NavControl
    use mod.widgets.ScreenCap
    use mod.widgets.LiveAnnotate
    use mod.widgets.VirtualKeyboard
    use mod.widgets.Tweaker
    use mod.widgets.AiChatSlot
    use mod.widgets.VoiceWave
    use mod.widgets.MenuItem
    use mod.widgets.ButtonFlat
    use mod.draw.KeyCode

    set_type_default() do #(DrawGaussDownsample::script_shader(vm)){
        ..mod.draw.DrawQuad
        source_texture: texture_2d(float)

        sample_source: fn(uv: vec2) -> vec4 {
            return self.source_texture.sample(clamp(uv, vec2(0.0, 0.0), vec2(1.0, 1.0)))
        }

        pixel: fn() {
            let size = self.source_texture.size()
            let texel = vec2(
                1.0 / max(size.x, 1.0),
                1.0 / max(size.y, 1.0)
            )
            let uv = self.pos
            let color = self.sample_source(uv) * 0.125
                + (
                    self.sample_source(uv + texel * vec2(-2.0, 2.0))
                    + self.sample_source(uv + texel * vec2(2.0, 2.0))
                    + self.sample_source(uv + texel * vec2(-2.0, -2.0))
                    + self.sample_source(uv + texel * vec2(2.0, -2.0))
                ) * 0.03125
                + (
                    self.sample_source(uv + texel * vec2(0.0, 2.0))
                    + self.sample_source(uv + texel * vec2(-2.0, 0.0))
                    + self.sample_source(uv + texel * vec2(2.0, 0.0))
                    + self.sample_source(uv + texel * vec2(0.0, -2.0))
                ) * 0.0625
                + (
                    self.sample_source(uv + texel * vec2(-1.0, 1.0))
                    + self.sample_source(uv + texel * vec2(1.0, 1.0))
                    + self.sample_source(uv + texel * vec2(-1.0, -1.0))
                    + self.sample_source(uv + texel * vec2(1.0, -1.0))
                ) * 0.125
            return color
        }
    }

    set_type_default() do #(DrawGaussUpsample::script_shader(vm)){
        ..mod.draw.DrawQuad
        source_texture: texture_2d(float)

        sample_source: fn(uv: vec2) -> vec4 {
            return self.source_texture.sample(clamp(uv, vec2(0.0, 0.0), vec2(1.0, 1.0)))
        }

        pixel: fn() {
            // Tent offsets are HALF a source texel (one target texel at 2x upsample). The
            // exposed pyramid levels must keep a ratio-2 sigma ladder for the glass/tilt
            // log2(radius) mapping to stay smooth; full-texel offsets widen each re-home
            // stage enough to inflate deep levels ~35%, opening a visible blur jump at the
            // raw->re-homed level boundary.
            let size = self.source_texture.size()
            let texel = vec2(
                0.5 / max(size.x, 1.0),
                0.5 / max(size.y, 1.0)
            )
            let uv = self.pos
            return self.sample_source(uv) * 0.25
                + (
                    self.sample_source(uv + texel * vec2(1.0, 0.0))
                    + self.sample_source(uv + texel * vec2(-1.0, 0.0))
                    + self.sample_source(uv + texel * vec2(0.0, 1.0))
                    + self.sample_source(uv + texel * vec2(0.0, -1.0))
                ) * 0.125
                + (
                    self.sample_source(uv + texel * vec2(1.0, 1.0))
                    + self.sample_source(uv + texel * vec2(-1.0, 1.0))
                    + self.sample_source(uv + texel * vec2(1.0, -1.0))
                    + self.sample_source(uv + texel * vec2(-1.0, -1.0))
                ) * 0.0625
        }
    }

    set_type_default() do #(DrawGaussScene::script_shader(vm)){
        ..mod.draw.DrawQuad
        scene_texture: texture_2d(float)
        source_y_flip: uniform(0.0)
        source_offset: uniform(vec2(0.0, 0.0))
        source_scale: uniform(vec2(1.0, 1.0))

        pixel: fn() {
            let p = self.source_offset + self.pos * self.source_scale
            let uv = vec2(p.x, mix(p.y, 1.0 - p.y, self.source_y_flip))
            return self.scene_texture.sample(clamp(uv, vec2(0.0, 0.0), vec2(1.0, 1.0)))
        }
    }

    // A transition's frozen frame (`Window::begin_crossfade`), fading out
    // over whatever is drawn after it.
    set_type_default() do #(DrawWindowSnapshot::script_shader(vm)){
        ..mod.draw.DrawQuad
        snapshot: texture_2d(float)
        snapshot_alpha: uniform(1.0)

        pixel: fn() {
            let c = self.snapshot.sample(clamp(self.pos, vec2(0.0, 0.0), vec2(1.0, 1.0)))
            return vec4(c.xyz, 1.0) * self.snapshot_alpha
        }
    }

    set_type_default() do #(DrawSsaaResolve::script_shader(vm)){
        ..mod.draw.DrawQuad
        scene_texture: texture_2d(float)
        source_y_flip: uniform(0.0)

        // Downscale-resolve into the window: one bilinear tap = a 2x2 box average at supersample 2.
        pixel: fn() {
            let uv = vec2(self.pos.x, mix(self.pos.y, 1.0 - self.pos.y, self.source_y_flip))
            return self.scene_texture.sample(clamp(uv, vec2(0.0, 0.0), vec2(1.0, 1.0)))
        }
    }

    // The press ripple of the synthetic cursor (`/cursor` on the remote
    // bridge): a ring that grows and fades over `progress` 0..1.
    mod.widgets.DrawCursorRipple = mod.draw.DrawQuad {
        progress: instance(0.0)

        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            let c = self.rect_size * 0.5
            let r = mix(0.2, 0.5, self.progress) * min(self.rect_size.x, self.rect_size.y) - 1.5
            let fade = 1.0 - self.progress
            sdf.circle(c.x, c.y, r)
            sdf.fill_keep(vec4(1.0, 1.0, 1.0, 0.25 * fade))
            sdf.stroke(vec4(0.0, 0.0, 0.0, 0.6 * fade), 1.5)
            return sdf.result
        }
    }

    let WindowChrome = set_type_default() do #(WindowChrome::script_api(vm))
    mod.widgets.WindowChrome = WindowChrome
    let WindowDrag = set_type_default() do #(WindowDrag::script_api(vm))
    mod.widgets.WindowDrag = WindowDrag
    let WindowDevTools = set_type_default() do #(WindowDevTools::script_api(vm))
    mod.widgets.WindowDevTools = WindowDevTools
    let WindowDoubleClick = set_type_default() do #(WindowDoubleClick::script_api(vm))
    mod.widgets.WindowDoubleClick = WindowDoubleClick
    mod.widgets.ConfirmationSheet = #(ConfirmationSheet::register_widget(vm)){
        width: 0 height: 0
        panel := SolidView{
            visible: false width: Fill height: Fit flow: Down spacing: 6 padding: 12
            draw_bg.color: theme.color_bg_app
            title := Label{width: Fill height: Fit}
            details := Label{width: Fill height: Fit{max: FitBound.Rel{base: Base.Unused factor: 0.5}}}
            buttons := View{width: Fill height: Fit flow: Right{wrap: true} spacing: 8
                allow := ButtonFlat{text: "Allow"}
                decline := ButtonFlat{text: "Decline"}
            }
        }
    }
    mod.widgets.WindowBase = #(Window::register_widget(vm))
    mod.widgets.Window = set_type_default() do mod.widgets.WindowBase{
        demo: false
        depth_buffer: true
        show_caption_bar: true
        fullscreen_caption: true
        touch_first: false
        // The window chrome the theme declares (`WindowChrome`): the host's (follow), traffic
        // lights, the Windows buttons, or the app's own drawn chrome. A theme sets it as
        // `mod.widgets.Window.chrome = mod.widgets.WindowChrome.Lights`.
        chrome: WindowChrome.Follow
        // Where the window drags from (`WindowDrag`): its caption, or anywhere.
        drag: WindowDrag.Caption
        // Whether the window has the in-app developer tools (`WindowDevTools`): while the app
        // is being developed (Auto), always (On), or never (Off).
        dev_tools: WindowDevTools.Auto
        // What a double click on the caption does (`WindowDoubleClick`): maximise, or fullscreen.
        double_click: WindowDoubleClick.Maximize
        pass +: { clear_color: theme.color_bg_app }
        // The window's ground. A window clears to `pass.clear_color` and
        // draws nothing of its own, so today's pixels are the clear. A sheet
        // that lays a ground recipe (a gradient, grain, brushed lines, a
        // weave, a vignette) turns this on and replaces the pixel:
        //     mod.widgets.Window.show_bg = true
        //     mod.widgets.Window.draw_bg.pixel = fn() { ... }
        // Written out here rather than left to the view's defaults, so a
        // style switch back to a sheet without a ground turns it off again,
        // and a sheet that only turns it on gets the plain ground back.
        show_bg: false
        draw_bg +: {
            /** the ground a replaced pixel starts from */
            color: uniform(theme.color_bg_app)
            pixel: fn() {
                return Pal.premul(self.color)
            }
        }
        flow: Down
        nav_control: NavControl {}
        // CTRL+F10 records this window to local/screencap/*.mp4, picture and
        // sound (widgets/core/src/screen_cap.rs). Hardcoded like the caption bar:
        // inert and free until the key is pressed, which `dev_tools` allows.
        screen_cap: ScreenCap {}
        // SHIFT+F10 in-window annotation overlay & live progress pill
        // (widgets/core/src/live_annotate.rs). A template: built on first use,
        // never without `dev_tools`.
        live_annotate: LiveAnnotate {}
        // The in-app soft keyboard of a touch browser (widgets/core/src/virtual_keyboard/):
        // drawn over everything in the window's overlay, zero cost while closed.
        virtual_keyboard: VirtualKeyboard {}
        caption_bar := SolidView {
            visible: false
            // Its own draw list: a view redrawing every frame under the window (a 3D
            // viewport, a video) leaves the caption recorded as it was.
            new_batch: true

            flow: Right

            draw_bg +: {
                color: theme.color_app_caption_bar
                color_unfocused: uniform(vec4(-1.0))
                window_focus: instance(1.0)
                // A clear bar shows the window's ground. A window that clears see-through
                // (it paints its own ground, as the terminal does, translucent over the
                // desk) has none there, so the bar lays the theme's under itself: the
                // window sets `grounded` from its pass's clear colour (`Window::begin`).
                ground: uniform(theme.color_bg_app)
                grounded: instance(0.0)
                pixel: fn() {
                    var c = self.color
                    if self.color_unfocused.x >= 0.0 { c = self.color_unfocused.mix(self.color, self.window_focus) }
                    let laid = vec4(self.ground.rgb.mix(c.rgb, c.a), 1.0)
                    return Pal.premul(c.mix(laid, self.grounded))
                }
            }
            // Note: by default, the caption bar height is calculated at runtime
            // based on window chrome button geometry to ensure the buttons are vertically centered.
            // If you want to override this height with a fixed value, set the `caption_bar_height_override` on the Window itself.
            height: Fit
            // Under a window manager in a macOS-like style the traffic lights sit over the
            // left of the caption (`draw_hosted_controls`): their room, as macOS keeps it.
            // Also the bar's least height there, so a title-only caption is a real bar.
            hosted_controls_gap := View{visible: false width: 76 height: 28}
            // A sheet's caption writes here (Windows 2000's lays its title at the start). A
            // style reapply writes only what the template names (an inset only the sides it
            // names), so what a sheet may set is named, at its default too, as a number: else
            // the next style keeps the last one's.
            caption_label := View {
                width: Fill height: Fill flow: Right
                align: Center padding: 0
                // Off by default: an app id makepad ships no artwork for falls back
                // to a generic tile, so apps opt in with `caption_icon +: {visible: true}`.
                caption_icon := AppIcon{visible: false width: 16 height: 16 margin: Inset{right: 6}}
                label := Label {
                    text: "Makepad"
                    draw_text +: {
                        color_unfocused: uniform(vec4(-1.0))
                        window_focus: instance(1.0)
                        get_color: fn() {
                            if self.color_unfocused.x < 0.0 { return self.color }
                            return self.color_unfocused.mix(self.color, self.window_focus)
                        }
                    }
                }
            }
            voice_wave := VoiceWave {}
            // A new version is ready (a landed change the JIT could not patch in, or a rebuilt
            // JIT) and the app has unsaved work, so its restart waits (`AppMain::can_restart`):
            // shown with the app's reason, "Restart" restarts now with the app's state.
            restart_notice := View {
                visible: false
                width: Fit height: Fill flow: Right align: Align{y: 0.5} spacing: 6
                margin: Inset{left: 6 right: 6}
                restart_text := Label { text: "New version ready" }
                restart_button := ButtonFlat { text: "Restart" }
            }
            // Under `makepad run` the JIT ring sits here, at the caption's right (left of the
            // window buttons): an app's caption controls keep out of its room
            // (`Cx::caption_badge_room`, set in `sync_caption_bar_state`).
            jit_ring_gap := View{visible: false width: 0 height: 1}
            windows_buttons := View {
                visible: false
                width: Fit height: Fit margin: 0
                min := DesktopButton {
                    draw_bg.button_type: DesktopButtonType.WindowsMin
                    width: 46 height: 29
                    draw_bg +: {
                        color: theme.color_label_inner, color_hover: #000, color_down: #000
                        bg_color_hover: #E9E9E9, bg_color_down: #CCCCCC
                    }
                }
                max := DesktopButton {
                    draw_bg.button_type: DesktopButtonType.WindowsMax
                    width: 46 height: 29
                    draw_bg +: {
                        color: theme.color_label_inner, color_hover: #000, color_down: #000
                        bg_color_hover: #E9E9E9, bg_color_down: #CCCCCC
                    }
                }
                close := DesktopButton {
                    draw_bg.button_type: DesktopButtonType.WindowsClose
                    width: 46 height: 29 margin: 0
                    draw_bg +: {
                        color: theme.color_label_inner, color_hover: #FFF, color_down: #FFF
                        bg_color_hover: #E81123, bg_color_down: #F1707A
                    }
                }
            }
            web_fullscreen := View {
                visible: false
                width: Fit height: Fit
                fullscreen := DesktopButton {draw_bg.button_type: DesktopButtonType.Fullscreen width: 50 height: 36}
            }
        }
        window_menu := WindowMenu {
            main := MenuItem.Main{items:[@app_menu, @file_menu, @edit_menu, @selection_menu, @view_menu, @window_menu, @help_menu]}

            // App menu
            app_menu := MenuItem.Sub { name:"Makepad" items:[@about, @line1, @settings, @line2, @quit] }
            about := MenuItem.Item { name:"About Makepad" key: KeyCode.Escape enabled: true }
            line1 := MenuItem.Line {}
            settings := MenuItem.Item { name:"Settings..." key: KeyCode.Comma enabled: true }
            line2 := MenuItem.Line {}
            quit := MenuItem.Item { name:"Quit Makepad" key: KeyCode.KeyQ enabled: true }

            // File menu
            file_menu := MenuItem.Sub { name:"File" items:[@new_file, @new_window, @line3, @open, @line4, @save, @save_as, @line5, @close_editor, @close_window] }
            new_file := MenuItem.Item { name:"New File" key: KeyCode.KeyN enabled: true }
            new_window := MenuItem.Item { name:"New Window" shift: true key: KeyCode.KeyN enabled: true }
            line3 := MenuItem.Line {}
            open := MenuItem.Item { name:"Open..." key: KeyCode.KeyO enabled: true }
            line4 := MenuItem.Line {}
            save := MenuItem.Item { name:"Save" key: KeyCode.KeyS enabled: true }
            save_as := MenuItem.Item { name:"Save As..." shift: true key: KeyCode.KeyS enabled: true }
            line5 := MenuItem.Line {}
            close_editor := MenuItem.Item { name:"Close Editor" key: KeyCode.KeyW enabled: true }
            close_window := MenuItem.Item { name:"Close Window" shift: true key: KeyCode.KeyW enabled: true }

            // Edit menu
            edit_menu := MenuItem.Sub { name:"Edit" items:[@undo, @redo, @line6, @cut, @copy, @paste, @line7, @find, @replace, @line8, @find_in_files, @replace_in_files] }
            undo := MenuItem.Item { name:"Undo" key: KeyCode.KeyZ enabled: true }
            redo := MenuItem.Item { name:"Redo" shift: true key: KeyCode.KeyZ enabled: true }
            line6 := MenuItem.Line {}
            cut := MenuItem.Item { name:"Cut" key: KeyCode.KeyX enabled: true }
            copy := MenuItem.Item { name:"Copy" key: KeyCode.KeyC enabled: true }
            paste := MenuItem.Item { name:"Paste" key: KeyCode.KeyV enabled: true }
            line7 := MenuItem.Line {}
            find := MenuItem.Item { name:"Find" key: KeyCode.KeyF enabled: true }
            replace := MenuItem.Item { name:"Replace" key: KeyCode.KeyH enabled: true }
            line8 := MenuItem.Line {}
            find_in_files := MenuItem.Item { name:"Find in Files" shift: true key: KeyCode.KeyF enabled: true }
            replace_in_files := MenuItem.Item { name:"Replace in Files" shift: true key: KeyCode.KeyH enabled: true }

            // Selection menu
            selection_menu := MenuItem.Sub { name:"Selection" items:[@select_all] }
            select_all := MenuItem.Item { name:"Select All" key: KeyCode.KeyA enabled: true }

            // View menu
            view_menu := MenuItem.Sub { name:"View" items:[@zoom_in, @zoom_out, @line9, @fullscreen] }
            zoom_in := MenuItem.Item { name:"Zoom In" key: KeyCode.Equals enabled: true }
            zoom_out := MenuItem.Item { name:"Zoom Out" key: KeyCode.Minus enabled: true }
            line9 := MenuItem.Line {}
            fullscreen := MenuItem.Item { name:"Enter Full Screen" key: KeyCode.ReturnKey enabled: true }

            // Window menu
            window_menu := MenuItem.Sub { name:"Window" items:[@minimize, @zoom, @line10, @all_to_front] }
            minimize := MenuItem.Item { name:"Minimize" key: KeyCode.KeyM enabled: true }
            zoom := MenuItem.Item { name:"Zoom" key: KeyCode.Escape enabled: true }
            line10 := MenuItem.Line {}
            all_to_front := MenuItem.Item { name:"Bring All to Front" key: KeyCode.Escape enabled: true }

            // Help menu
            help_menu := MenuItem.Sub { name:"Help" items:[@help_about] }
            help_about := MenuItem.Item { name:"Makepad Help" key: KeyCode.Escape enabled: true }
        }
        body := KeyboardView {
            width: Fill height: Fill
            keyboard_min_shift: 30
        }
        // The AI chat overlay (the `ai` family, ai_slot.rs): F10 in an app
        // that links the aichat crate, filled by name from it, inert under
        // the window manager, zero cost while off. Without the family it is
        // an empty hidden view and F10 reaches the app.
        ai_chat := AiChatSlot {}
        // The design-feedback overlay (the `tweaker` family, tweaker.rs):
        // hardcoded like the caption bar, inert unless --remote, zero cost
        // while off. Without the family it is an empty hidden view.
        tweaker := Tweaker {}
        confirmation := mod.widgets.ConfirmationSheet{}

        // Under a window manager in a macOS-like style, the app's own caption carries
        // these (`hosted_mac_controls`); the WM draws no title bar for it.
        hosted_close: DesktopButton{width: 20 height: 20 draw_bg.button_type: DesktopButtonType.MacClose}
        hosted_min: DesktopButton{width: 20 height: 20 draw_bg.button_type: DesktopButtonType.MacMin}
        hosted_max: DesktopButton{width: 20 height: 20 draw_bg.button_type: DesktopButtonType.MacMax}
        cursor: MouseCursor.Default
        mouse_cursor_size: vec2(24 24)
        draw_cursor: mod.widgets.DrawMouseCursor {}
        draw_synthetic_cursor: mod.widgets.DrawMouseCursor {}
        draw_synthetic_ripple: mod.widgets.DrawCursorRipple {}
        draw_note +: {
            color: theme.color_label_inner
            text_style: theme.font_regular{font_size: theme.font_size_p}
        }
        window +: {
            inner_size: vec2(1024 768)
        }
    }

}

#[derive(Script, Widget)]
pub struct Window {
    #[source]
    source: ScriptObjectRef,
    //#[rust] caption_size: Vec2d,
    #[live]
    last_mouse_pos: Vec2d,
    #[live]
    mouse_cursor_size: Vec2d,
    #[live]
    demo: bool,
    #[live]
    show_caption_bar: bool,
    /// The stock caption under a window manager although `show_caption_bar` is off: an app that
    /// fills its own screen with its content is a window among others there, to move and close.
    #[live]
    caption_under_wm: bool,
    /// Whether the caption (with the app's controls in it) stays while the window is
    /// fullscreen. False: fullscreen is the content alone (a remote desktop's picture); the app
    /// keeps its keyboard shortcuts as the way around.
    #[live]
    fullscreen_caption: bool,
    /// Whether an app's caption controls show as a toolbar where the window has no chrome of
    /// its own (the phone, the browser, a bare screen). False: a caption whose controls only make
    /// sense on a desktop leaves no bar at the top there.
    #[live(true)]
    caption_toolbar_without_chrome: bool,
    /// Touch-first appliance display (e.g. embedded oscilloscope touchscreen): suppresses the
    /// software direct-display mouse cursor overlay.
    #[live]
    touch_first: bool,
    /// The chrome the theme declares (`resolve_chrome`).
    #[live]
    chrome: WindowChrome,
    /// Where the window drags from (`WindowDrag`).
    #[live]
    drag: WindowDrag,
    /// What a double click on the caption does (`WindowDoubleClick`).
    #[live]
    double_click: WindowDoubleClick,
    /// The last press in a drag-anywhere window: when and where, for its double click.
    #[rust]
    drag_last_press: Option<(f64, Vec2d)>,
    /// The shape the direct display's cursor quad shows: a new one patches the quad in place.
    #[rust]
    drawn_cursor: MouseCursor,
    #[rust]
    caption_has_content: Option<bool>,
    /// An app's `caption_window_gap` in its caption bar (empty when it has none), looked up
    /// once per apply: the sync that shows or hides it runs on every draw.
    #[rust]
    caption_window_gap: Option<WidgetRef>,
    #[rust]
    caption_controls: CaptionControls,
    /// Whether this widget should create its native surface during initial
    /// construction. The stable window id and widget tree still exist when
    /// false, so the owner can explicitly create the surface later.
    #[live(true)]
    create_on_start: bool,
    #[rust]
    initial_create_policy_applied: bool,
    #[rust]
    demo_next_frame: NextFrame,
    /// The window controls an app draws in its own caption under a window manager in a
    /// macOS-like style (traffic lights, left of the caption, in the gap macOS apps keep
    /// for them). Other styles use `windows_buttons`.
    #[live]
    hosted_close: WidgetRef,
    #[live]
    hosted_min: WidgetRef,
    #[live]
    hosted_max: WidgetRef,
    /// Hosted by the WM and drawing its own caption with the traffic lights.
    #[rust]
    hosted_mac_controls: bool,
    /// Where the traffic lights were drawn (the caption's drag query leaves them alone).
    #[rust]
    hosted_controls_rect: Rect,
    #[live]
    cursor_draw_list: DrawList2d,
    #[live]
    draw_cursor: DrawQuad,
    /// The remote bridge's synthetic cursor (`/cursor`), drawn into this
    /// window's pass so grabs and captures show where input goes.
    #[live]
    draw_synthetic_cursor: DrawQuad,
    #[live]
    draw_synthetic_ripple: DrawQuad,
    #[new]
    synthetic_cursor_list: DrawList2d,
    #[new]
    drag_visual_list: DrawList2d,
    #[rust]
    drag_visual_drawn: bool,
    /// The cursor state last drawn (its generation), 0 when none was.
    #[rust]
    synthetic_cursor_drawn: u64,
    #[rust]
    synthetic_cursor_frame: NextFrame,
    //#[live] debug_view: DebugView,
    //#[live] performance_view: PerformanceView,
    #[live]
    nav_control: NavControl,
    /// Whether the window has the in-app developer tools (`WindowDevTools`).
    #[live]
    dev_tools: WindowDevTools,
    /// `set_dev_tools_enabled`'s answer, which a re-apply of the template leaves alone.
    #[rust]
    dev_tools_set: Option<bool>,
    #[rust(developing())]
    developing: bool,
    /// Ctrl+F10 screen recorder. Hardcoded here so every app can record
    /// itself; Window owns it so the capture sink can be bound to THIS
    /// window rather than whichever one presents first.
    #[live]
    screen_cap: ScreenCap,
    /// The template of the Shift+F10 annotation overlay and live progress pill.
    #[live]
    live_annotate: ScriptObjectRef,
    /// The overlay, built on first use (`build_annotate`): more than half of a window's
    /// construction time otherwise.
    #[rust]
    annotate: Option<Box<LiveAnnotate>>,
    /// Watches the AI status files while the developer tools are on.
    #[rust]
    ai_status_watch: Option<AppStatusWatcher>,
    /// The in-app (renderstack) soft keyboard: up while a text field has the focus on a touch
    /// browser. Zero draw/event overhead while closed.
    #[live]
    virtual_keyboard: VirtualKeyboard,
    #[rust]
    managed_close_pending: bool,
    #[rust]
    managed_quit_pending: bool,
    #[live]
    window: ScriptWindowHandle,
    #[live]
    draw_gauss_downsample: DrawGaussDownsample,
    #[live]
    draw_gauss_upsample: DrawGaussUpsample,
    #[live]
    draw_gauss_scene: DrawGaussScene,
    #[live]
    draw_ssaa_resolve: DrawSsaaResolve,
    #[live]
    draw_snapshot: DrawWindowSnapshot,
    /// A line over the frozen picture while a crossfade waits on its change
    /// (`set_crossfade_note`, e.g. "Compiling shaders…"), centred in the
    /// caption bar; nothing unless an app sets one.
    #[live]
    draw_note: DrawText,
    #[rust]
    crossfade_note: String,
    /// An app-drawn caption (`set_drag_region`): the area that drags the
    /// window like the caption bar does, and the controls on it that are
    /// the app's. Used while the stock caption bar is hidden.
    #[rust]
    drag_region: Option<(WidgetRef, Vec<WidgetRef>)>,
    /// Widgets registered with `set_drag_clients` keep their presses in a drag-anywhere window.
    #[rust]
    drag_clients: Vec<WidgetRef>,
    /// A transition in progress: nothing exists for a window that never
    /// asks for one.
    #[rust]
    crossfade: Option<Crossfade>,
    #[rust]
    crossfade_frame: NextFrame,
    #[new]
    crossfade_list: DrawList2d,
    /// The crossfade list holds a quad that must be cleared.
    #[rust]
    crossfade_drawn: bool,
    #[rust]
    use_gauss_capture: bool,
    #[rust]
    use_ssaa: bool,
    /// The exploded z-layer view is routing this window's content through its
    /// own body pass this frame.
    #[rust]
    use_sploded: bool,
    #[rust(GaussStack::new(vm.cx_mut()))]
    gauss_stack: GaussStack,
    #[rust(SsaaStack::new(vm.cx_mut()))]
    ssaa_stack: SsaaStack,
    #[rust(SplodedStack::new(vm.cx_mut()))]
    sploded_stack: SplodedStack,
    #[new]
    overlay: Overlay,
    #[new]
    main_draw_list: DrawList2d,
    #[live]
    pass: ScriptDrawPass,
    /// Allocate and attach a `DepthD32` buffer on the window's root pass.
    /// Defaults to `true` for widgets that layer ink with `draw_depth`
    /// (`TabBar`, `Dock`, `Chart`, `MapView`); windows whose root pass only
    /// composites offscreen viewports and flat painter's-order UI can set
    /// `depth_buffer: false` to omit the window-sized depth attachment.
    #[live(true)]
    depth_buffer: bool,
    #[rust]
    depth_buffer_attached: Option<bool>,
    #[new]
    depth_texture: Texture,
    #[live]
    show_performance_view: bool,
    #[rust]
    has_focus: bool,
    /// Whether the platform has ever said whether this window has focus.
    /// A window never told (a hidden window, a host that does not forward
    /// focus) counts as focused for cancel gestures: the keys it receives
    /// are its own, and without this an open modal in it never owned Escape.
    #[rust]
    focus_known: bool,
    /// The calculated value of the caption bar height, a value that will result in
    /// the window chrome buttons being nicely vertically centered within the caption bar.
    /// `None` means no geometry has been reported by the platform yet.
    #[rust]
    system_caption_bar_height: Option<f64>,
    /// The last system-bar (status/navigation bar) icon tint pushed to the
    /// platform: `Some(true)` for dark icons, `Some(false)` for light icons.
    /// Used to only emit a platform op when the resolved value actually changes.
    #[rust]
    system_bar_dark_icons: Option<bool>,
    /// What the WM was last told of the window's buttons (`leaves_buttons_to_wm`): told
    /// again only when it changes.
    #[rust]
    wm_buttons_said: Option<bool>,
    /// Cached `(caption_bar visible, caption rect, buttons rect, caption bar area)` for
    /// `WindowDragQuery`. It is refreshed only after layout finishes, so a synchronous native
    /// hit-test between configure and redraw cannot preserve rectangles from the previous
    /// window size.
    ///
    /// That event fires once per `WM_NCHITTEST` — i.e. on every mouse move on Windows — and
    /// resolving the views + their areas each time runs widget-tree lookups, a real source of
    /// scroll jitter when the mouse is moved during a fling.
    ///
    /// The area is what the caption question passes as its own (see
    /// `caption_press_is_clients`). A cached handle is a handle from an earlier draw, which is
    /// exactly what `is_mouse_held_outside` matches by owner rather than by handle.
    #[rust]
    drag_query_cache: Option<(bool, Rect, Rect, Area)>,
    /// Whether a completed draw has made this frame's areas authoritative, so a geometry
    /// computed now may be cached. Between a configure and the redraw that answers it the
    /// areas still describe the previous size, and a query in that window is answered live
    /// without being stored.
    #[rust]
    drag_query_layout_valid: bool,
    /// The focus and ground the caption bar was last given (`begin`): its own draw list
    /// (`new_batch`) records them again only when they change.
    #[rust]
    caption_instances: Option<[f32; 2]>,
    /// The caption-layout inputs (show_caption_bar, height override, system caption height) that
    /// `drag_query_cache` was last computed against. When they change without a platform
    /// `WindowGeomChange` (e.g. a live/DSL reload toggling the caption), we drop the cache in
    /// `ensure_initialized`.
    #[rust]
    caption_query_sig: Option<(bool, Option<f64>, Option<f64>)>,
    /// The source title last synced, compared before allocating the displayed title.
    #[rust]
    last_synced_title: Option<String>,
    /// The postponed restart's reason the caption shows (`restart_notice`).
    #[rust]
    restart_notice: Option<String>,
    #[rust]
    caption_centering_inputs: Option<(f64, f64)>,
    /// The fewest letters of an ellipsized `Overlay` caption title worth showing: with room
    /// for fewer, the caption shows no title. Zero shows whatever fits, down to a lone ellipsis.
    #[live(3)]
    caption_title_min_letters: usize,
    /// How an `Overlay` caption label's title was last laid out.
    #[rust]
    caption_title_layout: Option<CaptionTitleLayout>,
    /// The caption last reported to the platform (`CxOsOp::SetWindowCaption`).
    #[rust]
    caption_reported: Option<(Rect, Rect, bool)>,
    #[deref]
    view: View,

    // testing
    #[rust]
    draw_state: DrawStateWrap<DrawState>,
    #[rust]
    initialized: bool,
}

fn apply_initial_create_policy(
    cx: &mut Cx,
    window: &WindowHandle,
    create_on_start: bool,
) -> bool {
    !create_on_start && window.cancel_initial_create(cx)
}

impl ScriptHook for Window {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        scope: &mut Scope,
        value: ScriptValue,
    ) {
        if let Some(annotate) = self.annotate.as_mut().filter(|_| apply.is_reload()) {
            annotate.script_apply(vm, apply, scope, self.live_annotate.as_object().into());
        }
        self.caption_has_content = None;
        self.caption_window_gap = None;
        self.caption_centering_inputs = None;
        // Nothing shows or hides the caption icon at run time: whether it shows is the
        // template's (an app's opt-in, a sheet's caption). A style reapply keeps every
        // widget's visibility as it stands, so the window takes the icon's from the new one.
        if matches!(apply, Apply::ScriptReapply) {
            let mut at = value;
            for id in [id!(caption_bar), id!(caption_label), id!(caption_icon), id!(visible)] {
                at = at.as_object().map_or(ScriptValue::NIL, |obj| vm.value(obj, id));
            }
            if let Some(shown) = at.as_bool() {
                let icon = self.view.child(id!(caption_bar)).child(id!(caption_label)).child(id!(caption_icon));
                icon.set_visible(vm.cx_mut(), shown);
            }
        }
        // A host window manager reads it from the drag query's answer. Its captions maximise on a
        // double click; only a window that drags by its content keeps its own.
        self.window.handle.set_double_click_fullscreen(vm.cx_mut(), self.double_click == WindowDoubleClick::Fullscreen && self.drag == WindowDrag::Window);
        if !self.create_on_start && !self.initial_create_policy_applied {
            apply_initial_create_policy(vm.cx_mut(), &self.window.handle, false);
            self.initial_create_policy_applied = true;
        }
    }
}

#[derive(Clone)]
enum DrawState {
    Drawing,
}

#[derive(Clone, Debug, Default)]
pub enum WindowAction {
    EventForOtherWindow,
    /// `begin_crossfade`'s picture is frozen (or cannot be): make the
    /// change now; it is revealed through the fade.
    CrossfadeReady,
    WindowClosed,
    WindowGeomChange(WindowGeomChangeEvent),
    #[default]
    None,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGaussDownsample {
    #[deref]
    draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGaussUpsample {
    #[deref]
    draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGaussScene {
    #[deref]
    draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWindowSnapshot {
    #[deref]
    draw_super: DrawQuad,
}

/// A frozen frame fading out over the new one.
struct Crossfade {
    texture: Texture,
    secs: f64,
    asked_at: f64,
    /// Held fully frozen after ready until `start_crossfade` (or
    /// [`CROSSFADE_HOLD`]): for a change that lands a while after it is made.
    hold: bool,
    ready_at: Option<f64>,
    /// `start_crossfade` was called: the fade begins once the change has
    /// been drawn for [`CROSSFADE_SETTLE`] frames (what lays itself out a
    /// frame late has landed).
    start_asked: bool,
    settle: u32,
    /// The draws left out of frames so far (not ready: a pipeline still
    /// compiling), as last seen: the fade waits for frames that add none.
    skips_seen: u64,
    /// When the change was said to be drawn (`start_crossfade`).
    start_asked_at: Option<f64>,
    /// When the fade began.
    started: Option<f64>,
}

/// How long a snapshot may take to arrive before the change goes ahead
/// without one (a window that is not painting).
const CROSSFADE_WAIT: f64 = 0.5;
/// The longest a held crossfade waits for its change to be drawn.
/// The longest a held crossfade waits for its change to draw whole: a new
/// style's shaders can take seconds to compile the first time.
const CROSSFADE_HOLD: f64 = 8.0;
/// Complete frames in a row (none of their draws waiting on the GPU) a
/// started crossfade needs before it fades.
const CROSSFADE_SETTLE: u32 = 3;

/// Resolve (downscale) shader for full-window supersampling: samples the supersized scene
/// texture into the window framebuffer. See `DrawSsaaResolve` shader in the Window script.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsaaResolve {
    #[deref]
    draw_super: DrawQuad,
}

/// The space between an `Overlay` caption label's title and anything else in the caption bar.
const CAPTION_TITLE_SPACING: f64 = 6.0;

#[derive(Default)]
struct CaptionControls {
    children: Vec<LiveId>,
    positions: [Option<usize>; 3],
    missing: Option<WidgetRef>,
}

impl CaptionControls {
    fn resolve(&mut self, bar: &WidgetRef) -> [WidgetRef; 3] {
        let names = [id!(voice_wave), id!(windows_buttons), id!(web_fullscreen)];
        let Some(view) = bar.borrow::<View>() else { return names.map(|name| bar.child(name)) };
        // Keep positions, so replacing a widget at the same position takes
        // effect immediately. Reordering or renaming children rebuilds them.
        if self.children.iter().copied().ne(view.children.iter().map(|(id, _)| *id)) {
            self.children.clear();
            self.children.extend(view.children.iter().map(|(id, _)| *id));
            self.positions = names.map(|name| self.children.iter().position(|id| *id == name));
        }
        std::array::from_fn(|i| match self.positions[i] {
            Some(at) if !view.children[at].1.is_empty() => view.children[at].1.clone(),
            // child() also handles a later match behind an unfilled slot.
            Some(_) => bar.child(names[i]),
            // Only the caption reads this handle's visibility and area.
            None => self.missing.get_or_insert_with(WidgetRef::empty).clone(),
        })
    }
}

/// How an `Overlay` caption label's title was last laid out, so we only redo that after something changes.
#[derive(Clone, Debug, PartialEq)]
struct CaptionTitleLayout {
    /// The whole title, before any ellipsizing.
    full_title: String,
    /// The whole title's width, which changes along with the label's font.
    full_title_width: f64,
    /// The caption label's rect.
    caption_label_rect: Rect,
    /// The left and right edges of the gap that the title goes in.
    gap: (f64, f64),
    /// The title as shown, which is ellipsized if the whole one didn't fit.
    shown_title: String,
    /// The title label's left and right margins that put the shown title in place.
    margins: (f64, f64),
    /// The `caption_title_min_letters` it was ellipsized with.
    min_letters: usize,
}

/// Full-window supersampling (SSAA) factor: renders the whole UI at NxN device pixels and
/// downscales it — clean AA but costly, so it's off by default (the analytic AA covers most of
/// it for free). Opt in with `MAKEPAD_SUPERSAMPLE` = 2 (clamped <=4).
fn supersample_factor() -> f64 {
    // Read the env var once and cache it: begin()/end() query this every frame per window, and
    // std::env::var allocates a String each call. The factor can't change over a process's life.
    static FACTOR: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *FACTOR.get_or_init(|| {
        std::env::var("MAKEPAD_SUPERSAMPLE")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(1.0)
            .clamp(1.0, 4.0)
    })
}

/// Fullscreen content and controls registered as drag clients keep their presses.
/// The rest of a drag-anywhere window acts as its handle.
fn classify_drag_anywhere(
    fullscreen: bool,
    clients: &[Rect],
    point: Vec2d,
) -> WindowDragQueryResponse {
    if fullscreen || clients.iter().any(|r| r.size != Vec2d::default() && r.contains(point)) {
        WindowDragQueryResponse::Client
    } else {
        WindowDragQueryResponse::Caption
    }
}

fn classify_window_drag_query(
    visible: bool,
    caption_rect: Rect,
    buttons_rect: Rect,
    transitional_buttons_rect: Rect,
    point: Vec2d,
) -> WindowDragQueryResponse {
    if !visible {
        return WindowDragQueryResponse::NoAnswer;
    }
    let hits_buttons = (buttons_rect.size != Vec2d::default() && buttons_rect.contains(point))
        || (transitional_buttons_rect.size != Vec2d::default()
            && transitional_buttons_rect.contains(point));
    if hits_buttons {
        WindowDragQueryResponse::Client
    } else if caption_rect.contains(point) {
        WindowDragQueryResponse::Caption
    } else {
        WindowDragQueryResponse::NoAnswer
    }
}

fn configured_window_buttons_rect(buttons_rect: Rect, configured_rect: Rect) -> Rect {
    if buttons_rect.size == Vec2d::default() || configured_rect.size == Vec2d::default() {
        return configured_rect;
    }
    Rect {
        pos: dvec2(
            configured_rect.pos.x + configured_rect.size.x - buttons_rect.size.x,
            buttons_rect.pos.y,
        ),
        size: buttons_rect.size,
    }
}

fn configured_window_caption_rect(caption_rect: Rect, configured_size: Vec2d) -> Rect {
    if caption_rect.size == Vec2d::default() || configured_size == Vec2d::default() {
        return caption_rect;
    }
    Rect {
        pos: caption_rect.pos,
        size: dvec2(
            (configured_size.x - caption_rect.pos.x).max(0.0),
            caption_rect.size.y,
        ),
    }
}

/// Body target for the exploded z-layer view.
///
/// The explode is a camera on a PASS, so which pass it goes on decides what
/// tilts. Putting it on the window pass tilts everything — including the
/// tweaker's panel, which then cannot be read or clicked. So while the mode is
/// up the window's own content renders into this child pass, that pass carries
/// the explode camera, and the resulting texture is composited back into the
/// window pass by a flat quad. Overlays bound to the window pass — the panel,
/// its popups, tooltips — draw over that composite completely untouched.
///
/// The pass and its textures are allocated once with the window (recycling a
/// `DrawPass` at runtime leaks its render target on Metal), but a render target
/// is only ever allocated on the first pass draw, so an app that never opens
/// the mode pays no GPU memory for this.
struct SplodedStack {
    scene_pass: DrawPass,
    scene_draw_list: DrawList2d,
    scene_texture: Texture,
    _scene_depth_texture: Texture,
    /// The tweaker's hover / pinned outlines, drawn INSIDE the exploded pass
    /// on their widgets' own planes. Its own list so a hover change redraws
    /// the marks alone, not the app.
    mark_draw_list: DrawList2d,
    mark_outline: Option<Box<DrawSplodedHairline>>,
}

impl SplodedStack {
    fn new(cx: &mut Cx) -> Self {
        let scene_pass = DrawPass::new_with_name(cx, "sploded_body");
        let scene_draw_list = DrawList2d::new(cx);
        let scene_texture = Texture::new_with_format(
            cx,
            TextureFormat::RenderBGRAu8 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        let scene_depth_texture = Texture::new_with_format(
            cx,
            TextureFormat::DepthD32 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        scene_pass.set_color_texture(
            cx,
            &scene_texture,
            DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)),
        );
        scene_pass.set_depth_texture(cx, &scene_depth_texture, DrawPassClearDepth::ClearWith(1.0));
        scene_pass.set_live_with_parent(cx, true);
        Self {
            scene_pass,
            scene_draw_list,
            scene_texture,
            _scene_depth_texture: scene_depth_texture,
            mark_draw_list: DrawList2d::new(cx),
            mark_outline: None,
        }
    }

    /// The tweaker's marks, last in the body pass so they paint over the
    /// app on their planes. Each mark's draw call is created with
    /// `nesting_depth` set to the mark's level — that is the only thing that
    /// decides which plane a call renders on while the mode is up.
    fn draw_marks(&mut self, cx: &mut Cx2d) {
        cx.sploded_set_mark_list(self.mark_draw_list.id());
        // `begin_always`, like the scene list: a walk here would register a
        // deferred Fill on the pass root turtle moments before that turtle
        // ends, and the window's own deferred walks then resolve against the
        // wrong turtle (an index-out-of-bounds in `resolve_fill`, contained
        // at the display-link boundary — which reads as the app hanging).
        self.mark_draw_list.begin_always(cx);
        let (hover, pinned) = cx.sploded_marks();
        if hover.is_some() || pinned.is_some() {
            if self.mark_outline.is_none() {
                let outline =
                    cx.with_vm(|vm| DrawSplodedHairline::script_new_with_default(vm));
                self.mark_outline = Some(Box::new(outline));
            }
            let mut outline = self.mark_outline.take().unwrap();
            let saved_depth = cx.nesting_depth;
            if let Some(mark) = pinned {
                cx.nesting_depth = mark.level as usize;
                outline.draw_mark(cx, mark.rect, mark.level, 2.0, 2.5);
            }
            if let Some(mark) = hover {
                if Some(mark) != pinned {
                    cx.nesting_depth = mark.level as usize;
                    outline.draw_mark(cx, mark.rect, mark.level, 1.0, 1.5);
                }
            }
            cx.nesting_depth = saved_depth;
            self.mark_outline = Some(outline);
        }
        self.mark_draw_list.end(cx);
    }

    fn begin_scene(&mut self, cx: &mut Cx2d) {
        let dpi = cx.current_dpi_factor();
        let size = cx.current_pass_size();
        self.scene_pass.set_size(cx, size);
        cx.make_child_pass(&self.scene_pass);
        cx.begin_pass(&self.scene_pass, Some(dpi));
        // The explode camera goes on THIS pass and nowhere else. Setting it
        // here — before any content is emitted — also means the CPU-side slug
        // text matrix, which bakes `camera_view` at draw time, is correct on
        // the very first exploded frame instead of one frame late.
        let pass_id = self.scene_pass.draw_pass_id();
        let params = cx.sploded_params(size);
        cx.passes[pass_id].sploded = params;
        let uniforms_gen = cx.next_uniform_gen();
        cx.passes[pass_id].set_ortho_matrix(dvec2(0.0, 0.0), size, uniforms_gen);
        self.scene_draw_list.begin_always(cx);
        let pass_size = cx.current_pass_size();
        cx.begin_root_turtle(pass_size, Layout::flow_overlay());
        // Only the body explodes: scope frames are emitted into lists bound
        // to this pass, nowhere else (the panel stays flat and frameless).
        cx.sploded_scene = Some(pass_id);
    }

    fn end_scene(&mut self, cx: &mut Cx2d) {
        cx.sploded_scene = None;
        self.draw_marks(cx);
        cx.end_pass_sized_turtle();
        self.scene_draw_list.end(cx);
        cx.end_pass(&self.scene_pass);
    }

    /// Composite the exploded body back into the window pass, flat and 1:1.
    fn draw_resolve(&mut self, cx: &mut Cx2d, resolve: &mut DrawSsaaResolve, root_size: Vec2d) {
        // Same orientation as the gauss compositor, NOT the SSAA one: this
        // pass renders at the window's own dpi, so its texture comes back
        // top-down like every render texture (the platform's Y law).
        let source_y_flip = 0.0;
        resolve
            .draw_vars
            .set_uniform(cx, id!(source_y_flip), &[source_y_flip]);
        resolve.draw_vars.set_texture(0, &self.scene_texture);
        resolve.draw_abs(
            cx,
            Rect {
                pos: dvec2(0.0, 0.0),
                size: root_size,
            },
        );
    }
}

/// Full-window supersampling target: render the UI into a `supersample`x offscreen pass, then a resolve quad downscales it.
struct SsaaStack {
    scene_pass: DrawPass,
    scene_draw_list: DrawList2d,
    scene_texture: Texture,
    _scene_depth_texture: Texture,
}

impl SsaaStack {
    fn new(cx: &mut Cx) -> Self {
        let scene_pass = DrawPass::new_with_name(cx, "ssaa_scene");
        let scene_draw_list = DrawList2d::new(cx);
        let scene_texture = Texture::new_with_format(
            cx,
            TextureFormat::RenderBGRAu8 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        let scene_depth_texture = Texture::new_with_format(
            cx,
            TextureFormat::DepthD32 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        scene_pass.set_color_texture(
            cx,
            &scene_texture,
            DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)),
        );
        scene_pass.set_depth_texture(cx, &scene_depth_texture, DrawPassClearDepth::ClearWith(1.0));
        scene_pass.set_live_with_parent(cx, true);
        Self {
            scene_pass,
            scene_draw_list,
            scene_texture,
            _scene_depth_texture: scene_depth_texture,
        }
    }

    /// Begin rendering the whole UI into the supersized scene pass. The dpi override
    /// (dpi * supersample) inflates only the render-target pixel density + viewport; the pass
    /// rect (logical layout size) is copied from the parent window pass, so layout/hit-testing
    /// are unchanged — only rasterization happens at higher resolution.
    fn begin_scene(&mut self, cx: &mut Cx2d, supersample: f64) {
        let dpi = cx.current_dpi_factor();
        // Logical size of the window pass. Set it explicitly on the scene pass (like the gauss
        // mip passes do): begin_pass(Some(dpi)) does NOT auto-inherit the parent rect, so without
        // set_size get_pass_rect returns None and the GL backend panics. With the dpi override =
        // dpi*supersample, the same logical size rasterizes into a supersample-x device texture.
        let size = cx.current_pass_size();
        self.scene_pass.set_size(cx, size);
        cx.make_child_pass(&self.scene_pass);
        cx.begin_pass(&self.scene_pass, Some(dpi * supersample));
        self.scene_draw_list.begin_always(cx);
        let pass_size = cx.current_pass_size();
        cx.begin_root_turtle(pass_size, Layout::flow_overlay());
    }

    fn end_scene(&mut self, cx: &mut Cx2d) {
        cx.end_pass_sized_turtle();
        self.scene_draw_list.end(cx);
        cx.end_pass(&self.scene_pass);
    }

    /// Draw the single fullscreen resolve quad into the (now-active) window pass, sampling the
    /// supersized scene texture with LINEAR (== a 2x2 box for supersample==2).
    fn draw_resolve(&mut self, cx: &mut Cx2d, resolve: &mut DrawSsaaResolve, root_size: Vec2d) {
        // The supersized scene is an ordinary render texture: top-left rows
        // like every other (the platform's Y law), sampled as stored. With
        // the flip this resolve mirrored the whole window on Metal.
        let source_y_flip = 0.0;
        resolve
            .draw_vars
            .set_uniform(cx, id!(source_y_flip), &[source_y_flip]);
        resolve.draw_vars.set_texture(0, &self.scene_texture);
        resolve.draw_abs(
            cx,
            Rect {
                pos: dvec2(0.0, 0.0),
                size: root_size,
            },
        );
    }
}

impl Window {
    fn caption_contains_app_content(&mut self, cx: &mut Cx) -> bool {
        if let Some(content) = self.caption_has_content {
            return content;
        }
        // Preserve the actual app widgets and their identities/handlers. A
        // stock title-only caption does not need a second row inside a WM tile.
        let label_content = self.view(cx, ids!(caption_label)).borrow().is_some_and(|view| {
            view.children.iter().any(|(id, _)| !matches!(*id, id!(caption_icon) | id!(label)))
        });
        let bar_content = self.view(cx, ids!(caption_bar)).borrow().is_some_and(|view| {
            view.children.iter().any(|(id, _)| !matches!(*id,
                id!(hosted_controls_gap) | id!(caption_label) | id!(voice_wave) | id!(restart_notice) | id!(jit_ring_gap) | id!(windows_buttons) | id!(web_fullscreen)))
        });
        let content = label_content || bar_content;
        self.caption_has_content = Some(content);
        content
    }

    /// One line per click on a caption button, saying whose it was: input injected by a command
    /// (its agent and process) or the window system's (the person's pointer, or a remote viewer's).
    /// Apps closed by their caption's button and nothing said who clicked it.
    fn say_caption_click(&self, cx: &Cx, button: &str) {
        let by = cx.injected_by().map_or_else(|| "the window system's input".to_string(), |who| format!("a click injected by {who}"));
        log!("window {}: its caption's {button} button: {by}", self.window.window_id().id());
    }

    /// `ask`: the caption's close button (the app is asked, as by a native close button);
    /// otherwise the window closes without asking (`WindowRef::close`).
    fn close_after_recording(&mut self, cx: &mut Cx, ask: bool) {
        if self.screen_cap.is_managed() && self.screen_cap.is_busy() {
            self.managed_close_pending = true;
            self.screen_cap.stop(cx);
            self.view.redraw(cx);
        } else if ask {
            self.window.handle.request_close(cx);
        } else {
            self.window.handle.close(cx);
        }
    }

    /// Whether this window has the in-app developer tools now.
    pub fn dev_tools_enabled(&self) -> bool {
        self.dev_tools_set.unwrap_or_else(|| self.dev_tools.enabled(self.developing))
    }

    /// Turn the in-app developer tools on or off, over the window's `dev_tools`.
    pub fn set_dev_tools_enabled(&mut self, cx: &mut Cx, enabled: bool) {
        self.dev_tools_set = Some(enabled);
        self.sync_dev_tools(cx);
    }

    /// The keys, the status watcher and the overlay follow `dev_tools_enabled`.
    fn sync_dev_tools(&mut self, cx: &mut Cx) {
        let enabled = self.dev_tools_enabled();
        self.screen_cap.set_shortcuts_enabled(cx, enabled);
        if !enabled {
            self.ai_status_watch = None;
            if let Some(mut annotate) = self.annotate.take() {
                annotate.close(cx);
                self.view.redraw(cx);
            }
            return;
        }
        let title = if self.window.title.is_empty() { &cx.windows[self.window.handle.window_id()].create_title } else { &self.window.title };
        self.ai_status_watch.get_or_insert_with(|| AppStatusWatcher::start(cx, title)).set_title(title);
        if let Some(annotate) = &mut self.annotate {
            annotate.set_window_title(title);
        }
    }

    /// What the status watcher found: the first that has anything to show builds the overlay.
    fn take_ai_status(&mut self, cx: &mut Cx, snapshot: TaskSnapshot) {
        if self.annotate.is_some() || snapshot.is_active(unix_now_ms()) {
            self.build_annotate(cx).apply_status(cx, snapshot);
        }
    }

    /// The annotation overlay, built from its template the first time.
    fn build_annotate(&mut self, cx: &mut Cx) -> &mut LiveAnnotate {
        self.annotate.get_or_insert_with(|| {
            let template = self.live_annotate.as_object().into();
            let mut annotate = Box::new(cx.with_vm(|vm| LiveAnnotate::script_from_value(vm, template)));
            let window = &cx.windows[self.window.handle.window_id()];
            annotate.set_window_title(if self.window.title.is_empty() { &window.create_title } else { &self.window.title });
            // The AI star takes clicks before the window draws again.
            let (caption, buttons) = self.caption_reported.map(|(c, b, _)| (c, b)).unwrap_or_default();
            annotate.set_caption_geometry(window.window_geom.inner_size, caption, buttons);
            annotate
        })
    }

    /// A compositor can own the recording shortcut without forwarding it to
    /// embedded applications (which each have their own Window recorder).
    pub fn toggle_recording(&mut self, cx: &mut Cx) {
        self.screen_cap.set_window_id(self.window.window_id().id());
        self.screen_cap.toggle(cx);
        self.redraw(cx);
    }

    /// Record this window into a new, caller-named file. Only its picture is captured.
    pub fn record_to(&mut self, cx: &mut Cx, path: std::path::PathBuf)
        -> Result<crate::screen_cap::WindowRecording, String> {
        self.screen_cap.set_window_id(self.window.window_id().id());
        self.screen_cap.start_managed_once(cx);
        self.screen_cap.record_to(cx, path)
    }

    pub fn stop_file_recording(&mut self, cx: &mut Cx) {
        self.screen_cap.stop_file_recording(cx);
    }

    /// The stock caption bar is wanted: asked for, and no app-drawn caption
    /// (`set_drag_region`) replaces it. Checked on every sync, so a re-apply
    /// of the window's template (a restyle, a live edit) cannot bring the
    /// stock bar back over an app's own caption.
    fn stock_caption(&self) -> bool {
        self.show_caption_bar && self.drag_region.is_none()
    }

    fn sync_caption_bar_state(&mut self, cx: &mut Cx) {
        self.sync_caption_bar_visibility(cx);
        if !self.fullscreen_caption
            && (self.window.handle.is_fullscreen(cx) || cx.hosted_fullscreen(self.window.window_id()))
        {
            self.view.child(id!(caption_bar)).set_visible(cx, false);
        }
    }

    fn sync_caption_bar_visibility(&mut self, cx: &mut Cx) {
        let has_content = self.caption_contains_app_content(cx);
        self.sync_jit_ring_gap(cx, has_content);
        // Direct children: this runs on every event, and a tree walk could find an app's own
        // widget of the same name.
        let bar = self.view.child(id!(caption_bar));
        let windows_buttons = bar.child(id!(windows_buttons));
        let hosted_controls_gap = bar.child(id!(hosted_controls_gap));
        if cx.in_makepad_studio() || under_wm(cx) {
            // Under the WM a makepad app draws its own caption, as on macOS: the WM draws
            // no title bar for it (`HostedChrome`), the app's caption carries the window
            // controls in the WM's style (traffic lights at the left in a macOS-like
            // style, the Windows buttons at the right otherwise) and its caption drags and
            // maximises the window through the WM's drag query. Other hosts keep their
            // caption policy (no caption).
            let wm = under_wm(cx);
            // Under the WM every makepad window draws its own caption, as on macOS: its
            // theme's chrome (`resolve_chrome`), `Follow` taking the WM's style (the sheet it
            // hands every app, whatever theme the app picked). The WM draws no title bar for
            // it. A fullscreen window keeps only an app's caption content; a chromeless one never has one.
            let host = if wm { crate::desktop_style::system_style(cx) } else { None };
            // The parent receives the first window before it can reply with a
            // stylesheet. Keep a domain window draggable during that round trip.
            #[cfg(not(target_arch = "wasm32"))]
            let host = hosted_style(host, wm && cx.hal_is_embedded());
            let chrome = resolve_chrome(self.chrome, self.drag_region.is_some(), host);
            // Fullscreen, a title-only caption goes, but an app's controls stay as a content
            // toolbar without window controls (as macOS keeps them): they are its only way in.
            let fullscreen = cx.hosted_fullscreen(self.window.window_id());
            let wanted = self.show_caption_bar || self.caption_under_wm;
            let stock = wm && wanted && shows_stock_caption(chrome, fullscreen, has_content);
            let controls = stock && !fullscreen;
            if wm {
                let leaves = leaves_buttons_to_wm(chrome, controls);
                if self.wm_buttons_said != Some(leaves) {
                    self.wm_buttons_said = Some(leaves);
                    let id = self.window.window_id();
                    cx.push_unique_platform_op(if leaves { CxOsOp::ShowWindowButtons(id) } else { CxOsOp::HideWindowButtons(id) });
                }
            }
            bar.set_visible(cx, stock);
            windows_buttons.set_visible(cx, controls && chrome == ResolvedChrome::Buttons);
            self.hosted_mac_controls = controls && chrome == ResolvedChrome::Lights;
            hosted_controls_gap.set_visible(cx, self.hosted_mac_controls);
            // An app's own macOS gap (by the name apps give it) is room for the traffic
            // lights macOS draws itself: under the WM the window's own gap (above) keeps the
            // lights' room, so it is never wanted here.
            self.set_caption_window_gap(cx, false);
            return;
        }
        // Natively a theme that names traffic lights gets them where the window draws its
        // own buttons (Windows, Linux client-side chrome); macOS draws its own.
        let lights = self.chrome == WindowChrome::Lights;
        self.hosted_mac_controls = false;
        // A chromeless window has no caption anywhere.
        if self.chrome == WindowChrome::None {
            bar.set_visible(cx, false);
            hosted_controls_gap.set_visible(cx, false);
            return;
        }
        match cx.os_type() {
            OsType::Windows => {
                bar.set_visible(cx, self.stock_caption());
                windows_buttons.set_visible(cx, !lights);
                self.hosted_mac_controls = lights && self.stock_caption();
            }
            OsType::Macos => {
                // Fullscreen supplies native traffic lights. Keep app controls
                // as content, but omit a redundant title-only caption.
                let is_fullscreen = self.window.handle.is_fullscreen(cx);
                bar.set_visible(cx, self.stock_caption() && (!is_fullscreen || has_content));
            }
            OsType::LinuxWindow(params) => {
                let custom_chrome = params.custom_window_chrome
                    && self
                        .window
                        .handle
                        .uses_wayland_client_side_decorations(cx);
                // With server-side decorations, app caption controls become
                // a content toolbar; only the native window buttons disappear.
                //
                // Our own chrome stays up in fullscreen too. The compositor draws none
                // there, so dropping ours leaves no way back out -- the max button is the
                // only path to RestoreWindow, and it lives in this bar.
                bar.set_visible(
                    cx,
                    self.stock_caption() && (custom_chrome || has_content),
                );
                windows_buttons.set_visible(cx, custom_chrome && !lights);
                self.hosted_mac_controls = custom_chrome && lights && self.stock_caption();
            }
            // No window chrome of our own here (the screen, the phone, the
            // browser, an offscreen host): a title-only caption stays away,
            // but an app's caption controls are its only way to them, so they
            // stay as a content toolbar without window buttons, unless the app
            // turns that toolbar off (`caption_toolbar_without_chrome`).
            _ => {
                bar.set_visible(cx, self.stock_caption() && has_content && self.caption_toolbar_without_chrome);
            }
        }
        hosted_controls_gap.set_visible(cx, self.hosted_mac_controls);
        // An app's own gap for the traffic lights macOS draws over the caption's left
        // (`caption_window_gap`, by the name apps give it): only there, and not while
        // fullscreen hides them. Where the window draws the lights (`hosted_controls_gap`)
        // or its buttons sit at the right, the room goes back to the app's controls.
        let os_lights = matches!(cx.os_type(), OsType::Macos) && !self.window.handle.is_fullscreen(cx);
        self.set_caption_window_gap(cx, os_lights && !self.hosted_mac_controls);
    }

    /// Keeps the JIT ring's room (`jit_ring_gap`) free of an app's caption controls under
    /// `makepad run`. A title-only caption has nothing to keep out, so its title stays centred.
    fn sync_jit_ring_gap(&mut self, cx: &mut Cx, has_content: bool) {
        let room = cx.caption_badge_room();
        // a direct child of the bar: no tree walk
        let gap = self.view.child(id!(caption_bar)).child(id!(jit_ring_gap));
        // A re-apply of the window's template (a sheet, a live edit) puts back its zero
        // width and can leave the gap visible, so the width is checked on its own.
        let width = Size::Fixed(room);
        let resized = gap.borrow_mut::<View>().is_some_and(|mut view| {
            let resized = view.walk.width != width;
            view.walk.width = width;
            resized
        });
        if resized {
            gap.redraw(cx);
        }
        gap.set_visible(cx, has_content && room > 0.0);
    }

    /// Shows or hides an app's `caption_window_gap`, anywhere in its caption bar.
    fn set_caption_window_gap(&mut self, cx: &mut Cx, visible: bool) {
        if self.caption_window_gap.is_none() {
            let bar = self.view.child(id!(caption_bar));
            self.caption_window_gap = Some(bar.widget(cx, ids!(caption_window_gap)));
        }
        let Some(gap) = &self.caption_window_gap else { return };
        if !gap.is_empty() && gap.visible() != visible {
            gap.set_visible(cx, visible);
        }
    }

    fn drag_client_rects(&self, cx: &Cx) -> Vec<Rect> {
        self.drag_clients.iter()
            .filter(|client| client.visible())
            .filter_map(|client| {
                let area = client.area();
                area.is_valid(cx).then(|| area.rect(cx))
            })
            .collect()
    }

    fn caption_drag_geometry(&self, cx: &mut Cx) -> (bool, Rect, Rect, Area) {
        // Each `self.view` is a widget-tree walk, so the caption bar is resolved once
        // rather than once per field read.
        let caption = self.view(cx, ids!(caption_bar));
        let visible = caption.visible();
        // The handle as well as the rect: the caption press question is asked with the
        // areas this window owns, and an owner is what a capture is matched by.
        let caption_area = caption.area();
        let caption_rect = caption_area.rect(cx);
        let buttons = self.view(cx, ids!(windows_buttons));
        let buttons_rect = if buttons.visible() {
            buttons.area().rect(cx)
        } else {
            Rect::default()
        };
        // The traffic lights an app draws under the WM are its controls, not its caption.
        let buttons_rect = if self.hosted_mac_controls { self.hosted_controls_rect } else { buttons_rect };
        (visible, caption_rect, buttons_rect, caption_area)
    }

    /// The window has no ground under its caption: its pass clears see-through (it paints
    /// its own ground, as the terminal does, translucent over the desk) and it draws none
    /// of its own (`show_bg`, a sheet's ground recipe). A clear caption bar then lays the
    /// theme's ground under itself (`grounded`), or it would show what is behind the window.
    fn see_through(&self, cx: &Cx) -> bool {
        !self.view.show_bg && cx.passes[self.pass.handle.draw_pass_id()].clear_color.w < 1.0
    }

    /// Redraws what shows whether the window has the focus: the caption, when its ground, its
    /// title or its traffic lights have an unfocused look. The body never draws again for it.
    fn redraw_focus(&self, cx: &mut Cx) {
        let bar = self.view.child(id!(caption_bar));
        if !bar.visible() {
            return;
        }
        // Negative (the default) is no unfocused colour.
        let has_unfocused = |cx: &mut Cx, vars: &DrawVars| {
            let mut color = [-1.0; 4];
            vars.get_uniform(cx, id!(color_unfocused), &mut color);
            color[0] >= 0.0
        };
        let ground = bar.borrow::<View>().is_some_and(|bar| has_unfocused(cx, &bar.draw_bg.draw_vars));
        let shows = self.hosted_mac_controls || ground || bar.child(id!(caption_label)).child(id!(label))
            .borrow::<Label>().is_some_and(|label| has_unfocused(cx, &label.draw_text.draw_vars));
        if shows {
            bar.redraw(cx);
        }
    }

    /// Tells the platform the caption this window drew (the strip that drags it), the window
    /// buttons in it (its own, else the system's) and whether it is dark, when that changed:
    /// `makepad run` draws its JIT ring in the caption by it. Direct children only (no tree
    /// walk); runs once a draw.
    fn report_caption(&mut self, cx: &mut Cx) {
        let bar = self.view.child(id!(caption_bar));
        let caption = match &self.drag_region {
            Some((region, _)) => {
                let area = region.area();
                if area.is_valid(cx) { area.rect(cx) } else { Rect::default() }
            }
            None if bar.visible() => bar.area().rect(cx),
            None => Rect::default(),
        };
        let own = bar.child(id!(windows_buttons));
        let buttons = if self.hosted_mac_controls {
            self.hosted_controls_rect
        } else if bar.visible() && own.visible() {
            own.area().rect(cx)
        } else if under_wm(cx) {
            // the window draws every control it has under the WM: none shown (fullscreen)
            // is none, never the host's geometry
            Rect::default()
        } else {
            cx.windows[self.window.window_id()].window_geom.window_chrome_buttons
        };
        // the caption's ground: the stock bar's colour, else the window's (the theme's, which a
        // clear bar lays itself where the window has none: `see_through`)
        let mut ground = [0.0f32; 4];
        if self.drag_region.is_none() && bar.visible() {
            if let Some(view) = bar.borrow::<View>() {
                view.draw_bg.draw_vars.get_instance(cx, id!(color), &mut ground);
                if ground[3] < 0.5 && self.see_through(cx) {
                    view.draw_bg.draw_vars.get_uniform(cx, id!(ground), &mut ground);
                    ground[3] = 1.0;
                }
            }
        }
        if ground[3] < 0.5 {
            let c = self.pass.clear_color;
            ground = [c.x, c.y, c.z, 1.0];
        }
        let dark = 0.2126 * ground[0] + 0.7152 * ground[1] + 0.0722 * ground[2] < 0.5;
        let report = (caption, buttons, dark);
        if self.caption_reported != Some(report) {
            self.caption_reported = Some(report);
            cx.push_unique_platform_op(CxOsOp::SetWindowCaption(self.window.window_id(), caption, buttons, dark));
        }
    }

    /// The traffic lights over the left of the app's caption bar (under the WM, in a
    /// macOS-like style): where macOS draws its own, so an app that keeps the gap for them
    /// on macOS has them in the same place here.
    fn draw_hosted_controls(&mut self, cx: &mut Cx2d) {
        if !self.hosted_mac_controls {
            self.hosted_controls_rect = Rect::default();
            return;
        }
        let bar = self.view(cx, ids!(caption_bar)).area().rect(cx);
        if bar.size.y <= 0.0 {
            return;
        }
        let (size, pitch, left) = (20.0, 20.0, 8.0);
        let top = bar.pos.y + ((bar.size.y - size) * 0.5).max(0.0);
        let mut scope = Scope::empty();
        for (i, button) in [self.hosted_close.clone(), self.hosted_min.clone(), self.hosted_max.clone()].iter().enumerate() {
            button.as_desktop_button().set_window_focus(cx, self.has_focus || !self.focus_known);
            let rect = Rect { pos: dvec2(bar.pos.x + left + i as f64 * pitch, top), size: dvec2(size, size) };
            let _ = button.draw_walk(cx, &mut scope, Walk::abs_rect(rect));
        }
        self.hosted_controls_rect = Rect { pos: dvec2(bar.pos.x, bar.pos.y), size: dvec2(left * 2.0 + pitch * 3.0, bar.size.y) };
    }

    /// What a group in an app's caption holds, and whether it clips it. `None` for a control,
    /// which is one rect however it is built. A plain view is a group, and so is a widget that
    /// says it takes no pointer input itself ([`Widget::is_interactive`]): an app's own caption
    /// widget, or a `Tip` around a label. One with no children (a picture) is not.
    fn caption_group(widget: &WidgetRef) -> Option<(Vec<WidgetRef>, bool)> {
        if let Some(view) = widget.borrow::<View>() {
            return Some((view.children.iter().map(|(_, c)| c.clone()).collect(), view.layout.clip_x || view.layout.clip_y));
        }
        if widget.is_interactive() {
            return None;
        }
        let mut inner = Vec::new();
        widget.children(&mut |_, child| inner.push(child));
        (!inner.is_empty()).then(|| (inner, widget.clips_content()))
    }

    /// The rects of what the app put in the caption bar: its children other
    /// than the stock title, voice wave and window buttons, and what the app
    /// put beside the title inside `caption_label`.
    /// The rectangles of the controls an app hangs in its caption bar: a
    /// press there is a click, the rest of the bar drags the window. Groups
    /// (a toolbar, a spacer that fills the bar: `caption_group`) are looked
    /// into, not counted whole, and text and icons are not controls: the gaps
    /// between buttons, the title, a logo and status text all drag like the
    /// empty bar. With `text`, text and icons count too: what the title must not be
    /// drawn over.
    fn caption_app_rects(cx: &mut Cx, caption_bar: &WidgetRef, caption_label: &WidgetRef, text: bool) -> Vec<Rect> {
        // `clip`: the visible part of the clipping views above (a scrolled toolbar's
        // controls out of its view are neither controls nor obstacles there).
        fn collect(cx: &mut Cx, children: Vec<WidgetRef>, rects: &mut Vec<Rect>, text: bool, clip: Option<(Vec2d, Vec2d)>) {
            let push = |rects: &mut Vec<Rect>, rect: Rect| {
                let rect = match clip { Some(c) => rect.clip(c), None => rect };
                if rect.size.x > 0.0 && rect.size.y > 0.0 {
                    rects.push(rect);
                }
            };
            for child in children {
                if !child.visible() {
                    continue;
                }
                if let Some((inner, clips)) = Window::caption_group(&child) {
                    let mut clip = clip;
                    if clips {
                        let r = child.area().rect(cx);
                        if r.size.x > 0.0 && r.size.y > 0.0 {
                            let r = match clip { Some(c) => r.clip(c), None => r };
                            clip = Some((r.pos, r.pos + r.size));
                        }
                    }
                    collect(cx, inner, rects, text, clip);
                    continue;
                }
                // Text and icons take no input: a logo or a title drags.
                if let Some(label) = child.borrow::<Label>() {
                    if text {
                        push(rects, label.box_rect(cx));
                    }
                    continue;
                }
                if !text && child.borrow::<crate::icon::Icon>().is_some() {
                    continue;
                }
                push(rects, child.area().rect(cx));
            }
        }
        let mut rects = Vec::new();
        let stock_bar = |id: LiveId| matches!(id, id!(caption_label) | id!(voice_wave) | id!(jit_ring_gap) | id!(windows_buttons) | id!(web_fullscreen));
        let stock_label = |id: LiveId| matches!(id, id!(caption_icon) | id!(label));
        for (view, stock) in [(caption_bar, &stock_bar as &dyn Fn(LiveId) -> bool), (caption_label, &stock_label)] {
            let children: Vec<WidgetRef> = match view.borrow::<View>() {
                Some(view) => view.children.iter().filter(|(id, _)| !stock(*id)).map(|(_, c)| c.clone()).collect(),
                None => continue,
            };
            collect(cx, children, &mut rects, text, None);
        }
        rects
    }

    /// The areas of the groups in an app's caption content (not their controls): a press
    /// they hold is the bar's, not a control's.
    fn caption_view_areas(&self) -> Vec<Area> {
        fn collect(children: Vec<WidgetRef>, areas: &mut Vec<Area>) {
            for child in children {
                if let Some((inner, _)) = Window::caption_group(&child) {
                    areas.push(child.area());
                    collect(inner, areas);
                }
            }
        }
        let mut areas = Vec::new();
        let caption_bar = self.view.child(id!(caption_bar));
        let caption_label = caption_bar.child(id!(caption_label));
        for view in [&caption_bar, &caption_label] {
            let children: Vec<WidgetRef> = match view.borrow::<View>() {
                Some(view) => view.children.iter().map(|(_, c)| c.clone()).collect(),
                None => continue,
            };
            collect(children, &mut areas);
        }
        areas
    }

    fn sync_caption_bar_height(&mut self) {
        // Explicit DSL override takes priority, then system-calculated.
        let height = self
            .window
            .caption_bar_height_override
            .or(self.system_caption_bar_height);
        if let Some(h) = height {
            if let Some(mut bar) = self.view.child(id!(caption_bar)).borrow_mut::<View>() {
                bar.walk.height = Size::Fixed(h);
            }
        }
    }

    /// Adjusts the caption label's left padding so that the title text appears
    /// centered in the full caption bar width when there's enough room.
    /// When the window is too narrow, the padding gracefully reduces to 0,
    /// transitioning to a left-aligned title.
    /// An `Overlay` caption label's title instead stays clear of everything else in the bar,
    /// and gets ellipsized if there isn't enough room for it.
    fn sync_caption_centering(&mut self, cx: &mut Cx) {
        // This runs on every draw, so we get the caption bar's parts as the direct children that they are,
        // which is much cheaper than searching the widget tree for each one.
        let caption_bar = self.view.child(id!(caption_bar));
        let caption_label = caption_bar.child(id!(caption_label));
        // An Overlay caption label lays out its title apart from the app's controls, so we still center that title.
        let overlay_align_x = caption_label.borrow::<View>()
            .and_then(|view| (view.layout.flow == Flow::Overlay).then_some(view.layout.align.x));
        if let Some(align_x) = overlay_align_x {
            let bar_area = caption_bar.area();
            let bar = bar_area.rect(cx);
            let caption_label_rect = caption_label.area().rect(cx);
            if bar.size.x <= 0.0 || caption_label_rect.size.x <= 0.0 {
                return; // No area info yet (first frame)
            }
            // The title goes in the widest gap between everything else in the bar.
            let mut obstacles = Self::caption_app_rects(cx, &caption_bar, &caption_label, true);
            let controls = self.caption_controls.resolve(&caption_bar);
            let windows_buttons = &controls[1];
            for widget in &controls {
                if widget.visible() {
                    obstacles.push(widget.area().rect(cx));
                }
            }
            // The OS's own window buttons (e.g., macOS's traffic lights), unless those are the ones we draw.
            if !windows_buttons.visible() {
                obstacles.push(cx.windows[self.window.window_id()].window_geom.window_chrome_buttons);
            }
            // The title can only be drawn inside the caption label: what the bar keeps beside
            // it (the window's own traffic lights' room) is no gap for it.
            let bar_left = bar.pos.x.max(caption_label_rect.pos.x);
            let bar_right = (bar.pos.x + bar.size.x).min(caption_label_rect.pos.x + caption_label_rect.size.x);
            let mut spans: Vec<(f64, f64)> = obstacles.iter()
                .filter(|rect| rect.size.y > 0.0)
                .map(|rect| (rect.pos.x.max(bar_left), (rect.pos.x + rect.size.x).min(bar_right)))
                .filter(|(start, end)| start < end)
                .collect();
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (mut left, mut right, mut gap_start) = (bar_left, bar_left, bar_left);
            for (start, end) in spans.into_iter().chain([(bar_right, bar_right)]) {
                if start - gap_start > right - left {
                    (left, right) = (gap_start, start);
                }
                gap_start = gap_start.max(end);
            }
            let (left, right) = (left + CAPTION_TITLE_SPACING, right - CAPTION_TITLE_SPACING);
            let center = bar.pos.x + bar.size.x / 2.0;

            let label = caption_label.child(id!(label));
            let Some(mut inner) = label.borrow_mut::<Label>() else { return };
            let label_text = inner.text();
            let full_title = match self.last_synced_title.as_deref() {
                Some(title) if !title.is_empty() => title.to_string(),
                // Without a window title, the label's own text is the title, unless it's still the one we showed.
                _ => match &self.caption_title_layout {
                    Some(layout) if layout.shown_title == label_text => layout.full_title.clone(),
                    _ => label_text.clone(),
                },
            };
            // Measuring is cached by the text layout, so this is cheap enough to do on every draw.
            let measure = |inner: &Label, cx: &mut Cx, text: &str| {
                inner.draw_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text)
                    .size_in_lpxs.width as f64 * inner.draw_text.font_scale as f64
            };
            let full_title_width = measure(&inner, cx, &full_title);
            let is_laid_out = self.caption_title_layout.as_ref().is_some_and(|layout| {
                layout.full_title == full_title
                    && layout.full_title_width == full_title_width
                    && layout.caption_label_rect == caption_label_rect
                    && layout.gap == (left, right)
                    && layout.min_letters == self.caption_title_min_letters
            });
            if !is_laid_out {
                let available = (right - left).max(0.0);
                let mut shown_title = full_title.clone();
                let mut title_width = full_title_width;
                if title_width > available {
                    // Without enough room, we show the longest start of the title that fits with an ellipsis,
                    // cut between graphemes so that we don't split up an emoji or an accented letter.
                    let cuts: Vec<usize> = full_title.grapheme_indices(true).map(|(i, _)| i).collect();
                    let truncated = |count: usize| format!("{}…", full_title[..cuts[count]].trim_end());
                    let (mut low, mut high) = (0, cuts.len());
                    while low < high {
                        let mid = (low + high) / 2;
                        if measure(&inner, cx, &truncated(mid)) <= available {
                            low = mid + 1;
                        } else {
                            high = mid;
                        }
                    }
                    // A label draws an empty text as a space anyway, so we show one directly,
                    // which keeps the label's text the same as the title we showed.
                    // `low - 1` letters fit; fewer than `caption_title_min_letters` read as
                    // noise, so then none (and with nothing fitting at all, nothing either).
                    let min_letters = self.caption_title_min_letters;
                    shown_title = if low <= min_letters { " ".to_string() } else { truncated(low - 1) };
                    title_width = measure(&inner, cx, &shown_title);
                }
                let title_left = (center - title_width / 2.0).clamp(left, (right - title_width).max(left));
                // A label's margins apply to its box and again to its text inside it,
                // so we solve for the margins that put the title at `title_left` in this aligned overlay.
                let shift = title_left - caption_label_rect.pos.x - align_x * (caption_label_rect.size.x - title_width);
                let margins = match shift >= 0.0 {
                    true if align_x < 1.0 => (shift / (2.0 * (1.0 - align_x)), 0.0),
                    false if align_x > 0.0 => (0.0, -shift / (2.0 * align_x)),
                    _ => (0.0, 0.0),
                };
                self.caption_title_layout = Some(CaptionTitleLayout {
                    full_title,
                    full_title_width,
                    caption_label_rect,
                    gap: (left, right),
                    shown_title,
                    margins,
                    min_letters: self.caption_title_min_letters,
                });
            }
            // Something else can change the label in between, e.g., `set_title()` or a script reapply.
            let Some(layout) = &self.caption_title_layout else { return };
            if label_text != layout.shown_title
                || (inner.walk.margin.left, inner.walk.margin.right) != layout.margins
                || inner.walk.width != Size::fit()
            {
                inner.walk.width = Size::fit();
                (inner.walk.margin.left, inner.walk.margin.right) = layout.margins;
                inner.set_text(cx, &layout.shown_title);
                // We're in the middle of drawing, which a plain redraw would ignore,
                // so this draws the title in its new place on the next frame.
                cx.redraw_area_in_draw(bar_area);
            }
            return;
        }
        // App toolbars own their layout, including padding supplied by a theme.
        if self.caption_contains_app_content(cx) {
            return;
        }
        let bar_area = caption_bar.area();
        let bar_width = bar_area.rect(cx).size.x;
        let buttons = caption_bar.child(id!(windows_buttons));
        let buttons_width = if buttons.visible() { buttons.area().rect(cx).size.x } else { 0.0 };
        // A title the theme lays at the caption's start (Windows 2000's, beside its icon) is not
        // centred: its padding is the theme's. Only beside our own window buttons: where the OS
        // draws its buttons over the caption's start (macOS's lights) it stays centred, clear of them.
        let starts = caption_label.borrow::<View>().is_some_and(|view| view.layout.align.x < 0.5);
        if starts && buttons.visible() {
            return;
        }

        if bar_width <= 0.0 {
            return; // No area info yet (first frame)
        }

        let inputs = (bar_width, buttons_width);
        if self.caption_centering_inputs == Some(inputs) {
            return;
        }
        let fill_width = bar_width - buttons_width;
        // At wide widths: padding = buttons_width, so the label's center
        // aligns with the bar's center (truly centered).
        // At narrow widths: padding shrinks toward 0, so the title
        // shifts left to maximize the available text space.
        let padding_left = buttons_width.min((fill_width - buttons_width).max(0.0));

        let Some(mut inner) = caption_label.borrow_mut::<View>() else { return };
        self.caption_centering_inputs = Some(inputs);
        // Redraw when the padding actually changes, on the next frame, as we're in the middle of drawing.
        if (inner.layout.padding.left - padding_left).abs() > 0.1 {
            inner.layout.padding.left = padding_left;
            cx.redraw_area_in_draw(bar_area);
        }
    }

    /// Shows the caption's "new version ready" while a restart waits for the app's unsaved work
    /// (`makepad_platform::restart::postponed`), with the app's reason as the button's hint.
    fn sync_restart_notice(&mut self, cx: &mut Cx) {
        let why = makepad_platform::restart::postponed();
        if why == self.restart_notice {
            return;
        }
        let notice = self.view(cx, ids!(caption_bar.restart_notice));
        if notice.borrow().is_none() {
            return;
        }
        notice.set_visible(cx, why.is_some());
        if let Some(why) = &why {
            self.label(cx, ids!(caption_bar.restart_notice.restart_text)).set_text(cx, "New version ready");
            log!("window: a new version is ready; the restart waits: {why}");
        }
        self.restart_notice = why;
        self.caption_has_content = None;
        self.drag_query_cache = None;
        self.view.redraw(cx);
    }

    fn sync_caption_title(&mut self, cx: &mut Cx) {
        let title = if self.window.title.is_empty() {
            &cx.windows[self.window.handle.window_id()].create_title
        } else {
            &self.window.title
        };
        if self.last_synced_title.as_deref() == Some(title.as_str()) {
            return;
        }
        let source_title = title.clone();
        // A lane's test instance says so first (`TEST: lane <name>`), and under
        // `--remote` the title carries a `[remote]` tag, so a human who finds this
        // window lingering can tell it is not the dock's app. Apps that draw their
        // own caption bar must show it too, not just the OS title bar. Idempotent;
        // a no-op for the dock's own instance.
        let title = crate::makepad_platform::badge_window_title(source_title.clone());
        if !title.is_empty() {
            // Direct children: an app may put its own `label`s and icons in the caption.
            let caption = self.widget(cx, ids!(caption_label));
            let label = caption.child(id!(label)).as_label();
            if label.borrow().is_none() {
                // No caption label in the tree yet; retry on a later event.
                return;
            }
            label.set_text(cx, &title);
        }
        let name = if self.window.app_id.is_empty() {
            cx.windows[self.window.handle.window_id()].create_app_id.clone()
        } else { self.window.app_id.clone() };
        if let Some(mut icon) = self.widget(cx, ids!(caption_label)).child(id!(caption_icon)).borrow_mut::<crate::app_icon::AppIcon>() { icon.set_name(cx, &name); }
        self.last_synced_title = Some(source_title);
    }

    /// Resolves the desired system-bar (status/navigation bar) icon tint and,
    /// when it changes, asks the platform to apply it.
    ///
    /// In `Auto` mode the tint follows the window background luminance: a light
    /// background needs dark icons for contrast, and vice versa. `DarkIcons` /
    /// `LightIcons` force the choice. Honored on Android and iOS (iOS has no
    /// separate navigation bar, so only the status bar is affected).
    fn sync_system_bar_appearance(&mut self, cx: &mut Cx) {
        if !matches!(cx.os_type(), OsType::Android(_) | OsType::Ios(_)) {
            return;
        }
        let dark_icons = match cx.display_context.system_bar_appearance {
            SystemBarAppearance::DarkIcons => true,
            SystemBarAppearance::LightIcons => false,
            SystemBarAppearance::Auto => {
                let c = self.pass.clear_color;
                // Rec.709 luma as a perceptual brightness estimate.
                let luma = 0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z;
                luma > 0.5
            }
        };
        if self.system_bar_dark_icons != Some(dark_icons) {
            self.system_bar_dark_icons = Some(dark_icons);
            cx.push_unique_platform_op(CxOsOp::SetSystemBarDarkIcons(dark_icons));
        }
    }

    fn ensure_initialized(&mut self, cx: &mut Cx) {
        // If the inputs that drive caption layout changed without a platform WindowGeomChange
        // (e.g. a live/DSL reload toggling the caption bar or changing its height), the cached
        // WindowDragQuery geometry is stale — drop it so the next hit-test recomputes.
        let caption_sig = (
            self.stock_caption(),
            self.window.caption_bar_height_override,
            self.system_caption_bar_height,
        );
        if self.caption_query_sig != Some(caption_sig) {
            self.caption_query_sig = Some(caption_sig);
            self.drag_query_cache = None;
            self.drag_query_layout_valid = false;
        }

        self.sync_caption_bar_state(cx);
        self.sync_caption_bar_height();
        self.sync_caption_title(cx);
        self.sync_restart_notice(cx);
        self.sync_system_bar_appearance(cx);

        if self.initialized {
            self.sync_depth_buffer(cx);
            return;
        }
        self.initialized = true;

        self.window.handle.set_pass(cx, &self.pass.handle);
        //self.pass.set_window_clear_color(cx, vec4(0.0,0.0,0.0,0.0));
        self.sync_depth_buffer(cx);

        if self.demo {
            self.demo_next_frame = cx.new_next_frame();
        }
        self.screen_cap.set_window_id(self.window.window_id().id());
        self.screen_cap.start_managed_once(cx);
    }

    fn sync_depth_buffer(&mut self, cx: &mut Cx) {
        if self.depth_buffer_attached == Some(self.depth_buffer) {
            return;
        }
        self.depth_buffer_attached = Some(self.depth_buffer);
        if self.depth_buffer {
            self.depth_texture = Texture::new_with_format(
                cx,
                TextureFormat::DepthD32 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            );
            self.pass.handle.set_depth_texture(
                cx,
                &self.depth_texture,
                DrawPassClearDepth::ClearWith(1.0),
            );
        } else {
            self.pass.handle.clear_depth_texture(cx);
            self.depth_texture = Texture::new(cx);
        }
    }

    pub fn begin(&mut self, cx: &mut Cx2d) -> Redrawing {
        self.ensure_initialized(cx);

        let will_redraw = cx.will_redraw(&mut self.main_draw_list, Walk::default());
        if !will_redraw {
            return Redrawing::no();
        }

        let focus = if self.has_focus || !self.focus_known { 1.0 } else { 0.0 };
        let grounded = if self.see_through(cx) { 1.0 } else { 0.0 };
        let changed = self.caption_instances.replace([focus, grounded]) != Some([focus, grounded]);
        let caption = self.view.child(id!(caption_bar));
        if let Some(mut bar) = caption.borrow_mut::<View>() {
            bar.draw_bg.draw_vars.set_dyn_instance(cx, id!(window_focus), &[focus]);
            bar.draw_bg.draw_vars.set_dyn_instance(cx, id!(grounded), &[grounded]);
            if changed {
                bar.redraw(cx);
            }
        }
        if let Some(mut label) = caption.child(id!(caption_label)).child(id!(label)).borrow_mut::<Label>() {
            label.draw_text.draw_vars.set_dyn_instance(cx, id!(window_focus), &[focus]);
        }

        cx.begin_pass(&self.pass.handle, None);

        self.main_draw_list.begin_always(cx);

        let size = cx.current_pass_size();
        // Bind the display context to the window being drawn. A programmatic
        // resize can update its pass size without a native geometry event.
        if size.x > 0.0 && size.y > 0.0 && cx.display_context.screen_size != size {
            cx.display_context.screen_size = size;
            cx.display_context.updated_on_event_id = cx.event_id();
        }
        cx.begin_root_turtle(size, Layout::flow_overlay());
        let window_id = self.window.handle.window_id();
        self.use_gauss_capture = window_wants_gauss_capture(cx, window_id);
        let source_y_flip = 0.0;
        let gauss_snapshot = if self.use_gauss_capture {
            Some(
                self.gauss_stack
                    .snapshot(size, source_y_flip, cx.current_dpi_factor()),
            )
        } else {
            None
        };
        begin_window_gauss_frame(cx, window_id, self.use_gauss_capture, gauss_snapshot);

        // Full-window supersampling: render everything (incl. the overlay = tooltips/modals/
        // context-menus) into the supersized scene pass, then downscale in end(). Skip when
        // gauss capture is active for this window (avoid nesting the two scene mechanisms).
        self.use_ssaa = !self.use_gauss_capture && supersample_factor() > 1.0;
        // The exploded view owns the body pass; it does not nest inside the
        // other two scene mechanisms.
        self.use_sploded =
            cx.sploded_transformed() && !self.use_gauss_capture && !self.use_ssaa;

        if self.use_sploded {
            self.sploded_stack.begin_scene(cx);
            // Bind the overlay to the WINDOW pass, so the tweaker's panel and
            // every popup composite flat over the exploded body.
            self.overlay
                .begin_for_pass(cx, self.pass.handle.draw_pass_id());
        } else if self.use_gauss_capture {
            // The platform pass, not the live copy on ScriptDrawPass: a host
            // that called set_window_clear_color wrote only the former.
            let clear = cx.passes[self.pass.handle.draw_pass_id()].clear_color;
            self.gauss_stack.begin_scene(cx, clear);
            self.overlay
                .begin_for_pass(cx, self.pass.handle.draw_pass_id());
        } else if self.use_ssaa {
            self.ssaa_stack.begin_scene(cx, supersample_factor());
            self.overlay
                .begin_for_pass(cx, self.ssaa_stack.scene_pass.draw_pass_id());
        } else {
            self.overlay.begin(cx);
        }
        // The pass the body draws into, for the relief buffer: window-shaped
        // only when it is the window itself or its supersampled scene.
        let relief_body = if self.use_sploded || self.use_gauss_capture {
            None
        } else if self.use_ssaa {
            Some(self.ssaa_stack.scene_pass.draw_pass_id())
        } else {
            Some(self.pass.handle.draw_pass_id())
        };
        crate::relief::begin_window_relief_frame(cx, window_id, relief_body);

        Redrawing::yes()
    }

    /// Route the display cursor before a WM's menus or drag handlers consume
    /// pointer events. Updating this overlay does not relayout the desktop.
    pub fn handle_direct_mouse_cursor(&mut self, cx: &mut Cx, event: &Event) {
        if self.touch_first || !matches!(cx.os_type(), OsType::LinuxDirect) { return; }
        self.sync_direct_cursor_shape(cx);
        if let Event::MouseMove(ev) = event {
            if ev.window_id != self.window.window_id() || ev.abs == self.last_mouse_pos { return; }
            self.last_mouse_pos = ev.abs;
            let rect = self.direct_cursor_rect(self.drawn_cursor);
            if self.draw_cursor.draw_vars.area.is_valid(cx) {
                self.draw_cursor.update_abs(cx, rect);
            } else if self.drawn_cursor != MouseCursor::Hidden {
                self.main_draw_list.redraw(cx);
            }
            trace!("input.cursor", "direct cursor position=({}, {}) shape={:?}", ev.abs.x, ev.abs.y, cx.mouse_cursor());
        }
    }

    /// The direct display cursor's quad for `shape` at the pointer (empty while hidden).
    fn direct_cursor_rect(&self, shape: MouseCursor) -> Rect {
        let size = if shape == MouseCursor::Hidden { dvec2(0.0, 0.0) } else { self.mouse_cursor_size };
        Rect { pos: self.last_mouse_pos - crate::cursor::hotspot(shape, self.mouse_cursor_size), size }
    }

    /// A new cursor shape rewrites the drawn cursor quad's instances in place: the pass repaints
    /// that quad and nothing draws again. Before the quad exists the overlay draws it once.
    fn sync_direct_cursor_shape(&mut self, cx: &mut Cx) {
        let shape = cx.mouse_cursor();
        if shape == self.drawn_cursor { return; }
        self.drawn_cursor = shape;
        if !self.draw_cursor.draw_vars.area.is_valid(cx) {
            if shape != MouseCursor::Hidden { self.main_draw_list.redraw(cx); }
            return;
        }
        if shape != MouseCursor::Hidden {
            crate::cursor::set_shape(&mut self.draw_cursor, cx, shape);
            // the instances `cursor::set_shape` writes
            for input in [id!(counts), id!(arrow), id!(points0), id!(points1), id!(points2), id!(points3), id!(points4)] {
                self.draw_cursor.draw_vars.update_instance_area_value(cx, &[input]);
            }
        }
        let rect = self.direct_cursor_rect(shape);
        self.draw_cursor.update_abs(cx, rect);
    }

    pub fn end(&mut self, cx: &mut Cx2d) {
        // Now that the caption bar's contents are drawn, we know where the title has room to go.
        self.sync_caption_centering(cx);
        self.draw_hosted_controls(cx);
        //while self.frame.draw_widget_continue(cx).is_not_done() {}
        //self.debug_view.draw(cx);

        self.draw_drag_visual(cx);
        let overlay_size = cx.current_pass_size();
        if let Some(annotate) = &mut self.annotate {
            let (cap_rect, btn_rect) = self
                .caption_reported
                .map(|(c, b, _)| (c, b))
                .unwrap_or_default();
            annotate.set_caption_geometry(overlay_size, cap_rect, btn_rect);
            annotate.draw_overlay(
                cx,
                Rect {
                    pos: dvec2(0.0, 0.0),
                    size: overlay_size,
                },
            );
        }
        // The soft keyboard: over the body and every overlay, under the cursor and the REC dot.
        let (safe_area, hinge) = (self.safe_area(cx), self.fold_hinge(cx));
        self.virtual_keyboard.draw_overlay(cx, overlay_size, safe_area, hinge);

        // Only the direct display owner draws a cursor, above every child (suppressed on
        // touch-first screens or when the cursor is explicitly hidden).
        if !self.touch_first {
            if let OsType::LinuxDirect = cx.os_type() {
                let shape = cx.mouse_cursor();
                self.drawn_cursor = shape;
                if shape != MouseCursor::Hidden {
                    crate::cursor::set_shape(&mut self.draw_cursor, cx, shape);
                    self.cursor_draw_list.begin_overlay_last(cx);
                    let rect = self.direct_cursor_rect(shape);
                    self.draw_cursor.draw_abs(cx, rect);
                    self.cursor_draw_list.end(cx);
                }
            }
        }
        // The remote bridge's synthetic cursor, above every child likewise.
        self.draw_synthetic_cursor(cx);

        if self.use_sploded {
            // End the body pass first, then composite it, then let the overlay
            // (panel, popups) close into the window pass ON TOP of it — the
            // gauss ordering, for the same reason.
            self.sploded_stack.end_scene(cx);
            let root_size = cx.current_pass_size();
            if root_size.x >= 0.5 && root_size.y >= 0.5 {
                self.sploded_stack
                    .draw_resolve(cx, &mut self.draw_ssaa_resolve, root_size);
            }
            self.overlay.end(cx);
        } else if self.use_gauss_capture {
            self.gauss_stack.end_scene(cx);
            let root_size = cx.current_pass_size();
            if root_size.x >= 0.5 && root_size.y >= 0.5 {
                self.gauss_stack
                    .draw_mip_chain(cx, &mut self.draw_gauss_downsample, root_size);
                self.gauss_stack
                    .draw_high_blur_chain(cx, &mut self.draw_gauss_upsample, root_size);
                self.gauss_stack
                    .draw_scene(cx, &mut self.draw_gauss_scene, root_size);
            }
            self.overlay.end(cx);
        } else if self.use_ssaa {
            // The overlay was begun for the scene pass, so finalize it BEFORE ending that pass.
            self.overlay.end(cx);
            self.ssaa_stack.end_scene(cx);
            // Now the window pass is active again; downscale the supersized scene into it.
            let root_size = cx.current_pass_size();
            if root_size.x >= 0.5 && root_size.y >= 0.5 {
                self.ssaa_stack
                    .draw_resolve(cx, &mut self.draw_ssaa_resolve, root_size);
            }
        } else {
            self.overlay.end(cx);
        }
        // A transition's frozen frame: the window pass's last list, over
        // the body and every overlay.
        self.draw_crossfade(cx);
        let window_id = self.window.handle.window_id();
        crate::relief::end_window_relief_frame(cx, window_id);
        if finish_window_gauss_frame(cx, window_id) {
            cx.repaint_pass_and_child_passes(self.pass.handle.draw_pass_id());
        }

        //if self.show_performance_view {
        //    self.performance_view.draw_all(cx, &mut Scope::empty());
        //}

        // The REC dot goes on last, in the WINDOW pass, so it sits over every
        // scene mechanism (gauss / ssaa / sploded) and over the overlay - and
        // so it lands in the recording, which reads back this same pass.
        let pass_size = cx.current_pass_size();
        self.screen_cap.draw_indicator(
            cx,
            Rect {
                pos: dvec2(0.0, 0.0),
                size: pass_size,
            },
        );

        cx.end_pass_sized_turtle();

        // Areas are authoritative only after this frame's layout has completed, so this is
        // where a cached answer becomes allowed. Computing it here instead would charge
        // every frame for three widget-tree walks that only a drag query ever reads, and
        // most frames never see one. Dropping last frame's answer rather than keeping it
        // means the first query after any relayout still recomputes, whether or not the
        // relayout was one of the two that invalidate explicitly.
        self.drag_query_cache = None;
        self.drag_query_layout_valid = true;
        self.report_caption(cx);
        if let (Some(annotate), Some((cap_rect, btn_rect, _))) = (&mut self.annotate, self.caption_reported) {
            annotate.set_caption_geometry(pass_size, cap_rect, btn_rect);
        }
        self.main_draw_list.end(cx);
        cx.end_pass(&self.pass.handle);
    }
    fn handle_drag_visual(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Drag(e) => {
                let state = cx.global::<DragVisualState>();
                if state.visual.is_some() {
                    if e.window_id == self.window.window_id() {
                        state.pointer = Some((e.window_id, e.abs));
                        self.drag_visual_list.redraw(cx);
                        if !self.drag_visual_drawn {
                            // The overlay has no parent list until its first draw.
                            self.main_draw_list.redraw(cx);
                        }
                    } else if self.drag_visual_drawn {
                        self.drag_visual_list.redraw(cx);
                    }
                }
            }
            Event::Drop(_) | Event::DragEnd => {
                let state = cx.global::<DragVisualState>();
                state.visual = None;
                state.pointer = None;
                if self.drag_visual_drawn {
                    self.drag_visual_list.redraw(cx);
                }
            }
            _ => {}
        }
    }

    fn draw_drag_visual(&mut self, cx: &mut Cx2d) {
        let visual = {
            let state = cx.global::<DragVisualState>();
            state.pointer.and_then(|(window_id, pos)| {
                if window_id == self.window.window_id() {
                    state.visual.clone().map(|visual| (visual, pos + state.offset))
                } else {
                    None
                }
            })
        };
        if let Some((visual, pos)) = visual {
            self.drag_visual_list.begin_overlay_last(cx);
            cx.begin_root_turtle(cx.current_pass_size(), Layout::default());
            visual.draw_walk_all(
                cx,
                &mut Scope::empty(),
                Walk {
                    abs_pos: Some(pos),
                    width: Size::fit(),
                    height: Size::fit(),
                    ..Walk::default()
                },
            );
            cx.end_pass_sized_turtle();
            self.drag_visual_list.end(cx);
            self.drag_visual_drawn = true;
        } else if self.drag_visual_drawn {
            self.drag_visual_list.begin_always(cx);
            self.drag_visual_list.end(cx);
            self.drag_visual_drawn = false;
        }
    }

    /// The synthetic cursor, when the remote bridge shows one in this window.
    /// Costs nothing while it is off.
    fn draw_synthetic_cursor(&mut self, cx: &mut Cx2d) {
        let window_id = self.window.handle.window_id().id();
        let Some(cursor) = synthetic_cursor().filter(|cursor| cursor.shows_in(window_id)) else {
            self.synthetic_cursor_drawn = 0;
            return;
        };
        self.synthetic_cursor_drawn = cursor.generation;
        let shape = match cursor.style {
            SyntheticCursorStyle::Fixed(shape) => shape,
            SyntheticCursorStyle::App => match cx.mouse_cursor() {
                MouseCursor::Hidden => MouseCursor::Arrow,
                shape => shape,
            },
        };
        self.synthetic_cursor_list.begin_overlay_last(cx);
        if let Some(progress) = cursor.ripple_progress(cx.seconds_since_app_start()) {
            let size = self.mouse_cursor_size.x.max(self.mouse_cursor_size.y) * 2.0;
            self.draw_synthetic_ripple.draw_vars.set_dyn_instance(cx, id!(progress), &[progress as f32]);
            self.draw_synthetic_ripple.draw_abs(
                cx,
                Rect {
                    pos: cursor.pos - dvec2(size, size) * 0.5,
                    size: dvec2(size, size),
                },
            );
            self.synthetic_cursor_frame = cx.new_next_frame();
        }
        crate::cursor::set_shape(&mut self.draw_synthetic_cursor, cx, shape);
        self.draw_synthetic_cursor.draw_abs(
            cx,
            Rect {
                pos: cursor.pos - crate::cursor::hotspot(shape, self.mouse_cursor_size),
                size: self.mouse_cursor_size,
            },
        );
        self.synthetic_cursor_list.end(cx);
    }

    /// Redraw when the synthetic cursor moved, pressed, changed or went away,
    /// and on each frame of a press ripple.
    fn handle_synthetic_cursor(&mut self, cx: &mut Cx, event: &Event) {
        let window_id = self.window.handle.window_id().id();
        let generation = synthetic_cursor()
            .filter(|cursor| cursor.shows_in(window_id))
            .map_or(0, |cursor| cursor.generation);
        if generation != self.synthetic_cursor_drawn
            || self.synthetic_cursor_frame.is_event(event).is_some()
        {
            self.main_draw_list.redraw(cx);
        }
    }

    pub fn resize(&self, cx: &mut Cx, size: Vec2d) {
        self.window.handle.resize(cx, size);
    }
    pub fn reposition(&self, cx: &mut Cx, size: Vec2d) {
        self.window.handle.reposition(cx, size);
    }
    pub fn set_fullscreen(&mut self, cx: &mut Cx) {
        self.window.handle.fullscreen(cx);
    }

    fn toggle_fullscreen_or_maximize(&mut self, cx: &mut Cx, fullscreen: bool) {
        if cx.hosted_fullscreen(self.window.window_id()) || self.window.handle.is_fullscreen(cx) {
            self.window.handle.restore(cx);
        } else if fullscreen {
            self.window.handle.fullscreen(cx);
        } else {
            self.window.handle.maximize(cx);
        }
    }

    pub fn configure_window(
        &mut self,
        cx: &mut Cx,
        inner_size: Vec2d,
        position: Vec2d,
        is_fullscreen: bool,
        title: String,
    ) {
        self.window
            .handle
            .configure_window(cx, inner_size, position, is_fullscreen, title);
    }

    pub fn configure_macos_window(&mut self, cx: &mut Cx, config: MacosWindowConfig) {
        self.window.handle.configure_macos_window(cx, config);
    }

    pub fn configure_wayland_decorations(
        &mut self,
        cx: &mut Cx,
        preference: WaylandDecorationPreference,
    ) {
        self.window
            .handle
            .configure_wayland_decorations(cx, preference);
    }

    pub fn window_index(&self) -> usize {
        self.window.handle.window_id().id()
    }

    pub fn position(&self, cx: &Cx) -> Vec2d {
        self.window.handle.get_position(cx)
    }
}

/// Whether a press in the caption bar is the client's rather than the window
/// manager's drag-to-move.
///
/// Moving the window is a gesture started from a press, and it obeys the
/// app-wide rule like any other: it may start only on BARE background, and it
/// stands down while something else holds the pointer. The window manager asks
/// this question per mouse-move (`WM_NCHITTEST` and its equivalents), so the
/// question is re-asked all through a drag rather than only at the press —
/// which is what the last of the three answers is for.
///
/// * `over_content` — the caption doubles as the app's own toolbar, the window
///   chrome buttons are under the point, or the design overlay's panel owns it.
///   This is the press half of the rule, and it is enumerated rather than asked
///   of the widget tree on purpose: `find_interactive_widget_from_point` counts
///   every widget that has not opted out — a caption's own title Label and icon
///   among them — so asking it here would answer Client over the title and
///   leave the window undraggable by its own caption bar.
/// * `mouse_held_outside` — `CxFingers::is_mouse_held_outside`: a control owns
///   the mouse right now. Answering Caption then hands the pointer to the
///   window manager and the control loses the rest of its drag. It is asked
///   with the areas the window itself owns — its root view and its caption
///   bar — so that only a capture by something ELSE stands the caption down;
///   the caller has the whole of that reasoning.
fn caption_press_is_clients(over_content: bool, mouse_held_outside: bool) -> bool {
    over_content || mouse_held_outside
}

/// The room this window keeps back from its body for a docked design panel,
/// given the width the panel's band takes (`band`, zero while the panel is
/// hidden or floats over the app).
///
/// The app is laid out in the window less the band, and the panel draws in
/// the band beside it, so the app looks exactly as if the window had been
/// made narrower by the panel's width -- without the window being resized,
/// which would move the caption bar's own buttons and put the panel outside
/// the surface it draws in.
///
/// It is a layout constraint on the body's walk, imposed by the window as it
/// lays the body out on every draw, and never a property written into the
/// app. That is the whole point. The body is the app's own template, and
/// anything written into it is taken away again by the next thing that
/// re-applies it: a theme install, a live edit, a style reload. The panel
/// used to run its width into the body as a script margin, and every reload
/// laid the app out at full width for a frame before the margin was put back
/// -- the top bar gave its title back and took it away again six times a
/// second while a theme slider moved. A reserve kept by the window has
/// nothing to lose to a reload, so the first draw after one is laid out the
/// same as the draw before it.
///
/// It is added to whatever margin the body has of its own, so a body that
/// keeps a right margin keeps it beside the panel as well.
///
/// Only a window whose template has the panel keeps anything back: an app
/// with a window of its own making, without a `tweaker`, never sees a band.
fn docked_body_reserve(view: &View, band: f64) -> Option<Inset> {
    let has_panel = view.children.iter().any(|(id, _)| *id == id!(tweaker));
    (has_panel && band > 0.5).then(|| Inset {
        right: band,
        ..Default::default()
    })
}

/// Keep [`docked_body_reserve`] back from the body of the window view
/// `view`, before that view lays the body out.
fn dock_body(view: &mut View, band: f64) {
    let reserve = docked_body_reserve(view, band);
    view.set_child_reserve(id!(body), reserve);
}

#[cfg(test)]
mod dock_tests {
    //! The window's view on its own, laid out the way `Window::draw_walk`
    //! lays it out -- `dock_body` first, then the view -- with no platform
    //! window under it: a test that makes its own graphics device takes the
    //! rest of the suite down with it.
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;

    // The panel's own arithmetic, from the tweaker family, which the core
    // does not link: a docked panel reserves its width and a closed one
    // nothing, and a splitter drag clamps the width to 180..560, moving
    // nothing when it would not change it.
    fn band_reserve(on: bool, sidebar_width: f64) -> f64 {
        if on { sidebar_width } else { 0.0 }
    }
    fn dragged_sidebar_width(current: f64, window_right: f64, pointer_x: f64) -> Option<f64> {
        let width = (window_right - pointer_x).clamp(180.0, 560.0);
        ((current - width).abs() >= 0.01).then_some(width)
    }

    /// The window's starting size in the storybook, and the panel's default.
    const WINDOW: DVec2 = dvec2(1400.0, 900.0);
    const BAND: f64 = 280.0;

    struct Rig {
        cx: Cx,
        view: View,
        /// What the view was built from, and so what a reload applies again.
        source: ScriptValue,
        pass: DrawPass,
        list: DrawList2d,
    }

    fn cx() -> Cx {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let _ = crate::makepad_draw::makepad_platform::shader_error::take();
        cx
    }

    fn rig(mut cx: Cx, source: ScriptValue) -> Rig {
        let view = cx.with_vm(|vm| {
            assert!(vm.take_errors().is_empty(), "the window view did not build");
            View::script_from_value(vm, source)
        });
        let pass = DrawPass::new(&mut cx);
        let list = DrawList2d::new(&mut cx);
        Rig { cx, view, source, pass, list }
    }

    /// The children the window template gives its view, in its order: the
    /// caption, the app's body (a KeyboardView, as there), the panel. The
    /// body states its margin, as the storybook's does (`margin: 0.`), so a
    /// reload writes it.
    fn window_view() -> Rig {
        let mut cx = cx();
        let source = cx.with_vm(|vm| {
            crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    caption := View{width: Fill height: 30}
                    body := KeyboardView{width: Fill height: Fill margin: 0. cursor: MouseCursor.Default}
                    tweaker := View{width: 0 height: 0}
                }
            })
        });
        rig(cx, source)
    }

    /// The same, with a body that keeps a right margin of its own.
    fn window_view_with_body_margin() -> Rig {
        let mut cx = cx();
        let source = cx.with_vm(|vm| {
            crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    caption := View{width: Fill height: 30}
                    body := KeyboardView{width: Fill height: Fill margin: Inset{right: 12}}
                    tweaker := View{width: 0 height: 0}
                }
            })
        });
        rig(cx, source)
    }

    /// A window of an app's own making, without the panel in it.
    fn window_view_without_panel() -> Rig {
        let mut cx = cx();
        let source = cx.with_vm(|vm| {
            crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    caption := View{width: Fill height: 30}
                    body := KeyboardView{width: Fill height: Fill}
                }
            })
        });
        rig(cx, source)
    }

    /// One frame of the window view, `band` wide for the panel. Does what
    /// `Window::draw_walk` does in the order it does it, and nothing that the
    /// panel's own draw does: the panel is not drawn here at all, which is the
    /// point -- the body's width may not wait on it.
    fn frame(rig: &mut Rig, band: f64) {
        dock_body(&mut rig.view, band);
        let cx = &mut rig.cx;
        rig.pass.set_size(cx, WINDOW);
        cx.redraw_all();
        let event = std::mem::take(&mut cx.new_draw_event);
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&rig.pass, Some(1.0));
        rig.list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(WINDOW, Layout::flow_overlay());
        let walk = rig.view.walk;
        while rig
            .view
            .draw_walk(&mut cx2d, &mut Scope::empty(), walk)
            .is_step()
        {}
        cx2d.end_pass_sized_turtle();
        rig.list.end(&mut cx2d);
        cx2d.end_pass(&rig.pass);
    }

    fn child(rig: &Rig, id: LiveId) -> WidgetRef {
        rig.view
            .children
            .iter()
            .find(|(c, _)| *c == id)
            .map(|(_, w)| w.clone())
            .unwrap_or_else(|| panic!("the window view has no {id}"))
    }

    fn rect_of(rig: &Rig, id: LiveId) -> Rect {
        child(rig, id).area().rect(&rig.cx)
    }

    /// Apply the window view again from its own source, the way a reload
    /// does: a style reload (a theme install) with `ScriptReapply`, a file
    /// edit with `Reload`, a safe-area re-bake with `Rebake`.
    fn reload(rig: &mut Rig, apply: Apply) {
        let source = rig.source;
        let view = &mut rig.view;
        rig.cx.with_vm(|vm| {
            view.script_apply(vm, &apply, &mut Scope::empty(), source);
            assert!(vm.take_errors().is_empty(), "the reload did not apply cleanly");
        });
    }

    /// A compiler patch under `makepad run` that changed what the designs
    /// build (a layout, an item added) but no design's text runs them again
    /// with `Rebake`, which keeps what code set at run time: an app's title,
    /// which it sets to its document's name, went back to its design's text
    /// when a layout patch of Button ran every design again with `Reload`
    /// (11-28). An edit of a design's text still reloads it, the template's
    /// value winning, and a patch of bodies alone runs no design.
    #[cfg(relax)]
    #[test]
    fn a_layout_only_patch_reruns_the_designs_with_rebake_and_keeps_a_code_set_title() {
        let mut cx = cx();
        let source = cx.with_vm(|vm| {
            crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    title := Label{text: "App"}
                }
            })
        });
        let mut rig = rig(cx, source);
        let title = child(&rig, id!(title));
        // a patch of this file, which has a design
        let patch = |bodies: &[&str], changed: std::relax::Changed| std::relax::Patched {
            files: vec![file!().to_string()],
            bodies: bodies.iter().map(|b| b.to_string()).collect(),
            changed,
            resources: Vec::new(),
        };
        let layout = std::relax::Changed { layouts: true, ..Default::default() };
        let item = std::relax::Changed { items: true, ..Default::default() };
        for (what, patched, rebake, after) in [
            ("a layout-only patch", patch(&["draw_walk"], layout), true, "Document · App"),
            ("a patch that added an item", patch(&[], item), true, "Document · App"),
            ("a design edit", patch(&["script_mod"], layout), false, "App"),
        ] {
            title.set_text(&mut rig.cx, "Document · App");
            rig.cx.take_live_patch(&patched);
            assert!(rig.cx.process_live_edit(), "{what} runs the designs again");
            let apply = rig.cx.live_edit_apply();
            assert_eq!(matches!(apply, Apply::Rebake), rebake, "{what}: applied with {apply:?}");
            // what the app's LiveEdit handler does: its tree applied again from its template
            reload(&mut rig, apply);
            assert_eq!(title.text(), after, "{what}: the title after it");
        }
        rig.cx.take_live_patch(&patch(&["handle_event"], Default::default()));
        assert!(!rig.cx.process_live_edit(), "a patch of bodies alone runs no design again");
    }

    /// The app is laid out beside the panel: the window less the band, from
    /// the window's left edge. Nothing else in the window gives anything up
    /// -- the caption bar runs the whole width under the panel as it always
    /// has.
    #[test]
    fn the_body_is_laid_out_beside_the_band() {
        let mut rig = window_view();
        frame(&mut rig, BAND);
        let body = rect_of(&rig, id!(body));
        assert_eq!(body.pos.x, 0.0);
        assert_eq!(body.size.x, WINDOW.x - BAND, "the body is the window less the band");
        assert_eq!(body.size.y, WINDOW.y - 30.0, "and keeps its whole height");
        assert_eq!(rect_of(&rig, id!(caption)).size.x, WINDOW.x);

        // The panel going away gives the whole width back on the next draw.
        frame(&mut rig, 0.0);
        assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x);
    }

    /// The panel hidden, floating, or not in the window at all: the body is
    /// laid out exactly as an app without a panel lays it out, and the
    /// window keeps nothing back.
    #[test]
    fn the_body_has_its_full_width_with_the_panel_hidden_floating_or_absent() {
        let mut rig = window_view();
        // Hidden, and floating: both are a band of nothing by the time the
        // window reads it.
        for band in [band_reserve(false, BAND), 0.0] {
            frame(&mut rig, band);
            assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x);
            assert!(rig.view.child_reserve().is_none(), "nothing kept back at {band}");
        }
        // Absent: a window without the panel keeps nothing back, whatever
        // the session says.
        let mut rig = window_view_without_panel();
        frame(&mut rig, BAND);
        assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x);
        assert!(rig.view.child_reserve().is_none());
    }

    /// The band is added to the body's own margin, never put in its place:
    /// a body that keeps a right margin keeps it beside the panel, and has
    /// it back when the panel goes.
    #[test]
    fn a_body_keeps_its_own_margin_beside_the_band() {
        let mut rig = window_view_with_body_margin();
        frame(&mut rig, BAND);
        assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x - 12.0 - BAND);
        frame(&mut rig, 0.0);
        assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x - 12.0);
    }

    /// The bug itself. A reload re-applies the app's body from its own
    /// template, and the very next draw -- with no draw of the panel in
    /// between -- must lay it out beside the band already. A frame at full
    /// width there is the top bar giving its title back and taking it away
    /// again on every theme the equalizer installs.
    ///
    /// The first half is the way the panel used to do it, kept as the
    /// reason: a margin written INTO the body is gone after the reload, and
    /// the draw that follows is at full width until something writes it
    /// again.
    #[test]
    fn the_first_draw_after_a_reload_is_already_beside_the_band() {
        for apply in [Apply::ScriptReapply, Apply::Reload, Apply::Rebake] {
            // Then: the band written into the body as its margin.
            let mut rig = window_view();
            {
                let body = child(&rig, id!(body));
                let mut body = body.borrow_mut::<crate::keyboard_view::KeyboardView>().unwrap();
                body.walk.margin.right = BAND;
            }
            frame(&mut rig, 0.0);
            assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x - BAND);
            reload(&mut rig, apply.clone());
            frame(&mut rig, 0.0);
            assert_eq!(
                rect_of(&rig, id!(body)).size.x,
                WINDOW.x,
                "{apply:?}: a margin written into the body should not have survived its reload"
            );

            // Now: the band kept back by the window.
            let mut rig = window_view();
            frame(&mut rig, BAND);
            assert_eq!(rect_of(&rig, id!(body)).size.x, WINDOW.x - BAND);
            reload(&mut rig, apply.clone());
            frame(&mut rig, BAND);
            assert_eq!(
                rect_of(&rig, id!(body)).size.x,
                WINDOW.x - BAND,
                "{apply:?}: the first draw after the reload laid the app out at full width"
            );
        }
    }

    /// A splitter drag is a relayout and nothing more. Each move changes one
    /// number in the session, and the body follows it on the next draw --
    /// with nothing parsed, nothing applied to the app and no module rebuilt
    /// or asked for.
    ///
    /// "Nothing applied" is read off the body itself: its cursor is set at
    /// runtime to something its template does not say, and any apply of the
    /// body puts the template's back. The same test proves the probe can
    /// tell, by applying once at the end and watching it go.
    #[test]
    fn a_splitter_drag_is_a_relayout_and_nothing_more() {
        let mut rig = window_view();
        let body = child(&rig, id!(body));
        let set_probe = |body: &WidgetRef| {
            body.borrow_mut::<crate::keyboard_view::KeyboardView>().unwrap().cursor =
                Some(MouseCursor::Hand);
        };
        let probe = |body: &WidgetRef| body.borrow::<crate::keyboard_view::KeyboardView>().unwrap().cursor;
        set_probe(&body);

        let mut width = BAND;
        frame(&mut rig, band_reserve(true, width));
        let window_right = WINDOW.x;
        let mut moves = 0;
        let mut relayouts = 0;
        // Out to the wide clamp and back in to the narrow one, a point at a
        // time, as a hand drags it.
        let path = (0..400)
            .map(|step| WINDOW.x - BAND - step as f64)
            .chain((0..560).map(|step| WINDOW.x - BAND - 400.0 + step as f64));
        for pointer_x in path {
            moves += 1;
            if let Some(next) = dragged_sidebar_width(width, window_right, pointer_x) {
                width = next;
                relayouts += 1;
            }
            frame(&mut rig, band_reserve(true, width));
            assert_eq!(
                rect_of(&rig, id!(body)).size.x,
                WINDOW.x - width,
                "the body did not follow the band at pointer {pointer_x}"
            );
        }
        assert_eq!(moves, 960);
        assert!(relayouts > 0 && relayouts < moves, "the clamps should have held some moves still");
        assert_eq!(width, 180.0, "the drag ended on the narrow clamp");

        // Nothing applied to the body, nothing rebuilt, nothing asked for.
        assert_eq!(probe(&body), Some(MouseCursor::Hand), "the drag applied the app's body");
        assert!(!rig.cx.pending_style_reload, "the drag asked for a module rebuild");
        assert!(!rig.cx.pending_live_edit_request, "the drag asked for a live edit");
        assert!(!rig.cx.pending_script_reapply, "the drag asked for a re-apply");

        // And the probe is one that can tell: one apply, and it is gone.
        reload(&mut rig, Apply::ScriptReapply);
        assert_ne!(probe(&body), Some(MouseCursor::Hand), "the probe survives an apply, so it proves nothing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bare caption is the window manager's to drag — that is the whole
    /// point of a caption bar, and the fix must not take it away.
    #[test]
    fn a_press_on_bare_caption_still_drags_the_window() {
        assert!(!caption_press_is_clients(false, false));
    }

    /// A control that holds the mouse keeps it: this query arrives per
    /// mouse-move, so a fader dragged up into the caption must not hand the
    /// pointer to the window manager half way through its drag.
    #[test]
    fn a_control_holding_the_mouse_never_drags_the_window() {
        assert!(caption_press_is_clients(false, true));
    }

    /// And the press half, unchanged: the chrome buttons, the app's own
    /// toolbar and the design panel keep their presses.
    #[test]
    fn a_press_over_caption_content_is_the_clients() {
        assert!(caption_press_is_clients(true, false));
    }

    #[test]
    fn window_can_defer_its_initial_native_surface() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);

        assert!(!apply_initial_create_policy(&mut cx, &window, true));
        assert!(apply_initial_create_policy(&mut cx, &window, false));
        assert!(!apply_initial_create_policy(&mut cx, &window, false));
    }

    #[test]
    fn drag_anywhere_leaves_its_clients_their_presses() {
        let point = dvec2(24.0, 16.0);
        let client = Rect { pos: point, size: dvec2(80.0, 24.0) };
        let hidden = Rect { pos: point, size: Vec2d::default() };

        assert!(
            matches!(classify_drag_anywhere(false, &[], point), WindowDragQueryResponse::Caption),
            "the picture is the handle"
        );
        assert!(
            matches!(classify_drag_anywhere(false, &[client], point), WindowDragQueryResponse::Client),
            "a control keeps its press"
        );
        assert!(
            matches!(classify_drag_anywhere(false, &[hidden], point), WindowDragQueryResponse::Caption),
            "a hidden control holds nothing"
        );
        assert!(
            matches!(classify_drag_anywhere(true, &[], point), WindowDragQueryResponse::Client),
            "a presenting window stays put"
        );
    }

    #[test]
    fn native_button_geometry_wins_during_configure_to_draw_transition() {
        let stale_caption = Rect {
            pos: dvec2(0.0, 0.0),
            size: dvec2(800.0, 29.0),
        };
        let stale_buttons = Rect {
            pos: dvec2(662.0, 0.0),
            size: dvec2(138.0, 29.0),
        };
        let configured_buttons = Rect {
            pos: dvec2(1782.0, 0.0),
            size: dvec2(138.0, 29.0),
        };
        assert!(matches!(
            classify_window_drag_query(
                true,
                stale_caption,
                stale_buttons,
                configured_buttons,
                dvec2(1851.0, 14.0),
            ),
            WindowDragQueryResponse::Client
        ));
        assert!(matches!(
            classify_window_drag_query(
                true,
                stale_caption,
                stale_buttons,
                Rect::default(),
                dvec2(400.0, 14.0),
            ),
            WindowDragQueryResponse::Caption
        ));

        let zoomed_buttons = Rect {
            pos: dvec2(708.0, 0.0),
            size: dvec2(92.0, 19.0),
        };
        assert_eq!(
            configured_window_buttons_rect(zoomed_buttons, configured_buttons),
            Rect {
                pos: dvec2(1828.0, 0.0),
                size: dvec2(92.0, 19.0),
            }
        );
        let configured_caption =
            configured_window_caption_rect(stale_caption, dvec2(1920.0, 1080.0));
        assert!(matches!(
            classify_window_drag_query(
                true,
                configured_caption,
                stale_buttons,
                configured_buttons,
                dvec2(1200.0, 14.0),
            ),
            WindowDragQueryResponse::Caption
        ));
    }
}

impl Window {
    /// The window's safe area, which the soft keyboard keeps its keys inside (a home indicator
    /// under them, a camera cutout beside them).
    fn safe_area(&self, cx: &Cx) -> SafeAreaInsets {
        cx.windows[self.window.handle.window_id()].window_geom.safe_area_insets
    }

    /// The window's fold, under which the soft keyboard docks when its crease runs across.
    fn fold_hinge(&self, cx: &Cx) -> Option<FoldHinge> {
        cx.windows[self.window.handle.window_id()].window_geom.fold_hinge()
    }

    /// Freeze what the window shows now, then fade from it to what is drawn
    /// next over `secs`. Make the change on [`WindowAction::CrossfadeReady`]
    /// ([`WindowRef::crossfade_ready`]). With `hold` the frozen frame stays
    /// fully up after ready until [`Window::start_crossfade`] (for a change
    /// that lands later, like a restyle that recompiles shaders), at most
    /// 1.5 s. Costs nothing until asked: one GPU copy of the frame, a quad
    /// for the fade, then everything is freed.
    pub fn begin_crossfade(&mut self, cx: &mut Cx, secs: f64, hold: bool) {
        if let Some(old) = self.crossfade.take() {
            cx.release_window_snapshot(&old.texture);
        }
        let texture = cx.request_window_snapshot(self.window.handle.window_id());
        let now = cx.seconds_since_app_start();
        self.crossfade = Some(Crossfade { texture, secs: secs.max(0.01), asked_at: now, hold, ready_at: None, start_asked: false, settle: 0, skips_seen: 0, start_asked_at: None, started: None });
        self.crossfade_frame = cx.new_next_frame();
    }

    /// The change is drawn: fade a held crossfade out from now.
    pub fn start_crossfade(&mut self, cx: &mut Cx) {
        if let Some(fade) = &mut self.crossfade {
            if fade.ready_at.is_some() && fade.started.is_none() {
                fade.start_asked = true;
                fade.start_asked_at.get_or_insert(cx.seconds_since_app_start());
                self.crossfade_list.redraw(cx);
            }
        }
    }

    fn step_crossfade(&mut self, cx: &mut Cx) {
        let uid = self.widget_uid();
        let Some(fade) = &mut self.crossfade else { return };
        let now = cx.seconds_since_app_start();
        match cx.window_snapshot_state(&fade.texture) {
            WindowSnapshotState::Pending if now - fade.asked_at < CROSSFADE_WAIT => {
                self.crossfade_frame = cx.new_next_frame();
            }
            WindowSnapshotState::Pending | WindowSnapshotState::Unavailable => {
                let fade = self.crossfade.take().unwrap();
                cx.release_window_snapshot(&fade.texture);
                cx.widget_action(uid, WindowAction::CrossfadeReady);
            }
            WindowSnapshotState::Captured => {
                if fade.ready_at.is_none() {
                    fade.ready_at = Some(now);
                    cx.widget_action(uid, WindowAction::CrossfadeReady);
                }
                let ready_at = fade.ready_at.unwrap_or(now);
                if fade.started.is_none() && (!fade.hold || now - ready_at >= CROSSFADE_HOLD) {
                    fade.started = Some(now);
                }
                let started = fade.started.unwrap_or(now);
                if fade.started.is_some() && now - started >= fade.secs {
                    let fade = self.crossfade.take().unwrap();
                    cx.release_window_snapshot(&fade.texture);
                } else {
                    self.crossfade_frame = cx.new_next_frame();
                }
                self.crossfade_list.redraw(cx);
            }
        }
    }

    /// The frozen frame over everything, fading; an empty list once done.
    fn draw_crossfade(&mut self, cx: &mut Cx2d) {
        let now = cx.seconds_since_app_start();
        if let Some(fade) = &mut self.crossfade {
            if fade.start_asked && fade.started.is_none() {
                // Count complete frames only: one that left a draw out (a
                // new style's pipeline still compiling) starts the count over,
                // so the old picture stays until the new one is whole.
                let skips = cx.pipeline_skips();
                if skips != fade.skips_seen || cx.pipelines_pending() > 0 {
                    fade.skips_seen = skips;
                    fade.settle = 0;
                } else {
                    fade.settle += 1;
                }
                let waited = fade.ready_at.map(|t| now - t).unwrap_or(0.0);
                if fade.settle > CROSSFADE_SETTLE || waited >= CROSSFADE_HOLD {
                    fade.started = Some(now);
                }
            }
        }
        let alpha = match &self.crossfade {
            Some(Crossfade { texture, secs, ready_at: Some(_), started, .. }) => {
                let t = started.map(|started| ((now - started) / secs).clamp(0.0, 1.0)).unwrap_or(0.0);
                self.draw_snapshot.draw_vars.set_texture(0, texture);
                Some((1.0 - t * t * (3.0 - 2.0 * t)) as f32)
            }
            _ => None,
        };
        // The note, while the frozen picture is held past a moment.
        let note = match &self.crossfade {
            Some(Crossfade { started: None, start_asked_at: Some(t), .. }) if !self.crossfade_note.is_empty() && now - t > 0.15 => true,
            _ => false,
        };
        if alpha.is_none() && !self.crossfade_drawn {
            return;
        }
        self.crossfade_list.begin_always(cx);
        if let Some(alpha) = alpha {
            self.draw_snapshot.draw_vars.set_uniform(cx, id!(snapshot_alpha), &[alpha]);
            // Above the overlays' depth ladder (at most 64 + their content's
            // 20), under the near plane at 100.
            self.draw_snapshot.draw_depth = 40.0;
            let size = cx.current_pass_size();
            self.draw_snapshot.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
            if note {
                let bar = self.view(cx, ids!(caption_bar)).area().rect(cx);
                let h = if bar.size.y > 1.0 { bar.size.y } else { 28.0 };
                let text = self.crossfade_note.clone();
                let w = self.draw_note.layout(cx, 0.0, 0.0, None, false, Align::default(), &text).size_in_lpxs.width as f64;
                let th = self.draw_note.layout(cx, 0.0, 0.0, None, false, Align::default(), &text).size_in_lpxs.height as f64;
                // A slow breath, so it reads as working, not stuck.
                let pulse = 0.65 + 0.35 * (now * 3.0).sin();
                let keep = self.draw_note.color;
                self.draw_note.color.w = keep.w * pulse as f32;
                self.draw_note.draw_depth = 41.0;
                self.draw_note.draw_abs(cx, dvec2((size.x - w) * 0.5, (h - th) * 0.5), &text);
                self.draw_note.color = keep;
            }
        }
        self.crossfade_list.end(cx);
        self.crossfade_drawn = alpha.is_some();
    }
}

impl WindowRef {
    pub fn begin_crossfade(&self, cx: &mut Cx, secs: f64, hold: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.begin_crossfade(cx, secs, hold);
        }
    }

    pub fn start_crossfade(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.start_crossfade(cx);
        }
    }

    /// How long the frozen picture has been held after the change was made
    /// (the new one not yet drawn whole: its shaders compiling), if it is.
    /// Hide the stock caption bar and let `region` (an app-drawn caption,
    /// such as a device's top rail) drag the window instead, with `clients`
    /// the controls on it; `None` gives the stock caption bar back.
    pub fn set_drag_region(&self, cx: &mut Cx, region: Option<(WidgetRef, Vec<WidgetRef>)>) {
        if let Some(mut inner) = self.borrow_mut() {
            let changed = inner.drag_region.is_some() != region.is_some();
            inner.drag_region = region;
            if changed {
                // Natively the platform leaves its decorations off; under the WM every
                // makepad window draws its own chrome anyway.
                if !under_wm(cx) {
                    cx.set_own_window_chrome(inner.drag_region.is_some());
                }
                inner.caption_has_content = None;
                inner.caption_window_gap = None;
                inner.caption_centering_inputs = None;
                inner.drag_query_cache = None;
                inner.sync_caption_bar_state(cx);
                inner.redraw(cx);
            }
        }
    }

    /// Whether the window has the in-app developer tools now ([`WindowDevTools`]).
    pub fn dev_tools_enabled(&self) -> bool {
        self.borrow().is_some_and(|inner| inner.dev_tools_enabled())
    }

    /// Turn the window's in-app developer tools on or off, over its `dev_tools` ([`WindowDevTools`]).
    pub fn set_dev_tools_enabled(&self, cx: &mut Cx, enabled: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_dev_tools_enabled(cx, enabled);
        }
    }

    /// Replace the widgets that keep their presses in a [`WindowDrag::Window`] window.
    pub fn set_drag_clients(&self, _cx: &mut Cx, clients: Vec<WidgetRef>) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.drag_clients = clients;
            inner.drag_query_cache = None;
        }
    }

    /// Toggle fullscreen on this window's screen, restoring its previous geometry on exit.
    pub fn toggle_fullscreen(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.toggle_fullscreen_or_maximize(cx, true);
        }
    }

    /// The note shown over a held crossfade (empty: none).
    pub fn set_crossfade_note(&self, note: &str) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.crossfade_note = note.to_string();
        }
    }

    pub fn crossfade_waiting(&self, cx: &Cx) -> Option<f64> {
        let inner = self.borrow()?;
        let fade = inner.crossfade.as_ref()?;
        if fade.started.is_some() {
            return None;
        }
        fade.start_asked_at.map(|t| cx.seconds_since_app_start() - t)
    }

    /// The frozen picture is up: make the change now.
    pub fn crossfade_ready(&self, actions: &Actions) -> bool {
        actions
            .find_widget_action(self.widget_uid())
            .is_some_and(|action| matches!(action.cast(), WindowAction::CrossfadeReady))
    }

    pub fn set_title(&self, cx: &mut Cx, title: &str) {
        if let Some(mut inner) = self.borrow_mut() {
            if inner.window.title == title {
                return;
            }
            inner.window.title = title.to_string();
            inner.window.handle.set_title(cx, title.to_string());
            inner.last_synced_title = None;
            inner.sync_caption_title(cx);
        }
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.borrow().map(|inner| inner.window.handle.window_id())
    }

    pub fn get_inner_size(&self, cx: &Cx) -> Vec2d {
        if let Some(inner) = self.borrow() {
            inner.window.handle.get_inner_size(cx)
        } else {
            dvec2(0.0, 0.0)
        }
    }

    pub fn get_position(&self, cx: &Cx) -> Vec2d {
        if let Some(inner) = self.borrow() {
            inner.window.handle.get_position(cx)
        } else {
            dvec2(0.0, 0.0)
        }
    }
    pub fn is_fullscreen(&self, cx: &Cx) -> bool {
        if let Some(inner) = self.borrow() {
            inner.window.handle.is_fullscreen(cx)
        } else {
            false
        }
    }
    pub fn is_maximized(&self, cx: &Cx) -> bool {
        if let Some(inner) = self.borrow() {
            inner.window.handle.is_maximized(cx)
        } else {
            false
        }
    }
    /// OS-native maximize (Windows: `ShowWindow(SW_MAXIMIZE)`; macOS: `toggleFullScreen:`, the
    /// same as `fullscreen()`). Windows, X11 and Wayland report this state as
    /// `window_geom.is_maximized`, macOS as `is_fullscreen`. Every desktop backend also handles
    /// `fullscreen()`, so a window that wants fullscreen everywhere asks for that (or
    /// `toggle_fullscreen`), not for this.
    pub fn maximize(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.maximize(cx);
        }
    }
    /// See `maximize()`.
    pub fn restore(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.restore(cx);
        }
    }

    /// Minimize the window (the platform's own animation, if any).
    pub fn minimize(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.minimize(cx);
        }
    }

    /// Bring the window to the front with the keyboard, the app with it (`WindowHandle::activate`).
    pub fn activate(&self, cx: &mut Cx, activation_token: Option<String>) {
        if let Some(inner) = self.borrow() {
            inner.window.handle.activate(cx, activation_token);
        }
    }

    /// Hide the window, or show it again in front with the app activated (a tray app's panel:
    /// hide it on `WindowCloseRequested` with `accept_close.set(false)`, show it from the tray).
    pub fn set_visible(&self, cx: &mut Cx, visible: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.set_visible(cx, visible);
        }
    }

    /// Make the window when it was not made at the start (`create_on_start: false`), else show
    /// it again in front (`WindowHandle::show`): a tray app's regular window.
    pub fn show(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.show(cx);
            inner.view.redraw(cx);
        }
    }

    /// Show a tray app's dropdown window (`dropdown: true`, `create_on_start: false`) at tray
    /// `tray`'s icon, `size` points large (`WindowHandle::show_at_tray`): made on first use,
    /// placed again (and resized) on every call. Hide it with `set_visible(cx, false)` on its
    /// `Event::PopupDismissed` and on Esc.
    pub fn show_at_tray(&self, cx: &mut Cx, tray: LiveId, size: Vec2d) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.show_at_tray(cx, tray, size);
            inner.view.redraw(cx);
        }
    }

    /// Shows the notice at the requested screen corner without activating the app.
    pub fn show_notice(&self, cx: &mut Cx, place: NoticePlace) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.show_notice(cx, place);
            inner.view.redraw(cx);
        }
    }

    /// Close the window through the platform, the way its own caption
    /// button does — the app sees the ordinary window-close path.
    pub fn close(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.close_after_recording(cx, false);
        }
    }
    /// See `WindowHandle::set_chromeless_when_maximized` (Windows only;
    /// other backends ignore it).
    pub fn set_chromeless_when_maximized(&self, cx: &mut Cx, chromeless: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.set_chromeless_when_maximized(cx, chromeless);
        }
    }
    pub fn resize(&self, cx: &mut Cx, size: Vec2d) {
        if let Some(inner) = self.borrow() {
            inner.resize(cx, size);
        }
    }

    pub fn reposition(&self, cx: &mut Cx, size: Vec2d) {
        if let Some(inner) = self.borrow() {
            inner.reposition(cx, size);
        }
    }
    pub fn fullscreen(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_fullscreen(cx);
        }
    }
    pub fn disable_fullscreen(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.window.handle.normal(cx);
        }
    }
    /// Configure the window's size, position, title, and whether it starts fullscreen.
    ///
    /// With `fullscreen`, creation sends the same fullscreen window state as
    /// [`fullscreen()`](Self::fullscreen), which every desktop backend handles (macOS
    /// native fullscreen, Win32 the whole monitor, X11 `_NET_WM_STATE_FULLSCREEN`,
    /// Wayland `set_fullscreen`). On Android, iOS and tvOS the main window fills the screen
    /// anyway and this is ignored; call `fullscreen()` there to hide the system bars.
    ///
    /// `inner_size` and `position` still apply: the window is created there first, and
    /// that is the geometry it returns to on leaving fullscreen. Wayland ignores
    /// `position`; the protocol has no way for a client to place its own toplevel.
    ///
    /// This only works in app startup, before the window is created.
    pub fn configure_window(
        &self,
        cx: &mut Cx,
        inner_size: Vec2d,
        position: Vec2d,
        fullscreen: bool,
        title: String,
    ) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.configure_window(cx, inner_size, position, fullscreen, title);
        }
    }

    pub fn configure_macos_window(&self, cx: &mut Cx, config: MacosWindowConfig) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.configure_macos_window(cx, config);
        }
    }

    pub fn configure_wayland_decorations(
        &self,
        cx: &mut Cx,
        preference: WaylandDecorationPreference,
    ) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.configure_wayland_decorations(cx, preference);
        }
    }
}

impl Widget for Window {
    fn semantics(&self, cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::Window;
        let window = &cx.windows[self.window.handle.window_id()];
        let title = if self.window.title.is_empty() { &window.create_title } else { &self.window.title };
        makepad_platform::a11y::set_string(&mut node.name, title);
        node.bounds = a11y_tree::Rect { x: 0.0, y: 0.0, w: window.window_geom.inner_size.x as f32, h: window.window_geom.inner_size.y as f32 };
    }

    fn visit_cancel(&self, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        (self.has_focus || !self.focus_known) && self.cancel_children_impl(visit)
    }

    // A swipe belongs to the window it starts in, even one without focus, just like a scroll.
    fn visit_cancel_for_swipe(&self, window_id: WindowId, visit: &mut dyn FnMut(LiveId, WidgetRef)) -> bool {
        window_id == self.window.window_id() && self.cancel_children_impl(visit)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // A drag-anywhere window's double click toggles maximise or fullscreen (`double_click`).
        // Under the WM the WM does it (the press is a caption press there), except while the
        // window is fullscreen: then the press is the content's, so the window restores itself.
        if self.drag == WindowDrag::Window {
            if let Event::MouseDown(down) = event {
                if down.window_id == self.window.window_id() {
                    let hosted_fullscreen = cx.hosted_fullscreen(self.window.window_id());
                    // A double click on the picture still restores from fullscreen.
                    // Only registered clients keep the double click for themselves.
                    if (!under_wm(cx) || hosted_fullscreen) && matches!(
                        classify_drag_anywhere(false, &self.drag_client_rects(cx), down.abs),
                        WindowDragQueryResponse::Caption
                    ) {
                        let double = self.drag_last_press.is_some_and(|(at, pos)| down.time - at < 0.4 && (pos - down.abs).length() < 6.0);
                        self.drag_last_press = if double { None } else { Some((down.time, down.abs)) };
                        if double {
                            self.toggle_fullscreen_or_maximize(cx, self.double_click == WindowDoubleClick::Fullscreen);
                        }
                    } else {
                        self.drag_last_press = None;
                    }
                }
            }
        }
        // Before anything under the window can hit-test this event against a
        // lock whose owner no longer exists.
        crate::overlay_place::release_orphaned_sweep_locks(cx);
        // And the scroll blocks of a modal dropped while it was open.
        crate::modal::release_orphaned_scroll_blocks(cx);
        if self.crossfade_frame.is_event(event).is_some() {
            self.step_crossfade(cx);
        }
        self.handle_direct_mouse_cursor(cx, event);
        self.handle_synthetic_cursor(cx, event);
        self.handle_drag_visual(cx, event);
        crate::desktop_style::handle_event(cx, event);
        if let Event::Custom(json) = event {
            if let Some(keyboard) = makepad_platform::ime::HostedKeyboard::parse(json) {
                if keyboard.dismiss { cx.text_ime_was_dismissed(); }
                let time = cx.seconds_since_app_start();
                let event = if keyboard.height > 0.0 {
                    VirtualKeyboardEvent::WillShow { time, height: keyboard.height, duration: 0.22, ease: makepad_platform::event::Ease::OutCubic }
                } else {
                    VirtualKeyboardEvent::WillHide { time, height: 0.0, duration: 0.22, ease: makepad_platform::event::Ease::OutCubic }
                };
                // This event skips `call_event_handler`, which is where the height normally gets noted.
                cx.keyboard.note_virtual_keyboard_event(&event);
                self.view.handle_event(cx, &Event::VirtualKeyboard(event), scope);
                self.view.redraw(cx);
                return;
            }
        }
        if let Event::Draw(e) = event {
            let mut cx_draw = CxDraw::new(cx, e);
            let cx = &mut Cx2d::new(&mut cx_draw);
            self.draw_all(cx, scope);
            return;
        }
        if matches!(event, Event::LiveEdit) {
            // A live reload can re-apply DSL text over the caption label, so
            // force the next sync to push the title again.
            self.last_synced_title = None;
            self.caption_centering_inputs = None;
        }
        self.ensure_initialized(cx);

        let uid = self.widget_uid();

        //self.debug_view.handle_event(cx, event);
        //if self.show_performance_view {
        //    self.performance_view.handle_widget(cx, event);
        //}

        self.nav_control
            .handle_event(cx, event, self.main_draw_list.draw_list_id());
        self.overlay.handle_event(cx, event);
        // The recorder is fed the raw event before focus routing, so Ctrl+F10
        // works while a text input holds the caret, and is told which window
        // it is recording so its capture sink follows THIS window.
        self.screen_cap.set_window_id(self.window.window_id().id());
        if let Event::KeyDown(_) = event {
            let title = if self.window.title.is_empty() {
                &cx.windows[self.window.handle.window_id()].create_title
            } else {
                &self.window.title
            };
            let dpi = cx.windows[self.window.handle.window_id()].window_geom.dpi_factor;
            self.screen_cap.set_window_info(title, dpi);
        }
        if self.screen_cap.is_managed() && self.screen_cap.is_busy() {
            match event {
                Event::QuitRequested(request) => {
                    // If the app already owns asynchronous shutdown, leave
                    // the final quit to it. Otherwise this Window resumes it
                    // after every managed window's encoder has finished.
                    self.managed_quit_pending |= !request.handled.get();
                    request.handle();
                    self.screen_cap.stop(cx);
                }
                Event::WindowCloseRequested(request)
                    if request.window_id == self.window.window_id() && request.accept_close.get() => {
                    request.accept_close.set(false);
                    self.managed_close_pending = true;
                    log!("[makepad-remote] user closed window {}; finalizing Studio recording", request.window_id.id());
                    self.screen_cap.stop(cx);
                }
                _ => {}
            }
        }
        self.sync_dev_tools(cx);
        self.screen_cap.handle_event(cx, event, scope);
        if matches!(event, Event::Signal) {
            if let Some(snapshot) = self.ai_status_watch.as_ref().and_then(AppStatusWatcher::take_snapshot) {
                self.take_ai_status(cx, snapshot);
            }
        }
        let annotate_toggled = self.screen_cap.take_annotate_request();
        if annotate_toggled {
            let window = &cx.windows[self.window.handle.window_id()];
            let win_title = if self.window.title.is_empty() { window.create_title.clone() } else { self.window.title.clone() };
            let geom = window.window_geom.clone();
            self.build_annotate(cx).toggle(cx, &win_title, geom.dpi_factor, geom.inner_size);
        }
        let mut annotate_redraw = false;
        if let Some(annotate) = &mut self.annotate {
            if annotate.needs_background_events() || matches!(event, Event::Signal) {
                annotate.handle_background_event(cx, event);
            }
            if let Some((png, note)) = annotate.take_ready_issue() {
                self.screen_cap.submit_annotated_issue(cx, png, note);
            }
            annotate_redraw = annotate.take_redraw_request();
        }
        if self.screen_cap.take_redraw_request() || annotate_redraw {
            // The REC dot or annotation overlay appearing/updating is a change
            // to the draw lists, so it needs a real redraw.
            self.view.redraw(cx);
        }
        if self.screen_cap.take_repaint_request() {
            // A still app presents no frames, and a recorder with no frames is
            // an empty file. A repaint of the window's own pass re-presents its
            // draw lists without re-running the widget tree. Only that pass:
            // its offscreen children are unchanged, and re-dirtying them on
            // every tick re-rendered them all and kept them from ever reading
            // painted (the EDIT preview stalled "did not report painted").
            cx.repaint_pass(self.pass.handle.draw_pass_id());
        }
        if self.managed_quit_pending && !ScreenCap::managed_recordings_pending() && !self.screen_cap.is_busy() {
            self.managed_quit_pending = false;
            self.managed_close_pending = false;
            cx.quit();
        } else if self.managed_close_pending && !self.screen_cap.is_busy() {
            self.managed_close_pending = false;
            self.window.handle.close(cx);
        }
        if self.demo_next_frame.is_event(event).is_some() {
            if self.demo {
                self.demo_next_frame = cx.new_next_frame();
            }
            cx.repaint_pass_and_child_passes(self.pass.handle.draw_pass_id());
        }
        // The soft keyboard follows the window's size, which the arm below returns early on.
        if let Event::WindowGeomChange(ev) = event {
            if ev.window_id == self.window.window_id() {
                let (viewport, safe_area) = (ev.new_geom.inner_size, ev.new_geom.safe_area_insets);
                self.virtual_keyboard.sync_ime_visibility(cx, viewport, safe_area, ev.new_geom.fold_hinge());
            }
        }
        let is_for_other_window = match event {
            Event::WindowCloseRequested(ev) => ev.window_id != self.window.window_id(),
            Event::WindowClosed(ev) => {
                if ev.window_id == self.window.window_id() {
                    cx.widget_action(uid, WindowAction::WindowClosed)
                }
                true
            }
            Event::WindowGeomChange(ev) => {
                if ev.window_id == self.window.window_id() {
                    // Preserve physical cursor position when effective DPI changes before the next mouse event.
                    if matches!(cx.os_type(), OsType::LinuxDirect) {
                        let old_dpi = ev.old_geom.dpi_factor;
                        let new_dpi = ev.new_geom.dpi_factor;
                        if old_dpi.is_finite()
                            && new_dpi.is_finite()
                            && old_dpi > 0.0
                            && new_dpi > 0.0
                            && old_dpi != new_dpi
                        {
                            self.last_mouse_pos *= old_dpi / new_dpi;
                        }
                        // Native pointer bounds follow the chosen mirror-source; the cached
                        // cursor position must stay visible when the new source is smaller.
                        let size = ev.new_geom.inner_size;
                        if size.x.is_finite() && size.y.is_finite() && size.x > 0.0 && size.y > 0.0 {
                            self.last_mouse_pos.x = self.last_mouse_pos.x.clamp(0.0, size.x);
                            self.last_mouse_pos.y = self.last_mouse_pos.y.clamp(0.0, size.y);
                        }
                        self.main_draw_list.redraw(cx);
                    }
                    // The caption / buttons may have been re-laid-out; drop the WindowDragQuery
                    // geometry cache so it is recomputed on the next hit-test, and mark the
                    // areas non-authoritative until the redraw that answers this configure.
                    self.drag_query_cache = None;
                    self.drag_query_layout_valid = false;

                    // The display context follows the window: its size, safe area and fold.
                    let old_insets = cx.display_context.safe_area_insets;
                    cx.display_context.follow_window_geom(&ev.new_geom);
                    cx.display_context.updated_on_event_id = cx.event_id();

                    // Update safe area inset values on the script heap so
                    // Splash code can reference mod.widgets.SAFE_INSET_PAD_*.
                    cx.update_safe_inset_script_values(ev.new_geom.safe_area_insets);

                    // Only pin the caption height on macOS: the buttons there are OS traffic lights
                    // (fixed size, don't zoom) that the title lines up with. Elsewhere we draw the
                    // buttons ourselves, so height: Fit lets the bar zoom along with them instead.
                    if matches!(cx.os_type(), OsType::Macos) {
                        // The caption row may be taller or shorter than the system titlebar
                        // (an explicit height): the traffic lights centre on that row.
                        if let Some(h) = self.window.caption_bar_height_override {
                            cx.push_unique_platform_op(CxOsOp::CenterWindowButtons(
                                self.window.handle.window_id(),
                                h * 0.5,
                            ));
                        }
                        let new_buttons = ev.new_geom.window_chrome_buttons;
                        if new_buttons != Rect::default() {
                            // As the UI zooms in, the platform moves the traffic lights down,
                            // so centering the bar on them zooms it too.
                            let h = new_buttons.pos.y * 2.0 + new_buttons.size.y;
                            if self.system_caption_bar_height != Some(h) {
                                self.system_caption_bar_height = Some(h);
                                self.view(cx, ids!(caption_bar)).redraw(cx);
                            }
                        }
                    }

                    // If safe area insets changed, request a `script_mod`
                    // re-run so widget definitions that reference these
                    // primitives via `mod.widgets.SAFE_INSET_PAD_*` get the
                    // new values re-baked. `request_script_reapply` would
                    // not work here: those expressions are evaluated when
                    // `script_mod` runs, and `Apply::ScriptReapply` does
                    // not re-evaluate them. Not on the web: a page turns,
                    // folds and resizes its viewport often, each re-run
                    // evaluates the whole app again, and Startup already
                    // read the page's safe area (`display_context`). Web
                    // layouts follow later changes from
                    // `cx.display_context.safe_area_insets`, redrawn on
                    // this event.
                    if old_insets != ev.new_geom.safe_area_insets && !matches!(cx.os_type(), OsType::Web(_)) {
                        cx.request_live_edit();
                    }

                    // A browser can leave fullscreen without sending Escape. Content that
                    // hides its own chrome needs the transition as well as the window action.
                    if matches!(cx.os_type(), OsType::Web(_)) && ev.old_geom.is_fullscreen != ev.new_geom.is_fullscreen {
                        self.view.handle_event(cx, event, scope);
                    }
                    cx.widget_action(uid, WindowAction::WindowGeomChange(ev.clone()));
                    return;
                }
                true
            }
            Event::WindowDragQuery(dq) => {
                if dq.window_id == self.window.window_id() { 'dq: {
                    // When the annotation overlay, open AI popover, or active top-right
                    // AI star hit target owns the pointer, answer Client immediately so
                    // clicks reach LiveAnnotate instead of initiating a window drag.
                    if self.annotate.as_ref().is_some_and(|annotate| annotate.owns_pointer(dq.abs)) {
                        dq.response.set(WindowDragQueryResponse::Client);
                        break 'dq;
                    }
                    // The picture drags the window. Controls registered with `set_drag_clients`
                    // keep their presses, and fullscreen content receives every press.
                    if self.drag == WindowDrag::Window {
                        let fullscreen = cx.hosted_fullscreen(self.window.window_id()) || self.window.handle.is_fullscreen(cx);
                        dq.response.set(classify_drag_anywhere(fullscreen, &self.drag_client_rects(cx), dq.abs));
                        break 'dq;
                    }
                    // A native query can arrive synchronously after configure but before redraw.
                    // Use live areas for that one query, but only a completed draw may cache them.
                    let cache_ready = self.drag_query_cache.is_some() || self.drag_query_layout_valid;
                    let geometry = match self.drag_query_cache {
                        Some(cached) => cached,
                        None => {
                            let live = self.caption_drag_geometry(cx);
                            if self.drag_query_layout_valid {
                                self.drag_query_cache = Some(live);
                            }
                            live
                        }
                    };
                    let (visible, mut caption_rect, buttons_rect, caption_area) = geometry;
                    // The app draws its own caption (its chassis's top rail):
                    // that rail drags the window, its controls are clicks.
                    let _ = visible;
                    {
                        if let Some((region, clients)) = &self.drag_region {
                            let area = region.area();
                            let rect = if area.is_valid(cx) { area.rect(cx) } else { Rect::default() };
                            if rect.contains(dq.abs) {
                                let client = clients.iter().any(|w| w.visible() && w.area().is_valid(cx) && w.area().rect(cx).contains(dq.abs));
                                let held = cx.fingers.is_mouse_held_outside(&[self.view.area()]);
                                dq.response.set(if client || held { WindowDragQueryResponse::Client } else { WindowDragQueryResponse::Caption });
                                cx.set_cursor(MouseCursor::Default);
                            } else if crate::makepad_platform::makepad_error_log::trace_enabled("dragregion") {
                                log!("drag region {:?} does not hold {:?}", rect, dq.abs);
                            }
                            break 'dq;
                        }
                    }
                    if !cache_ready {
                        caption_rect = configured_window_caption_rect(
                            caption_rect,
                            cx.windows[dq.window_id].window_geom.inner_size,
                        );
                    }
                    let transitional_buttons = if cache_ready {
                        Rect::default()
                    } else {
                        configured_window_buttons_rect(
                            buttons_rect,
                            cx.windows[dq.window_id].window_geom.window_chrome_buttons,
                        )
                    };
                    // Hosted, the caption is a toolbar the host shows under its own title bar,
                    // unless the app draws its own chrome under the WM: then its caption's
                    // empty space moves the window, as a title bar does.
                    // Under the WM the caption is the window's title bar: its empty space
                    // moves the window. Under another host it is a toolbar.
                    // A fullscreen window under the WM keeps an app's caption as a toolbar too.
                    let content_toolbar = (under_wm(cx) && cx.hosted_fullscreen(dq.window_id)) || !under_wm(cx) && (cx.in_makepad_studio()
                        || matches!(cx.os_type(), OsType::LinuxWindow(params) if !params.custom_window_chrome)
                        || (matches!(cx.os_type(), OsType::LinuxWindow(_))
                            && !self.window.handle.uses_wayland_client_side_decorations(cx))
                        || (matches!(cx.os_type(), OsType::Macos)
                            && self.window.handle.is_fullscreen(cx)));
                    // The design overlay's panel is drawn OVER the caption bar, top of the
                    // window down. Answering Caption there hands the press to the OS as a
                    // window drag and the panel never sees it — its filter field could not be
                    // focused at all. The chrome buttons need no clause of their own: a point
                    // over them is already the client's by the classification below.
                    let over_content = content_toolbar
                        || self.annotate.as_ref().is_some_and(|annotate| annotate.is_active())
                        || WidgetHooks::tweaker(cx)
                            .is_some_and(|tweaker| (tweaker.panel_owns_pointer)(dq.abs));
                    // And a control that already holds the mouse keeps it: this query arrives
                    // per mouse-move, so without it a fader dragged up into the caption would
                    // hand the pointer to the window manager mid-drag.
                    //
                    // Asked with what the window itself owns: its root view and the caption
                    // bar it draws. A capture by either is the window's own chrome and says
                    // nothing about a client gesture — while an EMPTY list claimed the window
                    // owned nothing at all, so a press held ANYWHERE in the application
                    // answered "the client's" here and left this caption undraggable for as
                    // long as it was held.
                    //
                    // The chrome BUTTONS are deliberately not ours: a min/max/close button
                    // holding the press is a control holding the press, and the caption stands
                    // down for it exactly as it does for a fader — which is what keeps the
                    // pointer with the button when it is dragged off the button and along the
                    // bar. Content a host hangs in the caption is not ours either, for the
                    // same reason.
                    //
                    // What is left: a capture records no window, so a drag in ANOTHER window
                    // of the same application still reads as held here. That one cannot be
                    // told apart from this side.
                    //
                    // The groups of an app's caption content are the bar too (a toolbar, a
                    // scrolled strip): a scrolling one takes the press to drag its
                    // content, and that must not make the empty bar under it the client's.
                    let mut mine = vec![self.view.area(), caption_area];
                    if visible {
                        mine.extend(self.caption_view_areas());
                    }
                    let mouse_held = cx.fingers.is_mouse_held_outside(&mine);
                    // A press on the caption that is the client's rather than the window
                    // manager's, for the `Caption` arm below.
                    let caption_is_clients = caption_press_is_clients(over_content, mouse_held);
                    // Controls the app hangs in the caption bar (its own keys beside the
                    // title) are the client's: a press on them is a click, not a window
                    // drag. The bar's empty space stays the window manager's.
                    let over_app_control = visible && {
                        let bar = self.view.child(id!(caption_bar));
                        let label = bar.child(id!(caption_label));
                        Self::caption_app_rects(cx, &bar, &label, false).iter().any(|r| r.contains(dq.abs))
                    };
                    match classify_window_drag_query(
                        visible,
                        caption_rect,
                        buttons_rect,
                        transitional_buttons,
                        dq.abs,
                    ) {
                        WindowDragQueryResponse::Client => {
                            dq.response.set(WindowDragQueryResponse::Client);
                            cx.set_cursor(MouseCursor::Default);
                        }
                        // A control that the app put in the caption bar sets its own cursor when hovered.
                        WindowDragQueryResponse::Caption if over_app_control => {
                            dq.response.set(WindowDragQueryResponse::Client);
                        }
                        WindowDragQueryResponse::Caption if caption_is_clients => {
                            dq.response.set(WindowDragQueryResponse::Client);
                            cx.set_cursor(MouseCursor::Default);
                        }
                        WindowDragQueryResponse::Caption => {
                            dq.response.set(WindowDragQueryResponse::Caption);
                            cx.set_cursor(MouseCursor::Default);
                        }
                        WindowDragQueryResponse::NoAnswer | WindowDragQueryResponse::SysMenu => {}
                    }
                } }
                true
            }
            Event::TouchUpdate(ev) => ev.window_id != self.window.window_id(),
            Event::MouseDown(ev) => ev.window_id != self.window.window_id(),
            Event::MouseMove(ev) => ev.window_id != self.window.window_id(),
            Event::MouseUp(ev) => ev.window_id != self.window.window_id(),
            Event::Scroll(ev) => ev.window_id != self.window.window_id(),
            Event::WindowGotFocus(window_id) => {
                if *window_id == self.window.window_id() {
                    self.has_focus = true;
                    self.focus_known = true;
                    cx.unpark_key_focus(*window_id);
                    self.redraw_focus(cx);
                }

                *window_id != self.window.window_id()
            }
            Event::WindowLostFocus(window_id) => {
                if *window_id == self.window.window_id() {
                    self.has_focus = false;
                    self.focus_known = true;
                    cx.park_key_focus(*window_id);
                    self.redraw_focus(cx);
                }

                *window_id != self.window.window_id()
            }
            _ => false,
        };

        if is_for_other_window {
            cx.widget_action(uid, WindowAction::EventForOtherWindow);
            return;
        } else {
            // Tweak mode swallows pointer events over the body before
            // ordinary dispatch (picking must never fire a Button); all the
            // logic lives in the tweaker family (tweaker.rs), which asks for
            // the process's own opt-in; a window without developer tools by
            // choice never offers it the event.
            // The AI overlay does the same for F10 and for the pointer over
            // its open pane (the ai family, ai_slot.rs). Each is a hook the
            // family installs; without it the event goes straight on.
            let window_id = self.window.window_id();
            let annotated = annotate_toggled || self.annotate.as_mut().is_some_and(|annotate| annotate.intercept_event(cx, event, scope));
            // The soft keyboard sits over everything: its touches and clicks are its own, and a
            // touch update that also holds fingers elsewhere goes on without the keyboard's.
            let keyboard = if annotated {
                InterceptResult::NotHandled
            } else {
                let viewport = cx.windows[self.window.handle.window_id()].window_geom.inner_size;
                let (safe_area, hinge) = (self.safe_area(cx), self.fold_hinge(cx));
                self.virtual_keyboard.handle_window_event(cx, event, viewport, safe_area, hinge)
            };
            let keyboard_took = matches!(keyboard, InterceptResult::Consumed);
            let filtered = match &keyboard {
                InterceptResult::Filtered(event) => Some(event),
                _ => None,
            };
            let event = filtered.unwrap_or(event);
            if annotated {
                if let Some(annotate) = &mut self.annotate {
                    if let Some((png, note)) = annotate.take_ready_issue() {
                        self.screen_cap.submit_annotated_issue(cx, png, note);
                    }
                    if annotate.take_redraw_request() || self.screen_cap.take_redraw_request() {
                        self.view.redraw(cx);
                    }
                }
            }
            let dev_tools_off = !self.dev_tools_set.unwrap_or(self.dev_tools != WindowDevTools::Off);
            let tweaked = !annotated
                && !keyboard_took
                && !dev_tools_off
                && WidgetHooks::tweaker(cx).is_some_and(|tweaker| {
                    (tweaker.window_intercept)(cx, event, &mut self.view, window_id)
                });
            let ai_took = !annotated
                && !keyboard_took
                && !tweaked
                && WidgetHooks::ai(cx)
                    .is_some_and(|ai| (ai.window_intercept)(cx, event, &mut self.view, window_id));
            // The traffic lights sit over the caption's content: they take a press first.
            if !annotated && !keyboard_took && self.hosted_mac_controls {
                let mut scope = Scope::empty();
                for button in [self.hosted_close.clone(), self.hosted_min.clone(), self.hosted_max.clone()] {
                    button.handle_event(cx, event, &mut scope);
                }
            }
            if !annotated && !keyboard_took && !tweaked && !ai_took {
                self.view.handle_event(cx, event, scope);
            }
        }
        // the shape the window's widgets chose for this event
        if !self.touch_first && matches!(cx.os_type(), OsType::LinuxDirect) {
            self.sync_direct_cursor_shape(cx);
        }

        if let Event::Actions(actions) = event {
            if self.hosted_mac_controls {
                let clicked = |button: &WidgetRef| actions.find_widget_action(button.widget_uid())
                    .is_some_and(|action| matches!(action.cast(), crate::button::ButtonAction::Clicked(_)));
                if clicked(&self.hosted_min) {
                    self.say_caption_click(cx, "minimize");
                    self.window.handle.minimize(cx);
                }
                if clicked(&self.hosted_max) {
                    self.say_caption_click(cx, "maximize");
                    if self.window.handle.is_fullscreen(cx) || self.window.handle.is_maximized(cx) {
                        self.window.handle.restore(cx);
                    } else {
                        self.window.handle.maximize(cx);
                    }
                }
                if clicked(&self.hosted_close) {
                    self.say_caption_click(cx, "close");
                    self.close_after_recording(cx, true);
                }
            }
            if let Some(voice) = WidgetHooks::voice(cx) {
                (voice.window_actions)(cx, actions, &mut self.view, scope);
            }
            if self.restart_notice.is_some() && self.button(cx, ids!(caption_bar.restart_notice.restart_button)).clicked(actions) {
                // the person's answer to "new version ready": restart now, unsaved work and all
                makepad_platform::restart::restart_anyway();
            }
            if self
                .desktop_button(cx, ids!(windows_buttons.min))
                .clicked(&actions)
            {
                self.say_caption_click(cx, "minimize");
                self.window.handle.minimize(cx);
            }
            if self
                .desktop_button(cx, ids!(windows_buttons.max))
                .clicked(&actions)
            {
                self.say_caption_click(cx, "maximize");
                if self.window.handle.is_fullscreen(cx) || self.window.handle.is_maximized(cx) {
                    self.window.handle.restore(cx);
                } else {
                    self.window.handle.maximize(cx);
                }
            }
            if self
                .desktop_button(cx, ids!(windows_buttons.close))
                .clicked(&actions)
            {
                self.say_caption_click(cx, "close");
                if self.screen_cap.is_managed() {
                    log!("[makepad-remote] user closed window {}; finalizing Studio recording", self.window.window_id().id());
                }
                self.close_after_recording(cx, true);
            }
        }

        //if let Event::ClearAtlasses = event {
        //    CxDraw::reset_icon_atlas(cx);
        //}


    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        // A deferred window has no drawable yet. In particular, web has one
        // canvas for all window passes, so submitting this pass before an
        // explicit create would paint an uncreated secondary window over the
        // primary canvas.
        let window_id = self.window.handle.window_id();
        if !self.create_on_start
            && (!cx.windows.is_valid(window_id) || !cx.windows[window_id].is_created)
        {
            return DrawStep::done();
        }
        if cx.a11y.on {
            cx.a11y.begin_window(window_id);
            cx.a11y.window_draw_list(self.main_draw_list.id());
        }
        let result = (|| {
            if self.draw_state.begin(cx, DrawState::Drawing) {
                if self.begin(cx).is_not_redrawing() {
                    self.draw_state.end();
                    return DrawStep::done();
                }
            }

            if let Some(DrawState::Drawing) = self.draw_state.get() {
                // Set on every entry, resumes included: the reserve is read off
                // the panel's state as it is now, and it is the same answer for
                // every step of one frame.
                let band = crate::widget_hooks::WidgetHooks::tweaker(cx)
                    .map_or(0.0, |tweaker| (tweaker.docked_band_width)());
                dock_body(&mut self.view, band);
                self.view.draw_walk(cx, scope, walk)?;
                self.draw_state.end();
                self.end(cx);
            }

            DrawStep::done()
        })();
        if cx.a11y.on { cx.a11y.end_window(); }
        result
    }
}

#[cfg(test)]
mod chrome_tests {
    use super::*;
    use crate::desktop_style::DesktopStyle as S;

    #[test]
    fn domain_caption_is_available_before_the_first_style_message() {
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, hosted_style(None, true)), ResolvedChrome::Lights);
        assert_eq!(hosted_style(Some(S::Windows), true), Some(S::Windows));
        assert_eq!(hosted_style(Some(S::Omarchy), true), Some(S::Omarchy));
        assert_eq!(hosted_style(None, false), None);
    }

    /// One decision for the window's chrome: the theme's declaration, `Follow` taking
    /// the host's style; an app-drawn chrome is the app's on every host.
    #[test]
    fn the_theme_declares_the_chrome_and_follow_takes_the_hosts() {
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, Some(S::Macos)), ResolvedChrome::Lights);
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, Some(S::Windows)), ResolvedChrome::Buttons);
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, Some(S::Windows2000)), ResolvedChrome::Buttons);
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, Some(S::Omarchy)), ResolvedChrome::Bare);
        assert_eq!(resolve_chrome(WindowChrome::Follow, false, None), ResolvedChrome::Bare);
        // A chromeless window (Stage's program output, Amp's party picture): nothing, ever.
        assert_eq!(resolve_chrome(WindowChrome::None, false, Some(S::Macos)), ResolvedChrome::None);
        assert_eq!(resolve_chrome(WindowChrome::None, true, Some(S::Macos)), ResolvedChrome::None);
        // Stage's house theme: lights under any WM style.
        assert_eq!(resolve_chrome(WindowChrome::Lights, false, Some(S::Windows)), ResolvedChrome::Lights);
        assert_eq!(resolve_chrome(WindowChrome::Buttons, false, Some(S::Macos)), ResolvedChrome::Buttons);
        // Amp's skins: their own chrome, declared or by their drag region.
        assert_eq!(resolve_chrome(WindowChrome::Custom, false, Some(S::Macos)), ResolvedChrome::Custom);
        assert_eq!(resolve_chrome(WindowChrome::Follow, true, Some(S::Macos)), ResolvedChrome::Custom);
        // Under the WM a window that shows no window buttons of its own leaves them to the WM:
        // a chromeless one, or a stock caption in full screen; an app-drawn chrome keeps its own.
        assert!(leaves_buttons_to_wm(ResolvedChrome::None, false), "a chromeless window: the WM's");
        assert!(leaves_buttons_to_wm(ResolvedChrome::Lights, false), "a stock caption gone in full screen");
        assert!(!leaves_buttons_to_wm(ResolvedChrome::Lights, true), "its own lights");
        assert!(!leaves_buttons_to_wm(ResolvedChrome::Buttons, true), "its own buttons");
        assert!(!leaves_buttons_to_wm(ResolvedChrome::Custom, false), "an app-drawn chrome with its own buttons");
    }

    /// Without window chrome of our own (a test cx has none either), an app's caption
    /// controls stay as a toolbar, unless the app turns that toolbar off.
    #[test]
    fn caption_controls_without_chrome_are_a_toolbar_the_app_can_turn_off() {
        for toolbar in [true, false] {
            let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    Root{main := Window{
                        caption_toolbar_without_chrome: #(toolbar)
                        caption_bar +: {caption_label +: {action := Button{text: "Action"}}}
                    }}
                });
                WidgetRef::script_from_value(vm, value)
            });
            cx.redraw_all();
            let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
            root.handle_event(&mut cx, &draw, &mut Scope::empty());
            assert!(matches!(cx.os_type(), OsType::Unknown), "the test host has no chrome of ours");
            assert_eq!(root.widget(&cx, ids!(main.caption_bar)).visible(), toolbar);
        }
    }

    /// Under a WM a stock caption is there to move and close the window; an app-drawn or absent
    /// chrome has none, and a full screen or a tiling host keeps only an app's own controls.
    /// Without a WM a window that asks for its caption only there has none.
    #[test]
    fn a_window_of_a_window_manager_shows_its_stock_caption() {
        use ResolvedChrome::*;
        for (chrome, windowed, content) in [(Lights, true, true), (Buttons, true, true), (Bare, false, true), (Custom, false, false), (None, false, false)] {
            assert_eq!(shows_stock_caption(chrome, false, false), windowed, "{chrome:?}");
            assert_eq!(shows_stock_caption(chrome, false, true), content, "{chrome:?} with controls");
            assert!(!shows_stock_caption(chrome, true, false), "{chrome:?} in full screen");
            assert_eq!(shows_stock_caption(chrome, true, true), content, "{chrome:?} in full screen with controls");
        }
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                Root{main := Window{show_caption_bar: false caption_under_wm: true}}
            });
            WidgetRef::script_from_value(vm, value)
        });
        cx.redraw_all();
        let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
        root.handle_event(&mut cx, &draw, &mut Scope::empty());
        assert!(!root.widget(&cx, ids!(main.caption_bar)).visible());
    }

    /// A window gaining or losing the focus draws again only for a caption with an unfocused
    /// look (its ground's or its title's), and then without its body.
    #[test]
    fn a_focus_change_draws_only_a_caption_that_shows_it() {
        for (ground, title) in [(false, false), (true, false), (false, true)] {
            let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    Root{main := Window{
                        caption_bar +: {
                            draw_bg +: {color_unfocused: #(if ground { Vec4f::all(0.5) } else { Vec4f::all(-1.0) })}
                            caption_label +: {
                                label +: {draw_text +: {color_unfocused: #(if title { Vec4f::all(0.5) } else { Vec4f::all(-1.0) })}}
                                action := Button{text: "Action"}
                            }
                        }
                        body +: {side := View{new_batch: true width: 50 height: 50}}
                    }}
                });
                let root = WidgetRef::script_from_value(vm, value);
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "{errors:?}");
                root
            });
            for window in cx.windows.id_iter().collect::<Vec<_>>() {
                let geom = &mut cx.windows[window].window_geom;
                geom.inner_size = dvec2(400., 200.);
                geom.dpi_factor = 1.;
            }
            for _ in 0..3 {
                cx.redraw_all();
                let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
                root.handle_event(&mut cx, &draw, &mut Scope::empty());
            }
            let main = root.widget(&cx, ids!(main));
            assert!(main.child(id!(caption_bar)).visible());
            let window = main.borrow::<Window>().unwrap().window.window_id();
            let side = root.widget(&cx, ids!(main.body.side)).area().draw_list_id();
            for event in [Event::WindowLostFocus(window), Event::WindowGotFocus(window)] {
                cx.new_draw_event = DrawEvent::default();
                root.handle_event(&mut cx, &event, &mut Scope::empty());
                let asked = std::mem::take(&mut cx.new_draw_event);
                assert_eq!(asked.will_redraw(), ground || title, "{event:?} ground {ground} title {title}");
                assert!(!asked.redraw_all && asked.draw_lists.iter().all(|list| Some(*list) != side), "the body drew");
            }
        }
    }

    /// An app's own caption widget: transparent when it says so, else one control.
    #[derive(Script, ScriptHook, Widget)]
    struct CaptionProbe {
        #[deref]
        view: View,
        #[live]
        control: bool,
    }

    impl Widget for CaptionProbe {
        fn is_interactive(&self) -> bool { self.control }

        fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
            self.view.handle_event(cx, event, scope);
        }

        fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
            self.view.draw_walk(cx, scope, walk)
        }
    }

    /// The empty space and the text of an app's own caption widget drag the window, its
    /// buttons (in a tip, in a clipped strip) are clicks, and a composite control is a
    /// click all over, its padding included.
    #[test]
    fn an_apps_caption_widget_drags_the_window_between_its_controls() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let base = CaptionProbe::register_widget(vm);
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                let Probe = #(base)
                let Key = Button{text: "" width: 30 height: 20 margin: 0}
                Root{main := Window{
                    window.caption_bar_height_override: 40.0
                    caption_bar +: {caption_label +: {
                        flow: Right align: Align{x: 0.0 y: 0.5} spacing: 0 padding: 0
                        label +: {visible: false}
                        caption_icon +: {visible: false width: 0 height: 0 margin: 0}
                        bar := Probe{width: Fill height: 36 flow: Right align: Align{y: 0.5} spacing: 20
                            Tip{text: "One" one := Key{}}
                            heading := View{width: 100 height: Fill align: Align{y: 0.5} title := Label{text: "Inbox"}}
                            Tip{text: "State" state := Label{text: "Online"}}
                            strip := ScrollXView{width: 80 height: Fill flow: Right align: Align{y: 0.5} spacing: 20
                                Tip{text: "Two" two := Key{}}
                                three := Key{width: 200}
                            }
                            after := View{width: 40 height: Fill}
                            menu := Probe{control: true width: 90 height: 24 flow: Right padding: 6
                                inner := Key{height: 10}
                            }
                        }
                    }}
                }}
            });
            let root = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
            root
        });
        for window in cx.windows.id_iter().collect::<Vec<_>>() {
            let geom = &mut cx.windows[window].window_geom;
            geom.inner_size = dvec2(800., 200.);
            geom.dpi_factor = 1.;
        }
        for _ in 0..3 {
            cx.redraw_all();
            let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
            root.handle_event(&mut cx, &draw, &mut Scope::empty());
        }
        let window_id = root.widget(&cx, ids!(main)).borrow::<Window>().unwrap().window.window_id();
        let rect = |cx: &Cx, path: &[LiveId]| {
            let rect = root.widget(cx, path).area().rect(cx);
            assert!(rect.size.x > 0. && rect.size.y > 0., "{path:?} was not drawn");
            rect
        };
        let (bar, one, title, state) = (rect(&cx, ids!(bar)), rect(&cx, ids!(one)), rect(&cx, ids!(title)), rect(&cx, ids!(state)));
        let (strip, two, three) = (rect(&cx, ids!(strip)), rect(&cx, ids!(two)), rect(&cx, ids!(three)));
        let (after, menu, inner) = (rect(&cx, ids!(after)), rect(&cx, ids!(menu)), rect(&cx, ids!(inner)));
        let mid = bar.center().y;
        let right = |r: Rect| r.pos.x + r.size.x;
        assert!(right(three) > right(strip), "the strip does not cut its last button");
        for (what, at, drags) in [
            ("a button in a tip", one.center(), false),
            ("over that button", dvec2(one.center().x, one.pos.y - 4.), true),
            ("between two children", dvec2(right(one) + 10., mid), true),
            ("a title", title.center(), true),
            ("beside the title", dvec2(right(title) + 10., mid), true),
            ("a label in a tip", state.center(), true),
            ("a button in the strip", two.center(), false),
            ("between the strip's buttons", dvec2(right(two) + 10., mid), true),
            ("the visible part of a cut button", dvec2(right(strip) - 5., mid), false),
            ("the cut part of it", after.center(), true),
            ("a control's own button", inner.center(), false),
            ("a control's padding", dvec2(right(menu) - 3., menu.pos.y + 3.), false),
            ("past the last child", dvec2(right(bar) - 10., mid), true),
        ] {
            let response = std::rc::Rc::new(std::cell::Cell::new(WindowDragQueryResponse::NoAnswer));
            let query = Event::WindowDragQuery(WindowDragQueryEvent { window_id, abs: at, response: response.clone() });
            root.handle_event(&mut cx, &query, &mut Scope::empty());
            let caption = matches!(response.get(), WindowDragQueryResponse::Caption);
            let client = matches!(response.get(), WindowDragQueryResponse::Client);
            assert!(if drags { caption } else { client }, "{what} at {at:?}: should drag: {drags}");
        }
        // A press the scrolling strip holds is still the bar's.
        let areas = root.widget(&cx, ids!(main)).borrow::<Window>().unwrap().caption_view_areas();
        for path in [ids!(bar), ids!(strip)] {
            let area = root.widget(&cx, path).area();
            assert!(areas.contains(&area), "{path:?} is not the caption's own");
        }
    }

    /// An ellipsized `Overlay` caption title shows `caption_title_min_letters` letters or
    /// none: zero shows whatever fits, and a minimum past what fits shows no title.
    #[test]
    fn an_ellipsized_caption_title_shows_its_minimum_letters_or_none() {
        for min_letters in [0.0, 1000.0] {
            let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    Root{main := Window{
                        window.title: "A window title far too long for a narrow window to show"
                        caption_title_min_letters: #(min_letters)
                        caption_bar +: {
                            caption_label +: {flow: Overlay}
                            action := Button{text: "A" width: 24 height: 20}
                        }
                    }}
                });
                WidgetRef::script_from_value(vm, value)
            });
            for window in cx.windows.id_iter().collect::<Vec<_>>() {
                let geom = &mut cx.windows[window].window_geom;
                geom.inner_size = dvec2(200., 120.);
                geom.dpi_factor = 1.;
            }
            for _ in 0..3 {
                cx.redraw_all();
                let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
                root.handle_event(&mut cx, &draw, &mut Scope::empty());
            }
            let shown = root.widget(&cx, ids!(main.caption_bar.caption_label.label)).text();
            if min_letters == 0.0 {
                assert!(shown.len() > 3 && shown.ends_with('\u{2026}'), "whatever fits shows: {shown:?}");
            } else {
                assert_eq!(shown, " ", "fewer letters than the minimum fit");
            }
        }
    }
}

#[cfg(test)]
mod dev_tools_tests {
    use super::*;
    use crate::live_annotate::parse_status_json;

    /// Counts the key presses that reach the app.
    #[derive(Script, ScriptHook, Widget)]
    struct KeyProbe {
        #[deref]
        view: View,
        #[rust]
        keys: usize,
    }

    impl Widget for KeyProbe {
        fn handle_event(&mut self, _cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            self.keys += matches!(event, Event::KeyDown(_)) as usize;
        }

        fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
            self.view.draw_walk(cx, scope, walk)
        }
    }

    /// A window with `dev_tools: mode` in an app that is or is not `developing`, after an event.
    fn window(cx: &mut Cx, mode: WindowDevTools, developing: bool) -> WidgetRef {
        let root = cx.with_vm(|vm| {
            let probe = KeyProbe::register_widget(vm);
            let mode = match mode {
                WindowDevTools::Auto => crate::script_eval!(vm, {mod.widgets.WindowDevTools.Auto}),
                WindowDevTools::On => crate::script_eval!(vm, {mod.widgets.WindowDevTools.On}),
                WindowDevTools::Off => crate::script_eval!(vm, {mod.widgets.WindowDevTools.Off}),
            };
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                let Probe = #(probe)
                Root{main := Window{dev_tools: #(mode) body +: {probe := Probe{}}}}
            });
            let root = WidgetRef::script_from_value(vm, value);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:?}");
            root
        });
        let main = root.widget(cx, ids!(main));
        let mut window = main.borrow_mut::<Window>().unwrap();
        assert_eq!(window.dev_tools, mode);
        assert!(window.ai_status_watch.is_none() && window.annotate.is_none(), "a new window has started or built something");
        window.developing = developing;
        drop(window);
        root.handle_event(cx, &Event::Signal, &mut Scope::empty());
        root
    }

    fn f10(shift: bool, control: bool, alt: bool) -> Event {
        let modifiers = KeyModifiers { shift, control, alt, ..Default::default() };
        Event::KeyDown(KeyEvent { key_code: KeyCode::F10, is_repeat: false, modifiers, time: 0.0 })
    }

    fn assert_inert(cx: &mut Cx, root: &WidgetRef) {
        let probe = root.widget(cx, ids!(main.body.probe));
        let before = probe.borrow::<KeyProbe>().unwrap().keys;
        let keys = [f10(true, false, false), f10(false, false, true), f10(false, true, false), f10(true, true, false), f10(false, false, false)];
        for key in &keys {
            root.handle_event(cx, key, &mut Scope::empty());
        }
        assert_eq!(probe.borrow::<KeyProbe>().unwrap().keys, before + keys.len(), "every key reaches the app");
        let main = root.widget(cx, ids!(main));
        let window = main.borrow::<Window>().unwrap();
        assert!(!window.dev_tools_enabled());
        assert!(window.ai_status_watch.is_none(), "no status watcher");
        assert!(window.annotate.is_none(), "no overlay");
        assert!(!window.screen_cap.is_busy(), "no recording or report");
    }

    #[test]
    fn a_shipped_apps_window_has_no_dev_tools() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let root = window(&mut cx, WindowDevTools::Auto, false);
        assert_inert(&mut cx, &root);
    }

    #[test]
    fn dev_tools_build_the_overlay_on_first_use_and_stop_when_turned_off() {
        for (mode, developing) in [(WindowDevTools::Auto, true), (WindowDevTools::On, false)] {
            let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
            let root = window(&mut cx, mode, developing);
            let main = root.widget(&cx, ids!(main));
            let stop = {
                let window = main.borrow::<Window>().unwrap();
                assert!(window.annotate.is_none(), "built before its first use");
                window.ai_status_watch.as_ref().expect("the status watcher runs").stop.clone()
            };

            root.handle_event(&mut cx, &f10(true, false, false), &mut Scope::empty());
            assert!(main.borrow::<Window>().unwrap().annotate.as_ref().is_some_and(|annotate| annotate.is_active()));
            let probe = root.widget(&cx, ids!(main.body.probe));
            assert_eq!(probe.borrow::<KeyProbe>().unwrap().keys, 0, "Shift+F10 is the overlay's");

            main.as_window().set_dev_tools_enabled(&mut cx, false);
            assert!(*stop.0.lock().unwrap(), "the watcher is told to stop");
            assert_inert(&mut cx, &root);

            main.as_window().set_dev_tools_enabled(&mut cx, true);
            assert!(main.borrow::<Window>().unwrap().ai_status_watch.is_some(), "and back on");
        }
    }

    #[test]
    fn off_holds_while_the_app_is_developed() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let root = window(&mut cx, WindowDevTools::Off, true);
        assert_inert(&mut cx, &root);
    }

    #[test]
    fn the_first_ai_status_to_show_builds_the_overlay() {
        let mut cx = crate::test_cx::checkout_test_cx(crate::script_mod);
        let root = window(&mut cx, WindowDevTools::On, false);
        let main = root.widget(&cx, ids!(main));
        let mut window = main.borrow_mut::<Window>().unwrap();
        let status = |at_ms: u64| TaskSnapshot {
            app: parse_status_json(&format!(r#"{{"state":"working","message":"coding","at_ms":{at_ms}}}"#)),
            ..Default::default()
        };
        assert!(status(1).app.is_some());
        window.take_ai_status(&mut cx, status(1));
        assert!(window.annotate.is_none(), "a stale status shows nothing");
        window.take_ai_status(&mut cx, status(unix_now_ms()));
        assert!(window.annotate.as_ref().is_some_and(|annotate| annotate.has_active_ai()));
    }
}
