//! Shaping stays here; the HAL owns all rasterisation and atlas storage.
use makepad_font_core::{
    font::{Font, FontId},
    font_face::{FontData, FontFace},
    harfrust,
};
#[cfg(feature = "desktop")]
use makepad_script::{id, LiveId};
use makepad_hal::{
    font::{wire, FontSource, GlyphEntry},
    CmdWriter, HalEvent, Id,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const FONT_ID: u32 = 1;
// The existing bundled asset, without linking any widget code or copying fonts.
const FONT: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf");
type Key = (u32, u32); // glyph id, exact requested pixels/em bits

pub struct Glyph {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub row_width: f32,
}

pub struct Shaped {
    pub glyphs: Vec<Glyph>,
    pub rows: usize,
    pub width: f32,
    row_starts: Vec<usize>,
    baseline: [f32; 2],
}

impl Shaped {
    pub fn visible(&self, top: f32, bottom: f32, size: f32, height: f32) -> &[Glyph] {
        let first = ((top - self.baseline[1] - size) / height).floor().max(0.0) as usize;
        let end = (((bottom - self.baseline[0] + size) / height).floor() + 1.0).max(0.0) as usize;
        &self.glyphs
            [self.row_starts[first.min(self.rows)]..self.row_starts[end.max(first).min(self.rows)]]
    }
}

#[derive(Hash, PartialEq, Eq)]
struct RunKey {
    text: String,
    size: u32,
    width: u32,
    height: u32,
}
struct Cached {
    shaped: Arc<Shaped>,
    used: bool,
}

pub struct Text {
    font: Font,
    opened: bool,
    atlas: Id,
    generation: u32,
    ready: HashMap<Key, GlyphEntry>,
    pending: HashSet<Key>,
    used: HashSet<Key>,
    /// the glyphs of what draws apart from the boot window's frames (the JIT ring's tooltip):
    /// never released by those frames while pinned
    pinned: HashSet<Key>,
    pinning: bool,
    runs: HashMap<RunKey, Cached>,
}

impl Text {
    pub fn new(writer: &mut CmdWriter) -> Result<Self, String> {
        let face = FontFace::from_data_and_index(FontData::from_vec(FONT.to_vec()), 0)
            .ok_or("Invalid bundled boot font")?;
        let font = Font::new(FontId::from("relax-boot"), face, 0.0, 0.0);
        writer.open_font(FONT_ID, 0, &[], FontSource::Bytes(FONT));
        Ok(Self {
            font,
            opened: false,
            atlas: Id::NONE,
            generation: 0,
            ready: HashMap::new(),
            pending: HashSet::new(),
            used: HashSet::new(),
            pinned: HashSet::new(),
            pinning: false,
            runs: HashMap::new(),
        })
    }

    pub fn event(&mut self, event: &HalEvent<'_>) -> Result<bool, String> {
        match *event {
            HalEvent::FontOpened {
                font: FONT_ID,
                status,
                ..
            } => {
                if status != wire::font_status::OPENED {
                    return Err(format!(
                        "HAL could not open the boot font (status {status})"
                    ));
                }
                self.opened = true;
            }
            HalEvent::AtlasInfo {
                kind: wire::atlas::RASTER,
                texture,
                generation,
                ..
            } => {
                if self.generation != 0 && self.generation != generation {
                    self.ready.clear();
                    self.pending.clear();
                }
                // a new size may have room for what had none
                self.ready.retain(|_, entry| entry.atlas_kind != wire::glyph::NO_ROOM);
                self.generation = generation;
                self.atlas = texture;
            }
            HalEvent::GlyphsReady {
                font: FONT_ID,
                count,
                entries,
            } => {
                for entry in wire::read_entries(entries, count) {
                    if entry.kind != wire::kind::SDF {
                        continue;
                    }
                    let key = (entry.glyph, entry.dpxs_bits);
                    self.pending.remove(&key);
                    self.ready.insert(key, entry);
                }
            }
            HalEvent::AtlasEvicted {
                kind: wire::atlas::RASTER,
                generation,
                count,
                slots,
            } => {
                if generation == self.generation {
                    // what had no room is asked for again: there may be room now
                    let slots: HashSet<_> = wire::read_slots(slots, count).into_iter().collect();
                    self.ready.retain(|_, entry| {
                        !slots.contains(&(entry.slot, entry.slot_gen)) && entry.atlas_kind != wire::glyph::NO_ROOM
                    });
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Where the baseline of a line of `size` sits below the line's top.
    #[cfg(feature = "desktop")]
    pub fn ascender(&self, size: f32) -> f32 {
        self.font.ascender_in_ems() * size
    }

    pub fn begin_layout(&mut self) {
        for run in self.runs.values_mut() {
            run.used = false;
        }
    }

    pub fn end_layout(&mut self) {
        self.runs.retain(|_, run| run.used);
    }

    /// One row, shortened at a character boundary if its shaped width exceeds the room.
    #[cfg(feature = "desktop")]
    pub fn single_line(&mut self, value: &str, size: f32, room: f32, height: f32) -> Arc<Shaped> {
        let value = value.lines().next().unwrap_or_default();
        let mut shape = |s: &str| self.shape(s, size, f32::INFINITY, height);
        let run = shape(value);
        if run.width <= room {
            return run;
        }
        let ends: Vec<_> = value.char_indices().map(|(i, _)| i).collect();
        let prefix = |end: usize| format!("{}…", value[..end].trim_end());
        let count = ends.partition_point(|&end| shape(&prefix(end)).width <= room);
        match ends[..count].last() {
            Some(&end) => shape(&prefix(end)),
            None => shape(""),
        }
    }

    pub fn shape(&mut self, text: &str, size: f32, width: f32, height: f32) -> Arc<Shaped> {
        let key = RunKey {
            text: text.to_owned(),
            size: size.to_bits(),
            width: width.to_bits(),
            height: height.to_bits(),
        };
        if let Some(run) = self.runs.get_mut(&key) {
            run.used = true;
            return run.shaped.clone();
        }
        let scale = size / self.font.units_per_em();
        let mut glyphs = Vec::<Glyph>::new();
        let mut row = 0;
        let mut row_starts = vec![0];
        let mut run_width = 0.0_f32;
        let ascender = self.font.ascender_in_ems() * size;
        let mut baseline = [ascender; 2];
        for paragraph in text.split('\n') {
            let mut input = harfrust::UnicodeBuffer::new();
            input.push_str(paragraph);
            let shaped = self.font.shape(&[], input);
            let infos = shaped.glyph_infos();
            let positions = shaped.glyph_positions();
            // Keep shaping clusters intact. Prefer whitespace breaks; a single
            // long path/identifier still wraps at clusters instead of overflowing.
            let mut clusters = Vec::new();
            let mut i = 0;
            while i < infos.len() {
                let mut end = i + 1;
                while end < infos.len() && infos[end].cluster == infos[i].cluster {
                    end += 1;
                }
                let advance = positions[i..end]
                    .iter()
                    .map(|p| p.x_advance as f32 * scale)
                    .sum::<f32>();
                let space = paragraph
                    .get(infos[i].cluster as usize..)
                    .and_then(|s| s.chars().next())
                    .is_some_and(char::is_whitespace);
                clusters.push((i, end, advance, space));
                i = end;
            }
            let mut x = 0.0_f32;
            let mut cluster = 0;
            while cluster < clusters.len() {
                let mut end = cluster + 1;
                if !clusters[cluster].3 {
                    while end < clusters.len() && !clusters[end].3 {
                        end += 1;
                    }
                }
                let word_width = clusters[cluster..end].iter().map(|c| c.2).sum::<f32>();
                let wrap_word = x > 0.0 && !clusters[cluster].3 && x + word_width > width;
                if wrap_word {
                    run_width = run_width.max(x);
                    for glyph in &mut glyphs[*row_starts.last().unwrap()..] {
                        glyph.row_width = x;
                    }
                    x = 0.0;
                    row += 1;
                    row_starts.push(glyphs.len());
                }
                for &(start, end, advance, space) in &clusters[cluster..end] {
                    if space && (x == 0.0 || x + advance > width) {
                        continue;
                    }
                    if x > 0.0 && x + advance > width {
                        run_width = run_width.max(x);
                        for glyph in &mut glyphs[*row_starts.last().unwrap()..] {
                            glyph.row_width = x;
                        }
                        x = 0.0;
                        row += 1;
                        row_starts.push(glyphs.len());
                    }
                    for j in start..end {
                        let offset = ascender - positions[j].y_offset as f32 * scale;
                        baseline[0] = baseline[0].min(offset);
                        baseline[1] = baseline[1].max(offset);
                        glyphs.push(Glyph {
                            id: infos[j].glyph_id,
                            x: x + positions[j].x_offset as f32 * scale,
                            y: row as f32 * height + offset,
                            row_width: 0.0,
                        });
                        x += positions[j].x_advance as f32 * scale;
                    }
                }
                cluster = end;
            }
            for glyph in &mut glyphs[*row_starts.last().unwrap()..] {
                glyph.row_width = x;
            }
            row += 1;
            run_width = run_width.max(x);
            row_starts.push(glyphs.len());
        }
        let shaped = Arc::new(Shaped {
            glyphs,
            rows: row,
            width: run_width,
            row_starts,
            baseline,
        });
        self.runs.insert(
            key,
            Cached {
                shaped: shaped.clone(),
                used: true,
            },
        );
        shaped
    }

    /// Appends the glyph instances of `line` (its top at `y`) clipped to `bounds`; the glyphs
    /// the atlas lacks are asked for in `requests`.
    #[cfg(feature = "desktop")]
    #[allow(clippy::too_many_arguments)]
    pub fn glyph_instances(
        &mut self,
        program: &crate::document::Program,
        line: &crate::TextLine,
        y: f32,
        bounds: [f32; 4],
        dpi: f32,
        requests: &mut Vec<(u32, f32)>,
        out: &mut Vec<f32>,
    ) {
        for glyph in line.run.visible(
            bounds[1] - y,
            bounds[1] + bounds[3] - y,
            line.style.size,
            line.style.height,
        ) {
            let baseline = [
                line.position[0]
                    + glyph.x
                    + (line.run.width - glyph.row_width) * line.style.align,
                y + glyph.y,
            ];
            let Some(entry) = self.lookup(glyph.id, line.style.size, dpi, requests) else {
                continue;
            };
            if entry.atlas_kind == wire::glyph::EMPTY || entry.atlas_kind == wire::glyph::NO_ROOM {
                continue;
            }
            let (rect, uv) = self.quad(entry, baseline, line.style.size);
            let (rect, uv) = crate::crop(rect, uv, bounds);
            if rect[2] <= 0.0 || rect[3] <= 0.0 {
                continue;
            }
            program.pipes[crate::document::GLYPH].instances.write(
                &[
                    (id!(rect), &rect),
                    (id!(uv), &uv),
                    (id!(color), &line.style.color),
                    (id!(atlas_plane), &[entry.plane as f32]),
                    (
                        id!(color_glyph),
                        &[if entry.atlas_kind == wire::glyph::COLOR { 1.0 } else { 0.0 }],
                    ),
                ],
                out,
            );
        }
    }

    pub fn begin_frame(&mut self) {
        self.used.clear();
    }

    pub fn lookup(
        &mut self,
        glyph: u32,
        size: f32,
        dpi: f32,
        request: &mut Vec<(u32, f32)>,
    ) -> Option<GlyphEntry> {
        let dpxs = size * dpi;
        let key = (glyph, dpxs.to_bits());
        if self.pinning {
            self.pinned.insert(key);
        } else {
            self.used.insert(key);
        }
        if let Some(entry) = self.ready.get(&key) {
            return Some(*entry);
        }
        if self.opened && self.pending.insert(key) {
            request.push((glyph, dpxs));
        }
        None
    }

    pub fn finish_frame(&mut self, writer: &mut CmdWriter, requests: &[(u32, f32)]) -> bool {
        if !requests.is_empty() {
            writer.request_glyphs(FONT_ID, wire::kind::SDF, requests);
        }
        // Only current visible text pins slots. Size changes and scrolling release
        // old claims; HAL retirement fences protect already submitted frames.
        let live: HashSet<_> = self
            .ready
            .iter()
            .filter(|(key, _)| self.used.contains(*key) || self.pinned.contains(*key))
            .map(|(_, entry)| (entry.slot, entry.slot_gen))
            .collect();
        let mut release = HashSet::new();
        self.ready.retain(|key, entry| {
            let keep = self.used.contains(key) || self.pinned.contains(key);
            if !keep && entry.slot != 0 && !live.contains(&(entry.slot, entry.slot_gen)) {
                release.insert((entry.slot, entry.slot_gen));
            }
            keep
        });
        if !release.is_empty() {
            writer.release_glyphs(&release.into_iter().collect::<Vec<_>>());
        }
        self.drawable(&self.used)
    }

    /// Whether a frame using glyphs `keys` can be drawn now: each is in the atlas. A frame with no
    /// text needs no font and no atlas (the HAL makes the atlas for the first glyph asked for):
    /// a boot window too small for its text (a remembered 320x200) is drawn, never held for an
    /// atlas nobody asks for.
    fn drawable(&self, keys: &HashSet<Key>) -> bool {
        keys.is_empty() || (self.opened && !self.atlas.is_none() && keys.iter().all(|key| self.ready.contains_key(key)))
    }

    /// What the last frame's text waits for before it can be drawn, while it waits (`drawable`).
    #[cfg(any(feature = "desktop", test))]
    pub fn waits(&self) -> Option<&'static str> {
        if self.drawable(&self.used) {
            None
        } else if !self.opened {
            Some("its text waits for its font to open")
        } else if self.atlas.is_none() {
            Some("its text waits for the glyph atlas")
        } else {
            Some("its text waits for its glyphs to be rasterized")
        }
    }

    /// A frame drawn apart from the boot window's (the JIT ring's tooltip): its glyphs are
    /// pinned (`finish_pinned`) instead of this frame's.
    #[cfg(any(feature = "desktop", test))]
    pub fn begin_pinned(&mut self) {
        self.pinned.clear();
        self.pinning = true;
    }

    /// Asks for the pinned glyphs the atlas lacks; whether they are all there to draw.
    #[cfg(any(feature = "desktop", test))]
    pub fn finish_pinned(&mut self, writer: &mut CmdWriter, requests: &[(u32, f32)]) -> bool {
        self.pinning = false;
        if !requests.is_empty() {
            writer.request_glyphs(FONT_ID, wire::kind::SDF, requests);
        }
        self.drawable(&self.pinned)
    }

    /// The pinned glyphs may go (the next frame of the boot window releases them).
    #[cfg(feature = "desktop")]
    pub fn unpin(&mut self) {
        self.pinned.clear();
    }

    pub fn atlas(&self) -> Id {
        self.atlas
    }

    /// Identical raster metric convention to DrawText: origin is relative to
    /// the baseline, with padding around the host's raster rectangle. The UVs are texels, so
    /// they stay right when the host's atlas grows.
    pub fn quad(&self, entry: GlyphEntry, baseline: [f32; 2], size: f32) -> ([f32; 4], [f32; 4]) {
        let scale = size / entry.scale;
        let [x, y, w, h] = entry.rect.map(|v| v as f32);
        let padding = entry.padding as f32;
        let rect = [
            baseline[0] + (entry.origin[0] - padding) * scale,
            baseline[1] + (-entry.origin[1] - h + padding) * scale,
            w * scale,
            h * scale,
        ];
        (rect, [x, y, x + w, y + h])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot window too small for its text (a hidden CLI run's remembered 320x200) lays out no
    /// glyph; its frame is drawable before the HAL made an atlas, which only the first glyph asked
    /// for makes. Held for the atlas, it never presented and the app never started.
    #[test]
    fn a_frame_with_no_text_draws_before_any_atlas() {
        let mut writer = CmdWriter::new(makepad_hal::session::HOST);
        let mut text = Text::new(&mut writer).unwrap();
        text.begin_frame();
        assert!(text.finish_frame(&mut writer, &[]), "a frame with no text waited for the font and its atlas");
        assert_eq!(text.waits(), None);
        text.begin_pinned();
        assert!(text.finish_pinned(&mut writer, &[]), "a pinned frame with no text waited for the atlas");
        // one glyph: it waits for the font, the atlas and the glyph
        text.begin_frame();
        let mut requests = Vec::new();
        assert!(text.lookup(3, 12.0, 1.0, &mut requests).is_none());
        assert!(!text.finish_frame(&mut writer, &requests));
        assert_eq!(text.waits(), Some("its text waits for its font to open"));
    }
}
