pub use makepad_widgets;
use makepad_widgets::*;
use std::{net::IpAddr, path::PathBuf, time::Instant};

mod camera_view;
mod controller;
mod drawing;
mod kinematics;
mod recording;
mod scene;
mod session_track;
mod sessions;
mod ui;
mod workspace;
use controller::{
    Controller, Link, Sample, DEFAULT_JOINT_ACCEL_RAD_S2, MAX_JOINT_ACCEL_RAD_S2,
};
use drawing::{build_draw_toolpath, solve_draw_waypoints, DrawPlane, DrawShape};
use kinematics::{
    compose_axes, flange_frame, frame_to_rpy, rpy_to_axes, solve_ik, solve_ik_full_space, IkError,
    IkSolution, IkTarget, IK_MAX_STEP_JUMP_RAD,
};
use workspace::{Point, Pose, Workspace, Zone, STUDIO_POSE};

app_main!(App);

const MOVE_SPEEDS_DEG_S: [f64; 5] = [10.0, 30.0, 60.0, 120.0, 180.0];

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    model: Study,
    #[rust]
    controller: Controller,
    #[rust]
    sessions: sessions::Sessions,
    #[rust]
    poll: Option<Timer>,
    #[rust]
    frame: NextFrame,
    #[rust]
    live_tool: Option<Pose>,
}

struct Study {
    workspace: Workspace,
    pose: Pose,
    target: Pose,
    target_synced: bool,
    preview_target: bool,
    speed_index: usize,
    pose_mode: usize,
    ik_xyz: Point,
    ik_rpy: [f64; 3],
    ik_axes: [Point; 3],
    ik_lock_orientation: bool,
    ik_auto_move: bool,
    ik_result: Result<IkSolution, IkError>,
    draw_c1: Option<(Point, [Point; 3])>,
    draw_c2: Option<Point>,
    draw_c3: Option<Point>,
    draw_shape_index: usize,
    draw_z_offset_mm: f64,
    draw_flip_normal: bool,
    draw_preview_trail: Vec<Point>,
    page: usize,
    enclosure: bool,
    zone: usize,
    cursor: f64,
    trail: Vec<Point>,
    play: Option<Instant>,
    notice: String,
    // Last displayed live measurement is retained and labelled when reports stop.
    measured: bool,
}
impl Default for Study {
    fn default() -> Self {
        let (ik_xyz, ik_axes) = flange_frame(STUDIO_POSE);
        let ik_rpy = frame_to_rpy(ik_axes);
        let (draw_c1, draw_c2, draw_c3, draw_z_offset_mm, draw_flip_normal) = load_draw_corners();
        Self {
            workspace: Workspace::default(),
            pose: STUDIO_POSE,
            target: STUDIO_POSE,
            target_synced: false,
            preview_target: false,
            speed_index: 1,
            pose_mode: 0,
            ik_xyz,
            ik_rpy,
            ik_axes,
            ik_lock_orientation: false,
            ik_auto_move: false,
            ik_result: Ok(IkSolution {
                joints: STUDIO_POSE,
                pos_err_mm: 0.0,
                rot_err_rad: 0.0,
                iterations: 0,
                converged: true,
            }),
            draw_c1,
            draw_c2,
            draw_c3,
            draw_shape_index: 2,
            draw_z_offset_mm,
            draw_flip_normal,
            draw_preview_trail: Vec::new(),
            page: 0,
            enclosure: false,
            zone: 0,
            cursor: 0.,
            trail: Vec::new(),
            play: None,
            notice: "".into(),
            measured: false,
        }
    }
}

fn point(p: Point) -> String {
    format!("{:.1}, {:.1}, {:.1}", p[0], p[1], p[2])
}
fn study_path() -> Result<PathBuf, String> {
    makepad_widgets::makepad_platform::home::app_data_dir("robot")
        .map(|d| d.join("workspace.study"))
        .ok_or_else(|| "No application data directory is available.".into())
}
fn draw_plane_path() -> Option<PathBuf> {
    makepad_widgets::makepad_platform::home::app_data_dir("robot")
        .map(|d| d.join("draw_plane.txt"))
}
fn last_host_path() -> Option<PathBuf> {
    makepad_widgets::makepad_platform::home::app_data_dir("robot")
        .map(|d| d.join("last_host.txt"))
}
fn save_last_host(ip: IpAddr) {
    let Some(path) = last_host_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, ip.to_string());
}
fn load_last_host() -> Option<IpAddr> {
    let path = last_host_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<IpAddr>().ok()
}
fn save_draw_corners(
    c1: Option<(Point, [Point; 3])>,
    c2: Option<Point>,
    c3: Option<Point>,
    z_off: f64,
    flip: bool,
) {
    let Some(path) = draw_plane_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = format!("z {z_off}\nflip {}\n", if flip { 1 } else { 0 });
    if let Some((p, a)) = c1 {
        out.push_str(&format!(
            "c1 {} {} {} {} {} {} {} {} {} {} {} {}\n",
            p[0], p[1], p[2], a[0][0], a[0][1], a[0][2], a[1][0], a[1][1], a[1][2], a[2][0], a[2][1], a[2][2]
        ));
    }
    if let Some(p) = c2 {
        out.push_str(&format!("c2 {} {} {}\n", p[0], p[1], p[2]));
    }
    if let Some(p) = c3 {
        out.push_str(&format!("c3 {} {} {}\n", p[0], p[1], p[2]));
    }
    let _ = std::fs::write(path, out);
}
fn load_draw_corners() -> (Option<(Point, [Point; 3])>, Option<Point>, Option<Point>, f64, bool) {
    let Some(path) = draw_plane_path() else {
        return (None, None, None, 0.0, false);
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None, None, 0.0, false);
    };
    let (mut c1, mut c2, mut c3, mut z, mut flip) = (None, None, None, 0.0, false);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["z", v] => {
                if let Ok(val) = v.parse::<f64>() {
                    if val.is_finite() { z = val; }
                }
            }
            ["flip", v] => flip = *v == "1",
            ["c1", rest @ ..] if rest.len() == 12 => {
                let nums: Result<Vec<f64>, _> = rest.iter().map(|s| s.parse::<f64>()).collect();
                if let Ok(n) = nums {
                    if n.iter().all(|v| v.is_finite()) {
                        c1 = Some((
                            [n[0], n[1], n[2]],
                            [[n[3], n[4], n[5]], [n[6], n[7], n[8]], [n[9], n[10], n[11]]],
                        ));
                    }
                }
            }
            ["c2", x, y, zv] => {
                if let (Ok(x), Ok(y), Ok(zv)) = (x.parse(), y.parse(), zv.parse()) {
                    c2 = Some([x, y, zv]);
                }
            }
            ["c3", x, y, zv] => {
                if let (Ok(x), Ok(y), Ok(zv)) = (x.parse(), y.parse(), zv.parse()) {
                    c3 = Some([x, y, zv]);
                }
            }
            _ => {}
        }
    }
    (c1, c2, c3, z, flip)
}
fn teach_ready(sample: &Sample) -> bool {
    sample.mode == 2 && matches!(sample.state, 0 | 2) && sample.error == 0 && sample.warning == 0
}
fn joint_paths() -> [&'static [LiveId]; 6] {
    [
        ids!(joint1),
        ids!(joint2),
        ids!(joint3),
        ids!(joint4),
        ids!(joint5),
        ids!(joint6),
    ]
}
fn jog_label_paths() -> [&'static [LiveId]; 6] {
    [
        ids!(jog_label_1),
        ids!(jog_label_2),
        ids!(jog_label_3),
        ids!(jog_label_4),
        ids!(jog_label_5),
        ids!(jog_label_6),
    ]
}
fn jog_buttons() -> [(usize, f64, &'static [LiveId]); 24] {
    [
        (0, -10.0, ids!(jog_1_m10)),
        (0, -2.0, ids!(jog_1_m2)),
        (0, 2.0, ids!(jog_1_p2)),
        (0, 10.0, ids!(jog_1_p10)),
        (1, -10.0, ids!(jog_2_m10)),
        (1, -2.0, ids!(jog_2_m2)),
        (1, 2.0, ids!(jog_2_p2)),
        (1, 10.0, ids!(jog_2_p10)),
        (2, -10.0, ids!(jog_3_m10)),
        (2, -2.0, ids!(jog_3_m2)),
        (2, 2.0, ids!(jog_3_p2)),
        (2, 10.0, ids!(jog_3_p10)),
        (3, -10.0, ids!(jog_4_m10)),
        (3, -2.0, ids!(jog_4_m2)),
        (3, 2.0, ids!(jog_4_p2)),
        (3, 10.0, ids!(jog_4_p10)),
        (4, -10.0, ids!(jog_5_m10)),
        (4, -2.0, ids!(jog_5_m2)),
        (4, 2.0, ids!(jog_5_p2)),
        (4, 10.0, ids!(jog_5_p10)),
        (5, -10.0, ids!(jog_6_m10)),
        (5, -2.0, ids!(jog_6_m2)),
        (5, 2.0, ids!(jog_6_p2)),
        (5, 10.0, ids!(jog_6_p10)),
    ]
}
fn ik_xyz_jog_buttons() -> [(usize, f64, &'static [LiveId]); 12] {
    [
        (0, -50.0, ids!(ik_x_m50)),
        (0, -10.0, ids!(ik_x_m10)),
        (0, 10.0, ids!(ik_x_p10)),
        (0, 50.0, ids!(ik_x_p50)),
        (1, -50.0, ids!(ik_y_m50)),
        (1, -10.0, ids!(ik_y_m10)),
        (1, 10.0, ids!(ik_y_p10)),
        (1, 50.0, ids!(ik_y_p50)),
        (2, -50.0, ids!(ik_z_m50)),
        (2, -10.0, ids!(ik_z_m10)),
        (2, 10.0, ids!(ik_z_p10)),
        (2, 50.0, ids!(ik_z_p50)),
    ]
}
fn ik_rpy_jog_buttons() -> [(usize, f64, &'static [LiveId]); 12] {
    [
        (0, -15.0, ids!(ik_r_m15)),
        (0, -5.0, ids!(ik_r_m5)),
        (0, 5.0, ids!(ik_r_p5)),
        (0, 15.0, ids!(ik_r_p15)),
        (1, -15.0, ids!(ik_p_m15)),
        (1, -5.0, ids!(ik_p_m5)),
        (1, 5.0, ids!(ik_p_p5)),
        (1, 15.0, ids!(ik_p_p15)),
        (2, -15.0, ids!(ik_y_m15)),
        (2, -5.0, ids!(ik_y_m5)),
        (2, 5.0, ids!(ik_y_p5)),
        (2, 15.0, ids!(ik_y_p15)),
    ]
}

fn clamp_joint_wire(i: usize, rad: f64) -> f64 {
    let (lo, hi) = kinematics::JOINT_LIMITS[i];
    rad.clamp(lo + 1e-4, hi - 1e-4)
}

fn check_move_path(ws: &Workspace, from: Pose, to: Pose) -> Result<(), String> {
    if !workspace::valid_measured_pose(from) || !workspace::valid_pose(to) {
        return Err("Target joint outside UF850 limits.".into());
    }
    let wire_to = to.map(|v| (v as f32) as f64);
    if !workspace::valid_pose(wire_to) {
        return Err("Quantized target joint outside UF850 limits.".into());
    }
    if let Some(conflict) = ws.conflict(to, 0.0) {
        return Err(conflict.message);
    }
    if !ws.zones.is_empty() {
        let sweep_from = workspace::clamp_to_limits(from);
        for (mid, margin) in workspace::sweep(sweep_from, to) {
            if let Some(conflict) = ws.conflict(mid, margin) {
                return Err(format!("Path · {}", conflict.message));
            }
        }
    }
    Ok(())
}

fn flange_arc(from: Pose, to: Pose) -> Vec<Point> {
    let max_deg = from
        .iter()
        .zip(to.iter())
        .map(|(&a, &b)| (a - b).abs().to_degrees())
        .fold(0.0, f64::max);
    if max_deg < 0.05 {
        return Vec::new();
    }
    let steps = (max_deg / 3.0).ceil().max(1.0) as usize;
    (0..=steps)
        .map(|i| {
            let q = workspace::interpolate(from, to, i as f64 / steps as f64);
            kinematics::joint_origins(q)[6]
        })
        .collect()
}

fn format_ik_error(err: &IkError) -> String {
    match err {
        IkError::InvalidInput => "Invalid IK target.".into(),
        IkError::Unreachable { pos_err_mm, .. } => format!("Unreachable: {pos_err_mm:.1} mm short"),
        IkError::JointLimit { joint, pos_err_mm, .. } => {
            format!("Joint limit J{} ({pos_err_mm:.1} mm short)", joint + 1)
        }
        IkError::SingularityFlip { joint, delta_deg, limit_deg } => {
            format!("Singularity flip: J{} Δ {delta_deg:.1}° > {limit_deg:.0}°", joint + 1)
        }
    }
}

fn mode_name(mode: u8) -> String {
    match mode {
        0 => "Position mode".into(),
        2 => "Manual mode".into(),
        m => format!("Mode {m}"),
    }
}

fn error_name(code: u8) -> String {
    match code {
        1 => "Error 1 (E-stop)".into(),
        2 => "Error 2 (Emergency IO)".into(),
        23 => "Error 23 (Joint limit)".into(),
        31 => "Error 31 (Collision)".into(),
        32 => "Error 32 (Over-speed)".into(),
        c => format!("Error {c}"),
    }
}

fn state_name(state: u8) -> &'static str {
    match state {
        0 => "ready",
        1 => "moving",
        2 => "idle",
        3 => "paused",
        4 => "stopped",
        5 => "reset",
        _ => "unknown",
    }
}

impl App {
    fn text(&self, cx: &mut Cx, id: &[LiveId], text: &str) {
        let w = self.ui.widget(cx, id);
        if w.text() != text {
            w.set_text(cx, text);
        }
    }
    fn corners_clear(&self, cx: &mut Cx) {
        self.text(cx, ids!(corner_a), "");
        self.text(cx, ids!(corner_b), "");
    }
    fn move_speed_deg_s(&self) -> f64 {
        MOVE_SPEEDS_DEG_S[self.model.speed_index.min(MOVE_SPEEDS_DEG_S.len() - 1)]
    }
    fn move_accel_rad_s2(&self) -> f64 {
        (self.move_speed_deg_s().to_radians() * 2.0)
            .clamp(DEFAULT_JOINT_ACCEL_RAD_S2, MAX_JOINT_ACCEL_RAD_S2.min(5.5))
    }
    fn active_draw_plane(&self) -> Result<DrawPlane, String> {
        if let (Some((p0, axes0)), Some(p1)) = (self.model.draw_c1, self.model.draw_c2) {
            DrawPlane::from_corners(
                p0,
                axes0,
                p1,
                self.model.draw_c3,
                self.model.draw_flip_normal,
                self.model.draw_z_offset_mm,
            )
        } else if self.model.draw_c1.is_none() && self.model.draw_c2.is_none() {
            Ok(DrawPlane::centered_horizontal(
                self.model.pose,
                120.0,
                self.model.draw_z_offset_mm,
            ))
        } else {
            Err("Capture Corner 1 and Corner 2 first (or Clear to draw around current tip).".into())
        }
    }
    fn refresh_draw_preview(&mut self) {
        let shape = DrawShape::from_index(self.model.draw_shape_index);
        if let Ok(plane) = self.active_draw_plane() {
            self.model.draw_preview_trail = build_draw_toolpath(&plane, shape, 12.0);
        } else {
            self.model.draw_preview_trail.clear();
        }
    }
    fn execute_draw_on_plane(&mut self) {
        let Link::Live(s) = self.controller.status() else {
            self.model.notice = "Connect to the UF850 first.".into();
            return;
        };
        if s.busy || s.state == 1 {
            self.model.notice = "Wait for the current motion to finish (or press STOP).".into();
            return;
        }
        let plane = match self.active_draw_plane() {
            Ok(p) => p,
            Err(e) => {
                self.model.notice = e;
                return;
            }
        };
        let shape = DrawShape::from_index(self.model.draw_shape_index);
        let pts = build_draw_toolpath(&plane, shape, 12.0);
        self.model.draw_preview_trail = pts.clone();
        let ws = &self.model.workspace;
        let waypoints = match solve_draw_waypoints(s.joints, &plane, &pts, |a, b| {
            check_move_path(ws, a, b)
        }) {
            Ok(w) => w,
            Err(e) => {
                self.model.notice = e;
                return;
            }
        };
        let speed = self.move_speed_deg_s().to_radians();
        // Keep drawing acceleration gentle (<= 2.0 rad/s^2) so taped-pencil strokes never trip Error 31
        let accel = self.move_accel_rad_s2().min(2.0);
        self.model.notice = self
            .controller
            .move_joint_path(s.joints, waypoints, speed, accel, true)
            .map(|_| {
                format!(
                    "Playing {} ({:.0}×{:.0} mm) at {:.0}°/s…",
                    shape.name(),
                    plane.width_mm,
                    plane.height_mm,
                    self.move_speed_deg_s()
                )
            })
            .unwrap_or_else(|e| e);
    }
    fn sync_ik_from_pose(&mut self, q: Pose) {
        let (xyz, axes) = flange_frame(q);
        self.model.ik_xyz = xyz;
        self.model.ik_axes = axes;
        self.model.ik_rpy = frame_to_rpy(axes);
        self.model.ik_result = Ok(IkSolution {
            joints: q,
            pos_err_mm: 0.0,
            rot_err_rad: 0.0,
            iterations: 0,
            converged: true,
        });
    }
    fn clear_ik_auto_move(&mut self, cx: &mut Cx) {
        if self.model.ik_auto_move {
            self.model.ik_auto_move = false;
        }
        self.ui
            .check_box(cx, ids!(ik_auto_move))
            .set_active(cx, false, Animate::No);
    }
    fn update_ik_target(&mut self, offline: bool) {
        let seed = if offline {
            self.model.pose
        } else {
            self.model.target
        };
        let target = IkTarget {
            xyz: self.model.ik_xyz,
            axes: self.model.ik_axes,
            lock_orientation: self.model.ik_lock_orientation,
        };
        let res = solve_ik_full_space(target, seed, IK_MAX_STEP_JUMP_RAD);
        if let Ok(sol) = res {
            if offline {
                self.model.pose = sol.joints;
            } else {
                self.model.target = sol.joints;
                self.model.target_synced = true;
            }
            if !self.model.ik_lock_orientation {
                let (_, axes) = flange_frame(sol.joints);
                self.model.ik_axes = axes;
                self.model.ik_rpy = frame_to_rpy(axes);
            }
        }
        self.model.ik_result = res;
    }
    fn execute_ik_target_move(&mut self) {
        self.model.preview_target = false;
        let Link::Live(s) = self.controller.status() else {
            self.model.notice = "Connect to the UF850 first.".into();
            return;
        };
        if !s.move_ready() {
            self.model.notice = "Enable Position mode (idle) before moving.".into();
            return;
        }
        if let Err(err) = &self.model.ik_result {
            self.model.notice = format!("IK move blocked: {}", format_ik_error(err));
            return;
        }
        let max_rad = s
            .joints
            .iter()
            .zip(self.model.target.iter())
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0, f64::max);
        if max_rad < 1e-4 {
            self.model.notice = "Arm is already at the IK target.".into();
            return;
        }
        if let Err(e) = check_move_path(&self.model.workspace, s.joints, self.model.target) {
            self.model.notice = format!("IK move blocked: {e}");
            return;
        }
        let speed = self.move_speed_deg_s().to_radians();
        let accel = self.move_accel_rad_s2();
        self.model.notice = self
            .controller
            .move_joint(s.joints, self.model.target, speed, accel)
            .map(|_| format!("Moving to IK target at {:.0}°/s…", self.move_speed_deg_s()))
            .unwrap_or_else(|e| e);
    }
    fn issue_cartesian_jog(&mut self, d_xyz: Point, d_rpy: [f64; 3]) {
        self.model.preview_target = false;
        let Link::Live(s) = self.controller.status() else {
            self.model.notice = "Connect to the UF850 first.".into();
            return;
        };
        let (cur_xyz, cur_axes) = flange_frame(s.joints);
        let target_xyz = [
            cur_xyz[0] + d_xyz[0],
            cur_xyz[1] + d_xyz[1],
            cur_xyz[2] + d_xyz[2],
        ];
        let has_rot = d_rpy.iter().any(|&v| v.abs() > 1e-9);
        let target_axes = if has_rot {
            compose_axes(rpy_to_axes(d_rpy), cur_axes)
        } else {
            cur_axes
        };
        let lock = has_rot || self.model.ik_lock_orientation;
        let res = solve_ik(
            IkTarget {
                xyz: target_xyz,
                axes: target_axes,
                lock_orientation: lock,
            },
            s.joints,
            Some(IK_MAX_STEP_JUMP_RAD),
        );
        let sol = match res {
            Ok(sol) => sol,
            Err(err) => {
                self.model.ik_result = Err(err.clone());
                self.model.notice = format!("IK jog refused: {}", format_ik_error(&err));
                return;
            }
        };
        if let Err(e) = check_move_path(&self.model.workspace, s.joints, sol.joints) {
            self.model.notice = format!("IK jog refused: {e}");
            return;
        }
        let speed = self.move_speed_deg_s().to_radians();
        let accel = self.move_accel_rad_s2();
        self.model.target = sol.joints;
        self.model.target_synced = true;
        self.sync_ik_from_pose(sol.joints);
        self.model.notice = self
            .controller
            .move_joint(s.joints, sol.joints, speed, accel)
            .map(|_| format!("IK step moving at {:.0}°/s…", self.move_speed_deg_s()))
            .unwrap_or_else(|e| e);
    }
    fn refresh(&mut self, cx: &mut Cx) {
        let link = self.controller.status();
        let offline = matches!(link, Link::Disconnected);
        let live = match &link {
            Link::Live(s) => Some(s),
            _ => None,
        };
        if self.live_tool != live.map(|s| s.tcp_offset) {
            self.corners_clear(cx);
            self.live_tool = live.map(|s| s.tcp_offset);
        }
        if let Some(s) = live {
            self.model.pose = s.joints;
            self.model.measured = true;
            if !self.model.target_synced {
                self.model.target = s.joints;
                self.model.target_synced = true;
                self.sync_ik_from_pose(s.joints);
                self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
            }
        }
        let ik_active = self.model.page == 0 && self.model.pose_mode == 1;
        self.text(
            cx,
            ids!(viewport_hint),
            if ik_active {
                "Drag cyan handle for IK  ·  Drag background to orbit  ·  Shift+drag to pan"
            } else {
                "Drag to orbit  ·  Scroll to zoom"
            },
        );
        let previewing = !offline && self.model.page == 0 && self.model.preview_target;
        let q = if previewing {
            self.model.target
        } else {
            self.model.pose
        };
        let tcp = if previewing {
            None
        } else {
            live.map(|s| s.tcp_mm)
        };
        let msg = if previewing {
            "PREVIEWING TARGET · NOT LIVE POSE"
        } else {
            match &link {
                Link::Disconnected => "Offline preview",
                Link::Connecting if self.model.measured => {
                    "Waiting for telemetry · last pose frozen"
                }
                Link::Connecting => "Connecting · preview only",
                Link::Live(_) => "Live · measured pose",
                Link::Fault(_) if self.model.measured => "Link lost · last pose frozen",
                Link::Fault(_) => "Link unavailable · preview only",
            }
        };
        self.text(cx, ids!(link_badge), msg);
        let stop_visible = !offline;
        let stop_enabled = matches!(link, Link::Live(_))
            || (matches!(link, Link::Connecting) && self.model.measured);
        self.ui.widget(cx, ids!(quick_stop)).set_visible(cx, stop_visible);
        self.ui.button(cx, ids!(quick_stop)).set_enabled(cx, stop_enabled);
        self.ui.button(cx, ids!(stop)).set_enabled(cx, stop_enabled);

        self.text(
            cx,
            ids!(connect),
            if offline {
                "Connect over Ethernet"
            } else {
                "Disconnect"
            },
        );
        let detail = match &link {
            Link::Live(s) => format!(
                "{} · state {} ({}) · error {} · warning {}{}",
                mode_name(s.mode),
                s.state,
                state_name(s.state),
                s.error,
                s.warning,
                if s.notice.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", s.notice)
                }
            ),
            Link::Fault(e) => e.to_owned(),
            _ => msg.into(),
        };
        self.text(cx, ids!(details), &detail);

        let can_enable = live.is_some_and(|s| {
            !s.busy && s.state != 1 && self.controller.capture_status().is_none()
        });
        let can_disable = live.is_some_and(|s| !s.busy);
        let move_ready = live.is_some_and(Sample::move_ready);

        for id in [ids!(arm_enable), ids!(pose_enable), ids!(arm_manual), ids!(pose_manual), ids!(draw_manual)] {
            self.ui.button(cx, id).set_enabled(cx, can_enable);
        }
        for id in [ids!(arm_disable), ids!(pose_disable)] {
            self.ui.button(cx, id).set_enabled(cx, can_disable);
        }
        let has_err = live.is_some_and(|s| s.error != 0);
        self.text(cx, ids!(pose_enable), if has_err { "Clear Err" } else { "Enable" });

        let arm_hint = match live {
            Some(s) if s.error != 0 => format!(
                "{} active — click Clear Err / Enable (Pos) or Hand-guide to recover.",
                error_name(s.error)
            ),
            Some(s) if s.state == 4 => {
                "Servos stopped (state 4). Press Enable to move or Hand-guide to move by hand."
                    .into()
            }
            Some(s) if s.mode == 2 && matches!(s.state, 0 | 2) => {
                "Hand-guiding ON — grab the arm and move it freely! Touch Corner 1/2/3, then press Enable (Pos)."
                    .into()
            }
            Some(s) if s.move_ready() => format!(
                "Position mode ready · {}°/s cap.",
                self.move_speed_deg_s() as u32
            ),
            Some(s) => format!("{} · {} ({})", mode_name(s.mode), state_name(s.state), s.state),
            None => "Connect to clear errors, enable position mode, switch to hand-guiding, or disable servos.".into(),
        };
        self.text(cx, ids!(arm_mode_hint), &arm_hint);
        self.text(cx, ids!(live_motion_status), &arm_hint);
        self.text(cx, ids!(draw_motion_status), &arm_hint);

        // Draw tab status & button states
        self.ui.drop_down(cx, ids!(draw_speed)).set_selected_item(cx, self.model.speed_index);
        self.ui.drop_down(cx, ids!(speed_cap)).set_selected_item(cx, self.model.speed_index);
        self.text(
            cx,
            ids!(draw_c1),
            if self.model.draw_c1.is_some() { "Corner 1 ✓" } else { "Corner 1" },
        );
        self.text(
            cx,
            ids!(draw_c2),
            if self.model.draw_c2.is_some() { "Corner 2 ✓" } else { "Corner 2" },
        );
        self.text(
            cx,
            ids!(draw_c3),
            if self.model.draw_c3.is_some() { "Corner 3 ✓" } else { "Corner 3" },
        );
        let plane_desc = match (self.model.draw_c1, self.model.draw_c2, self.model.draw_c3) {
            (None, None, _) => {
                "No corners set yet: press Hand-guide and capture Corner 1 & 2 (plus optional 3), OR press Draw! to draw 120 mm centered here."
                    .into()
            }
            (Some(_), None, _) => {
                "Corner 1 captured — move pencil to bottom-right edge and click Corner 2.".into()
            }
            (None, Some(_), _) => {
                "Corner 2 captured — move pencil to bottom-left origin and click Corner 1.".into()
            }
            (Some(_), Some(_), c3) => match self.active_draw_plane() {
                Ok(p) => format!(
                    "{} plane: {:.0} × {:.0} mm · tilt {:.1}° · ready to draw!",
                    if c3.is_some() { "3-corner" } else { "2-corner" },
                    p.width_mm,
                    p.height_mm,
                    p.tilt_deg()
                ),
                Err(e) => format!("Invalid plane: {e}"),
            },
        };
        self.text(cx, ids!(draw_plane_info), &plane_desc);
        self.text(
            cx,
            ids!(draw_nudge_info),
            &format!(
                "Touch offset: {:+.1} mm  ·  Pen lift: 12 mm{}",
                self.model.draw_z_offset_mm,
                if self.model.draw_flip_normal { " (flipped)" } else { "" }
            ),
        );
        for id in [ids!(draw_c1), ids!(draw_c2), ids!(draw_c3)] {
            self.ui.button(cx, id).set_enabled(cx, live.is_some());
        }
        self.ui
            .button(cx, ids!(draw_go))
            .set_enabled(cx, can_enable && self.active_draw_plane().is_ok());

        let limits = live
            .and_then(|s| s.slow)
            .map(|l| {
                format!(
                    "Reduced mode {} · {:.1} mm/s · {:.2}°/s",
                    if l.enabled { "on" } else { "off" },
                    l.tcp_mm_s,
                    l.joint_deg_s
                )
            })
            .unwrap_or_else(|| "Reduced limits unavailable.".into());
        self.text(
            cx,
            ids!(limits),
            &format!(
                "{limits}\nApply caps of 10 mm/s and 2°/s. Lower existing limits are retained."
            ),
        );
        self.ui.button(cx, ids!(slow)).set_enabled(
            cx,
            live.is_some_and(|s| !s.busy && s.warning == 0 && s.error == 0 && matches!(s.state, 2 | 4)),
        );
        let ready = live.is_some_and(teach_ready);
        for id in [ids!(capture_a), ids!(capture_b)] {
            self.ui.button(cx, id).set_enabled(cx, ready);
        }
        self.ui
            .button(cx, ids!(record_pose))
            .set_enabled(cx, offline || ready || move_ready);
        self.ui
            .button(cx, ids!(remove_pose))
            .set_enabled(cx, offline && !self.model.workspace.poses.is_empty());
        self.ui
            .button(cx, ids!(preview_path))
            .set_enabled(cx, offline && self.model.workspace.poses.len() > 1);
        self.ui
            .button(cx, ids!(remove_zone))
            .set_enabled(cx, !self.model.workspace.zones.is_empty());
        for (i, id) in [
            ids!(pose_panel),
            ids!(draw_panel),
            ids!(path_panel),
            ids!(sessions_panel),
            ids!(zones_panel),
            ids!(control_panel),
        ]
        .into_iter()
        .enumerate()
        {
            self.ui.view(cx, id).set_visible(cx, i == self.model.page);
        }
        self.ui.widget(cx, ids!(pose_title)).set_visible(cx, offline);
        self.ui.widget(cx, ids!(pose_hint)).set_visible(cx, offline);
        self.ui.view(cx, ids!(live_header)).set_visible(cx, !offline);
        self.ui.view(cx, ids!(joints_mode_panel)).set_visible(cx, self.model.pose_mode == 0);
        self.ui.view(cx, ids!(ik_mode_panel)).set_visible(cx, self.model.pose_mode == 1);
        self.ui.view(cx, ids!(live_controls)).set_visible(cx, !offline);
        self.ui.view(cx, ids!(live_target_actions)).set_visible(cx, !offline);
        self.ui.view(cx, ids!(ik_live_jog)).set_visible(cx, !offline);
        self.ui.view(cx, ids!(ik_live_actions)).set_visible(cx, !offline);
        self.ui.view(cx, ids!(ik_rpy_sliders)).set_visible(cx, self.model.ik_lock_orientation);
        self.ui
            .widget(cx, ids!(scrub))
            .set_visible(cx, offline && self.model.workspace.poses.len() > 1);
        self.text(
            cx,
            ids!(pose_hint),
            if self.model.pose_mode == 1 {
                if offline {
                    "Drag the cyan 3D handle or XYZ/RPY sliders to solve 6-DOF IK."
                } else {
                    "Drag the cyan 3D handle or tap Cartesian jog buttons; Move IK Target sends verified motion."
                }
            } else if offline {
                "Drag a joint to pose the preview."
            } else {
                "Jog live joints below, or drag Target sliders to stage a pose and press Move to Target."
            },
        );

        // Live joint jog readouts and enablement
        for (i, id) in jog_label_paths().into_iter().enumerate() {
            self.text(cx, id, &format!("J{} {:>6.1}°", i + 1, self.model.pose[i].to_degrees()));
        }
        for (_, _, id) in jog_buttons() {
            self.ui.button(cx, id).set_enabled(cx, move_ready);
        }

        // IK live readout & Cartesian jog buttons
        let (live_xyz, live_axes) = flange_frame(self.model.pose);
        let live_rpy = frame_to_rpy(live_axes);
        self.text(
            cx,
            ids!(ik_live_readout),
            &format!(
                "Flange  X {:.1}  Y {:.1}  Z {:.1} mm\nRPY     R {:.1}°  P {:.1}°  Y {:.1}°",
                live_xyz[0],
                live_xyz[1],
                live_xyz[2],
                live_rpy[0].to_degrees(),
                live_rpy[1].to_degrees(),
                live_rpy[2].to_degrees()
            ),
        );
        self.text(cx, ids!(ik_lbl_x), &format!("X {:>5.0}", live_xyz[0]));
        self.text(cx, ids!(ik_lbl_y), &format!("Y {:>5.0}", live_xyz[1]));
        self.text(cx, ids!(ik_lbl_z), &format!("Z {:>5.0}", live_xyz[2]));
        self.text(cx, ids!(ik_lbl_r), &format!("R {:>4.0}°", live_rpy[0].to_degrees()));
        self.text(cx, ids!(ik_lbl_p), &format!("P {:>4.0}°", live_rpy[1].to_degrees()));
        self.text(cx, ids!(ik_lbl_yaw), &format!("W {:>4.0}°", live_rpy[2].to_degrees()));
        for (_, _, id) in ik_xyz_jog_buttons() {
            self.ui.button(cx, id).set_enabled(cx, move_ready);
        }
        for (_, _, id) in ik_rpy_jog_buttons() {
            self.ui.button(cx, id).set_enabled(cx, move_ready);
        }

        // Sync IK target sliders
        for (id, val) in [
            (ids!(ik_x), self.model.ik_xyz[0]),
            (ids!(ik_y), self.model.ik_xyz[1]),
            (ids!(ik_z), self.model.ik_xyz[2]),
            (ids!(ik_roll), self.model.ik_rpy[0].to_degrees()),
            (ids!(ik_pitch), self.model.ik_rpy[1].to_degrees()),
            (ids!(ik_yaw), self.model.ik_rpy[2].to_degrees()),
        ] {
            let slider = self.ui.slider(cx, id);
            if slider.value().is_none_or(|a| (a - val).abs() > 0.05) {
                slider.set_value(cx, val);
            }
        }

        // Joint sliders show pose offline, staged target online
        let slider_pose = if offline {
            self.model.pose
        } else {
            self.model.target
        };
        for (id, v) in joint_paths().into_iter().zip(slider_pose) {
            let slider = self.ui.slider(cx, id);
            if slider
                .value()
                .is_none_or(|a| (a - v.to_degrees()).abs() > 0.01)
            {
                slider.set_value(cx, v.to_degrees());
            }
        }

        // Recorded poses dropdown for loading staged target
        let mut rec_labels = vec!["Load recorded…".to_string()];
        for i in 0..self.model.workspace.poses.len() {
            rec_labels.push(format!("Pose {:02}", i + 1));
        }
        let rec_dd = self.ui.drop_down(cx, ids!(target_recorded));
        rec_dd.set_labels(cx, rec_labels);

        // Target path check & Move to Target enablement
        let (target_info, can_move_target) = if let Some(s) = live {
            let max_rad = s
                .joints
                .iter()
                .zip(self.model.target.iter())
                .map(|(&a, &b)| (a - b).abs())
                .fold(0.0, f64::max);
            let max_deg = max_rad.to_degrees();
            let speed = self.move_speed_deg_s();
            let est_s = max_deg / speed;
            match check_move_path(&self.model.workspace, s.joints, self.model.target) {
                Ok(()) if max_rad < 1e-4 => (
                    "Target matches current live pose.".into(),
                    false,
                ),
                Ok(()) => (
                    format!("Max Δ {max_deg:.1}° · ~{est_s:.1} s at {speed:.0}°/s · path clear"),
                    move_ready,
                ),
                Err(reason) => (format!("Blocked: {reason}"), false),
            }
        } else {
            ("Connect to stage and execute target moves.".into(), false)
        };
        self.text(cx, ids!(target_preview_info), &target_info);
        self.ui.button(cx, ids!(target_sync)).set_enabled(cx, live.is_some());
        self.ui.button(cx, ids!(move_to_target)).set_enabled(cx, can_move_target);

        let (ik_status_msg, can_move_ik) = match &self.model.ik_result {
            Ok(sol) => {
                if let Some(s) = live {
                    let max_rad = s
                        .joints
                        .iter()
                        .zip(self.model.target.iter())
                        .map(|(&a, &b)| (a - b).abs())
                        .fold(0.0, f64::max);
                    match check_move_path(&self.model.workspace, s.joints, self.model.target) {
                        Ok(()) if max_rad < 1e-4 => (
                            format!("Converged · {:.2} mm · at live pose", sol.pos_err_mm),
                            false,
                        ),
                        Ok(()) => (
                            format!(
                                "Converged · {:.2} mm · max Δ {:.1}° · path clear",
                                sol.pos_err_mm,
                                max_rad.to_degrees()
                            ),
                            move_ready,
                        ),
                        Err(reason) => (format!("Blocked: {reason}"), false),
                    }
                } else {
                    (
                        format!(
                            "Converged · {:.2} mm · {:.2}° ({} iters)",
                            sol.pos_err_mm,
                            sol.rot_err_rad.to_degrees(),
                            sol.iterations
                        ),
                        false,
                    )
                }
            }
            Err(err) => (format_ik_error(err), false),
        };
        self.text(cx, ids!(ik_status), &ik_status_msg);
        self.ui.button(cx, ids!(ik_sync)).set_enabled(cx, live.is_some());
        self.ui.button(cx, ids!(ik_move)).set_enabled(cx, can_move_ik);

        let preview_label = if self.model.preview_target {
            "Show Live 3D"
        } else {
            "Preview 3D"
        };
        self.text(cx, ids!(preview_target), preview_label);
        self.text(cx, ids!(ik_preview), preview_label);

        let part = if previewing {
            "Staged target flange"
        } else if tcp.is_some() {
            "Measured TCP"
        } else if !offline && self.model.measured {
            "Last measured joints · nominal flange"
        } else {
            "Preview flange"
        };
        self.session_controls(cx, &link);
        if self.replay_visible() {
            if let Some(mut scene) = self
                .ui
                .widget(cx, ids!(scene))
                .borrow_mut::<scene::RobotScene>()
            {
                scene.set_ik_handle(cx, None, None);
            }
            self.paint_replay(cx);
        } else {
            let planned_arc = if !offline && self.model.page == 0 && live.is_some() {
                flange_arc(self.model.pose, self.model.target)
            } else {
                Vec::new()
            };
            let trail = if self.model.page == 1 {
                &self.model.draw_preview_trail[..]
            } else if self.model.page == 2 {
                &self.model.trail[..]
            } else {
                &planned_arc[..]
            };
            self.draw_pose(cx, q, tcp, part, trail, None);
            if let Some(mut scene) = self
                .ui
                .widget(cx, ids!(scene))
                .borrow_mut::<scene::RobotScene>()
            {
                let draw_vis = if self.model.page == 1 {
                    self.active_draw_plane()
                        .ok()
                        .map(|p| (p.corners_3d(), p.n_hat))
                } else {
                    None
                };
                scene.set_draw_plane(cx, draw_vis);
                if ik_active {
                    let handle = scene::IkHandle {
                        origin: self.model.ik_xyz,
                        axes: self.model.ik_axes,
                        lock_orientation: self.model.ik_lock_orientation,
                        valid: self.model.ik_result.is_ok(),
                    };
                    let preview_q = (!offline && !previewing && self.model.ik_result.is_ok())
                        .then_some(self.model.target);
                    scene.set_ik_handle(cx, Some(handle), preview_q);
                } else {
                    scene.set_ik_handle(cx, None, None);
                }
            }
        }
        let n = self.model.workspace.poses.len();
        self.text(
            cx,
            ids!(sequence),
            &match n {
                0 => "No poses recorded.".into(),
                1 => "1 pose recorded.".into(),
                _ => format!("{n} poses · preview path"),
            },
        );
        self.text(
            cx,
            ids!(preview_path),
            if self.model.play.is_some() {
                "Pause preview"
            } else {
                "Play preview"
            },
        );
        self.text(cx, ids!(notice), &self.model.notice);
    }
    fn draw_pose(
        &self,
        cx: &mut Cx,
        q: Pose,
        tcp: Option<Point>,
        part: &str,
        trail: &[Point],
        event: Option<&recording::ClearanceEvent>,
    ) {
        let xyz = tcp.unwrap_or_else(|| kinematics::joint_origins(q)[6]);
        self.text(
            cx,
            ids!(point_label),
            &format!(
                "{part}     X   {:.1}      Y   {:.1}      Z   {:.1}   mm",
                xyz[0], xyz[1], xyz[2]
            ),
        );
        let conflict = self.model.workspace.conflict(q, 0.);
        let summary = event
            .map(|e| e.message.as_str())
            .or_else(|| conflict.as_ref().map(|v| v.message.as_str()))
            .unwrap_or(if self.model.workspace.has_enclosure() {
                "Bare arm within preview zones · 12 mm margin"
            } else {
                "No enclosure defined · bare-arm preview"
            });
        self.text(cx, ids!(clearance), summary);
        let zones: Vec<_> = self
            .model
            .workspace
            .zones
            .iter()
            .map(|z| (z.enclosure, z.bounds.0, z.bounds.1))
            .collect();
        if let Some(mut scene) = self
            .ui
            .widget(cx, ids!(scene))
            .borrow_mut::<scene::RobotScene>()
        {
            scene.set_scene(
                cx,
                q,
                &zones,
                event
                    .and_then(|e| e.link)
                    .or_else(|| conflict.as_ref().and_then(|v| v.link)),
            );
            scene.set_tool_tip(cx, tcp);
            scene.set_trail(cx, trail);
        }
    }
    fn zone_list(&mut self, cx: &mut Cx) {
        let mut labels = self.model.workspace.zone_names();
        if labels.is_empty() {
            labels.push("No zones".into());
        }
        let id = self.model.zone.min(labels.len() - 1);
        self.model.zone = id;
        let list = self.ui.drop_down(cx, ids!(zone_list));
        list.set_labels(cx, labels);
        list.set_selected_item(cx, id);
        let desc = self
            .model
            .workspace
            .zones
            .get(id)
            .map(|z| format!("A   {}\nB   {}", point(z.bounds.0), point(z.bounds.1)))
            .unwrap_or_default();
        self.text(cx, ids!(zone_coords), &desc);
    }
    fn seek(&mut self, cx: &mut Cx, cursor: f64) {
        let poses = &self.model.workspace.poses;
        if poses.len() < 2 {
            return;
        }
        self.model.cursor = cursor.clamp(0., (poses.len() - 1) as f64);
        let first = (self.model.cursor.floor() as usize).min(poses.len() - 2);
        self.model.pose = workspace::interpolate(
            poses[first],
            poses[first + 1],
            self.model.cursor - first as f64,
        );
        self.ui
            .slider(cx, ids!(scrub))
            .set_value(cx, self.model.cursor * 100. / (poses.len() - 1) as f64);
        self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
    }
    fn tick(&mut self, cx: &mut Cx) {
        let Some(last) = self.model.play else { return };
        let n = self.model.workspace.poses.len();
        if n < 2 || !matches!(self.controller.status(), Link::Disconnected) {
            self.model.play = None;
            return;
        }
        let i = (self.model.cursor.floor() as usize).min(n - 2);
        let pair = &self.model.workspace.poses[i..=i + 1];
        let largest = pair[0]
            .iter()
            .zip(pair[1])
            .map(|(&a, b)| (a - b).abs().to_degrees())
            .fold(0., f64::max);
        let seconds = (largest / 2.).max(0.4);
        let now = Instant::now();
        self.seek(
            cx,
            (self.model.cursor + (now - last).as_secs_f64() / seconds).min((i + 1) as f64),
        );
        if self.model.cursor >= (n - 1) as f64 {
            self.model.play = None;
        } else {
            self.model.play = Some(now);
            self.frame = cx.new_next_frame();
        }
        self.refresh(cx);
    }
    fn issue_jog(&mut self, joint: usize, delta_deg: f64) {
        self.model.preview_target = false;
        let Link::Live(s) = self.controller.status() else {
            self.model.notice = "Connect to the UF850 first.".into();
            return;
        };
        let mut target = s.joints;
        for i in 0..6 {
            if i != joint {
                let (lo, hi) = kinematics::JOINT_LIMITS[i];
                if target[i] < lo || target[i] > hi {
                    target[i] = clamp_joint_wire(i, target[i]);
                }
            }
        }
        target[joint] += delta_deg.to_radians();
        let (lo, hi) = kinematics::JOINT_LIMITS[joint];
        if !(lo..=hi).contains(&target[joint]) {
            self.model.notice = format!(
                "Refused J{} {:+.0}° jog: exceeds joint limit ({:.1}°..{:.1}°).",
                joint + 1,
                delta_deg,
                lo.to_degrees(),
                hi.to_degrees()
            );
            return;
        }
        if let Err(e) = check_move_path(&self.model.workspace, s.joints, target) {
            self.model.notice = format!("Refused jog: {e}");
            return;
        }
        let speed = self.move_speed_deg_s().to_radians();
        let accel = self.move_accel_rad_s2();
        self.model.target = target;
        self.sync_ik_from_pose(target);
        self.model.notice = self
            .controller
            .move_joint(s.joints, target, speed, accel)
            .map(|_| {
                format!(
                    "Jogging J{} {:+.0}° at {:.0}°/s…",
                    joint + 1,
                    delta_deg,
                    self.move_speed_deg_s()
                )
            })
            .unwrap_or_else(|e| e);
    }
}
impl MatchEvent for App {
    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        // Handle only actual app actions. There is no background render loop for
        // an idle offline viewport.
        let offline = matches!(self.controller.status(), Link::Disconnected);
        macro_rules! click {
            ($id:ident) => {
                self.ui.button(cx, ids!($id)).clicked(actions)
            };
        }
        if self.handle_session_actions(cx, actions) {
            self.refresh(cx);
            return;
        }

        // Handle 3D viewport IK drag actions first
        let scene_uid = self.ui.widget(cx, ids!(scene)).widget_uid();
        let mut scene_handled = false;
        for action in actions.filter_widget_actions_cast::<scene::RobotSceneAction>(scene_uid) {
            match action {
                scene::RobotSceneAction::IkDragged(xyz) => {
                    self.model.play = None;
                    self.model.ik_xyz = xyz;
                    self.update_ik_target(offline);
                    scene_handled = true;
                }
                scene::RobotSceneAction::IkDragEnd => {
                    if !offline {
                        if self.model.ik_auto_move {
                            self.execute_ik_target_move();
                        } else if let Err(err) = &self.model.ik_result {
                            self.model.notice = format!(
                                "IK unreachable ({}) — try Position Only or drag closer.",
                                format_ik_error(err)
                            );
                        } else if !matches!(self.controller.status(), Link::Live(s) if s.move_ready()) {
                            self.model.notice =
                                "IK target staged — press Enable, then click Move IK Target (or tick Auto-move)."
                                    .into();
                        } else {
                            self.model.notice =
                                "IK target staged — click Move IK Target (or tick Auto-move on 3D release)."
                                    .into();
                        }
                    }
                    scene_handled = true;
                }
                scene::RobotSceneAction::None => {}
            }
        }
        if scene_handled {
            self.refresh(cx);
            return;
        }

        if click!(stop) || click!(quick_stop) {
            self.model.preview_target = false;
            self.clear_ik_auto_move(cx);
            self.model.notice = self
                .controller
                .request_stop()
                .map(|_| "STOP requested over Ethernet.".into())
                .unwrap_or_else(|e| e);
        } else if click!(arm_enable) || click!(pose_enable) {
            self.model.preview_target = false;
            self.model.notice = self
                .controller
                .enable_position()
                .map(|_| "Clearing errors and enabling Position mode…".into())
                .unwrap_or_else(|e| e);
        } else if click!(arm_manual) || click!(pose_manual) || click!(draw_manual) {
            self.model.preview_target = false;
            self.clear_ik_auto_move(cx);
            self.model.notice = self
                .controller
                .enable_manual()
                .map(|_| "Hand-guiding enabled — grab the arm and move it gently by hand!".into())
                .unwrap_or_else(|e| e);
        } else if click!(draw_c1) {
            let (xyz, axes) = flange_frame(self.model.pose);
            self.model.draw_c1 = Some((xyz, axes));
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
            self.model.notice = format!("Corner 1 (origin) captured at {} mm.", point(xyz));
        } else if click!(draw_c2) {
            let (xyz, _) = flange_frame(self.model.pose);
            self.model.draw_c2 = Some(xyz);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
            self.model.notice = format!("Corner 2 (+X right) captured at {} mm.", point(xyz));
        } else if click!(draw_c3) {
            let (xyz, _) = flange_frame(self.model.pose);
            self.model.draw_c3 = Some(xyz);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
            self.model.notice = format!("Corner 3 (+Y top) captured at {} mm.", point(xyz));
        } else if click!(draw_clear) {
            self.model.draw_c1 = None;
            self.model.draw_c2 = None;
            self.model.draw_c3 = None;
            self.model.draw_z_offset_mm = 0.0;
            self.model.draw_flip_normal = false;
            save_draw_corners(None, None, None, 0.0, false);
            self.model.draw_preview_trail.clear();
            self.model.notice = "Cleared drawing plane corners.".into();
        } else if let Some(v) = self.ui.drop_down(cx, ids!(draw_shape)).changed(actions) {
            self.model.draw_shape_index = v;
            self.refresh_draw_preview();
            self.model.notice = format!(
                "Selected shape: {}.",
                DrawShape::from_index(v).name()
            );
        } else if click!(draw_preview) {
            match self.active_draw_plane() {
                Ok(plane) => {
                    let shape = DrawShape::from_index(self.model.draw_shape_index);
                    let pts = build_draw_toolpath(&plane, shape, 12.0);
                    self.model.draw_preview_trail = pts.clone();
                    let ws = &self.model.workspace;
                    match solve_draw_waypoints(self.model.pose, &plane, &pts, |a, b| {
                        check_move_path(ws, a, b)
                    }) {
                        Ok(wps) => {
                            self.model.notice = format!(
                                "Preview ready: {} ({} waypoints, {:.0}×{:.0} mm) — all points reachable!",
                                shape.name(),
                                wps.len(),
                                plane.width_mm,
                                plane.height_mm
                            );
                        }
                        Err(e) => self.model.notice = e,
                    }
                }
                Err(e) => self.model.notice = e,
            }
        } else if click!(draw_go) {
            self.execute_draw_on_plane();
        } else if click!(draw_nudge_m2) {
            self.model.draw_z_offset_mm = (self.model.draw_z_offset_mm - 2.0).clamp(-30.0, 50.0);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
        } else if click!(draw_nudge_m05) {
            self.model.draw_z_offset_mm = (self.model.draw_z_offset_mm - 0.5).clamp(-30.0, 50.0);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
        } else if click!(draw_nudge_p05) {
            self.model.draw_z_offset_mm = (self.model.draw_z_offset_mm + 0.5).clamp(-30.0, 50.0);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
        } else if click!(draw_nudge_p2) {
            self.model.draw_z_offset_mm = (self.model.draw_z_offset_mm + 2.0).clamp(-30.0, 50.0);
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
        } else if click!(draw_flip) {
            self.model.draw_flip_normal = !self.model.draw_flip_normal;
            save_draw_corners(self.model.draw_c1, self.model.draw_c2, self.model.draw_c3, self.model.draw_z_offset_mm, self.model.draw_flip_normal);
            self.refresh_draw_preview();
            self.model.notice = "Flipped pen-lift normal direction (see arrow in 3D).".into();
        } else if let Some(v) = self.ui.drop_down(cx, ids!(draw_speed)).changed(actions) {
            self.model.speed_index = v.min(MOVE_SPEEDS_DEG_S.len() - 1);
            let deg_s = self.move_speed_deg_s();
            self.model.notice = format!("Drawing speed set to {:.0}°/s.", deg_s);
        } else if click!(arm_disable) || click!(pose_disable) {
            self.model.preview_target = false;
            self.clear_ik_auto_move(cx);
            self.model.notice = self
                .controller
                .disable_servos()
                .map(|_| "Stopping and disabling servos…".into())
                .unwrap_or_else(|e| e);
        } else if let Some(v) = self
            .ui
            .segmented_control(cx, ids!(pose_mode))
            .selected(actions)
        {
            self.model.pose_mode = v;
            if v == 1 {
                let q = if offline {
                    self.model.pose
                } else {
                    self.model.target
                };
                self.sync_ik_from_pose(q);
            }
        } else if let Some(v) = self
            .ui
            .segmented_control(cx, ids!(ik_orient_mode))
            .selected(actions)
        {
            self.model.ik_lock_orientation = v == 1;
            self.update_ik_target(offline);
        } else if let Some(active) = self.ui.check_box(cx, ids!(ik_auto_move)).changed(actions) {
            self.model.ik_auto_move = active;
            self.model.notice = if active {
                "Auto-move on 3D release ENABLED — keep physical E-stop in reach.".into()
            } else {
                "Auto-move on 3D release disabled.".into()
            };
        } else if let Some(v) = self.ui.drop_down(cx, ids!(speed_cap)).changed(actions) {
            self.model.speed_index = v.min(MOVE_SPEEDS_DEG_S.len() - 1);
            let deg_s = self.move_speed_deg_s();
            self.model.notice = if deg_s > 30.0 {
                format!(
                    "High speed cap: {:.0}°/s — clear swing zone & keep physical E-stop in hand.",
                    deg_s
                )
            } else {
                format!("Live move speed cap set to {:.0}°/s.", deg_s)
            };
        } else if click!(target_sync) || click!(ik_sync) {
            if let Link::Live(s) = self.controller.status() {
                self.model.target = s.joints;
                self.model.target_synced = true;
                self.model.preview_target = false;
                self.sync_ik_from_pose(s.joints);
                self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
                self.model.notice = "Staged target synced from live pose.".into();
            }
        } else if (click!(preview_target) || click!(ik_preview)) && !offline {
            self.model.preview_target = !self.model.preview_target;
        } else if click!(ik_move) && !offline {
            self.execute_ik_target_move();
        } else if click!(move_to_target) && !offline {
            self.model.preview_target = false;
            match self.controller.status() {
                Link::Live(s) => {
                    if let Err(e) = check_move_path(&self.model.workspace, s.joints, self.model.target) {
                        self.model.notice = format!("Move blocked: {e}");
                    } else {
                        let speed = self.move_speed_deg_s().to_radians();
                        let accel = self.move_accel_rad_s2();
                        self.model.notice = self
                            .controller
                            .move_joint(s.joints, self.model.target, speed, accel)
                            .map(|_| {
                                format!(
                                    "Moving to target pose at {:.0}°/s…",
                                    self.move_speed_deg_s()
                                )
                            })
                            .unwrap_or_else(|e| e);
                    }
                }
                _ => self.model.notice = "Connect to the UF850 first.".into(),
            }
        } else if let Some(idx) = self.ui.drop_down(cx, ids!(target_recorded)).changed(actions) {
            if idx > 0 {
                if let Some(&pose) = self.model.workspace.poses.get(idx - 1) {
                    self.model.target = pose;
                    self.model.target_synced = true;
                    self.sync_ik_from_pose(pose);
                    self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
                    self.model.notice = format!("Loaded recorded pose {:02} into target.", idx);
                }
                self.ui
                    .drop_down(cx, ids!(target_recorded))
                    .set_selected_item(cx, 0);
            }
        } else if let Some((axis, delta)) = ik_xyz_jog_buttons()
            .into_iter()
            .find(|&(_, _, id)| self.ui.button(cx, id).clicked(actions))
            .map(|(a, d, _)| (a, d))
        {
            let mut d_xyz = [0.0; 3];
            d_xyz[axis] = delta;
            self.issue_cartesian_jog(d_xyz, [0.0; 3]);
        } else if let Some((axis, delta_deg)) = ik_rpy_jog_buttons()
            .into_iter()
            .find(|&(_, _, id)| self.ui.button(cx, id).clicked(actions))
            .map(|(a, d, _)| (a, d))
        {
            let mut d_rpy = [0.0; 3];
            d_rpy[axis] = delta_deg.to_radians();
            self.issue_cartesian_jog([0.0; 3], d_rpy);
        } else if let Some((joint, delta)) = jog_buttons()
            .into_iter()
            .find(|&(_, _, id)| self.ui.button(cx, id).clicked(actions))
            .map(|(j, d, _)| (j, d))
        {
            self.issue_jog(joint, delta);
        } else if let Some(v) = self
            .ui
            .segmented_control(cx, ids!(camera_tabs))
            .selected(actions)
        {
            if let Some(mut scene) = self
                .ui
                .widget(cx, ids!(scene))
                .borrow_mut::<scene::RobotScene>()
            {
                scene.set_camera(cx, v);
            }
        } else if let Some(v) = self.ui.segmented_control(cx, ids!(tabs)).selected(actions) {
            self.pause_session();
            self.model.preview_target = false;
            if v == sessions::SESSION_PAGE {
                self.model.play = None;
            }
            if v == 1 {
                self.refresh_draw_preview();
            }
            self.model.page = v;
        } else if let Some(v) = self
            .ui
            .segmented_control(cx, ids!(zone_kind))
            .selected(actions)
        {
            self.model.enclosure = v == 1;
        } else if let Some(v) = self.ui.drop_down(cx, ids!(zone_list)).changed(actions) {
            self.model.zone = v;
            self.zone_list(cx);
        } else if let Some(v) = self.ui.drop_down(cx, ids!(preset)).changed(actions) {
            self.model.play = None;
            let chosen = match v {
                0 => Some(STUDIO_POSE),
                1 => Some([0.1, 0.8, -1.82, 0.2, 0.55, 0.0]),
                2 => Some([0.0, -0.25, -3.30, 0.15, 0.7, 0.3]),
                _ => None,
            };
            if let Some(pose) = chosen {
                if offline {
                    self.model.pose = pose;
                } else {
                    self.model.target = pose;
                    self.model.target_synced = true;
                }
                self.sync_ik_from_pose(pose);
            }
        } else if click!(connect) {
            self.model.play = None;
            self.model.preview_target = false;
            self.clear_ik_auto_move(cx);
            self.pause_session();
            if !offline {
                self.controller.disconnect();
                self.collect_capture(cx);
                if let Some(timer) = self.poll.take() {
                    cx.stop_timer(timer);
                }
                self.corners_clear(cx);
                self.model.measured = false;
                self.model.target_synced = false;
                self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
                self.model.notice = "Disconnected. Joint editing affects the preview.".into();
            } else {
                let host = self.ui.widget(cx, ids!(host)).text();
                match host.trim().parse::<IpAddr>() {
                    Ok(ip) if !ip.is_unspecified() && !ip.is_multicast() => {
                        save_last_host(ip);
                        self.controller.connect(&cx.thread_spawner(), ip);
                        self.poll = Some(cx.start_interval(0.1));
                        self.corners_clear(cx);
                        self.model.target_synced = false;
                        self.model.notice = "Reading controller reports…".into();
                    }
                    _ => self.model.notice = "Enter the control box’s IP address.".into(),
                }
            }
        } else if click!(slow) {
            self.model.notice = match self.controller.status() {
                Link::Live(s) if matches!(s.state, 2 | 4) => self
                    .controller
                    .apply_slow_limits()
                    .map(|_| "Waiting for limit readback.".into())
                    .unwrap_or_else(|e| e),
                _ => "Stop the arm before applying limits.".into(),
            };
        } else if click!(capture_a) || click!(capture_b) {
            match self.controller.status() {
                Link::Live(s) if teach_ready(&s) && self.live_tool == Some(s.tcp_offset) => {
                    let id = if click!(capture_a) {
                        ids!(corner_a)
                    } else {
                        ids!(corner_b)
                    };
                    self.text(cx, id, &point(s.tcp_mm));
                    self.model.notice =
                        "Captured the measured tool tip in base coordinates.".into();
                }
                _ => {
                    self.model.notice =
                        "Capture needs fresh telemetry and local Manual Mode.".into()
                }
            }
        } else if click!(add_zone) {
            let a = self.ui.widget(cx, ids!(corner_a)).text();
            let b = self.ui.widget(cx, ids!(corner_b)).text();
            let result = (|| {
                let zone = Zone::from_corners(
                    self.model.enclosure,
                    workspace::parse_numbers(&a)?,
                    workspace::parse_numbers(&b)?,
                )?;
                self.model.workspace.add_zone(zone)?;
                self.zones_changed(cx);
                self.model.zone = self.model.workspace.zones.len() - 1;
                self.zone_list(cx);
                self.corners_clear(cx);
                Ok::<_, String>("Zone added to the study.".into())
            })();
            self.model.play = None;
            self.model.notice = result.unwrap_or_else(|e| e);
        } else if click!(remove_zone) {
            self.model.play = None;
            if self.model.zone < self.model.workspace.zones.len() {
                self.model.workspace.zones.remove(self.model.zone);
                self.zones_changed(cx);
                self.zone_list(cx);
                self.model.notice = "Zone removed from the study.".into();
            }
        } else if click!(record_pose) {
            self.model.play = None;
            let q = match self.controller.status() {
                Link::Disconnected => Some(self.model.pose),
                Link::Live(s) if teach_ready(&s) || s.move_ready() => Some(s.joints),
                _ => None,
            };
            if let Some(q) = q.filter(|q| workspace::valid_pose(*q)) {
                self.model.workspace.poses.push(q);
                self.study_changed();
                self.model.trail = self.model.workspace.flange_trail();
                self.model.notice = format!("Recorded pose {}.", self.model.workspace.poses.len());
                self.model.cursor = (self.model.workspace.poses.len() - 1) as f64;
                self.ui
                    .slider(cx, ids!(scrub))
                    .set_value(cx, if self.model.cursor > 0. { 100. } else { 0. });
            } else {
                self.model.notice =
                    "Capture needs a valid pose and live telemetry.".into();
            }
        } else if click!(remove_pose) && offline {
            self.model.play = None;
            self.model.workspace.poses.pop();
            self.study_changed();
            self.model.trail = self.model.workspace.flange_trail();
            self.model.cursor = self.model.workspace.poses.len().saturating_sub(1) as f64;
            if let Some(last) = self.model.workspace.poses.last() {
                self.model.pose = *last;
            }
            self.ui
                .slider(cx, ids!(scrub))
                .set_value(cx, if self.model.cursor > 0. { 100. } else { 0. });
            self.model.notice = "Last pose removed.".into();
        } else if click!(preview_path) && offline {
            if self.model.play.take().is_none() && self.model.workspace.poses.len() >= 2 {
                match self.model.workspace.review() {
                    Ok(()) => {
                        if self.model.cursor >= (self.model.workspace.poses.len() - 1) as f64 {
                            self.model.cursor = 0.;
                        }
                        self.seek(cx, self.model.cursor);
                        self.model.play = Some(Instant::now());
                        self.frame = cx.new_next_frame();
                        self.model.notice = "Playing locally · 2°/s maximum per joint.".into();
                    }
                    Err(e) => self.model.notice = format!("{e}. Scrub to inspect."),
                }
            }
        } else if let Some(v) = self
            .ui
            .slider(cx, ids!(scrub))
            .slided(actions)
            .filter(|_| offline)
        {
            self.model.play = None;
            self.seek(
                cx,
                v * 0.01 * self.model.workspace.poses.len().saturating_sub(1) as f64,
            );
        } else if click!(save) || click!(load) {
            self.study_file(cx, click!(save));
        } else if let Some((axis, v)) = [
            (0, ids!(ik_x)),
            (1, ids!(ik_y)),
            (2, ids!(ik_z)),
        ]
        .into_iter()
        .find_map(|(a, id)| self.ui.slider(cx, id).slided(actions).map(|v| (a, v)))
        {
            if v.is_finite() {
                self.model.play = None;
                self.model.ik_xyz[axis] = v;
                self.update_ik_target(offline);
            }
        } else if let Some((axis, v_deg)) = [
            (0, ids!(ik_roll)),
            (1, ids!(ik_pitch)),
            (2, ids!(ik_yaw)),
        ]
        .into_iter()
        .find_map(|(a, id)| self.ui.slider(cx, id).slided(actions).map(|v| (a, v)))
        {
            if v_deg.is_finite() {
                self.model.play = None;
                self.model.ik_rpy[axis] = v_deg.to_radians();
                self.model.ik_axes = rpy_to_axes(self.model.ik_rpy);
                self.update_ik_target(offline);
            }
        } else {
            let Some((i, v)) = joint_paths()
                .into_iter()
                .enumerate()
                .find_map(|(i, p)| self.ui.slider(cx, p).slided(actions).map(|v| (i, v)))
            else {
                return;
            };
            if !v.is_finite() {
                return;
            }
            self.model.play = None;
            let clamped = clamp_joint_wire(i, v.to_radians());
            if offline {
                self.model.pose[i] = clamped;
                self.sync_ik_from_pose(self.model.pose);
            } else {
                self.model.target[i] = clamped;
                self.model.target_synced = true;
                self.sync_ik_from_pose(self.model.target);
            }
            self.ui.drop_down(cx, ids!(preset)).set_selected_item(cx, 3);
        }
        self.refresh(cx);
    }
}
impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        makepad_widgets::script_mod(vm);
        scene::script_mod(vm);
        session_track::script_mod(vm);
        camera_view::script_mod(vm);
        ui::script_mod(vm)
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event, Event::Startup | Event::LiveEdit) {
            self.zone_list(cx);
            self.init_sessions(cx);
            if matches!(event, Event::Startup) {
                if let Some(ip) = load_last_host() {
                    self.text(cx, ids!(host), &ip.to_string());
                    if matches!(self.controller.status(), Link::Disconnected) {
                        self.controller.connect(&cx.thread_spawner(), ip);
                        self.poll = Some(cx.start_interval(0.1));
                        self.model.notice = format!("Auto-connecting (read-only) to {ip}…");
                    }
                }
            }
            self.refresh(cx);
        }
        if self.session_timer(event) {
            self.poll_session_work(cx);
        }
        if self
            .poll
            .as_ref()
            .is_some_and(|t| t.is_event(event).is_some())
        {
            self.refresh(cx);
        }
        if self.frame.is_event(event).is_some() {
            if self.session_playing() {
                self.advance_replay(cx);
            } else if self.model.play.is_some() {
                self.tick(cx);
            }
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_move_path_rejects_endpoint_and_swept_keepout_conflicts() {
        let mut ws = Workspace::default();
        let a = [-0.6, 0.3, -1.2, 0.0, 0.4, 0.0];
        let b = [0.6, 0.3, -1.2, 0.0, 0.4, 0.0];
        assert!(check_move_path(&ws, a, b).is_ok());
        // Out-of-limit endpoint
        assert!(check_move_path(&ws, a, [0.0, 0.0, 1.0, 0.0, 0.0, 0.0]).is_err());
        // Keep-out placed directly across the midpoint (J1 = 0), clear of both a and b
        let mid = workspace::interpolate(a, b, 0.5);
        let tip = kinematics::joint_origins(mid)[6];
        let zone = Zone::from_corners(
            false,
            [tip[0] - 40.0, tip[1] - 40.0, tip[2] - 40.0],
            [tip[0] + 40.0, tip[1] + 40.0, tip[2] + 40.0],
        )
        .unwrap();
        ws.add_zone(zone).unwrap();
        assert!(ws.conflict(a, 0.0).is_none());
        assert!(ws.conflict(b, 0.0).is_none());
        assert!(check_move_path(&ws, a, b).is_err());
    }

    #[test]
    fn check_move_path_allows_measured_origin_slightly_past_nominal_stop() {
        let ws = Workspace::default();
        // Real UF850 resting at J3 = +3.535 deg (0.0617 rad vs nominal 0.061087 rad)
        let measured_from = [0.1042, 1.7239, 0.0617, -0.0061, -0.0040, -0.0021];
        let valid_to = [0.1042, 1.5000, -0.2000, -0.0061, -0.0040, -0.0021];
        assert!(check_move_path(&ws, measured_from, valid_to).is_ok());
        // Still rejects a target even slightly outside nominal limits
        assert!(check_move_path(&ws, valid_to, measured_from).is_err());
        // Still rejects a wildly out-of-range origin
        let wild_from = [0.0, 0.0, 0.5, 0.0, 0.0, 0.0];
        assert!(check_move_path(&ws, wild_from, valid_to).is_err());
    }
}
