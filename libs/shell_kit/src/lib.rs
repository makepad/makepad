//! The shell's drawing kit, shared by the WM and tray apps. Each desktop
//! supplies the same `mod.wm_theme.shell` contract, with a section per surface.
//! The Omarchy variant resolves the imported palette and border gradients.
//!
//! Sizes are in pixels. Makepad sizes text in points, so the kit draws it at
//! `px * 0.75` (see [`ui::px_to_pt`]).

use makepad_widgets::desktop_style::DesktopStyle;
use makepad_widgets::*;

pub mod graph;
pub mod theme;
pub mod tray_app;
pub mod ui;
#[cfg(target_os = "linux")]
mod system_slider;

pub use theme::shell_splash_for_style;

fn host_style(cx: &Cx) -> DesktopStyle {
    match cx.os_type() {
        OsType::Windows => DesktopStyle::Windows,
        OsType::Ios(_) => DesktopStyle::Ios,
        OsType::Android(_) => DesktopStyle::Android,
        _ => DesktopStyle::Macos,
    }
}

fn active_style(vm: &mut ScriptVm) -> (DesktopStyle, bool) {
    if let Some(name) = desktop_style::current_name(vm) {
        let family = desktop_style::current_style(vm);
        let dark = desktop_style::find(&name)
            .map_or_else(|| name.ends_with("-dark"), |entry| entry.is_dark_variant());
        return (family, dark);
    }
    (host_style(vm.cx_mut()), makepad_platform::host_dark().unwrap_or(false))
}

/// Set up a tray app's shell before registering its draw types. The WM supplies
/// its own parent palette and can evaluate [`shell_splash_for_style`] directly.
pub fn eval_default_theme(vm: &mut ScriptVm) {
    let (style, dark) = active_style(vm);
    let source = if style == DesktopStyle::Omarchy {
        theme::BUNDLED_TOKYO_NIGHT_SPLASH
    } else {
        "mod.wm_theme = {}"
    };
    eval_theme_source(vm, "wm_theme", source);
    eval_theme_source(vm, "wm_theme_shell", &shell_splash_for_style(style, dark, None));
}

/// Evaluate one theme source text; false when it failed (errors are logged).
fn eval_theme_source(vm: &mut ScriptVm, name: &str, source: &str) -> bool {
    // Leading comment lines shift the runtime parser's span tracking (the
    // script_mod! gotcha applies to eval bodies too): start at the first statement.
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.peek() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") {
            lines.next();
        } else {
            break;
        }
    }
    let mut code = lines.collect::<Vec<_>>().join("\n");
    // Parser quirk: the final statement of an eval body is its result expression, so a
    // trailing `mod.x = {...}` never commits. A benign trailing statement fixes that.
    code.push_str("\ntrue\n");
    let script_mod_id = ScriptMod::new(env!("CARGO_MANIFEST_DIR"), name, "theme.splash", 0, 0, &code, &[]);
    let value = vm.eval(script_mod_id);
    let errors = vm.take_errors();
    for e in &errors {
        log!("shell theme: {}", e);
    }
    !value.is_err() && errors.is_empty()
}

/// Register the kit's draw shaders and widget defaults. The caller has evaluated the theme
/// (`mod.wm_theme.shell`) first: the token defaults read it.
pub fn script_mod(vm: &mut ScriptVm) {
    // Older hosts supply the imported shell even when wearing a desktop
    // sheet. Only replace that block, preserving the host's terminal palette.
    let parent = vm.module(id!(wm_theme));
    if let Some(shell) = vm.value(parent, id!(shell)).as_object() {
        let (style, dark) = active_style(vm);
        if style != DesktopStyle::Omarchy && vm.value(shell, id!(use_mono)).as_f64() == Some(1.0) {
            eval_theme_source(vm, "wm_theme_shell_style", &shell_splash_for_style(style, dark, None));
        } else {
            // A custom shell from before desktop styling can omit these keys.
            for (key, default) in [(id!(control_radius), 0.0), (id!(bevel), 0.0), (id!(use_mono), 1.0), (id!(is_dark), 1.0)] {
                if vm.value(shell, key).is_nil() {
                    vm.set_value(shell, key, default);
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    system_slider::script_mod(vm);
    ui::script_mod(vm);
    graph::script_mod(vm);
}

// ======================================================================
// Tokens — `Commons/Style.qml` + `default/themed/shell.toml.tpl`
// ======================================================================

/// `[bar]` plus `Style.bar.*`.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct BarTokens {
    #[live]
    pub background: Vec4f,
    #[live(1.0)]
    pub background_alpha: f32,
    #[live]
    pub text: Vec4f,
    /// Modules calling attention to themselves — `{{ red }}`.
    #[live]
    pub active: Vec4f,
    #[live(26.0)]
    pub size_horizontal: f64,
    #[live(28.0)]
    pub size_vertical: f64,
    #[live(27.0)]
    pub icon_slot: f64,
    #[live(16.0)]
    pub icon_canvas: f64,
    #[live(13.0)]
    pub icon_font: f64,
    #[live(21.0)]
    pub status_slot: f64,
}

impl Default for BarTokens {
    fn default() -> Self {
        Self {
            background: rgb(0x10, 0x13, 0x15),
            background_alpha: 1.0,
            text: rgb(0xca, 0xcc, 0xcc),
            active: rgb(0xa5, 0x55, 0x55),
            size_horizontal: 26.0,
            size_vertical: 28.0,
            icon_slot: 27.0,
            icon_canvas: 16.0,
            icon_font: 13.0,
            status_slot: 21.0,
        }
    }
}

/// A card surface: `[popups]`, `[tooltip]`. `border` may be a hyprland
/// gradient, so it carries a second stop and an angle (`shell_gradient`).
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct SurfaceTokens {
    #[live]
    pub background: Vec4f,
    #[live(1.0)]
    pub background_alpha: f32,
    #[live]
    pub text: Vec4f,
    #[live]
    pub border: Vec4f,
    #[live]
    pub border_end: Vec4f,
    #[live(0.0)]
    pub border_angle: f32,
    #[live(1.0)]
    pub border_alpha: f32,
    #[live(2.0)]
    pub border_width: f64,
}

impl Default for SurfaceTokens {
    fn default() -> Self {
        Self {
            background: rgb(0x10, 0x13, 0x15),
            background_alpha: 1.0,
            text: rgb(0xca, 0xcc, 0xcc),
            border: rgb(0xca, 0xcc, 0xcc),
            border_end: rgb(0xca, 0xcc, 0xcc),
            border_angle: 0.0,
            border_alpha: 1.0,
            border_width: 2.0,
        }
    }
}

/// `[notifications]` — a card plus the countdown color.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct NotificationTokens {
    #[live]
    pub surface: SurfaceTokens,
    #[live]
    pub countdown: Vec4f,
}

impl Default for NotificationTokens {
    fn default() -> Self {
        Self {
            surface: SurfaceTokens::default(),
            countdown: rgb(0xca, 0xcc, 0xcc),
        }
    }
}

/// `[menu]` / `[launcher]` — the same six-token contract.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct MenuTokens {
    #[live]
    pub surface: SurfaceTokens,
    #[live]
    pub scrim: Vec4f,
    #[live(0.5)]
    pub scrim_alpha: f32,
    #[live]
    pub selected_background: Vec4f,
    #[live(0.08)]
    pub selected_background_alpha: f32,
    #[live]
    pub selected_text: Vec4f,
    #[live]
    pub selected_border: Vec4f,
    #[live(0.25)]
    pub selected_border_alpha: f32,
}

impl Default for MenuTokens {
    fn default() -> Self {
        Self {
            surface: SurfaceTokens::default(),
            scrim: rgb(0x10, 0x13, 0x15),
            scrim_alpha: 0.5,
            selected_background: rgb(0xca, 0xcc, 0xcc),
            selected_background_alpha: 0.08,
            selected_text: rgb(0xca, 0xcc, 0xcc),
            selected_border: rgb(0xca, 0xcc, 0xcc),
            selected_border_alpha: 0.25,
        }
    }
}

/// `[controls]` — the shared interactive-state vocabulary every control
/// in `Ui/` paints itself with.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct ControlTokens {
    #[live]
    pub normal_color: Vec4f,
    #[live(0.04)]
    pub normal_fill_alpha: f32,
    #[live]
    pub normal_border: Vec4f,
    #[live(1.0)]
    pub normal_border_width: f64,
    #[live(0.4)]
    pub normal_border_alpha: f32,

    #[live]
    pub hover_color: Vec4f,
    #[live(0.08)]
    pub hover_fill_alpha: f32,
    #[live]
    pub hover_border: Vec4f,
    #[live(1.0)]
    pub hover_border_width: f64,
    #[live(0.25)]
    pub hover_border_alpha: f32,

    #[live]
    pub focus_color: Vec4f,
    #[live(0.08)]
    pub focus_fill_alpha: f32,
    #[live]
    pub focus_border: Vec4f,
    #[live(1.0)]
    pub focus_border_width: f64,
    #[live(0.25)]
    pub focus_border_alpha: f32,

    #[live]
    pub selected_color: Vec4f,
    #[live(0.18)]
    pub selected_fill_alpha: f32,
    #[live]
    pub selected_border: Vec4f,
    #[live(0.0)]
    pub selected_border_width: f64,
    #[live(1.0)]
    pub selected_border_alpha: f32,

    #[live(0.22)]
    pub pressed_fill_alpha: f32,
    #[live(0.35)]
    pub selection_fill_alpha: f32,
}

impl Default for ControlTokens {
    fn default() -> Self {
        let fg = rgb(0xca, 0xcc, 0xcc);
        Self {
            normal_color: fg,
            normal_fill_alpha: 0.04,
            normal_border: fg,
            normal_border_width: 1.0,
            normal_border_alpha: 0.4,
            hover_color: fg,
            hover_fill_alpha: 0.08,
            hover_border: fg,
            hover_border_width: 1.0,
            hover_border_alpha: 0.25,
            focus_color: fg,
            focus_fill_alpha: 0.08,
            focus_border: fg,
            focus_border_width: 1.0,
            focus_border_alpha: 0.25,
            selected_color: fg,
            selected_fill_alpha: 0.18,
            selected_border: fg,
            selected_border_width: 0.0,
            selected_border_alpha: 1.0,
            pressed_fill_alpha: 0.22,
            selection_fill_alpha: 0.35,
        }
    }
}

/// `[spacing]` — `Style.spacing.*`, in px at scale 1.0.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct SpacingTokens {
    #[live(2.0)]
    pub xxs: f64,
    #[live(3.0)]
    pub xs: f64,
    #[live(4.0)]
    pub sm: f64,
    #[live(6.0)]
    pub md: f64,
    #[live(8.0)]
    pub lg: f64,
    #[live(10.0)]
    pub xl: f64,
    #[live(12.0)]
    pub xxl: f64,
    #[live(14.0)]
    pub xxxl: f64,
    #[live(18.0)]
    pub huge: f64,
    #[live(8.0)]
    pub control_gap: f64,
    #[live(10.0)]
    pub control_padding_x: f64,
    #[live(6.0)]
    pub control_padding_y: f64,
    #[live(7.0)]
    pub input_padding_y: f64,
    #[live(28.0)]
    pub control_height: f64,
    #[live(28.0)]
    pub popup_row_height: f64,
    #[live(240.0)]
    pub dropdown_width: f64,
    #[live(260.0)]
    pub searchable_dropdown_width: f64,
    #[live(120.0)]
    pub number_field_width: f64,
    #[live(220.0)]
    pub searchable_popup_min_height: f64,
    #[live(8.0)]
    pub row_gap: f64,
    #[live(12.0)]
    pub row_padding_x: f64,
    #[live(4.0)]
    pub label_gap: f64,
    #[live(14.0)]
    pub panel_gap: f64,
    #[live(18.0)]
    pub panel_padding: f64,
    #[live(14.0)]
    pub popup_padding: f64,
    /// `Style.gapsOut` — half of hyprland's `general:gaps_out`.
    #[live(5.0)]
    pub gaps_out: f64,
}

impl Default for SpacingTokens {
    fn default() -> Self {
        Self {
            xxs: 2.0,
            xs: 3.0,
            sm: 4.0,
            md: 6.0,
            lg: 8.0,
            xl: 10.0,
            xxl: 12.0,
            xxxl: 14.0,
            huge: 18.0,
            control_gap: 8.0,
            control_padding_x: 10.0,
            control_padding_y: 6.0,
            input_padding_y: 7.0,
            control_height: 28.0,
            popup_row_height: 28.0,
            dropdown_width: 240.0,
            searchable_dropdown_width: 260.0,
            number_field_width: 120.0,
            searchable_popup_min_height: 220.0,
            row_gap: 8.0,
            row_padding_x: 12.0,
            label_gap: 4.0,
            panel_gap: 14.0,
            panel_padding: 18.0,
            popup_padding: 14.0,
            gaps_out: 5.0,
        }
    }
}

/// `[font]` — `Style.font.*`, in px (base 12 with the .tpl multipliers).
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct FontTokens {
    #[live(12.0)]
    pub base_size: f64,
    #[live(10.0)]
    pub caption: f64,
    #[live(11.0)]
    pub body_small: f64,
    #[live(12.0)]
    pub body: f64,
    #[live(13.0)]
    pub subtitle: f64,
    #[live(14.0)]
    pub title: f64,
    #[live(16.0)]
    pub heading: f64,
    #[live(24.0)]
    pub display: f64,
    #[live(28.0)]
    pub display_large: f64,
    #[live(11.0)]
    pub icon_small: f64,
    #[live(14.0)]
    pub icon: f64,
    #[live(18.0)]
    pub icon_large: f64,
}

impl Default for FontTokens {
    fn default() -> Self {
        Self {
            base_size: 12.0,
            caption: 10.0,
            body_small: 11.0,
            body: 12.0,
            subtitle: 13.0,
            title: 14.0,
            heading: 16.0,
            display: 24.0,
            display_large: 28.0,
            icon_small: 11.0,
            icon: 14.0,
            icon_large: 18.0,
        }
    }
}

/// The whole `mod.wm_theme.shell` object.
#[derive(Clone, Copy, Debug, Script, ScriptHook)]
pub struct ShellTokens {
    #[live]
    pub bar: BarTokens,
    #[live]
    pub popups: SurfaceTokens,
    #[live]
    pub tooltip: SurfaceTokens,
    #[live]
    pub notifications: NotificationTokens,
    #[live]
    pub menu: MenuTokens,
    #[live]
    pub launcher: MenuTokens,
    #[live]
    pub controls: ControlTokens,
    #[live]
    pub spacing: SpacingTokens,
    #[live]
    pub font: FontTokens,
    #[live(0.0)]
    pub corner_radius: f32,
    #[live(0.0)]
    pub control_radius: f32,
    #[live(0.0)]
    pub bevel: f32,
    #[live(1.0)]
    pub use_mono: f32,
    #[live(1.0)]
    pub is_dark: f32,
}

impl Default for ShellTokens {
    fn default() -> Self {
        let mut launcher = MenuTokens::default();
        launcher.surface.background_alpha = 0.95;
        Self {
            bar: BarTokens::default(),
            popups: SurfaceTokens::default(),
            tooltip: SurfaceTokens {
                background_alpha: 0.97,
                border_width: 1.0,
                ..SurfaceTokens::default()
            },
            notifications: NotificationTokens::default(),
            menu: MenuTokens::default(),
            launcher,
            controls: ControlTokens::default(),
            spacing: SpacingTokens::default(),
            font: FontTokens::default(),
            corner_radius: 0.0,
            control_radius: 0.0,
            bevel: 0.0,
            use_mono: 1.0,
            is_dark: 1.0,
        }
    }
}

/// Semantic indicators shared by the tray and its hosted panels.
#[derive(Clone, Copy, Debug)]
pub struct StatusColors {
    pub ok: Vec4f,
    pub warn: Vec4f,
    pub err: Vec4f,
    pub req: Vec4f,
}

impl ShellTokens {
    pub fn status_colors(&self) -> StatusColors {
        if self.is_dark > 0.5 {
            StatusColors {
                ok: rgb(0x88, 0xd9, 0x9c), warn: rgb(0xf0, 0xc4, 0x72),
                err: rgb(0xf2, 0x88, 0x88), req: rgb(0x9b, 0xc0, 0xf5),
            }
        } else {
            StatusColors {
                ok: rgb(0x16, 0x79, 0x4b), warn: rgb(0xa8, 0x64, 0x00),
                err: rgb(0xc4, 0x2b, 0x1c), req: rgb(0x00, 0x67, 0xc0),
            }
        }
    }

    /// Small labels need more contrast than a dot on a light panel.
    pub fn status_text(&self) -> StatusColors {
        let colors = self.status_colors();
        if self.is_dark > 0.5 {
            return colors;
        }
        let ink = |color: Vec4f| color * 0.68 + self.popups.text * 0.32;
        StatusColors {
            ok: ink(colors.ok), warn: ink(colors.warn),
            err: ink(colors.err), req: ink(colors.req),
        }
    }
}

// ----------------------------------------------------------------------
// Color helpers (`Commons/Util.qml` alpha + `Color.composed`)
// ----------------------------------------------------------------------

pub fn rgb(r: u8, g: u8, b: u8) -> Vec4f {
    Vec4f {
        x: r as f32 / 255.0,
        y: g as f32 / 255.0,
        z: b as f32 / 255.0,
        w: 1.0,
    }
}

/// `Util.alpha(color, a)` — replace the alpha, keep the color.
pub fn alpha(c: Vec4f, a: f32) -> Vec4f {
    Vec4f {
        w: a.clamp(0.0, 1.0),
        ..c
    }
}

/// Multiply into the existing alpha (fading a whole surface out).
pub fn fade(c: Vec4f, a: f32) -> Vec4f {
    Vec4f { w: c.w * a, ..c }
}

/// `Qt.darker(color, f)` — the panels dim their secondary text with it.
pub fn darker(c: Vec4f, f: f32) -> Vec4f {
    Vec4f {
        x: c.x / f,
        y: c.y / f,
        z: c.z / f,
        w: c.w,
    }
}

impl SurfaceTokens {
    /// The card fill, alpha companion applied.
    pub fn bg(&self) -> Vec4f {
        alpha(self.background, self.background_alpha)
    }
    pub fn border_start(&self) -> Vec4f {
        alpha(self.border, self.border_alpha)
    }
    pub fn border_stop(&self) -> Vec4f {
        alpha(self.border_end, self.border_alpha)
    }
}

impl MenuTokens {
    pub fn scrim_color(&self) -> Vec4f {
        alpha(self.scrim, self.scrim_alpha)
    }
    pub fn selected_bg(&self) -> Vec4f {
        alpha(self.selected_background, self.selected_background_alpha)
    }
    pub fn selected_border_color(&self) -> Vec4f {
        alpha(self.selected_border, self.selected_border_alpha)
    }
}

/// The state a control paints itself in — `Style.controlFill` /
/// `controlBorder` / `controlBorderWidth`'s focus > hover > normal chain,
/// with `selected` and `pressed` on top.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CtrlState {
    #[default]
    Normal,
    /// Mouse hover OR the panel keyboard cursor (`hasCursor`).
    Hover,
    Focus,
    /// The persistent chosen/current state.
    Selected,
    Pressed,
    /// Listed but not actionable: dimmed, no chrome.
    Disabled,
}

impl ControlTokens {
    pub fn fill(&self, state: CtrlState) -> Vec4f {
        match state {
            CtrlState::Normal => alpha(self.normal_color, self.normal_fill_alpha),
            CtrlState::Hover => alpha(self.hover_color, self.hover_fill_alpha),
            CtrlState::Focus => alpha(self.focus_color, self.focus_fill_alpha),
            CtrlState::Selected => alpha(self.selected_color, self.selected_fill_alpha),
            CtrlState::Pressed => alpha(self.hover_color, self.pressed_fill_alpha),
            CtrlState::Disabled => alpha(self.normal_color, self.normal_fill_alpha * 0.5),
        }
    }

    pub fn border(&self, state: CtrlState) -> Vec4f {
        match state {
            CtrlState::Normal => alpha(self.normal_border, self.normal_border_alpha),
            CtrlState::Hover | CtrlState::Pressed => {
                alpha(self.hover_border, self.hover_border_alpha)
            }
            CtrlState::Focus => alpha(self.focus_border, self.focus_border_alpha),
            CtrlState::Selected => alpha(self.selected_border, self.selected_border_alpha),
            CtrlState::Disabled => alpha(self.normal_border, self.normal_border_alpha * 0.5),
        }
    }

    pub fn border_width(&self, state: CtrlState) -> f64 {
        match state {
            CtrlState::Normal | CtrlState::Disabled => self.normal_border_width,
            CtrlState::Hover | CtrlState::Pressed => self.hover_border_width,
            CtrlState::Focus => self.focus_border_width,
            CtrlState::Selected => self.selected_border_width,
        }
    }

    /// `CursorSurface`: transparent unless the cursor is on it or it is
    /// the current row — the panels' row chrome.
    pub fn cursor_fill(&self, has_cursor: bool, current: bool) -> Vec4f {
        if current {
            self.fill(CtrlState::Selected)
        } else if has_cursor {
            self.fill(CtrlState::Hover)
        } else {
            Vec4f {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 0.0,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_theme_evaluates_and_the_kit_registers_on_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let errors = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            eval_default_theme(vm);
            script_mod(vm);
            vm.take_errors().len()
        });
        assert_eq!(errors, 0);
    }

    #[test]
    fn desktop_shell_tokens_and_contrast() {
        use desktop_style::DesktopStyle::*;
        use theme_tokens::{over, reads_on, READABLE};

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            assert!(eval_theme_source(vm, "wm_theme", "mod.wm_theme = {}"));
            for (style, dark, bg, opacity, text, accent, edge, alpha, radius) in [
                (Macos, false, 0xf5f5f7ff, 0.92, 0x1d1d1fff, 0x007affff, 0x000000ff, 0.12, 12.0),
                (Macos, true, 0x1e1e22ff, 0.90, 0xf5f5f7ff, 0x0a84ffff, 0xffffffff, 0.14, 12.0),
                (Windows, false, 0xf3f3f3ff, 0.94, 0x1a1a1aff, 0x0067c0ff, 0x000000ff, 0.10, 8.0),
                (Windows, true, 0x202020ff, 0.94, 0xffffffff, 0x60cdffff, 0xffffffff, 0.10, 8.0),
                (Windows2000, false, 0xd4d0c8ff, 1.0, 0x000000ff, 0x0a246aff, 0x404040ff, 1.0, 0.0),
                (Omarchy, true, 0x1a1b26ff, 1.0, 0xa9b1d6ff, 0x7aa2f7ff, 0x33ccffff, 1.0, 0.0),
            ] {
                let source = shell_splash_for_style(style, dark, None);
                assert!(eval_theme_source(vm, "wm_theme_shell", &source));
                let theme = vm.module(id!(wm_theme));
                let shell = vm.value(theme, id!(shell)).as_object().unwrap();
                let num = |obj, key: LiveId| vm.value(obj, key).as_number().unwrap();
                let color = |obj, key: LiveId| vm.value(obj, key).as_color().unwrap();
                assert_eq!(num(shell, id!(corner_radius)), radius);
                assert_eq!(num(shell, id!(control_radius)), radius / 2.0);
                assert_eq!(num(shell, id!(bevel)), if style == Windows2000 { 1.0 } else { 0.0 });
                assert_eq!(num(shell, id!(use_mono)), if style == Omarchy { 1.0 } else { 0.0 });
                assert_eq!(num(shell, id!(is_dark)), if dark { 1.0 } else { 0.0 });
                let popup = vm.value(shell, id!(popups)).as_object().unwrap();
                assert_eq!(color(popup, id!(background)), bg);
                assert_eq!(color(popup, id!(text)), text);
                assert_eq!(num(popup, id!(background_alpha)), opacity);
                assert_eq!(color(popup, id!(border)), edge);
                assert_eq!(color(popup, id!(border_end)), if style == Omarchy { 0x00ff99ff } else { edge });
                assert_eq!(num(popup, id!(border_alpha)), alpha);
                assert_eq!(num(popup, id!(border_width)), if radius > 0.0 { 1.0 } else { 2.0 });
                let notes = vm.value(shell, id!(notifications)).as_object().unwrap();
                assert_eq!(color(notes, id!(countdown)), accent);
                let menu = vm.value(shell, id!(menu)).as_object().unwrap();
                let selection = color(menu, id!(selected_background));
                let selected = color(menu, id!(selected_text));
                let layer = |color: u32, a: f64| (color & 0xffffff00) | (a * 255.0).round() as u32;
                for wallpaper in [0x000000ff, 0xffffffff] {
                    let ground = over(wallpaper, layer(bg, opacity));
                    assert!(reads_on(ground, text) >= READABLE);
                    let row = over(ground, layer(selection, num(menu, id!(selected_background_alpha))));
                    assert!(reads_on(row, selected) >= READABLE);
                }
            }
        });
    }

    #[test]
    fn defaults_match_the_omarchy_scale() {
        let t = ShellTokens::default();
        // Style.qml spacing scale.
        assert_eq!(t.spacing.control_height, 28.0);
        assert_eq!(t.spacing.popup_row_height, 28.0);
        assert_eq!(t.spacing.panel_padding, 18.0);
        assert_eq!(t.spacing.popup_padding, 14.0);
        assert_eq!(t.spacing.dropdown_width, 240.0);
        // Type scale, base 12.
        assert_eq!(t.font.body, 12.0);
        assert_eq!(t.font.title, 14.0);
        assert_eq!(t.font.display_large, 28.0);
        // Bar.
        assert_eq!(t.bar.size_horizontal, 26.0);
        assert_eq!(t.bar.status_slot, 21.0);
        // Hard corners.
        assert_eq!(t.corner_radius, 0.0);
        // The launcher card is the translucent one.
        assert_eq!(t.launcher.surface.background_alpha, 0.95);
        assert_eq!(t.menu.surface.background_alpha, 1.0);
        assert_eq!(t.tooltip.background_alpha, 0.97);
    }

    #[test]
    fn control_states_use_the_documented_alphas() {
        let c = ControlTokens::default();
        assert_eq!(c.fill(CtrlState::Normal).w, 0.04);
        assert_eq!(c.fill(CtrlState::Hover).w, 0.08);
        assert_eq!(c.fill(CtrlState::Selected).w, 0.18);
        assert_eq!(c.fill(CtrlState::Pressed).w, 0.22);
        assert_eq!(c.border(CtrlState::Normal).w, 0.4);
        assert_eq!(c.border(CtrlState::Hover).w, 0.25);
        assert_eq!(c.border_width(CtrlState::Normal), 1.0);
        // Selected drops its border (selected-border-width = 0).
        assert_eq!(c.border_width(CtrlState::Selected), 0.0);
    }
}
