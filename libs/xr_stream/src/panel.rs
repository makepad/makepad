//! [`XrCaptionButton`] opens the XR panel from an app's caption. Each paired device has a
//! switch that selects it to receive the view. Switching devices keeps their pairings.
//! A selected device stays selected while offline. Forget removes its pairing.
//! The panel also offers PIN entry, stream quality, room scan, desktop mirror and diagnostics.
//!
//! Adding `xr := XrCaptionButton{app: "sandbox"}` to the caption installs the app's XR server.
//! The selected device in the app's pairing file is its LAN opt-in. Entering a PIN also lets
//! the server listen. At install the server applies `MAKEPAD_XR_STREAM` or `--xr-stream` for
//! this launch. The on override starts listening and the off override holds the listener off.
//! Both preserve the device switches. The app keeps its other settings in `xr-stream`.
//!
//! For automation and assistive technology the caption button is one switch node ("Stream to
//! a device", `ui act q='role=switch name="Stream to a device"' toggle`; `set_value v=off|on`;
//! its value is the state line): on while the server listens. Off is the real off (nothing
//! listens, answers probes, encodes or sends) and remembers the selected device; on restores
//! it, or listens with all devices off and opens the panel to choose one.

use crate::auto::{Lever, XrAuto};
#[cfg(not(target_arch = "wasm32"))]
use crate::verdict::{Evidence, Stage, VerdictFilter};
use crate::verdict::StageTime;
use crate::settings_types::{StreamAa, StreamView, STREAM_AA_MODES};
#[cfg(not(target_arch = "wasm32"))]
use crate::server::{XrDevice, XrDeviceKind, XrDeviceLink, XrServer};
use makepad_widgets::*;

/// The panel's own shaders (their own script module: the draw prelude).
pub(crate) mod shader {
    use makepad_widgets::*;

    script_mod! {
        use mod.pod.*
        use mod.math.*
        use mod.shader.*
        use mod.draw

        // The state dot: a filled circle and, while streaming, a soft ring growing out of it.
        mod.draw.DrawXrDot = mod.std.set_type_default() do #(DrawXrDot::script_shader(vm)){
            ..mod.draw.DrawQuad
            pixel: fn() {
                let p = self.pos * self.rect_size
                let c = self.rect_size * 0.5
                let r = 4.0
                let d = length(p - c)
                let core = 1.0 - smoothstep(r - 0.75, r + 0.75, d)
                let ring_r = r + self.pulse * 5.0
                let ring = (1.0 - smoothstep(0.6, 1.6, abs(d - ring_r))) * (1.0 - self.pulse) * self.pulsing * 0.55
                let a = max(core, ring) * self.color.w
                return vec4(self.color.xyz * a, a)
            }
        }

        // One segment of a sparkline: an anti-aliased line from seg_a to seg_b (the quad's
        // pixels), round-capped so consecutive segments join smoothly.
        mod.draw.DrawXrSpark = mod.std.set_type_default() do #(DrawXrSpark::script_shader(vm)){
            ..mod.draw.DrawQuad
            pixel: fn() {
                let p = self.pos * self.rect_size
                let pa = p - self.seg_a
                let ba = self.seg_b - self.seg_a
                let h = clamp(dot(pa, ba) / max(dot(ba, ba), 0.0001), 0.0, 1.0)
                let d = length(pa - ba * h)
                let a = (1.0 - smoothstep(self.thickness * 0.5 - 0.6, self.thickness * 0.5 + 0.6, d)) * self.color.w
                return vec4(self.color.xyz * a, a)
            }
        }

        // The disclosure's chevron: pointing right (closed) or down (open), two anti-aliased strokes.
        mod.draw.DrawXrChevron = mod.std.set_type_default() do #(DrawXrChevron::script_shader(vm)){
            ..mod.draw.DrawQuad
            pixel: fn() {
                let p = self.pos * self.rect_size
                let c = self.rect_size * 0.5
                let s = 3.0
                // the two strokes: from the tip back to either end (right, or down when open)
                let tip = mix(vec2(c.x + s * 0.5, c.y), vec2(c.x, c.y + s * 0.5), self.open)
                let e1 = mix(vec2(c.x - s * 0.5, c.y - s), vec2(c.x - s, c.y - s * 0.5), self.open)
                let e2 = mix(vec2(c.x - s * 0.5, c.y + s), vec2(c.x + s, c.y - s * 0.5), self.open)
                let a1 = p - tip
                let b1 = e1 - tip
                let d1 = length(a1 - b1 * clamp(dot(a1, b1) / dot(b1, b1), 0.0, 1.0))
                let b2 = e2 - tip
                let d2 = length(a1 - b2 * clamp(dot(a1, b2) / dot(b2, b2), 0.0, 1.0))
                let a = (1.0 - smoothstep(0.1, 1.3, min(d1, d2))) * self.color.w
                return vec4(self.color.xyz * a, a)
            }
        }
    }

    #[derive(Script, ScriptHook)]
    #[repr(C)]
    pub struct DrawXrDot {
        #[deref]
        pub draw_super: DrawQuad,
        #[live]
        pub color: Vec4f,
        #[live]
        pub pulse: f32,
        #[live]
        pub pulsing: f32,
    }

    #[derive(Script, ScriptHook)]
    #[repr(C)]
    pub struct DrawXrSpark {
        #[deref]
        pub draw_super: DrawQuad,
        #[live]
        pub seg_a: Vec2f,
        #[live]
        pub seg_b: Vec2f,
        #[live]
        pub color: Vec4f,
        #[live(1.5)]
        pub thickness: f32,
    }

    #[derive(Script, ScriptHook)]
    #[repr(C)]
    pub struct DrawXrChevron {
        #[deref]
        pub draw_super: DrawQuad,
        #[live]
        pub color: Vec4f,
        #[live]
        pub open: f32,
    }
}

use shader::{DrawXrChevron, DrawXrDot, DrawXrSpark};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // the state colours: one accent (live), the rest calm
    let xr_live = #x4CC38A
    let xr_waiting = #xE0A548
    let xr_paused = #x8EA0B8

    mod.widgets.XrDeviceIconBase = #(XrDeviceIcon::register_widget(vm))
    mod.widgets.XrDeviceIcon = set_type_default() do mod.widgets.XrDeviceIconBase {
        width: 26 height: 22
        icon +: { svg: crate_resource("self:resources/icons/xr.svg") }
        color_off: theme.color_text_meta
        color_paused: xr_paused
        color_waiting: xr_waiting
        color_live: xr_live
    }

    mod.widgets.XrStateDotBase = #(XrStateDot::register_widget(vm))
    mod.widgets.XrStateDot = set_type_default() do mod.widgets.XrStateDotBase {
        width: 20 height: 20
        color_off: theme.color_text_meta
        color_paused: xr_paused
        color_waiting: xr_waiting
        color_live: xr_live
    }

    mod.widgets.XrSparklineBase = #(XrSparkline::register_widget(vm))
    mod.widgets.XrSparkline = set_type_default() do mod.widgets.XrSparklineBase {
        width: Fill height: 40
        color_fps: xr_live
        color_m2p: xr_waiting
        draw_base +: { color: theme.color_outline_variant }
    }

    mod.widgets.XrDisclosureBase = #(XrDisclosure::register_widget(vm))
    mod.widgets.XrDisclosure = set_type_default() do mod.widgets.XrDisclosureBase {
        width: Fill height: 28
        color: theme.color_text_meta
        color_hover: theme.color_text
        draw_text +: { text_style: theme.font_bold{font_size: 8.5} }
    }

    mod.widgets.XrStageBarsBase = #(XrStageBars::register_widget(vm))
    mod.widgets.XrStageBars = set_type_default() do mod.widgets.XrStageBarsBase {
        width: Fill height: 0
        color_ok: xr_live
        color_near: xr_waiting
        color_over: #xE5604D
        color_track: theme.color_inset
        color_budget: theme.color_text_meta
        draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 7.5} }
        draw_bar +: {}
    }

    mod.widgets.XrStatsViewBase = #(XrStatsView::register_widget(vm))
    mod.widgets.XrStatsView = set_type_default() do mod.widgets.XrStatsViewBase {
        width: Fill height: 0
        draw_text +: { color: theme.color_text_meta text_style: theme.font_code{font_size: 7} }
        draw_bar +: {}
    }

    // the panel's parts
    let XrSection = Label{
        padding: 0 margin: Inset{top: 10 bottom: 6}
        text: ""
        draw_text +: { color: theme.color_text_meta text_style: theme.font_bold{font_size: 8} }
    }
    let XrDivider = mod.widgets.Divider{ padding: Inset{top: 10 bottom: 0} }
    let XrFieldLabel = Label{
        width: 78 padding: 0
        draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 9} }
    }
    let XrField = View{
        width: 176 height: Fit flow: Right spacing: 0 align: Align{y: 0.5}
    }
    let XrPick = DropDown{ width: Fill }
    let XrSwitchRow = View{
        width: 176 height: Fit flow: Right spacing: 6 align: Align{y: 0.5}
    }
    let XrSwitchText = View{ width: Fill height: Fit flow: Down spacing: 3 }
    let XrSwitchTitle = Label{
        padding: 0
        draw_text +: { color: theme.color_text text_style: theme.font_regular{font_size: 10} }
    }
    let XrSwitchHelp = Label{
        width: Fill padding: 0
        draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 8} }
    }
    // the switch alone (no label of its own: the row says what it is); the box holds the whole pill
    let XrSwitch = Toggle{
        text: "" width: 28 height: 18 padding: 0 label_walk +: { margin: 0 }
        draw_bg +: { color_active: xr_live }
    }
    let XrTile = RoundedView{
        width: Fill height: Fit flow: Down spacing: 1 padding: Inset{left: 8 right: 6 top: 7 bottom: 6}
        show_bg: true
        draw_bg +: { color: theme.color_inset border_radius: 6.0 border_size: 0.0 }
        value := Label{ padding: 0 text: "-" draw_text +: { color: theme.color_text text_style: theme.font_bold{font_size: 12} } }
        legend := Label{ padding: 0 text: "" draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 7.5} } }
    }

    mod.widgets.XrPairedDevicesBase = #(XrPairedDevices::register_widget(vm))
    mod.widgets.XrPairedDevices = set_type_default() do mod.widgets.XrPairedDevicesBase {
        width: Fill height: Fit flow: Down
        XrSection{ text: "Paired devices" }
        viewer_rows := FlatList{
            width: Fill height: Fit spacing: 4
            scroll_bars +: { show_scroll_y: false }
            Row := View{
                width: Fill height: Fit flow: Right spacing: 6 align: Align{y: 0.5}
                XrSwitchText{
                    viewer_name := XrSwitchTitle{ width: Fill max_lines: 1 text_overflow: Ellipsis }
                    View{
                        width: Fill height: Fit flow: Right spacing: 6
                        kind := XrSwitchHelp{ width: Fit }
                        link := XrSwitchHelp{ width: Fit }
                    }
                }
                show_on := XrSwitch{}
                forget := ButtonFlat{
                    height: 24 padding: Inset{left: 10 right: 10} text: "Forget"
                    draw_bg +: { color: theme.color_inset border_radius: 12.0 border_size: 0.0 }
                    draw_text +: { text_style: theme.font_regular{font_size: 9} }
                }
            }
        }
    }

    mod.widgets.XrCaptionButtonBase = #(XrCaptionButton::register_widget(vm))
    mod.widgets.XrCaptionButton = set_type_default() do mod.widgets.XrCaptionButtonBase {
        width: Fit height: Fit
        app: "makepad"
        popover: mod.widgets.Popover{
            width: Fit height: Fit
            trigger: mod.widgets.Click
            placement: mod.widgets.BottomStart
            icon := mod.widgets.XrDeviceIcon{}
            content := View{
                width: 392 height: Fit flow: Down padding: Inset{left: 16 right: 16 top: 12 bottom: 10}
                header := View{
                    width: Fill height: Fit flow: Right spacing: 8 align: Align{y: 0.5}
                    dot := mod.widgets.XrStateDot{}
                    View{
                        width: Fill height: Fit flow: Down spacing: 4
                        title := Label{ padding: 0 text: "Stream to a device" draw_text +: { color: theme.color_text text_style: theme.font_bold{font_size: 11} } }
                        status := Label{ width: Fill padding: 0 text: "" draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 9} } }
                    }
                }
                headset := View{
                    width: Fill height: Fit flow: Right spacing: 6 align: Align{y: 0.5} margin: Inset{top: 8 left: 28}
                    chip := RoundedView{
                        width: Fit height: 24 padding: Inset{left: 10 right: 10} align: Align{y: 0.5}
                        show_bg: true draw_bg +: { color: theme.color_inset border_radius: 12.0 border_size: 0.0 }
                        chip_text := Label{ padding: 0 text: "" draw_text +: { color: theme.color_text text_style: theme.font_regular{font_size: 9} } }
                    }
                    // the PIN, beside the headset: a click edits it (a headset showing the PIN typed pairs)
                    pin_tip := mod.widgets.PopoverHover{
                        width: Fit height: Fit placement: mod.widgets.BottomStart
                        pin_chip := ButtonFlat{
                            height: 24 padding: Inset{left: 10 right: 10}
                            text: "Set PIN"
                            a11y: { label: "Device PIN" }
                            draw_bg +: { color: theme.color_inset border_radius: 12.0 border_size: 0.0 }
                            draw_text +: { text_style: theme.font_regular{font_size: 9} }
                        }
                        content := View{
                            width: Fit height: Fit padding: Inset{left: 10 right: 10 top: 6 bottom: 6}
                            Label{ padding: 0 text: "Type the PIN shown on the device" draw_text +: { color: theme.color_text text_style: theme.font_regular{font_size: 8.5} } }
                        }
                    }
                    pin := TextInput{ visible: false width: 64 height: 24 empty_text: "PIN" a11y: { label: "Device PIN entry" } }
                    resume := ButtonFlat{
                        visible: false height: 24 padding: Inset{left: 10 right: 10}
                        text: "Resume"
                        draw_bg +: { border_radius: 12.0 }
                        draw_text +: { text_style: theme.font_bold{font_size: 9} }
                    }
                }
                body := ScrollYView{
                    width: Fill height: Fit
                    inner := View{
                        width: Fill height: Fit flow: Down
                        paired_devices := mod.widgets.XrPairedDevices{ visible: false }
                        XrDivider{}
                        View{
                            width: Fill height: Fit flow: Right align: Align{y: 0.5}
                            XrSection{ text: "QUALITY" }
                            View{ width: Fill height: 1 }
                            auto_note := Label{ padding: 0 text: "" draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 8} } }
                        }
                        View{
                            width: Fill height: Fit flow: Right{wrap: true} spacing: 8
                            XrField{ XrFieldLabel{ text: "Bandwidth" } bitrate := XrPick{ labels: ["Auto", "40 Mbit/s", "60 Mbit/s", "80 Mbit/s", "100 Mbit/s", "120 Mbit/s", "150 Mbit/s"] } }
                            XrField{ XrFieldLabel{ text: "Frame rate" } fps := XrPick{ labels: ["72 fps", "80 fps", "90 fps", "120 fps"] } }
                            XrField{ XrFieldLabel{ text: "Anti-aliasing" } aa := XrPick{ labels: ["Auto", "Off", "FXAA", "MSAA 2x", "MSAA 4x", "MSAA 8x", "MSAA 4x+FXAA", "Super 1.25x", "Super 1.5x", "Super 2x"] } }
                            XrField{ XrFieldLabel{ text: "Render scale" } render_scale := XrPick{ labels: ["Auto", "100%", "90%", "80%", "70%"] } }
                            XrField{ XrFieldLabel{ text: "View" } view := XrPick{ labels: ["App decides", "Mixed reality", "VR"] } }
                        }
                        XrDivider{}
                        View{
                            width: Fill height: Fit flow: Right{wrap: true} spacing: 8 margin: Inset{top: 12}
                            XrSwitchRow{
                                XrSwitchText{ XrSwitchTitle{ text: "Room scan" } XrSwitchHelp{ text: "When the app uses it" } }
                                room_scan := XrSwitch{ a11y: { role: "switch" label: "Room scan" } }
                            }
                            XrSwitchRow{
                                XrSwitchText{ XrSwitchTitle{ text: "Desktop mirror" } XrSwitchHelp{ text: "The device's view, live" } }
                                mirror := XrSwitch{ a11y: { role: "switch" label: "Desktop mirror" } }
                            }
                            // only for an app with a plate of its own to leave out (`XrServer::set_ground_offered`)
                            ground_row := XrSwitchRow{
                                visible: false
                                XrSwitchText{ XrSwitchTitle{ text: "Ground plate" } XrSwitchHelp{ text: "Off: the real table or floor is the ground" } }
                                ground := XrSwitch{ a11y: { role: "switch" label: "Ground plate" } }
                            }
                        }
                        XrDivider{}
                        diag_toggle := mod.widgets.XrDisclosure{ text: "DIAGNOSTICS" margin: Inset{top: 6} }
                        diagnostics := View{
                            visible: false
                            width: Fill height: Fit flow: Down spacing: 8
                            verdict := Label{ width: Fill padding: 0 text: "" draw_text +: { color: theme.color_text text_style: theme.font_bold{font_size: 9} } }
                            hint := Label{ width: Fill padding: 0 text: "" draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 8} } }
                            split_stats := Label{ visible: false width: Fill padding: 0 text: "" draw_text +: { color: theme.color_text text_style: theme.font_regular{font_size: 8} } }
                            tiles := View{
                                width: Fill height: Fit flow: Right spacing: 6
                                tile_fps := XrTile{ legend +: { text: "fps shown" } }
                                tile_m2p := XrTile{ legend +: { text: "latency ms" } }
                                tile_rate := XrTile{ legend +: { text: "Mbit/s" } }
                                tile_encode := XrTile{ legend +: { text: "ms encode" } }
                                tile_late := XrTile{ legend +: { text: "late, lost" } }
                            }
                            stages := mod.widgets.XrStageBars{}
                            XrSwitchRow{
                                XrSwitchText{ XrSwitchTitle{ text: "Reframe to the content" } XrSwitchHelp{ text: "A handheld's picture spent on what the app draws" } }
                                reframe := XrSwitch{ a11y: { role: "switch" label: "Reframe to the content" } }
                            }
                            spark := mod.widgets.XrSparkline{}
                            spark_legend := Label{ text: "last minute: frames shown (green), motion to photon (amber)" draw_text +: { color: theme.color_text_meta text_style: theme.font_regular{font_size: 7.5} } }
                            raw_toggle := mod.widgets.XrDisclosure{ text: "RAW STATS" }
                            raw := View{
                                visible: false
                                width: Fill height: Fit flow: Down spacing: 6
                                raw_text := Label{ width: Fill text: "" draw_text +: { color: theme.color_text_meta text_style: theme.font_code{font_size: 7} } }
                                stats := mod.widgets.XrStatsView{}
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The stream bitrates offered (kbit/s, all tiles), in the bandwidth dropdown's order.
pub const STREAM_BITRATES_KBPS: [u32; 6] = [40_000, 60_000, 80_000, 100_000, 120_000, 150_000];
/// The headset frame rates offered (Hz), in the frame rate dropdown's order.
pub const STREAM_FPS: [u32; 4] = [72, 80, 90, 120];
/// The render scales offered (percent), after the dropdown's Auto.
const STREAM_RENDER_SCALES: [u32; 4] = [100, 90, 80, 70];
/// The views offered, in the view dropdown's order.
const STREAM_VIEWS: [StreamView; 3] = [StreamView::App, StreamView::Mixed, StreamView::Vr];
/// The state dot's pulse steps a second.
const PULSE_HZ: f64 = 8.0;
/// The panel's widest (narrower when the window is).
const PANEL_WIDTH: f64 = 392.0;

/// The app keeps stream quality, room scan and mirror settings here. An optional setting
/// uses Auto when it is `None`. The pairing file holds the selected device for LAN opt-in.
/// The server applies the listener override for this launch when it is installed.
#[derive(Clone, Debug, PartialEq)]
pub struct XrStreamSettings {
    pub room_scan: bool,
    pub kbps: Option<u32>,
    pub hz: u32,
    pub aa: Option<StreamAa>,
    pub render_scale_pct: Option<u32>,
    pub view: StreamView,
    /// The desktop's mirror of the headset's view repaints from its frames (else only when
    /// the desktop's own UI changes).
    pub mirror: bool,
    /// The app's own ground plate (a floor, a bed) is drawn for the device; off (the default)
    /// the real table or floor is the ground (`XrServer::show_ground`).
    pub ground: bool,
}

impl Default for XrStreamSettings {
    fn default() -> Self {
        XrStreamSettings { room_scan: true, kbps: None, hz: 90, aa: None, render_scale_pct: None, view: StreamView::App, mirror: true, ground: false }
    }
}

impl XrStreamSettings {
    fn path(app: &str) -> Option<std::path::PathBuf> {
        Some(makepad_widgets::makepad_platform::home::app_data_dir(app)?.join("xr-stream"))
    }

    /// Loads the app's kept settings and uses defaults for missing values.
    pub fn load(app: &str) -> Self {
        let Some(text) = Self::path(app).and_then(|p| std::fs::read_to_string(p).ok()) else { return Self::default() };
        Self::parse(&text)
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.trim().split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "room_scan" => s.room_scan = v != "off",
                "mirror" => s.mirror = v != "off",
                "ground" => s.ground = v == "on",
                "kbps" => s.kbps = v.parse().ok(),
                "hz" => s.hz = v.parse().unwrap_or(s.hz),
                "aa" => s.aa = StreamAa::from_id(v),
                "render_scale" => s.render_scale_pct = v.parse().ok(),
                "view" => s.view = StreamView::from_label(v).unwrap_or(s.view),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self, app: &str) {
        let Some(path) = Self::path(app) else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let on = |b: bool| if b { "on" } else { "off" };
        let auto = |v: Option<String>| v.unwrap_or_else(|| "auto".to_string());
        let text = format!("room_scan={}\nkbps={}\nhz={}\naa={}\nrender_scale={}\nview={}\nmirror={}\nground={}\n", on(self.room_scan), auto(self.kbps.map(|k| k.to_string())), self.hz, auto(self.aa.map(|a| a.id.to_string())), auto(self.render_scale_pct.map(|p| p.to_string())), self.view.label(), on(self.mirror), on(self.ground));
        let _ = std::fs::write(path, text);
    }

    /// Whether the user left `lever` on Auto.
    pub fn auto(&self, lever: Lever) -> bool {
        match lever {
            Lever::Bitrate => self.kbps.is_none(),
            Lever::Aa => self.aa.is_none(),
            Lever::RenderScale => self.render_scale_pct.is_none(),
        }
    }

    /// Applies the user's choices and Auto's current values to the server.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn apply(&self, auto: &XrAuto, server: &XrServer) {
        let a = auto.values;
        server.set_aa(self.aa.unwrap_or(a.aa));
        server.set_render_scale(self.render_scale_pct.unwrap_or(a.render_scale_pct));
        server.set_view(self.view);
        server.set_mirror(self.mirror);
        server.set_room_scan(self.room_scan);
        server.set_show_ground(self.ground);
        server.set_bitrate_kbps(self.kbps.unwrap_or(a.kbps));
        server.set_refresh_hz(self.hz);
    }
}

/// The stream's state as the icon, the dot and the switch node show it.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum XrLinkState {
    /// The server is off.
    #[default]
    Off,
    /// The headset paused it (its menu button): linked, nothing streamed.
    Paused,
    /// The server is listening for a device to stream to.
    #[cfg(not(target_arch = "wasm32"))]
    Waiting,
    /// A headset is linked but sends no frames (taken off, asleep): nothing is held for it.
    #[cfg(not(target_arch = "wasm32"))]
    Idle,
    /// A headset streams.
    Live,
}

#[cfg(not(target_arch = "wasm32"))]
fn link_state(server: &XrServer, listening: bool, devices: &[XrDevice]) -> XrLinkState {
    if !listening {
        XrLinkState::Off
    } else if !devices.iter().any(|d| d.link == XrDeviceLink::Streaming) && server.session_eye().is_none() {
        XrLinkState::Waiting
    } else if !server.streaming() {
        XrLinkState::Paused
    } else if server.frames_flowing() {
        XrLinkState::Live
    } else {
        XrLinkState::Idle
    }
}

/// A value of the headset's last report.
#[cfg(not(target_arch = "wasm32"))]
fn report_value(report: &[f32], i: usize) -> f32 {
    report.get(i).copied().unwrap_or(0.0)
}

/// The caption's headset icon (the popover's anchor), coloured by the stream's state.
#[derive(Script, ScriptHook, Widget)]
pub struct XrDeviceIcon {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    icon: DrawSvg,
    #[live]
    color_off: Vec4f,
    #[live]
    color_paused: Vec4f,
    #[live]
    color_waiting: Vec4f,
    #[live]
    color_live: Vec4f,
    #[rust]
    state: XrLinkState,
}

impl XrDeviceIcon {
    fn set_state(&mut self, cx: &mut Cx, state: XrLinkState) {
        if state != self.state {
            self.state = state;
            self.icon.redraw(cx);
        }
    }
}

impl Widget for XrDeviceIcon {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        let s = 16.0;
        self.icon.color = match self.state {
            // off: the meta ink, dimmed further so it reads as "nothing runs"
            XrLinkState::Off => vec4(self.color_off.x, self.color_off.y, self.color_off.z, self.color_off.w * 0.6),
            XrLinkState::Paused => self.color_paused,
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Idle => self.color_paused,
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Waiting => self.color_waiting,
            XrLinkState::Live => self.color_live,
        };
        self.icon.draw_abs(cx, Rect { pos: dvec2(r.pos.x + ((r.size.x - s) * 0.5).floor(), r.pos.y + ((r.size.y - s) * 0.5).floor()), size: dvec2(s, s) });
        DrawStep::done()
    }

    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

/// The panel's state dot, coloured like the icon; while streaming a soft ring pulses out of
/// it (`pulse`, driven by the panel while it is open).
#[derive(Script, ScriptHook, Widget)]
pub struct XrStateDot {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_dot: DrawXrDot,
    #[live]
    color_off: Vec4f,
    #[live]
    color_paused: Vec4f,
    #[live]
    color_waiting: Vec4f,
    #[live]
    color_live: Vec4f,
    #[rust]
    state: XrLinkState,
    #[rust]
    pulse: f32,
}

impl XrStateDot {
    fn set(&mut self, cx: &mut Cx, state: XrLinkState, pulse: f32) {
        if state != self.state || (state == XrLinkState::Live && pulse != self.pulse) {
            self.state = state;
            self.pulse = pulse;
            self.draw_dot.redraw(cx);
        }
    }
}

impl Widget for XrStateDot {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        self.draw_dot.color = match self.state {
            XrLinkState::Off => self.color_off,
            XrLinkState::Paused => self.color_paused,
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Idle => self.color_paused,
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Waiting => self.color_waiting,
            XrLinkState::Live => self.color_live,
        };
        self.draw_dot.pulsing = if self.state == XrLinkState::Live { 1.0 } else { 0.0 };
        self.draw_dot.pulse = self.pulse;
        self.draw_dot.draw_abs(cx, r);
        DrawStep::done()
    }

    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

/// The last minute in one small chart: the frames shown per second against the display rate
/// (green) and motion to photon against 150 ms (amber), a thin line each over a baseline.
#[derive(Script, ScriptHook, Widget)]
pub struct XrSparkline {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_line: DrawXrSpark,
    #[live]
    draw_base: DrawColor,
    #[live]
    color_fps: Vec4f,
    #[live]
    color_m2p: Vec4f,
    /// Per second: (shown / display rate, motion to photon / 150 ms), oldest first.
    #[rust]
    points: Vec<(f32, f32)>,
}

impl XrSparkline {
    #[cfg(not(target_arch = "wasm32"))]
    fn set_points(&mut self, cx: &mut Cx, points: Vec<(f32, f32)>) {
        if points != self.points {
            self.points = points;
            self.draw_line.redraw(cx);
        }
    }

    fn series(&mut self, cx: &mut Cx2d, rect: Rect, color: Vec4f, value: impl Fn(&(f32, f32)) -> f32) {
        let n = self.points.len();
        if n < 2 {
            return;
        }
        // the seconds there are, across the whole width
        let step = rect.size.x / (n - 1) as f64;
        let x0 = rect.pos.x;
        let at = |k: usize, v: f32| dvec2(x0 + k as f64 * step, rect.pos.y + rect.size.y * (1.0 - v.clamp(0.0, 1.1) as f64 / 1.1));
        self.draw_line.color = color;
        for k in 1..n {
            let (a, b) = (at(k - 1, value(&self.points[k - 1])), at(k, value(&self.points[k])));
            let pad = 2.0;
            let lo = dvec2(a.x.min(b.x) - pad, a.y.min(b.y) - pad);
            let hi = dvec2(a.x.max(b.x) + pad, a.y.max(b.y) + pad);
            self.draw_line.seg_a = vec2((a.x - lo.x) as f32, (a.y - lo.y) as f32);
            self.draw_line.seg_b = vec2((b.x - lo.x) as f32, (b.y - lo.y) as f32);
            self.draw_line.draw_abs(cx, Rect { pos: lo, size: hi - lo });
        }
    }
}

impl Widget for XrSparkline {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        let plot = Rect { pos: rect.pos + dvec2(0.0, 3.0), size: rect.size - dvec2(0.0, 6.0) };
        self.draw_base.draw_abs(cx, Rect { pos: dvec2(plot.pos.x, plot.pos.y + plot.size.y), size: dvec2(plot.size.x, 1.0) });
        let (fps, m2p) = (self.color_fps, self.color_m2p);
        self.series(cx, plot, m2p, |p| p.1);
        self.series(cx, plot, fps, |p| p.0);
        DrawStep::done()
    }

    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

/// A section that opens and closes: a chevron and a small-caps title, the whole row clickable,
/// brighter while hovered. A disclosure button for assistive technology.
#[derive(Script, ScriptHook, Widget)]
pub struct XrDisclosure {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_text: DrawText,
    #[live]
    draw_chevron: DrawXrChevron,
    #[live]
    text: ArcStringMut,
    #[live]
    color: Vec4f,
    #[live]
    color_hover: Vec4f,
    #[rust]
    open: bool,
    #[rust]
    hover: bool,
    #[rust]
    #[area]
    area: Area,
}

#[derive(Clone, Debug, Default)]
pub enum XrDisclosureAction {
    Toggled(bool),
    #[default]
    None,
}

impl XrDisclosure {
    fn flip(&mut self, cx: &mut Cx) {
        self.open = !self.open;
        self.draw_text.redraw(cx);
        cx.widget_action(self.uid, XrDisclosureAction::Toggled(self.open));
    }
}

impl Widget for XrDisclosure {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        let color = if self.hover { self.color_hover } else { self.color };
        self.draw_chevron.color = color;
        self.draw_chevron.open = if self.open { 1.0 } else { 0.0 };
        self.draw_chevron.draw_abs(cx, Rect { pos: dvec2(rect.pos.x - 2.0, rect.pos.y + (rect.size.y - 12.0) * 0.5), size: dvec2(12.0, 12.0) });
        self.draw_text.color = color;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x + 14.0, rect.pos.y + (rect.size.y - 11.0) * 0.5), self.text.as_ref());
        cx.add_aligned_rect_area(&mut self.area, rect);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.area) {
            Hit::FingerHoverIn(_) => {
                cx.set_cursor(MouseCursor::Hand);
                self.hover = true;
                self.draw_text.redraw(cx);
            }
            Hit::FingerHoverOut(_) => {
                self.hover = false;
                self.draw_text.redraw(cx);
            }
            Hit::FingerUp(f) if f.is_over && f.is_primary_hit() => self.flip(cx),
            _ => {}
        }
    }

    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::DisclosureButton;
        makepad_platform::a11y::set_string(&mut node.name, self.text.as_ref());
        node.actions = a11y_tree::Actions::PRESS | a11y_tree::Actions::EXPAND | a11y_tree::Actions::COLLAPSE;
        node.states.set(a11y_tree::States::EXPANDED, self.open);
        node.states.set(a11y_tree::States::COLLAPSED, !self.open);
    }

    fn handle_action(&mut self, cx: &mut Cx, action: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        use a11y_tree::{ActionResult, Actions as A};
        let want = if action.action == A::PRESS {
            !self.open
        } else if action.action == A::EXPAND {
            true
        } else if action.action == A::COLLAPSE {
            false
        } else {
            return ActionResult::Unhandled;
        };
        if want != self.open {
            self.flip(cx);
        }
        ActionResult::Handled
    }
}

/// The raw numbers' graphs: the last minute of pictures shown per second (green) and motion to
/// photon (orange) as bars, and the last seconds frame by frame (one tick per display frame:
/// new dim, repeat yellow, skip red, odd bright red, late purple, blank white). Nothing without
/// a headset.
#[derive(Script, ScriptHook, Widget)]
pub struct XrStatsView {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bar: DrawColor,
    #[live]
    draw_text: DrawText,
}

/// The graphs' height.
const STATS_GRAPHS_H: f64 = 190.0;

impl Widget for XrStatsView {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        #[cfg(not(target_arch = "wasm32"))]
        let numbers = XrServer::get(cx.cx).is_some_and(|s| !s.headset_reports().is_empty());
        #[cfg(target_arch = "wasm32")]
        let numbers = false;
        let walk = Walk { height: Size::Fixed(if numbers { STATS_GRAPHS_H } else { 0.0 }), ..walk };
        let rect = cx.walk_turtle(walk);
        #[cfg(not(target_arch = "wasm32"))]
        if numbers {
            self.draw_graphs(cx, rect);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = rect;
        DrawStep::done()
    }

    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

/// The stages of a picture as rows (ms per frame against the frame budget, a tick at the
/// budget): the long pole stands out (green inside 80% of the budget, amber near it, red over).
/// The stages run in parallel on different pictures: each has the whole budget, they do not add.
/// Below them the motion-to-photon time as one picture lives it, stage after stage: each row
/// starts where the one above ends, so the rows add up to the whole and nothing hides between them.
#[derive(Script, ScriptHook, Widget)]
pub struct XrStageBars {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bar: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    color_ok: Vec4f,
    #[live]
    color_near: Vec4f,
    #[live]
    color_over: Vec4f,
    #[live]
    color_track: Vec4f,
    #[live]
    color_budget: Vec4f,
    #[rust]
    bars: Vec<StageTime>,
    #[rust]
    budget_ms: f64,
    #[rust]
    m2p: Vec<StageTime>,
    #[rust]
    m2p_ms: f64,
    #[rust]
    lead_ms: f64,
}

/// A stage row's height, the names' column.
const STAGE_ROW_H: f64 = 14.0;
const STAGE_NAME_W: f64 = 84.0;
const STAGE_VALUE_W: f64 = 48.0;

impl XrStageBars {
    #[cfg(not(target_arch = "wasm32"))]
    fn set_bars(&mut self, cx: &mut Cx, bars: Vec<StageTime>, budget_ms: f64, m2p: Vec<StageTime>, m2p_ms: f64, lead_ms: f64) {
        if bars != self.bars || budget_ms != self.budget_ms || m2p != self.m2p || m2p_ms != self.m2p_ms || lead_ms != self.lead_ms {
            self.bars = bars;
            self.budget_ms = budget_ms;
            self.m2p = m2p;
            self.m2p_ms = m2p_ms;
            self.lead_ms = lead_ms;
            self.draw_bar.redraw(cx);
        }
    }
}

impl Widget for XrStageBars {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rows = self.bars.len();
        let m2p_rows = if rows == 0 { 0 } else { self.m2p.len() };
        let h = if rows == 0 { 0.0 } else { (rows + 1) as f64 * STAGE_ROW_H };
        let h = if m2p_rows == 0 { h } else { h + (m2p_rows + 1) as f64 * STAGE_ROW_H + STAGE_ROW_H * 0.5 };
        let rect = cx.walk_turtle(Walk { height: Size::Fixed(h), ..walk });
        if rows == 0 {
            return DrawStep::done();
        }
        let budget = self.budget_ms.max(0.1);
        // the scale: the budget at two thirds of the track, or the longest stage
        let longest = self.bars.iter().filter(|b| b.measured).map(|b| b.ms).fold(0.0, f64::max);
        let scale = (budget * 1.5).max(longest * 1.05);
        let x0 = rect.pos.x + STAGE_NAME_W;
        let width = (rect.size.x - STAGE_NAME_W - STAGE_VALUE_W).max(20.0);
        let budget_x = x0 + width * budget / scale;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, rect.pos.y), &format!("Per picture, ms (tick: the {budget:.1} ms frame budget)"));
        for (i, b) in self.bars.iter().enumerate() {
            let y = rect.pos.y + (i + 1) as f64 * STAGE_ROW_H;
            self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y + 1.0), b.name);
            self.draw_bar.color = self.color_track;
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x0, y + 3.0), size: dvec2(width, 8.0) });
            if b.measured {
                self.draw_bar.color = if b.ms > budget { self.color_over } else if b.ms > budget * 0.8 { self.color_near } else { self.color_ok };
                self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x0, y + 3.0), size: dvec2((width * b.ms / scale).clamp(1.0, width.max(1.0)), 8.0) });
            }
            self.draw_bar.color = self.color_budget;
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(budget_x, y + 1.0), size: dvec2(1.0, 12.0) });
            let value = if b.measured { format!("{:.1}", b.ms) } else { "-".to_string() };
            self.draw_text.draw_abs(cx, dvec2(x0 + width + 6.0, y + 1.0), &value);
        }
        if m2p_rows > 0 {
            let top = rect.pos.y + (rows as f64 + 1.5) * STAGE_ROW_H;
            let total = self.m2p_ms.max(0.1);
            let lead = if self.lead_ms > 0.0 { format!(", poses predicted {:.0} ms ahead", self.lead_ms) } else { String::new() };
            self.draw_text.draw_abs(cx, dvec2(rect.pos.x, top), &format!("Motion to photon {total:.0} ms, stage after stage{lead}"));
            let mut at = 0.0;
            for (i, b) in self.m2p.iter().enumerate() {
                let y = top + (i + 1) as f64 * STAGE_ROW_H;
                self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y + 1.0), b.name);
                self.draw_bar.color = self.color_track;
                self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x0, y + 3.0), size: dvec2(width, 8.0) });
                if b.measured && b.ms > 0.0 {
                    self.draw_bar.color = if b.ms > budget { self.color_near } else { self.color_ok };
                    let from = x0 + width * (at / total).min(1.0);
                    self.draw_bar.draw_abs(cx, Rect { pos: dvec2(from, y + 3.0), size: dvec2((width * b.ms / total).clamp(1.0, (x0 + width - from).max(1.0)), 8.0) });
                    at += b.ms;
                }
                let value = if b.measured { format!("{:.1}", b.ms) } else { "-".to_string() };
                self.draw_text.draw_abs(cx, dvec2(x0 + width + 6.0, y + 1.0), &value);
            }
        }
        DrawStep::done()
    }

    fn handle_event(&mut self, _cx: &mut Cx, _event: &Event, _scope: &mut Scope) {}
}

/// Mbit/s for a tile: whole above 10, else a decimal or two (a still picture encodes to very
/// little: 0.4 Mbit/s read "0").
#[cfg(not(target_arch = "wasm32"))]
fn mbit_text(mbps: f64) -> String {
    if mbps >= 10.0 {
        format!("{mbps:.0}")
    } else if mbps >= 1.0 {
        format!("{mbps:.1}")
    } else {
        format!("{mbps:.2}")
    }
}

/// This second's numbers for the verdict: the headset's last report, the server's last window,
/// the app's load. None while no headset streams.
#[cfg(not(target_arch = "wasm32"))]
fn evidence(server: &XrServer) -> Option<Evidence> {
    use makepad_desk_link::xr::report as r;
    server.session_eye()?;
    let last = server.headset_reports().pop()?;
    let v = |i: usize| report_value(&last, i) as f64;
    let mut e = Evidence {
        display_hz: v(r::DISPLAY),
        shown: v(r::SHOWN),
        received: v(r::RECEIVED),
        repeat_late: v(r::REPEAT_LATE),
        repeat_server: v(r::REPEAT_SERVER),
        repeat_cap: v(r::REPEAT_DROPPED),
        repeat_nopose: v(r::REPEAT_NOPOSE),
        net_ms: v(r::NET_MS),
        decode_ms: v(r::DECODE_MS),
        client_gpu_ms: v(r::CLIENT_GPU_MS),
        m2p_ms: v(r::M2P_MS),
        queue_ms: v(r::WAIT_MS),
        lead_ms: v(r::LEAD_MS),
        ..Default::default()
    };
    if server.half_rate() {
        e.display_hz *= 0.5;
        e.shown = e.shown.min(e.display_hz);
        e.repeat_server = (e.repeat_server - e.display_hz).max(0.0);
    }
    let s = server.stats();
    if s.window > 0 {
        e.poses_per_s = s.poses_per_s;
        e.built_per_s = s.built_per_s;
        e.render_ms = s.render_ms;
        e.app_wait_ms = s.app_wait_ms;
        e.gpu_ms = s.gpu_ms;
        e.encode_ms = s.encode_ms;
        e.send_ms = s.send_ms;
        e.trip_ms = s.trip_ms;
        e.trip_base_ms = s.trip_base_ms;
        e.sent_mbps = s.sent_mbps;
        e.cap_mbps = s.cap_mbps;
        e.waited_per_s = s.waited_per_s;
        e.host_late_per_s = s.host_late_per_s;
        e.link_late_per_s = s.link_late_per_s;
    }
    if let Some(h) = server.host_load() {
        e.eyes_gpu_ms_s = h.eyes_gpu_ms_s;
        e.desktop_gpu_ms_s = h.desktop_gpu_ms_s;
        e.other_gpu_ms_s = h.other_gpu_ms_s;
        e.draw_ms_s = h.draw_ms_s;
        e.busy_ms_s = h.busy_ms_s;
        e.build_ms_s = h.build_ms_s;
        e.submit_ms_s = h.submit_ms_s;
        e.host_timed = h.timed;
    }
    Some(e)
}

/// Every number of the stream as text (the raw stats' lines).
#[cfg(not(target_arch = "wasm32"))]
fn raw_stats_text(server: &XrServer) -> String {
    use makepad_desk_link::xr::report as r;
    let reports = server.headset_reports();
    let mut lines = Vec::new();
    if let Some(last) = reports.last() {
        let v = |i: usize| report_value(last, i);
        lines.push(format!("device {:.0} Hz · shown {:.0}/s · BLANK {:.1}/s · skipped {:.1}/s · received {:.0}/s · battery {}{}", v(r::DISPLAY), v(r::SHOWN), v(r::BLANK), v(r::SKIPPED), v(r::RECEIVED),
            if v(r::BATTERY_PCT) < 0.0 { "?".to_string() } else { format!("{:.0}%", v(r::BATTERY_PCT)) }, if v(r::BATTERY_CHARGING) > 0.5 { " charging" } else { "" }));
        lines.push(format!("repeats {:.1}/s: late {:.1} · server skipped {:.1} · queue cap {:.1} · no pose {:.1}", v(r::REPEATS), v(r::REPEAT_LATE), v(r::REPEAT_SERVER), v(r::REPEAT_DROPPED), v(r::REPEAT_NOPOSE)));
        lines.push(format!("motion to photon {:.0} ms (net {:.1} decode {:.1} queue {:.1}) · lead {:.0} ms ({:.0} frames)", v(r::M2P_MS), v(r::NET_MS), v(r::DECODE_MS), v(r::WAIT_MS), v(r::LEAD_MS), v(r::AHEAD)));
        lines.push(format!("uplink {:.0} poses/s ±{:.2} ms · env depth age {:.0} ms · device GPU {:.1} of {:.1} ms, eye buffers {:.0}%", v(r::UPLINK), v(r::UPLINK_SD_MS), v(r::ENV_AGE_MS), v(r::CLIENT_GPU_MS), 1000.0 / v(r::DISPLAY).max(1.0), v(r::EYE_SCALE_PCT)));
        lines.push(format!("{} · AA {}", server.server_line(), server.aa().name));
        if let Some(h) = server.host_load() {
            lines.push(format!("host app per s: GPU eyes {:.0} ms · desktop windows {:.0} ms · stream passes {:.0} ms{} · UI thread {:.0} ms (draws {:.0}, frame builds {:.0}, submits {:.0})",
                h.eyes_gpu_ms_s, h.desktop_gpu_ms_s, h.other_gpu_ms_s, if h.timed { "" } else { " (GPU times not reported)" }, h.busy_ms_s, h.draw_ms_s, h.build_ms_s, h.submit_ms_s));
        }
        lines.push(if v(r::AUDIO_RECEIVED) > 0.0 {
            format!("audio {:.0} ms (net {:.1} buffer {:.0}/{:.0} device {:.0}; pictures {:.0}) · lost {:.0} · underruns {:.0} · drift {:+.0} ppm",
                v(r::AUDIO_MS), v(r::AUDIO_NET_MS), v(r::AUDIO_BUFFER_MS), v(r::AUDIO_TARGET_MS), v(r::AUDIO_DEVICE_MS), v(r::AUDIO_VIDEO_MS), v(r::AUDIO_LOST) + v(r::AUDIO_LATE), v(r::AUDIO_UNDERRUNS), v(r::AUDIO_DRIFT_PPM))
        } else {
            "audio: the device hears none".to_string()
        });
    } else {
        lines.push(match server.port() {
            Some(port) if server.enabled() => format!("no device linked · listening on port {port} · AA {}", server.aa().name),
            _ if server.enabled() => "no device linked · binding a port".to_string(),
            _ => "switched off: no port, no pairing probe answered, nothing drawn, encoded or sent".to_string(),
        });
        let line = server.server_line();
        if !line.is_empty() {
            lines.push(format!("last session: {line}"));
        }
    }
    let app = server.app_line();
    if !app.is_empty() {
        lines.push(app);
    }
    lines.join("\n")
}

#[cfg(not(target_arch = "wasm32"))]
impl XrStatsView {
    fn draw_graphs(&mut self, cx: &mut Cx2d, rect: Rect) {
        use makepad_desk_link::xr::report as r;
        let Some(server) = XrServer::get(cx.cx) else { return };
        let reports = server.headset_reports();
        let Some(last) = reports.last() else { return };
        let v = |i: usize| report_value(last, i);
        // two graphs of the last minute, a bar per second, each on its own labelled scale:
        // frames shown per second against the display rate (repeats yellow, blank white above
        // the bar), and motion to photon against 100 ms
        let full = v(r::DISPLAY).max(1.0) as f64;
        let width = rect.size.x - 28.0;
        let bw = width / 60.0;
        let x0 = rect.pos.x + 28.0;
        let gh = 32.0;
        let mut y = rect.pos.y;
        let line_at = |me: &mut Self, cx: &mut Cx2d, y: f64, color: Vec4f| {
            me.draw_bar.color = color;
            me.draw_bar.draw_abs(cx, Rect { pos: dvec2(x0, y), size: dvec2(width, 1.0) });
        };
        // (1) frames shown /s
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y), &format!("Frames shown /s (line: {:.0} Hz; yellow repeats, white blank)", full));
        y += 13.0;
        let base = y + gh;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y - 2.0), &format!("{:.0}", full));
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, base - 10.0), "0");
        let scale = gh / (full * 1.1);
        line_at(self, cx, base - full * scale, vec4(0.6, 0.6, 0.6, 0.5));
        line_at(self, cx, base, vec4(0.35, 0.35, 0.35, 0.5));
        for (k, rep) in reports.iter().enumerate() {
            let x = x0 + k as f64 * bw;
            let get = |i: usize| report_value(rep, i) as f64;
            let shown = (get(r::SHOWN) * scale).clamp(0.0, gh);
            self.draw_bar.color = vec4(0.3, 0.76, 0.54, 0.9);
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x, base - shown), size: dvec2(bw * 0.8, shown.max(1.0)) });
            let rep_h = (get(r::REPEATS) * scale * 4.0).clamp(0.0, 8.0);
            if rep_h > 0.0 {
                self.draw_bar.color = vec4(1.0, 0.9, 0.1, 1.0);
                self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x, base - shown - rep_h), size: dvec2(bw * 0.8, rep_h) });
            }
            if get(r::BLANK) > 0.0 {
                self.draw_bar.color = vec4(1.0, 1.0, 1.0, 1.0);
                self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x, base - gh), size: dvec2(bw * 0.8, 3.0) });
            }
        }
        // (2) motion to photon
        y = base + 8.0;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y), "Motion to photon, ms (line: 100 ms)");
        y += 13.0;
        let base = y + gh;
        let top_ms = 150.0;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y - 2.0), "150");
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, base - 10.0), "0");
        line_at(self, cx, base - 100.0 / top_ms * gh, vec4(0.6, 0.6, 0.6, 0.5));
        line_at(self, cx, base, vec4(0.35, 0.35, 0.35, 0.5));
        for (k, rep) in reports.iter().enumerate() {
            let x = x0 + k as f64 * bw;
            let m2p = (report_value(rep, r::M2P_MS) as f64 / top_ms).clamp(0.0, 1.0) * gh;
            self.draw_bar.color = vec4(0.88, 0.65, 0.28, 0.9);
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(x, base - m2p), size: dvec2(bw * 0.8, m2p.max(1.0)) });
        }
        // (3) the last ~5 s frame by frame, newest right, one tick per display frame
        let colors = [
            (r::FRAME_NEW, "new", vec4(0.3, 0.45, 0.35, 0.7), 0.4),
            (r::FRAME_REPEAT, "repeat", vec4(1.0, 0.9, 0.1, 1.0), 0.75),
            (r::FRAME_SKIP, "skip", vec4(1.0, 0.25, 0.2, 1.0), 0.75),
            (r::FRAME_ODD, "odd", vec4(1.0, 0.05, 0.05, 1.0), 1.0),
            (r::FRAME_LATE, "late", vec4(0.75, 0.3, 1.0, 1.0), 1.0),
            (r::FRAME_BLANK, "blank", vec4(1.0, 1.0, 1.0, 1.0), 1.0),
        ];
        y = base + 8.0;
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, y), "Each display frame, last seconds:");
        y += 13.0;
        // the legend: a swatch and a word per code
        let mut lx = rect.pos.x;
        for (_, name, color, _) in colors {
            self.draw_bar.color = color;
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(lx, y + 2.0), size: dvec2(7.0, 7.0) });
            self.draw_text.draw_abs(cx, dvec2(lx + 10.0, y), name);
            lx += 14.0 + name.len() as f64 * 5.0 + 8.0;
        }
        y += 14.0;
        let ticks = width as usize;
        let frames: Vec<u8> = {
            let mut all: Vec<u8> = Vec::new();
            for rep in reports.iter().rev().take(5).rev() {
                all.extend(r::frames(rep));
            }
            let n = all.len().saturating_sub(ticks);
            all.split_off(n)
        };
        let (strip_y, strip_h) = (y, 16.0);
        let sx = x0 + width - frames.len() as f64;
        let mut counts = [0u32; 7];
        for (k, c) in frames.iter().enumerate() {
            counts[(*c as usize).min(6)] += 1;
            let (color, h) = colors.iter().find(|e| e.0 == *c).map_or((vec4(0.2, 0.2, 0.2, 0.5), 0.2), |e| (e.2, e.3));
            self.draw_bar.color = color;
            self.draw_bar.draw_abs(cx, Rect { pos: dvec2(sx + k as f64, strip_y + strip_h * (1.0 - h)), size: dvec2(1.0, strip_h * h) });
        }
        let secs = (frames.len() as f64 / full).max(1.0);
        let per_s = |c: u8| counts[c as usize] as f64 / secs;
        let line = if frames.is_empty() {
            "per frame: the headset sends no frame codes".to_string()
        } else {
            format!("last {:.0} s per s: repeats {:.1} · skips {:.1} · odd {:.1} · late {:.1} · blank {:.1}", secs, per_s(r::FRAME_REPEAT), per_s(r::FRAME_SKIP), per_s(r::FRAME_ODD), per_s(r::FRAME_LATE), per_s(r::FRAME_BLANK))
        };
        self.draw_text.draw_abs(cx, dvec2(rect.pos.x, strip_y + strip_h + 4.0), &line);
    }
}

/// Each paired device has its own switch and Forget button.
#[derive(Script, ScriptHook, Widget)]
pub struct XrPairedDevices {
    #[deref]
    view: View,
    #[rust]
    rows: Vec<WidgetRef>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq)]
struct DevicePoint(String);

#[cfg(not(target_arch = "wasm32"))]
impl XrPairedDevices {
    fn set_devices(&mut self, cx: &mut Cx, devices: &[XrDevice]) {
        let list = self.view.child_by_path(ids!(viewer_rows));
        let Some(mut list) = list.borrow_mut::<FlatList>() else { return };
        self.rows.clear();
        for device in devices {
            let Some(row) = list.item(cx, LiveId::from_str(&device.point_hex), live_id!(Row)) else { continue };
            Self::bind_row(cx, &row, device);
            self.rows.push(row);
        }
        list.items.retain_visible();
        drop(list);
        self.view.set_visible(cx, !devices.is_empty());
        self.view.redraw(cx);
    }

    fn bind_row(cx: &mut Cx, row: &WidgetRef, device: &XrDevice) {
        let name = row.child_by_path(ids!(viewer_name)).as_label();
        let mut switch = row.child_by_path(ids!(show_on));
        if switch.action_data().is_none() || name.text() != device.name {
            name.set_text(cx, &device.name);
            let label = format!("Show on {}", device.name);
            cx.with_vm(|vm| {
                let source = switch.script_source();
                let script = script! { __script_source__{a11y: {role: "switch" label: #(label)}} };
                let value = vm.eval_with_source(script, source);
                switch.script_apply(vm, &Apply::New, &mut Scope::empty(), value);
            });
            switch.set_action_data(DevicePoint(device.point_hex.clone()));
            row.child_by_path(ids!(forget)).set_action_data(DevicePoint(device.point_hex.clone()));
        }
        let kind = match device.kind {
            Some(XrDeviceKind::Headset) => "Quest",
            Some(XrDeviceKind::Handheld) => {
                let name = device.name.to_ascii_lowercase();
                if name.contains("ipad") {
                    "iPad"
                } else if name.contains("iphone") {
                    "iPhone"
                } else {
                    "Handheld"
                }
            }
            None => "",
        };
        let label = row.child_by_path(ids!(kind));
        label.set_visible(cx, !kind.is_empty());
        label.as_label().set_text(cx, kind);
        let elsewhere = device.elsewhere.as_deref().map(crate::server::uppercase_first);
        let link = match device.link {
            XrDeviceLink::Streaming => "Streaming",
            XrDeviceLink::Standby => "Standby",
            XrDeviceLink::Offline => elsewhere.as_deref().unwrap_or("Offline"),
        };
        row.child_by_path(ids!(link)).as_label().set_text(cx, link);
        let toggle = switch.as_check_box();
        if toggle.active(cx) != device.on {
            toggle.set_active(cx, device.on, Animate::No);
        }
    }
}

impl Widget for XrPairedDevices {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        while let Some(item) = self.view.draw_walk(cx, scope, walk).step() {
            if item.borrow::<FlatList>().is_some() {
                for row in &self.rows {
                    row.draw_all(cx, scope);
                }
            }
        }
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }
}

/// The caption control (see the module). `app`: the name the settings are kept under.
#[derive(Script, ScriptHook, Widget)]
pub struct XrCaptionButton {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[find]
    #[redraw]
    #[live]
    popover: WidgetRef,
    #[walk]
    walk: Walk,
    #[live]
    app: String,
    /// Whether this process serves XR was looked at (`start`).
    #[rust]
    checked: bool,
    #[rust]
    settings: Option<XrStreamSettings>,
    #[rust]
    auto: XrAuto,
    /// What limits the stream, over the last seconds (`crate::verdict`).
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    verdict: VerdictFilter,
    /// The panel ticks once a second while open or while the server listens.
    #[rust]
    timer: Timer,
    /// The state dot's pulse while streaming and open: a few steps a second on its own timer (the
    /// desktop never renders at the headset's rate for it).
    #[rust]
    pulse_timer: Timer,
    /// The PIN's field shows (in place of its chip).
    #[rust]
    editing_pin: bool,
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    devices: Vec<XrDevice>,
    /// Enabling runs on the server's worker. Open the panel if it listens with no selection.
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    open_on_listen: bool,
    /// A PIN can restart listening before the caption restores the device it turned off.
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    caption_off_device: Option<String>,
    #[rust]
    state: XrLinkState,
    /// The state line (the status label and the switch node's value).
    #[rust]
    status: String,
    /// The pause's change count last seen (the headset's menu button flips it).
    #[cfg(not(target_arch = "wasm32"))]
    #[rust]
    streaming_seen: u32,
}

impl XrCaptionButton {
    /// Installs the server and applies the app's quality, room scan and mirror settings.
    fn start(&mut self, cx: &mut Cx) {
        if self.checked {
            return;
        }
        self.checked = true;
        // the app's XR server (none on the web): headsets find it from now on, unless off
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(server) = XrServer::install(cx, &self.app) else { return };
            let s = XrStreamSettings::load(&self.app);
            s.apply(&self.auto, &server);
            self.streaming_seen = server.streaming_changes();
            self.settings = Some(s);
            self.sync_link(cx);
            self.refresh(cx);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    fn content(&self, path: &[LiveId]) -> WidgetRef {
        self.popover.as_popover().content().child_by_path(path)
    }

    fn open(&self) -> bool {
        self.popover.as_popover().is_open()
    }

    /// The tick runs while it has something to follow.
    fn arm_timer(&mut self, cx: &mut Cx) {
        let want = self.state != XrLinkState::Off || self.open();
        if want && self.timer.is_empty() {
            self.timer = cx.start_interval(1.0);
        } else if !want && !self.timer.is_empty() {
            cx.stop_timer(self.timer);
            self.timer = Timer::empty();
        }
    }

    /// The controls to the settings (when the panel opens and after a change from elsewhere).
    fn show_settings(&self, cx: &mut Cx) {
        let Some(s) = &self.settings else { return };
        #[cfg(not(target_arch = "wasm32"))]
        self.show_devices(cx);
        self.content(ids!(room_scan)).as_check_box().set_active(cx, s.room_scan, Animate::No);
        self.content(ids!(mirror)).as_check_box().set_active(cx, s.mirror, Animate::No);
        self.content(ids!(ground)).as_check_box().set_active(cx, s.ground, Animate::No);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let on = XrServer::get(cx).is_none_or(|s| s.reframe());
            self.content(ids!(reframe)).as_check_box().set_active(cx, on, Animate::No);
        }
        // the dropdowns' first entry is Auto
        let pick = |i: Option<usize>| i.map_or(0, |i| i + 1);
        let bitrate = pick(s.kbps.and_then(|kbps| STREAM_BITRATES_KBPS.iter().position(|k| *k == kbps)));
        self.content(ids!(bitrate)).as_drop_down().set_selected_item(cx, bitrate);
        let fps = STREAM_FPS.iter().position(|h| *h == s.hz).unwrap_or(2);
        self.content(ids!(fps)).as_drop_down().set_selected_item(cx, fps);
        let aa = pick(s.aa.and_then(|aa| STREAM_AA_MODES.iter().position(|m| *m == aa)));
        self.content(ids!(aa)).as_drop_down().set_selected_item(cx, aa);
        let scale = pick(s.render_scale_pct.and_then(|pct| STREAM_RENDER_SCALES.iter().position(|p| *p == pct)));
        self.content(ids!(render_scale)).as_drop_down().set_selected_item(cx, scale);
        let view = STREAM_VIEWS.iter().position(|m| *m == s.view).unwrap_or(0);
        self.content(ids!(view)).as_drop_down().set_selected_item(cx, view);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(p) = XrServer::get(cx).and_then(|s| s.pairing()) {
            self.content(ids!(pin)).as_text_input().set_text(cx, &p.pin);
        }
    }

    /// The state line: off, paused, waiting, or streaming with its rate and latency.
    fn status_line(&self, cx: &mut Cx) -> String {
        match self.state {
            XrLinkState::Off => "Off".to_string(),
            XrLinkState::Paused => "Paused from the device · linked, nothing streamed".to_string(),
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Waiting => match self.devices.iter().find(|d| d.on && d.link == XrDeviceLink::Offline) {
                Some(device) => format!("Waiting · {} is {}", device.name, device.elsewhere.as_deref().unwrap_or("offline")),
                None => "Waiting for a device".to_string(),
            },
            #[cfg(not(target_arch = "wasm32"))]
            XrLinkState::Idle => "Linked · the device is idle (put down, not worn or asleep)".to_string(),
            XrLinkState::Live => {
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(last) = XrServer::get(cx).and_then(|s| s.headset_reports().pop()) {
                    use makepad_desk_link::xr::report as r;
                    let limit = match self.verdict.shown().map(|v| v.stage) {
                        Some(Stage::None) => " · no bottleneck".to_string(),
                        Some(Stage::Waiting) | Some(Stage::Unclear) | None => String::new(),
                        Some(stage) => format!(" · limited by {}", stage.name()),
                    };
                    return format!("Streaming · {:.0} fps · {:.0} ms{limit}", report_value(&last, r::SHOWN), report_value(&last, r::M2P_MS));
                }
                let _ = cx;
                "Streaming".to_string()
            }
        }
    }

    /// The linked device's name and battery status.
    fn headset_chip(&self, cx: &mut Cx) -> String {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use makepad_desk_link::xr::report as r;
            let Some(server) = XrServer::get(cx) else { return String::new() };
            let Some(live) = server.live_headset() else { return String::new() };
            let mut parts = vec![live.name];
            if let Some(last) = server.headset_reports().pop() {
                let pct = report_value(&last, r::BATTERY_PCT);
                if pct >= 0.0 {
                    parts.push(format!("{pct:.0}%{}", if report_value(&last, r::BATTERY_CHARGING) > 0.5 { " charging" } else { "" }));
                }
            }
            parts.push("linked".to_string());
            parts.join(" · ")
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = cx;
            String::new()
        }
    }

    /// The PIN chip shows the typed PIN until a viewer pairs.
    fn pin_chip(&self, cx: &mut Cx) -> String {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(p) = XrServer::get(cx).and_then(|s| s.pairing()).filter(|p| !p.pin.is_empty()) {
            return format!("PIN {}", p.pin);
        }
        let _ = cx;
        "Set PIN".to_string()
    }

    /// The PIN chip or its field (editing: a click on the chip; back on Return, Escape, focus
    /// leaving or five digits).
    fn edit_pin(&mut self, cx: &mut Cx, on: bool) {
        self.editing_pin = on;
        self.content(ids!(pin_tip)).set_visible(cx, !on);
        let field = self.content(ids!(pin));
        field.set_visible(cx, on);
        if on {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(p) = XrServer::get(cx).and_then(|s| s.pairing()) {
                field.as_text_input().set_text(cx, &p.pin);
            }
            field.set_key_focus(cx);
        }
        self.fill(cx);
        self.popover.redraw(cx);
    }

    /// What Auto holds and did last, and what it suggests.
    fn auto_line(&self) -> String {
        let Some(s) = &self.settings else { return String::new() };
        let a = self.auto.values;
        let mut on = Vec::new();
        if s.kbps.is_none() {
            on.push(format!("{} Mbit/s", a.kbps / 1000));
        }
        if s.aa.is_none() {
            on.push(a.aa.name.to_string());
        }
        if s.render_scale_pct.is_none() {
            on.push(format!("{}%", a.render_scale_pct));
        }
        if on.is_empty() {
            return "Auto off".to_string();
        }
        let mut line = format!("Auto {}", on.join(" · "));
        if !self.auto.note.is_empty() {
            line.push_str(&format!("\nlast: {}", self.auto.note));
        }
        if !self.auto.suggestion.is_empty() {
            line.push_str(&format!("\nsuggests: {}", self.auto.suggestion));
        }
        line
    }

    fn change(&mut self, cx: &mut Cx, f: impl FnOnce(&mut XrStreamSettings)) {
        let Some(s) = self.settings.as_mut() else { return };
        f(s);
        s.save(&self.app);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(server) = XrServer::get(cx) {
            s.apply(&self.auto, &server);
            self.streaming_seen = server.streaming_changes();
        }
        self.refresh(cx);
    }

    /// The caption switch restores the remembered device or lets the user choose one.
    pub fn set_streaming(&mut self, cx: &mut Cx, on: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(server) = XrServer::get(cx) {
            if !on {
                if let Some(device) = server.devices().into_iter().find(|d| d.on) {
                    self.caption_off_device = Some(device.point_hex);
                }
            }
            self.open_on_listen = on;
            server.set_enabled(on);
            self.sync_link(cx);
            self.refresh(cx);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, on);
    }

    /// The server listens (the caption's switch node is on).
    fn listening(&self) -> bool {
        self.state != XrLinkState::Off
    }

    /// A device is selected to get the view.
    pub fn streaming(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        { self.devices.iter().any(|d| d.on) }
        #[cfg(target_arch = "wasm32")]
        { false }
    }

    fn settings_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        #[cfg(not(target_arch = "wasm32"))]
        for action in actions.iter().filter_map(|a| a.as_widget_action()) {
            let Some(DevicePoint(point_hex)) = action.data.as_deref().and_then(|d| d.downcast_ref()) else { continue };
            let Some(server) = XrServer::get(cx) else { continue };
            if let CheckBoxAction::Change(on) = action.cast() {
                server.set_device_on(point_hex, on);
                // Keep both switches on their published values until the server signals the change.
                self.show_devices(cx);
            } else if matches!(action.cast(), ButtonAction::Clicked(_)) {
                server.forget_viewer(point_hex);
            }
        }
        if self.content(ids!(resume)).as_button().clicked(actions) {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(server) = XrServer::get(cx) {
                server.set_streaming(true);
            }
            self.refresh(cx);
        }
        if self.content(ids!(pin_chip)).as_button().clicked(actions) {
            self.content(ids!(pin_tip)).as_popover().close(cx);
            self.edit_pin(cx, true);
        }
        let field = self.content(ids!(pin)).as_text_input();
        if self.editing_pin && (field.returned(actions).is_some() || field.escaped(actions) || field.key_focus_lost(actions)) {
            self.edit_pin(cx, false);
        }
        for (toggle, section) in [(ids!(diag_toggle), ids!(diagnostics)), (ids!(raw_toggle), ids!(raw))] {
            let id = self.content(toggle).widget_uid();
            if let Some(XrDisclosureAction::Toggled(open)) = actions.find_widget_action(id).map(|a| a.cast()) {
                self.content(section).set_visible(cx, open);
                self.fill(cx);
                self.popover.redraw(cx);
            }
        }
        if let Some(on) = self.content(ids!(room_scan)).as_check_box().changed(actions) {
            self.change(cx, |s| s.room_scan = on);
        }
        if let Some(on) = self.content(ids!(mirror)).as_check_box().changed(actions) {
            self.change(cx, |s| s.mirror = on);
        }
        if let Some(on) = self.content(ids!(ground)).as_check_box().changed(actions) {
            self.change(cx, |s| s.ground = on);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(on) = self.content(ids!(reframe)).as_check_box().changed(actions) {
            if let Some(server) = XrServer::get(cx) {
                server.set_reframe(on);
                makepad_widgets::log!("xr panel: reframing {}", if on { "on" } else { "off" });
            }
        }
        if let Some(k) = self.content(ids!(bitrate)).as_drop_down().changed(actions) {
            let kbps = k.checked_sub(1).and_then(|k| STREAM_BITRATES_KBPS.get(k).copied());
            self.change(cx, |s| s.kbps = kbps);
        }
        if let Some(k) = self.content(ids!(fps)).as_drop_down().changed(actions) {
            if let Some(hz) = STREAM_FPS.get(k).copied() {
                self.change(cx, |s| s.hz = hz);
            }
        }
        if let Some(k) = self.content(ids!(aa)).as_drop_down().changed(actions) {
            let aa = k.checked_sub(1).and_then(|k| STREAM_AA_MODES.get(k).copied());
            self.change(cx, |s| s.aa = aa);
        }
        if let Some(k) = self.content(ids!(render_scale)).as_drop_down().changed(actions) {
            let pct = k.checked_sub(1).and_then(|k| STREAM_RENDER_SCALES.get(k).copied());
            self.change(cx, |s| s.render_scale_pct = pct);
        }
        if let Some(k) = self.content(ids!(view)).as_drop_down().changed(actions) {
            if let Some(view) = STREAM_VIEWS.get(k).copied() {
                self.change(cx, |s| s.view = view);
            }
        }
        // The server matches a viewer once all five digits have been entered.
        if let Some(text) = self.content(ids!(pin)).as_text_input().changed(actions) {
            let pin: String = text.chars().filter(|c| c.is_ascii_digit()).take(5).collect();
            if pin != text {
                self.content(ids!(pin)).as_text_input().set_text(cx, &pin);
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(server) = XrServer::get(cx) {
                server.set_pin(&pin);
            }
            if pin.len() == 5 {
                self.edit_pin(cx, false);
            } else {
                self.fill(cx);
            }
        }
    }

    /// Reads the published switches and links together for the caption and its rows.
    #[cfg(not(target_arch = "wasm32"))]
    fn sync_link(&mut self, cx: &mut Cx) -> bool {
        let Some(server) = XrServer::get(cx) else { return false };
        let listening = server.enabled();
        let devices = server.devices();
        let state = link_state(&server, listening, &devices);
        let rows_changed = self.devices != devices;
        let changed = rows_changed || self.state != state;
        if rows_changed {
            self.devices = devices;
            if self.streaming() || !self.devices.iter().any(|d| Some(&d.point_hex) == self.caption_off_device.as_ref()) {
                self.caption_off_device = None;
            }
            if self.open() {
                self.show_devices(cx);
            }
        }
        self.state = state;
        if changed {
            self.popover.redraw(cx);
        }
        if listening && self.open_on_listen {
            self.open_on_listen = false;
            if self.caption_off_device.is_none() && !self.streaming() && !self.open() {
                self.popover.as_popover().open(cx);
                self.show_settings(cx);
                return true;
            }
        }
        changed
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn show_devices(&self, cx: &mut Cx) {
        if let Some(mut rows) = self.content(ids!(paired_devices)).borrow_mut::<XrPairedDevices>() {
            rows.set_devices(cx, &self.devices);
        }
    }

    fn refresh(&mut self, cx: &mut Cx) {
        if let Some(mut icon) = self.popover.child_by_path(ids!(icon)).borrow_mut::<XrDeviceIcon>() {
            icon.set_state(cx, self.state);
        }
        let status = self.status_line(cx);
        if self.status != status {
            self.status = status;
            self.popover.redraw(cx);
        }
        self.arm_timer(cx);
        if self.open() {
            self.fill(cx);
        }
    }

    /// The open panel's texts and numbers.
    fn fill(&mut self, cx: &mut Cx) {
        if let Some(mut dot) = self.content(ids!(dot)).borrow_mut::<XrStateDot>() {
            let pulse = dot.pulse;
            dot.set(cx, self.state, pulse);
        }
        self.content(ids!(status)).as_label().set_text(cx, &self.status);
        let chip = self.headset_chip(cx);
        self.content(ids!(chip)).set_visible(cx, !chip.is_empty());
        self.content(ids!(chip_text)).as_label().set_text(cx, &chip);
        let pin = self.pin_chip(cx);
        self.content(ids!(pin_chip)).as_button().set_text(cx, &pin);
        self.content(ids!(resume)).set_visible(cx, self.state == XrLinkState::Paused);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let offered = XrServer::get(cx).is_some_and(|s| s.ground_offered());
            self.content(ids!(ground_row)).set_visible(cx, offered);
        }
        let auto = self.auto_line();
        self.content(ids!(auto_note)).as_label().set_text(cx, auto.lines().next().unwrap_or(""));
        if self.content(ids!(diagnostics)).visible() {
            self.fill_diagnostics(cx);
        }
    }

    /// The tiles, the sparkline and (open) the raw stats.
    fn fill_diagnostics(&mut self, cx: &mut Cx) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use makepad_desk_link::xr::report as r;
            let Some(server) = XrServer::get(cx) else { return };
            let reports = server.headset_reports();
            let stats = server.stats();
            let live = server.session_eye().is_some();
            let tiles: [(&[LiveId], String); 5] = match reports.last().filter(|_| live) {
                Some(last) => {
                    let v = |i: usize| report_value(last, i);
                    let display = v(r::DISPLAY).max(1.0);
                    let late = (v(r::REPEATS) + v(r::SKIPPED) + v(r::BLANK)) / display * 100.0;
                    [
                        (ids!(tile_fps), format!("{:.0}/{:.0}", v(r::SHOWN), display)),
                        (ids!(tile_m2p), format!("{:.0}", v(r::M2P_MS))),
                        (ids!(tile_rate), if stats.window > 0 { mbit_text(stats.sent_mbps) } else { "-".to_string() }),
                        (ids!(tile_encode), if stats.window > 0 { format!("{:.1}", stats.encode_ms) } else { "-".to_string() }),
                        (ids!(tile_late), format!("{late:.1}%")),
                    ]
                }
                None => [(ids!(tile_fps), "-".into()), (ids!(tile_m2p), "-".into()), (ids!(tile_rate), "-".into()), (ids!(tile_encode), "-".into()), (ids!(tile_late), "-".into())],
            };
            for (tile, value) in tiles {
                self.content(tile).child_by_path(ids!(value)).as_label().set_text(cx, &value);
            }
            let (line, hint) = match self.verdict.shown().filter(|_| live) {
                Some(v) => (v.line(), if v.hint.is_empty() { String::new() } else { format!("Try: {}", v.hint) }),
                None => (String::new(), String::new()),
            };
            self.content(ids!(verdict)).as_label().set_text(cx, &line);
            self.content(ids!(hint)).as_label().set_text(cx, &hint);
            let split = self.content(ids!(split_stats));
            let report = server.latest_split_stats();
            split.set_visible(cx, report.is_some());
            if let Some(s) = report {
                use makepad_desk_link::xr::SplitStats;
                let state = |bit| if s.flags & bit != 0 { "on" } else { "off" };
                let cadence = if server.half_rate() { "2:1" } else { "1:1" };
                let text = format!("Split XR {} · local GPU {:.1} ms · {} quads · {} meshes · {} shapes\nPer-pixel depth {} · SpaceWarp {} · display to host {cadence}",
                    state(SplitStats::SPLIT_ENABLED), s.local_gpu_us as f64 / 1000.0, s.quad_count, s.mesh_count, s.shape_count,
                    state(SplitStats::REAL_DEPTH_ACTIVE), state(SplitStats::SPACE_WARP_ACTIVE));
                split.as_label().set_text(cx, &text);
            }
            let mean = self.verdict.mean();
            let (bars, m2p) = if live && self.verdict.shown().is_some() { (mean.stage_times(), mean.m2p_rows()) } else { (Vec::new(), Vec::new()) };
            if let Some(mut stages) = self.content(ids!(stages)).borrow_mut::<XrStageBars>() {
                stages.set_bars(cx, bars, mean.budget_ms(), m2p, mean.m2p_ms, mean.lead_ms);
            }
            let points = reports.iter().map(|rep| (report_value(rep, r::SHOWN) / report_value(rep, r::DISPLAY).max(1.0), report_value(rep, r::M2P_MS) / 150.0)).collect();
            if let Some(mut spark) = self.content(ids!(spark)).borrow_mut::<XrSparkline>() {
                spark.set_points(cx, points);
            }
            if self.content(ids!(raw)).visible() {
                let text = format!("{}\n{}", raw_stats_text(&server), self.auto_line());
                self.content(ids!(raw_text)).as_label().set_text(cx, &text);
                self.content(ids!(stats)).redraw(cx);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Once a second: the state, the headset's pause, Auto, the numbers while open.
    fn tick(&mut self, cx: &mut Cx) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(server) = XrServer::get(cx) {
            self.sync_link(cx);
            // The headset's menu button can pause or resume the selected device's stream.
            let changes = server.streaming_changes();
            if changes != self.streaming_seen {
                self.streaming_seen = changes;
                makepad_widgets::log!("xr panel: the device {} the stream", if server.streaming() { "resumed" } else { "paused" });
            }
            match evidence(&server) {
                Some(e) => {
                    self.verdict.push(e);
                }
                None => self.verdict.clear(),
            }
            if let (Some(signals), Some(s)) = (self.auto.signals(&server), self.settings.as_ref()) {
                let s = s.clone();
                if self.auto.step(&signals, |l| s.auto(l), std::time::Instant::now()) {
                    makepad_widgets::log!("xr auto: {}", self.auto.note);
                    s.apply(&self.auto, &server);
                }
            }
        }
        self.refresh(cx);
    }

    /// The panel's size: never wider than the window, and its body (all but the header)
    /// scrolls once taller than the window allows (70% with the diagnostics open).
    fn fit_panel(&mut self, cx: &mut Cx2d) {
        let pass = cx.current_pass_size();
        let width = PANEL_WIDTH.min((pass.x - 24.0).max(240.0));
        let content = self.popover.as_popover().content().as_view();
        if content.borrow().is_some_and(|v| v.walk.width != Size::Fixed(width)) {
            content.set_walk(cx, Walk { width: Size::Fixed(width), height: Size::fit(), ..Walk::default() });
        }
        let header = self.content(ids!(header)).area().rect(cx).size.y + 60.0;
        let diag = self.content(ids!(diagnostics)).visible();
        let cap = if diag { pass.y * 0.7 } else { pass.y - 24.0 } - header;
        let inner = self.content(ids!(inner)).area().rect(cx).size.y;
        let height = if inner > cap && cap > 80.0 { Size::Fixed(cap) } else { Size::fit() };
        let body = self.content(ids!(body)).as_view();
        if body.borrow().is_some_and(|b| b.walk.height != height) {
            body.set_walk(cx, Walk { width: Size::fill(), height, ..Walk::default() });
        }
    }
}

impl Widget for XrCaptionButton {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.start(cx.cx);
        if self.settings.is_none() {
            // no XR served here: the caption shows nothing of it
            return DrawStep::done();
        }
        if self.open() {
            self.fit_panel(cx);
        }
        cx.widget_tree_insert_child(self.uid, live_id!(popover), self.popover.clone());
        self.popover.draw_walk(cx, scope, walk)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.start(cx);
        if self.settings.is_none() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(event, Event::Signal) && self.sync_link(cx) {
            self.refresh(cx);
        }
        if self.timer.is_event(event).is_some() {
            self.tick(cx);
        }
        if self.pulse_timer.is_event(event).is_some() {
            if self.open() && self.state == XrLinkState::Live {
                // a soft pulse every 1.6 s
                let pulse = ((cx.seconds_since_app_start() / 1.6).fract()) as f32;
                if let Some(mut dot) = self.content(ids!(dot)).borrow_mut::<XrStateDot>() {
                    dot.set(cx, XrLinkState::Live, pulse);
                }
            } else {
                cx.stop_timer(self.pulse_timer);
                self.pulse_timer = Timer::empty();
            }
        }
        let actions = cx.capture_actions(|cx| self.popover.handle_event(cx, event, scope));
        if self.popover.as_popover().opened(&actions) {
            self.show_settings(cx);
            self.refresh(cx);
        }
        if self.popover.as_popover().closed(&actions) {
            self.arm_timer(cx);
        }
        self.settings_actions(cx, &actions);
        if self.open() && self.state == XrLinkState::Live && self.pulse_timer.is_empty() {
            self.pulse_timer = cx.start_interval(1.0 / PULSE_HZ);
        }
    }

    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::Switch;
        makepad_platform::a11y::set_string(&mut node.name, "Stream to a device");
        makepad_platform::a11y::set_string(&mut node.value, &self.status);
        node.toggle = if self.listening() { a11y_tree::Toggle::On } else { a11y_tree::Toggle::Off };
        node.actions = a11y_tree::Actions::TOGGLE | a11y_tree::Actions::SELECT | a11y_tree::Actions::SET_VALUE | a11y_tree::Actions::SHOW_MENU | a11y_tree::Actions::FOCUS;
        node.states = a11y_tree::States::FOCUSABLE | a11y_tree::States::HAS_POPUP;
        node.states.set(a11y_tree::States::EXPANDED, self.open());
    }

    fn handle_action(&mut self, cx: &mut Cx, action: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        use a11y_tree::{ActionArg, ActionResult, Actions as A};
        if self.settings.is_none() {
            return ActionResult::Disabled;
        }
        let on = if action.action == A::TOGGLE {
            !self.listening()
        } else if action.action == A::SELECT {
            true
        } else if action.action == A::SET_VALUE {
            match &action.arg {
                ActionArg::Number(v) => *v != 0.0,
                ActionArg::Text(t) => match t.trim().to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    _ => return ActionResult::Unsupported,
                },
                _ => return ActionResult::Unsupported,
            }
        } else if action.action == A::SHOW_MENU {
            self.popover.as_popover().open(cx);
            self.show_settings(cx);
            self.refresh(cx);
            return ActionResult::Handled;
        } else {
            return ActionResult::Unhandled;
        };
        self.set_streaming(cx, on);
        self.popover.redraw(cx);
        ActionResult::Handled
    }
}
