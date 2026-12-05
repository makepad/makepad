//! glyph_field_3d: 3D retained glyph field (`DrawGlyphField`, 20 B/glyph)
//! with optional `--dir <PATH>` corpus mode and live A/B comparison against
//! Makepad's immediate-mode `DrawText` (~116 B/glyph).
//!
//! Default (no `--dir`): two tilted 3D panels (monospace terminal grid +
//! proportionally shaped prose).
//!
//! Corpus mode (`--dir <PATH>`): recursively walks `<PATH>` (skipping `.git`,
//! `target`, `node_modules`, and binary/non-UTF-8 files) and lays out files in
//! a 3D grid of panels (each with a proportionally shaped filename header and
//! monospace source body), up to `--max-glyphs` (default 1_000_000) and
//! optional `--max-files`.
//!
//! Controls:
//! - Drag: orbit in 3D (`DrawGlyphField`), pan in 2D (`DrawText`)
//! - Right-drag or Shift+drag: pan in 3D
//! - Scroll / Wheel: smooth zoom toward cursor
//! - Key `B` or top-bar button: toggle `DrawGlyphField` <-> `DrawText`
//! - Key `T` or top-bar button: toggle live 60 Hz dirty-slice tick on panel 0
//! - Key `R` or top-bar button: reset camera to fit the whole grid

pub use makepad_widgets;

use {
    makepad_widgets::{
        makepad_draw::{
            DrawGlyphField, DrawText, GlyphColorSpan, GlyphFieldGroup, GlyphFieldItem,
            GlyphFieldSlot, MonospaceCell, ProseRunOptions, RetainedGlyphRun, GLYPH_FLAG_DIM,
            GLYPH_FLAG_STRIKE, GLYPH_FLAG_UNDERLINE,
        },
        *,
    },
    std::{
        collections::{HashMap, VecDeque},
        fs,
        ops::Range,
        path::{Path, PathBuf},
        time::Instant,
    },
};

app_main!(App);

const PANEL_COLS: usize = 96;
const PANEL_MAX_LINES: usize = 80;
const WORLD_PER_EM: f32 = 0.25;
const CELL_ADVANCE_EM: f32 = 0.60;
const LINE_HEIGHT_EM: f32 = 1.32;
const HEADER_SCALE: f32 = 1.35;
const PANEL_W: f32 = 15.2;
const PANEL_H: f32 = 28.0;
const PANEL_GAP_X: f32 = 2.0;
const PANEL_GAP_Y: f32 = 2.4;
const PANEL_STEP_X: f32 = PANEL_W + PANEL_GAP_X;
const PANEL_STEP_Y: f32 = PANEL_H + PANEL_GAP_Y;
const BASE_FONT_SIZE: f32 = 14.0;
const BASE_FONT_LPX: f32 = BASE_FONT_SIZE * (96.0 / 72.0);
const FOV_Y_DEG: f32 = 42.0;
const GLYPH_FIELD_BYTES_PER_GLYPH: usize = std::mem::size_of::<GlyphFieldSlot>();
const DRAW_TEXT_NOMINAL_BYTES_PER_GLYPH: usize = 116;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.text

    mod.widgets.GlyphFieldViewport = set_type_default() do #(GlyphFieldViewport::register_widget(vm)){
        width: Fill
        height: Fill
        mono_style: theme.font_code{
            font_size: 14.0
        }
        prose_style: theme.font_regular{
            font_size: 14.0
        }
        draw_bg +: {
            color: #0f1217
        }
        draw_text_header +: {
            color: #ffd476
            text_style: theme.font_regular{
                font_size: 14.0
                line_spacing: 1.35
            }
        }
        draw_text_body +: {
            color: #e0e6f0
            text_style: theme.font_code{
                font_size: 14.0
                line_spacing: 1.05
            }
        }
        draw_image +: {
            scene_texture: texture_2d(float)
            pixel: fn() {
                return self.scene_texture.sample(self.pos)
            }
        }
    }

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.inner_size: vec2(1280, 760)
                body +: {
                    flow: Down
                    top_bar := SolidView{
                        width: Fill
                        height: Fit
                        flow: Right
                        padding: Inset{left: 8, right: 8, top: 5, bottom: 5}
                        spacing: 8
                        align: Align{y: 0.5}
                        draw_bg +: {
                            color: #161b24
                        }
                        backend_btn := Button{
                            text: "Backend [B]"
                        }
                        tick_btn := Button{
                            text: "Tick [T]"
                        }
                        reset_btn := Button{
                            text: "Reset [R]"
                        }
                        hud_label := Label{
                            width: Fill
                            draw_text +: {
                                color: #dde6f2
                                text_style: theme.font_code{
                                    font_size: 9.5
                                }
                            }
                            text: "DrawGlyphField (3D, 20 B/glyph) — loading..."
                        }
                    }
                    viewport := mod.widgets.GlyphFieldViewport{}
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderBackend {
    GlyphField,
    DrawText,
}

impl RenderBackend {
    fn toggle(self) -> Self {
        match self {
            Self::GlyphField => Self::DrawText,
            Self::DrawText => Self::GlyphField,
        }
    }
}

#[derive(Clone, Debug)]
struct CliConfig {
    dir: Option<PathBuf>,
    max_glyphs: usize,
    max_files: Option<usize>,
    initial_backend: RenderBackend,
    initial_tick: bool,
}

impl CliConfig {
    fn parse_env() -> Self {
        let mut cfg = Self {
            dir: None,
            max_glyphs: 1_000_000,
            max_files: None,
            initial_backend: RenderBackend::GlyphField,
            initial_tick: false,
        };
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--dir" {
                if let Some(val) = args.get(i + 1) {
                    cfg.dir = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
            } else if let Some(val) = arg.strip_prefix("--dir=") {
                cfg.dir = Some(PathBuf::from(val));
            } else if arg == "--max-glyphs" {
                if let Some(val) = args.get(i + 1) {
                    if let Ok(n) = val.replace('_', "").parse::<usize>() {
                        cfg.max_glyphs = n.max(1);
                    }
                    i += 2;
                    continue;
                }
            } else if let Some(val) = arg.strip_prefix("--max-glyphs=") {
                if let Ok(n) = val.replace('_', "").parse::<usize>() {
                    cfg.max_glyphs = n.max(1);
                }
            } else if arg == "--max-files" {
                if let Some(val) = args.get(i + 1) {
                    if let Ok(n) = val.replace('_', "").parse::<usize>() {
                        cfg.max_files = Some(n.max(1));
                    }
                    i += 2;
                    continue;
                }
            } else if let Some(val) = arg.strip_prefix("--max-files=") {
                if let Ok(n) = val.replace('_', "").parse::<usize>() {
                    cfg.max_files = Some(n.max(1));
                }
            } else if arg == "--backend" {
                if let Some(val) = args.get(i + 1) {
                    cfg.initial_backend = parse_backend(val);
                    i += 2;
                    continue;
                }
            } else if let Some(val) = arg.strip_prefix("--backend=") {
                cfg.initial_backend = parse_backend(val);
            } else if arg == "--tick" {
                cfg.initial_tick = true;
            }
            i += 1;
        }
        cfg
    }
}

fn parse_backend(val: &str) -> RenderBackend {
    match val {
        "draw-text" | "draw_text" | "drawtext" | "2d" => RenderBackend::DrawText,
        _ => RenderBackend::GlyphField,
    }
}

struct SceneCamera {
    target: Vec3f,
    yaw: f32,
    pitch: f32,
    distance: f32,
    default_target: Vec3f,
    default_yaw: f32,
    default_pitch: f32,
    default_distance: f32,
}

impl Default for SceneCamera {
    fn default() -> Self {
        Self {
            target: vec3(0.0, 0.0, 0.0),
            yaw: 0.0,
            pitch: 0.06,
            distance: 26.0,
            default_target: vec3(0.0, 0.0, 0.0),
            default_yaw: 0.0,
            default_pitch: 0.06,
            default_distance: 26.0,
        }
    }
}

impl SceneCamera {
    fn configure_for_grid(&mut self, grid_w: f32, grid_h: f32, aspect: f32, is_corpus: bool) {
        if !is_corpus {
            self.default_target = vec3(0.0, 0.0, 0.0);
            self.default_yaw = 0.0;
            self.default_pitch = 0.06;
            self.default_distance = 26.0;
        } else {
            let half_tan = (FOV_Y_DEG * 0.5).to_radians().tan();
            let dist_y = (grid_h * 0.54) / half_tan;
            let dist_x = (grid_w * 0.54) / (half_tan * aspect.max(0.25));
            self.default_target = vec3(0.0, 0.0, 0.0);
            self.default_yaw = 0.0;
            self.default_pitch = 0.0;
            self.default_distance = dist_y.max(dist_x).max(12.0);
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.target = self.default_target;
        self.yaw = self.default_yaw;
        self.pitch = self.default_pitch;
        self.distance = self.default_distance;
    }

    fn position(&self) -> Vec3f {
        vec3(
            self.target.x + self.distance * self.pitch.cos() * self.yaw.sin(),
            self.target.y + self.distance * self.pitch.sin(),
            self.target.z + self.distance * self.pitch.cos() * self.yaw.cos(),
        )
    }

    fn view(&self) -> Mat4f {
        Mat4f::look_at(self.position(), self.target, vec3(0.0, 1.0, 0.0))
    }

    fn projection(&self, aspect: f32) -> Mat4f {
        let near = (self.distance * 0.002).clamp(0.05, 2.0);
        let far = (self.distance * 8.0).max(2000.0);
        Mat4f::perspective(FOV_Y_DEG, aspect.max(0.05), near, far)
    }

    fn lpx_per_world(&self, vp_h: f32) -> f32 {
        let half_tan = (FOV_Y_DEG * 0.5).to_radians().tan();
        let vis_world_h = (2.0 * self.distance * half_tan).max(0.001);
        vp_h.max(1.0) / vis_world_h
    }

    fn screen_to_world(&self, local_px: Vec2d, vp_size: Vec2d) -> (f32, f32) {
        let s = self.lpx_per_world(vp_size.y as f32);
        let wx = self.target.x + (local_px.x as f32 - vp_size.x as f32 * 0.5) / s;
        let wy = self.target.y - (local_px.y as f32 - vp_size.y as f32 * 0.5) / s;
        (wx, wy)
    }

    fn world_to_screen(&self, wx: f32, wy: f32, vp_size: Vec2d) -> Vec2d {
        let s = self.lpx_per_world(vp_size.y as f32);
        dvec2(
            vp_size.x * 0.5 + ((wx - self.target.x) * s) as f64,
            vp_size.y * 0.5 - ((wy - self.target.y) * s) as f64,
        )
    }
}

fn quat_from_axis_angle(axis: Vec3f, radians: f32) -> Vec4f {
    let half = radians * 0.5;
    let s = half.sin();
    let c = half.cos();
    vec4(axis.x * s, axis.y * s, axis.z * s, c)
}

fn read_rss_mib() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb_str) = rest.split_whitespace().next() {
                        if let Ok(kb) = kb_str.parse::<f64>() {
                            return kb / 1024.0;
                        }
                    }
                }
            }
        }
        0.0
    }
    #[cfg(not(target_os = "linux"))]
    {
        0.0
    }
}

fn format_bytes(bytes: usize) -> String {
    if bytes == 0 {
        "0 B".to_string()
    } else if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn percentile_ms(samples: &VecDeque<f64>, p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = samples.iter().copied().collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Clone)]
struct PanelData {
    header: String,
    body_text: String,
    body_rest_text: String,
    /// World top-left `(x, y)` and `(w, h)` on `Z = 0` plane.
    world_x: f32,
    world_top_y: f32,
    world_w: f32,
    world_h: f32,
    /// Full slot range inside the combined `corpus_run`.
    slot_range: Range<u32>,
    /// Header slot range inside `corpus_run` (used on panel 0 when masking row 0).
    header_range: Range<u32>,
    /// Body rows 1.. slot range inside `corpus_run` (used on panel 0 when masking row 0).
    body_rest_range: Range<u32>,
    /// Body item id for panel 0 live dirty-slice rebuild.
    body_item_id: u32,
    body_row_bits: u32,
    body_wrap_bits: u32,
    glyph_count: usize,
    is_prose_only: bool,
}

struct LoadedFile {
    rel_path: String,
    lines: Vec<String>,
}

fn expand_line(line: &str, max_cols: usize) -> String {
    let mut out = String::with_capacity(line.len().min(max_cols));
    let mut col = 0usize;
    for ch in line.chars() {
        if col >= max_cols {
            break;
        }
        match ch {
            '\t' => {
                let spaces = (4 - (col % 4)).min(max_cols - col);
                for _ in 0..spaces {
                    out.push(' ');
                }
                col += spaces;
            }
            '\r' => {}
            c if c.is_control() => {}
            c => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

fn walk_corpus_dir(
    root: &Path,
    max_glyphs: usize,
    max_files: Option<usize>,
) -> Vec<LoadedFile> {
    let mut files = Vec::new();
    let mut glyph_budget = 0usize;

    fn visit(
        root: &Path,
        dir: &Path,
        max_glyphs: usize,
        max_files: Option<usize>,
        files: &mut Vec<LoadedFile>,
        glyph_budget: &mut usize,
    ) {
        if *glyph_budget >= max_glyphs {
            return;
        }
        if let Some(limit) = max_files {
            if files.len() >= limit {
                return;
            }
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<fs::DirEntry> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            if *glyph_budget >= max_glyphs {
                return;
            }
            if let Some(limit) = max_files {
                if files.len() >= limit {
                    return;
                }
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
                    continue;
                }
                visit(root, &path, max_glyphs, max_files, files, glyph_budget);
            } else if ft.is_file() {
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                if bytes.is_empty() || bytes.contains(&0) {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");

                let mut lines = Vec::new();
                for raw in text.lines() {
                    let expanded = expand_line(raw, PANEL_COLS);
                    let line_glyphs = expanded.chars().filter(|c| !c.is_whitespace()).count();
                    if *glyph_budget + line_glyphs > max_glyphs && !lines.is_empty() {
                        // Trim the last line to hit the glyph budget cleanly if needed.
                        let rem = max_glyphs.saturating_sub(*glyph_budget);
                        if rem > 0 {
                            let mut trimmed = String::new();
                            let mut kept = 0usize;
                            for c in expanded.chars() {
                                if !c.is_whitespace() {
                                    if kept >= rem {
                                        break;
                                    }
                                    kept += 1;
                                }
                                trimmed.push(c);
                            }
                            if kept > 0 {
                                *glyph_budget += kept;
                                lines.push(trimmed);
                            }
                        }
                        break;
                    }
                    *glyph_budget += line_glyphs;
                    lines.push(expanded);
                    if *glyph_budget >= max_glyphs {
                        break;
                    }
                }
                if !lines.is_empty() {
                    files.push(LoadedFile {
                        rel_path: rel,
                        lines,
                    });
                }
            }
        }
    }

    visit(root, root, max_glyphs, max_files, &mut files, &mut glyph_budget);
    files
}

fn classify_line_style(line: &str) -> ([u8; 3], u8) {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') || trimmed.starts_with('#') {
        if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
            return ([240, 196, 122], 0);
        }
        return ([136, 154, 178], GLYPH_FLAG_DIM);
    }
    if trimmed.starts_with("pub ")
        || trimmed.starts_with("fn ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("impl")
        || trimmed.starts_with("trait ")
        || trimmed.starts_with("mod ")
        || trimmed.starts_with("use ")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("class ")
    {
        return ([148, 200, 255], 0);
    }
    if trimmed.starts_with('"') || trimmed.contains("\":") {
        return ([156, 224, 148], 0);
    }
    ([224, 230, 240], 0)
}

fn is_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "pub" | "fn" | "let" | "mut" | "struct" | "enum" | "impl" | "trait" | "match"
            | "if" | "else" | "for" | "while" | "loop" | "return" | "use" | "mod"
            | "const" | "static" | "type" | "where" | "self" | "Self" | "true" | "false"
            | "unsafe" | "async" | "await" | "in" | "ref" | "break" | "continue"
    )
}

/// Fast syntax-colored monospace line packer into a shared slot buffer.
#[allow(clippy::too_many_arguments)]
fn pack_monospace_line_slots(
    line: &str,
    row: u32,
    item_id: u32,
    row_bits: u32,
    wrap_bits: u32,
    cell_advance_em: f32,
    override_style: Option<([u8; 3], u8)>,
    resolve_char: &mut impl FnMut(char) -> u32,
    slots: &mut Vec<GlyphFieldSlot>,
) -> usize {
    let before = slots.len();
    let (line_rgb, line_flags) = override_style.unwrap_or_else(|| classify_line_style(line));
    let is_comment_line = override_style.is_none() && (line_flags & GLYPH_FLAG_DIM) != 0;

    let chars: Vec<char> = line.chars().take(PANEL_COLS).collect();
    let mut in_string = false;
    let mut col = 0usize;
    while col < chars.len() {
        let ch = chars[col];
        if ch == ' ' && (line_flags & (GLYPH_FLAG_UNDERLINE | GLYPH_FLAG_STRIKE)) == 0 {
            col += 1;
            continue;
        }

        if !is_comment_line && override_style.is_none() {
            // Inline // comment
            if !in_string && ch == '/' && chars.get(col + 1) == Some(&'/') {
                for (c_idx, &cc) in chars[col..].iter().enumerate() {
                    if cc == ' ' {
                        continue;
                    }
                    let slot_id = resolve_char(cc);
                    slots.push(GlyphFieldSlot::pack(
                        (col + c_idx) as f32 * cell_advance_em,
                        row,
                        0,
                        0,
                        row_bits,
                        wrap_bits,
                        slot_id,
                        0.0,
                        [136, 154, 178],
                        0,
                        GLYPH_FLAG_DIM,
                        item_id,
                        0,
                    ));
                }
                break;
            }
            if ch == '"' {
                in_string = !in_string;
                let slot_id = resolve_char(ch);
                slots.push(GlyphFieldSlot::pack(
                    col as f32 * cell_advance_em,
                    row,
                    0,
                    0,
                    row_bits,
                    wrap_bits,
                    slot_id,
                    0.0,
                    [156, 224, 148],
                    0,
                    0,
                    item_id,
                    0,
                ));
                col += 1;
                continue;
            }
            if !in_string && (ch.is_ascii_alphabetic() || ch == '_') {
                let start = col;
                while col < chars.len() && (chars[col].is_ascii_alphanumeric() || chars[col] == '_') {
                    col += 1;
                }
                let word: String = chars[start..col].iter().collect();
                let rgb = if is_keyword(&word) {
                    [142, 198, 255]
                } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    [238, 206, 134]
                } else {
                    line_rgb
                };
                for (offset, &wc) in chars[start..col].iter().enumerate() {
                    let slot_id = resolve_char(wc);
                    slots.push(GlyphFieldSlot::pack(
                        (start + offset) as f32 * cell_advance_em,
                        row,
                        0,
                        0,
                        row_bits,
                        wrap_bits,
                        slot_id,
                        0.0,
                        rgb,
                        0,
                        line_flags,
                        item_id,
                        0,
                    ));
                }
                continue;
            }
        }

        let rgb = if in_string && override_style.is_none() {
            [156, 224, 148]
        } else {
            line_rgb
        };
        let slot_id = resolve_char(ch);
        slots.push(GlyphFieldSlot::pack(
            col as f32 * cell_advance_em,
            row,
            0,
            0,
            row_bits,
            wrap_bits,
            slot_id,
            0.0,
            rgb,
            0,
            line_flags,
            item_id,
            0,
        ));
        col += 1;
    }
    slots.len() - before
}

fn panel_in_frustum(view_proj: &Mat4f, x0: f32, y_top: f32, w: f32, h: f32) -> bool {
    let corners = [
        vec4(x0, y_top, 0.0, 1.0),
        vec4(x0 + w, y_top, 0.0, 1.0),
        vec4(x0, y_top - h, 0.0, 1.0),
        vec4(x0 + w, y_top - h, 0.0, 1.0),
    ];
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any_in_front = false;
    for c in corners {
        let clip = mat4_mul_vec4(view_proj, c);
        if clip.w > 0.001 {
            any_in_front = true;
            let inv_w = 1.0 / clip.w;
            let nx = clip.x * inv_w;
            let ny = clip.y * inv_w;
            min_x = min_x.min(nx);
            max_x = max_x.max(nx);
            min_y = min_y.min(ny);
            max_y = max_y.max(ny);
        } else {
            // Corner behind camera: conservatively keep visible if straddling near plane.
            return true;
        }
    }
    if !any_in_front {
        return false;
    }
    max_x >= -1.15 && min_x <= 1.15 && max_y >= -1.15 && min_y <= 1.15
}

fn mat4_mul_vec4(m: &Mat4f, v: Vec4f) -> Vec4f {
    vec4(
        m.v[0] * v.x + m.v[4] * v.y + m.v[8] * v.z + m.v[12] * v.w,
        m.v[1] * v.x + m.v[5] * v.y + m.v[9] * v.z + m.v[13] * v.w,
        m.v[2] * v.x + m.v[6] * v.y + m.v[10] * v.z + m.v[14] * v.w,
        m.v[3] * v.x + m.v[7] * v.y + m.v[11] * v.z + m.v[15] * v.w,
    )
}

fn push_merged_range(ranges: &mut Vec<Range<u32>>, r: Range<u32>) {
    if r.start >= r.end {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        if last.end == r.start {
            last.end = r.end;
            return;
        }
    }
    ranges.push(r);
}

#[derive(Script, Widget)]
pub struct GlyphFieldViewport {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    mono_style: TextStyle,
    #[live]
    prose_style: TextStyle,
    #[live]
    draw_field: DrawGlyphField,
    #[live]
    draw_bg: DrawColor,
    #[live]
    draw_text_header: DrawText,
    #[live]
    draw_text_body: DrawText,
    #[live]
    draw_image: DrawQuad,
    #[new]
    pass_3d: DrawPass,
    #[new]
    draw_list_3d: DrawList,
    #[new]
    color_texture_3d: Texture,
    #[new]
    depth_texture_3d: Texture,
    #[rust]
    config: Option<CliConfig>,
    #[rust]
    backend: Option<RenderBackend>,
    #[rust]
    tick_active: bool,
    #[rust]
    tick_counter: u64,
    #[rust]
    tick_next_frame: NextFrame,
    #[rust]
    settle_next_frame: NextFrame,
    #[rust]
    hud_next_frame: NextFrame,
    #[rust]
    camera: SceneCamera,
    #[rust]
    camera_fitted: bool,
    #[rust]
    grid_w: f32,
    #[rust]
    grid_h: f32,
    #[rust]
    is_corpus: bool,
    #[rust]
    loaded_files_count: usize,
    #[rust]
    panels: Vec<PanelData>,
    #[rust]
    corpus_run: Option<RetainedGlyphRun>,
    #[rust]
    live_line_run: Option<RetainedGlyphRun>,
    #[rust]
    live_line_text: String,
    #[rust]
    mono_ascii_slots: Vec<u32>,
    #[rust]
    mono_extra_slots: HashMap<char, u32>,
    #[rust]
    mono_family_id: Option<makepad_draw::text::font_family::FontFamilyId>,
    #[rust]
    total_glyphs: usize,
    #[rust]
    last_upload_bytes: usize,
    #[rust]
    draw_text_bytes_per_glyph: usize,
    #[rust]
    draw_ms_history: VecDeque<f64>,
    #[rust]
    frame_dt_history: VecDeque<f64>,
    #[rust]
    last_frame_instant: Option<Instant>,
    #[rust]
    last_hud_push: Option<Instant>,
    #[rust]
    pending_hud_text: Option<String>,
    #[rust]
    frames_drawn: u64,
    #[rust]
    startup_printed: bool,
    #[rust]
    logged_bench_samples: bool,
    #[rust]
    last_rect: Rect,
    #[rust]
    last_drag_pos: Vec2d,
    #[rust]
    dragging_pan: bool,
}

impl ScriptHook for GlyphFieldViewport {
    fn on_after_new(&mut self, vm: &mut ScriptVm) {
        let cfg = CliConfig::parse_env();
        self.backend = Some(cfg.initial_backend);
        self.tick_active = cfg.initial_tick;
        self.is_corpus = cfg.dir.is_some();
        self.config = Some(cfg);
        self.draw_text_bytes_per_glyph = DRAW_TEXT_NOMINAL_BYTES_PER_GLYPH;

        vm.with_cx_mut(|cx| {
            let background = vec4(0.06, 0.07, 0.09, 1.0);

            self.color_texture_3d = Texture::new_with_format(
                cx,
                TextureFormat::RenderBGRAu8 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            );
            self.depth_texture_3d = Texture::new_with_format(
                cx,
                TextureFormat::DepthD32 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            );
            self.pass_3d.set_color_texture(
                cx,
                &self.color_texture_3d,
                DrawPassClearColor::ClearWith(background),
            );
            self.pass_3d.set_depth_texture(
                cx,
                &self.depth_texture_3d,
                DrawPassClearDepth::ClearWith(1.0),
            );
            self.pass_3d.set_keep_camera_matrix(cx, true);
        });
    }
}

impl GlyphFieldViewport {
    fn active_backend(&self) -> RenderBackend {
        self.backend.unwrap_or(RenderBackend::GlyphField)
    }

    pub fn toggle_backend(&mut self, cx: &mut Cx) {
        let next = self.active_backend().toggle();
        self.backend = Some(next);
        self.draw_ms_history.clear();
        self.frame_dt_history.clear();
        self.last_frame_instant = None;
        self.logged_bench_samples = false;
        self.queue_hud_update(cx, true);
        self.area.redraw(cx);
    }

    pub fn toggle_tick(&mut self, cx: &mut Cx) {
        self.tick_active = !self.tick_active;
        if self.tick_active {
            self.tick_next_frame = cx.new_next_frame();
        } else {
            self.live_line_run = None;
            self.last_upload_bytes = 0;
        }
        self.queue_hud_update(cx, true);
        self.area.redraw(cx);
    }

    pub fn reset_camera(&mut self, cx: &mut Cx) {
        self.camera.reset();
        self.queue_hud_update(cx, true);
        self.area.redraw(cx);
    }

    pub fn take_pending_hud(&mut self) -> Option<String> {
        self.pending_hud_text.take()
    }

    fn build_hud_string(&self) -> String {
        let backend_tag = match self.active_backend() {
            RenderBackend::GlyphField => format!("DrawGlyphField (3D, {GLYPH_FIELD_BYTES_PER_GLYPH} B/glyph)"),
            RenderBackend::DrawText => format!(
                "DrawText (2D, {} B/glyph)",
                self.draw_text_bytes_per_glyph
            ),
        };
        let p50_draw = percentile_ms(&self.draw_ms_history, 0.50);
        let p95_draw = percentile_ms(&self.draw_ms_history, 0.95);
        let p50_dt = if self.frame_dt_history.len() >= 3 {
            percentile_ms(&self.frame_dt_history, 0.50)
        } else {
            p50_draw
        };
        let fps = if p50_dt > 0.001 {
            (1000.0 / p50_dt).min(999.9)
        } else {
            0.0
        };
        let bytes_per_g = match self.active_backend() {
            RenderBackend::GlyphField => GLYPH_FIELD_BYTES_PER_GLYPH,
            RenderBackend::DrawText => self.draw_text_bytes_per_glyph,
        };
        let inst_mib = (self.total_glyphs * bytes_per_g) as f64 / (1024.0 * 1024.0);
        let slug_slots = self.draw_field.slot_table.len().saturating_sub(1);
        let slug_rows = self.draw_field.slot_table.slug_row_count();
        let tick_str = if self.tick_active {
            format!("tick ON #{}", self.tick_counter)
        } else {
            "tick OFF".to_string()
        };
        format!(
            "{} | {:5.1} FPS | {:.2}/{:.2}ms | {} g | {}p | {:.2} MiB | up {}/f | Slug {}s/{}r | {}",
            backend_tag,
            fps,
            p50_draw,
            p95_draw,
            format_count(self.total_glyphs),
            self.panels.len(),
            inst_mib,
            format_bytes(self.last_upload_bytes),
            slug_slots,
            slug_rows,
            tick_str,
        )
    }

    fn queue_hud_update(&mut self, cx: &mut Cx, force: bool) {
        let now = Instant::now();
        let due = force
            || self
                .last_hud_push
                .is_none_or(|prev| now.duration_since(prev).as_millis() >= 150);
        if due {
            self.last_hud_push = Some(now);
            self.pending_hud_text = Some(self.build_hud_string());
            self.hud_next_frame = cx.new_next_frame();
        }
    }

    fn resolve_mono_char(&mut self, cx: &mut Cx2d, ch: char) -> u32 {
        let code = ch as u32;
        if code < 128 {
            if let Some(&slot) = self.mono_ascii_slots.get(code as usize) {
                if slot != u32::MAX {
                    return slot;
                }
            }
        } else if let Some(&slot) = self.mono_extra_slots.get(&ch) {
            return slot;
        }

        let fam_id = match self.mono_family_id {
            Some(id) => id,
            None => {
                let id = self.mono_style.font_family.ensure_font_family_id(cx.cx);
                self.mono_family_id = Some(id);
                id
            }
        };
        let mut fonts = cx.fonts.borrow_mut();
        let fam = fonts.get_or_load_font_family(fam_id);
        let face_list: std::rc::Rc<[std::rc::Rc<makepad_draw::text::font::Font>]> =
            std::rc::Rc::from(fam.fonts());
        let mut resolved = None;
        for f in face_list.iter() {
            if let Some(gid) = f.with_ttf_parser_face(|ttf| ttf.glyph_index(ch)) {
                if gid.0 != 0 {
                    resolved = Some((f.clone(), gid.0));
                    break;
                }
            }
        }
        let slot_id = if let Some((font, gid)) = resolved {
            self.draw_field
                .slot_table
                .intern_glyph(&mut fonts, &font, gid, CELL_ADVANCE_EM)
        } else {
            0
        };
        if code < 128 {
            if self.mono_ascii_slots.len() < 128 {
                self.mono_ascii_slots.resize(128, u32::MAX);
            }
            self.mono_ascii_slots[code as usize] = slot_id;
        } else {
            self.mono_extra_slots.insert(ch, slot_id);
        }
        slot_id
    }

    fn rebuild_live_line(&mut self, cx: &mut Cx2d) {
        let Some(p0) = self.panels.first().cloned() else {
            return;
        };
        self.tick_counter = self.tick_counter.wrapping_add(1);
        let p50 = percentile_ms(&self.draw_ms_history, 0.50);
        let line = format!(
            "[LIVE] tick #{:06} | draw {:5.2}ms | dirty-slice panel 0 row 0 (VRAM static untouched)",
            self.tick_counter, p50
        );
        self.live_line_text = line.clone();

        if self.active_backend() == RenderBackend::GlyphField {
            let mut slots = Vec::with_capacity(line.len());
            let cell_adv = if self.is_corpus { CELL_ADVANCE_EM } else { 0.62 };
            let mut resolve = |ch: char| self.resolve_mono_char(cx, ch);
            pack_monospace_line_slots(
                &line,
                0,
                p0.body_item_id,
                p0.body_row_bits,
                p0.body_wrap_bits,
                cell_adv,
                Some(([110, 238, 178], GLYPH_FLAG_UNDERLINE)),
                &mut resolve,
                &mut slots,
            );
            self.last_upload_bytes = slots.len() * GLYPH_FIELD_BYTES_PER_GLYPH;
            self.live_line_run = Some(RetainedGlyphRun::from_slots(
                p0.body_item_id,
                &slots,
                Vec::new(),
            ));
        }
    }

    fn ensure_scene(&mut self, cx: &mut Cx2d, viewport_size: Vec2d) {
        if self.corpus_run.is_some() {
            return;
        }
        let t_total = Instant::now();

        // Configure scale palette: 0 = body (1.0), 1 = header (1.35), 2 = superscript (0.72, +0.32 em).
        self.draw_field.set_scale_entry(0, 1.0, 0.0);
        self.draw_field.set_scale_entry(1, HEADER_SCALE, 0.0);
        self.draw_field.set_scale_entry(2, 0.72, 0.32);

        self.mono_family_id = Some(self.mono_style.font_family.ensure_font_family_id(cx.cx));
        let prose_fam = self.prose_style.font_family.ensure_font_family_id(cx.cx);
        self.mono_ascii_slots.resize(128, u32::MAX);

        let cfg = self.config.clone().unwrap_or_else(CliConfig::parse_env);
        if let Some(dir_path) = cfg.dir.clone() {
            self.build_corpus_scene(cx, &dir_path, cfg.max_glyphs, cfg.max_files, prose_fam, viewport_size, t_total);
        } else {
            self.build_default_demo_scene(cx, prose_fam, viewport_size, t_total);
        }

        if self.tick_active {
            self.tick_next_frame = cx.new_next_frame();
        }
        // Trigger a follow-up frame so async HAL slug curves settle cleanly.
        self.settle_next_frame = cx.new_next_frame();
    }

    #[allow(clippy::too_many_arguments)]
    fn build_corpus_scene(
        &mut self,
        cx: &mut Cx2d,
        dir_path: &Path,
        max_glyphs: usize,
        max_files: Option<usize>,
        prose_fam: makepad_draw::text::font_family::FontFamilyId,
        viewport_size: Vec2d,
        t_total: Instant,
    ) {
        let loaded_files = walk_corpus_dir(dir_path, max_glyphs, max_files);
        self.loaded_files_count = loaded_files.len();

        let t_pack = Instant::now();

        // Paginate long files into clean uniform panels (up to PANEL_MAX_LINES each).
        struct RawPanel {
            header: String,
            lines: Vec<String>,
        }
        let mut raw_panels = Vec::new();
        for f in &loaded_files {
            if f.lines.len() <= PANEL_MAX_LINES {
                raw_panels.push(RawPanel {
                    header: f.rel_path.clone(),
                    lines: f.lines.clone(),
                });
            } else {
                let mut start = 0usize;
                while start < f.lines.len() {
                    let end = (start + PANEL_MAX_LINES).min(f.lines.len());
                    raw_panels.push(RawPanel {
                        header: format!("{} [{}..{}]", f.rel_path, start + 1, end),
                        lines: f.lines[start..end].to_vec(),
                    });
                    start = end;
                }
            }
        }

        let num_panels = raw_panels.len().max(1);
        let grid_cols = ((num_panels as f32 * (PANEL_STEP_Y / PANEL_STEP_X) * 1.55)
            .sqrt()
            .ceil() as usize)
            .clamp(1, num_panels);
        let grid_rows = num_panels.div_ceil(grid_cols);
        self.grid_w = grid_cols as f32 * PANEL_STEP_X - PANEL_GAP_X;
        self.grid_h = grid_rows as f32 * PANEL_STEP_Y - PANEL_GAP_Y;

        // Group 0: shared identity plane for the entire corpus grid.
        self.draw_field.set_group(
            0,
            GlyphFieldGroup {
                offset: vec3(0.0, 0.0, 0.0),
                quat: vec4(0.0, 0.0, 0.0, 1.0),
                color: vec4(1.0, 1.0, 1.0, 1.0),
                scale: vec3(1.0, 1.0, 1.0),
                ..Default::default()
            },
        );

        let mut all_slots = Vec::with_capacity(max_glyphs.min(1_200_000));
        let mut scratch_records = Vec::new();
        self.panels.clear();
        self.panels.reserve(raw_panels.len());

        for (idx, raw) in raw_panels.into_iter().enumerate() {
            let g_col = idx % grid_cols;
            let g_row = idx / grid_cols;
            let world_x = -self.grid_w * 0.5 + g_col as f32 * PANEL_STEP_X;
            let world_top_y = self.grid_h * 0.5 - g_row as f32 * PANEL_STEP_Y;

            let header_item_id = (idx * 2) as u32;
            let body_item_id = (idx * 2 + 1) as u32;

            // Proportionally shaped filename header.
            self.draw_field.set_item(
                header_item_id as usize,
                GlyphFieldItem {
                    line_height_em: 1.35,
                    origin_x: world_x,
                    origin_y: world_top_y - 1.35 * WORLD_PER_EM,
                    world_per_em: WORLD_PER_EM,
                    row_bits: 20,
                    wrap_bits: 8,
                    group_index: 0,
                    ..Default::default()
                },
            );

            let panel_start = all_slots.len() as u32;
            let header_opts = ProseRunOptions {
                item_id: header_item_id,
                max_width_em: Some((PANEL_W / WORLD_PER_EM) / HEADER_SCALE),
                default_rgb: [255, 212, 118],
                default_scale_idx: 1,
                default_flags: 0,
                emit_records: false,
                ..Default::default()
            };
            self.draw_field.append_shaped_prose_slots(
                cx,
                prose_fam,
                &raw.header,
                &[],
                &header_opts,
                &mut all_slots,
                &mut scratch_records,
            );
            let header_end = all_slots.len() as u32;

            // Monospace source code body.
            let line_count = raw.lines.len().max(1) as u32;
            let (row_bits, wrap_bits) = GlyphFieldItem::choose_bit_split(line_count, 1);
            self.draw_field.set_item(
                body_item_id as usize,
                GlyphFieldItem {
                    line_height_em: LINE_HEIGHT_EM,
                    origin_x: world_x,
                    origin_y: world_top_y - 3.3 * WORLD_PER_EM,
                    world_per_em: WORLD_PER_EM,
                    row_bits,
                    wrap_bits,
                    group_index: 0,
                    cell_advance_em: CELL_ADVANCE_EM,
                    ..Default::default()
                },
            );

            let mut row0_end = header_end;
            for (r, line) in raw.lines.iter().enumerate() {
                let mut resolve = |ch: char| self.resolve_mono_char(cx, ch);
                pack_monospace_line_slots(
                    line,
                    r as u32,
                    body_item_id,
                    row_bits,
                    wrap_bits,
                    CELL_ADVANCE_EM,
                    None,
                    &mut resolve,
                    &mut all_slots,
                );
                if r == 0 {
                    row0_end = all_slots.len() as u32;
                }
            }
            let panel_end = all_slots.len() as u32;

            let body_text = raw.lines.join("\n");
            let body_rest_text = if raw.lines.len() > 1 {
                raw.lines[1..].join("\n")
            } else {
                String::new()
            };

            self.panels.push(PanelData {
                header: raw.header,
                body_text,
                body_rest_text,
                world_x,
                world_top_y,
                world_w: PANEL_W,
                world_h: PANEL_H,
                slot_range: panel_start..panel_end,
                header_range: panel_start..header_end,
                body_rest_range: row0_end..panel_end,
                body_item_id,
                body_row_bits: row_bits,
                body_wrap_bits: wrap_bits,
                glyph_count: (panel_end - panel_start) as usize,
                is_prose_only: false,
            });
        }

        self.total_glyphs = all_slots.len();
        self.corpus_run = Some(RetainedGlyphRun::from_slots(0, &all_slots, Vec::new()));

        let pack_ms = t_pack.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let inst_mib = (self.total_glyphs * GLYPH_FIELD_BYTES_PER_GLYPH) as f64 / (1024.0 * 1024.0);
        let rss_mib = read_rss_mib();

        if !self.startup_printed {
            self.startup_printed = true;
            eprintln!(
                "loaded {} files, {} glyphs in {:.2} ms (pack {:.2} ms, instance_mib={:.2}, rss_mib={:.1})",
                self.loaded_files_count,
                self.total_glyphs,
                cpu_ms,
                pack_ms,
                inst_mib,
                rss_mib,
            );
        }

        if !self.camera_fitted {
            let aspect = (viewport_size.x / viewport_size.y.max(1.0)) as f32;
            self.camera
                .configure_for_grid(self.grid_w, self.grid_h, aspect, true);
            self.camera_fitted = true;
        }
    }

    fn build_default_demo_scene(
        &mut self,
        cx: &mut Cx2d,
        prose_fam: makepad_draw::text::font_family::FontFamilyId,
        viewport_size: Vec2d,
        t_total: Instant,
    ) {
        let t_pack = Instant::now();
        self.loaded_files_count = 2;
        self.grid_w = 25.0;
        self.grid_h = 10.0;

        // Group 0: Left monospace terminal panel, tilted +10 deg around +Y.
        self.draw_field.set_group(
            0,
            GlyphFieldGroup {
                offset: vec3(-12.5, 4.8, 0.0),
                quat: quat_from_axis_angle(vec3(0.0, 1.0, 0.0), 0.17),
                color: vec4(1.0, 1.0, 1.0, 1.0),
                scale: vec3(1.0, 1.0, 1.0),
                ..Default::default()
            },
        );

        // Group 1: Right proportionally shaped prose panel, tilted -10 deg around +Y.
        self.draw_field.set_group(
            1,
            GlyphFieldGroup {
                offset: vec3(1.5, 4.8, 0.0),
                quat: quat_from_axis_angle(vec3(0.0, 1.0, 0.0), -0.17),
                color: vec4(1.0, 1.0, 1.0, 1.0),
                scale: vec3(1.0, 1.0, 1.0),
                ..Default::default()
            },
        );

        let lines = [
            "$ cargo test -p makepad-draw --lib",
            "running 6 tests",
            "test slot_is_exactly_20_bytes ... ok",
            "test y_off_12bit_precision    ... ok",
            "test eviction_patch_in_place  ... ok",
            "test five_backends_compile    ... ok",
            "// dim comment + underline + strike",
            "status: 20 B/glyph retained 3D field",
        ];
        let cols = 40usize;
        let rows = lines.len();
        let (row_bits, wrap_bits) = GlyphFieldItem::choose_bit_split(rows as u32, 1);
        self.draw_field.set_item(
            0,
            GlyphFieldItem {
                line_height_em: 1.35,
                world_per_em: 0.48,
                row_bits,
                wrap_bits,
                group_index: 0,
                cell_advance_em: 0.62,
                ..Default::default()
            },
        );

        let mut cells = vec![MonospaceCell::default(); cols * rows];
        for (r, line) in lines.iter().enumerate() {
            let (rgb, flags) = match r {
                0 => ([120, 220, 140], 0),
                2..=5 => ([160, 215, 255], 0),
                6 => ([150, 160, 180], GLYPH_FLAG_DIM | GLYPH_FLAG_UNDERLINE),
                7 => ([255, 200, 110], GLYPH_FLAG_STRIKE),
                _ => ([225, 230, 240], 0),
            };
            for (c, ch) in line.chars().take(cols).enumerate() {
                cells[r * cols + c] = MonospaceCell {
                    ch,
                    rgb,
                    face_idx: 0,
                    scale_idx: 0,
                    flags,
                    group_override: 0,
                };
            }
        }
        let mono_fam = self.mono_family_id.unwrap();
        let mut all_slots = Vec::new();
        let mut scratch_records = Vec::new();

        // Pack monospace lines row by row so panel 0 row 0 range is exact for live tick.
        let p0_start = all_slots.len() as u32;
        let mut p0_row0_end = p0_start;
        {
            let mut fonts = cx.fonts.borrow_mut();
            let fam = fonts.get_or_load_font_family(mono_fam);
            let face_list: std::rc::Rc<[std::rc::Rc<makepad_draw::text::font::Font>]> =
                std::rc::Rc::from(fam.fonts());
            for row in 0..rows {
                for col in 0..cols {
                    let cell = cells[row * cols + col];
                    if cell.ch == ' '
                        && (cell.flags & (GLYPH_FLAG_UNDERLINE | GLYPH_FLAG_STRIKE)) == 0
                    {
                        continue;
                    }
                    let mut resolved = None;
                    for f in face_list.iter() {
                        if let Some(gid) = f.with_ttf_parser_face(|ttf| ttf.glyph_index(cell.ch)) {
                            if gid.0 != 0 {
                                resolved = Some((f.clone(), gid.0));
                                break;
                            }
                        }
                    }
                    let slot_id = if let Some((font, gid)) = resolved {
                        self.draw_field
                            .slot_table
                            .intern_glyph(&mut fonts, &font, gid, 0.62)
                    } else {
                        0
                    };
                    all_slots.push(GlyphFieldSlot::pack(
                        col as f32 * 0.62,
                        row as u32,
                        0,
                        0,
                        row_bits,
                        wrap_bits,
                        slot_id,
                        0.0,
                        cell.rgb,
                        cell.scale_idx,
                        cell.flags,
                        0,
                        0,
                    ));
                }
                if row == 0 {
                    p0_row0_end = all_slots.len() as u32;
                }
            }
        }
        let p0_end = all_slots.len() as u32;

        // Build proportionally shaped prose (item 1).
        let prose_text = concat!(
            "DrawGlyphField 3D\n",
            "\n",
            "Proportionally shaped text rendered with Makepad's banded Slug curves, ",
            "eviction-safe 20-bit slot indirection, and uniform em-space Greeking.\n",
            "\n",
            "Both monospace terminal grids and shaped prose share a single 20-byte ",
            "GPU instance format across Metal, Vulkan, D3D11, GLES 3.0, and WebGL2."
        );
        let spans = [
            GlyphColorSpan {
                byte_start: 0,
                byte_end: 14,
                rgb: [255, 215, 120],
                scale_idx: 1,
                flags: 0,
                group_override: 0,
            },
            GlyphColorSpan {
                byte_start: 15,
                byte_end: 17,
                rgb: [130, 210, 255],
                scale_idx: 2,
                flags: 0,
                group_override: 0,
            },
        ];
        self.draw_field.set_item(
            1,
            GlyphFieldItem {
                line_height_em: 1.4,
                world_per_em: 0.48,
                row_bits: 20,
                wrap_bits: 8,
                group_index: 1,
                ..Default::default()
            },
        );
        let prose_opts = ProseRunOptions {
            item_id: 1,
            max_width_em: Some(24.0),
            default_rgb: [232, 236, 244],
            emit_records: false,
            ..Default::default()
        };
        let p1_start = all_slots.len() as u32;
        self.draw_field.append_shaped_prose_slots(
            cx,
            prose_fam,
            prose_text,
            &spans,
            &prose_opts,
            &mut all_slots,
            &mut scratch_records,
        );
        let p1_end = all_slots.len() as u32;

        let line_strings: Vec<String> = lines.iter().map(|s| (*s).to_string()).collect();
        self.panels = vec![
            PanelData {
                header: String::new(),
                body_text: line_strings.join("\n"),
                body_rest_text: line_strings[1..].join("\n"),
                world_x: -12.5,
                world_top_y: 5.2,
                world_w: 12.0,
                world_h: 8.0,
                slot_range: p0_start..p0_end,
                header_range: p0_start..p0_start,
                body_rest_range: p0_row0_end..p0_end,
                body_item_id: 0,
                body_row_bits: row_bits,
                body_wrap_bits: wrap_bits,
                glyph_count: (p0_end - p0_start) as usize,
                is_prose_only: false,
            },
            PanelData {
                header: "DrawGlyphField 3D".to_string(),
                body_text: prose_text.to_string(),
                body_rest_text: prose_text.to_string(),
                world_x: 1.5,
                world_top_y: 5.2,
                world_w: 12.0,
                world_h: 8.0,
                slot_range: p1_start..p1_end,
                header_range: p1_start..p1_start,
                body_rest_range: p1_start..p1_end,
                body_item_id: 1,
                body_row_bits: 20,
                body_wrap_bits: 8,
                glyph_count: (p1_end - p1_start) as usize,
                is_prose_only: true,
            },
        ];

        self.total_glyphs = all_slots.len();
        self.corpus_run = Some(RetainedGlyphRun::from_slots(0, &all_slots, Vec::new()));

        let pack_ms = t_pack.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let inst_mib = (self.total_glyphs * GLYPH_FIELD_BYTES_PER_GLYPH) as f64 / (1024.0 * 1024.0);
        let rss_mib = read_rss_mib();
        if !self.startup_printed {
            self.startup_printed = true;
            eprintln!(
                "loaded {} files, {} glyphs in {:.2} ms (pack {:.2} ms, instance_mib={:.2}, rss_mib={:.1})",
                self.loaded_files_count,
                self.total_glyphs,
                cpu_ms,
                pack_ms,
                inst_mib,
                rss_mib,
            );
        }

        if !self.camera_fitted {
            let aspect = (viewport_size.x / viewport_size.y.max(1.0)) as f32;
            self.camera
                .configure_for_grid(self.grid_w, self.grid_h, aspect, false);
            self.camera_fitted = true;
        }
    }

    fn draw_glyph_field_pass(&mut self, cx: &mut Cx2d, rect: Rect) {
        let aspect = (rect.size.x / rect.size.y.max(1.0)) as f32;
        let view = self.camera.view();
        let proj = self.camera.projection(aspect);
        let view_proj = Mat4f::mul(&proj, &view);

        self.pass_3d.set_camera(cx, view, proj);
        self.draw_field.set_view_proj(cx.cx, view_proj);
        self.draw_field.set_viewport_px(
            cx.cx,
            (rect.size.x * cx.current_dpi_factor()) as f32,
            (rect.size.y * cx.current_dpi_factor()) as f32,
        );
        self.draw_field.set_greeking(cx.cx, 10.0, 4.5);

        // Compute frustum-culled ranges (and mask panel 0 row 0 when live tick is active).
        let mut visible_ranges: Vec<Range<u32>> = Vec::with_capacity(16);
        for (i, panel) in self.panels.iter().enumerate() {
            let visible = if self.is_corpus {
                panel_in_frustum(
                    &view_proj,
                    panel.world_x,
                    panel.world_top_y,
                    panel.world_w,
                    panel.world_h,
                )
            } else {
                true
            };
            if !visible {
                continue;
            }
            if i == 0 && self.tick_active && self.live_line_run.is_some() {
                push_merged_range(&mut visible_ranges, panel.header_range.clone());
                push_merged_range(&mut visible_ranges, panel.body_rest_range.clone());
            } else {
                push_merged_range(&mut visible_ranges, panel.slot_range.clone());
            }
        }

        if !self.tick_active {
            self.last_upload_bytes = 0;
        }

        cx.make_child_pass(&self.pass_3d);
        cx.begin_pass(&self.pass_3d, None);
        self.draw_list_3d.begin_always(cx);
        if !visible_ranges.is_empty() {
            if let Some(run) = self.corpus_run.clone() {
                self.draw_field
                    .draw_run(cx, &run, Some(&visible_ranges));
            }
        }
        if self.tick_active {
            if let Some(live_run) = self.live_line_run.clone() {
                self.draw_field.draw_run(cx, &live_run, None);
            }
        }
        self.draw_list_3d.end(cx);
        cx.end_pass(&self.pass_3d);

        self.draw_image
            .draw_vars
            .set_texture(0, &self.color_texture_3d);
        self.draw_image.draw_abs(cx, rect);
        self.area = self.draw_image.area();
        cx.set_pass_area(&self.pass_3d, self.area);
    }

    fn draw_text_2d_pass(&mut self, cx: &mut Cx2d, rect: Rect) {
        let vp_size = rect.size;
        let lpx_per_world = self.camera.lpx_per_world(vp_size.y as f32);
        let world_per_em = if self.is_corpus { WORLD_PER_EM } else { 0.48 };
        let body_scale = ((world_per_em * lpx_per_world) / BASE_FONT_LPX).max(0.02);
        let header_scale = ((world_per_em * HEADER_SCALE * lpx_per_world) / BASE_FONT_LPX).max(0.02);

        // Keep SlugStore stats up to date while in DrawText mode.
        if self.draw_field.slot_table.unresolved_count() > 0 {
            let fonts_rc = cx.fonts.clone();
            let mut fonts = fonts_rc.borrow_mut();
            self.draw_field.slot_table.sync_evictions(&mut fonts);
        }

        // Paint dark viewport backdrop directly in the main pass (0 extra offscreen blit).
        self.draw_bg.draw_abs(cx, rect);
        self.area = self.draw_bg.area();

        let clip = vec4(
            rect.pos.x as f32,
            rect.pos.y as f32,
            (rect.pos.x + rect.size.x) as f32,
            (rect.pos.y + rect.size.y) as f32,
        );
        self.draw_text_header.draw_clip = clip;
        self.draw_text_body.draw_clip = clip;
        self.draw_text_header.font_scale = header_scale;
        self.draw_text_body.font_scale = body_scale;

        let mut drawn_glyphs = 0usize;

        // 1. Headers (proportionally shaped).
        self.draw_text_header.color = vec4(1.0, 0.831, 0.463, 1.0);
        self.draw_text_header.begin_many_instances(cx);
        for panel in &self.panels {
            if panel.header.is_empty() || panel.is_prose_only {
                continue;
            }
            let p_tl = self
                .camera
                .world_to_screen(panel.world_x, panel.world_top_y, vp_size);
            let p_br = self.camera.world_to_screen(
                panel.world_x + panel.world_w,
                panel.world_top_y - panel.world_h,
                vp_size,
            );
            if p_br.x < -20.0 || p_tl.x > vp_size.x + 20.0 || p_br.y < -20.0 || p_tl.y > vp_size.y + 20.0 {
                continue;
            }
            self.draw_text_header
                .draw_abs(cx, rect.pos + p_tl, &panel.header);
        }
        self.draw_text_header.end_many_instances(cx);

        // 2. Bodies (monospace source code or demo prose).
        self.draw_text_body.begin_many_instances(cx);
        for (idx, panel) in self.panels.iter().enumerate() {
            let p_tl = self
                .camera
                .world_to_screen(panel.world_x, panel.world_top_y, vp_size);
            let p_br = self.camera.world_to_screen(
                panel.world_x + panel.world_w,
                panel.world_top_y - panel.world_h,
                vp_size,
            );
            if p_br.x < -20.0 || p_tl.x > vp_size.x + 20.0 || p_br.y < -20.0 || p_tl.y > vp_size.y + 20.0 {
                continue;
            }
            drawn_glyphs += panel.glyph_count;

            let body_top_y = if self.is_corpus {
                panel.world_top_y - 2.3 * world_per_em
            } else {
                panel.world_top_y
            };
            let body_pos = rect.pos
                + self
                    .camera
                    .world_to_screen(panel.world_x, body_top_y, vp_size);

            if idx == 0 && self.tick_active && !self.live_line_text.is_empty() {
                self.draw_text_body.color = vec4(0.43, 0.93, 0.70, 1.0);
                self.draw_text_body
                    .draw_abs(cx, body_pos, &self.live_line_text);
                if !panel.body_rest_text.is_empty() {
                    let row1_pos = rect.pos
                        + self.camera.world_to_screen(
                            panel.world_x,
                            body_top_y - LINE_HEIGHT_EM * world_per_em,
                            vp_size,
                        );
                    self.draw_text_body.color = vec4(0.88, 0.90, 0.94, 1.0);
                    self.draw_text_body
                        .draw_abs(cx, row1_pos, &panel.body_rest_text);
                }
            } else {
                self.draw_text_body.color = vec4(0.88, 0.90, 0.94, 1.0);
                self.draw_text_body.draw_abs(cx, body_pos, &panel.body_text);
            }
        }
        self.draw_text_body.end_many_instances(cx);

        let actual_bpg = self.draw_text_body.draw_vars.as_slice().len() * 4;
        if actual_bpg > 0 {
            self.draw_text_bytes_per_glyph = actual_bpg;
        }
        self.last_upload_bytes = drawn_glyphs * self.draw_text_bytes_per_glyph;
    }
}

impl Widget for GlyphFieldViewport {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        if rect.size.x < 1.0 || rect.size.y < 1.0 {
            return DrawStep::done();
        }
        self.last_rect = rect;
        let first_init = self.corpus_run.is_none();
        self.ensure_scene(cx, rect.size);

        if self.tick_active && self.live_line_run.is_none() {
            self.rebuild_live_line(cx);
        }

        let now = Instant::now();
        if let Some(prev) = self.last_frame_instant {
            let dt_ms = now.duration_since(prev).as_secs_f64() * 1000.0;
            if dt_ms < 500.0 {
                if self.frame_dt_history.len() >= 120 {
                    self.frame_dt_history.pop_front();
                }
                self.frame_dt_history.push_back(dt_ms);
            }
        }
        self.last_frame_instant = Some(now);

        let t_draw = Instant::now();
        match self.active_backend() {
            RenderBackend::GlyphField => self.draw_glyph_field_pass(cx, rect),
            RenderBackend::DrawText => self.draw_text_2d_pass(cx, rect),
        }
        let draw_ms = t_draw.elapsed().as_secs_f64() * 1000.0;

        self.frames_drawn += 1;
        // Skip the very first one-time setup frame from steady-state p50/p95 draw stats
        // (unless we haven't recorded any sample yet).
        if !first_init || self.draw_ms_history.is_empty() {
            if self.draw_ms_history.len() >= 120 {
                self.draw_ms_history.pop_front();
            }
            self.draw_ms_history.push_back(draw_ms);
        }

        // Keep requesting frames while async HAL slug curves are still resolving.
        if self.draw_field.slot_table.unresolved_count() > 0 && self.frames_drawn < 30 {
            self.settle_next_frame = cx.new_next_frame();
        }

        // Emit one steady-state timing summary line after warm-up for CLI/automated bench runs.
        if !self.logged_bench_samples && self.draw_ms_history.len() >= 2 {
            self.logged_bench_samples = true;
            eprintln!("bench: {}", self.build_hud_string());
        }

        self.queue_hud_update(cx.cx, self.frames_drawn <= 3);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.settle_next_frame.is_event(event).is_some() {
            self.area.redraw(cx);
        }
        if self.tick_active && self.tick_next_frame.is_event(event).is_some() {
            self.live_line_run = None;
            self.tick_next_frame = cx.new_next_frame();
            self.area.redraw(cx);
        }

        match event.hits(cx, self.area) {
            Hit::FingerHoverIn(_) => cx.set_cursor(MouseCursor::Grab),
            Hit::FingerDown(fe) => {
                self.last_drag_pos = fe.abs;
                let right_btn = fe.device.mouse_button() == Some(MouseButton::SECONDARY);
                self.dragging_pan =
                    right_btn || fe.modifiers.shift || self.active_backend() == RenderBackend::DrawText;
                cx.set_cursor(MouseCursor::Grabbing);
            }
            Hit::FingerMove(fe) => {
                let delta = fe.abs - self.last_drag_pos;
                self.last_drag_pos = fe.abs;
                if self.dragging_pan {
                    let s = self.camera.lpx_per_world(self.last_rect.size.y as f32);
                    self.camera.target.x -= delta.x as f32 / s;
                    self.camera.target.y += delta.y as f32 / s;
                } else {
                    self.camera.yaw -= delta.x as f32 * 0.007;
                    self.camera.pitch = (self.camera.pitch + delta.y as f32 * 0.007).clamp(-1.4, 1.4);
                }
                self.area.redraw(cx);
            }
            Hit::FingerUp(_) => {
                self.dragging_pan = false;
                cx.set_cursor(MouseCursor::Grab);
            }
            Hit::FingerScroll(fe) if fe.scroll.y != 0.0 => {
                let local = fe.abs - self.last_rect.pos;
                let (wx_before, wy_before) =
                    self.camera.screen_to_world(local, self.last_rect.size);
                let factor = (1.0022_f32).powf(fe.scroll.y as f32).clamp(0.75, 1.35);
                let max_dist = (self.camera.default_distance * 3.0).max(160.0);
                self.camera.distance = (self.camera.distance * factor).clamp(1.2, max_dist);
                let (wx_after, wy_after) =
                    self.camera.screen_to_world(local, self.last_rect.size);
                self.camera.target.x += wx_before - wx_after;
                self.camera.target.y += wy_before - wy_after;
                self.area.redraw(cx);
            }
            _ => {}
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
}

impl App {
    fn sync_hud(&mut self, cx: &mut Cx) {
        let maybe_text = {
            let vp = self.ui.widget(cx, ids!(viewport));
            let mut guard = vp.borrow_mut::<GlyphFieldViewport>();
            guard.as_mut().and_then(|v| v.take_pending_hud())
        };
        if let Some(text) = maybe_text {
            self.ui.label(cx, ids!(hud_label)).set_text(cx, &text);
        }
    }
}

impl MatchEvent for App {
    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.ui.button(cx, ids!(backend_btn)).clicked(actions) {
            if let Some(mut vp) = self
                .ui
                .widget(cx, ids!(viewport))
                .borrow_mut::<GlyphFieldViewport>()
            {
                vp.toggle_backend(cx);
            }
            self.sync_hud(cx);
        }
        if self.ui.button(cx, ids!(tick_btn)).clicked(actions) {
            if let Some(mut vp) = self
                .ui
                .widget(cx, ids!(viewport))
                .borrow_mut::<GlyphFieldViewport>()
            {
                vp.toggle_tick(cx);
            }
            self.sync_hud(cx);
        }
        if self.ui.button(cx, ids!(reset_btn)).clicked(actions) {
            if let Some(mut vp) = self
                .ui
                .widget(cx, ids!(viewport))
                .borrow_mut::<GlyphFieldViewport>()
            {
                vp.reset_camera(cx);
            }
            self.sync_hud(cx);
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        crate::makepad_widgets::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if let Event::KeyDown(ke) = event {
            if !ke.is_repeat {
                match ke.key_code {
                    KeyCode::KeyB => {
                        if let Some(mut vp) = self
                            .ui
                            .widget(cx, ids!(viewport))
                            .borrow_mut::<GlyphFieldViewport>()
                        {
                            vp.toggle_backend(cx);
                        }
                        self.sync_hud(cx);
                    }
                    KeyCode::KeyT => {
                        if let Some(mut vp) = self
                            .ui
                            .widget(cx, ids!(viewport))
                            .borrow_mut::<GlyphFieldViewport>()
                        {
                            vp.toggle_tick(cx);
                        }
                        self.sync_hud(cx);
                    }
                    KeyCode::KeyR => {
                        if let Some(mut vp) = self
                            .ui
                            .widget(cx, ids!(viewport))
                            .borrow_mut::<GlyphFieldViewport>()
                        {
                            vp.reset_camera(cx);
                        }
                        self.sync_hud(cx);
                    }
                    _ => {}
                }
            }
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        if matches!(event, Event::NextFrame(_)) {
            self.sync_hud(cx);
        }
    }
}
