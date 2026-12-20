//! A panel: the picture on a card. The app supplies rows of cells (buttons, toggles, text);
//! the panel lays them out in texels, hit-tests them, shows the hovered one and redraws its
//! texture only when what it shows changed. Colours and text come from the system theme.

use crate::card::Card;
use crate::remote_render::wire_pose;
use makepad_desk_link::xr::{LocalCellKind, LocalQuadPanel, LocalUiCell, LocalUiRow};
pub use makepad_desk_link::xr::LocalTone as Tone;
use makepad_widgets::*;
use std::fmt::{Display, Write as _};
use std::ops::Range;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.math.*
    use mod.shader.*

    // A card in the room: its front shows the panel's texture, its edge and back the card's
    // colour.
    mod.draw.DrawXrCard = mod.std.set_type_default() do #(DrawXrCard::script_shader(vm)){
        ..mod.draw.DrawCube
        image: texture_2d(float)
        // the part of the texture the face shows, from its top left (1, 1: all of it)
        uv_span: uniform(vec2(1.0, 1.0))
        v_uv: varying(vec2f)
        v_front: varying(float)
        vertex: fn() {
            let pos = self.get_size() * self.geom.geom_pos + self.get_pos()
            let model_view = self.draw_list.view_transform * self.transform
            self.world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            // the texture's rows run down from its top; the cube face's v runs up
            self.v_uv = vec2(self.geom.geom_uv.x, 1.0 - self.geom.geom_uv.y) * self.uv_span
            self.v_front = step(0.5, self.geom.geom_normal.z)
            self.lit_color = self.color
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        pixel: fn() {
            if self.v_front < 0.5 {
                return vec4(self.color.xyz * 0.6, 1.0)
            }
            let c = self.image.sample(self.v_uv)
            return vec4(c.xyz + self.color.xyz * (1.0 - c.w), 1.0)
        }
    }

    mod.widgets.XrPanel = set_type_default() do #(XrPanel::script_component(vm)){
        draw_card: mod.draw.DrawXrCard{color: theme.color_bg_app}
        draw_slider +: {pixel: fn() { return self.color }}
        draw_bg +: {color: theme.color_bg_app}
        draw_text +: {color: theme.color_text text_style: theme.font_regular{font_size: 22.0}}
        color_bg: theme.color_bg_app
        color_cell: theme.color_outset
        color_cell_hover: theme.color_outset_hover
        color_on: theme.color_focus
        color_text: theme.color_text
        color_meta: theme.color_text_meta
        color_error: theme.color_error
        color_warning: theme.color_warning
        color_info: theme.color_info
        color_good: theme.color_success
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawXrCard {
    #[deref]
    pub draw_super: DrawCube,
}

/// A cell's width in its row: a share of what fixed cells leave, or texels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    Flex(f32),
    Fixed(f64),
}

impl Width {
    pub const FILL: Width = Width::Flex(1.0);
}

/// A row's height: texels, or a share of what fixed rows leave (a list).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Height {
    Fixed(f64),
    Fill,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CellKind {
    /// A pressable cell.
    Button,
    /// A pressable cell that shows a state (on: the accent).
    Toggle(bool),
    /// A captured horizontal control, with its value in 0..1.
    Slider(f32),
    /// Text, left aligned, not pressable.
    Text,
    /// Text centred in its cell, not pressable.
    Heading,
    /// Centred status text on a tinted background.
    Badge,
    /// An empty slot that keeps its place and its id (an unused list row): not drawn, hit.
    Blank,
}

impl CellKind {
    fn pressable(self) -> bool {
        matches!(self, CellKind::Button | CellKind::Toggle(_) | CellKind::Slider(_) | CellKind::Blank)
    }
}

#[derive(Clone, Debug)]
struct Cell {
    id: u32,
    kind: CellKind,
    width: Width,
    tone: Tone,
    text: Range<usize>,
    rect: Rect,
}

#[derive(Clone, Debug)]
struct Row {
    height: Height,
    cells: Range<usize>,
}

/// The rows the app writes into the panel ([`XrPanel::set`]).
#[derive(Default)]
pub struct Rows {
    rows: Vec<Row>,
    cells: Vec<Cell>,
    text: String,
}

impl Rows {
    fn clear(&mut self) {
        self.rows.clear();
        self.cells.clear();
        self.text.clear();
    }

    /// A new row of `height`; the cells that follow go in it.
    pub fn row(&mut self, height: Height) -> &mut Self {
        let at = self.cells.len();
        self.rows.push(Row { height, cells: at..at });
        self
    }

    fn cell(&mut self, id: u32, kind: CellKind, width: Width, tone: Tone, label: impl Display) -> &mut Self {
        if self.rows.is_empty() {
            self.row(Height::Fixed(52.0));
        }
        let from = self.text.len();
        let _ = write!(self.text, "{label}");
        self.cells.push(Cell { id, kind, width, tone, text: from..self.text.len(), rect: Rect::default() });
        self.rows.last_mut().unwrap().cells.end = self.cells.len();
        self
    }

    pub fn button(&mut self, id: u32, label: impl Display, width: Width) -> &mut Self {
        self.cell(id, CellKind::Button, width, Tone::Normal, label)
    }

    pub fn toggle(&mut self, id: u32, label: impl Display, on: bool, width: Width) -> &mut Self {
        self.cell(id, CellKind::Toggle(on), width, Tone::Normal, label)
    }

    pub fn slider(&mut self, id: u32, value: f32, width: Width) -> &mut Self {
        self.cell(id, CellKind::Slider(value.clamp(0.0, 1.0)), width, Tone::Normal, "")
    }

    /// A pressable row of text in a tone (a list entry).
    pub fn entry(&mut self, id: u32, label: impl Display, tone: Tone, width: Width) -> &mut Self {
        self.cell(id, CellKind::Button, width, tone, label)
    }

    pub fn text(&mut self, label: impl Display, tone: Tone, width: Width) -> &mut Self {
        self.cell(u32::MAX, CellKind::Text, width, tone, label)
    }

    pub fn heading(&mut self, label: impl Display, tone: Tone, width: Width) -> &mut Self {
        self.cell(u32::MAX, CellKind::Heading, width, tone, label)
    }

    pub fn badge(&mut self, label: impl Display, tone: Tone, width: Width) -> &mut Self {
        self.cell(u32::MAX, CellKind::Badge, width, tone, label)
    }

    pub fn blank(&mut self, id: u32, width: Width) -> &mut Self {
        self.cell(id, CellKind::Blank, width, Tone::Normal, "")
    }
}

#[derive(Script, ScriptHook)]
pub struct XrPanel {
    /// The texture's size (texels).
    #[live(512.0)]
    pub width: f64,
    #[live(384.0)]
    pub height: f64,
    /// The card's width in the room (m); its height follows the texture's aspect.
    #[live(0.16)]
    pub meters: f32,
    /// The margin and the space between cells (texels).
    #[live(12.0)]
    pub pad: f64,
    /// The space between list rows (texels).
    #[live(4.0)]
    pub list_gap: f64,
    /// The card is only as wide as its texts reach (a chip that fits its label): it shows the
    /// texture's left part, and its size follows.
    #[live(false)]
    pub fit_width: bool,
    #[live]
    draw_card: DrawXrCard,
    #[live]
    draw_slider: DrawCube,
    #[live]
    draw_bg: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    color_bg: Vec4f,
    #[live]
    color_cell: Vec4f,
    #[live]
    color_cell_hover: Vec4f,
    #[live]
    color_on: Vec4f,
    #[live]
    color_text: Vec4f,
    #[live]
    color_meta: Vec4f,
    #[live]
    color_error: Vec4f,
    #[live]
    color_warning: Vec4f,
    #[live]
    color_info: Vec4f,
    #[live]
    color_good: Vec4f,
    #[rust]
    rows: Rows,
    /// What the rows show, as the app's key (None: never set).
    #[rust]
    key: Option<u64>,
    #[rust]
    hover: Option<u32>,
    #[rust]
    dirty: bool,
    #[rust]
    tex: Option<PanelTexture>,
    /// How much of the texture's width the card shows (texels; 0 before the rows are set).
    #[rust]
    shown: f64,
    #[rust]
    render_local_mode: bool,
    #[rust]
    quad: Option<QuadFeedback>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct QuadFeedback {
    pub hover: [Option<u32>; 2],
    pub pressed: [Option<u32>; 2],
    pub opacity: f32,
}

struct PanelTexture {
    pass: DrawPass,
    list: DrawList,
    texture: Texture,
}

impl XrPanel {
    /// Keep layout, updates and pointing active while routing painting to the headset.
    pub fn set_render_local_mode(&mut self, enabled: bool) {
        self.render_local_mode = enabled;
    }

    /// Export the current row layout. A pose is relative to the chosen anchor
    /// (room by default). Preserve cell ids across snapshots for active drags.
    pub fn to_local_quad_panel(&self, id: u32, pose: Pose, size_m: Vec2f) -> LocalQuadPanel {
        let mut flags = LocalQuadPanel::VISIBLE;
        if self.rows.cells.iter().any(|c| c.kind.pressable()) {
            flags |= LocalQuadPanel::INTERACTIVE;
        }
        let rows = self.rows.rows.iter().map(|r| LocalUiRow {
            height: match r.height { Height::Fill => 0.0, Height::Fixed(h) => h as f32 },
            cells: self.rows.cells[r.cells.clone()].iter().map(|c| LocalUiCell {
                action_id: c.id, label: self.rows.text[c.text.clone()].to_owned(), tone: c.tone,
                width: match c.width {
                    _ if self.fit_width => c.rect.size.x as f32,
                    Width::Fixed(px) => px as f32,
                    Width::Flex(weight) => -weight,
                },
                kind: match c.kind {
                    CellKind::Text => LocalCellKind::Readout,
                    CellKind::Heading => LocalCellKind::Heading,
                    CellKind::Button => LocalCellKind::Button,
                    CellKind::Toggle(on) => LocalCellKind::Toggle(on),
                    CellKind::Slider(value) => LocalCellKind::Slider { value, min: 0.0, max: 1.0, step: 0.0 },
                    CellKind::Badge => LocalCellKind::Badge,
                    CellKind::Blank => LocalCellKind::Blank,
                },
            }).collect(),
        }).collect();
        LocalQuadPanel {
            panel_id: id, pose: wire_pose(pose), size_m: [size_m.x, size_m.y],
            pixel_size: [self.shown_width().ceil() as u32, self.height.ceil() as u32],
            opacity: 1.0, flags, pad: self.pad as f32, list_gap: self.list_gap as f32,
            font_size: self.draw_text.text_style.font_size, rows, ..Default::default()
        }
    }

    pub(crate) fn apply_local(&mut self, panel: &LocalQuadPanel) {
        let [w, h] = panel.pixel_size.map(f64::from);
        if self.width != w || self.height != h {
            self.tex = None;
            self.width = w;
            self.height = h;
        }
        self.pad = panel.pad.max(0.0) as f64;
        self.list_gap = panel.list_gap.max(0.0) as f64;
        let font = if panel.font_size > 0.0 { panel.font_size } else { 22.0 }.min(h as f32);
        self.draw_text.text_style.font_size = font;
        self.rows.clear();
        if !panel.title.is_empty() {
            self.rows.row(Height::Fixed(2.0 * font as f64)).heading(&panel.title, Tone::Normal, Width::FILL);
        }
        for row in &panel.rows {
            self.rows.row(if row.height > 0.0 { Height::Fixed(row.height as f64) } else { Height::Fill });
            for c in &row.cells {
                let width = if c.width > 0.0 { Width::Fixed(c.width as f64) }
                    else if c.width < 0.0 { Width::Flex(-c.width) } else { Width::FILL };
                let kind = match c.kind {
                    LocalCellKind::Readout => CellKind::Text,
                    LocalCellKind::Heading => CellKind::Heading,
                    LocalCellKind::Button => CellKind::Button,
                    LocalCellKind::Toggle(on) => CellKind::Toggle(on),
                    LocalCellKind::Slider { value, min, max, .. } if max > min => CellKind::Slider(((value - min) / (max - min)).clamp(0.0, 1.0)),
                    LocalCellKind::Slider { .. } => CellKind::Text,
                    LocalCellKind::Badge => CellKind::Badge,
                    LocalCellKind::Blank => CellKind::Blank,
                };
                self.rows.cell(c.action_id, kind, width, c.tone, &c.label);
            }
        }
        self.layout();
        self.dirty = true;
    }

    pub(crate) fn preview(&mut self, id: u32, kind: CellKind) {
        if let Some(c) = self.rows.cells.iter_mut().find(|c| c.id == id && c.kind.pressable()) {
            if c.kind != kind {
                c.kind = kind;
                self.dirty = true;
            }
        }
    }

    pub(crate) fn render_quad(&mut self, cx: &mut Cx2d, feedback: QuadFeedback) -> bool {
        if self.quad != Some(feedback) {
            self.quad = Some(feedback);
            self.dirty = true;
        }
        let repaint = self.dirty || self.tex.is_none();
        self.render(cx);
        repaint
    }

    /// The card's size in the room (m).
    pub fn size(&self) -> Vec2f {
        let width = self.width.max(1.0);
        vec2f(self.meters * (self.shown_width() / width) as f32, self.meters * (self.height / width) as f32)
    }

    /// The texels of the texture's width the card shows: all of it, or with `fit_width` as far
    /// as its texts reach.
    fn shown_width(&self) -> f64 {
        if self.fit_width && self.shown > 0.0 { self.shown } else { self.width }
    }

    /// The rows: `fill` writes them when `key` (what they show) changed since the last call.
    pub fn set(&mut self, key: u64, fill: impl FnOnce(&mut Rows)) {
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.rows.clear();
        fill(&mut self.rows);
        self.layout();
        if self.fit_width {
            // as far as the widest text reaches (the estimate of the glyphs' advance `render`
            // draws with), and the same margin again on its right
            let font = self.draw_text.text_style.font_size as f64;
            let reach = self.rows.cells.iter().filter(|c| c.kind != CellKind::Blank && !matches!(c.kind, CellKind::Slider(_))).map(|c| c.rect.pos.x + 12.0 + self.rows.text[c.text.clone()].chars().count() as f64 * font * 0.58).fold(0.0, f64::max);
            self.shown = (reach + 12.0 + self.pad).min(self.width);
        }
        self.dirty = true;
    }

    /// The panel's picture, once rendered.
    pub fn texture(&self) -> Option<&Texture> {
        self.tex.as_ref().map(|t| &t.texture)
    }

    /// The pressable cell under the hover (shown lit).
    pub fn set_hover(&mut self, hover: Option<u32>) {
        if self.hover != hover {
            self.hover = hover;
            self.dirty = true;
        }
    }

    pub fn hover(&self) -> Option<u32> {
        self.hover
    }

    /// Move a slider without rewriting rows or repainting the text texture. Its track and
    /// knob are geometry on the card's front, drawn at the current value each frame.
    pub fn set_slider_value(&mut self, id: u32, value: f32) {
        if let Some(c) = self.rows.cells.iter_mut().find(|c| c.id == id) {
            if matches!(c.kind, CellKind::Slider(_)) && value.is_finite() {
                c.kind = CellKind::Slider(value.clamp(0.0, 1.0));
            }
        }
    }

    /// Project an unbounded card coordinate onto a slider's track (clamped at its ends).
    pub fn slider_at(&self, id: u32, uv: Vec2f) -> Option<f32> {
        let c = self.rows.cells.iter().find(|c| c.id == id && matches!(c.kind, CellKind::Slider(_)))?;
        let (left, width) = slider_track(c);
        Some(((uv.x as f64 * self.shown_width() - left) / width.max(1.0)).clamp(0.0, 1.0) as f32)
    }

    fn layout(&mut self) {
        let (pad, w, h) = (self.pad, self.width, self.height);
        let Rows { rows, cells, .. } = &mut self.rows;
        let fixed: f64 = rows.iter().map(|r| if let Height::Fixed(h) = r.height { h } else { 0.0 }).sum();
        let fills = rows.iter().filter(|r| r.height == Height::Fill).count();
        // the gaps: the pad between rows, the list gap before and between fill rows
        let mut gaps = pad * 2.0;
        for k in 1..rows.len() {
            gaps += if rows[k].height == Height::Fill { self.list_gap } else { pad };
        }
        let fill_h = if fills > 0 { ((h - fixed - gaps) / fills as f64).max(0.0) } else { 0.0 };
        let mut y = pad;
        for (k, row) in rows.iter().enumerate() {
            if k > 0 {
                y += if row.height == Height::Fill { self.list_gap } else { pad };
            }
            let rh = match row.height {
                Height::Fixed(h) => h,
                Height::Fill => fill_h,
            };
            let cells = &mut cells[row.cells.clone()];
            let n = cells.len();
            let fixed_w: f64 = cells.iter().map(|c| if let Width::Fixed(w) = c.width { w } else { 0.0 }).sum();
            let flex: f32 = cells.iter().map(|c| if let Width::Flex(f) = c.width { f } else { 0.0 }).sum();
            let free = (w - pad * (n as f64 + 1.0) - fixed_w).max(0.0);
            let mut x = pad;
            for c in cells.iter_mut() {
                let cw = match c.width {
                    Width::Fixed(w) => w,
                    Width::Flex(f) => if flex > 0.0 { free * (f / flex) as f64 } else { 0.0 },
                };
                c.rect = Rect { pos: dvec2(x, y), size: dvec2(cw, rh) };
                x += cw + pad;
            }
            y += rh;
        }
    }

    /// Where a cell's centre is on the card: (u, v) in 0..1.
    pub fn cell_uv(&self, id: u32) -> Option<Vec2f> {
        let c = self.rows.cells.iter().find(|c| c.id == id)?;
        let at = c.rect.pos + c.rect.size * 0.5;
        Some(vec2f((at.x / self.shown_width()) as f32, (at.y / self.height) as f32))
    }

    /// Where the lit cells (toggles that are on) sit on the card, down from its top: their mean
    /// v, weighted by area (what a picture of the card shows in the accent).
    pub fn lit_v(&self) -> Option<f32> {
        let (mut sum, mut area) = (0.0f64, 0.0f64);
        for c in self.rows.cells.iter().filter(|c| c.kind == CellKind::Toggle(true)) {
            let a = c.rect.size.x * c.rect.size.y;
            sum += (c.rect.pos.y + c.rect.size.y * 0.5) / self.height * a;
            area += a;
        }
        (area > 0.0).then(|| (sum / area) as f32)
    }

    /// The pressable cell at (u, v) in 0..1 of the card.
    pub fn cell_at(&self, uv: Vec2f) -> Option<u32> {
        let p = dvec2(uv.x as f64 * self.shown_width(), uv.y as f64 * self.height);
        self.rows.cells.iter().find(|c| c.kind.pressable() && c.rect.contains(p)).map(|c| c.id)
    }

    /// The pressable cell a ray points at on `card`.
    pub fn hit(&self, card: &Card, origin: Vec3f, dir: Vec3f) -> Option<u32> {
        card.hit(origin, dir).and_then(|(uv, _)| self.cell_at(uv))
    }

    /// The pressable cell a fingertip touches on `card`.
    pub fn poke(&self, card: &Card, tip: Vec3f) -> Option<u32> {
        card.poke(tip).and_then(|uv| self.cell_at(uv))
    }

    fn tone(&self, t: Tone) -> Vec4f {
        match t {
            Tone::Normal => self.color_text,
            Tone::Meta => self.color_meta,
            Tone::Error => self.color_error,
            Tone::Warning => self.color_warning,
            Tone::Info => self.color_info,
            Tone::Good => self.color_good,
        }
    }

    /// The texture, redrawn when what it shows changed: a child pass of the pass being drawn
    /// (call inside the XR pass, before the card is drawn).
    pub fn render(&mut self, cx: &mut Cx2d) {
        if self.render_local_mode { return; }
        let opacity = self.quad.map_or(1.0, |q| q.opacity);
        let fade = |mut color: Vec4f| {
            color.w = color.w.clamp(0.0, 1.0) * opacity;
            color
        };
        if self.tex.is_none() {
            let size = (self.width as usize, self.height as usize);
            let texture = Texture::new_with_format(cx.cx, TextureFormat::RenderBGRAu8 { size: TextureSize::Fixed { width: size.0, height: size.1 }, initial: true });
            let pass = DrawPass::new_with_name(cx.cx, "xr panel");
            pass.set_color_texture(cx.cx, &texture, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
            pass.set_size(cx.cx, dvec2(self.width, self.height));
            self.tex = Some(PanelTexture { pass, list: DrawList::new(cx.cx), texture });
            self.dirty = true;
        }
        let tex = self.tex.as_mut().unwrap();
        cx.make_child_pass(&tex.pass);
        if !self.dirty {
            return;
        }
        self.dirty = false;
        cx.begin_pass(&tex.pass, Some(1.0));
        tex.list.begin_always(cx);
        // the pass's own root turtle: it is no part of the layout around the pass that holds it
        cx.begin_root_turtle(dvec2(self.width, self.height), Layout::default());
        self.draw_bg.color = fade(self.color_bg);
        self.draw_bg.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size: dvec2(self.width, self.height) });
        let font = self.draw_text.text_style.font_size as f64;
        for k in 0..self.rows.cells.len() {
            let c = &self.rows.cells[k];
            let (kind, rect, id, tone, range) = (c.kind, c.rect, c.id, c.tone, c.text.clone());
            if kind == CellKind::Blank || rect.size.x <= 0.0 || rect.size.y <= 0.0 {
                continue;
            }
            let mut label_width = rect.size.x;
            if kind.pressable() {
                let hovered = self.hover == Some(id) || self.quad.is_some_and(|q| q.hover.contains(&Some(id)));
                let pressed = self.quad.is_some_and(|q| q.pressed.contains(&Some(id)));
                let base = if kind == CellKind::Toggle(true) { self.color_on } else { self.color_cell };
                self.draw_bg.color = fade(if pressed {
                    self.color_on * 1.3
                } else if hovered {
                    if kind == CellKind::Toggle(true) { base * 1.25 } else { self.color_cell_hover }
                } else {
                    base
                });
                self.draw_bg.draw_abs(cx, rect);
            } else if kind == CellKind::Badge {
                let mut tint = self.tone(tone);
                tint.w *= 0.2;
                self.draw_bg.color = fade(tint);
                self.draw_bg.draw_abs(cx, rect);
            }
            if let CellKind::Slider(value) = kind {
                if self.quad.is_none() { continue; }
                let (left, width) = slider_track(c);
                let mid = rect.pos.y + rect.size.y * 0.5;
                let knob = left + width * value as f64;
                for (x, w, h, color) in [
                    (left, width, 4.0, self.color_meta),
                    (left, knob - left, 4.0, self.color_on),
                    (knob - 7.0, 14.0, rect.size.y.min(28.0), self.color_text),
                ] {
                    self.draw_bg.color = fade(color);
                    self.draw_bg.draw_abs(cx, Rect { pos: dvec2(x, mid - h * 0.5), size: dvec2(w, h) });
                }
                if range.is_empty() { continue; }
                label_width = left - rect.pos.x;
            }
            // what fits the cell (an estimate of the glyphs' advance)
            let text = &self.rows.text[range];
            let fits = (((label_width - 24.0).max(0.0) / (font * 0.62)) as usize).max(1);
            let text = &text[..text.char_indices().nth(fits).map_or(text.len(), |(b, _)| b)];
            let shown = text.chars().count() as f64;
            let x = if matches!(kind, CellKind::Heading | CellKind::Badge) { rect.pos.x + (rect.size.x - shown * font * 0.55) * 0.5 } else { rect.pos.x + 12.0 };
            self.draw_text.color = fade(self.tone(tone));
            self.draw_text.draw_abs(cx, dvec2(x, rect.pos.y + rect.size.y * 0.5 - font * 0.64), text);
        }
        cx.end_pass_sized_turtle();
        let tex = self.tex.as_mut().unwrap();
        tex.list.end(cx);
        cx.end_pass(&tex.pass);
    }

    /// The card with this panel's picture, in a 3D scene.
    pub fn draw(&mut self, cx: &mut Cx3d, card: &Card) {
        self.draw_in(cx, card, &Mat4f::identity());
    }

    /// As [`XrPanel::draw`], the card's room pose taken through `room_to_scene` first (a pass
    /// whose scene is not the room).
    pub fn draw_in(&mut self, cx: &mut Cx3d, card: &Card, room_to_scene: &Mat4f) {
        if self.render_local_mode { return; }
        let Some(tex) = &self.tex else { return };
        self.draw_card.draw_vars.set_texture(0, &tex.texture);
        self.draw_card.transform = Mat4f::mul(room_to_scene, &card.matrix());
        self.draw_card.cube_pos = vec3f(0.0, 0.0, 0.0);
        self.draw_card.cube_size = vec3f(card.size.x, card.size.y, 0.003);
        let shown = self.shown_width();
        self.draw_card.draw_vars.set_uniform(cx.cx, live_id!(uv_span), &[(shown / self.width.max(1.0)) as f32, 1.0]);
        self.draw_card.draw(cx);
        let draw = &mut self.draw_slider;
        draw.transform = self.draw_card.transform;
        let scale = vec2f(card.size.x / shown as f32, card.size.y / self.height as f32);
        for c in &self.rows.cells {
            let CellKind::Slider(value) = c.kind else { continue };
            let (left, width) = slider_track(c);
            let mid = c.rect.pos.y + c.rect.size.y * 0.5;
            for (x, w, h, z, color) in [
                (left + width * 0.5, width, 4.0, 0.002, self.color_meta),
                (left + width * value as f64, 16.0, c.rect.size.y.min(28.0), 0.003, self.color_on),
            ] {
                draw.color = color;
                draw.cube_pos = vec3f((x as f32 - shown as f32 * 0.5) * scale.x, (self.height as f32 * 0.5 - mid as f32) * scale.y, z);
                draw.cube_size = vec3f(w as f32 * scale.x, h as f32 * scale.y, 0.001);
                draw.draw(cx);
            }
        }
    }
}

fn slider_track(cell: &Cell) -> (f64, f64) {
    let mut rect = cell.rect;
    if !cell.text.is_empty() {
        let label_width = rect.size.x * 0.4;
        rect.pos.x += label_width;
        rect.size.x -= label_width;
    }
    let inset = 12.0f64.min(rect.size.x * 0.5);
    (rect.pos.x + inset, (rect.size.x - 2.0 * inset).max(0.0))
}
