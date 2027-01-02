//! LiveAnnotate — Shift+F10 in-window on-UI annotation overlay and click-to-open
//! AI status & steering popover anchored under the top-right JIT orb.
//!
//! Works in every Makepad app under development without any per-app wiring:
//! [`crate::window::Window`] holds it alongside [`crate::screen_cap::ScreenCap`] while its
//! developer tools are on ([`crate::window::WindowDevTools`]), and builds it on first use.
//!
//! - Zero idle overhead: when closed and the AI popover is closed, no draw calls
//!   are emitted, no pointer/key events are intercepted, and no UI timers or
//!   `next_frame` ticks are requested.
//! - Pressing `Shift+F10` captures a clean frame of the live window via
//!   [`Cx::capture_next_frame`] before painting the translucent annotation
//!   overlay, letting the user draw numbered amber boxes (`#1`, `#2`, ...),
//!   enter per-box comments and an overall note, and choose:
//!   1. **Live edit** (`mode: "live_edit"`, `Cmd/Ctrl+Enter`) — burns crisp
//!      amber outlines, dark contrast halos, and 5x7 bitmap-digit badges (`#1`,
//!      `#2`, ...) onto the captured PNG on a background worker thread and
//!      atomically writes `<id>.png` and `<id>.json` into the live-edits
//!      directory (`MAKEPAD_LIVE_EDITS_DIR`, else `<repo_screencap_dir>/live-edits`,
//!      writable inside Seatbelt-confined apps).
//!   2. **Design prototype** (`mode: "prototype"`) — writes the exact same
//!      burned-in numbered-box package with `mode: "prototype"` so the host
//!      design listener can synthesize a design prototype.
//!   3. **File issue** — burns the same numbered boxes onto the captured PNG
//!      and hands the annotated still + formatted notes to
//!      [`crate::screen_cap::ScreenCap`]'s existing `report` taker flow.
//! - Click-to-open AI status & steering popover: the host runner renders a
//!   glittering AI star directly in the top-right JIT orb slot and lets clicks
//!   pass through to the exact `24x24` corner hit target here. Clicking that
//!   star toggles a sleek right-aligned dark-glass popover showing the live
//!   task list and legacy progress details. Selecting a task targets the next
//!   steering note (`ST-<at_ms>.json`), and its × sends `CA-<at_ms>.json`.

use crate::{
    button::{ButtonWidgetExt, ButtonWidgetRefExt},
    label::{LabelWidgetExt, LabelWidgetRefExt},
    makepad_derive_widget::*,
    makepad_draw::*,
    makepad_micro_serde::{DeJson, DeJsonErr, DeJsonState, JsonValue, SerJson},
    text_input::TextInputWidgetExt,
    view::{View, ViewWidgetExt, ViewWidgetRefExt},
    widget::*,
    widget_tree::{live_id_token, CxWidgetExt},
};
use makepad_platform::screen_capture::FrameCapture;
use makepad_platform::thread::{TaskHandle, ThreadOptions};
use makepad_platform::SignalToUI;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    set_type_default() do #(DrawAnnotateBox::script_shader(vm)) {
        ..mod.draw.DrawQuad
        fill_color: #x00000000
        border_color: #xf5a524ff
        border_width: 2.0
        border_radius: 4.0

        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            let bw = self.border_width
            let inset = bw * 0.5
            let w = max(self.rect_size.x - bw, 1.0)
            let h = max(self.rect_size.y - bw, 1.0)
            let r = clamp(self.border_radius, 0.0, min(w, h) * 0.5)
            sdf.box(inset, inset, w, h, r)
            sdf.fill_keep(self.fill_color)
            if bw > 0.01 {
                sdf.stroke(self.border_color, bw)
            }
            return sdf.result
        }
    }

    set_type_default() do #(DrawAiStar::script_shader(vm)) {
        ..mod.draw.DrawColor
        color: #xf5b841ff

        pixel: fn() {
            let d = (self.pos - vec2(0.5, 0.5)) * self.rect_size
            let u = abs(d)
            let q = vec2(max(u.x, u.y), min(u.x, u.y))
            let sr = min(self.rect_size.x, self.rect_size.y) * 0.42
            let sd_arc = sr - length(q - vec2(sr, sr))
            let sd_tip = length(q - vec2(sr, 0.0))
            let star_d = (if q.x <= sr { sd_arc } else { sd_tip }) - 0.25
            let fill = clamp(0.5 - star_d * 1.8, 0.0, 1.0)
            let r = length(d)
            let edge_fade = clamp((min(self.rect_size.x, self.rect_size.y) * 0.5 - r) * 0.6, 0.0, 1.0)
            let glow = exp(-max(star_d, 0.0) * 0.8) * 0.42 * edge_fade
            let core = clamp((sr * 0.42 - r) / max(sr * 0.42, 0.01), 0.0, 1.0)
            let lit = mix(self.color.rgb, vec3(1.0, 0.97, 0.86), core * core * 0.72)
            let out_rgb = self.color.rgb * glow * (1.0 - fill) + lit * fill
            let out_a = clamp(fill + glow * (1.0 - fill), 0.0, 1.0) * self.color.a
            return vec4(out_rgb * self.color.a, out_a)
        }
    }

    let TaskRow = RoundedView {
        visible: false
        width: Fill height: Fit
        flow: Right align: Align{y: 0.5}
        spacing: 7 padding: Inset{left: 7 right: 4 top: 3 bottom: 3}
        cursor: MouseCursor.Hand
        grab_key_focus: false
        draw_bg +: {color: #xf5b8411a border_color: #xf5b84155 border_size: 1.0 border_radius: 5.0}
        task_dot := Label {padding: 0 text: "●" draw_text +: {text_style: theme.font_regular{font_size: 8}}}
        task_copy := View {
            width: Fill height: Fit flow: Down
            task_title := Label {
                width: Fill height: Fit padding: 0 max_lines: 1 text_overflow: TextOverflow.Ellipsis
                draw_text +: {color: #xe6ebf5ff text_style: theme.font_bold{font_size: 10.5}}
            }
            task_detail := Label {
                width: Fill height: Fit padding: 0 max_lines: 1 text_overflow: TextOverflow.Ellipsis
                draw_text +: {color: #x9aa5b8ff text_style: theme.font_regular{font_size: 9.5}}
            }
        }
        task_cancel := ButtonFlat {
            text: "×" margin: Inset{} padding: Inset{left: 7 right: 7 top: 2 bottom: 2}
        }
    }

    mod.widgets.LiveAnnotateBase = #(LiveAnnotate::register_widget(vm))

    mod.widgets.LiveAnnotate = set_type_default() do mod.widgets.LiveAnnotateBase {
        width: 0
        height: 0

        draw_badge_text +: {
            color: #x121317ff
            text_style: theme.font_bold{font_size: 11}
        }
        draw_hint_text +: {
            color: #xf2f5faff
            text_style: theme.font_regular{font_size: 12}
        }
        draw_pill_text +: {
            color: #xf4f6faff
            text_style: theme.font_bold{font_size: 10.5}
        }

        toolbar := RoundedView {
            width: Fill
            height: Fit
            flow: Down
            spacing: 8
            padding: Inset{top: 10, right: 12, bottom: 10, left: 12}
            draw_bg +: {
                color: #x151820f2
                border_size: 1.0
                border_color: #xffffff26
                border_radius: 10.0
            }

            pin_row := View {
                visible: false
                width: Fill
                height: Fit
                flow: Right
                align: Align{y: 0.5}
                spacing: 8

                pin_badge := RoundedView {
                    width: Fit
                    height: Fit
                    padding: Inset{top: 4, right: 8, bottom: 4, left: 8}
                    draw_bg +: {
                        color: #xf5a524ff
                        border_radius: 5.0
                    }
                    pin_badge_label := Label {
                        text: "#1"
                        draw_text +: {
                            color: #x121317ff
                            text_style: theme.font_bold{font_size: 11}
                        }
                    }
                }

                pin_prev := ButtonFlat {
                    visible: false
                    text: "<"
                    margin: Inset{}
                    padding: Inset{top: 4, right: 8, bottom: 4, left: 8}
                }

                pin_next := ButtonFlat {
                    visible: false
                    text: ">"
                    margin: Inset{}
                    padding: Inset{top: 4, right: 8, bottom: 4, left: 8}
                }

                pin_comment := TextInputFlat {
                    width: Fill
                    height: Fit
                    margin: Inset{}
                    empty_text: "Comment for #1..."
                }

                pin_delete := ButtonFlat {
                    text: "\u{d7}"
                    margin: Inset{}
                    padding: Inset{top: 4, right: 8, bottom: 4, left: 8}
                }
            }

            action_row := View {
                width: Fill
                height: Fit
                flow: Right
                align: Align{y: 0.5}
                spacing: 8

                general_note := TextInputFlat {
                    width: Fill
                    height: Fit
                    margin: Inset{}
                    empty_text: "Describe the change or issue (or draw boxes above)..."
                }

                live_edit_btn := ButtonPrimary {
                    text: "Live edit"
                    margin: Inset{}
                    draw_bg +: {
                        color: #xf5a524ff
                        color_default: #xf5a524ff
                        color_hover: #xffb53eff
                        color_down: #xe09014ff
                        color_focus: #xf5a524ff
                        border_color: #xf5a524ff
                        border_color_hover: #xffb53eff
                        border_color_down: #xe09014ff
                    }
                    draw_text +: {
                        color: #x121317ff
                        color_hover: #x121317ff
                        color_down: #x121317ff
                        color_focus: #x121317ff
                    }
                }

                prototype_btn := ButtonFlat {
                    text: "Design prototype"
                    margin: Inset{}
                    draw_bg +: {
                        color: #x12263aff
                        color_default: #x12263aff
                        color_hover: #x1a3754ff
                        color_down: #x0e1f30ff
                        color_focus: #x1a3754ff
                        border_color: #x38bdf888
                        border_color_hover: #x38bdf8cc
                        border_color_down: #x38bdf8ff
                        border_color_focus: #x38bdf8ff
                    }
                    draw_text +: {
                        color: #xe0f2feff
                        color_hover: #xf0f9ffff
                        color_down: #xbae6fdff
                        color_focus: #xf0f9ffff
                    }
                }

                file_issue_btn := ButtonFlat {
                    text: "File issue"
                    margin: Inset{}
                }

                clear_btn := ButtonFlat {
                    visible: false
                    text: "Clear"
                    margin: Inset{}
                }

                cancel_btn := ButtonFlat {
                    text: "Cancel"
                    margin: Inset{}
                }
            }
        }

        ai_popover := RoundedView {
            width: Fill
            height: Fit
            flow: Down
            spacing: 8
            padding: Inset{top: 10, right: 12, bottom: 10, left: 12}
            draw_bg +: {
                color: #x161a22f2
                border_size: 1.0
                border_color: #xd69b3a88
                border_radius: 10.0
            }

            popover_header := View {
                width: Fill
                height: Fit
                flow: Right
                align: Align{y: 0.5}
                spacing: 6

                popover_star_slot := View {
                    width: 14
                    height: 14
                }

                popover_title := Label {
                    text: "AI Working"
                    draw_text +: {
                        color: #xf4f6faff
                        text_style: theme.font_bold{font_size: 11.5}
                    }
                }

                popover_elapsed := Label {
                    text: ""
                    draw_text +: {
                        color: #x9aa5b8ff
                        text_style: theme.font_regular{font_size: 10.5}
                    }
                }

                popover_spacer := View {
                    width: Fill
                    height: 1
                }

                popover_close := ButtonFlat {
                    text: "\u{d7}"
                    margin: Inset{}
                    padding: Inset{top: 2, right: 7, bottom: 2, left: 7}
                }
            }

            popover_note := Label {
                width: Fill
                height: Fit
                text: ""
                draw_text +: {
                    color: #xe6ebf5ff
                    text_style: theme.font_regular{font_size: 11.0}
                }
            }

            task_list := View {
                width: Fill height: Fit flow: Down spacing: 1
                task0 := TaskRow{}
                task1 := TaskRow{}
                task2 := TaskRow{}
                task3 := TaskRow{}
                task4 := TaskRow{}
                task5 := TaskRow{}
            }

            popover_feedback := Label {
                visible: false
                width: Fill
                height: Fit
                text: "Steering sent \u{2713}"
                draw_text +: {
                    color: #x34d399ff
                    text_style: theme.font_bold{font_size: 10.5}
                }
            }

            steer_row := View {
                width: Fill
                height: Fit
                flow: Right
                align: Align{y: 0.5}
                spacing: 6

                steer_input := TextInputFlat {
                    width: Fill
                    height: Fit
                    margin: Inset{}
                    empty_text: "Send extra steering... (Enter)"
                }

                steer_send_btn := ButtonPrimary {
                    text: "Send"
                    margin: Inset{}
                    padding: Inset{top: 5, right: 10, bottom: 5, left: 10}
                    draw_bg +: {
                        color: #xf5b841ff
                        color_default: #xf5b841ff
                        color_hover: #xffc759ff
                        color_down: #xe0a22aff
                        color_focus: #xf5b841ff
                        border_color: #xf5b841ff
                        border_color_hover: #xffc759ff
                        border_color_down: #xe0a22aff
                    }
                    draw_text +: {
                        color: #x121317ff
                        color_hover: #x121317ff
                        color_down: #x121317ff
                        color_focus: #x121317ff
                    }
                }
            }
        }
    }
}

/// Environment variable overriding the default live-edits output directory
/// (used by tests and custom runners for complete isolation).
pub const LIVE_EDITS_DIR_ENV: &str = "MAKEPAD_LIVE_EDITS_DIR";
/// Environment variable set by the host runner with the active Cargo package name.
const APP_PACKAGE_ENV: &str = "MAKEPAD_APP_PACKAGE";
/// Environment variable optionally set with the host window's app title.
const APP_TITLE_ENV: &str = "MAKEPAD_APP_TITLE";

/// Mode identifier for a direct live edit request (`LiveEditPackage::mode`).
pub const LIVE_EDIT_MODE_LIVE_EDIT: &str = "live_edit";
/// Mode identifier for a design prototype request (`LiveEditPackage::mode`).
pub const LIVE_EDIT_MODE_PROTOTYPE: &str = "prototype";
/// Mode identifier for an implementation status update (`LiveEditStatus::mode`).
pub const LIVE_EDIT_MODE_IMPLEMENT: &str = "implement";
/// Mode identifier for an inline steering note (`SteeringPackage::mode`).
pub const LIVE_EDIT_MODE_STEER: &str = "steer";

/// Minimum pointer drag distance (in window layout points) to create a dragged
/// rectangle instead of a compact click pin box.
const DRAG_THRESHOLD_PT: f64 = 5.0;
/// Default side length of a click-placed marker box in window layout points.
const CLICK_PIN_SIZE_PT: f64 = 32.0;
/// Maximum number of annotation pins per capture.
const MAX_PINS: usize = 32;
/// Maximum number of short-form detail bullets kept from `app-<slug>.status.json`.
const TASK_ROWS: [&[LiveId]; 6] = [
    ids!(task0), ids!(task1), ids!(task2), ids!(task3), ids!(task4), ids!(task5),
];
const MAX_STATUS_DETAILS: usize = TASK_ROWS.len();
/// How long a fresh `"done"` status stays active (matching host runner AI star).
pub const DONE_DISPLAY_SECS: f64 = 6.0;
/// How long a fresh `"failed"`/`"error"` status stays active (matching host runner AI star).
pub const ERROR_DISPLAY_SECS: f64 = 8.0;
/// Safety ceiling on how long an active `"working"` status remains valid (30 min).
pub const WORKING_TIMEOUT_SECS: f64 = 1800.0;
/// Lightweight background `stat` cadence for `app-<slug>.status.json`.
const APP_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Elapsed-counter / feedback refresh cadence ONLY while the AI popover is open.
const POPOVER_TICK_SECS: f64 = 1.0;
/// How long `"Steering sent ✓"` remains visible after submitting a steering note.
const STEER_FEEDBACK_SECS: f64 = 2.0;
/// Default width (pt) of the right-aligned AI status & steering popover card.
const POPOVER_WIDTH_PT: f64 = 380.0;

/// Top-right JIT orb geometry constants (matching `tools/run/boot/src/ring.rs::Ring::place`).
const STAR_RING_DIAMETER_PT: f64 = 14.0;
const STAR_BADGE_SIDE_PT: f64 = 24.0;
const STAR_EDGE_INSET_PT: f64 = 12.0;
const STAR_BUTTON_GAP_PT: f64 = 8.0;
const DEFAULT_CAPTION_HEIGHT_PT: f64 = 28.0;

/// RGBA color constants for burn-in and overlay chrome.
const AMBER_RGBA: [u8; 4] = [0xF5, 0xA5, 0x24, 0xFF];
const AMBER_WASH_RGBA: [u8; 4] = [0xF5, 0xA5, 0x24, 0x24];
const DARK_HALO_RGBA: [u8; 4] = [0x14, 0x16, 0x1B, 0xDC];
const DARK_INK_RGBA: [u8; 4] = [0x12, 0x13, 0x17, 0xFF];

const AMBER_VEC4: Vec4f = Vec4f { x: 0.961, y: 0.647, z: 0.141, w: 1.0 };
const AMBER_GOLD_VEC4: Vec4f = Vec4f { x: 0.961, y: 0.722, z: 0.255, w: 1.0 };
const AMBER_WASH_VEC4: Vec4f = Vec4f { x: 0.961, y: 0.647, z: 0.141, w: 0.12 };
const AMBER_FRAME_BORDER_VEC4: Vec4f = Vec4f { x: 0.961, y: 0.647, z: 0.141, w: 0.251 };
const OVERLAY_TINT_VEC4: Vec4f = Vec4f { x: 0.04, y: 0.05, z: 0.07, w: 0.16 };
const CORAL_VEC4: Vec4f = Vec4f { x: 1.0, y: 0.420, z: 0.290, w: 1.0 };
const CORAL_WASH_VEC4: Vec4f = Vec4f { x: 1.0, y: 0.420, z: 0.290, w: 0.16 };
const GREEN_VEC4: Vec4f = Vec4f { x: 0.204, y: 0.827, z: 0.600, w: 1.0 };
const ERROR_VEC4: Vec4f = Vec4f { x: 0.973, y: 0.443, z: 0.443, w: 1.0 };
const DARK_PILL_BG_VEC4: Vec4f = Vec4f { x: 0.078, y: 0.090, z: 0.125, w: 0.94 };
const DARK_CHIP_BG_VEC4: Vec4f = Vec4f { x: 0.10, y: 0.11, z: 0.15, w: 0.94 };

static LAST_EDIT_ID_MS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Shaders
// ---------------------------------------------------------------------------

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawAnnotateBox {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub fill_color: Vec4f,
    #[live]
    pub border_color: Vec4f,
    #[live]
    pub border_width: f32,
    #[live]
    pub border_radius: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawAiStar {
    #[deref]
    draw_super: DrawColor,
}

// ---------------------------------------------------------------------------
// Schema & disk persistence
// ---------------------------------------------------------------------------

/// Requested workflow mode for a live-edit package, steering note, or status update.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LiveEditMode {
    #[default]
    LiveEdit,
    Prototype,
    Implement,
    Steer,
}

impl LiveEditMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveEdit => LIVE_EDIT_MODE_LIVE_EDIT,
            Self::Prototype => LIVE_EDIT_MODE_PROTOTYPE,
            Self::Implement => LIVE_EDIT_MODE_IMPLEMENT,
            Self::Steer => LIVE_EDIT_MODE_STEER,
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "prototype" => Self::Prototype,
            "implement" => Self::Implement,
            "steer" => Self::Steer,
            _ => Self::LiveEdit,
        }
    }
}

/// One numbered annotation box in window layout coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveAnnotationItem {
    pub num: u32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub widget_path: String,
    pub widget_text: String,
    pub comment: String,
}

/// Structured live-edit package written to `<live-edits>/<id>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveEditPackage {
    pub id: String,
    pub app: String,
    pub pid: u32,
    pub window_title: String,
    pub source: String,
    /// Action mode (`"live_edit"` default, `"prototype"` for a design prototype request).
    pub mode: String,
    pub from_member: Option<String>,
    pub session_id: Option<String>,
    pub note: String,
    pub image_png: String,
    pub annotations: Vec<LiveAnnotationItem>,
    pub at_ms: u64,
}

#[derive(DeJson)]
struct LiveAnnotationItemWire {
    num: Option<u32>,
    x: Option<f64>,
    y: Option<f64>,
    w: Option<f64>,
    h: Option<f64>,
    widget_path: Option<String>,
    widget_text: Option<String>,
    comment: Option<String>,
}

#[derive(DeJson)]
struct LiveEditPackageWire {
    id: Option<String>,
    app: Option<String>,
    pid: Option<u32>,
    window_title: Option<String>,
    source: Option<String>,
    mode: Option<String>,
    from_member: Option<String>,
    session_id: Option<String>,
    note: Option<String>,
    image_png: Option<String>,
    annotations: Option<Vec<LiveAnnotationItemWire>>,
    at_ms: Option<u64>,
}

impl LiveEditPackage {
    /// Effective normalized mode string (defaults to `"live_edit"` when empty).
    pub fn normalized_mode(&self) -> &str {
        let trimmed = self.mode.trim();
        if trimmed.is_empty() {
            LIVE_EDIT_MODE_LIVE_EDIT
        } else {
            trimmed
        }
    }

    /// Serialize to the exact shared live-edit wire/disk JSON schema, always
    /// emitting `"mode"` (defaulting empty to `"live_edit"`) and explicit
    /// `null` for `from_member` and `session_id` when unset.
    pub fn to_json(&self) -> String {
        let opt_str = |v: &Option<String>| match v {
            Some(s) => s.serialize_json(),
            None => "null".to_string(),
        };
        let clean_f64 = |v: f64| if v.is_finite() { v } else { 0.0 };
        let mut anns = String::from("[");
        for (idx, a) in self.annotations.iter().enumerate() {
            if idx > 0 {
                anns.push(',');
            }
            anns.push_str(&format!(
                "{{\"num\":{},\"x\":{:.2},\"y\":{:.2},\"w\":{:.2},\"h\":{:.2},\"widget_path\":{},\"widget_text\":{},\"comment\":{}}}",
                a.num,
                clean_f64(a.x),
                clean_f64(a.y),
                clean_f64(a.w),
                clean_f64(a.h),
                a.widget_path.serialize_json(),
                a.widget_text.serialize_json(),
                a.comment.serialize_json(),
            ));
        }
        anns.push(']');
        format!(
            "{{\"id\":{},\"app\":{},\"pid\":{},\"window_title\":{},\"source\":{},\"mode\":{},\"from_member\":{},\"session_id\":{},\"note\":{},\"image_png\":{},\"annotations\":{},\"at_ms\":{}}}\n",
            self.id.serialize_json(),
            self.app.serialize_json(),
            self.pid,
            self.window_title.serialize_json(),
            self.source.serialize_json(),
            self.normalized_mode().to_string().serialize_json(),
            opt_str(&self.from_member),
            opt_str(&self.session_id),
            self.note.serialize_json(),
            self.image_png.serialize_json(),
            anns,
            self.at_ms,
        )
    }

    /// Backwards-compatible JSON deserialization: when `"mode"` is omitted or
    /// empty, defaults cleanly to `"live_edit"`.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let wire = LiveEditPackageWire::deserialize_json(text)
            .map_err(|err| format!("invalid live-edit json: {err:?}"))?;
        let mode = wire
            .mode
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| LIVE_EDIT_MODE_LIVE_EDIT.to_string());
        let annotations = wire
            .annotations
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(idx, a)| LiveAnnotationItem {
                num: a.num.unwrap_or((idx + 1) as u32),
                x: a.x.unwrap_or(0.0),
                y: a.y.unwrap_or(0.0),
                w: a.w.unwrap_or(0.0),
                h: a.h.unwrap_or(0.0),
                widget_path: a.widget_path.unwrap_or_default(),
                widget_text: a.widget_text.unwrap_or_default(),
                comment: a.comment.unwrap_or_default(),
            })
            .collect();
        Ok(Self {
            id: wire.id.unwrap_or_default(),
            app: wire.app.unwrap_or_default(),
            pid: wire.pid.unwrap_or(0),
            window_title: wire.window_title.unwrap_or_default(),
            source: wire.source.unwrap_or_else(|| "local".to_string()),
            mode,
            from_member: wire.from_member,
            session_id: wire.session_id,
            note: wire.note.unwrap_or_default(),
            image_png: wire.image_png.unwrap_or_default(),
            annotations,
            at_ms: wire.at_ms.unwrap_or(0),
        })
    }
}

/// Directory where live-edit packages (`<id>.json`, `<id>.png`, `<id>.status.json`,
/// and `app-<slug>.status.json`) live.
///
/// Resolution order:
/// 1. `MAKEPAD_LIVE_EDITS_DIR` (if set and non-empty — enables isolated tests)
/// 2. `<repo_screencap_dir>/live-edits` (writable inside Seatbelt-confined apps
///    without opening `~/.makepad/devhub/`)
pub fn live_edits_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(LIVE_EDITS_DIR_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    crate::screen_cap::repo_screencap_dir().join("live-edits")
}

/// Normalize an application name into a safe filename slug for `app-<slug>.status.json`.
pub fn sanitize_app_slug(app_name: &str) -> String {
    let mut out = String::with_capacity(app_name.len());
    let mut last_sep = false;
    for ch in app_name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        } else if ch == '-' || ch == '_' {
            if !out.is_empty() && !last_sep {
                out.push(ch);
                last_sep = true;
            }
        } else if !out.is_empty() && !last_sep {
            out.push('-');
            last_sep = true;
        }
    }
    while out.ends_with(['-', '_']) {
        out.pop();
    }
    if out.is_empty() {
        "app".to_string()
    } else {
        out
    }
}

/// Path to the per-app progress status file (`app-<slug>.status.json`) inside `dir`.
pub fn app_status_path(dir: &Path, app_name: &str) -> PathBuf {
    dir.join(format!("app-{}.status.json", sanitize_app_slug(app_name)))
}

/// Current Unix epoch time in milliseconds.
pub(crate) fn unix_now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (Cx::time_now() * 1000.0).max(0.0) as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

/// Generate a strictly unique live-edit id (`LE-<epoch_ms>`) and its timestamp.
pub fn next_live_edit_id() -> (String, u64) {
    let next = next_monotonic_ms();
    (format!("LE-{next}"), next)
}

/// Generate a strictly unique steering id (`ST-<epoch_ms>`) and its timestamp.
pub fn next_steer_id() -> (String, u64) {
    let next = next_monotonic_ms();
    (format!("ST-{next}"), next)
}

fn next_monotonic_ms() -> u64 {
    let now = unix_now_ms().max(1);
    let mut prev = LAST_EDIT_ID_MS.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST_EDIT_ID_MS.compare_exchange_weak(prev, next, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

/// Structured inline steering note written to `<live-edits>/ST-<at_ms>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteeringPackage {
    pub id: String,
    pub app: String,
    pub window_title: String,
    pub source: String,
    pub mode: String,
    pub target_id: Option<String>,
    pub target_title: Option<String>,
    pub note: String,
    pub at_ms: u64,
}

#[derive(DeJson)]
struct SteeringPackageWire {
    id: Option<String>,
    app: Option<String>,
    window_title: Option<String>,
    source: Option<String>,
    mode: Option<String>,
    target_id: Option<String>,
    target_title: Option<String>,
    note: Option<String>,
    #[allow(dead_code)]
    annotations: Option<Vec<LiveAnnotationItemWire>>,
    at_ms: Option<u64>,
}

impl SteeringPackage {
    pub fn to_json(&self) -> String {
        let mode = if self.mode.trim().is_empty() {
            LIVE_EDIT_MODE_STEER
        } else {
            self.mode.trim()
        };
        let payload = if mode == "cancel" {
            String::new()
        } else {
            format!(",\"note\":{},\"annotations\":[]", self.note.serialize_json())
        };
        format!(
            "{{\"id\":{},\"app\":{},\"window_title\":{},\"source\":{},\"mode\":{},\"target_id\":{},\"target_title\":{}{payload},\"at_ms\":{}}}\n",
            self.id.serialize_json(),
            self.app.serialize_json(),
            self.window_title.serialize_json(),
            self.source.serialize_json(),
            mode.to_string().serialize_json(),
            self.target_id.serialize_json(),
            self.target_title.serialize_json(),
            self.at_ms,
        )
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let wire = SteeringPackageWire::deserialize_json(text)
            .map_err(|err| format!("invalid steering json: {err:?}"))?;
        let mode = wire
            .mode
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| LIVE_EDIT_MODE_STEER.to_string());
        Ok(Self {
            id: wire.id.unwrap_or_default(),
            app: wire.app.unwrap_or_default(),
            window_title: wire.window_title.unwrap_or_default(),
            source: wire.source.unwrap_or_else(|| "local".to_string()),
            mode,
            target_id: wire.target_id,
            target_title: wire.target_title,
            note: wire.note.unwrap_or_default(),
            at_ms: wire.at_ms.unwrap_or(0),
        })
    }
}

/// Atomically write a steering note (`<dir>/<id>.json`, typically `ST-<at_ms>.json`).
pub fn write_steering_package(dir: &Path, pkg: &SteeringPackage) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
    let json_path = dir.join(format!("{}.json", pkg.id));
    let json = pkg.to_json();
    atomic_write(&json_path, json.as_bytes())?;
    Ok(json_path)
}

/// Atomically write `bytes` to `path` via `<tmp>` -> `sync_data` -> `rename`.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
    }
    let tmp_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!(".{name}.{}.tmp", std::process::id()),
        None => format!(".live-edit.{}.tmp", std::process::id()),
    };
    let tmp = path.with_file_name(tmp_name);
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        file.sync_data()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} -> {}: {err}", tmp.display(), path.display()));
    }
    Ok(())
}

/// Atomically write `<dir>/<id>.png` FIRST, then `<dir>/<id>.json` referencing it.
///
/// Writing and renaming the PNG before the JSON guarantees that any consumer
/// watching `dir` for `.json` files never sees an incomplete or missing image.
pub fn write_live_edit_package(
    dir: &Path,
    pkg: &LiveEditPackage,
    png_bytes: &[u8],
) -> Result<(PathBuf, PathBuf), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
    let png_path = dir.join(format!("{}.png", pkg.id));
    let json_path = dir.join(format!("{}.json", pkg.id));
    atomic_write(&png_path, png_bytes)?;
    let mut final_pkg = pkg.clone();
    final_pkg.image_png = png_path.to_string_lossy().into_owned();
    let json = final_pkg.to_json();
    atomic_write(&json_path, json.as_bytes())?;
    Ok((png_path, json_path))
}

// ---------------------------------------------------------------------------
// AI status schema (`<id>.status.json` & `app-<slug>.status.json`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveEditStatusState {
    Working,
    Done,
    Error,
}

/// Source that produced the currently active AI status snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusSource {
    PerEdit,
    PerApp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEditStatus {
    pub state: LiveEditStatusState,
    pub mode: LiveEditMode,
    pub note: String,
    /// Optional short-form detail bullets (up to 6 compact lines).
    pub details: Vec<String>,
    /// Individual tasks supplied by the agent, identified across snapshots by id.
    pub tasks: Vec<LiveEditTask>,
    pub started_ms: u64,
    pub at_ms: u64,
    pub since_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveEditTaskState {
    Queued,
    Working,
    Cancelling,
    Done,
    Failed,
}

impl LiveEditTaskState {
    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(Self::Queued),
            "working" => Some(Self::Working),
            "cancelling" => Some(Self::Cancelling),
            "done" | "cancelled" | "canceled" => Some(Self::Done),
            "failed" | "error" => Some(Self::Failed),
            _ => None,
        }
    }

    fn active(self) -> bool {
        matches!(self, Self::Working | Self::Queued)
    }

    fn summary(self) -> LiveEditStatusState {
        match self {
            Self::Done => LiveEditStatusState::Done,
            Self::Failed => LiveEditStatusState::Error,
            _ => LiveEditStatusState::Working,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued · waiting for AI",
            Self::Working => "Working",
            Self::Cancelling => "Cancelling...",
            Self::Done => "Done",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEditTask {
    pub id: String,
    pub title: String,
    pub state: LiveEditTaskState,
    pub detail: String,
    pub at_ms: u64,
    pub mode: LiveEditMode,
}

impl LiveEditTask {
    fn queued(pkg: &LiveEditPackage) -> Self {
        let title = std::iter::once(pkg.note.as_str())
            .chain(pkg.annotations.iter().map(|a| a.comment.as_str()))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or(&pkg.id);
        Self {
            id: pkg.id.clone(),
            title: title.to_string(),
            state: LiveEditTaskState::Queued,
            detail: LiveEditTaskState::Queued.label().into(),
            at_ms: pkg.at_ms,
            mode: LiveEditMode::parse(pkg.normalized_mode()),
        }
    }

    fn from_request(id: &str, map: &HashMap<String, JsonValue>) -> Option<Self> {
        if json_map_str(map, "id") != Some(id) {
            return None;
        }
        let at_ms = json_map_u64(map, "at_ms")?;
        let comment = match map.get("annotations") {
            Some(JsonValue::Array(items)) => items.iter().find_map(|v| match v {
                JsonValue::Object(a) => json_map_str(a, "comment").map(str::trim).filter(|s| !s.is_empty()),
                _ => None,
            }),
            _ => None,
        };
        let title = json_map_str(map, "note")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(comment)
            .unwrap_or(id);
        Some(LiveEditTask {
            id: id.into(),
            title: title.into(),
            state: LiveEditTaskState::Queued,
            detail: LiveEditTaskState::Queued.label().into(),
            at_ms,
            mode: LiveEditMode::parse(json_map_str(map, "mode").unwrap_or_default()),
        })
    }

    // Publish the badge before capture/PNG encoding. The request itself still
    // becomes visible to consumers only after its complete PNG has been saved.
    fn publish_submission_status(&self, dir: &Path, app: &str, failed: bool) -> Result<(), String> {
        let (state, detail, at_ms) = if failed {
            ("failed", "Could not save live edit", unix_now_ms())
        } else {
            ("queued", LiveEditTaskState::Queued.label(), self.at_ms)
        };
        let json = format!(
            r#"{{"id":{},"app":{},"mode":"{}","state":"{}","source":"local","title":{},"note":{},"detail":"{}","at_ms":{}}}"#,
            self.id.serialize_json(),
            app.serialize_json(),
            self.mode.as_str(),
            state,
            self.title.serialize_json(),
            self.title.serialize_json(),
            detail,
            at_ms,
        );
        atomic_write(&dir.join(format!("{}.status.json", self.id)), json.as_bytes())
    }

    fn fresh(&self, now: u64) -> bool {
        now.saturating_sub(self.at_ms) < status_lifetime_ms(self.state.summary())
    }

    fn summary(&self) -> LiveEditStatus {
        LiveEditStatus {
            state: self.state.summary(),
            mode: self.mode,
            note: self.title.clone(),
            tasks: Vec::new(),
            details: Vec::new(),
            at_ms: self.at_ms,
            started_ms: self.at_ms,
            since_ms: self.at_ms,
        }
    }
}

fn json_map_str<'a>(map: &'a std::collections::HashMap<String, JsonValue>, key: &str) -> Option<&'a str> {
    match map.get(key)? {
        JsonValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn json_map_u64(map: &std::collections::HashMap<String, JsonValue>, key: &str) -> Option<u64> {
    match map.get(key)? {
        JsonValue::U64(n) => Some(*n),
        JsonValue::I64(n) if *n >= 0 => Some(*n as u64),
        JsonValue::F64(n) if n.is_finite() && *n >= 0.0 => Some(n.round() as u64),
        _ => None,
    }
}

/// Parse `<id>.status.json` or `app-<slug>.status.json`
/// (`{"state":"queued"|"working"|"done"|"failed"|"error"|"idle","mode":...,"note":...,"details":[...],"started_ms":...,"at_ms":...}`),
/// staying 100% backwards- and forward-compatible with extra fields (such as `"app"` or `"id"`),
/// legacy `"since_ms"` snapshots, and snapshots omitting `"details"`.
pub fn parse_status_json(text: &str) -> Option<LiveEditStatus> {
    let JsonValue::Object(map) = JsonValue::deserialize_json(text).ok()? else {
        return None;
    };
    parse_status_object(&map)
}

fn parse_status_object(map: &HashMap<String, JsonValue>) -> Option<LiveEditStatus> {
    let state = LiveEditTaskState::parse(json_map_str(map, "state")?)?.summary();
    let mode = json_map_str(map, "mode")
        .map(LiveEditMode::parse)
        .unwrap_or(LiveEditMode::LiveEdit);
    let details = match map.get("details") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                JsonValue::String(s) => Some(s.as_str()),
                _ => None,
            })
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|line| !line.is_empty())
            .take(MAX_STATUS_DETAILS)
            .collect(),
        _ => Vec::new(),
    };
    let since_ms = json_map_u64(map, "since_ms").unwrap_or(0);
    let at_ms = json_map_u64(map, "at_ms")
        .or(json_map_u64(map, "since_ms"))
        .or(json_map_u64(map, "started_ms"))
        .unwrap_or(0);
    let started_ms = json_map_u64(map, "started_ms")
        .or(json_map_u64(map, "since_ms"))
        .or(json_map_u64(map, "at_ms"))
        .unwrap_or(0);
    let mut tasks = Vec::new();
    if let Some(JsonValue::Array(items)) = map.get("tasks") {
        for item in items {
            let JsonValue::Object(task) = item else { continue };
            let Some(id) = json_map_str(task, "id").map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(state) = json_map_str(task, "status").and_then(LiveEditTaskState::parse) else {
                continue;
            };
            tasks.push(LiveEditTask {
                id: id.into(),
                title: json_map_str(task, "title")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id)
                    .into(),
                state,
                detail: json_map_str(task, "detail").unwrap_or(state.label()).into(),
                at_ms: json_map_u64(task, "at_ms").unwrap_or(at_ms),
                mode,
            });
        }
    }
    Some(LiveEditStatus {
        state,
        mode,
        note: json_map_str(map, "note").unwrap_or_default().to_string(),
        tasks,
        details,
        started_ms,
        at_ms,
        since_ms,
    })
}

fn effective_at_ms(status: &LiveEditStatus, file_mtime_ms: Option<u64>) -> u64 {
    if status.at_ms > 0 {
        status.at_ms
    } else if status.started_ms > 0 {
        status.started_ms
    } else {
        file_mtime_ms.unwrap_or(0)
    }
}

/// Returns `true` when `status` has aged past its display/working timeout relative
/// to `now_unix_ms` and should be ignored (preventing stale status files on disk
/// from keeping the star target or popover active on startup).
pub fn is_status_stale(
    status: &LiveEditStatus,
    now_unix_ms: u64,
    file_mtime_ms: Option<u64>,
) -> bool {
    let ts_ms = effective_at_ms(status, file_mtime_ms);
    if ts_ms == 0 {
        return false;
    }
    let age_ms = now_unix_ms.saturating_sub(ts_ms);
    age_ms >= status_lifetime_ms(status.state)
}

fn status_lifetime_ms(state: LiveEditStatusState) -> u64 {
    match state {
        LiveEditStatusState::Working => (WORKING_TIMEOUT_SECS * 1000.0) as u64,
        LiveEditStatusState::Done => (DONE_DISPLAY_SECS * 1000.0) as u64,
        LiveEditStatusState::Error => (ERROR_DISPLAY_SECS * 1000.0) as u64,
    }
}

fn file_mtime_unix_ms(meta: &std::fs::Metadata) -> Option<u64> {
    let modified = meta.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(dur.as_millis() as u64)
}

/// Read `path` and return its parsed status only if it exists, parses cleanly,
/// and is fresh relative to `now_unix_ms`.
pub fn read_fresh_status_file(
    path: &Path,
    now_unix_ms: u64,
) -> Option<(LiveEditStatus, Option<u64>)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = file_mtime_unix_ms(&meta);
    let text = std::fs::read_to_string(path).ok()?;
    let status = parse_status_json(&text)?;
    if is_status_stale(&status, now_unix_ms, mtime_ms) {
        return None;
    }
    Some((status, mtime_ms))
}

/// Pick between an optional per-edit status (`<id>.status.json`) and an optional
/// per-app status (`app-<slug>.status.json`). Stale statuses are ignored; when
/// both are fresh, whichever carries the newer `at_ms` wins (ties favor `PerEdit`).
pub fn resolve_preferred_status(
    per_edit: Option<(&LiveEditStatus, Option<u64>)>,
    per_app: Option<(&LiveEditStatus, Option<u64>)>,
    now_unix_ms: u64,
) -> Option<(StatusSource, LiveEditStatus, Option<u64>)> {
    let edit_fresh = per_edit
        .filter(|(s, mtime)| !is_status_stale(s, now_unix_ms, *mtime))
        .map(|(s, mtime)| (s, mtime, effective_at_ms(s, mtime)));
    let app_fresh = per_app
        .filter(|(s, mtime)| !is_status_stale(s, now_unix_ms, *mtime))
        .map(|(s, mtime)| (s, mtime, effective_at_ms(s, mtime)));
    match (edit_fresh, app_fresh) {
        (Some((e, e_mtime, e_ts)), Some((a, a_mtime, a_ts))) => {
            if a_ts > e_ts {
                Some((StatusSource::PerApp, a.clone(), a_mtime))
            } else {
                Some((StatusSource::PerEdit, e.clone(), e_mtime))
            }
        }
        (Some((e, e_mtime, _)), None) => Some((StatusSource::PerEdit, e.clone(), e_mtime)),
        (None, Some((a, a_mtime, _))) => Some((StatusSource::PerApp, a.clone(), a_mtime)),
        (None, None) => None,
    }
}

/// Compute the exact `24x24` top-right corner hit target matching
/// `tools/run/boot/src/ring.rs::Ring::place` so clicks on the glittering AI star
/// pass straight into `LiveAnnotate`.
pub fn place_star_hit_rect(window_size: DVec2, caption: Rect, buttons: Rect) -> Rect {
    if window_size.x <= 1.0 || window_size.y <= 1.0 {
        return Rect::default();
    }
    let buttons_right = buttons.size.x > 0.0
        && buttons.size.y > 0.0
        && buttons.pos.x + buttons.size.x * 0.5 > window_size.x * 0.5;
    let (cx, cy) = if buttons_right {
        (
            buttons.pos.x - STAR_BUTTON_GAP_PT - STAR_RING_DIAMETER_PT * 0.5,
            buttons.pos.y + buttons.size.y * 0.5,
        )
    } else {
        let y = if caption.size.y > 0.0 {
            caption.pos.y + caption.size.y * 0.5
        } else {
            DEFAULT_CAPTION_HEIGHT_PT * 0.5
        };
        (window_size.x - STAR_EDGE_INSET_PT - STAR_RING_DIAMETER_PT * 0.5, y)
    };
    let half = STAR_BADGE_SIDE_PT * 0.5;
    let cx = cx.clamp(half, (window_size.x - half).max(half));
    let cy = cy.max(half);
    Rect {
        pos: dvec2((cx - half).round(), (cy - half).round()),
        size: dvec2(STAR_BADGE_SIDE_PT, STAR_BADGE_SIDE_PT),
    }
}

/// Format an elapsed duration concisely: `12s` under 60 s, `7m 24s` at >= 60 s.
pub fn format_elapsed_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    let keep = max_chars.saturating_sub(1);
    for ch in s.chars().take(keep) {
        out.push(ch);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\u{2026}');
    out
}

// ---------------------------------------------------------------------------
// PNG decoding, crisp amber burn-in with 5x7 bitmap digits, and PNG encoding
// ---------------------------------------------------------------------------

/// Decode an in-memory PNG into tightly packed top-down RGBA8 bytes.
pub fn decode_png_rgba(png: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    use makepad_zune_png::makepad_zune_core::bytestream::ZCursor;
    use makepad_zune_png::makepad_zune_core::colorspace::ColorSpace;
    use makepad_zune_png::PngDecoder;

    let mut decoder = PngDecoder::new(ZCursor::new(png));
    let decoded = decoder
        .decode_raw()
        .map_err(|err| format!("png decode failed: {err:?}"))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| "png missing dimensions".to_string())?;
    let w = u32::try_from(w).map_err(|_| "png width overflow".to_string())?;
    let h = u32::try_from(h).map_err(|_| "png height overflow".to_string())?;
    let pixel_count = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| "png dimensions overflow".to_string())?;
    let rgba = match decoder.colorspace() {
        Some(ColorSpace::RGBA) => decoded,
        Some(ColorSpace::RGB) => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for px in decoded.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        Some(ColorSpace::LumaA) => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for px in decoded.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        Some(ColorSpace::Luma) => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in &decoded {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => return Err(format!("unsupported png colorspace: {other:?}")),
    };
    if rgba.len() != pixel_count * 4 {
        return Err(format!(
            "decoded png byte length mismatch: got {}, expected {}",
            rgba.len(),
            pixel_count * 4
        ));
    }
    Ok((w, h, rgba))
}

/// Crisp 5x7 monochrome bitmap glyphs for `#` and `0`..`9` (bit 4 = leftmost col).
fn glyph_5x7(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '#' => [
            0b01010,
            0b01010,
            0b11111,
            0b01010,
            0b11111,
            0b01010,
            0b01010,
        ],
        '0' => [
            0b01110,
            0b10001,
            0b10011,
            0b10101,
            0b11001,
            0b10001,
            0b01110,
        ],
        '1' => [
            0b00100,
            0b01100,
            0b00100,
            0b00100,
            0b00100,
            0b00100,
            0b01110,
        ],
        '2' => [
            0b01110,
            0b10001,
            0b00001,
            0b00110,
            0b01000,
            0b10000,
            0b11111,
        ],
        '3' => [
            0b01110,
            0b10001,
            0b00001,
            0b00110,
            0b00001,
            0b10001,
            0b01110,
        ],
        '4' => [
            0b00010,
            0b00110,
            0b01010,
            0b10010,
            0b11111,
            0b00010,
            0b00010,
        ],
        '5' => [
            0b11111,
            0b10000,
            0b11110,
            0b00001,
            0b00001,
            0b10001,
            0b01110,
        ],
        '6' => [
            0b00110,
            0b01000,
            0b10000,
            0b11110,
            0b10001,
            0b10001,
            0b01110,
        ],
        '7' => [
            0b11111,
            0b00001,
            0b00010,
            0b00100,
            0b01000,
            0b01000,
            0b01000,
        ],
        '8' => [
            0b01110,
            0b10001,
            0b10001,
            0b01110,
            0b10001,
            0b10001,
            0b01110,
        ],
        '9' => [
            0b01110,
            0b10001,
            0b10001,
            0b01111,
            0b00001,
            0b00010,
            0b01100,
        ],
        _ => return None,
    })
}

#[inline]
fn blend_pixel(rgba: &mut [u8], width: i32, height: i32, x: i32, y: i32, src: [u8; 4]) {
    if x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
    if src[3] == 255 {
        rgba[idx..idx + 4].copy_from_slice(&src);
        return;
    }
    let a = src[3] as u32;
    let inv = 255 - a;
    rgba[idx] = ((src[0] as u32 * a + rgba[idx] as u32 * inv + 127) / 255) as u8;
    rgba[idx + 1] = ((src[1] as u32 * a + rgba[idx + 1] as u32 * inv + 127) / 255) as u8;
    rgba[idx + 2] = ((src[2] as u32 * a + rgba[idx + 2] as u32 * inv + 127) / 255) as u8;
    rgba[idx + 3] = 255;
}

fn fill_rect(
    rgba: &mut [u8],
    width: i32,
    height: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 4],
) {
    let left = x0.max(0);
    let top = y0.max(0);
    let right = x1.min(width);
    let bottom = y1.min(height);
    if left >= right || top >= bottom {
        return;
    }
    for y in top..bottom {
        for x in left..right {
            blend_pixel(rgba, width, height, x, y, color);
        }
    }
}

fn stroke_rect(
    rgba: &mut [u8],
    width: i32,
    height: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: i32,
    color: [u8; 4],
) {
    let t = thickness.max(1);
    // Top and bottom edges
    fill_rect(rgba, width, height, x0, y0, x1, (y0 + t).min(y1), color);
    fill_rect(rgba, width, height, x0, (y1 - t).max(y0), x1, y1, color);
    // Left and right inner vertical edges (avoid double-blending corners)
    let inner_top = (y0 + t).min(y1);
    let inner_bottom = (y1 - t).max(inner_top);
    fill_rect(rgba, width, height, x0, inner_top, (x0 + t).min(x1), inner_bottom, color);
    fill_rect(rgba, width, height, (x1 - t).max(x0), inner_top, x1, inner_bottom, color);
}

/// Burn crisp amber rectangles, dark contrast halos, and filled `#N` 5x7
/// bitmap-digit corner badges directly into an RGBA8 buffer.
pub fn burn_annotations_onto_rgba(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    window_size: DVec2,
    annotations: &[LiveAnnotationItem],
) {
    if width == 0 || height == 0 || annotations.is_empty() {
        return;
    }
    if rgba.len() < (width as usize) * (height as usize) * 4 {
        return;
    }
    let sx = if window_size.x > 0.5 {
        width as f64 / window_size.x
    } else {
        1.0
    };
    let sy = if window_size.y > 0.5 {
        height as f64 / window_size.y
    } else {
        1.0
    };
    let scale = ((sx + sy) * 0.5).clamp(1.0, 4.0);
    let iw = width as i32;
    let ih = height as i32;
    let stroke = (2.0 * scale).round().clamp(2.0, 8.0) as i32;
    let halo = scale.round().clamp(1.0, 3.0) as i32;
    let gscale = scale.round().clamp(1.0, 3.0) as i32;
    let char_w = 5 * gscale;
    let char_h = 7 * gscale;
    let char_gap = gscale;
    let pad_x = 4 * gscale;
    let pad_y = 3 * gscale;

    for ann in annotations {
        let x0 = (ann.x * sx).round() as i32;
        let y0 = (ann.y * sy).round() as i32;
        let bw = (ann.w * sx).round().max(4.0) as i32;
        let bh = (ann.h * sy).round().max(4.0) as i32;
        let x1 = x0 + bw;
        let y1 = y0 + bh;

        // Soft interior amber wash so the annotated region reads immediately.
        fill_rect(rgba, iw, ih, x0, y0, x1, y1, AMBER_WASH_RGBA);

        // Dark outer halo keeps the amber stroke legible over light and bright UIs.
        stroke_rect(
            rgba,
            iw,
            ih,
            x0 - halo,
            y0 - halo,
            x1 + halo,
            y1 + halo,
            stroke + halo * 2,
            DARK_HALO_RGBA,
        );
        // Crisp amber outline.
        stroke_rect(rgba, iw, ih, x0, y0, x1, y1, stroke, AMBER_RGBA);

        // Filled corner badge (`#1`, `#2`, ...) rendered with 5x7 bitmap glyphs.
        let tag = format!("#{}", ann.num);
        let glyphs: Vec<[u8; 7]> = tag.chars().filter_map(glyph_5x7).collect();
        if glyphs.is_empty() {
            continue;
        }
        let text_w = (glyphs.len() as i32) * char_w + ((glyphs.len() as i32) - 1) * char_gap;
        let badge_w = text_w + pad_x * 2;
        let badge_h = char_h + pad_y * 2;
        let mut bx0 = x0;
        let mut by0 = if y0 >= badge_h + halo {
            y0 - badge_h
        } else {
            y0
        };
        bx0 = bx0.clamp(halo, (iw - badge_w - halo).max(0));
        by0 = by0.clamp(halo, (ih - badge_h - halo).max(0));
        let bx1 = bx0 + badge_w;
        let by1 = by0 + badge_h;

        // Dark halo + solid amber badge fill.
        fill_rect(
            rgba,
            iw,
            ih,
            bx0 - halo,
            by0 - halo,
            bx1 + halo,
            by1 + halo,
            DARK_HALO_RGBA,
        );
        fill_rect(rgba, iw, ih, bx0, by0, bx1, by1, AMBER_RGBA);

        // Crisp dark 5x7 bitmap digits inside the badge.
        let mut cx_px = bx0 + pad_x;
        let cy_px = by0 + pad_y;
        for glyph in &glyphs {
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits >> (4 - col)) & 1 != 0 {
                        let gx = cx_px + col * gscale;
                        let gy = cy_px + (row as i32) * gscale;
                        fill_rect(rgba, iw, ih, gx, gy, gx + gscale, gy + gscale, DARK_INK_RGBA);
                    }
                }
            }
            cx_px += char_w + char_gap;
        }
    }
}

/// Decode `png`, burn numbered amber markers + badges onto it, and re-encode PNG.
pub fn burn_annotations_onto_png(
    png: &[u8],
    window_size: DVec2,
    annotations: &[LiveAnnotationItem],
) -> Result<Vec<u8>, String> {
    let (w, h, mut rgba) = decode_png_rgba(png)?;
    burn_annotations_onto_rgba(&mut rgba, w, h, window_size, annotations);
    Cx::encode_rgba_as_png(w, h, &rgba)
}

/// Build a fallback dark RGBA PNG sized to `window_size * dpi` if frame capture
/// was unavailable (for example, in a headless environment).
fn fallback_canvas_png(window_size: DVec2, dpi: f64) -> Result<Vec<u8>, String> {
    let scale = if dpi.is_finite() && dpi > 0.0 { dpi } else { 1.0 };
    let w = ((window_size.x.max(320.0) * scale).round() as u32).clamp(64, 4096);
    let h = ((window_size.y.max(200.0) * scale).round() as u32).clamp(64, 4096);
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for px in rgba.chunks_exact_mut(4) {
        px.copy_from_slice(&[0x1A, 0x1D, 0x24, 0xFF]);
    }
    Cx::encode_rgba_as_png(w, h, &rgba)
}

// ---------------------------------------------------------------------------
// Background status watchers (never block the UI thread; 0 idle GPU cost)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TaskSnapshot {
    pub(crate) app: Option<LiveEditStatus>,
    pub(crate) tasks: BTreeMap<String, LiveEditTask>,
    pub(crate) cleared: HashSet<String>,
}

impl TaskSnapshot {
    fn insert(&mut self, task: LiveEditTask) {
        if self.tasks.get(&task.id).is_none_or(|old| task.at_ms >= old.at_ms) {
            self.tasks.insert(task.id.clone(), task);
        }
    }

    /// Whether it has anything to show: a window builds no overlay for a snapshot without.
    pub(crate) fn is_active(&self, now: u64) -> bool {
        self.app.as_ref().is_some_and(|s| !is_status_stale(s, now, None)) || self.tasks.values().any(|t| t.fresh(now))
    }
}

type FileStamp = (SystemTime, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

#[derive(Default)]
struct TaskFileCache {
    dir_stamp: Option<FileStamp>,
    app_paths: Vec<PathBuf>,
    // Requests are published by rename. Status files can also be updated in place.
    files: BTreeMap<PathBuf, (FileStamp, Option<JsonValue>)>,
    claimed: HashSet<String>,
}

impl TaskFileCache {
    fn poll(&mut self, app_paths: &[PathBuf], now: u64) -> Option<TaskSnapshot> {
        let dir = app_paths.first()?.parent()?;
        let dir_stamp = file_stamp(dir);
        let relist = dir_stamp != self.dir_stamp || app_paths != self.app_paths;
        let mut changed = app_paths != self.app_paths;
        if relist {
            self.dir_stamp = dir_stamp;
            self.app_paths = app_paths.to_vec();
            let mut next = BTreeMap::new();
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with("app-") {
                    if !app_paths.contains(&path) {
                        continue;
                    }
                } else if !(name.ends_with(".status.json") || name.starts_with("LE-") && name.ends_with(".json")) {
                    continue;
                }
                let Some(stamp) = file_stamp(&path) else { continue };
                let record = self
                    .files
                    .remove(&path)
                    .filter(|(old, _)| *old == stamp)
                    .unwrap_or_else(|| {
                        changed = true;
                        (stamp, Self::read(&path))
                    });
                next.insert(path, record);
            }
            changed |= !self.files.is_empty();
            self.files = next;
        } else {
            for (path, (stamp, value)) in &mut self.files {
                if !path.to_string_lossy().ends_with(".status.json") {
                    continue;
                }
                if let Some(new) = file_stamp(path).filter(|s| s != stamp) {
                    *stamp = new;
                    *value = Self::read(path);
                    changed = true;
                }
            }
        }
        changed.then(|| self.snapshot(dir, app_paths, now))
    }

    fn read(path: &Path) -> Option<JsonValue> {
        JsonValue::deserialize_json(&std::fs::read_to_string(path).ok()?).ok()
    }

    fn snapshot(&mut self, dir: &Path, app_paths: &[PathBuf], now: u64) -> TaskSnapshot {
        let mut result = TaskSnapshot::default();
        let mut requests = BTreeMap::new();
        let mut legacy_target = None;
        let mut legacy_state = None;
        let belongs = |map: &HashMap<String, JsonValue>| {
            json_map_str(map, "app").is_some_and(|app| app_paths.contains(&app_status_path(dir, app)))
                || json_map_u64(map, "pid") == Some(u64::from(std::process::id()))
        };
        for (path, (_, json)) in &self.files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(id) = name
                .strip_suffix(".json")
                .filter(|id| id.starts_with("LE-") && !id.ends_with(".status"))
            else {
                continue;
            };
            let Some(JsonValue::Object(map)) = json else { continue };
            if belongs(map) {
                if let Some(task) = LiveEditTask::from_request(id, map) {
                    requests.insert(id.to_string(), task);
                }
            }
        }
        for (path, (stamp, json)) in &self.files {
            let Some(id) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".status.json"))
            else {
                continue;
            };
            let Some(JsonValue::Object(map)) = json else { continue };
            let mtime = stamp.0.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
            if app_paths.contains(path) {
                if let Some(mut app) = parse_status_object(map) {
                    if app.at_ms == 0 {
                        app.at_ms = mtime;
                    }
                    for mut task in app.tasks.iter().cloned() {
                        if task.at_ms == 0 {
                            task.at_ms = app.at_ms;
                        }
                        self.claimed.insert(task.id.clone());
                        result.insert(task);
                    }
                    if result.app.as_ref().is_none_or(|s| {
                        (!is_status_stale(s, now, None), s.at_ms) <= (!is_status_stale(&app, now, None), app.at_ms)
                    }) {
                        legacy_state = json_map_str(map, "state").and_then(LiveEditTaskState::parse);
                        legacy_target = json_map_str(map, "target_id")
                            .or_else(|| json_map_str(map, "id"))
                            .map(str::to_owned);
                        result.app = Some(app);
                    }
                }
            } else {
                let request = requests.get(id);
                let owned = if map.contains_key("app") {
                    belongs(map)
                } else {
                    self.files
                        .get(&dir.join(format!("{id}.json")))
                        .and_then(|(_, json)| json.as_ref()?.object())
                        .is_some_and(&belongs)
                };
                if !owned {
                    continue;
                }
                let Some(raw) = json_map_str(map, "state") else {
                    continue;
                };
                if raw == "idle" {
                    self.claimed.insert(id.into());
                    result.cleared.insert(id.into());
                    continue;
                }
                let Some(state) = LiveEditTaskState::parse(raw) else {
                    continue;
                };
                let note = json_map_str(map, "note").filter(|s| !s.is_empty());
                let title = json_map_str(map, "title")
                    .or(request.map(|t| t.title.as_str()))
                    .or(note)
                    .unwrap_or(id);
                let task = LiveEditTask {
                    id: id.into(),
                    title: title.into(),
                    state,
                    detail: json_map_str(map, "detail").or(note).unwrap_or(state.label()).into(),
                    at_ms: json_map_u64(map, "at_ms")
                        .or(json_map_u64(map, "since_ms"))
                        .unwrap_or(mtime),
                    mode: json_map_str(map, "mode")
                        .map(LiveEditMode::parse)
                        .or(request.map(|t| t.mode))
                        .unwrap_or_default(),
                };
                if state == LiveEditTaskState::Queued && json_map_str(map, "source") == Some("local") {
                    requests.entry(id.into()).or_insert(task);
                } else {
                    self.claimed.insert(id.into());
                    result.insert(task);
                }
            }
        }
        // A legacy app-wide update can name an edit, or describe the only
        // outstanding request. With multiple possible targets keep its summary global.
        if let Some(app) = result
            .app
            .as_ref()
            .filter(|s| s.tasks.is_empty() && (legacy_target.is_some() || result.tasks.is_empty()))
        {
            let mut matching = requests.values().filter(|t| {
                t.fresh(now)
                    && t.at_ms <= app.at_ms
                    && !result.tasks.contains_key(&t.id)
                    && !result.cleared.contains(&t.id)
                    && legacy_target.as_ref().is_none_or(|id| id == &t.id)
            });
            if let (Some(task), None) = (matching.next(), matching.next()) {
                let mut task = task.clone();
                task.state = legacy_state.unwrap_or(LiveEditTaskState::Working);
                task.detail = if app.note.trim().is_empty() {
                    task.state.label().into()
                } else {
                    app.note.clone()
                };
                task.at_ms = app.at_ms;
                self.claimed.insert(task.id.clone());
                result.insert(task);
            }
        }
        self.claimed.retain(|id| requests.contains_key(id));
        for (id, task) in requests {
            if !self.claimed.contains(&id) {
                result.insert(task);
            } else if !result.tasks.contains_key(&id) {
                result.cleared.insert(id);
            }
        }
        result
    }
}

/// The window’s background worker discovers new requests and app status files.
/// On unchanged polls it only stats files. Only a changed snapshot wakes the UI.
/// Dropping it stops the worker.
pub(crate) struct AppStatusWatcher {
    pub(crate) stop: Arc<(Mutex<bool>, Condvar)>,
    paths: Arc<Mutex<Vec<PathBuf>>>,
    title: String,
    rx: Receiver<TaskSnapshot>,
    /// `None` when the worker could not start: said once, not tried again on every event.
    _handle: Option<TaskHandle<()>>,
}

impl AppStatusWatcher {
    pub(crate) fn start(cx: &Cx, window_title: &str) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let paths = Arc::new(Mutex::new(candidate_app_status_paths(&live_edits_dir(), window_title)));
        let thread_stop = stop.clone();
        let thread_paths = paths.clone();
        let (tx, rx) = channel();
        let handle = cx
            .thread_spawner()
            .spawn_worker(
                ThreadOptions {
                    name: Some("makepad-app-progress-watch".into()),
                    ..Default::default()
                },
                move || {
                    let mut cache = TaskFileCache::default();
                    let mut previous = TaskSnapshot::default();
                    loop {
                        let current_paths = thread_paths.lock().map(|g| g.clone()).unwrap_or_default();
                        if let Some(next) = cache.poll(&current_paths, unix_now_ms()) {
                            if next != previous {
                                previous = next.clone();
                                if tx.send(next).is_err() { break }
                                SignalToUI::set_ui_signal();
                            }
                        }
                        let (lock, cvar) = &*thread_stop;
                        let Ok(guard) = lock.lock() else { break };
                        if *guard {
                            break;
                        }
                        let Ok((guard, _)) = cvar.wait_timeout(guard, APP_STATUS_POLL_INTERVAL) else {
                            break;
                        };
                        if *guard {
                            break;
                        }
                    }
                },
            )
            .map_err(|error| error!("LiveAnnotate: cannot watch the AI status files: {error:?}"))
            .ok();
        Self {
            stop,
            paths,
            title: window_title.to_string(),
            rx,
            _handle: handle,
        }
    }

    /// Follow the window's title, which names one of the watched files.
    pub(crate) fn set_title(&mut self, window_title: &str) {
        if self.title == window_title {
            return;
        }
        self.title = window_title.to_string();
        let next = candidate_app_status_paths(&live_edits_dir(), window_title);
        if let Ok(mut guard) = self.paths.lock() {
            *guard = next;
        }
    }

    /// The newest snapshot the worker found since the last call.
    pub(crate) fn take_snapshot(&self) -> Option<TaskSnapshot> {
        self.rx.try_iter().last()
    }

    fn stop(&self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut guard) = lock.lock() {
            *guard = true;
        }
        cvar.notify_all();
    }
}

impl Drop for AppStatusWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Widget implementation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DraftPin {
    rect: Rect,
    widget_path: String,
    widget_text: String,
    comment: String,
}

#[derive(Script, ScriptHook, Widget)]
pub struct LiveAnnotate {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[live]
    draw_box: DrawAnnotateBox,
    #[live]
    draw_star: DrawAiStar,
    #[live]
    draw_badge_text: DrawText,
    #[live]
    draw_hint_text: DrawText,
    #[live]
    draw_pill_text: DrawText,

    /// Lazily allocated overlay draw list; dropped once idle for zero overhead.
    #[rust]
    overlay_list: Option<DrawList2d>,
    /// True from the moment `Shift+F10` activates annotation mode until dismissed.
    #[rust]
    active: bool,
    /// Frame 0 after opening renders cleanly without overlay paint so
    /// `cx.capture_next_frame()` captures the untouched live UI.
    #[rust]
    clean_capture_drawn: bool,
    /// True once Frame 0 has rendered and the overlay UI is painted.
    #[rust]
    overlay_visible: bool,
    /// In-flight one-shot frame capture of the clean window.
    #[rust]
    pending_capture: Option<FrameCapture>,
    /// Clean PNG bytes once delivered by `pending_capture`.
    #[rust]
    captured_png: Option<Vec<u8>>,
    /// Next-frame handle used ONLY while waiting for Frame 0 / `pending_capture`.
    #[rust]
    next_frame: NextFrame,
    #[rust]
    window_title: String,
    #[rust]
    window_dpi: f64,
    #[rust]
    window_size: DVec2,
    #[rust]
    caption_rect: Rect,
    #[rust]
    caption_buttons_rect: Rect,

    /// Numbered comment boxes drawn in window layout coordinates.
    #[rust]
    pins: Vec<DraftPin>,
    #[rust]
    selected_pin: Option<usize>,
    #[rust]
    general_note: String,
    /// Active drag state when drawing a rubber-band box.
    #[rust]
    drag_start: Option<DVec2>,
    #[rust]
    drag_current: DVec2,
    #[rust]
    drag_hit_pin: Option<usize>,
    /// Cached rects from the last draw for accurate pointer routing.
    #[rust]
    toolbar_rect: Rect,
    #[rust]
    toolbar_pointer_down: bool,
    #[rust]
    selected_delete_rect: Option<Rect>,
    /// When true, focus `pin_comment` after the next draw makes its area live.
    #[rust]
    pending_focus_pin_input: bool,
    #[rust]
    pending_focus_note_input: bool,
    #[rust]
    redraw_requested: bool,

    /// Active AI status tracked from `<id>.status.json` and `app-<slug>.status.json`,
    /// driving the transparent `24x24` top-right star hit target and click-to-open
    /// dark-glass AI status & steering popover card.
    #[rust]
    disk_tasks: TaskSnapshot,
    #[rust]
    local_tasks: Vec<LiveEditTask>,
    #[rust]
    selected_task: Option<String>,
    #[rust]
    shown_tasks: Vec<LiveEditTask>,
    /// True while the click-to-open AI status & steering popover card is open.
    #[rust]
    ai_popover_open: bool,
    #[rust]
    popover_rect: Rect,
    #[rust]
    popover_pointer_down: bool,
    #[rust]
    pending_focus_steer_input: bool,
    #[rust]
    steer_draft: String,
    /// Monotonic deadline until `"Steering sent ✓"` clears (~2 s).
    #[rust]
    steer_feedback_until: Option<f64>,
    /// Lightweight 1 s refresh timer active ONLY while `ai_popover_open` is true.
    #[rust]
    popover_timer: Timer,

    /// Background burn-in / write completions.
    #[rust]
    pending_live_edits: Vec<(String, Receiver<Result<(PathBuf, PathBuf), String>>)>,
    #[rust]
    pending_issue_rx: Option<Receiver<Result<(Vec<u8>, Option<String>), String>>>,
    #[rust]
    ready_issue: Option<(Vec<u8>, Option<String>)>,
}

impl LiveAnnotate {
    /// True while the `Shift+F10` annotation overlay is open and owns user input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// True while the click-to-open dark-glass AI status & steering popover is open.
    pub fn is_ai_popover_open(&self) -> bool {
        self.ai_popover_open
    }

    /// Update the window & caption geometry used to place the transparent `24x24`
    /// hit target directly over the host runner's top-right glittering AI star.
    pub fn set_caption_geometry(&mut self, window_size: DVec2, caption: Rect, buttons: Rect) {
        if window_size.x.is_finite() && window_size.y.is_finite() && window_size.x > 0.5 && window_size.y > 0.5 {
            self.window_size = window_size;
        }
        self.caption_rect = caption;
        self.caption_buttons_rect = buttons;
    }

    /// Exact `24x24` transparent hit target over the top-right JIT orb / AI star slot.
    pub fn star_hit_rect(&self) -> Rect {
        place_star_hit_rect(self.window_size, self.caption_rect, self.caption_buttons_rect)
    }

    /// Currently active (non-stale) AI status across local per-edit and per-app files.
    pub fn active_ai_status(&self, now_unix_ms: u64) -> Option<LiveEditStatus> {
        let app = self
            .disk_tasks
            .app
            .as_ref()
            .filter(|s| !is_status_stale(s, now_unix_ms, None));
        let newest = self.tasks(now_unix_ms).max_by_key(|t| t.at_ms);
        match (app, newest) {
            (Some(app), Some(task)) if task.at_ms > app.at_ms => Some(task.summary()),
            (Some(app), _) => Some(app.clone()),
            (_, task) => task.map(LiveEditTask::summary),
        }
    }

    fn tasks(&self, now: u64) -> impl Iterator<Item = &LiveEditTask> {
        self.local_tasks
            .iter()
            .chain(
                self.disk_tasks
                    .tasks
                    .values()
                    .filter(|t| !self.local_tasks.iter().any(|local| local.id == t.id)),
            )
            .filter(move |t| t.fresh(now))
    }

    fn apply_snapshot(&mut self, mut snapshot: TaskSnapshot, now: u64) {
        self.local_tasks.retain(|t| {
            if !t.fresh(now) || snapshot.cleared.contains(&t.id) {
                return false;
            }
            match snapshot.tasks.get(&t.id) {
                Some(agent) if t.state == LiveEditTaskState::Cancelling => agent.state.active(),
                Some(agent) => t.state != LiveEditTaskState::Queued && agent.at_ms < t.at_ms,
                None => !self.disk_tasks.tasks.contains_key(&t.id),
            }
        });
        snapshot.tasks.retain(|_, t| t.fresh(now));
        self.disk_tasks = snapshot;
    }

    pub fn has_active_ai(&self) -> bool {
        let now = unix_now_ms();
        self.disk_tasks
            .app
            .as_ref()
            .is_some_and(|s| !is_status_stale(s, now, None))
            || self.tasks(now).next().is_some()
    }

    /// True when `pt` belongs to `LiveAnnotate` (annotation overlay, open AI popover
    /// card, or the `24x24` glittering star hit target while AI status is active) so
    /// `WindowDragQuery` answers `Client` instead of dragging the window.
    pub fn owns_pointer(&self, pt: DVec2) -> bool {
        if self.active {
            return true;
        }
        if self.ai_popover_open && self.popover_rect.size.x > 0.0 && self.popover_rect.contains(pt) {
            return true;
        }
        if self.has_active_ai() {
            let star = self.star_hit_rect();
            if star.size.x > 0.0 && star.contains(pt) {
                return true;
            }
        }
        false
    }

    /// The window's title, which names the app in the packages written here.
    pub fn set_window_title(&mut self, window_title: &str) {
        if !window_title.is_empty() && self.window_title != window_title {
            self.window_title = window_title.to_string();
        }
    }

    /// True whenever any overlay, open AI popover, or background worker needs
    /// lifecycle events (`NextFrame`, `Timer`, `Signal`). Zero overhead when false.
    pub fn needs_background_events(&self) -> bool {
        self.active
            || self.ai_popover_open
            || !self.pending_live_edits.is_empty()
            || self.pending_issue_rx.is_some()
    }

    pub fn take_redraw_request(&mut self) -> bool {
        std::mem::take(&mut self.redraw_requested)
    }

    /// Drain a burned-in annotated still + optional note ready for `ScreenCap`'s `Taker`.
    pub fn take_ready_issue(&mut self) -> Option<(Vec<u8>, Option<String>)> {
        self.ready_issue.take()
    }

    /// Toggle the annotation overlay on `Shift+F10`.
    pub fn toggle(&mut self, cx: &mut Cx, window_title: &str, dpi: f64, window_size: DVec2) {
        if self.active {
            self.cancel(cx);
        } else {
            self.open(cx, window_title, dpi, window_size);
        }
    }

    /// Open the annotation overlay: immediately request a clean frame capture
    /// before painting the overlay on the following frame.
    pub fn open(&mut self, cx: &mut Cx, window_title: &str, dpi: f64, window_size: DVec2) {
        if self.ai_popover_open {
            self.close_ai_popover(cx);
        }
        if let Some(old) = self.pending_capture.take() {
            cx.cancel_frame_capture(old.request_id());
        }
        self.active = true;
        self.clean_capture_drawn = false;
        self.overlay_visible = false;
        self.captured_png = None;
        self.window_title = window_title.to_string();
        self.window_dpi = if dpi.is_finite() && dpi > 0.0 { dpi } else { 1.0 };
        self.window_size = window_size;
        self.pins.clear();
        self.selected_pin = None;
        self.general_note.clear();
        self.drag_start = None;
        self.drag_hit_pin = None;
        self.toolbar_rect = Rect::default();
        self.toolbar_pointer_down = false;
        self.selected_delete_rect = None;
        self.pending_focus_pin_input = false;
        self.pending_focus_note_input = true;
        self.sync_toolbar_widgets(cx);

        self.pending_capture = Some(cx.capture_next_frame());
        self.next_frame = cx.new_next_frame();
        self.redraw_requested = true;
    }

    fn reset_overlay_draft(&mut self, cx: &mut Cx) {
        self.active = false;
        self.clean_capture_drawn = false;
        self.overlay_visible = false;
        self.pins.clear();
        self.selected_pin = None;
        self.general_note.clear();
        self.drag_start = None;
        self.drag_hit_pin = None;
        self.toolbar_rect = Rect::default();
        self.toolbar_pointer_down = false;
        self.selected_delete_rect = None;
        self.pending_focus_pin_input = false;
        self.pending_focus_note_input = false;
        self.sync_toolbar_widgets(cx);
        cx.set_key_focus(Area::Empty);
        cx.set_cursor(MouseCursor::Default);
    }

    /// Cancel and dismiss the annotation overlay without writing any files.
    pub fn cancel(&mut self, cx: &mut Cx) {
        if let Some(cap) = self.pending_capture.take() {
            cx.cancel_frame_capture(cap.request_id());
        }
        self.captured_png = None;
        self.reset_overlay_draft(cx);
        self.redraw_requested = true;
    }

    /// Add a pin programmatically (also used by tests).
    fn add_pin(&mut self, cx: &mut Cx, rect: Rect) {
        if self.pins.len() >= MAX_PINS {
            return;
        }
        let center = rect.pos + rect.size * 0.5;
        let (widget_path, widget_text) = lookup_widget_at(cx, center);
        self.pins.push(DraftPin {
            rect,
            widget_path,
            widget_text,
            comment: String::new(),
        });
        self.selected_pin = Some(self.pins.len() - 1);
        self.sync_toolbar_widgets(cx);
        self.pending_focus_pin_input = true;
        self.redraw_requested = true;
    }

    fn delete_pin(&mut self, cx: &mut Cx, index: usize) {
        if index >= self.pins.len() {
            return;
        }
        self.pins.remove(index);
        self.selected_pin = if self.pins.is_empty() {
            None
        } else {
            Some(index.min(self.pins.len() - 1))
        };
        self.sync_toolbar_widgets(cx);
        if self.selected_pin.is_some() {
            self.pending_focus_pin_input = true;
        }
        self.redraw_requested = true;
    }

    fn select_pin(&mut self, cx: &mut Cx, index: usize) {
        if index >= self.pins.len() {
            return;
        }
        self.selected_pin = Some(index);
        self.sync_toolbar_widgets(cx);
        self.pending_focus_pin_input = true;
        self.redraw_requested = true;
    }

    fn clear_pins(&mut self, cx: &mut Cx) {
        self.pins.clear();
        self.selected_pin = None;
        self.selected_delete_rect = None;
        self.sync_toolbar_widgets(cx);
        self.redraw_requested = true;
    }

    fn can_submit_live_edit(&self) -> bool {
        !self.pins.is_empty() || !self.general_note.trim().is_empty()
    }

    fn sync_toolbar_widgets(&mut self, cx: &mut Cx) {
        let has_pins = !self.pins.is_empty();
        let can_submit = self.can_submit_live_edit();
        self.view.view(cx, ids!(toolbar.pin_row)).set_visible(cx, has_pins);
        self.view.button(cx, ids!(toolbar.action_row.clear_btn)).set_visible(cx, has_pins);
        self.view
            .button(cx, ids!(toolbar.action_row.live_edit_btn))
            .set_enabled(cx, can_submit);
        self.view
            .button(cx, ids!(toolbar.action_row.prototype_btn))
            .set_enabled(cx, can_submit);

        let show_nav = self.pins.len() > 1;
        self.view.button(cx, ids!(toolbar.pin_row.pin_prev)).set_visible(cx, show_nav);
        self.view.button(cx, ids!(toolbar.pin_row.pin_next)).set_visible(cx, show_nav);

        if let Some(sel) = self.selected_pin.filter(|&i| i < self.pins.len()) {
            let num = sel + 1;
            let badge_text = if self.pins.len() > 1 {
                format!("#{num}/{}", self.pins.len())
            } else {
                format!("#{num}")
            };
            self.view
                .label(cx, ids!(toolbar.pin_row.pin_badge.pin_badge_label))
                .set_text(cx, &badge_text);
            let comment = self.pins[sel].comment.clone();
            let input = self.view.text_input(cx, ids!(toolbar.pin_row.pin_comment));
            if input.text() != comment {
                input.set_text(cx, &comment);
            }
            let placeholder = format!("Comment for #{num}...");
            let mut inner_opt = input.borrow_mut();
            if let Some(inner) = inner_opt.as_deref_mut() {
                if inner.empty_text() != placeholder {
                    inner.set_empty_text(cx, placeholder);
                }
            }
            drop(inner_opt);
        } else {
            let input = self.view.text_input(cx, ids!(toolbar.pin_row.pin_comment));
            if !input.text().is_empty() {
                input.set_text(cx, "");
            }
        }

        let note_input = self.view.text_input(cx, ids!(toolbar.action_row.general_note));
        if note_input.text() != self.general_note {
            note_input.set_text(cx, &self.general_note);
        }
    }

    fn snapshot_annotations(&self) -> Vec<LiveAnnotationItem> {
        self.pins
            .iter()
            .enumerate()
            .map(|(i, p)| LiveAnnotationItem {
                num: (i + 1) as u32,
                x: p.rect.pos.x,
                y: p.rect.pos.y,
                w: p.rect.size.x,
                h: p.rect.size.y,
                widget_path: p.widget_path.clone(),
                widget_text: p.widget_text.clone(),
                comment: p.comment.trim().to_string(),
            })
            .collect()
    }

    fn format_combined_issue_note(&self) -> Option<String> {
        let mut lines = Vec::new();
        let general = self.general_note.trim();
        if !general.is_empty() {
            lines.push(general.to_string());
        }
        for (i, pin) in self.pins.iter().enumerate() {
            let comment = pin.comment.trim();
            if !comment.is_empty() {
                lines.push(format!("#{}: {comment}", i + 1));
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    fn submit_live_edit(&mut self, cx: &mut Cx) {
        self.submit_request(cx, LiveEditMode::LiveEdit);
    }

    fn submit_request(&mut self, cx: &mut Cx, mode: LiveEditMode) {
        if !self.can_submit_live_edit() {
            return;
        }
        let (id, at_ms) = next_live_edit_id();
        let dir = live_edits_dir();
        let app = effective_app_slug(&self.window_title);
        let pkg = LiveEditPackage {
            id: id.clone(),
            app,
            pid: std::process::id(),
            window_title: self.window_title.clone(),
            source: "local".to_string(),
            mode: mode.as_str().to_string(),
            from_member: None,
            session_id: None,
            note: self.general_note.trim().to_string(),
            image_png: dir.join(format!("{id}.png")).to_string_lossy().into_owned(),
            annotations: self.snapshot_annotations(),
            at_ms,
        };
        let window_size = self.window_size;
        let window_dpi = self.window_dpi;
        let captured_png = self.captured_png.take();
        let pending_capture = self.pending_capture.take();

        // Dismiss the overlay immediately and track the local edit status so clicking
        // the top-right AI star can inspect and steer right away.
        self.reset_overlay_draft(cx);
        self.local_tasks.retain(|task| task.fresh(at_ms));
        let task = LiveEditTask::queued(&pkg);
        self.local_tasks.push(task.clone());

        let (tx, rx) = channel();
        self.pending_live_edits.push((id.clone(), rx));
        let spawned = cx.thread_spawner().spawn_worker(
            ThreadOptions {
                name: Some("makepad-live-edit-pack".into()),
                ..Default::default()
            },
            move || {
                if let Err(err) = task.publish_submission_status(&dir, &pkg.app, false) {
                    error!("LiveAnnotate: could not publish queued status: {err}");
                }
                let res = (|| {
                    let base_png = resolve_captured_png(captured_png, pending_capture)
                        .or_else(|_| fallback_canvas_png(window_size, window_dpi))?;
                    let burned = burn_annotations_onto_png(&base_png, window_size, &pkg.annotations)?;
                    write_live_edit_package(&dir, &pkg, &burned)
                })();
                if res.is_err() {
                    if let Err(err) = task.publish_submission_status(&dir, &pkg.app, true) {
                        error!("LiveAnnotate: could not publish save failure: {err}");
                    }
                }
                let _ = tx.send(res);
                SignalToUI::set_ui_signal();
            },
        );
        if let Err(err) = spawned {
            error!("LiveAnnotate: cannot spawn live-edit worker: {err:?}");
            self.pending_live_edits.retain(|(task_id, _)| *task_id != id);
            self.fail_submission(&id);

        }
        self.redraw_requested = true;
    }

    fn submit_file_issue(&mut self, cx: &mut Cx) {
        let annotations = self.snapshot_annotations();
        let note = self.format_combined_issue_note();
        let window_size = self.window_size;
        let window_dpi = self.window_dpi;
        let captured_png = self.captured_png.take();
        let pending_capture = self.pending_capture.take();

        // Dismiss overlay cleanly.
        self.reset_overlay_draft(cx);

        let (tx, rx) = channel();
        self.pending_issue_rx = Some(rx);
        let spawned = cx.thread_spawner().spawn_worker(
            ThreadOptions {
                name: Some("makepad-issue-burn".into()),
                ..Default::default()
            },
            move || {
                let res = (|| {
                    let base_png = resolve_captured_png(captured_png, pending_capture)
                        .or_else(|_| fallback_canvas_png(window_size, window_dpi))?;
                    let final_png = if annotations.is_empty() {
                        base_png
                    } else {
                        burn_annotations_onto_png(&base_png, window_size, &annotations)?
                    };
                    Ok((final_png, note))
                })();
                let _ = tx.send(res);
                SignalToUI::set_ui_signal();
            },
        );
        if let Err(err) = spawned {
            error!("LiveAnnotate: cannot spawn issue burn-in worker: {err:?}");
            self.pending_issue_rx = None;
        }
        self.redraw_requested = true;
    }

    fn fail_submission(&mut self, id: &str) {
        if let Some(task) = self.local_tasks.iter_mut().find(|t| t.id == id) {
            task.state = LiveEditTaskState::Failed;
            task.detail = "Could not save live edit".into();
            task.at_ms = unix_now_ms();
            self.redraw_requested = true;
        }
    }

    /// Open the right-aligned dark-glass AI status & steering popover card.
    pub fn open_ai_popover(&mut self, cx: &mut Cx) {
        if self.active || !self.has_active_ai() {
            return;
        }
        self.ai_popover_open = true;
        self.popover_pointer_down = false;
        self.pending_focus_steer_input = true;
        self.steer_feedback_until = None;
        self.sync_ai_popover_widgets(cx, unix_now_ms(), Cx::monotonic_now());
        self.ensure_popover_timer(cx);
        self.redraw_requested = true;
    }

    /// Close the AI status & steering popover card and stop its refresh timer.
    pub fn close_ai_popover(&mut self, cx: &mut Cx) {
        let was_open = self.ai_popover_open;
        self.ai_popover_open = false;
        self.popover_rect = Rect::default();
        self.popover_pointer_down = false;
        self.pending_focus_steer_input = false;
        self.steer_feedback_until = None;
        self.selected_task = None;
        self.stop_popover_timer(cx);
        if was_open {
            cx.set_key_focus(Area::Empty);
            cx.set_cursor(MouseCursor::Default);
            self.redraw_requested = true;
        }
    }

    /// Toggle the AI status & steering popover card.
    pub fn toggle_ai_popover(&mut self, cx: &mut Cx) {
        if self.ai_popover_open {
            self.close_ai_popover(cx);
        } else {
            self.open_ai_popover(cx);
        }
    }

    fn ensure_popover_timer(&mut self, cx: &mut Cx) {
        if self.popover_timer.is_empty() {
            self.popover_timer = cx.start_interval(POPOVER_TICK_SECS);
        }
    }

    fn stop_popover_timer(&mut self, cx: &mut Cx) {
        let old = std::mem::replace(&mut self.popover_timer, Timer::empty());
        if !old.is_empty() {
            cx.stop_timer(old);
        }
    }

    /// Submit the current inline steering note as `<live_edits_dir>/ST-<at_ms>.json`.
    /// Returns the written JSON path on success, or `None` if the note was empty.
    pub fn submit_steering_note(&mut self, cx: &mut Cx, raw_note: &str) -> Option<PathBuf> {
        let trimmed = raw_note.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (id, at_ms) = next_steer_id();
        let selected = self.shown_tasks.iter().find(|t| self.selected_task.as_ref() == Some(&t.id));
        let pkg = SteeringPackage {
            target_id: selected.map(|t| t.id.clone()),
            target_title: selected.map(|t| t.title.clone()),
            id,
            app: effective_app_slug(&self.window_title),
            window_title: self.window_title.clone(),
            source: "local".to_string(),
            mode: LIVE_EDIT_MODE_STEER.to_string(),
            note: trimmed.to_string(),
            at_ms,
        };
        let dir = live_edits_dir();
        match write_steering_package(&dir, &pkg) {
            Ok(path) => {
                log!("LiveAnnotate: wrote steering {}", path.display());
                self.steer_draft.clear();
                self.view
                    .text_input(cx, ids!(ai_popover.steer_row.steer_input))
                    .set_text(cx, "");
                self.show_command_feedback(cx, "Steering sent ✓");
                Some(path)
            }
            Err(err) => {
                error!("LiveAnnotate: failed to write steering package: {err}");
                None
            }
        }
    }

    fn show_command_feedback(&mut self, cx: &mut Cx, text: &str) {
        let now = Cx::monotonic_now();
        self.steer_feedback_until = Some(now + STEER_FEEDBACK_SECS);
        self.view
            .label(cx, ids!(ai_popover.popover_feedback))
            .set_text(cx, text);
        self.sync_ai_popover_widgets(cx, unix_now_ms(), now);
        self.redraw_requested = true;
    }

    fn select_task(&mut self, cx: &mut Cx, id: &str) {
        if id.is_empty() {
            return;
        }
        self.selected_task = (self.selected_task.as_deref() != Some(id)).then(|| id.to_string());
        self.sync_ai_popover_widgets(cx, unix_now_ms(), Cx::monotonic_now());
        self.pending_focus_steer_input = true;
        self.redraw_requested = true;
    }

    fn cancel_task(&mut self, cx: &mut Cx, id: &str) -> Option<PathBuf> {
        let mut task = self
            .tasks(unix_now_ms())
            .find(|t| t.id == id && t.state.active())?
            .clone();
        let at_ms = next_monotonic_ms();
        let command = SteeringPackage {
            id: format!("CA-{at_ms}"),
            mode: "cancel".into(),
            app: effective_app_slug(&self.window_title),
            window_title: self.window_title.clone(),
            source: "local".into(),
            target_id: Some(task.id.clone()),
            target_title: Some(task.title.clone()),
            note: String::new(),
            at_ms,
        };
        match write_steering_package(&live_edits_dir(), &command) {
            Ok(path) => {
                self.local_tasks.retain(|t| t.id != id);
                task.state = LiveEditTaskState::Cancelling;
                task.detail = task.state.label().into();
                task.at_ms = at_ms;
                self.local_tasks.push(task);
                self.show_command_feedback(cx, "Cancel sent");
                Some(path)
            }
            Err(err) => {
                error!("LiveAnnotate: failed to write cancel request: {err}");
                None
            }
        }
    }

    fn sync_task_rows(&mut self, cx: &mut Cx, now: u64) {
        // Keep a press bound to the task that was under the pointer on mouse-down.
        if self.popover_pointer_down {
            return;
        }
        let mut tasks: Vec<_> = self.tasks(now).collect();
        tasks.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then_with(|| a.id.cmp(&b.id)));
        let mut rows: Vec<_> = tasks.into_iter().take(TASK_ROWS.len()).cloned().collect();
        if let Some(app) = self
            .disk_tasks
            .app
            .as_ref()
            .filter(|s| s.tasks.is_empty() && !is_status_stale(s, now, None))
        {
            for line in app.details.iter().take(TASK_ROWS.len() - rows.len()) {
                rows.push(LiveEditTask {
                    id: String::new(),
                    title: line.clone(),
                    state: match app.state {
                        LiveEditStatusState::Working => LiveEditTaskState::Working,
                        LiveEditStatusState::Done => LiveEditTaskState::Done,
                        LiveEditStatusState::Error => LiveEditTaskState::Failed,
                    },
                    detail: String::new(),
                    at_ms: app.at_ms,
                    mode: app.mode,
                });
            }
        }
        let selected = rows.iter().find(|t| self.selected_task.as_ref() == Some(&t.id));
        let placeholder = match selected {
            Some(t) => format!(
                "Steer '{}'... (Enter)",
                truncate_chars(&t.title.split_whitespace().collect::<Vec<_>>().join(" "), 32)
            ),
            None => {
                self.selected_task = None;
                "Send extra steering... (Enter)".into()
            }
        };
        let input = self.view.text_input(cx, ids!(ai_popover.steer_row.steer_input));
        if input.empty_text() != placeholder {
            input.set_empty_text(cx, placeholder);
        }
        let list = self.view.view(cx, ids!(ai_popover.task_list));
        list.set_visible(cx, !rows.is_empty());
        for (i, slot) in TASK_ROWS.iter().enumerate() {
            let row = list.view(cx, slot);
            row.set_visible(cx, i < rows.len());
            let Some(task) = rows.get(i) else { continue };
            if let Some(mut view) = row.borrow_mut() {
                view.show_bg = self.selected_task.as_ref() == Some(&task.id);
                view.cursor = (!task.id.is_empty()).then_some(MouseCursor::Hand);
            }
            let color = match task.state {
                LiveEditTaskState::Done => GREEN_VEC4,
                LiveEditTaskState::Failed => CORAL_VEC4,
                LiveEditTaskState::Cancelling => vec4(0.55, 0.58, 0.64, 1.0),
                _ => AMBER_GOLD_VEC4,
            };
            row.label(cx, ids!(task_dot)).set_text_color(cx, color);
            row.label(cx, ids!(task_copy.task_title)).set_text(cx, &task.title);
            let detail = row.label(cx, ids!(task_copy.task_detail));
            detail.set_visible(cx, !task.id.is_empty());
            if !task.id.is_empty() {
                let elapsed = format_elapsed_secs(now.saturating_sub(task.at_ms) / 1000);
                detail.set_text(cx, &format!("{} · {elapsed}", task.detail));
            }
            row.button(cx, ids!(task_cancel))
                .set_visible(cx, !task.id.is_empty() && task.state.active());
        }
        self.shown_tasks = rows;
    }

    fn sync_ai_popover_widgets(&mut self, cx: &mut Cx, now_unix_ms: u64, now_secs: f64) {
        let status = self.active_ai_status(now_unix_ms);
        let (title, elapsed_text, note_text) = match status {
            Some(st) => {
                let title = match st.state {
                    LiveEditStatusState::Working => "AI Working",
                    LiveEditStatusState::Done => "AI Done",
                    LiveEditStatusState::Error => "AI Failed",
                };
                let elapsed_text = if st.state == LiveEditStatusState::Working {
                    let start = if st.started_ms > 0 { st.started_ms } else { st.at_ms };
                    let secs = if start > 0 {
                        now_unix_ms.saturating_sub(start) / 1000
                    } else {
                        0
                    };
                    format!("\u{b7} {}", format_elapsed_secs(secs))
                } else {
                    String::new()
                };
                let note_clean = st
                    .note
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let note_text = if note_clean.is_empty() && !st.tasks.is_empty() {
                    String::new()
                } else if note_clean.is_empty() {
                    match (st.state, st.mode) {
                        (LiveEditStatusState::Working, LiveEditMode::Prototype) => {
                            "Designing prototype\u{2026}".to_string()
                        }
                        (LiveEditStatusState::Working, LiveEditMode::Implement) => {
                            "Implementing changes\u{2026}".to_string()
                        }
                        (LiveEditStatusState::Working, _) => "Live editing\u{2026}".to_string(),
                        (LiveEditStatusState::Done, LiveEditMode::Prototype) => {
                            "Prototype ready".to_string()
                        }
                        (LiveEditStatusState::Done, _) => "Updated live".to_string(),
                        (LiveEditStatusState::Error, _) => "AI task failed".to_string(),
                    }
                } else {
                    note_clean
                };
                (title, elapsed_text, note_text)
            }
            None => ("AI Idle", String::new(), "No active AI task".to_string()),
        };

        self.view
            .label(cx, ids!(ai_popover.popover_header.popover_title))
            .set_text(cx, title);
        let elapsed_lbl = self.view.label(cx, ids!(ai_popover.popover_header.popover_elapsed));
        elapsed_lbl.set_visible(cx, !elapsed_text.is_empty());
        elapsed_lbl.set_text(cx, &elapsed_text);

        self.sync_task_rows(cx, now_unix_ms);
        let note_lbl = self.view.label(cx, ids!(ai_popover.popover_note));
        let repeats_title = self.shown_tasks.iter().any(|task| task.title == note_text);
        note_lbl.set_visible(cx, !note_text.is_empty() && !repeats_title);
        note_lbl.set_text(cx, &note_text);

        let show_feedback = self
            .steer_feedback_until
            .is_some_and(|until| now_secs < until);
        self.view
            .label(cx, ids!(ai_popover.popover_feedback))
            .set_visible(cx, show_feedback);

        let steer_input = self.view.text_input(cx, ids!(ai_popover.steer_row.steer_input));
        if steer_input.text() != self.steer_draft {
            steer_input.set_text(cx, &self.steer_draft);
        }
        self.view
            .button(cx, ids!(ai_popover.steer_row.steer_send_btn))
            .set_enabled(cx, !self.steer_draft.trim().is_empty());
    }

    /// Deterministically sync `<dir>/app-<slug>.status.json` (and any active
    /// per-edit `<id>.status.json`) once against `now_unix_ms`.
    /// Returns `true` if fresh AI status is currently active.
    pub fn sync_status_files_once(
        &mut self,
        cx: &mut Cx,
        dir: &Path,
        app_name: &str,
        now_unix_ms: u64,
    ) -> bool {
        let mut cache = TaskFileCache::default();
        if let Some(snapshot) = cache.poll(&[app_status_path(dir, app_name)], now_unix_ms) {
            self.apply_snapshot(snapshot, now_unix_ms);
        }
        let active = self.active_ai_status(now_unix_ms).is_some();
        if self.ai_popover_open {
            if !active && self.steer_draft.trim().is_empty() && self.steer_feedback_until.is_none() {
                self.close_ai_popover(cx);
            } else {
                self.sync_ai_popover_widgets(cx, now_unix_ms, Cx::monotonic_now());
                self.redraw_requested = true;
            }
        }
        active
    }

    /// Take what the window's [`AppStatusWatcher`] found in `<id>.status.json` and
    /// `app-<slug>.status.json`.
    pub(crate) fn apply_status(&mut self, cx: &mut Cx, snapshot: TaskSnapshot) {
        let now_ms = unix_now_ms();
        self.apply_snapshot(snapshot, now_ms);
        if self.ai_popover_open {
            let now_secs = Cx::monotonic_now();
            let still_active = self.active_ai_status(now_ms).is_some();
            let feedback_active = self.steer_feedback_until.is_some_and(|u| now_secs < u);
            if !still_active && self.steer_draft.trim().is_empty() && !feedback_active {
                self.close_ai_popover(cx);
            } else {
                self.sync_ai_popover_widgets(cx, now_ms, now_secs);
                self.redraw_requested = true;
            }
        }
    }

    /// Close whatever is open, before the window drops the overlay.
    pub(crate) fn close(&mut self, cx: &mut Cx) {
        if self.active {
            self.cancel(cx);
        }
        self.close_ai_popover(cx);
    }

    /// Process background completions, capture polling, and the popover
    /// refresh timer (only when open).
    /// Called by `Window` only when `needs_background_events()` is true or on `Event::Signal`.
    pub fn handle_background_event(&mut self, cx: &mut Cx, event: &Event) {
        // 1. Poll clean frame capture delivery and transition Frame 0 -> visible overlay.
        if self.active && self.next_frame.is_event(event).is_some() {
            if let Some(cap) = &self.pending_capture {
                if let Some(res) = cap.take() {
                    self.pending_capture = None;
                    match res {
                        Ok(png) => self.captured_png = Some(png),
                        Err(why) => error!("LiveAnnotate: frame capture failed: {why}"),
                    }
                }
            }
            if !self.overlay_visible && self.clean_capture_drawn {
                self.overlay_visible = true;
                self.redraw_requested = true;
            }
            if !self.overlay_visible || self.pending_capture.is_some() {
                self.next_frame = cx.new_next_frame();
            }
        }

        // 2. Drain live-edit package writer result.
        let mut failed = Vec::new();
        self.pending_live_edits.retain(|(id, rx)| match rx.try_recv() {
            Ok(Ok((_, path))) => { log!("LiveAnnotate: wrote {}", path.display()); false }
            Err(TryRecvError::Empty) => true,
            other => {
                error!("LiveAnnotate: failed to write {id}: {other:?}");
                failed.push(id.clone());
                false
            }
        });
        for id in failed { self.fail_submission(&id); }

        // 3. Drain annotated File-Issue burn-in result.
        if let Some(rx) = &self.pending_issue_rx {
            match rx.try_recv() {
                Ok(Ok(ready)) => {
                    self.pending_issue_rx = None;
                    self.ready_issue = Some(ready);
                    self.redraw_requested = true;
                }
                Ok(Err(err)) => {
                    error!("LiveAnnotate: issue burn-in failed: {err}");
                    self.pending_issue_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.pending_issue_rx = None;
                }
            }
        }

        // 4. Handle lightweight 1 s elapsed/feedback tick ONLY while AI popover is open.
        if self.popover_timer.is_event(event).is_some() {
            if !self.ai_popover_open {
                self.stop_popover_timer(cx);
                return;
            }
            let now_ms = unix_now_ms();
            let now_secs = Cx::monotonic_now();
            if self.steer_feedback_until.is_some_and(|u| now_secs >= u) {
                self.steer_feedback_until = None;
            }
            let still_active = self.active_ai_status(now_ms).is_some();
            let feedback_active = self.steer_feedback_until.is_some_and(|u| now_secs < u);
            if !still_active && self.steer_draft.trim().is_empty() && !feedback_active {
                self.close_ai_popover(cx);
            } else {
                self.sync_ai_popover_widgets(cx, now_ms, now_secs);
                self.redraw_requested = true;
            }
        }
    }

    /// Intercept window input events while the annotation overlay, open AI
    /// popover, or active top-right AI star hit target owns them.
    ///
    /// Returns `true` when the event was consumed (zero interception and
    /// immediate `false` return when closed and no AI status is active).
    pub fn intercept_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> bool {
        if !self.active {
            return self.intercept_ai_popover_event(cx, event, scope);
        }

        match event {
            Event::KeyDown(ke) => {
                if ke.key_code == KeyCode::Escape && !ke.is_repeat {
                    self.cancel(cx);
                    return true;
                }
                if ke.key_code == KeyCode::ReturnKey
                    && !ke.is_repeat
                    && (ke.modifiers.logo || ke.modifiers.control)
                    && self.can_submit_live_edit()
                {
                    self.submit_live_edit(cx);
                    return true;
                }
                self.dispatch_toolbar_event(cx, event, scope);
                true
            }
            Event::KeyUp(_)
            | Event::TextInput(_)
            | Event::TextCopy(_)
            | Event::TextCut(_)
            | Event::KeyFocus(_)
            | Event::KeyFocusLost(_) => {
                self.dispatch_toolbar_event(cx, event, scope);
                true
            }
            Event::MouseDown(ev) => {
                if !self.overlay_visible {
                    return true;
                }
                if self.toolbar_rect.size.x > 0.0 && self.toolbar_rect.contains(ev.abs) {
                    self.toolbar_pointer_down = true;
                    self.dispatch_toolbar_event(cx, event, scope);
                    return true;
                }
                if ev.button == MouseButton::SECONDARY {
                    if let Some(idx) = self.hit_pin_at(ev.abs) {
                        self.delete_pin(cx, idx);
                    }
                    return true;
                }
                if ev.button == MouseButton::PRIMARY {
                    if let (Some(sel), Some(del_rect)) = (self.selected_pin, self.selected_delete_rect) {
                        if del_rect.contains(ev.abs) {
                            self.delete_pin(cx, sel);
                            return true;
                        }
                    }
                    self.drag_start = Some(ev.abs);
                    self.drag_current = ev.abs;
                    self.drag_hit_pin = self.hit_pin_at(ev.abs);
                    self.redraw_requested = true;
                }
                true
            }
            Event::MouseMove(ev) => {
                if !self.overlay_visible {
                    return true;
                }
                if self.drag_start.is_some() {
                    self.drag_current = ev.abs;
                    cx.set_cursor(MouseCursor::Crosshair);
                    self.redraw_requested = true;
                    return true;
                }
                if self.toolbar_pointer_down
                    || (self.toolbar_rect.size.x > 0.0 && self.toolbar_rect.contains(ev.abs))
                {
                    cx.set_cursor(MouseCursor::Default);
                    self.dispatch_toolbar_event(cx, event, scope);
                } else if self
                    .selected_delete_rect
                    .is_some_and(|r| r.contains(ev.abs))
                {
                    cx.set_cursor(MouseCursor::Hand);
                } else {
                    cx.set_cursor(MouseCursor::Crosshair);
                }
                true
            }
            Event::MouseUp(ev) => {
                if !self.overlay_visible {
                    return true;
                }
                self.toolbar_pointer_down = false;
                if let Some(start) = self.drag_start.take() {
                    let hit_pin = self.drag_hit_pin.take();
                    let dx = (ev.abs.x - start.x).abs();
                    let dy = (ev.abs.y - start.y).abs();
                    if dx.max(dy) < DRAG_THRESHOLD_PT {
                        if let Some(idx) = hit_pin {
                            self.select_pin(cx, idx);
                        } else {
                            let rect = clamp_pin_rect(
                                Rect {
                                    pos: dvec2(
                                        start.x - CLICK_PIN_SIZE_PT * 0.5,
                                        start.y - CLICK_PIN_SIZE_PT * 0.5,
                                    ),
                                    size: dvec2(CLICK_PIN_SIZE_PT, CLICK_PIN_SIZE_PT),
                                },
                                self.window_size,
                            );
                            self.add_pin(cx, rect);
                        }
                    } else {
                        let min_x = start.x.min(ev.abs.x);
                        let min_y = start.y.min(ev.abs.y);
                        let rect = clamp_pin_rect(
                            Rect {
                                pos: dvec2(min_x, min_y),
                                size: dvec2(dx, dy),
                            },
                            self.window_size,
                        );
                        self.add_pin(cx, rect);
                    }
                    return true;
                }
                self.dispatch_toolbar_event(cx, event, scope);
                true
            }
            Event::Scroll(_) | Event::TouchUpdate(_) => {
                if self.overlay_visible {
                    self.dispatch_toolbar_event(cx, event, scope);
                }
                true
            }
            Event::NextFrame(_) | Event::Timer(_) => {
                // Keep TextInput caret blinking and Button animators running
                // while the toolbar is open, without blocking the window's own
                // timers or frames.
                if self.overlay_visible {
                    self.dispatch_toolbar_event(cx, event, scope);
                }
                false
            }
            _ => false,
        }
    }

    fn dispatch_toolbar_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let actions = cx.capture_actions(|cx| {
            self.view.handle_event(cx, event, scope);
        });
        if actions.is_empty() {
            return;
        }
        let pin_input = self.view.text_input(cx, ids!(toolbar.pin_row.pin_comment));
        if pin_input.escaped(&actions) {
            self.cancel(cx);
            return;
        }
        if let Some(text) = pin_input.changed(&actions) {
            if let Some(sel) = self.selected_pin.filter(|&i| i < self.pins.len()) {
                self.pins[sel].comment = text;
                let enabled = self.can_submit_live_edit();
                self.view
                    .button(cx, ids!(toolbar.action_row.live_edit_btn))
                    .set_enabled(cx, enabled);
                self.view
                    .button(cx, ids!(toolbar.action_row.prototype_btn))
                    .set_enabled(cx, enabled);
                self.redraw_requested = true;
            }
        }
        if let Some((_, mods)) = pin_input.returned(&actions) {
            if (mods.logo || mods.control) && self.can_submit_live_edit() {
                self.submit_live_edit(cx);
                return;
            }
        }

        let note_input = self.view.text_input(cx, ids!(toolbar.action_row.general_note));
        if note_input.escaped(&actions) {
            self.cancel(cx);
            return;
        }
        if let Some(text) = note_input.changed(&actions) {
            self.general_note = text;
            let enabled = self.can_submit_live_edit();
            self.view
                .button(cx, ids!(toolbar.action_row.live_edit_btn))
                .set_enabled(cx, enabled);
            self.view
                .button(cx, ids!(toolbar.action_row.prototype_btn))
                .set_enabled(cx, enabled);
        }
        if let Some((_, mods)) = note_input.returned(&actions) {
            if (mods.logo || mods.control) && self.can_submit_live_edit() {
                self.submit_live_edit(cx);
                return;
            }
        }

        if self.view.button(cx, ids!(toolbar.pin_row.pin_prev)).clicked(&actions) {
            if let Some(sel) = self.selected_pin {
                let len = self.pins.len();
                if len > 1 {
                    self.select_pin(cx, (sel + len - 1) % len);
                }
            }
        }
        if self.view.button(cx, ids!(toolbar.pin_row.pin_next)).clicked(&actions) {
            if let Some(sel) = self.selected_pin {
                let len = self.pins.len();
                if len > 1 {
                    self.select_pin(cx, (sel + 1) % len);
                }
            }
        }
        if self.view.button(cx, ids!(toolbar.pin_row.pin_delete)).clicked(&actions) {
            if let Some(sel) = self.selected_pin {
                self.delete_pin(cx, sel);
            }
        }
        if self.view.button(cx, ids!(toolbar.action_row.clear_btn)).clicked(&actions) {
            self.clear_pins(cx);
        }
        if self.view.button(cx, ids!(toolbar.action_row.cancel_btn)).clicked(&actions) {
            self.cancel(cx);
            return;
        }
        if self.view.button(cx, ids!(toolbar.action_row.live_edit_btn)).clicked(&actions) {
            self.submit_request(cx, LiveEditMode::LiveEdit);
            return;
        }
        if self.view.button(cx, ids!(toolbar.action_row.prototype_btn)).clicked(&actions) {
            self.submit_request(cx, LiveEditMode::Prototype);
            return;
        }
        if self.view.button(cx, ids!(toolbar.action_row.file_issue_btn)).clicked(&actions) {
            self.submit_file_issue(cx);
        }
    }

    fn intercept_ai_popover_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> bool {
        let has_ai = self.has_active_ai();
        if !self.ai_popover_open && !has_ai {
            return false;
        }
        let star_rect = self.star_hit_rect();

        match event {
            Event::MouseDown(ev) => {
                if ev.button == MouseButton::PRIMARY
                    && has_ai
                    && star_rect.size.x > 0.0
                    && star_rect.contains(ev.abs)
                {
                    self.toggle_ai_popover(cx);
                    return true;
                }
                if !self.ai_popover_open {
                    return false;
                }
                if self.popover_rect.size.x > 0.0 && self.popover_rect.contains(ev.abs) {
                    self.popover_pointer_down = true;
                    self.dispatch_popover_event(cx, event, scope);
                    return true;
                }
                // Clicking outside the open popover card dismisses it cleanly.
                self.close_ai_popover(cx);
                true
            }
            Event::MouseMove(ev) => {
                if !self.ai_popover_open {
                    if has_ai && star_rect.size.x > 0.0 && star_rect.contains(ev.abs) {
                        cx.set_cursor(MouseCursor::Hand);
                    }
                    return false;
                }
                if self.popover_pointer_down
                    || (self.popover_rect.size.x > 0.0 && self.popover_rect.contains(ev.abs))
                {
                    self.dispatch_popover_event(cx, event, scope);
                    return true;
                }
                if has_ai && star_rect.size.x > 0.0 && star_rect.contains(ev.abs) {
                    cx.set_cursor(MouseCursor::Hand);
                }
                false
            }
            Event::MouseUp(ev) => {
                if !self.ai_popover_open {
                    return false;
                }
                let was_down = std::mem::take(&mut self.popover_pointer_down);
                if was_down || (self.popover_rect.size.x > 0.0 && self.popover_rect.contains(ev.abs)) {
                    self.dispatch_popover_event(cx, event, scope);
                    return true;
                }
                false
            }
            Event::KeyDown(ke) if self.ai_popover_open => {
                if ke.key_code == KeyCode::Escape && !ke.is_repeat {
                    self.close_ai_popover(cx);
                    return true;
                }
                if ke.key_code == KeyCode::ReturnKey
                    && !ke.is_repeat
                    && !ke.modifiers.shift
                    && !self.steer_draft.trim().is_empty()
                {
                    let draft = self.steer_draft.clone();
                    self.submit_steering_note(cx, &draft);
                    return true;
                }
                self.dispatch_popover_event(cx, event, scope);
                true
            }
            Event::KeyUp(_)
            | Event::TextInput(_)
            | Event::TextCopy(_)
            | Event::TextCut(_)
            | Event::KeyFocus(_)
            | Event::KeyFocusLost(_)
                if self.ai_popover_open =>
            {
                self.dispatch_popover_event(cx, event, scope);
                true
            }
            Event::Scroll(ev) if self.ai_popover_open => {
                if self.popover_rect.size.x > 0.0 && self.popover_rect.contains(ev.abs) {
                    self.dispatch_popover_event(cx, event, scope);
                    return true;
                }
                false
            }
            Event::NextFrame(_) | Event::Timer(_) if self.ai_popover_open => {
                // Keep TextInput caret blinking and Button animators running
                // while the popover is open without blocking the app's own events.
                self.dispatch_popover_event(cx, event, scope);
                false
            }
            _ => false,
        }
    }

    fn dispatch_popover_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let popover = self.view.widget(cx, ids!(ai_popover));
        let actions = cx.capture_actions(|cx| {
            popover.handle_event(cx, event, scope);
        });
        if actions.is_empty() {
            return;
        }
        if self
            .view
            .button(cx, ids!(ai_popover.popover_header.popover_close))
            .clicked(&actions)
        {
            self.close_ai_popover(cx);
            return;
        }
        let list = self.view.view(cx, ids!(ai_popover.task_list));
        for (task, slot) in self.shown_tasks.iter().zip(TASK_ROWS) {
            let row = list.view(cx, slot);
            if row.button(cx, ids!(task_cancel)).clicked(&actions) {
                let id = task.id.clone();
                self.cancel_task(cx, &id);
                return;
            }
            if row.finger_up(&actions).is_some_and(|up| up.is_over && up.was_tap()) {
                let id = task.id.clone();
                self.select_task(cx, &id);
                return;
            }
        }
        let steer_input = self.view.text_input(cx, ids!(ai_popover.steer_row.steer_input));
        if steer_input.escaped(&actions) {
            self.close_ai_popover(cx);
            return;
        }
        if let Some(text) = steer_input.changed(&actions) {
            self.steer_draft = text;
            self.view
                .button(cx, ids!(ai_popover.steer_row.steer_send_btn))
                .set_enabled(cx, !self.steer_draft.trim().is_empty());
            self.redraw_requested = true;
        }
        if let Some((text, mods)) = steer_input.returned(&actions) {
            if !mods.shift {
                let candidate = if text.trim().is_empty() {
                    self.steer_draft.clone()
                } else {
                    text
                };
                if !candidate.trim().is_empty() {
                    self.submit_steering_note(cx, &candidate);
                    return;
                }
            }
        }
        if self
            .view
            .button(cx, ids!(ai_popover.steer_row.steer_send_btn))
            .clicked(&actions)
        {
            let draft = self.steer_draft.clone();
            self.submit_steering_note(cx, &draft);
        }
    }

    fn hit_pin_at(&self, pt: DVec2) -> Option<usize> {
        // Prefer hitting a pin badge first (top-most first).
        for (idx, pin) in self.pins.iter().enumerate().rev() {
            if badge_rect_for_pin(pin.rect, idx + 1).contains(pt) {
                return Some(idx);
            }
        }
        // Otherwise pick the smallest box containing `pt` so nested boxes are easy to select.
        self.pins
            .iter()
            .enumerate()
            .filter(|(_, pin)| pin.rect.contains(pt))
            .min_by(|(_, a), (_, b)| {
                let area_a = a.rect.size.x * a.rect.size.y;
                let area_b = b.rect.size.x * b.rect.size.y;
                area_a.total_cmp(&area_b)
            })
            .map(|(idx, _)| idx)
    }

    /// Draw the `Shift+F10` annotation overlay or the click-to-open dark-glass
    /// AI status & steering popover above all window content. Zero draw cost
    /// when both are closed.
    pub fn draw_overlay(&mut self, cx: &mut Cx2d, rect: Rect) {
        if rect.size.x > 0.5 && rect.size.y > 0.5 {
            self.window_size = rect.size;
        }
        if !self.active && !self.ai_popover_open {
            self.popover_rect = Rect::default();
            if let Some(mut list) = self.overlay_list.take() {
                list.begin_overlay_last(cx);
                list.end(cx);
            }
            return;
        }
        if self.active && !self.clean_capture_drawn {
            // Leave Frame 0 completely unpainted so `cx.capture_next_frame()`
            // grabs the clean live window pixels beneath the overlay.
            self.clean_capture_drawn = true;
            return;
        }

        let draw_overlay_ui = self.active && self.overlay_visible;
        if !draw_overlay_ui && !self.ai_popover_open {
            return;
        }

        let mut list = self
            .overlay_list
            .take()
            .unwrap_or_else(|| DrawList2d::new(cx));
        list.begin_overlay_last(cx);
        if draw_overlay_ui {
            self.draw_annotation_canvas(cx, rect);
        } else {
            self.draw_ai_popover(cx, rect);
        }
        list.end(cx);
        self.overlay_list = Some(list);

        if draw_overlay_ui {
            if self.pending_focus_pin_input {
                self.pending_focus_pin_input = false;
                self.view
                    .text_input(cx, ids!(toolbar.pin_row.pin_comment))
                    .set_key_focus(cx);
            } else if self.pending_focus_note_input {
                self.pending_focus_note_input = false;
                self.view
                    .text_input(cx, ids!(toolbar.action_row.general_note))
                    .set_key_focus(cx);
            }
        } else if self.ai_popover_open && self.pending_focus_steer_input {
            self.pending_focus_steer_input = false;
            self.view
                .text_input(cx, ids!(ai_popover.steer_row.steer_input))
                .set_key_focus(cx);
        }
    }

    fn draw_annotation_canvas(&mut self, cx: &mut Cx2d, rect: Rect) {
        // 1. Subtle dim tint + amber frame border (`#xf5a52440`).
        self.draw_box.fill_color = OVERLAY_TINT_VEC4;
        self.draw_box.border_color = AMBER_FRAME_BORDER_VEC4;
        self.draw_box.border_width = 2.0;
        self.draw_box.border_radius = 0.0;
        self.draw_box.draw_abs(cx, rect);

        // 2. Compact floating header hint pill centered near the top edge.
        let hint = if rect.size.x >= 560.0 {
            "Draw boxes to annotate UI \u{b7} Right-click box to delete \u{b7} Esc to cancel"
        } else {
            "Draw boxes to annotate UI \u{b7} Esc to cancel"
        };
        let hint_w = crate::badge::advance(&self.draw_hint_text, cx, hint);
        let hint_pad_x = 12.0;
        let hint_h = 26.0;
        let hint_box_w = (hint_w + hint_pad_x * 2.0).min((rect.size.x - 24.0).max(80.0));
        let hint_rect = Rect {
            pos: dvec2(
                rect.pos.x + (rect.size.x - hint_box_w) * 0.5,
                rect.pos.y + 10.0,
            ),
            size: dvec2(hint_box_w, hint_h),
        };
        self.draw_box.fill_color = DARK_PILL_BG_VEC4;
        self.draw_box.border_color = Vec4f { x: 0.961, y: 0.647, z: 0.141, w: 0.40 };
        self.draw_box.border_width = 1.0;
        self.draw_box.border_radius = 13.0;
        self.draw_box.draw_abs(cx, hint_rect);
        self.draw_hint_text.draw_abs(
            cx,
            dvec2(hint_rect.pos.x + hint_pad_x, hint_rect.pos.y + 5.5),
            hint,
        );

        // 3. Numbered annotation boxes + corner badges + selected delete chip.
        self.selected_delete_rect = None;
        for idx in 0..self.pins.len() {
            let selected = self.selected_pin == Some(idx);
            let pin_rect = self.pins[idx].rect;
            let comment = self.pins[idx].comment.clone();
            let num = idx + 1;

            self.draw_box.fill_color = if selected { CORAL_WASH_VEC4 } else { AMBER_WASH_VEC4 };
            self.draw_box.border_color = if selected { CORAL_VEC4 } else { AMBER_VEC4 };
            self.draw_box.border_width = if selected { 2.5 } else { 2.0 };
            self.draw_box.border_radius = 4.0;
            self.draw_box.draw_abs(cx, pin_rect);

            let badge = badge_rect_for_pin(pin_rect, num);
            self.draw_box.fill_color = if selected { CORAL_VEC4 } else { AMBER_VEC4 };
            self.draw_box.border_color = Vec4f { x: 0.08, y: 0.09, z: 0.12, w: 0.85 };
            self.draw_box.border_width = 1.0;
            self.draw_box.border_radius = 4.0;
            self.draw_box.draw_abs(cx, badge);

            let tag = format!("#{num}");
            self.draw_badge_text.color = Vec4f { x: 0.071, y: 0.075, z: 0.090, w: 1.0 };
            self.draw_badge_text
                .draw_abs(cx, dvec2(badge.pos.x + 6.0, badge.pos.y + 3.0), &tag);

            // Show a compact inline comment preview tag next to the badge if non-empty.
            let trimmed = comment.trim();
            if !trimmed.is_empty() {
                let preview = truncate_chars(trimmed, 32);
                let pw = crate::badge::advance(&self.draw_pill_text, cx, &preview);
                let preview_rect = Rect {
                    pos: dvec2(badge.pos.x + badge.size.x + 4.0, badge.pos.y),
                    size: dvec2((pw + 12.0).min((rect.size.x - badge.pos.x - badge.size.x - 16.0).max(0.0)), badge.size.y),
                };
                if preview_rect.size.x > 20.0 {
                    self.draw_box.fill_color = DARK_CHIP_BG_VEC4;
                    self.draw_box.border_color = if selected {
                        Vec4f { x: 1.0, y: 0.420, z: 0.290, w: 0.65 }
                    } else {
                        Vec4f { x: 0.961, y: 0.647, z: 0.141, w: 0.55 }
                    };
                    self.draw_box.border_width = 1.0;
                    self.draw_box.border_radius = 4.0;
                    self.draw_box.draw_abs(cx, preview_rect);
                    self.draw_pill_text.draw_abs(
                        cx,
                        dvec2(preview_rect.pos.x + 6.0, preview_rect.pos.y + 3.0),
                        &preview,
                    );
                }
            }

            if selected {
                let chip_size = 18.0;
                let del_rect = Rect {
                    pos: dvec2(
                        (pin_rect.pos.x + pin_rect.size.x - chip_size * 0.5)
                            .clamp(rect.pos.x + 4.0, (rect.pos.x + rect.size.x - chip_size - 4.0).max(rect.pos.x)),
                        (pin_rect.pos.y - chip_size * 0.5)
                            .clamp(rect.pos.y + 4.0, (rect.pos.y + rect.size.y - chip_size - 4.0).max(rect.pos.y)),
                    ),
                    size: dvec2(chip_size, chip_size),
                };
                self.draw_box.fill_color = DARK_CHIP_BG_VEC4;
                self.draw_box.border_color = CORAL_VEC4;
                self.draw_box.border_width = 1.0;
                self.draw_box.border_radius = 9.0;
                self.draw_box.draw_abs(cx, del_rect);
                self.draw_pill_text.draw_abs(
                    cx,
                    dvec2(del_rect.pos.x + 5.0, del_rect.pos.y + 1.5),
                    "\u{d7}",
                );
                self.selected_delete_rect = Some(del_rect);
            }
        }

        // 4. Live rubber-band drag box while dragging.
        if let Some(start) = self.drag_start {
            let dx = (self.drag_current.x - start.x).abs();
            let dy = (self.drag_current.y - start.y).abs();
            if dx.max(dy) >= DRAG_THRESHOLD_PT {
                let drag_rect = Rect {
                    pos: dvec2(start.x.min(self.drag_current.x), start.y.min(self.drag_current.y)),
                    size: dvec2(dx, dy),
                };
                self.draw_box.fill_color = AMBER_WASH_VEC4;
                self.draw_box.border_color = AMBER_VEC4;
                self.draw_box.border_width = 2.0;
                self.draw_box.border_radius = 4.0;
                self.draw_box.draw_abs(cx, drag_rect);

                let next_num = self.pins.len() + 1;
                let badge = badge_rect_for_pin(drag_rect, next_num);
                self.draw_box.fill_color = AMBER_VEC4;
                self.draw_box.border_color = Vec4f { x: 0.08, y: 0.09, z: 0.12, w: 0.85 };
                self.draw_box.border_width = 1.0;
                self.draw_box.border_radius = 4.0;
                self.draw_box.draw_abs(cx, badge);
                let tag = format!("#{next_num}");
                self.draw_badge_text
                    .draw_abs(cx, dvec2(badge.pos.x + 6.0, badge.pos.y + 3.0), &tag);
            }
        }

        // 5. Compact bottom-docked floating toolbar (`align: Align{y: 0.5}`, `margin: Inset{}`).
        let bar_w = (rect.size.x - 28.0).clamp(240.0_f64.min(rect.size.x), 880.0);
        cx.begin_turtle(
            Walk {
                abs_pos: Some(rect.pos),
                width: Size::Fixed(rect.size.x),
                height: Size::Fixed(rect.size.y),
                ..Walk::default()
            },
            Layout {
                flow: Flow::Down,
                align: Align { x: 0.5, y: 1.0 },
                padding: Inset {
                    top: 0.0,
                    right: 14.0,
                    bottom: 14.0,
                    left: 14.0,
                },
                ..Layout::default()
            },
        );
        let toolbar = self.view.widget(cx, ids!(toolbar));
        let _ = toolbar.draw_walk(cx, &mut Scope::empty(), Walk::new(Size::Fixed(bar_w), Size::fit()));
        cx.end_turtle();
        self.toolbar_rect = self.view.widget(cx, ids!(toolbar)).area().rect(cx);
    }

    fn draw_ai_popover(&mut self, cx: &mut Cx2d, rect: Rect) {
        if rect.size.x < 160.0 || rect.size.y < 80.0 {
            self.popover_rect = Rect::default();
            return;
        }
        let now_ms = unix_now_ms();
        let star_rect = self.star_hit_rect();
        let card_w = POPOVER_WIDTH_PT.min((rect.size.x - 16.0).max(160.0));
        let right_edge = if star_rect.size.x > 0.0 {
            (star_rect.pos.x + star_rect.size.x + 2.0).min(rect.pos.x + rect.size.x - 8.0)
        } else {
            rect.pos.x + rect.size.x - 10.0
        };
        let card_x = (right_edge - card_w).max(rect.pos.x + 8.0);
        let card_y = if star_rect.size.y > 0.0 {
            star_rect.pos.y + star_rect.size.y + 4.0
        } else {
            rect.pos.y + DEFAULT_CAPTION_HEIGHT_PT + 4.0
        };

        cx.begin_turtle(
            Walk {
                abs_pos: Some(dvec2(card_x.round(), card_y.round())),
                width: Size::Fixed(card_w),
                height: Size::fit(),
                ..Walk::default()
            },
            Layout {
                flow: Flow::Down,
                ..Layout::default()
            },
        );
        let popover = self.view.widget(cx, ids!(ai_popover));
        let _ = popover.draw_walk(
            cx,
            &mut Scope::empty(),
            Walk::new(Size::Fixed(card_w), Size::fit()),
        );
        cx.end_turtle();
        self.popover_rect = self.view.widget(cx, ids!(ai_popover)).area().rect(cx);

        // Paint the crisp GPU 4-point AI star inside `popover_star_slot`, tinted by state.
        let star_slot = self
            .view
            .view(cx, ids!(ai_popover.popover_header.popover_star_slot))
            .area()
            .rect(cx);
        if star_slot.size.x > 1.0 && star_slot.size.y > 1.0 {
            let accent = match self.active_ai_status(now_ms).map(|s| s.state) {
                Some(LiveEditStatusState::Done) => GREEN_VEC4,
                Some(LiveEditStatusState::Error) => ERROR_VEC4,
                _ => AMBER_GOLD_VEC4,
            };
            self.draw_star.color = accent;
            self.draw_star.draw_abs(cx, star_slot);
        }
    }
}

impl Widget for LiveAnnotate {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if self.needs_background_events() || matches!(event, Event::Signal) {
            self.handle_background_event(cx, event);
        }
        let _ = self.intercept_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, _walk: Walk) -> DrawStep {
        let size = cx.current_pass_size();
        self.draw_overlay(
            cx,
            Rect {
                pos: dvec2(0.0, 0.0),
                size,
            },
        );
        DrawStep::done()
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn current_exe_stem() -> Option<String> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|s| !s.trim().is_empty())
}

/// Effective sanitized application slug for `app` fields (`MAKEPAD_APP_PACKAGE`
/// first under Relax JIT, then `MAKEPAD_APP_TITLE`, window title, or executable stem).
fn effective_app_slug(window_title: &str) -> String {
    if let Ok(pkg) = std::env::var(APP_PACKAGE_ENV) {
        if !pkg.trim().is_empty() {
            return sanitize_app_slug(&pkg);
        }
    }
    if let Ok(title) = std::env::var(APP_TITLE_ENV) {
        if !title.trim().is_empty() {
            return sanitize_app_slug(&title);
        }
    }
    if !window_title.trim().is_empty() {
        return sanitize_app_slug(window_title);
    }
    sanitize_app_slug(&current_exe_stem().unwrap_or_else(|| "app".into()))
}

fn push_app_alias(slugs: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let slug = sanitize_app_slug(trimmed);
    if !slugs.contains(&slug) {
        slugs.push(slug.clone());
    }
    if let Some(short) = slug.strip_prefix("makepad-").filter(|s| !s.is_empty()) {
        let short = short.to_string();
        if !slugs.contains(&short) {
            slugs.push(short);
        }
    } else if !slug.starts_with("makepad-") && slug != "app" {
        let prefixed = format!("makepad-{slug}");
        if !slugs.contains(&prefixed) {
            slugs.push(prefixed);
        }
    }
}

/// Candidate `app-<slug>.status.json` paths watched for this running app,
/// matching the host runner's alias rules (`<pkg>`, stripped `makepad-` form,
/// window title, and native executable stem).
fn candidate_app_status_paths(dir: &Path, window_title: &str) -> Vec<PathBuf> {
    let mut slugs: Vec<String> = Vec::new();
    if let Ok(pkg) = std::env::var(APP_PACKAGE_ENV) {
        push_app_alias(&mut slugs, &pkg);
    }
    if let Ok(title) = std::env::var(APP_TITLE_ENV) {
        push_app_alias(&mut slugs, &title);
    }
    push_app_alias(&mut slugs, window_title);
    if let Some(exe) = current_exe_stem() {
        let exe_slug = sanitize_app_slug(&exe);
        if slugs.is_empty() || exe_slug != "makepad" {
            push_app_alias(&mut slugs, &exe);
        }
    }
    if slugs.is_empty() {
        slugs.push("app".to_string());
    }
    slugs.into_iter().map(|s| app_status_path(dir, &s)).collect()
}

fn resolve_captured_png(
    captured_png: Option<Vec<u8>>,
    pending_capture: Option<FrameCapture>,
) -> Result<Vec<u8>, String> {
    if let Some(png) = captured_png {
        return Ok(png);
    }
    let Some(cap) = pending_capture else {
        return Err("no window frame capture available".into());
    };
    // Wait briefly on the worker thread for the GPU readback to complete.
    for _ in 0..400 {
        if let Some(result) = cap.take() {
            return result;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("timed out waiting for window frame capture".into())
}

fn clamp_pin_rect(rect: Rect, bounds: DVec2) -> Rect {
    if bounds.x <= 1.0 || bounds.y <= 1.0 {
        return rect;
    }
    let w = rect.size.x.clamp(4.0, bounds.x);
    let h = rect.size.y.clamp(4.0, bounds.y);
    let x = rect.pos.x.clamp(0.0, (bounds.x - w).max(0.0));
    let y = rect.pos.y.clamp(0.0, (bounds.y - h).max(0.0));
    Rect {
        pos: dvec2(x, y),
        size: dvec2(w, h),
    }
}

fn badge_rect_for_pin(pin_rect: Rect, num: usize) -> Rect {
    let digits = if num >= 10 { 2.0 } else { 1.0 };
    let w = 18.0 + digits * 7.0;
    let h = 20.0;
    let y = if pin_rect.pos.y >= h + 2.0 {
        pin_rect.pos.y - h
    } else {
        pin_rect.pos.y
    };
    Rect {
        pos: dvec2(pin_rect.pos.x, y),
        size: dvec2(w, h),
    }
}

/// Optional live widget hit lookup at `pt` in window layout coordinates.
fn lookup_widget_at(cx: &Cx, pt: DVec2) -> (String, String) {
    let tree = cx.widget_tree();
    if tree.is_empty() {
        return (String::new(), String::new());
    }
    let rows = tree.flat_tree(cx);
    let mut best: Option<(u32, f64, WidgetUid, String)> = None;
    for row in rows {
        if row.inspector {
            continue;
        }
        let uid = WidgetUid(row.uid);
        let widget = tree.widget(uid);
        let rect = widget.area().rect(cx);
        if rect.size.x <= 0.5 || rect.size.y <= 0.5 || !rect.contains(pt) {
            continue;
        }
        let area = rect.size.x * rect.size.y;
        let better = match &best {
            None => true,
            Some((best_depth, best_area, _, _)) => {
                row.depth > *best_depth || (row.depth == *best_depth && area < *best_area)
            }
        };
        if better {
            best = Some((row.depth, area, uid, widget.text()));
        }
    }
    let Some((_, _, uid, text)) = best else {
        return (String::new(), String::new());
    };
    let path = tree
        .path_to(uid)
        .into_iter()
        .map(live_id_token)
        .filter(|tok| !tok.is_empty())
        .collect::<Vec<_>>()
        .join(".");
    let clean_text = truncate_chars(
        &text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        160,
    );
    (path, clean_text)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "live_annotate_tests.rs"]
mod tests;
