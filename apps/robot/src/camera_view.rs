//! The sidebar's camera pane: a live 16:9 viewfinder beside the 3D twin (the
//! stock `Video` widget with a camera source, a native preview layer on macOS),
//! a camera dropdown and an On/Off switch that lets go of the camera when off.
//! Cost: nothing per frame but the Video's own draw; the camera list and the
//! format choice run once per `VideoInputs` event, O(cameras × formats).
#![forbid(unsafe_code)]

use makepad_widgets::makepad_platform::permission::{Permission, PermissionStatus};
use makepad_widgets::makepad_platform::video::{
    camera_upright_quarter_turns, VideoFormat, VideoFormatId, VideoInputDesc, VideoInputId, VideoPixelFormat,
};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    mod.widgets.RobotCameraViewBase = #(RobotCameraView::register_widget(vm))

    mod.widgets.RobotCameraView = set_type_default() do mod.widgets.RobotCameraViewBase{
        width: Fill height: Fit flow: Down spacing: 8
        header := View{
            width: Fill height: Fit flow: Right spacing: 6 align: Align{y: 0.5}
            camera_select := DropDown{width: Fill height: 30 labels: ["Looking for cameras…"] selected_item: 0}
            camera_toggle := ButtonFlat{width: 46 height: 30 padding: Inset{left: 6 right: 6} draw_text.text_style.font_size: 10.5 text: "Off"}
        }
        // The viewfinder, centred at the camera's upright aspect
        // (`fit_viewfinder`); the hint draws over it.
        finder := RectView{
            width: Fill height: 178 flow: Overlay align: Align{x: 0.5 y: 0.5} draw_bg.color: #x141c20
            viewfinder := Video{width: 4 height: 4 autoplay: false}
            camera_hint := Label{text: "Waiting for camera access…" draw_text +: {color: #x95bcb9 text_style: theme.font_regular{font_size: 10.5}}}
        }
    }
}

/// The most pixels the viewfinder's stream may have (a 1080p stream fits).
const MAX_STREAM_PIXELS: usize = 3_200_000;

/// Textures on the phone (a native preview is a system view the window
/// manager cannot move), the platform's own choice elsewhere.
fn preview_mode() -> VideoCameraPreviewMode {
    if cfg!(target_os = "android") { VideoCameraPreviewMode::Texture } else { VideoCameraPreviewMode::Auto }
}

/// The camera the pane opens unless the person chose one: OBS's virtual
/// camera, then any OBS/OBSBOT camera, then an external camera, then the
/// first. `None` when there is no camera.
pub fn pick_default_camera_index(descs: &[VideoInputDesc]) -> Option<usize> {
    let names: Vec<String> = descs.iter().map(|d| d.name.to_ascii_lowercase()).collect();
    let find = |test: &dyn Fn(&str) -> bool| names.iter().position(|n| test(n));
    find(&|n| n.contains("obs") && n.contains("virtual"))
        .or_else(|| find(&|n| n.contains("obs")))
        .or_else(|| find(&|n| !(n.contains("facetime") || n.contains("built-in") || n.contains("front"))))
        .or_else(|| (!descs.is_empty()).then_some(0))
}

/// The format to run `desc` in: a live rate (24 fps or unknown), then the most
/// pixels up to [`MAX_STREAM_PIXELS`] (above it the fewest), then NV12/YUV420 >
/// YUY2 > MJPEG > anything else, so a virtual camera offering only BGRA or RGB
/// still opens. `None` when no format has a size.
pub fn pick_camera_format(desc: &VideoInputDesc) -> Option<VideoFormat> {
    use VideoPixelFormat::*;
    let key = |f: &VideoFormat| {
        let pixels = f.width * f.height;
        let live = f.frame_rate.map_or(true, |fps| fps >= 23.5);
        let fits = pixels <= MAX_STREAM_PIXELS;
        // Within the cap bigger is better; above it smaller is.
        let size = if fits { pixels as i64 } else { -(pixels as i64) };
        let rank = match f.pixel_format { NV12 | YUV420 => 3, YUY2 => 2, MJPEG => 1, _ => 0 };
        (live, fits, size, rank)
    };
    desc.formats.iter().filter(|f| f.width > 0 && f.height > 0).max_by_key(|f| key(f)).copied()
}

fn no_camera_text(listed: bool) -> &'static str {
    if listed { "No camera found" } else { "Looking for cameras…" }
}

/// The camera the viewfinder runs, its format, and the clockwise quarter turns that make it upright.
#[derive(Clone, Copy, PartialEq)]
struct Running {
    input_id: VideoInputId,
    format_id: VideoFormatId,
    size: (usize, usize),
    quarter_turns: usize,
}

#[derive(Script, ScriptHook, Widget)]
pub struct RobotCameraView {
    #[source] source: ScriptObjectRef,
    #[deref] view: View,
    /// The On/Off switch; on from the start.
    #[rust(true)] active: bool,
    #[rust] asked_permission: bool,
    #[rust] permission: Option<PermissionStatus>,
    #[rust] listed: bool,
    #[rust] descs: Vec<VideoInputDesc>,
    /// Index into `descs` of the camera to run, and the camera the person
    /// chose in the dropdown (kept across hot-plugs).
    #[rust] selected: Option<usize>,
    #[rust] manual_input_id: Option<VideoInputId>,
    /// What the viewfinder was started with, the preview's picture size as
    /// the platform prepared it, and the viewfinder size last applied.
    #[rust] running: Option<Running>,
    #[rust] preview_size: Option<(f64, f64)>,
    #[rust] fitted: (f64, f64),
    #[rust] hint: String,
}

impl RobotCameraView {
    fn ask_permission(&mut self, cx: &mut Cx) {
        if self.active && !std::mem::replace(&mut self.asked_permission, true) {
            cx.request_permission(Permission::Camera);
            if let Some(descs) = cx.video_inputs() {
                self.apply_video_inputs(cx, descs);
            }
            cx.refresh_video_inputs();
        }
    }

    fn apply_video_inputs(&mut self, cx: &mut Cx, descs: Vec<VideoInputDesc>) {
        self.listed = true;
        self.descs = descs;
        let manual = self.manual_input_id.and_then(|id| self.descs.iter().position(|d| d.input_id == id));
        self.selected = manual.or_else(|| pick_default_camera_index(&self.descs));
        self.sync_controls(cx);
        self.drive(cx);
    }

    fn set_hint(&mut self, cx: &mut Cx, text: &str) {
        if self.hint != text {
            self.hint = text.to_string();
            self.view.label(cx, ids!(camera_hint)).set_text(cx, text);
        }
    }

    /// The pane's state onto its controls (a design re-run puts the design's own back).
    fn sync_controls(&mut self, cx: &mut Cx) {
        let labels: Vec<String> = match self.descs.is_empty() {
            true => vec![no_camera_text(self.listed).to_string()],
            false => self.descs.iter().map(|d| d.name.clone()).collect(),
        };
        let select = self.view.drop_down(cx, ids!(camera_select));
        if !select.has_labels(&labels) { select.set_labels(cx, labels); }
        select.set_selected_item(cx, self.selected.unwrap_or(0));
        self.view.button(cx, ids!(camera_toggle)).set_text(cx, if self.active { "Off" } else { "On" });
        self.view.label(cx, ids!(camera_hint)).set_text(cx, &self.hint);
    }

    fn set_active(&mut self, cx: &mut Cx, active: bool) {
        if std::mem::replace(&mut self.active, active) == active {
            return;
        }
        if active {
            self.ask_permission(cx);
            self.drive(cx);
        } else {
            // Let go of the camera now: macOS closes its preview layer and
            // the camera's light goes out.
            self.stop_video(cx);
            self.running = None;
            self.preview_size = None;
            self.size_viewfinder(cx, 4.0, 4.0);
            self.fitted = (0.0, 0.0);
            self.set_hint(cx, "Camera off");
        }
        self.sync_controls(cx);
        self.view.redraw(cx);
    }

    /// The camera and format to run, when there is one.
    fn target(&self) -> Option<Running> {
        let desc = self.descs.get(self.selected?)?;
        let format = pick_camera_format(desc)?;
        let front = desc.name.to_ascii_lowercase().contains("front");
        let quarter_turns = camera_upright_quarter_turns(desc.sensor_orientation, front);
        Some(Running { input_id: desc.input_id, format_id: format.format_id, size: (format.width, format.height), quarter_turns })
    }

    /// Stop a camera that is not wanted any more; start the wanted one once
    /// the old one is gone (`VideoPlaybackResourcesReleased` calls back here).
    fn drive(&mut self, cx: &mut Cx) {
        let video = self.view.video(cx, ids!(viewfinder));
        let granted = self.permission == Some(PermissionStatus::Granted);
        let target = if self.active && granted { self.target() } else { None };
        if self.running.is_some() && self.running == target && !video.is_unprepared() {
            return;
        }
        if self.stop_video(cx) {
            return;
        }
        self.running = None;
        if !self.active {
            return self.set_hint(cx, "Camera off");
        }
        if !granted {
            let waiting = matches!(self.permission, None | Some(PermissionStatus::NotDetermined));
            return self.set_hint(cx, if waiting { "Waiting for camera access…" } else { "Camera access is off for this app" });
        }
        let Some(target) = target else {
            let text = if self.descs.is_empty() { no_camera_text(self.listed) } else { "This camera offers no picture format" };
            return self.set_hint(cx, text);
        };
        video.set_camera_preview_mode(cx, preview_mode());
        video.set_source_camera(cx, target.input_id, target.format_id);
        video.begin_playback(cx);
        self.running = Some(target);
        self.preview_size = None;
        self.fitted = (0.0, 0.0);
        let name = self.selected.and_then(|i| self.descs.get(i)).map(|d| d.name.clone()).unwrap_or_default();
        log!("robot camera: starting {name} at {}x{}", target.size.0, target.size.1);
        self.set_hint(cx, &format!("Starting {name}…"));
        self.view.redraw(cx);
    }

    /// Stop the viewfinder's camera unless it is stopped or stopping;
    /// whether it was not yet stopped (its release is still to come).
    fn stop_video(&mut self, cx: &mut Cx) -> bool {
        let video = self.view.video(cx, ids!(viewfinder));
        if !video.is_unprepared() && !video.is_cleaning_up() {
            video.stop_and_cleanup_resources(cx);
        }
        !video.is_unprepared()
    }

    fn size_viewfinder(&mut self, cx: &mut Cx, w: f64, h: f64) {
        self.fitted = (w, h);
        let mut video = self.view.widget(cx, ids!(viewfinder));
        script_apply_eval!(cx, video, { width: #(w) height: #(h) });
        self.view.redraw(cx);
    }

    /// The viewfinder at the camera's upright aspect inside the well.
    fn fit_viewfinder(&mut self, cx: &mut Cx) {
        let Some(run) = self.running else { return };
        let frame = self.view.widget(cx, ids!(finder)).area().rect(cx);
        if frame.size.x < 1.0 || frame.size.y < 1.0 { return; }
        let (fw, fh) = (run.size.0 as f64, run.size.1 as f64);
        let aspect = match self.preview_size {
            Some((w, h)) if w >= 1.0 && h >= 1.0 => w / h,
            _ if run.quarter_turns % 2 == 1 => fh / fw,
            _ => fw / fh,
        };
        let (w, h) = match frame.size.x / frame.size.y > aspect {
            true => (frame.size.y * aspect, frame.size.y),
            false => (frame.size.x, frame.size.x / aspect),
        };
        let (w, h) = (w.floor(), h.floor());
        if (w, h) != self.fitted {
            self.size_viewfinder(cx, w, h);
        }
    }
}

impl Widget for RobotCameraView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.ask_permission(cx);
        // The viewfinder first: it takes the platform's answers about its
        // playback (prepared, released) before `drive` reads its state.
        self.view.handle_event(cx, event, scope);
        match event {
            Event::PermissionResult(result) if result.permission == Permission::Camera => {
                self.permission = Some(result.status);
                if result.status == PermissionStatus::Granted {
                    if self.descs.is_empty() {
                        self.listed = false;
                        if let Some(descs) = cx.video_inputs().filter(|d| !d.is_empty()) {
                            self.apply_video_inputs(cx, descs);
                        }
                    }
                    cx.refresh_video_inputs();
                }
                self.sync_controls(cx);
                self.drive(cx);
            }
            Event::VideoInputs(inputs) => {
                self.apply_video_inputs(cx, inputs.descs.clone());
            }
            Event::VideoPlaybackPrepared(e) if self.running.is_some() => {
                self.preview_size = Some((e.video_width as f64, e.video_height as f64));
                self.set_hint(cx, "");
                self.view.redraw(cx);
                self.drive(cx);
            }
            Event::VideoPlaybackResourcesReleased(_) => {
                self.running = None;
                self.drive(cx);
            }
            Event::VideoDecodingError(e) if self.active => self.set_hint(cx, &format!("Camera error: {}", e.error)),
            Event::LiveEdit => {
                // The design re-run reset the viewfinder's size and the controls' texts.
                self.fitted = (0.0, 0.0);
                self.sync_controls(cx);
            }
            Event::Actions(actions) => {
                if let Some(index) = self.view.drop_down(cx, ids!(camera_select)).selected(actions) {
                    if let Some(desc) = self.descs.get(index) {
                        self.manual_input_id = Some(desc.input_id);
                        self.selected = Some(index);
                        self.drive(cx);
                    }
                }
                if self.view.button(cx, ids!(camera_toggle)).clicked(actions) {
                    self.set_active(cx, !self.active);
                }
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        while self.view.draw_walk(cx, scope, walk).step().is_some() {}
        self.fit_viewfinder(cx);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoPixelFormat::*;

    fn format(id: u64, width: usize, height: usize, frame_rate: Option<f64>, pixel_format: VideoPixelFormat) -> VideoFormat {
        VideoFormat { format_id: VideoFormatId(LiveId(id)), width, height, frame_rate, pixel_format }
    }

    fn camera(id: u64, name: &str, formats: Vec<VideoFormat>) -> VideoInputDesc {
        VideoInputDesc { input_id: VideoInputId(LiveId(id)), name: name.to_string(), formats, sensor_orientation: 0 }
    }

    fn picked(desc: &VideoInputDesc) -> Option<VideoFormatId> { pick_camera_format(desc).map(|f| f.format_id) }

    #[test]
    fn pick_default_camera_prefers_obs_virtual_then_obsbot_then_external_then_builtin() {
        let named = |list: &[&str]| list.iter().enumerate().map(|(i, n)| camera(i as u64, n, vec![])).collect::<Vec<_>>();
        let all = named(&["FaceTime HD Camera", "Logitech BRIO", "OBSBOT Meet 2", "OBS Virtual Camera"]);
        assert_eq!(pick_default_camera_index(&all), Some(3), "OBS's virtual camera comes first");
        assert_eq!(pick_default_camera_index(&all[..3]), Some(2), "then an OBS/OBSBOT camera");
        assert_eq!(pick_default_camera_index(&all[..2]), Some(1), "then an external camera");
        let built_in = named(&["FaceTime HD Camera", "Built-in Camera", "Front Camera"]);
        assert_eq!(pick_default_camera_index(&built_in), Some(0), "only built-in cameras: the first");
        assert_eq!(pick_default_camera_index(&[]), None, "no camera");
    }

    #[test]
    fn pick_camera_format_prefers_live_1080p_and_falls_back_for_virtual_camera_formats() {
        let (fps30, fps15, fps60) = (Some(30.0), Some(15.0), Some(60.0));
        let webcam = camera(1, "Logitech BRIO", vec![
            format(1, 3840, 2160, fps30, NV12), format(2, 1920, 1080, fps15, NV12), format(3, 1920, 1080, fps30, MJPEG),
            format(4, 1920, 1080, fps30, NV12), format(5, 1280, 720, fps60, YUY2),
        ]);
        assert_eq!(picked(&webcam), Some(VideoFormatId(LiveId(4))), "live 1080p NV12 over 4K, slow and MJPEG streams");
        let big = camera(2, "4K only", vec![format(1, 4096, 2160, None, YUY2), format(2, 3840, 2160, None, YUY2)]);
        assert_eq!(picked(&big), Some(VideoFormatId(LiveId(2))), "above the cap: the fewest pixels");
        let obs = camera(3, "OBS Virtual Camera", vec![
            format(1, 0, 0, fps30, NV12), format(2, 1280, 720, fps30, Unsupported(0x42475241)), format(3, 1920, 1080, fps30, RGB24),
        ]);
        assert_eq!(picked(&obs), Some(VideoFormatId(LiveId(3))), "a virtual camera's RGB/BGRA formats open; sizeless ones do not");
        assert_eq!(picked(&camera(4, "Empty", vec![format(1, 0, 0, None, NV12)])), None, "no format with a size");
    }
}
