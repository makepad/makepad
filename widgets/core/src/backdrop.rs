//! Ordered backdrop checkpoints for a compositor. Disjoint glass surfaces share
//! a Gaussian pyramid; only intervening content in a sampling footprint creates
//! another one. Blur work is deferred until all requested levels are known.
use crate::{
    gauss_stack::GaussStack,
    gauss_view::{GaussBlurSnapshot, GAUSS_VIEW_LEVELS},
    makepad_draw::*,
    view::View,
    window::{DrawGaussDownsample, DrawGaussScene, DrawGaussUpsample},
};

fn overlaps(a: Rect, b: Rect) -> bool {
    a.pos.x < b.pos.x + b.size.x
        && a.pos.x + a.size.x > b.pos.x
        && a.pos.y < b.pos.y + b.size.y
        && a.pos.y + a.size.y > b.pos.y
}
fn inflate(r: Rect, by: f64) -> Rect {
    Rect { pos: r.pos - dvec2(by, by), size: r.size + dvec2(2.0 * by, 2.0 * by) }
}
/// How far past a glass surface's rect its blur reads: the downsample kernel,
/// smooth upsampling and bicubic taps, and a lens's displacement.
fn blur_support(level: f64, reach: f64) -> f64 {
    2.0f64.powf(level.ceil() + 2.0) + reach.max(0.0)
}
/// Where glass at `rect` blurred to `level` reads its backdrop: content
/// outside this never shows in it.
pub fn glass_footprint(rect: Rect, level: f64) -> Rect {
    inflate(rect, blur_support(level, 0.0))
}
/// Pyramid levels a snapshot at `level` needs: the shader samples floor(level)
/// and floor(level)+1, even at integer levels.
fn snapshot_levels(level: f64) -> usize {
    (level.floor() as usize + 1).min(GAUSS_VIEW_LEVELS)
}

/// Composited frames a stack the scene stopped needing is kept for. The
/// overlap depth flips as surfaces cross (a glass window dragged over
/// another); freeing a full-size pyramid at once allocated it again on the
/// next crossing.
const STACK_IDLE_FRAMES: u32 = 120;

/// How many stacks to keep: all while recent frames needed them, then the
/// deepest any frame of the last idle window needed.
#[derive(Default)]
struct StackRetention {
    idle: u32,
    recent: usize,
}
impl StackRetention {
    fn keep(&mut self, held: usize, used: usize) -> usize {
        if used >= held {
            *self = Self::default();
            return held;
        }
        self.recent = self.recent.max(used);
        self.idle += 1;
        if self.idle < STACK_IDLE_FRAMES {
            return held;
        }
        let keep = self.recent;
        *self = Self::default();
        keep
    }
}

/// The pyramid of one texture-cached source (a wallpaper), as last recorded.
struct StillBackdrop {
    stack: GaussStack,
    recorded: Option<StillKey>,
    /// Frames ended (`age_still`) since one sampled it.
    unused: u32,
}
#[derive(Clone, Copy, PartialEq)]
struct StillKey {
    source: DrawPassId,
    bounds: Rect,
    size: Vec2d,
    dpi: f64,
    levels: usize,
}

#[derive(Default)]
struct BackdropReuse {
    source: Option<usize>,
    covered: Vec<Rect>,
}
impl BackdropReuse {
    fn needs_checkpoint(&self, rect: Rect, level: f64, reach: f64) -> bool {
        // Include the downsample kernel, smooth upsampling and bicubic taps —
        // and how far a lens reads OUTSIDE its rect (the peak displacement
        // plus any chroma), or content moving just past the rim would change
        // what the glass shows without a new checkpoint.
        let sample = inflate(rect, blur_support(level, reach));
        self.source.is_none() || self.covered.iter().any(|r| overlaps(*r, sample))
    }
    fn checkpoint(&mut self, source: usize) {
        self.source = Some(source);
        self.covered.clear();
    }
}

pub struct BackdropCompositor {
    stacks: Vec<GaussStack>,
    retention: StackRetention,
    still: Option<StillBackdrop>,
    levels: Vec<usize>,
    content_passes: Vec<(usize, DrawPassId)>,
    current: usize,
    size: Vec2d,
    reuse: BackdropReuse,
    downsample: DrawGaussDownsample,
    upsample: DrawGaussUpsample,
    scene: DrawGaussScene,
}
impl BackdropCompositor {
    pub fn new(cx: &mut Cx) -> Self {
        Self {
            stacks: Vec::new(),
            retention: StackRetention::default(),
            still: None,
            levels: Vec::new(),
            content_passes: Vec::new(),
            current: 0,
            size: dvec2(0.0, 0.0),
            reuse: BackdropReuse::default(),
            downsample: cx.with_vm(|vm| DrawGaussDownsample::script_new_with_default(vm)),
            upsample: cx.with_vm(|vm| DrawGaussUpsample::script_new_with_default(vm)),
            scene: cx.with_vm(|vm| DrawGaussScene::script_new_with_default(vm)),
        }
    }

    /// The pass the desk scene is recorded into.
    pub fn scene_pass_id(&self) -> Option<DrawPassId> {
        self.stacks.first().map(|stack| stack.scene_pass_id())
    }
    /// Draw all layers in window-local coordinates, including in a cached View.
    pub fn begin(&mut self, cx: &mut Cx2d) {
        self.size = cx.owning_window_or_root_pass_size();
        self.current = 0;
        self.levels.clear();
        self.content_passes.clear();
        self.reuse = BackdropReuse::default();
        self.begin_segment(cx);
    }
    fn begin_segment(&mut self, cx: &mut Cx2d) {
        if self.stacks.len() <= self.current {
            // Painter's order over finished surfaces: no depth target.
            self.stacks.push(GaussStack::new_without_depth(cx));
        }
        self.levels.push(0);
        self.stacks[self.current].begin_scene_sized(cx, self.size);
        if self.current > 0 {
            self.stacks[self.current - 1].draw_scene(cx, &mut self.scene, self.size);
        }
    }
    /// Record every composited object's coverage, including opaque windows.
    pub fn content(&mut self, rect: Rect) {
        self.reuse.covered.push(rect);
    }
    /// A window capture samples the preceding backdrop and is consumed by the
    /// current scene. Include it between those passes in the dependency chain.
    pub fn content_pass(&mut self, pass: DrawPassId) {
        self.content_passes.push((self.current, pass));
    }

    fn snapshot(&mut self, cx: &Cx2d, source: usize, level: f64) -> GaussBlurSnapshot {
        let count = snapshot_levels(level);
        self.levels[source] = self.levels[source].max(count);
        self.stacks[source].snapshot(
            self.size,
            0.0,
            cx.current_dpi_factor(),
        )
    }

    pub fn backdrop(&mut self, cx: &mut Cx2d, rect: Rect, level: f64) -> GaussBlurSnapshot {
        self.backdrop_with_reach(cx, rect, level, 0.0)
    }

    /// A backdrop for a LENSED surface: `reach` is how far outside `rect`
    /// its shader samples (the peak displacement plus chroma), so the reuse
    /// footprint covers what the lens draws in from around the slab.
    pub fn backdrop_with_reach(&mut self, cx: &mut Cx2d, rect: Rect, level: f64, reach: f64) -> GaussBlurSnapshot {
        if self.reuse.needs_checkpoint(rect, level, reach) {
            self.stacks[self.current].end_scene(cx);
            self.reuse.checkpoint(self.current);
            self.current += 1;
            self.begin_segment(cx);
        }
        self.snapshot(cx, self.reuse.source.unwrap(), level)
    }

    /// Finish the desktop, optionally supplying the dock's backdrop. No extra
    /// scene copy is necessary for this last consumer. Returns stack/pass counts
    /// for lightweight diagnostics as well as the snapshot.
    pub fn finish(
        &mut self,
        cx: &mut Cx2d,
        output_rect: Rect,
        final_glass: Option<(Rect, f64)>,
    ) -> (Option<GaussBlurSnapshot>, usize, usize) {
        self.stacks[self.current].end_scene(cx);
        let backdrop = final_glass.map(|(rect, level)| {
            if self.reuse.needs_checkpoint(rect, level, 0.0) {
                self.reuse.checkpoint(self.current);
            }
            self.snapshot(cx, self.reuse.source.unwrap(), level)
        });
        let mut dependencies = Vec::new();
        let mut blur_stacks = 0;
        for index in 0..=self.current {
            dependencies.extend(self.content_passes.iter().filter(|(segment,_)| *segment==index).map(|(_,pass)| *pass));
            let count = self.levels[index];
            if count > 0 {
                blur_stacks += 1;
                self.stacks[index].draw_mip_chain_to(cx, &mut self.downsample, self.size, count);
                self.stacks[index].draw_high_blur_chain_to(
                    cx,
                    &mut self.upsample,
                    self.size,
                    count,
                );
            }
            dependencies.extend(self.stacks[index].dependencies(count));
        }
        // Each pass has one consumer link. Linearizing the actual work also
        // represents sources with multiple readers, without depending on pool IDs.
        for pair in dependencies.windows(2) {
            let consumer = pair[1];
            let owner = cx.passes[consumer].main_draw_list_id;
            cx.attach_child_pass(pair[0], consumer, owner);
        }
        self.stacks[self.current].draw_scene_region(cx, &mut self.scene, self.size, output_rect);
        // Live snapshots retain texture handles.
        let keep = self.retention.keep(self.stacks.len(), self.current + 1);
        self.stacks.truncate(keep);
        self.age_still();
        (backdrop, blur_stacks, dependencies.len())
    }

    /// A frame drawn without `begin`/`finish`: stacks no frame has needed for
    /// a while are freed.
    pub fn idle(&mut self) {
        let keep = self.retention.keep(self.stacks.len(), 0);
        self.stacks.truncate(keep);
        self.age_still();
    }

    /// The held pyramid goes, like a stack, once no frame has sampled it for
    /// the idle window.
    fn age_still(&mut self) {
        if self.still.as_mut().is_some_and(|still| {
            still.unused += 1;
            still.unused >= STACK_IDLE_FRAMES
        }) {
            self.still = None;
        }
    }

    /// The backdrop of glass with nothing but `source` under it — a
    /// texture-cached view such as a wallpaper, drawn at `bounds` — blurred to
    /// `level`. Recorded once: its scene reads the source's cache pass, so the
    /// platform paints the pyramid again exactly when that cache paints, and a
    /// frame that only moves surfaces elsewhere blurs nothing. Call it after
    /// `idle`, in each frame that samples it. `None` until the source has a
    /// cache.
    pub fn still_backdrop(&mut self, cx: &mut Cx2d, source: &mut View, bounds: Rect, level: f64) -> Option<GaussBlurSnapshot> {
        if !cx.supports_backdrop_blur() {
            return None;
        }
        let (source_pass, _) = source.texture_cache_ids()?;
        let size = cx.owning_window_or_root_pass_size();
        let dpi = cx.current_dpi_factor();
        let key = StillKey { source: source_pass, bounds, size, dpi, levels: snapshot_levels(level) };
        let still = self.still.get_or_insert_with(|| {
            let stack = GaussStack::new_without_depth(cx);
            stack.hold(cx);
            StillBackdrop { stack, recorded: None, unused: 0 }
        });
        // A frame that did not sample it left it unattached, and the platform
        // dropped the repaints its source asked for meanwhile.
        let missed = still.unused > 1;
        still.unused = 0;
        if missed || still.recorded != Some(key) {
            still.recorded = Some(key);
            still.stack.begin_scene_sized(cx, size);
            source.draw_cached_texture(cx, bounds);
            // Read as well as sampled: the source's repaint orders and
            // repaints this scene even when no list records it again.
            cx.read_pass_id(source_pass);
            still.stack.end_scene(cx);
            still.stack.draw_mip_chain_to(cx, &mut self.downsample, size, key.levels);
            still.stack.draw_high_blur_chain_to(cx, &mut self.upsample, size, key.levels);
            let dependencies = still.stack.dependencies(key.levels);
            for pair in dependencies.windows(2) {
                let owner = cx.passes[pair[1]].main_draw_list_id;
                cx.attach_child_pass(pair[0], pair[1], owner);
            }
        } else if let Some(output) = still.stack.dependencies(key.levels).last() {
            // This frame still samples the pyramid: keep it attached, so it
            // is not orphaned, without recording it again.
            cx.make_child_pass_id(*output);
        }
        Some(still.stack.snapshot(size, 0.0, dpi))
    }

    /// The GPU lost what the held pyramid painted: record it again.
    pub fn forget_still(&mut self) {
        if let Some(still) = &mut self.still {
            still.recorded = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{makepad_draw::cx_draw::CxDraw, view::ViewOptimize, widget::*};
    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            pos: dvec2(x, y),
            size: dvec2(w, h),
        }
    }
    const STILL_SIZE: Vec2d = dvec2(320.0, 200.0);
    /// One frame of a texture-cached source over the whole root that
    /// composites nothing; with `sample`, glass above it takes the source's
    /// held blur. The held scene's recording and the pyramid's output pass.
    fn still_frame(cx: &mut Cx, root: &DrawPass, list: &mut DrawList2d, source: &mut View, compositor: &mut BackdropCompositor, sample: bool) -> Option<(u64, DrawPassId)> {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(root, Some(1.0));
        list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(STILL_SIZE, Layout::flow_overlay());
        let _ = source.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(STILL_SIZE.x, STILL_SIZE.y));
        compositor.idle();
        if sample {
            let bounds = rect(0.0, 0.0, STILL_SIZE.x, STILL_SIZE.y);
            assert!(compositor.still_backdrop(&mut cx2d, source, bounds, 4.5).is_some(), "the source has its cache");
        }
        cx2d.end_pass_sized_turtle();
        list.end(&mut cx2d);
        cx2d.end_pass(root);
        drop(cx2d);
        drop(draw);
        let still = compositor.still.as_ref()?;
        let scene = cx.passes[still.stack.scene_pass_id()].main_draw_list_id?;
        let output = *still.stack.dependencies(snapshot_levels(4.5)).last()?;
        Some((cx.draw_lists[scene].redraw_id, output))
    }
    #[test]
    fn the_held_blur_records_once_and_again_after_a_frame_without_it() {
        let mut cx = crate::checkout_test_cx();
        let mut source = cx.with_vm(View::script_new_with_default);
        source.texture_caching = true;
        source.set_optimize(&mut cx, ViewOptimize::Texture);
        let root = DrawPass::new(&mut cx);
        root.set_size(&mut cx, STILL_SIZE);
        let mut list = DrawList2d::new(&mut cx);
        let mut compositor = BackdropCompositor::new(&mut cx);
        let mut frame = |cx: &mut Cx, compositor: &mut BackdropCompositor, sample: bool| {
            still_frame(cx, &root, &mut list, &mut source, compositor, sample)
        };
        let (recorded, output) = frame(&mut cx, &mut compositor, true).unwrap();
        assert!(!cx.pass_attachment_is_stale(output));
        // Sampled again: still attached, and nothing records again.
        assert_eq!(frame(&mut cx, &mut compositor, true), Some((recorded, output)));
        assert!(!cx.pass_attachment_is_stale(output));
        // A frame without glass over it leaves the pyramid unattached, so
        // the platform drops its source's repaints: the next sample records
        // it again.
        frame(&mut cx, &mut compositor, false);
        assert!(cx.pass_attachment_is_stale(output));
        let (again, _) = frame(&mut cx, &mut compositor, true).unwrap();
        assert_ne!(again, recorded);
        assert!(!cx.pass_attachment_is_stale(output));
        // A reset GPU lost its pixels.
        compositor.forget_still();
        let (reset, _) = frame(&mut cx, &mut compositor, true).unwrap();
        assert_ne!(reset, again);
        // Unsampled for the idle window, it is freed.
        for _ in 0..STACK_IDLE_FRAMES {
            frame(&mut cx, &mut compositor, false);
        }
        assert!(compositor.still.is_none());
    }
    #[test]
    fn disjoint_surfaces_reuse_their_backdrop_but_overlaps_checkpoint() {
        let mut reuse = BackdropReuse::default();
        assert!(reuse.needs_checkpoint(rect(0.0, 0.0, 200.0, 200.0), 3.0, 0.0));
        reuse.checkpoint(0);
        reuse.covered.push(rect(0.0, 0.0, 200.0, 200.0));
        assert!(!reuse.needs_checkpoint(rect(400.0, 0.0, 200.0, 200.0), 3.0, 0.0));
        assert!(reuse.needs_checkpoint(rect(150.0, 0.0, 200.0, 200.0), 3.0, 0.0));
        reuse.checkpoint(1);
        assert!(!reuse.needs_checkpoint(rect(150.0, 0.0, 200.0, 200.0), 3.0, 0.0));
    }
    #[test]
    fn blur_support_and_opaque_intervening_content_count() {
        let mut reuse = BackdropReuse::default();
        reuse.checkpoint(0);
        reuse.covered.push(rect(100.0, 100.0, 200.0, 200.0));
        assert!(reuse.needs_checkpoint(rect(320.0, 100.0, 100.0, 100.0), 3.0, 0.0));
        assert!(!reuse.needs_checkpoint(rect(380.0, 100.0, 100.0, 100.0), 3.0, 0.0));
        assert!(reuse.needs_checkpoint(rect(380.0, 100.0, 100.0, 100.0), 4.5, 0.0));
    }
    #[test]
    fn idle_stacks_outlive_a_crossing_and_go_after_the_idle_window() {
        let mut retention = StackRetention::default();
        // Two overlapping glass surfaces need three stacks; they part.
        assert_eq!(retention.keep(3, 3), 3);
        for _ in 1..STACK_IDLE_FRAMES {
            assert_eq!(retention.keep(3, 1), 3, "kept through the idle window");
        }
        // Crossing again inside the window reuses them and starts it over.
        assert_eq!(retention.keep(3, 3), 3);
        for _ in 1..STACK_IDLE_FRAMES {
            assert_eq!(retention.keep(3, 1), 3);
        }
        assert_eq!(retention.keep(3, 1), 1, "freed once the window ends");
        // A partial need keeps the deepest the window used.
        for frame in 1..STACK_IDLE_FRAMES {
            assert_eq!(retention.keep(4, if frame == 7 { 3 } else { 2 }), 4);
        }
        assert_eq!(retention.keep(4, 2), 3);
        // Frames that compose nothing free them all in time.
        for _ in 1..STACK_IDLE_FRAMES {
            assert_eq!(retention.keep(3, 0), 3);
        }
        assert_eq!(retention.keep(3, 0), 0);
    }
    #[test]
    fn a_glass_footprint_is_its_rect_grown_by_the_blur_support() {
        let r = rect(100.0, 200.0, 300.0, 40.0);
        // Level 4.5 reads 2^(5+2) = 128 pt around the surface.
        assert_eq!(glass_footprint(r, 4.5), rect(-28.0, 72.0, 556.0, 296.0));
        assert_eq!(snapshot_levels(4.5), 5);
        assert_eq!(snapshot_levels(4.0), 5);
        assert_eq!(snapshot_levels(9.0), GAUSS_VIEW_LEVELS);
    }
    #[test]
    fn a_lens_reaches_past_its_rect_by_its_displacement() {
        let mut reuse = BackdropReuse::default();
        reuse.checkpoint(0);
        reuse.covered.push(rect(100.0, 100.0, 200.0, 200.0));
        // Level 1 (mip0): 8 pt of blur support. Content 10 pt beyond that is
        // out of a frosted surface's footprint, but a 10 pt lens reads it.
        assert!(!reuse.needs_checkpoint(rect(318.0, 100.0, 100.0, 100.0), 1.0, 0.0));
        assert!(reuse.needs_checkpoint(rect(318.0, 100.0, 100.0, 100.0), 1.0, 10.25));
    }
}
