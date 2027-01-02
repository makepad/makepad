use crate::lower::{lower, Plan, Step, DATA_WIDTH};
use crate::maps::{BakedMap, BakedSet, MapFormat};
use crate::shaders::*;
use makepad_draw::*;
use makepad_texture_recipe::Program;
use std::collections::VecDeque;

/// How a set's maps are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    Rgba8,
    /// BC7 colour and occlusion maps, BC5 normals.
    Bc,
    Astc4x4,
}

impl Encoding {
    fn format(self, map: Map) -> MapFormat {
        match self {
            Self::Rgba8 => MapFormat::Rgba8,
            Self::Bc if map == Map::Normal => MapFormat::Bc5,
            Self::Bc => MapFormat::Bc7,
            Self::Astc4x4 => MapFormat::Astc4x4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BakeId(u64);

/// The maps of a set, as the shaders number them. A layer's normals carry its
/// roughness beside them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Map { Base, Normal, Orm, LayerNormal }
const MODEL_MAPS: &[Map] = &[Map::Base, Map::Normal, Map::Orm];
const LAYER_MAPS: &[Map] = &[Map::Base, Map::LayerNormal];

/// A map before encoding: its full level, then levels up to 2, 6 and the last.
/// Each group averages the last level of the one before it, so no texel takes
/// long and the full level is read only twice.
type Chain = [usize; 4];
const GROUP_ENDS: [usize; 3] = [2, 6, usize::MAX];

#[derive(Debug)]
enum Work {
    Recipe(Step),
    Surface { fields: usize, to: usize, map: Map },
    Mips { from: usize, to: usize, texel: [f32; 2], row: usize, side: usize, levels: usize, weighted: bool },
    /// The best line through every block; from `lines`, two where one is far
    /// off, sharing their bits in one of three ways.
    Fit { map: Map, of: Chain, folds: Chain, lines: Option<usize>, sharing: usize, to: usize },
    Encode { map: Map, of: Chain, folds: Chain, lines: Option<usize>, to: usize },
}

impl Work {
    fn to(&self) -> usize {
        match self {
            Self::Recipe(Step::Run { to, .. } | Step::Blur { to, .. }) => to.0,
            Self::Surface { to, .. } | Self::Mips { to, .. } | Self::Fit { to, .. } | Self::Encode { to, .. } => *to,
        }
    }
    /// What a GPU profile calls the pass.
    fn name(&self) -> &'static str {
        match self {
            Self::Recipe(Step::Run { .. }) => "bake recipe",
            Self::Recipe(Step::Blur { .. }) => "bake blur",
            Self::Surface { .. } => "bake surface",
            Self::Mips { .. } => "bake mips",
            Self::Fit { .. } => "bake fit",
            Self::Encode { .. } => "bake encode",
        }
    }
    fn reads(&self) -> Vec<usize> {
        match self {
            Self::Recipe(Step::Run { sources, .. }) => sources.iter().map(|t| t.0).collect(),
            Self::Recipe(Step::Blur { from, .. }) => vec![from.0],
            Self::Surface { fields, .. } => vec![*fields],
            Self::Mips { from, .. } => vec![*from],
            Self::Fit { of, folds, lines, .. } | Self::Encode { of, folds, lines, .. } => of.iter().chain(folds).chain(lines).copied().collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape { width: usize, height: usize, bytes: bool }

/// Everything a bake will draw. Making one is plain work, for any thread.
#[derive(Debug)]
pub struct BakePlan {
    size: usize,
    metallic: f32,
    encoding: Encoding,
    maps: &'static [Map],
    /// The relief's depth in tiles.
    depth: f32,
    data: Vec<f32>,
    data_height: usize,
    shapes: Vec<Shape>,
    works: Vec<Work>,
    /// The last work that reads each target.
    last_read: Vec<usize>,
}

impl BakePlan {
    /// A model material's maps: colour and coverage, normals, and occlusion,
    /// roughness and metalness. `size` is the baked side, a power of two from
    /// 4; the program's own size is the CPU evaluator's.
    pub fn new(program: &Program, size: usize, metallic: f32, encoding: Encoding) -> Result<Self, String> {
        let coverage = program.validate()?.alpha;
        Self::of(program, size, metallic, encoding, MODEL_MAPS, coverage)
    }

    /// The two maps of a layer of a painted surface: colour with the height in
    /// alpha, and normals with the roughness in alpha.
    pub fn layer(program: &Program, size: usize, encoding: Encoding) -> Result<Self, String> {
        let height = program.validate()?.height;
        Self::of(program, size, 0.0, encoding, LAYER_MAPS, Some(height))
    }

    fn of(program: &Program, size: usize, metallic: f32, encoding: Encoding, maps: &'static [Map], alpha: Option<usize>) -> Result<Self, String> {
        let Plan { steps, tiles, data, fields, base, normal_strength } = lower(program, size, alpha)?;
        let tile = Shape { width: size, height: size, bytes: false };
        let mut plan = Self {
            size, metallic, encoding, maps, depth: 0.01 * normal_strength, data_height: data.len() / (DATA_WIDTH * 4), data,
            shapes: vec![tile; tiles], works: steps.into_iter().map(Work::Recipe).collect(), last_read: Vec::new(),
        };
        let mut normals = None;
        for &map in maps {
            if map == Map::Base {
                // Coverage weighs colour in the smaller levels; height does not.
                let chain = plan.chain(base.0, maps == MODEL_MAPS);
                plan.encode(map, chain, chain, alpha.is_none());
                continue;
            }
            let to = plan.target(tile);
            plan.works.push(Work::Surface { fields: fields.0, to, map });
            let chain = plan.chain(to, false);
            plan.encode(map, chain, *normals.get_or_insert(chain), map != Map::LayerNormal);
        }
        plan.last_read = vec![0; plan.shapes.len()];
        for (i, work) in plan.works.iter().enumerate() { for read in work.reads() { plan.last_read[read] = i; } }
        Ok(plan)
    }

    fn target(&mut self, shape: Shape) -> usize { self.shapes.push(shape); self.shapes.len() - 1 }

    /// The levels below a full one. A small map leaves out the groups it has
    /// no levels for.
    fn chain(&mut self, full: usize, weighted: bool) -> Chain {
        let levels = self.size.ilog2() as usize;
        let (mut chain, mut done, mut from, mut row) = ([full; 4], 0, full, 0);
        for (group, end) in GROUP_ENDS.into_iter().enumerate() {
            let (side, end) = (self.size >> done, end.min(levels));
            if end > done {
                let Shape { width, height, .. } = self.shapes[from];
                let to = self.target(Shape { width: side / 2, height: side, bytes: false });
                self.works.push(Work::Mips { from, to, texel: [1.0 / width as f32, 1.0 / height as f32], row, side, levels: end - done, weighted });
                // The stack's last level starts two of its sides from the end.
                (from, row, done) = (to, side - 2 * (self.size >> end), end);
            }
            chain[group + 1] = from;
        }
        chain
    }

    fn encode(&mut self, map: Map, of: Chain, folds: Chain, opaque: bool) {
        let format = self.encoding.format(map);
        let fits = match format { MapFormat::Rgba8 | MapFormat::Bc5 => 0, MapFormat::Astc4x4 => 1, MapFormat::Bc7 if opaque => 2, MapFormat::Bc7 => 4 };
        let mut lines = None;
        for fit in 0..fits {
            let blocks = BakedMap::chain_bytes(format, self.size) / 16;
            let to = self.target(Shape { width: self.size, height: blocks.div_ceil(self.size), bytes: false });
            self.works.push(Work::Fit { map, of, folds, lines, sharing: fit.max(1) - 1, to });
            lines = Some(to);
        }
        let to = self.target(encoded(format, self.size));
        self.works.push(Work::Encode { map, of, folds, lines, to });
    }
}

/// The target a map's whole chain is encoded into.
fn encoded(format: MapFormat, size: usize) -> Shape { Shape { width: size, height: BakedMap::chain_bytes(format, size).div_ceil(size * 4), bytes: true } }

struct Shaders {
    run: BakeRun,
    blur: BakeBlur,
    surface: BakeSurface,
    mips: BakeMips,
    texels: BakeTexels,
    line: BakeLine,
    line_astc: BakeLineAstc,
    two_lines: BakeTwoLines,
    bc7: BakeBc7,
    bc5: BakeBc5,
    astc: BakeAstc,
}

struct Pass { pass: DrawPass, list: DrawList }

impl Pass {
    fn withdraw(&self, cx: &mut Cx) {
        self.pass.clear_color_textures(cx);
        self.pass.withdraw(cx);
    }
}

struct Active {
    id: BakeId,
    plan: BakePlan,
    data: Texture,
    targets: Vec<Option<Texture>>,
    /// The first work not yet drawn.
    next: usize,
    /// The works before `next` still to be painted.
    passes: Vec<(usize, Pass)>,
    recorded: u64,
}

/// A bake whose blocks are on their way back.
struct Reading {
    id: BakeId,
    size: usize,
    formats: Vec<MapFormat>,
    maps: Vec<(Pass, Texture, Option<ReadbackTicket>, Option<Result<Vec<u8>, String>>)>,
}

/// Draws queued plans, `texels_a_frame` at a time (one pass at the least).
pub struct Baker {
    pub texels_a_frame: usize,
    shaders: Option<Box<Shaders>>,
    queue: VecDeque<(BakeId, BakePlan)>,
    active: Option<Active>,
    reading: Vec<Reading>,
    /// Targets no bake holds, by shape.
    free: Vec<(Shape, Texture)>,
    /// Every pipeline has drawn once, so a painted pass is a whole one.
    warm: Vec<Encoding>,
    ids: u64,
}

impl Default for Baker {
    fn default() -> Self {
        Self { texels_a_frame: 16 << 20, shaders: None, queue: VecDeque::new(), active: None, reading: Vec::new(), free: Vec::new(), warm: Vec::new(), ids: 0 }
    }
}

impl Baker {
    pub fn queue(&mut self, plan: BakePlan) -> BakeId {
        self.ids += 1;
        self.queue.push_back((BakeId(self.ids), plan));
        BakeId(self.ids)
    }

    /// Work is queued, being drawn or read back: the host keeps drawing.
    pub fn is_busy(&self) -> bool { !self.queue.is_empty() || self.active.is_some() || !self.reading.is_empty() }

    /// Bytes of GPU targets held, by bakes and for reuse.
    pub fn target_bytes(&self) -> usize {
        let bytes = |s: &Shape| s.width * s.height * if s.bytes { 4 } else { 16 };
        let active = self.active.iter().flat_map(|a| a.plan.shapes.iter().zip(&a.targets)).filter(|(_, t)| t.is_some()).map(|(s, _)| bytes(s)).sum::<usize>();
        active + self.free.iter().map(|(s, _)| bytes(s)).sum::<usize>()
    }

    /// Lets go of the targets kept for the next bake.
    pub fn release(&mut self) { self.free.clear(); }

    /// Draws the next passes as children of the pass being drawn. Call it on
    /// every draw while [`Baker::is_busy`].
    pub fn draw(&mut self, cx: &mut CxDraw) {
        self.request(cx.cx);
        if self.active.is_none() && self.queue.is_empty() { return; }
        if self.shaders.is_none() {
            self.shaders = cx.try_with_vm(|vm| Box::new(Shaders {
                run: BakeRun::script_new_with_default(vm),
                blur: BakeBlur::script_new_with_default(vm),
                surface: BakeSurface::script_new_with_default(vm),
                mips: BakeMips::script_new_with_default(vm),
                texels: BakeTexels::script_new_with_default(vm),
                line: BakeLine::script_new_with_default(vm),
                line_astc: BakeLineAstc::script_new_with_default(vm),
                two_lines: BakeTwoLines::script_new_with_default(vm),
                bc7: BakeBc7::script_new_with_default(vm),
                bc5: BakeBc5::script_new_with_default(vm),
                astc: BakeAstc::script_new_with_default(vm),
            }));
            if self.shaders.is_none() { return; }
        }
        if !self.settle(cx) { return; }
        if self.active.is_none() {
            let Some((id, mut plan)) = self.queue.pop_front() else { return };
            let data = Texture::new_with_format(cx.cx, TextureFormat::VecRGBAf32 { width: DATA_WIDTH, height: plan.data_height, data: Some(std::mem::take(&mut plan.data)), updated: TextureUpdated::Full });
            self.active = Some(Active { id, data, targets: vec![None; plan.shapes.len()], next: 0, passes: Vec::new(), recorded: 0, plan });
        }
        self.record(cx);
    }

    /// The bakes read back since the last call. Poll it on `Event::Signal`,
    /// or on any event.
    pub fn take(&mut self, cx: &mut Cx) -> Vec<(BakeId, Result<BakedSet, String>)> {
        let mut done = Vec::new();
        for reading in &mut self.reading {
            for (at, (_, _, ticket, result)) in reading.maps.iter_mut().enumerate() {
                let Some(asked) = *ticket else { continue };
                let Some(read) = cx.try_take_texture_readbacks_for(&[asked]).pop() else { continue };
                *ticket = None;
                let bytes = BakedMap::chain_bytes(reading.formats[at], reading.size);
                *result = Some(read.data.map_err(|e| format!("bake: reading a map back: {e:?}")).and_then(|data| {
                    data.get(..bytes).map(<[u8]>::to_vec).ok_or_else(|| format!("bake: {} of a map's {bytes} bytes came back", data.len()))
                }));
            }
        }
        let mut waiting = Vec::new();
        for mut reading in std::mem::take(&mut self.reading) {
            if reading.maps.len() < reading.formats.len() || reading.maps.iter().any(|(_, _, _, result)| result.is_none()) { waiting.push(reading); continue; }
            let size = reading.size;
            let mut maps = Vec::new();
            for ((pass, texture, _, result), format) in reading.maps.drain(..).zip(std::mem::take(&mut reading.formats)) {
                pass.withdraw(cx);
                self.free.push((encoded(format, size), texture));
                maps.push(result.expect("read").map(|data| BakedMap { format, size, data }));
            }
            let set = maps.into_iter().collect::<Result<Vec<_>, _>>().map(|maps| {
                let mut maps = maps.into_iter();
                BakedSet { base_color: maps.next().expect("colour"), normal: maps.next().expect("normals"), orm: maps.next() }
            });
            done.push((reading.id, set));
        }
        self.reading = waiting;
        done
    }

    /// Asks for the maps not yet asked for; one refused for want of room is
    /// asked for again on the next draw.
    fn request(&mut self, cx: &mut Cx) {
        for (_, texture, ticket, result) in self.reading.iter_mut().flat_map(|r| &mut r.maps) {
            if ticket.is_some() || result.is_some() { continue; }
            match texture.read_back(cx, ReadbackRequest::default()) {
                Ok(asked) => *ticket = Some(asked),
                Err(ReadbackError::Backpressure) => return,
                Err(e) => *result = Some(Err(format!("bake: reading a map back: {e:?}"))),
            }
        }
    }

    /// Whether the passes drawn before are painted; then their targets are
    /// freed, and a bake drawn to its end moves on to be read.
    fn settle(&mut self, cx: &mut CxDraw) -> bool {
        let Some(active) = &mut self.active else { return true };
        let warm = self.warm.contains(&active.plan.encoding);
        let painted = active.passes.iter().all(|(_, p)| if warm { cx.cx.passes[p.pass.draw_pass_id()].painted_serial >= active.recorded } else { p.pass.painted_whole_once_since(cx.cx, active.recorded) });
        if !painted {
            // The same recording paints once its pipelines are ready.
            attach(cx, &active.passes);
            return false;
        }
        let whole = active.next == active.plan.works.len();
        let mut maps = Vec::new();
        for (work, p) in active.passes.drain(..) {
            if let Work::Encode { to, .. } = active.plan.works[work] {
                // Kept with its target, unattached, for the read to follow.
                p.pass.withdraw(cx.cx);
                maps.push((p, active.targets[to].clone().expect("drawn"), None, None));
            } else {
                p.withdraw(cx.cx);
            }
        }
        if !maps.is_empty() {
            match self.reading.iter_mut().find(|r| r.id == active.id) {
                Some(reading) => reading.maps.extend(maps),
                None => self.reading.push(Reading { id: active.id, size: active.plan.size, formats: active.plan.maps.iter().map(|m| active.plan.encoding.format(*m)).collect(), maps }),
            }
        }
        for (i, slot) in active.targets.iter_mut().enumerate() {
            if active.plan.shapes[i].bytes || active.plan.last_read[i] >= active.next { continue; }
            if let Some(texture) = slot.take() { self.free.push((active.plan.shapes[i], texture)); }
        }
        if whole {
            if !warm { self.warm.push(active.plan.encoding); }
            self.active = None;
            self.request(cx.cx);
        }
        true
    }

    fn record(&mut self, cx: &mut CxDraw) {
        let (active, shaders) = (self.active.as_mut().expect("a bake to draw"), self.shaders.as_mut().expect("made"));
        let (mut texels, start) = (0, active.next);
        while let Some(work) = active.plan.works.get(active.next) {
            let shape = active.plan.shapes[work.to()];
            texels += shape.width * shape.height;
            if active.next > start && texels > self.texels_a_frame { break; }
            let texture = match self.free.iter().position(|(s, _)| *s == shape) {
                Some(at) => self.free.swap_remove(at).1,
                None => {
                    let size = TextureSize::Fixed { width: shape.width, height: shape.height };
                    Texture::new_with_format(cx.cx, if shape.bytes { TextureFormat::RenderBGRAu8 { size, initial: true } } else { TextureFormat::RenderRGBAf32 { size, initial: true } })
                }
            };
            active.targets[work.to()] = Some(texture);
            active.passes.push((active.next, Pass { pass: DrawPass::new_with_name(cx.cx, work.name()), list: DrawList::new(cx.cx) }));
            active.next += 1;
        }
        attach(cx, &active.passes);
        for (work, p) in &mut active.passes {
            let work = &active.plan.works[*work];
            let draw = shaders.set(cx.cx, &active.plan, &active.targets, &active.data, work);
            let shape = active.plan.shapes[work.to()];
            draw.draw_vars.set_uniform(cx.cx, id!(target), &[shape.width as f32, shape.height as f32]);
            let size = dvec2(shape.width as f64, shape.height as f64);
            let mut cx = Cx2d::new(cx);
            p.pass.set_size(cx.cx, size);
            p.pass.set_color_texture(cx.cx, active.targets[work.to()].as_ref().expect("made"), DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
            cx.begin_pass(&p.pass, Some(1.0));
            p.pass.set_size(cx.cx, size);
            p.list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            draw.draw_abs(&mut cx, Rect { pos: dvec2(0.0, 0.0), size });
            cx.end_pass_sized_turtle();
            p.list.end(&mut cx);
            cx.end_pass(&p.pass);
        }
        active.recorded = cx.cx.repaint_id();
    }
}

/// Puts each pass under the next and the last under the pass being drawn, so
/// they always paint in order.
fn attach(cx: &mut CxDraw, passes: &[(usize, Pass)]) {
    for pair in passes.windows(2) { pair[0].1.pass.set_pass_parent(cx.cx, pair[1].1.pass.draw_pass_id()); }
    if let Some((_, last)) = passes.last() { cx.make_child_pass(&last.pass); }
}

impl Shaders {
    /// The program of a work, its textures and uniforms set.
    fn set(&mut self, cx: &Cx, plan: &BakePlan, targets: &[Option<Texture>], data: &Texture, work: &Work) -> &mut DrawQuad {
        let at = |i: usize| targets[i].as_ref().expect("a target is held until its last reader has painted");
        match work {
            Work::Recipe(Step::Run { first, count, sources, .. }) => {
                let draw = &mut self.run.draw_super;
                draw.draw_vars.set_texture(0, data);
                for slot in 0..crate::lower::SOURCES { draw.draw_vars.set_texture(slot + 1, sources.get(slot).map_or(data, |t| at(t.0))); }
                draw.draw_vars.set_uniform(cx, id!(data_inv), &[1.0 / DATA_WIDTH as f32, 1.0 / plan.data_height as f32]);
                draw.draw_vars.set_uniform(cx, id!(code), &[*first as f32, *count as f32]);
                draw
            }
            Work::Recipe(Step::Blur { from, vertical, digit, .. }) => {
                let draw = &mut self.blur.draw_super;
                draw.draw_vars.set_texture(0, at(from.0));
                draw.draw_vars.set_uniform(cx, id!(along), if *vertical { &[0.0, 1.0] } else { &[1.0, 0.0] });
                draw.draw_vars.set_uniform(cx, id!(digit), &[digit.stride, digit.digit, digit.covered, f32::from(digit.first)]);
                let (back, scale) = digit.finish.unwrap_or((0.0, 1.0));
                draw.draw_vars.set_uniform(cx, id!(finish), &[back, scale, f32::from(digit.finish.is_some()), 0.0]);
                draw
            }
            Work::Surface { fields, map, .. } => {
                let draw = &mut self.surface.draw_super;
                draw.draw_vars.set_texture(0, at(*fields));
                draw.draw_vars.set_uniform(cx, id!(surface), &[f32::from(*map == Map::Orm), plan.depth, f32::from(*map == Map::LayerNormal), 0.0]);
                draw
            }
            Work::Mips { from, texel, row, side, levels, weighted, .. } => {
                let draw = &mut self.mips.draw_super;
                draw.draw_vars.set_texture(0, at(*from));
                draw.draw_vars.set_uniform(cx, id!(from), &[texel[0], texel[1], *row as f32, *side as f32]);
                draw.draw_vars.set_uniform(cx, id!(make), &[*levels as f32, f32::from(*weighted), 0.0, 0.0]);
                draw
            }
            Work::Fit { map, of, folds, lines, .. } | Work::Encode { map, of, folds, lines, .. } => {
                let format = plan.encoding.format(*map);
                let draw = match (work, format, lines) {
                    (Work::Fit { .. }, MapFormat::Astc4x4, _) => &mut self.line_astc.draw_super,
                    (Work::Fit { .. }, _, None) => &mut self.line.draw_super,
                    (Work::Fit { .. }, _, Some(_)) => &mut self.two_lines.draw_super,
                    (_, MapFormat::Rgba8, _) => &mut self.texels.draw_super,
                    (_, MapFormat::Bc7, _) => &mut self.bc7.draw_super,
                    (_, MapFormat::Bc5, _) => &mut self.bc5.draw_super,
                    (_, MapFormat::Astc4x4, _) => &mut self.astc.draw_super,
                };
                for (slot, i) in of.iter().chain(folds).enumerate() { draw.draw_vars.set_texture(slot, at(*i)); }
                draw.draw_vars.set_uniform(cx, id!(map), &[plan.size as f32, *map as usize as f32, plan.metallic, 0.0]);
                if let Work::Fit { sharing, .. } = work { draw.draw_vars.set_uniform(cx, id!(trials), &[4.0, 16.0, *sharing as f32, 0.0]); }
                if format != MapFormat::Rgba8 {
                    // A pass without lines to read still binds the slot.
                    let lines = lines.unwrap_or(of[0]);
                    let shape = plan.shapes[lines];
                    draw.draw_vars.set_texture(of.len() + folds.len(), at(lines));
                    draw.draw_vars.set_uniform(cx, id!(lines_at), &[1.0 / shape.width as f32, 1.0 / shape.height as f32, shape.width as f32, 0.0]);
                }
                draw
            }
        }
    }
}
