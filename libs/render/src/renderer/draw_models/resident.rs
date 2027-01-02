//! Static rows are published in spatial order once per placement. An
//! ordinary camera update changes only the visible ranges. This shares the
//! existing block cull, model order, material binding and draw pipelines.

use super::*;
use super::super::realm::CopyView;
use makepad_platform::retained_instances::RetainedInstances;
use std::ops::Range;

#[derive(Default)]
pub(super) struct ResidentModels {
    /// Index in the model's publication, by original placement slot.
    rows: Vec<u32>,
    models: Vec<ModelRows>,
    /// Scratch: the rows that show the cluster drawn next.
    narrowed: Vec<Range<u32>>,
}

#[derive(Default)]
struct ModelRows {
    copies: Vec<u32>,
    /// Levels whose layers all let copies share a draw; the others (glass,
    /// lightmaps, ground paint, moving parts) stay on the per-copy path.
    shared: Vec<bool>,
    /// All stock model lanes have the same instance fields. Different
    /// layers can supply different texture sampling and shading flags.
    streams: Vec<Stream>,
    /// Per LOD: its mesh, its mesh where only the stand-in casts, its stand-in.
    levels: Vec<[Selection; 3]>,
}

type Stream = ([u32; 4], ResidentRows);

pub(super) struct Batch<'a> {
    copies: &'a [u32],
    streams: &'a mut Vec<Stream>,
    selection: &'a Selection,
    /// The rows drawn; none for all of them.
    ranges: &'a [Range<u32>],
}

#[derive(Default)]
struct Selection {
    visible: Vec<u32>,
    ranges: Vec<Range<u32>>,
    first: Option<usize>,
    cut: bool,
    fade: bool,
}

fn shares_draws(m: &LoadedModel) -> bool {
    m.lm_source.is_none() && m.sky.is_none() && !m.has_moving_parts()
        && std::iter::once(&m.material).chain(m.extra_draws.iter().map(|l| &l.4)).all(|l| {
            l.traced_required.is_none() && !l.optics.transmits()
                && l.surface.as_ref().is_none_or(|s| {
                    s.definition.fur.is_none() && s.definition.alpha_mode != 2 && s.splat.is_none()
                })
        })
}

impl ResidentModels {
    pub(super) fn reset(&mut self, models: usize, copies: usize) {
        self.rows.clear();
        self.rows.resize(copies, u32::MAX);
        self.models.clear();
        self.models.resize_with(models, || ModelRows { levels: vec![Default::default()], ..Default::default() });
    }

    pub(super) fn place(&mut self, at: usize, i: usize) {
        self.models[at].copies.push(i as u32);
    }

    pub(super) fn rebuild(&mut self, models: &[(String, LoadedModel)], instances: CopyView<'_>) {
        let position = |i: u32| {
            let m = &instances[i as usize].transform.v;
            vec3f(m[12], 0.0, m[14])
        };
        for (model, (_, m)) in self.models.iter_mut().zip(models) {
            // A single placement can reuse the same row for every cluster,
            // material and grid level without changing the order of draws.
            if model.copies.len() < 2 { continue; }
            // Only copies with shared uniforms and layer selection may
            // also share a draw. Keep the others on the per-copy path.
            model.shared.clear();
            model.shared.extend(std::iter::once(m).chain(m.lods.iter().map(|(_, l)| l)).map(shares_draws));
            if !model.shared.contains(&true) {
                model.copies.clear();
                continue;
            }
            model.copies.retain(|&i| instances[i as usize].layer_materials.is_empty());
            if model.copies.len() < 2 { continue; }
            model.levels.resize_with(1 + m.lods.len(), Default::default);
            let mut min = position(model.copies[0]);
            let mut max = min;
            for &i in &model.copies {
                let p = position(i);
                min = Vec3f::min_componentwise(min, p);
                max = Vec3f::max_componentwise(max, p);
            }
            let order = ground_order(min, max);
            // Reuse the reverse map as sort storage during registration.
            for &i in &model.copies {
                self.rows[i as usize] = order(position(i));
            }
            model.copies.sort_unstable_by_key(|&i| (self.rows[i as usize], i));
            for (row, &i) in model.copies.iter().enumerate() {
                self.rows[i as usize] = row as u32;
            }
        }
    }

    pub(super) fn repaint(&mut self) {
        for batch in &mut self.models { batch.streams.clear(); }
    }

    pub(super) fn collect(&mut self, order: &mut ModelOrder, models: &[(String, LoadedModel)],
        instances: CopyView<'_>, scale: f32, caster_eye: Option<Vec3f>,
        occluder: Option<(Vec3f, Vec3f)>,
    ) {
        if self.models.is_empty() { return; }
        for selection in self.models.iter_mut().flat_map(|m| m.levels.iter_mut().flatten()) {
            selection.first = None;
            selection.cut = false;
            selection.fade = false;
            selection.visible.clear();
            selection.ranges.clear();
        }
        // Choose the nearest representative before the distance sort, so
        // sorting scales with the batch count even for a whole forest.
        order.order.retain(|&(i, lod, window)| {
            let Some(&row) = self.rows.get(i) else { return true };
            if row == u32::MAX || window != 0.0 { return true; }
            let Some(at) = order.slots[i] else { return true };
            let model = &mut self.models[at];
            if model.copies.len() < 2 || !model.shared[lod] { return true; }
            // A Splash material's params and the lamps are uniforms: only
            // copies alike in both share the draw.
            let copy = &instances[i];
            let like = &instances[model.copies[0] as usize];
            if copy.custom_material != like.custom_material || copy.lamps != like.lamps || names_padded(&order.padded, copy) { return true; }
            let root = &models[at].1;
            let shown = if lod == 0 { root } else { &root.lods[lod - 1].1 };
            // In the transition bands, both the screen-door window and
            // the self-shadow weight belong to the individual copy.
            let far = match shown.stand_in.map(|s| s.distance * scale) {
                Some(d) if chain_fade_windows(d, order.distances[i]).is_some() => return true,
                Some(d) => d > 0.0 && order.distances[i] >= d,
                None => false,
            };
            let own = match (root.stand_in, caster_eye) {
                (Some(s), Some(eye)) => crate::gpu_lightmap::stand_in_weight(&copy.transform, eye, s.distance * scale),
                _ => 0.0,
            };
            let class = match (far, own) {
                (true, _) if caster_eye.is_none() || own == 1.0 => 2,
                (false, 0.0) => 0,
                (false, 1.0) => 1,
                _ => return true,
            };
            let selection = &mut model.levels[lod][class];
            selection.cut |= copy.color_adjust.w > 0.5;
            if !selection.fade {
                if let Some((eye, focus)) = occluder {
                    let (center, radius) = variants::bounding_sphere(root.min, root.max, &copy.transform);
                    selection.fade = variants::in_occluder_fade(eye, focus, center, radius);
                }
            }
            selection.visible.push(row);
            if selection.first.is_none_or(|j| order.distances[i] < order.distances[j]) {
                selection.first = Some(i);
            }
            false
        });
        for model in &mut self.models {
            for (lod, selection) in model.levels.iter_mut().enumerate().flat_map(|(lod, l)| l.iter_mut().map(move |s| (lod, s))) {
                let Some(i) = selection.first else { continue };
                order.order.push((i, lod, 0.0));
                if selection.visible.len() == model.copies.len() { continue; }
                resident_ranges(&mut selection.visible, &mut selection.ranges);
            }
        }
    }

    pub(super) fn batch(&mut self, at: usize, i: usize) -> Option<Batch<'_>> {
        self.submission(at, i, false, false)
    }

    /// Keep, for one cluster's draw, the visible copies `shows` takes (by
    /// placement slot). False when there are none.
    pub(super) fn narrow(&mut self, at: usize, i: usize, mut shows: impl FnMut(usize) -> bool) -> bool {
        self.narrowed.clear();
        let Some(model) = self.models.get(at) else { return false };
        let Some(selection) = model.levels.iter().flatten().find(|s| s.first == Some(i)) else { return false };
        let mut add = |row: u32| {
            if !shows(model.copies[row as usize] as usize) { return; }
            match self.narrowed.last_mut().filter(|r| r.end == row) {
                Some(run) => run.end += 1,
                None => self.narrowed.push(row..row + 1),
            }
        };
        // Whole publications keep no ranges, and their rows unsorted.
        if selection.ranges.is_empty() {
            (0..model.copies.len() as u32).for_each(&mut add);
        } else {
            selection.ranges.iter().cloned().flatten().for_each(&mut add);
        }
        !self.narrowed.is_empty()
    }

    /// `narrowed`: only the rows the last [`Self::narrow`] kept.
    pub(super) fn submission(&mut self, at: usize, i: usize, fixed_body: bool, narrowed: bool) -> Option<Batch<'_>> {
        let model = self.models.get_mut(at)?;
        let selection = if fixed_body && model.copies.as_slice() == [i as u32] {
            &model.levels[0][0]
        } else {
            model.levels.iter().flatten().find(|s| s.first == Some(i))?
        };
        let ranges = if narrowed { &self.narrowed } else { &selection.ranges };
        Some(Batch { copies: &model.copies, streams: &mut model.streams, selection, ranges })
    }
}

impl Batch<'_> {
    pub(super) fn count(&self) -> usize { self.selection.visible.len() }
    pub(super) fn rows(&self) -> usize {
        if self.ranges.is_empty() { self.copies.len() } else { self.ranges.iter().map(|r| r.len()).sum() }
    }
    pub(super) fn clips(&self) -> bool { self.selection.cut }
    pub(super) fn fades(&self) -> bool { self.selection.fade }

    fn publication(&mut self, draw: &mut DrawSceneSkinned, instances: CopyView<'_>)
        -> (&mut ResidentRows, &[Range<u32>])
    {
        let slots = draw.as_slice().len();
        let layout = [slots as u32, draw.prelit.to_bits(), draw.tex_mag.x.to_bits(), draw.tex_mag.y.to_bits()];
        let at = self.streams.iter().position(|(key, _)| *key == layout).unwrap_or_else(|| {
            let saved = (draw.transform, draw.tint, draw.color_adjust_ctl, draw.depth_bias);
            let mut rows = Vec::with_capacity(slots * self.copies.len());
            for &i in self.copies {
                let copy = &instances[i as usize];
                draw.transform = copy.transform;
                draw.tint = copy.tint;
                draw.color_adjust_ctl = copy.color_adjust;
                draw.depth_bias = copy.depth_order * 1.0e-3;
                rows.extend_from_slice(draw.as_slice());
            }
            (draw.transform, draw.tint, draw.color_adjust_ctl, draw.depth_bias) = saved;
            let resource = RetainedInstances::new(slots, rows.into()).expect("complete model instances");
            self.streams.push((layout, ResidentRows::new(resource)));
            self.streams.len() - 1
        });
        (&mut self.streams[at].1, self.ranges)
    }

    pub(super) fn draw(mut self, cx: &mut Cx3d, recordings: &mut RowRecordings, draw: &mut DrawSceneSkinned, instances: CopyView<'_>,
        opaque: Option<DrawShaderId>,
    ) {
        if !draw.draw_vars.can_instance() { return; }
        let stock = draw.draw_vars.draw_shader_id;
        draw.draw_vars.draw_shader_id = opaque.or(stock);
        draw.draw_vars.ensure_shader_ready(cx.cx);
        if draw.draw_vars.draw_shader_id.is_some() {
            draw.ground_y = 0.0;
            let (stream, ranges) = self.publication(draw, instances);
            let area = stream.draw(cx, recordings, &mut draw.draw_vars, ranges);
            draw.draw_vars.area = cx.update_area_refs(draw.draw_vars.area, area);
        }
        draw.draw_vars.draw_shader_id = stock;
    }
}

#[test]
fn one_placement_keeps_layer_selection_and_reuses_each_material_layout() {
    let mut cx = variants::tests::shader_cx();
    let mut draw = cx.with_vm(|vm| DrawSceneSkinned::script_new_with_default(vm));
    draw.draw_vars.ensure_shader_ready(&mut cx);
    let mut copy = ModelInstance::on_body_authored("tile".into(), 1.0, Vec3f::default(), &Mat4f::identity());
    copy.dynamic = false;
    copy.transform.v[12] = 27.0;
    let copies = [copy];
    let mut rows = ResidentModels::default();
    rows.reset(1, 1);
    rows.place(0, 0);
    assert!(rows.batch(0, 0).is_none(), "individual layers still choose their own LOD and material");
    assert!(rows.submission(0, 0, false, false).is_none(), "changing instance fields need immediate submission");
    assert!(rows.submission(0, 1, true, false).is_none(), "a dynamic copy cannot borrow the static row");
    let mut paint = |nearest| {
        draw.tex_mag.x = nearest;
        let mut batch = rows.submission(0, 0, true, false).unwrap();
        let (stream, ranges) = batch.publication(&mut draw, copies.view());
        assert!(ranges.is_empty());
        assert_eq!(stream.rows.count(), 1);
        assert_eq!(stream.rows.data()[14], 27.0);
        stream.rows.id()
    };
    let id = paint(0.0);
    assert_ne!(paint(1.0), id);
    assert_eq!(paint(0.0), id);
}
