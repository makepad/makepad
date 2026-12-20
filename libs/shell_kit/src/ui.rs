//! Shared drawing primitives for shell surfaces and tray apps. Geometry
//! and text metrics follow the same desktop tokens as the painted controls.

use makepad_widgets::*;
#[cfg(target_os = "linux")]
use crate::system_slider::DrawSystemSlider;

use crate::{
    alpha, BarTokens, ControlTokens, CtrlState, FontTokens, MenuTokens, NotificationTokens,
    ShellTokens, SpacingTokens, SurfaceTokens,
};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // Two one-pixel strips meet on the diagonal. The frame, soft button,
    // pressed button and sunken field each have their own pair of edges.
    mod.widgets.ShellEdge = {
        classic: fn(p: vec2, size: vec2, kind: float, fill: vec4) -> vec4 {
            let tl = min(p.x, p.y)
            let br = min(size.x - p.x, size.y - p.y)
            let d = min(tl, br)
            if d >= 2.0 { return fill }
            let inner = step(1.0, d)
            var light = mix(#xd4d0c8, #xffffff, inner)
            var shade = mix(#x404040, #x808080, inner)
            if kind > 3.5 {
                light = mix(#x808080, #x404040, inner)
                shade = mix(#xffffff, #xd4d0c8, inner)
            } else if kind > 2.5 {
                light = shade
                shade = mix(#xffffff, #xdfdfdf, inner)
            } else if kind > 1.5 {
                light = mix(#xffffff, #xdfdfdf, inner)
            }
            return mix(light, shade, step(br, tl))
        }
    }

    set_type_default() do #(DrawShellFill::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: #ffffff
        radius: 0.0
        bevel: 0.0
        pixel: fn() {
            let fill = Pal.premul(self.color)
            let p = self.pos * self.rect_size
            if self.bevel > 0.5 {
                return ShellEdge.classic(p, self.rect_size, self.bevel, fill)
            }
            if self.radius <= 0.0 { return fill }
            let h = self.rect_size * 0.5
            let d = Material.sd_box(p, h, h, min(self.radius, min(h.x, h.y)))
            return fill * Finish.cover(d, 1.0 / max(self.draw_pass.dpi_factor, 0.5))
        }
    }

    // A monochrome glyph (an app's tray icon): the texture's alpha tinted with
    // the caller's colour, premultiplied like the fill.
    set_type_default() do #(DrawShellGlyph::script_shader(vm)) {
        ..mod.draw.DrawQuad
        tex: texture_2d(float)
        color: #ffffff
        pixel: fn() {
            let a = self.tex.sample(self.pos).w * self.color.w
            return vec4(self.color.rgb * a, a)
        }
    }

    // Composite the ring over the fill in premultiplied space, including
    // translucent hairlines, gradient stops and partially covered corners.
    set_type_default() do #(DrawShellChrome::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: #00000000
        border_color: #ffffff
        border_color_end: #ffffff
        border_angle: 0.0
        border_width: 1.0
        radius: 0.0
        bevel: 0.0
        pixel: fn() {
            let p = self.pos * self.rect_size
            let fill = Pal.premul(self.color)
            if self.bevel > 0.5 {
                return ShellEdge.classic(p, self.rect_size, self.bevel, fill)
            }
            let h = self.rect_size * 0.5
            let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
            let d = Material.sd_box(p, h, h, min(self.radius, min(h.x, h.y)))
            let inside = Finish.cover(d, px)
            let ring = Finish.band(d, 0.0, self.border_width, px)
            var edge = self.border_color
            if self.border_angle != 0.0 {
                let rad = self.border_angle * 0.017453292
                let dir = vec2(cos(rad), sin(rad))
                let extent = max(dot(abs(dir), h), 0.001)
                let t = clamp(0.5 + dot(p - h, dir) / (2.0 * extent), 0.0, 1.0)
                edge = mix(self.border_color, self.border_color_end, t)
            } else {
                edge = mix(self.border_color, self.border_color_end, self.pos.x)
            }
            return fill * (inside - edge.a * ring) + Pal.premul(edge) * ring
        }
    }

    // ------------------------------------------------------------------
    // The token object. THE contract: everything below reads
    // `mod.wm_theme.shell`, and nothing at runtime reads an omarchy file.
    // Registering it as a type default means every `#[live] tokens:
    // ShellTokens` field in every surface is themed without repeating this.
    //
    // Each section type is registered first: a `#[live]` field of an
    // unregistered struct type has no default object, and merging into it
    // fails with "field ... not found in type-check and has no default".
    // ------------------------------------------------------------------
    set_type_default() do #(BarTokens::script_component(vm)) {}
    set_type_default() do #(SurfaceTokens::script_component(vm)) {}
    set_type_default() do #(NotificationTokens::script_component(vm)) {}
    set_type_default() do #(MenuTokens::script_component(vm)) {}
    set_type_default() do #(ControlTokens::script_component(vm)) {}
    set_type_default() do #(SpacingTokens::script_component(vm)) {}
    set_type_default() do #(FontTokens::script_component(vm)) {}
    set_type_default() do #(ShellIcons::script_component(vm)) {}

    set_type_default() do #(ShellTokens::script_component(vm)) {
        corner_radius: mod.wm_theme.shell.corner_radius
        control_radius: mod.wm_theme.shell.control_radius
        bevel: mod.wm_theme.shell.bevel
        use_mono: mod.wm_theme.shell.use_mono
        is_dark: mod.wm_theme.shell.is_dark
        bar +: {
            background: mod.wm_theme.shell.bar.background
            background_alpha: mod.wm_theme.shell.bar.background_alpha
            text: mod.wm_theme.shell.bar.text
            active: mod.wm_theme.shell.bar.active
            size_horizontal: mod.wm_theme.shell.bar.size_horizontal
            size_vertical: mod.wm_theme.shell.bar.size_vertical
            icon_slot: mod.wm_theme.shell.bar.icon_slot
            icon_canvas: mod.wm_theme.shell.bar.icon_canvas
            icon_font: mod.wm_theme.shell.bar.icon_font
            status_slot: mod.wm_theme.shell.bar.status_slot
        }
        popups +: {
            background: mod.wm_theme.shell.popups.background
            background_alpha: mod.wm_theme.shell.popups.background_alpha
            text: mod.wm_theme.shell.popups.text
            border: mod.wm_theme.shell.popups.border
            border_end: mod.wm_theme.shell.popups.border_end
            border_angle: mod.wm_theme.shell.popups.border_angle
            border_alpha: mod.wm_theme.shell.popups.border_alpha
            border_width: mod.wm_theme.shell.popups.border_width
        }
        tooltip +: {
            background: mod.wm_theme.shell.tooltip.background
            background_alpha: mod.wm_theme.shell.tooltip.background_alpha
            text: mod.wm_theme.shell.tooltip.text
            border: mod.wm_theme.shell.tooltip.border
            border_end: mod.wm_theme.shell.tooltip.border_end
            border_angle: mod.wm_theme.shell.tooltip.border_angle
            border_alpha: mod.wm_theme.shell.tooltip.border_alpha
            border_width: mod.wm_theme.shell.tooltip.border_width
        }
        notifications +: {
            countdown: mod.wm_theme.shell.notifications.countdown
            surface +: {
                background: mod.wm_theme.shell.notifications.background
                background_alpha: mod.wm_theme.shell.notifications.background_alpha
                text: mod.wm_theme.shell.notifications.text
                border: mod.wm_theme.shell.notifications.border
                border_end: mod.wm_theme.shell.notifications.border_end
                border_angle: mod.wm_theme.shell.notifications.border_angle
                border_alpha: mod.wm_theme.shell.notifications.border_alpha
                border_width: mod.wm_theme.shell.notifications.border_width
            }
        }
        menu +: {
            scrim: mod.wm_theme.shell.menu.scrim
            scrim_alpha: mod.wm_theme.shell.menu.scrim_alpha
            selected_background: mod.wm_theme.shell.menu.selected_background
            selected_background_alpha: mod.wm_theme.shell.menu.selected_background_alpha
            selected_text: mod.wm_theme.shell.menu.selected_text
            selected_border: mod.wm_theme.shell.menu.selected_border
            selected_border_alpha: mod.wm_theme.shell.menu.selected_border_alpha
            surface +: {
                background: mod.wm_theme.shell.menu.background
                background_alpha: mod.wm_theme.shell.menu.background_alpha
                text: mod.wm_theme.shell.menu.text
                border: mod.wm_theme.shell.menu.border
                border_end: mod.wm_theme.shell.menu.border_end
                border_angle: mod.wm_theme.shell.menu.border_angle
                border_alpha: mod.wm_theme.shell.menu.border_alpha
                border_width: mod.wm_theme.shell.menu.border_width
            }
        }
        launcher +: {
            scrim: mod.wm_theme.shell.launcher.scrim
            scrim_alpha: mod.wm_theme.shell.launcher.scrim_alpha
            selected_background: mod.wm_theme.shell.launcher.selected_background
            selected_background_alpha: mod.wm_theme.shell.launcher.selected_background_alpha
            selected_text: mod.wm_theme.shell.launcher.selected_text
            selected_border: mod.wm_theme.shell.launcher.selected_border
            selected_border_alpha: mod.wm_theme.shell.launcher.selected_border_alpha
            surface +: {
                background: mod.wm_theme.shell.launcher.background
                background_alpha: mod.wm_theme.shell.launcher.background_alpha
                text: mod.wm_theme.shell.launcher.text
                border: mod.wm_theme.shell.launcher.border
                border_end: mod.wm_theme.shell.launcher.border_end
                border_angle: mod.wm_theme.shell.launcher.border_angle
                border_alpha: mod.wm_theme.shell.launcher.border_alpha
                border_width: mod.wm_theme.shell.launcher.border_width
            }
        }
        controls +: {
            normal_color: mod.wm_theme.shell.controls.normal_color
            normal_fill_alpha: mod.wm_theme.shell.controls.normal_fill_alpha
            normal_border: mod.wm_theme.shell.controls.normal_border
            normal_border_width: mod.wm_theme.shell.controls.normal_border_width
            normal_border_alpha: mod.wm_theme.shell.controls.normal_border_alpha
            hover_color: mod.wm_theme.shell.controls.hover_color
            hover_fill_alpha: mod.wm_theme.shell.controls.hover_fill_alpha
            hover_border: mod.wm_theme.shell.controls.hover_border
            hover_border_width: mod.wm_theme.shell.controls.hover_border_width
            hover_border_alpha: mod.wm_theme.shell.controls.hover_border_alpha
            focus_color: mod.wm_theme.shell.controls.focus_color
            focus_fill_alpha: mod.wm_theme.shell.controls.focus_fill_alpha
            focus_border: mod.wm_theme.shell.controls.focus_border
            focus_border_width: mod.wm_theme.shell.controls.focus_border_width
            focus_border_alpha: mod.wm_theme.shell.controls.focus_border_alpha
            selected_color: mod.wm_theme.shell.controls.selected_color
            selected_fill_alpha: mod.wm_theme.shell.controls.selected_fill_alpha
            selected_border: mod.wm_theme.shell.controls.selected_border
            selected_border_width: mod.wm_theme.shell.controls.selected_border_width
            selected_border_alpha: mod.wm_theme.shell.controls.selected_border_alpha
            pressed_fill_alpha: mod.wm_theme.shell.controls.pressed_fill_alpha
            selection_fill_alpha: mod.wm_theme.shell.controls.selection_fill_alpha
        }
        spacing +: {
            xxs: mod.wm_theme.shell.spacing.xxs
            xs: mod.wm_theme.shell.spacing.xs
            sm: mod.wm_theme.shell.spacing.sm
            md: mod.wm_theme.shell.spacing.md
            lg: mod.wm_theme.shell.spacing.lg
            xl: mod.wm_theme.shell.spacing.xl
            xxl: mod.wm_theme.shell.spacing.xxl
            xxxl: mod.wm_theme.shell.spacing.xxxl
            huge: mod.wm_theme.shell.spacing.huge
            control_gap: mod.wm_theme.shell.spacing.control_gap
            control_padding_x: mod.wm_theme.shell.spacing.control_padding_x
            control_padding_y: mod.wm_theme.shell.spacing.control_padding_y
            input_padding_y: mod.wm_theme.shell.spacing.input_padding_y
            control_height: mod.wm_theme.shell.spacing.control_height
            popup_row_height: mod.wm_theme.shell.spacing.popup_row_height
            dropdown_width: mod.wm_theme.shell.spacing.dropdown_width
            searchable_dropdown_width: mod.wm_theme.shell.spacing.searchable_dropdown_width
            number_field_width: mod.wm_theme.shell.spacing.number_field_width
            searchable_popup_min_height: mod.wm_theme.shell.spacing.searchable_popup_min_height
            row_gap: mod.wm_theme.shell.spacing.row_gap
            row_padding_x: mod.wm_theme.shell.spacing.row_padding_x
            label_gap: mod.wm_theme.shell.spacing.label_gap
            panel_gap: mod.wm_theme.shell.spacing.panel_gap
            panel_padding: mod.wm_theme.shell.spacing.panel_padding
            popup_padding: mod.wm_theme.shell.spacing.popup_padding
            gaps_out: mod.wm_theme.shell.spacing.gaps_out
        }
        font +: {
            base_size: mod.wm_theme.shell.font.base_size
            caption: mod.wm_theme.shell.font.caption
            body_small: mod.wm_theme.shell.font.body_small
            body: mod.wm_theme.shell.font.body
            subtitle: mod.wm_theme.shell.font.subtitle
            title: mod.wm_theme.shell.font.title
            heading: mod.wm_theme.shell.font.heading
            display: mod.wm_theme.shell.font.display
            display_large: mod.wm_theme.shell.font.display_large
            icon_small: mod.wm_theme.shell.font.icon_small
            icon: mod.wm_theme.shell.font.icon
            icon_large: mod.wm_theme.shell.font.icon_large
        }
    }

    // ------------------------------------------------------------------
    // The kit. `Style.font.family` is "monospace", which on an omarchy box
    // is JetBrains Mono — the variable cut is the one makepad ships, so
    // `bold` is the same face at weight 700 (never a different family).
    // ------------------------------------------------------------------
    set_type_default() do #(ShellDraw::script_component(vm)) {
        corner_radius: mod.wm_theme.shell.corner_radius
        control_radius: mod.wm_theme.shell.control_radius
        bevel: mod.wm_theme.shell.bevel
        use_mono: mod.wm_theme.shell.use_mono
        fill +: {}
        chrome +: {}
        ui_text +: {text_style: theme.font_regular{font_size: 9.0 line_spacing: 1.2}}
        ui_text_bold +: {text_style: theme.font_bold{font_size: 9.0 line_spacing: 1.2}}
        text +: {
            text_style: TextStyle{
                font_family: FontFamily{
                    latin := FontMember{
                        res: crate_resource("makepad_widgets:resources/jetbrains_mono_variable.ttf")
                        asc: 0.0 desc: 0.0 weight: 400.0
                    }
                    emoji := FontMember{
                        res: crate_resource("makepad_widgets:resources/NotoColorEmoji.ttf")
                        asc: 0.0 desc: 0.0
                    }
                }
                font_size: 9.0
                line_spacing: 1.2
            }
            color: #ffffff
        }
        text_bold +: {
            text_style: TextStyle{
                font_family: FontFamily{
                    latin := FontMember{
                        res: crate_resource("makepad_widgets:resources/jetbrains_mono_variable.ttf")
                        asc: 0.0 desc: 0.0 weight: 700.0
                    }
                    emoji := FontMember{
                        res: crate_resource("makepad_widgets:resources/NotoColorEmoji.ttf")
                        asc: 0.0 desc: 0.0
                    }
                }
                font_size: 9.0
                line_spacing: 1.2
            }
            color: #ffffff
        }
        icons +: {
            menu +: {svg: crate_resource("self:resources/icons/menu.svg")}
            dot +: {svg: crate_resource("self:resources/icons/dot.svg")}
            volume_0 +: {svg: crate_resource("self:resources/icons/volume-0.svg")}
            volume_1 +: {svg: crate_resource("self:resources/icons/volume-1.svg")}
            volume_2 +: {svg: crate_resource("self:resources/icons/volume-2.svg")}
            volume_3 +: {svg: crate_resource("self:resources/icons/volume-3.svg")}
            mic +: {svg: crate_resource("self:resources/icons/mic.svg")}
            mic_off +: {svg: crate_resource("self:resources/icons/mic-off.svg")}
            brightness +: {svg: crate_resource("self:resources/icons/brightness.svg")}
            bluetooth +: {svg: crate_resource("self:resources/icons/bluetooth.svg")}
            bluetooth_off +: {svg: crate_resource("self:resources/icons/bluetooth-off.svg")}
            wifi +: {svg: crate_resource("self:resources/icons/wifi.svg")}
            wifi_off +: {svg: crate_resource("self:resources/icons/wifi-off.svg")}
            monitor +: {svg: crate_resource("self:resources/icons/monitor.svg")}
            gamepad +: {svg: crate_resource("self:resources/icons/gamepad.svg")}
            mouse +: {svg: crate_resource("self:resources/icons/mouse.svg")}
            battery +: {svg: crate_resource("self:resources/icons/battery.svg")}
            power +: {svg: crate_resource("self:resources/icons/power.svg")}
            calendar +: {svg: crate_resource("self:resources/icons/calendar.svg")}
            keyboard +: {svg: crate_resource("self:resources/icons/keyboard.svg")}
            refresh +: {svg: crate_resource("self:resources/icons/refresh.svg")}
            bell +: {svg: crate_resource("self:resources/icons/bell.svg")}
            bell_off +: {svg: crate_resource("self:resources/icons/bell-off.svg")}
            moon +: {svg: crate_resource("self:resources/icons/moon.svg")}
            record +: {svg: crate_resource("self:resources/icons/record.svg")}
            chevron_left +: {svg: crate_resource("self:resources/icons/chevron-left.svg")}
            chevron_right +: {svg: crate_resource("self:resources/icons/chevron-right.svg")}
            chevron_down +: {svg: crate_resource("self:resources/icons/chevron-down.svg")}
            check +: {svg: crate_resource("self:resources/icons/check.svg")}
            close +: {svg: crate_resource("self:resources/icons/close.svg")}
            search +: {svg: crate_resource("self:resources/icons/search.svg")}
            cpu +: {svg: crate_resource("self:resources/icons/cpu.svg")}
            thermometer +: {svg: crate_resource("self:resources/icons/thermometer.svg")}
            globe +: {svg: crate_resource("self:resources/icons/globe.svg")}
            play +: {svg: crate_resource("self:resources/icons/play.svg")}
            shirt +: {svg: crate_resource("self:resources/icons/shirt.svg")}
            palette +: {svg: crate_resource("self:resources/icons/palette.svg")}
            chip +: {svg: crate_resource("self:resources/icons/chip.svg")}
            pulse +: {svg: crate_resource("self:resources/icons/pulse.svg")}
            photo +: {svg: crate_resource("self:resources/icons/photo.svg")}
            window_min +: {svg: crate_resource("self:resources/icons/window-min.svg")}
            window_max +: {svg: crate_resource("self:resources/icons/window-max.svg")}
            window_restore +: {svg: crate_resource("self:resources/icons/window-restore.svg")}
            prompt +: {svg: crate_resource("self:resources/icons/prompt.svg")}
            speaker +: {svg: crate_resource("self:resources/icons/speaker.svg")}
            headphone +: {svg: crate_resource("self:resources/icons/headphone.svg")}
            lock +: {svg: crate_resource("self:resources/icons/lock.svg")}
            folder +: {svg: crate_resource("self:resources/icons/folder.svg")}
            file +: {svg: crate_resource("self:resources/icons/file.svg")}
            person +: {svg: crate_resource("self:resources/icons/person.svg")}
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawShellFill {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live(0.0)]
    pub radius: f32,
    #[live(0.0)]
    pub bevel: f32,
}

/// An alpha glyph from a texture, tinted (`ShellDraw::glyph`).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawShellGlyph {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
}

/// A glyph texture from one alpha byte per pixel (rows top-down): white with that alpha, what
/// `DrawShellGlyph` tints. None for an empty or short mask.
pub fn glyph_texture(cx: &mut Cx, width: u32, height: u32, alpha: &[u8]) -> Option<Texture> {
    let pixels = width as usize * height as usize;
    if pixels == 0 || alpha.len() < pixels {
        return None;
    }
    let data = alpha[..pixels].iter().map(|a| ((*a as u32) << 24) | 0x00ff_ffff).collect();
    Some(Texture::new_with_format(
        cx,
        TextureFormat::VecBGRAu8_32 { width: width as usize, height: height as usize, data: Some(data), updated: TextureUpdated::Full },
    ))
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawShellChrome {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub border_color: Vec4f,
    #[live]
    pub border_color_end: Vec4f,
    #[live(0.0)]
    pub border_angle: f32,
    #[live(1.0)]
    pub border_width: f32,
    #[live(0.0)]
    pub radius: f32,
    #[live(0.0)]
    pub bevel: f32,
}

/// Our own SVGs on `DrawVector` — omarchy draws Nerd-Font glyphs, we draw
/// vectors (never an SDF icon shader).
#[derive(Script, ScriptHook)]
pub struct ShellIcons {
    #[live]
    pub menu: DrawSvg,
    #[live]
    pub dot: DrawSvg,
    #[live]
    pub volume_0: DrawSvg,
    #[live]
    pub volume_1: DrawSvg,
    #[live]
    pub volume_2: DrawSvg,
    #[live]
    pub volume_3: DrawSvg,
    #[live]
    pub mic: DrawSvg,
    #[live]
    pub mic_off: DrawSvg,
    #[live]
    pub brightness: DrawSvg,
    #[live]
    pub bluetooth: DrawSvg,
    #[live]
    pub bluetooth_off: DrawSvg,
    #[live]
    pub wifi: DrawSvg,
    #[live]
    pub wifi_off: DrawSvg,
    #[live]
    pub monitor: DrawSvg,
    #[live]
    pub battery: DrawSvg,
    #[live]
    pub gamepad: DrawSvg,
    #[live]
    pub mouse: DrawSvg,
    #[live]
    pub power: DrawSvg,
    #[live]
    pub calendar: DrawSvg,
    #[live]
    pub keyboard: DrawSvg,
    #[live]
    pub refresh: DrawSvg,
    #[live]
    pub bell: DrawSvg,
    #[live]
    pub bell_off: DrawSvg,
    #[live]
    pub moon: DrawSvg,
    #[live]
    pub record: DrawSvg,
    #[live]
    pub chevron_left: DrawSvg,
    #[live]
    pub chevron_right: DrawSvg,
    #[live]
    pub chevron_down: DrawSvg,
    #[live]
    pub check: DrawSvg,
    #[live]
    pub close: DrawSvg,
    #[live]
    pub search: DrawSvg,
    #[live]
    pub cpu: DrawSvg,
    #[live]
    pub thermometer: DrawSvg,
    #[live]
    pub globe: DrawSvg,
    #[live]
    pub play: DrawSvg,
    #[live]
    pub shirt: DrawSvg,
    #[live]
    pub palette: DrawSvg,
    #[live]
    pub chip: DrawSvg,
    #[live]
    pub pulse: DrawSvg,
    #[live]
    pub photo: DrawSvg,
    #[live]
    pub window_min: DrawSvg,
    #[live]
    pub window_max: DrawSvg,
    #[live]
    pub window_restore: DrawSvg,
    #[live]
    pub prompt: DrawSvg,
    #[live]
    pub speaker: DrawSvg,
    #[live]
    pub headphone: DrawSvg,
    #[live]
    pub lock: DrawSvg,
    #[live]
    pub folder: DrawSvg,
    #[live]
    pub file: DrawSvg,
    #[live]
    pub person: DrawSvg,
}

/// Which glyph a module wants. Named for what it MEANS, so the bar can
/// pick a battery level or a volume step without knowing about files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ico {
    Menu,
    Dot,
    Volume0,
    Volume1,
    Volume2,
    Volume3,
    Mic,
    MicOff,
    /// A sun (the weather launcher entry).
    Sun,
    Bluetooth,
    BluetoothOff,
    Wifi,
    WifiOff,
    Monitor,
    Battery,
    Gamepad,
    Mouse,
    Power,
    Calendar,
    Keyboard,
    Refresh,
    Bell,
    BellOff,
    Moon,
    Record,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    Check,
    Close,
    Search,
    Cpu,
    /// The temperature tray: an outlined tube over a filled bulb (the bar draws the column).
    Thermometer,
    Speaker,
    Headphone,
    Lock,
    Globe,
    Play,
    Shirt,
    /// The theme button.
    Palette,
    /// The AI hub button.
    Chip,
    Pulse,
    Photo,
    WindowMin,
    WindowMax,
    WindowRestore,
    /// A command prompt: chevron and block cursor (terminals, coding agents).
    Prompt,
    /// The file picker's folders and files.
    Folder,
    File,
    /// A person (someone is at the machine).
    Person,
}

impl ShellIcons {
    fn get(&mut self, ico: Ico) -> &mut DrawSvg {
        match ico {
            Ico::Menu => &mut self.menu,
            Ico::Dot => &mut self.dot,
            Ico::Volume0 => &mut self.volume_0,
            Ico::Volume1 => &mut self.volume_1,
            Ico::Volume2 => &mut self.volume_2,
            Ico::Volume3 => &mut self.volume_3,
            Ico::Mic => &mut self.mic,
            Ico::MicOff => &mut self.mic_off,
            Ico::Sun => &mut self.brightness,
            Ico::Bluetooth => &mut self.bluetooth,
            Ico::BluetoothOff => &mut self.bluetooth_off,
            Ico::Wifi => &mut self.wifi,
            Ico::WifiOff => &mut self.wifi_off,
            Ico::Monitor => &mut self.monitor,
            Ico::Gamepad => &mut self.gamepad,
            Ico::Mouse => &mut self.mouse,
            Ico::Battery => &mut self.battery,
            Ico::Power => &mut self.power,
            Ico::Calendar => &mut self.calendar,
            Ico::Keyboard => &mut self.keyboard,
            Ico::Refresh => &mut self.refresh,
            Ico::Bell => &mut self.bell,
            Ico::BellOff => &mut self.bell_off,
            Ico::Moon => &mut self.moon,
            Ico::Record => &mut self.record,
            Ico::ChevronLeft => &mut self.chevron_left,
            Ico::ChevronRight => &mut self.chevron_right,
            Ico::ChevronDown => &mut self.chevron_down,
            Ico::Check => &mut self.check,
            Ico::Close => &mut self.close,
            Ico::Search => &mut self.search,
            Ico::Cpu => &mut self.cpu,
            Ico::Thermometer => &mut self.thermometer,
            Ico::Globe => &mut self.globe,
            Ico::Play => &mut self.play,
            Ico::Shirt => &mut self.shirt,
            Ico::Palette => &mut self.palette,
            Ico::Chip => &mut self.chip,
            Ico::Pulse => &mut self.pulse,
            Ico::Photo => &mut self.photo,
            Ico::WindowMin => &mut self.window_min,
            Ico::WindowMax => &mut self.window_max,
            Ico::WindowRestore => &mut self.window_restore,
            Ico::Prompt => &mut self.prompt,
            Ico::Speaker => &mut self.speaker,
            Ico::Headphone => &mut self.headphone,
            Ico::Lock => &mut self.lock,
            Ico::Folder => &mut self.folder,
            Ico::File => &mut self.file,
            Ico::Person => &mut self.person,
        }
    }
}

/// Horizontal placement of a label inside its box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HAlign {
    Left,
    Center,
    Right,
}

/// The kit — see the module note. One of these per surface widget.
#[derive(Script, ScriptHook)]
pub struct ShellDraw {
    #[cfg(target_os = "linux")]
    #[live]
    system_slider: DrawSystemSlider,
    #[live]
    pub fill: DrawShellFill,
    #[live]
    pub glyph: DrawShellGlyph,
    #[live]
    pub chrome: DrawShellChrome,
    #[live]
    pub text: DrawText,
    #[live]
    pub text_bold: DrawText,
    #[live]
    pub ui_text: DrawText,
    #[live]
    pub ui_text_bold: DrawText,
    #[live]
    corner_radius: f32,
    #[live]
    control_radius: f32,
    #[live]
    bevel: f32,
    #[live]
    use_mono: f32,
    /// Boxed: the ~110 KB of icon shaders would otherwise sit in every
    /// ShellDraw by value, and the desk builds several nested ones in
    /// stack frames at startup (overflowing Windows' 1 MB main stack).
    #[live]
    pub icons: Box<ShellIcons>,
}

/// Makepad sizes text in POINTS; the QML scale is in pixels.
pub fn px_to_pt(px: f64) -> f32 {
    (px * 0.75) as f32
}

pub fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        pos: dvec2(x, y),
        size: dvec2(w.max(0.0), h.max(0.0)),
    }
}

/// Shrink a rect on every side (QML `anchors.margins`).
pub fn inset(r: Rect, by: f64) -> Rect {
    rect(
        r.pos.x + by,
        r.pos.y + by,
        (r.size.x - by * 2.0).max(0.0),
        (r.size.y - by * 2.0).max(0.0),
    )
}

pub fn contains(r: Rect, p: Vec2d) -> bool {
    p.x >= r.pos.x && p.x < r.pos.x + r.size.x && p.y >= r.pos.y && p.y < r.pos.y + r.size.y
}

/// Cut `h` off the top of `r`, returning (the strip, the rest).
pub fn cut_top(r: Rect, h: f64) -> (Rect, Rect) {
    let h = h.min(r.size.y);
    (
        rect(r.pos.x, r.pos.y, r.size.x, h),
        rect(r.pos.x, r.pos.y + h, r.size.x, r.size.y - h),
    )
}

/// The edge treatments understood by `ShellEdge.classic`.
#[repr(u8)]
enum Edge {
    Flat,
    Frame,
    Button,
    Pressed,
    Field,
}

/// A slightly raised dark well or recessed light well, keeping the surface alpha.
pub fn surface_tint(bg: Vec4f, is_dark: bool) -> Vec4f {
    let tint = if is_dark { 1.0 } else { 0.0 };
    bg * 0.94 + vec4(tint, tint, tint, bg.w) * 0.06
}

impl ShellDraw {
    // ------------------------------------------------------------- text

    fn face(&mut self, bold: bool) -> &mut DrawText {
        match (self.use_mono > 0.5, bold) {
            (false, false) => &mut self.ui_text,
            (false, true) => &mut self.ui_text_bold,
            (true, false) => &mut self.text,
            (true, true) => &mut self.text_bold,
        }
    }

    // Keep measuring, eliding and painting a numeric run on the same face.
    fn with_mono<T>(&mut self, draw: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.use_mono, 1.0);
        let result = draw(self);
        self.use_mono = saved;
        result
    }

    pub fn mono_measure(&mut self, cx: &mut Cx2d, bold: bool, px: f64, s: &str) -> f64 {
        self.with_mono(|d| d.measure(cx, bold, px, s))
    }

    pub fn mono_label(&mut self, cx: &mut Cx2d, r: Rect, bold: bool, px: f64, color: Vec4f, align: HAlign, s: &str) {
        self.with_mono(|d| d.label(cx, r, bold, px, color, align, s));
    }

    pub fn mono_label_elided(&mut self, cx: &mut Cx2d, r: Rect, bold: bool, px: f64, color: Vec4f, align: HAlign, s: &str) {
        self.with_mono(|d| d.label_elided(cx, r, bold, px, color, align, s));
    }

    /// Width of one line at a px size — QML's `Text.implicitWidth`.
    pub fn measure(&mut self, cx: &mut Cx2d, bold: bool, px: f64, s: &str) -> f64 {
        if s.is_empty() {
            return 0.0;
        }
        let face = self.face(bold);
        face.text_style.font_size = px_to_pt(px);
        face.prepare_single_line_run(cx, s)
            .map(|r| r.width_in_lpxs as f64)
            .unwrap_or(0.0)
    }

    /// `elide: Text.ElideRight`.
    pub fn elide(&mut self, cx: &mut Cx2d, bold: bool, px: f64, s: &str, max_w: f64) -> String {
        if max_w <= 0.0 {
            return String::new();
        }
        if self.measure(cx, bold, px, s) <= max_w {
            return s.to_string();
        }
        let chars: Vec<char> = s.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let candidate: String = chars[..mid].iter().collect::<String>() + "\u{2026}";
            if self.measure(cx, bold, px, &candidate) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
            if lo == hi {
                break;
            }
        }
        chars[..lo].iter().collect::<String>() + "\u{2026}"
    }

    /// `wrapMode: WordWrap` with `elide: ElideRight` on the last line and a
    /// `maximumLineCount` cap — the notification card's summary (2) and
    /// body (3).
    pub fn wrap(
        &mut self,
        cx: &mut Cx2d,
        bold: bool,
        px: f64,
        text: &str,
        max_w: f64,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for para in text.split('\n') {
            let mut line = String::new();
            for word in para.split_whitespace() {
                let candidate = if line.is_empty() {
                    word.to_string()
                } else {
                    format!("{} {}", line, word)
                };
                if self.measure(cx, bold, px, &candidate) <= max_w || line.is_empty() {
                    line = candidate;
                } else {
                    lines.push(std::mem::take(&mut line));
                    line = word.to_string();
                    if lines.len() == max_lines {
                        break;
                    }
                }
            }
            if !line.is_empty() && lines.len() < max_lines {
                lines.push(line);
            }
            if lines.len() >= max_lines {
                break;
            }
        }
        // Anything that did not fit is elided onto the last line.
        let overflowed = {
            let joined = lines.join(" ");
            joined.split_whitespace().count() < text.split_whitespace().count()
        };
        if overflowed {
            if let Some(last) = lines.last_mut() {
                let s = format!("{}\u{2026}", last);
                *last = s;
            }
        }
        if lines.is_empty() && !text.is_empty() {
            lines.push(self.elide(cx, bold, px, text, max_w));
        }
        lines
    }

    /// One line, placed at an absolute top-left.
    pub fn text_at(
        &mut self,
        cx: &mut Cx2d,
        pos: Vec2d,
        bold: bool,
        px: f64,
        color: Vec4f,
        s: &str,
    ) {
        if s.is_empty() {
            return;
        }
        let face = self.face(bold);
        face.text_style.font_size = px_to_pt(px);
        face.color = color;
        face.draw_abs(cx, pos, s);
    }

    /// One line inside a box: horizontally per `align`, vertically centered
    /// on the ink — what every QML label in the kit does.
    pub fn label(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        bold: bool,
        px: f64,
        color: Vec4f,
        align: HAlign,
        s: &str,
    ) {
        if s.is_empty() {
            return;
        }
        let face = self.face(bold);
        face.text_style.font_size = px_to_pt(px);
        let run = face.layout(cx, 0.0, 0.0, None, false, Align::default(), s);
        let w = run.size_in_lpxs.width as f64;
        let x = match align {
            HAlign::Left => r.pos.x,
            HAlign::Center => r.pos.x + (r.size.x - w) * 0.5,
            HAlign::Right => r.pos.x + r.size.x - w,
        };
        let y = r.pos.y + (r.size.y - run.size_in_lpxs.height as f64) * 0.5 + run.ink_center_offset_in_lpxs() as f64;
        let dpi = cx.current_dpi_factor();
        self.text_at(cx, dvec2((x*dpi).round()/dpi, (y*dpi).round()/dpi), bold, px, color, s);
    }

    /// As `label`, elided to the box first.
    pub fn label_elided(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        bold: bool,
        px: f64,
        color: Vec4f,
        align: HAlign,
        s: &str,
    ) {
        let s = self.elide(cx, bold, px, s, r.size.x);
        self.label(cx, r, bold, px, color, align, &s);
    }

    // ---------------------------------------------------------- surfaces

    /// Rules, scrims and individual graph samples always have square ends.
    pub fn solid(&mut self, cx: &mut Cx2d, r: Rect, color: Vec4f) {
        self.rounded(cx, r, color, 0.0);
    }

    pub fn rounded(&mut self, cx: &mut Cx2d, r: Rect, color: Vec4f, radius: f32) {
        self.fill_box(cx, r, color, radius, Edge::Flat);
    }

    fn fill_box(&mut self, cx: &mut Cx2d, r: Rect, color: Vec4f, radius: f32, edge: Edge) {
        if color.w <= 0.0 || r.size.x <= 0.0 || r.size.y <= 0.0 {
            return;
        }
        self.fill.color = color;
        self.fill.radius = radius;
        self.fill.bevel = edge as u8 as f32;
        self.fill.draw_abs(cx, r);
    }

    pub fn bordered(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        fill: Vec4f,
        border: Vec4f,
        border_end: Vec4f,
        angle: f32,
        width: f64,
    ) {
        self.chrome.border_color = border;
        self.chrome.border_color_end = border_end;
        self.chrome.border_angle = angle;
        self.chrome.border_width = width.max(0.0) as f32;
        self.draw_chrome(cx, r, fill, self.control_radius, Edge::Flat);
    }

    fn draw_chrome(&mut self, cx: &mut Cx2d, r: Rect, fill: Vec4f, radius: f32, edge: Edge) {
        if r.size.x <= 0.0 || r.size.y <= 0.0 {
            return;
        }
        self.chrome.color = fill;
        self.chrome.radius = radius;
        self.chrome.bevel = edge as u8 as f32;
        self.chrome.draw_abs(cx, r);
    }

    /// A themed card: popups, menus and notifications share the outer shape.
    pub fn card(&mut self, cx: &mut Cx2d, r: Rect, s: &SurfaceTokens) {
        self.chrome.border_color = s.border_start();
        self.chrome.border_color_end = s.border_stop();
        self.chrome.border_angle = s.border_angle;
        self.chrome.border_width = s.border_width as f32;
        let edge = if self.bevel > 0.5 { Edge::Frame } else { Edge::Flat };
        self.draw_chrome(cx, r, s.bg(), self.corner_radius, edge);
    }

    pub fn control(&mut self, cx: &mut Cx2d, r: Rect, c: &ControlTokens, state: CtrlState) {
        if self.bevel > 0.5 {
            let edge = match state {
                CtrlState::Pressed | CtrlState::Selected => Edge::Pressed,
                _ => Edge::Button,
            };
            self.fill_box(cx, r, super::rgb(0xd4, 0xd0, 0xc8), 0.0, edge);
        } else {
            let border = c.border(state);
            self.bordered(cx, r, c.fill(state), border, border, 0.0, c.border_width(state));
        }
    }

    /// A recessed client area, used for both text and lists.
    pub fn field(&mut self, cx: &mut Cx2d, r: Rect, c: &ControlTokens, state: CtrlState) {
        if self.bevel > 0.5 {
            self.fill_box(cx, r, super::rgb(255, 255, 255), 0.0, Edge::Field);
        } else {
            self.control(cx, r, c, state);
        }
    }

    /// `CursorSurface`: nothing at rest, the hover fill under the cursor,
    /// the selected fill for the current row.
    pub fn cursor_surface(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        c: &ControlTokens,
        has_cursor: bool,
        current: bool,
    ) {
        let fill = c.cursor_fill(has_cursor, current);
        if fill.w > 0.0 {
            self.rounded(cx, r, fill, self.control_radius);
        }
    }

    /// `PanelSeparator` — a 1px rule at `foreground` × strength (0.12).
    pub fn separator(&mut self, cx: &mut Cx2d, r: Rect, foreground: Vec4f, strength: f32) {
        self.solid(
            cx,
            rect(r.pos.x, r.pos.y, r.size.x, 1.0),
            alpha(foreground, strength),
        );
    }

    // ------------------------------------------------------------- icons

    /// One SVG, fitted into `r` and tinted.
    pub fn icon(&mut self, cx: &mut Cx2d, ico: Ico, r: Rect, color: Vec4f) {
        if r.size.x <= 0.0 || r.size.y <= 0.0 || color.w <= 0.0 {
            return;
        }
        let svg = self.icons.get(ico);
        svg.color = color;
        svg.draw_abs(cx, r);
    }

    /// A texture glyph (`glyph_texture`), fitted into `r` and tinted.
    pub fn glyph(&mut self, cx: &mut Cx2d, texture: &Texture, r: Rect, color: Vec4f) {
        if r.size.x <= 0.0 || r.size.y <= 0.0 || color.w <= 0.0 {
            return;
        }
        self.glyph.color = color;
        self.glyph.draw_vars.set_texture(0, texture);
        self.glyph.draw_abs(cx, r);
    }

    /// An icon centered in a slot at `size` px square (the bar's
    /// `iconCanvas` inside its `iconSlot`).
    pub fn icon_centered(&mut self, cx: &mut Cx2d, ico: Ico, slot: Rect, size: f64, color: Vec4f) {
        let r = rect(
            (slot.pos.x + (slot.size.x - size) * 0.5).floor(),
            (slot.pos.y + (slot.size.y - size) * 0.5).floor(),
            size,
            size,
        );
        self.icon(cx, ico, r, color);
    }

    // --------------------------------------------------------- controls

    /// `Ui/Button.qml`: `[icon] [label]` centered, `controlPaddingX/Y`
    /// padding, `controlGap` between them. Returns the rect it drew into.
    #[allow(clippy::too_many_arguments)]
    pub fn button(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        tok: &ShellTokens,
        state: CtrlState,
        icon: Option<Ico>,
        text: &str,
        px: f64,
        foreground: Vec4f,
        bordered: bool,
    ) {
        let c = &tok.controls;
        if bordered || !matches!(state, CtrlState::Normal) {
            self.control(cx, r, c, state);
        }
        let mut r = r;
        if tok.bevel > 0.5 && matches!(state, CtrlState::Pressed | CtrlState::Selected) {
            r.pos += dvec2(1.0, 1.0);
        }
        let fg = if state == CtrlState::Disabled {
            super::fade(foreground, 0.5)
        } else {
            foreground
        };
        let gap = tok.spacing.control_gap;
        let icon_w = if icon.is_some() { tok.font.icon } else { 0.0 };
        let text_w = self.measure(cx, state == CtrlState::Selected, px, text);
        let total = icon_w + if icon.is_some() && !text.is_empty() { gap } else { 0.0 } + text_w;
        let mut x = r.pos.x + (r.size.x - total) * 0.5;
        if let Some(ico) = icon {
            self.icon_centered(
                cx,
                ico,
                rect(x, r.pos.y, icon_w, r.size.y),
                icon_w,
                fg,
            );
            x += icon_w + if text.is_empty() { 0.0 } else { gap };
        }
        if !text.is_empty() {
            self.label(
                cx,
                rect(x, r.pos.y, text_w, r.size.y),
                state == CtrlState::Selected,
                px,
                fg,
                HAlign::Left,
                text,
            );
        }
    }

    /// The implicit width of a `Button` — label + `controlPaddingX * 2`.
    pub fn button_width(
        &mut self,
        cx: &mut Cx2d,
        tok: &ShellTokens,
        icon: bool,
        text: &str,
        px: f64,
    ) -> f64 {
        let text_w = self.measure(cx, false, px, text);
        let icon_w = if icon { tok.font.icon } else { 0.0 };
        let gap = if icon && !text.is_empty() {
            tok.spacing.control_gap
        } else {
            0.0
        };
        text_w + icon_w + gap + tok.spacing.control_padding_x * 2.0
    }

    /// `Ui/ToggleSwitch.qml`: a track `max(22, round(controlHeight*0.55))`
    /// high, `1.9x` as wide, with a `0.72x` knob inset by the remainder.
    pub fn toggle_switch(
        &mut self,
        cx: &mut Cx2d,
        at: Vec2d,
        tok: &ShellTokens,
        checked: bool,
        foreground: Vec4f,
    ) -> Rect {
        let c = &tok.controls;
        let track_h = (tok.spacing.control_height * 0.55).round().max(22.0);
        let track_w = (track_h * 1.9).round();
        let knob = (track_h * 0.72).round().max(6.0);
        let inset_px = ((track_h - knob) / 2.0).round().max(1.0);
        let track = rect(at.x, at.y, track_w, track_h);
        let round = tok.control_radius > 0.0;
        let state = if checked { CtrlState::Selected } else { CtrlState::Normal };
        if round {
            let fill = if checked { c.selected_color } else { alpha(foreground, 0.36) };
            self.rounded(cx, track, fill, track_h as f32 * 0.5);
        } else {
            self.control(cx, track, c, state);
        }
        let knob_x = if checked {
            track.pos.x + track.size.x - knob - inset_px
        } else {
            track.pos.x + inset_px
        };
        let knob_color = if round {
            if checked && tok.is_dark > 0.5 { tok.popups.background } else { super::rgb(255, 255, 255) }
        } else if checked {
            c.selected_color
        } else {
            super::darker(foreground, 1.25)
        };
        let radius = if round { knob as f32 * 0.5 } else { 0.0 };
        self.rounded(cx, rect(knob_x, track.pos.y + inset_px, knob, knob), knob_color, radius);
        track
    }

    /// `Ui/PanelSlider.qml`: a `max(4, round(controlHeight*0.11))` track
    /// with a `max(14, round(controlHeight*0.38))` knob ringed in the panel
    /// background — the one place the kit uses a flat ring instead of a
    /// state token.
    #[allow(clippy::too_many_arguments)]
    pub fn panel_slider(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        tok: &ShellTokens,
        progress: f64,
        foreground: Vec4f,
        background: Vec4f,
        hot: bool,
    ) {
        let c = &tok.controls;
        let track_h = (tok.spacing.control_height * 0.11).round().max(4.0);
        let knob = (tok.spacing.control_height * 0.38).round().max(14.0);
        let track = rect(
            r.pos.x,
            r.pos.y + (r.size.y - track_h) * 0.5,
            r.size.x,
            track_h,
        );
        let round = tok.control_radius > 0.0;
        let radius = if round { track_h as f32 * 0.5 } else { 0.0 };
        let active = if round { c.selected_color } else { foreground };
        self.rounded(cx, track, alpha(foreground, c.selected_fill_alpha), radius);
        let p = progress.clamp(0.0, 1.0);
        self.rounded(cx, rect(track.pos.x, track.pos.y, track.size.x * p, track.size.y), active, radius);
        let scale = if hot { 1.15 } else { 1.0 };
        let ks = (knob * scale).round().min(track.size.x);
        let kx = track.pos.x + (track.size.x * p - ks * 0.5).clamp(0.0, track.size.x - ks);
        let ky = r.pos.y + (r.size.y - ks) * 0.5;
        let knob = rect(kx, ky, ks, ks);
        if tok.bevel > 0.5 {
            self.fill_box(cx, knob, tok.popups.background, 0.0, Edge::Button);
        } else {
            self.chrome.border_color = background;
            self.chrome.border_color_end = background;
            self.chrome.border_angle = 0.0;
            self.chrome.border_width = 2.0;
            self.draw_chrome(cx, knob, active, if round { ks as f32 * 0.5 } else { 0.0 }, Edge::Flat);
        }
    }

    /// The VJ horizontal fader: rounded track, accent fill, inset cap.
    #[cfg(target_os = "linux")]
    pub fn system_slider(&mut self, cx: &mut Cx2d, r: Rect, tok: &ShellTokens, progress: f64, enabled: bool, hot: bool) {
        self.system_slider.track_color = alpha(tok.popups.text, 0.18);
        self.system_slider.fill_color = tok.bar.active;
        self.system_slider.cap_color = tok.popups.text;
        self.system_slider.progress = progress.clamp(0.0, 1.0) as f32;
        self.system_slider.opacity = if !enabled { 0.28 } else if hot { 1.0 } else { 0.9 };
        self.system_slider.draw_abs(cx, r);
    }

    /// `Ui/TextField.qml`: the control face plus the text (or the
    /// dimmed placeholder) inset by `controlPaddingX` /
    /// `inputPaddingY`, with a 1px caret when focused.
    #[allow(clippy::too_many_arguments)]
    pub fn text_field(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        tok: &ShellTokens,
        text: &str,
        placeholder: &str,
        focused: bool,
        hot: bool,
        foreground: Vec4f,
    ) {
        let state = if focused {
            CtrlState::Focus
        } else if hot {
            CtrlState::Hover
        } else {
            CtrlState::Normal
        };
        self.field(cx, r, &tok.controls, state);
        let inner = rect(
            r.pos.x + tok.spacing.control_padding_x,
            r.pos.y,
            (r.size.x - tok.spacing.control_padding_x * 2.0).max(0.0),
            r.size.y,
        );
        let px = tok.font.body;
        if text.is_empty() {
            self.label_elided(
                cx,
                inner,
                false,
                px,
                super::fade(foreground, 0.8),
                HAlign::Left,
                placeholder,
            );
        } else {
            self.label_elided(cx, inner, false, px, foreground, HAlign::Left, text);
            if focused {
                let w = self.measure(cx, false, px, text).min(inner.size.x);
                self.solid(
                    cx,
                    rect(
                        inner.pos.x + w + 1.0,
                        inner.pos.y + (inner.size.y - px * 1.1) * 0.5,
                        1.0,
                        px * 1.1,
                    ),
                    foreground,
                );
            }
        }
    }

    /// `Ui/PanelSectionHeader.qml`: bold secondary caption.
    pub fn section_header(&mut self, cx: &mut Cx2d, r: Rect, tok: &ShellTokens, fg: Vec4f, s: &str) {
        self.label(
            cx,
            r,
            true,
            tok.font.caption,
            super::fade(fg, 0.8),
            HAlign::Left,
            s,
        );
    }

    /// `Ui/PanelHero.qml`: the icon, a bold `title` line and an uppercase
    /// secondary `caption` meta line, with an optional trailing
    /// control kept clear on the right.
    #[allow(clippy::too_many_arguments)]
    pub fn panel_hero(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        tok: &ShellTokens,
        fg: Vec4f,
        icon: Ico,
        title: &str,
        meta: &str,
        trailing_inset: f64,
    ) {
        let icon_size = tok.font.display;
        self.icon_centered(
            cx,
            icon,
            rect(r.pos.x, r.pos.y, icon_size, r.size.y),
            icon_size,
            fg,
        );
        let x = r.pos.x + icon_size + 14.0;
        let w = (r.size.x - (x - r.pos.x) - trailing_inset).max(0.0);
        let dim = super::fade(fg, 0.8);
        let title_h = tok.font.title * 1.4;
        let meta_h = tok.font.caption * 1.4;
        let total = title_h + 2.0 + meta_h;
        let top = r.pos.y + (r.size.y - total) * 0.5;
        self.label_elided(
            cx,
            rect(x, top, w, title_h),
            true,
            tok.font.title,
            fg,
            HAlign::Left,
            title,
        );
        self.label_elided(
            cx,
            rect(x, top + title_h + 2.0, w, meta_h),
            true,
            tok.font.caption,
            dim,
            HAlign::Left,
            &meta.to_uppercase(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_are_three_quarters_of_pixels() {
        // The QML scale is px; makepad's font_size is pt.
        assert_eq!(px_to_pt(12.0), 9.0);
        assert_eq!(px_to_pt(28.0), 21.0);
    }

    #[test]
    fn rect_helpers_never_invert() {
        let r = rect(10.0, 10.0, 20.0, 20.0);
        assert_eq!(inset(r, 30.0).size.x, 0.0);
        let (top, rest) = cut_top(r, 5.0);
        assert_eq!(top.size.y, 5.0);
        assert_eq!(rest.pos.y, 15.0);
        assert_eq!(rest.size.y, 15.0);
        assert!(contains(r, dvec2(10.0, 10.0)));
        assert!(!contains(r, dvec2(30.0, 10.0)));
    }
}
