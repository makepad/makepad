#![forbid(unsafe_code)]
//! The scene one placement shows, as the compositor keeps it: the last commit of its site
//! that fit, and what is derived from it ([`SceneCuller`]).
//!
//! A [`SceneCommit`] passes three checks before anything changes: what it says of itself
//! ([`SceneCommit::validate`]), whether it fits what is installed ([`SceneHead::admits`]), and
//! whether its delta applies ([`Scene::apply`]). One that fails installs nothing; the scene
//! shown stays, and [`CommitRefusal::wants_full_scene`] says whether to ask the site for a
//! whole one.
//!
//! No step copies ink. A property-only commit shares every block of the scene before it and
//! keeps its [`SceneIndex`]; a patch shares the blocks it leaves alone. Scrolling and
//! animation do not touch the scene: they are the [`SceneOverrides`] its geometry is
//! evaluated at, so painting, hit-testing and wheel routing of one frame read one answer.
//!
//! Cost: a whole scene or a patch is validated and indexed once, O(its items). A
//! property-only commit updates changed slots, cloning the tree when shared. Binding
//! new tracks verifies their targets against a fresh index. A frame evaluates the
//! tree, O(property nodes), and the visible set, O(blocks). A hit reads the blocks that route
//! input, topmost first, as far as the caller reads.

use std::sync::Arc;

use makepad_web_paint::{PlacedSurface, SceneHit, SceneIndex, SceneOverrides, SceneSpatial};

use crate::wt::scene::EmbeddedSurfacePlacement;
use crate::wt::{
    PaintBlock, PaintBlockId, Point, Rect, Scene, SceneCommit, SceneDelta, SceneError, SceneHead, SceneLimits,
    SceneRejection, SurfaceId,
};

/// Why a commit was not installed.
#[derive(Clone, Debug, PartialEq)]
pub enum CommitRefusal {
    /// Unsound in itself, or its delta does not apply to the installed scene.
    Invalid(SceneError),
    /// Sound, but not for what is installed.
    Unfit(SceneRejection),
}

impl CommitRefusal {
    /// Whether only a whole scene gets the placement in step with its site again. A commit
    /// of another document, or a whole scene older than the installed one, lost nothing.
    pub fn wants_full_scene(&self) -> bool {
        !matches!(self, Self::Unfit(SceneRejection::Foreign | SceneRejection::Stale { .. }))
    }
}

/// What an installed commit replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installed {
    Scene,
    Blocks,
    Properties,
}

/// What the installed commit says its scene has taken in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitAcks {
    pub render_cycle: u64,
    pub ack_scroll_seq: u64,
    pub ack_wheel_seq: u64,
    pub scroll_epoch: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CullStats {
    pub scene_installs: u64,
    pub block_installs: u64,
    pub property_installs: u64,
    pub refused: u64,
    /// Refusals that asked for a whole scene.
    pub resyncs_wanted: u64,
    /// Times a scene's items were indexed: once per installed whole scene or patch.
    pub index_builds: u64,
    /// Item visits to update the spatial index for block patches.
    pub patch_items_indexed: u64,
    /// Whole scenes a site sent to take in a compositor scroll, unasked. A scroll is a
    /// property update, or a patch where it uncovers new ink.
    pub scroll_ack_scene_rebuilds: u64,
}

/// The installed scene of one placement.
pub struct SceneCuller {
    limits: SceneLimits,
    head: SceneHead,
    scene: Scene,
    index: SceneIndex,
    /// Per entry of the scene's `embedded_surfaces`: where its block is in `blocks`.
    surface_blocks: Vec<u32>,
    acks: CommitAcks,
    /// A refusal asked for a whole scene and none came yet.
    resync_wanted: bool,
    stats: CullStats,
}

impl SceneCuller {
    /// A placement that shows nothing yet. Its commits fit from `retarget` on.
    pub fn new(placement_id: u64, surface_id: SurfaceId, limits: SceneLimits) -> Self {
        let scene = Scene::default();
        Self {
            limits,
            head: SceneHead { placement_id, doc_incarnation: 0, nav_epoch: 0, surface_id, scene_rev: 0, resource_rev: 0 },
            index: SceneIndex::new(&scene),
            scene,
            surface_blocks: Vec::new(),
            acks: CommitAcks::default(),
            resync_wanted: false,
            stats: CullStats::default(),
        }
    }

    pub fn head(&self) -> SceneHead {
        self.head
    }

    /// Another document takes the placement, as the host navigated it: its commits fit from
    /// a first whole scene on. The scene shown stays until that one, so a navigation shows
    /// no gap. Which document a placement holds is the host's to say, never a commit's.
    pub fn retarget(&mut self, doc_incarnation: u64, nav_epoch: u64) {
        if (self.head.doc_incarnation, self.head.nav_epoch) == (doc_incarnation, nav_epoch) { return; }
        self.head = SceneHead { doc_incarnation, nav_epoch, scene_rev: 0, resource_rev: 0, ..self.head };
        self.acks = CommitAcks::default();
        self.resync_wanted = false;
    }

    /// The host applied the placement's resources up to `resource_rev`. A commit fits only
    /// the revision it was painted from.
    pub fn resources_applied(&mut self, resource_rev: u64) {
        self.head.resource_rev = resource_rev;
    }

    /// Installs `commit` whole, or refuses it and leaves everything as it was.
    pub fn commit(&mut self, commit: &SceneCommit) -> Result<Installed, CommitRefusal> {
        match self.install(commit) {
            Ok(installed) => Ok(installed),
            Err(refusal) => {
                self.stats.refused += 1;
                if refusal.wants_full_scene() {
                    self.stats.resyncs_wanted += 1;
                    self.resync_wanted = true;
                }
                Err(refusal)
            }
        }
    }

    fn install(&mut self, commit: &SceneCommit) -> Result<Installed, CommitRefusal> {
        commit.validate(&self.limits).map_err(CommitRefusal::Invalid)?;
        self.head.admits(commit).map_err(CommitRefusal::Unfit)?;
        let kind = match commit.delta {
            SceneDelta::Full(_) => Installed::Scene,
            SceneDelta::PatchBlocks { .. } => Installed::Blocks,
            SceneDelta::PropertiesOnly { .. } => Installed::Properties,
        };
        // A property-only commit keeps the tree's shape and every block: the index stands.
        if kind == Installed::Properties {
            self.scene.update_properties(self.head.placement_id, &commit.delta, &self.limits, Some(self.index.properties()))
                .map_err(CommitRefusal::Invalid)?;
            self.stats.property_installs += 1;
        } else {
            let next = self.scene.apply(self.head.placement_id, &commit.delta, &self.limits).map_err(CommitRefusal::Invalid)?;
            self.index = if kind == Installed::Blocks {
                self.stats.block_installs += 1;
                let (index, items) = self.index.patched(&self.scene, &next);
                self.stats.patch_items_indexed += items as u64;
                index
            } else {
                self.stats.scene_installs += 1;
                let unasked = self.head.scene_rev != 0 && !self.resync_wanted;
                if unasked && commit.ack_scroll_seq > self.acks.ack_scroll_seq { self.stats.scroll_ack_scene_rebuilds += 1; }
                self.resync_wanted = false;
                SceneIndex::new(&next)
            };
            self.stats.index_builds += 1;
            self.surface_blocks = surface_blocks(&next);
            self.scene = next;
        }
        self.head.scene_rev = commit.new_scene_rev;
        self.acks = CommitAcks {
            render_cycle: commit.render_cycle, ack_scroll_seq: commit.ack_scroll_seq, ack_wheel_seq: commit.ack_wheel_seq,
            scroll_epoch: commit.scroll_epoch,
        };
        Ok(kind)
    }

    /// Shows nothing again: the placement's document is gone with no next one.
    pub fn clear(&mut self) {
        self.scene = Scene::default();
        self.index = SceneIndex::new(&self.scene);
        self.surface_blocks.clear();
        self.head.scene_rev = 0;
        self.acks = CommitAcks::default();
        self.resync_wanted = false;
    }

    pub fn scene(&self) -> &Scene {
        &self.scene
    }

    /// How wheel input can be combined in this document.
    pub fn wheel_coalescing(&self) -> crate::wt::input::WheelCoalescing {
        self.index.wheel_coalescing()
    }

    pub fn acks(&self) -> CommitAcks {
        self.acks
    }

    pub fn stats(&self) -> CullStats {
        self.stats
    }

    /// The scene's geometry at `live`: what a point hits (`hits`, `hit_excluding`), where a
    /// wheel goes (`wheel_route`), where a child surface lands (`placed_surface`).
    pub fn spatial(&self, live: &SceneOverrides) -> SceneSpatial<'_> {
        SceneSpatial::new(&self.scene, &self.index, live)
    }

    /// The scene as a painter of `view` (a rectangle of the placement) needs it at `live`.
    pub fn cull(&self, live: &SceneOverrides, view: Rect) -> CulledScene<'_> {
        let spatial = self.spatial(live);
        let shows = spatial.visible_block_indices(view);
        CulledScene { spatial, shows, surface_blocks: &self.surface_blocks }
    }
}

/// The emitter visits surfaces in paint order. Multiple surfaces can
/// share a block. A peer can also supply a differently ordered table.
fn surface_blocks(scene: &Scene) -> Vec<u32> {
    let mut slots = Vec::with_capacity(scene.embedded_surfaces.len());
    let mut cursor = 0;
    for (i, placement) in scene.embedded_surfaces.iter().enumerate() {
        if let Some(distance) = scene.blocks[cursor..].iter().position(|b| b.block_id == placement.block) {
            cursor += distance;
            slots.push(cursor as u32);
        } else {
            let by_id: std::collections::HashMap<PaintBlockId, u32> = scene.blocks.iter().enumerate()
                .map(|(i, b)| (b.block_id, i as u32)).collect();
            slots.extend(scene.embedded_surfaces[i..].iter().map(|p| by_id.get(&p.block).copied().unwrap_or(u32::MAX)));
            break;
        }
    }
    slots
}

/// One frame's reading of a scene: its geometry at the frame's live values and the blocks
/// whose ink can reach the frame's view.
pub struct CulledScene<'a> {
    spatial: SceneSpatial<'a>,
    shows: Vec<usize>,
    surface_blocks: &'a [u32],
}

impl<'a> CulledScene<'a> {
    pub fn spatial(&self) -> &SceneSpatial<'a> {
        &self.spatial
    }

    /// Whether the block at `at` of the scene is painted this frame.
    pub fn shows(&self, at: usize) -> bool {
        self.shows.binary_search(&at).is_ok()
    }

    /// The blocks to paint, in paint order, each with its place in the scene.
    pub fn blocks(&self) -> impl Iterator<Item = (usize, &'a Arc<PaintBlock>)> + '_ {
        let blocks: &'a [Arc<PaintBlock>] = &self.spatial.scene().blocks;
        self.shows.iter().map(move |&at| (at, &blocks[at]))
    }

    /// The child surfaces whose blocks are painted this frame, each where it is now.
    pub fn surfaces(&self) -> impl Iterator<Item = (&'a EmbeddedSurfacePlacement, PlacedSurface)> + '_ {
        let placed: &'a [EmbeddedSurfacePlacement] = &self.spatial.scene().embedded_surfaces;
        placed.iter().zip(self.surface_blocks)
            .filter(|(_, block)| self.shows(**block as usize))
            .map(|(placed, _)| (placed, self.spatial.placed_surface(placed)))
    }

    /// Everything under `point` that routes input, topmost first.
    pub fn hits(&self, point: Point) -> impl Iterator<Item = SceneHit> + '_ {
        self.spatial.hits(point)
    }

    /// The topmost thing under `point` that `exclude` does not skip.
    pub fn hit_excluding(&self, point: Point, exclude: impl FnMut(&SceneHit) -> bool) -> Option<SceneHit> {
        self.spatial.hit_excluding(point, exclude)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect_cache::EffectKey;
    use crate::wt::{
        BlockSpliceOp, BorderRadii, ClipValue, Color, DisplayItem, EffectNode, EffectValue, ExternalSurfaceId, FilterOp,
        LayoutBoxId, PropertyNodeKey, PropertyRef, PropertyTree, ResourceGenRef, SceneResource, ScrollKey, ScrollNode,
        ScrollNodeId, ScrollRangeAndOffset, Size, TransformNode, TransformNodeId, TransformOp, TransformValue,
    };
    use std::collections::HashMap;

    const PLACEMENT: u64 = 7;
    const SURFACE: SurfaceId = SurfaceId(3);
    const ROW: f32 = 100.0;
    const ROOT: ScrollKey = ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };

    fn fill(rect: Rect) -> DisplayItem {
        DisplayItem::FillRect { rect, color: Color::rgb(10, 20, 30), radii: BorderRadii::ZERO }
    }

    fn block(id: u64, transform: Option<u32>, bounds: Rect, items: Vec<DisplayItem>) -> Arc<PaintBlock> {
        Arc::new(PaintBlock {
            block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: 0, gen: 0 },
            property: PropertyRef { transform: transform.map(PropertyNodeKey), ..Default::default() },
            local_bounds: bounds, items, text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        })
    }

    fn row(id: u64) -> Arc<PaintBlock> {
        let bounds = Rect::new(0.0, id as f32 * ROW, 300.0, ROW);
        block(id, Some(1), bounds, vec![fill(bounds)])
    }

    /// The document scrolls under transform 1; transform 2 is a matrix inside it.
    fn tree(rows: u64, offset: f32) -> PropertyTree {
        let node = |key: u32, parent: Option<u32>, op| TransformNode {
            key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op, flattens: true, backface_hidden: false,
        };
        PropertyTree {
            transforms: vec![
                node(1, None, TransformOp::Scroll(ScrollNodeId(0))),
                node(2, Some(0), TransformOp::Matrix(TransformValue::IDENTITY)),
            ],
            clips: Vec::new(),
            effects: vec![EffectNode {
                key: PropertyNodeKey(1), parent: None, transform: None, clip: None, value: EffectValue::default(),
            }],
            scrolls: vec![ScrollNode {
                key: ROOT, parent: None, transform: None, container: Rect::new(0.0, 0.0, 300.0, 200.0),
                state: ScrollRangeAndOffset {
                    min: Point::ZERO, max: Point::new(0.0, rows as f32 * ROW - 200.0), offset: Point::new(0.0, offset),
                },
                wheel: [makepad_web_types::WheelAxis::Scroll; 2],
            }],
        }
    }

    fn page(rows: u64) -> Arc<Scene> {
        Arc::new(Scene {
            viewport: Size::new(300.0, 200.0), blocks: (0..rows).map(row).collect::<Vec<_>>().into(),
            property_tree: Arc::new(tree(rows, 0.0)), ..Default::default()
        })
    }

    fn commit(base: u64, new: u64, delta: SceneDelta) -> SceneCommit {
        SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: 1, nav_epoch: 1, surface_id: SURFACE, base_scene_rev: base,
            new_scene_rev: new, resource_rev: 0, render_cycle: new, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0, delta,
        }
    }

    fn scroll_to(y: f32, rows: u64) -> SceneDelta {
        let state = ScrollRangeAndOffset { min: Point::ZERO, max: Point::new(0.0, rows as f32 * ROW - 200.0), offset: Point::new(0.0, y) };
        SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), clip_updates: Vec::new(), effect_updates: Vec::new(),
            scroll_updates: vec![(ROOT, state)], anim_tracks: None,
        }
    }

    fn culler() -> SceneCuller {
        let mut culler = SceneCuller::new(PLACEMENT, SURFACE, SceneLimits::DEFAULT);
        culler.retarget(1, 1);
        culler
    }

    fn view() -> Rect {
        Rect::new(0.0, 0.0, 300.0, 200.0)
    }

    fn shown(culled: &CulledScene<'_>) -> Vec<u64> {
        culled.blocks().map(|(_, block)| block.block_id.0).collect()
    }

    /// The key a kept target of an effect over the block at `index` is asked for under.
    fn kept_under(culler: &SceneCuller, index: usize) -> EffectKey {
        let none = |_: ExternalSurfaceId| None;
        EffectKey::of(PLACEMENT, &culler.scene().blocks[index], &EffectValue::default(), 0, (300, 100), 1.0, none)
            .expect("a block of still ink")
    }

    #[test]
    fn site_wheel_regions_preserve_projected_turns_after_a_patch() {
        use crate::wt::{WheelHandling, WheelRegion};
        use crate::wt::input::WheelCoalescing;
        let mut culler = culler();
        let mut scene = page(4);
        let region = |handling| WheelRegion { rect: view(), property: PropertyRef::default(), handling };
        Arc::make_mut(&mut scene).wheel_regions = Arc::from([region(WheelHandling::Observed)]);
        culler.commit(&commit(0, 1, SceneDelta::Full(scene.clone()))).unwrap();
        assert_eq!(culler.wheel_coalescing(), WheelCoalescing::Axes);
        let patch = SceneDelta::PatchBlocks {
            property_tree: scene.property_tree.clone(), ops: Vec::new(),
            wheel_regions: Arc::from([region(WheelHandling::Cancelable)]),
            embedded_surfaces: Arc::from([]), anim_tracks: Arc::from([]), paint_coverage: Arc::from([]),
        };
        culler.commit(&commit(1, 2, patch)).unwrap();
        assert_eq!(culler.wheel_coalescing(), WheelCoalescing::Parallel, "listeners still allow parallel wheels");
        Arc::make_mut(&mut scene).wheel_regions = Arc::from([region(WheelHandling::SiteScroll)]);
        culler.commit(&commit(0, 3, SceneDelta::Full(scene))).unwrap();
        assert_eq!(culler.wheel_coalescing(), WheelCoalescing::Separate, "inline scrollers can change axes without a scroll node");
    }

    #[test]
    fn scene_cull_property_commits_and_scrolls_share_every_block_and_keep_the_index() {
        let mut culler = culler();
        assert_eq!(culler.commit(&commit(0, 1, SceneDelta::Full(page(1000)))), Ok(Installed::Scene));
        let blocks = culler.scene().blocks.clone();
        let kept = kept_under(&culler, 500);
        assert_eq!(shown(&culler.cull(&SceneOverrides::default(), view())), [0, 1]);

        // The compositor scrolls: an override, with the scene untouched.
        let live = SceneOverrides { scrolls: HashMap::from([(ROOT, Point::new(0.0, 50_000.0))]), ..Default::default() };
        for _ in 0..3 {
            assert_eq!(shown(&culler.cull(&live, view())), [500, 501]);
        }
        // The site takes the scroll in and animates a matrix: two property commits.
        let published = culler.scene().property_tree.clone();
        let moved = SceneCommit { ack_scroll_seq: 4, ..commit(1, 2, scroll_to(50_000.0, 1000)) };
        assert_eq!(culler.commit(&moved), Ok(Installed::Properties));
        assert_eq!(published.scrolls[0].state.offset, Point::ZERO, "the previous snapshot is immutable");
        assert!(!Arc::ptr_eq(&published, &culler.scene().property_tree));
        let private = Arc::as_ptr(&culler.scene().property_tree);
        let mut matrix = TransformValue::IDENTITY;
        matrix.matrix[12] = 40.0;
        let animated = SceneDelta::PropertiesOnly {
            transform_updates: vec![(PropertyNodeKey(2), matrix)], clip_updates: Vec::new(), effect_updates: Vec::new(),
            scroll_updates: Vec::new(), anim_tracks: None,
        };
        assert_eq!(culler.commit(&commit(2, 3, animated)), Ok(Installed::Properties));
        assert_eq!(private, Arc::as_ptr(&culler.scene().property_tree), "subsequent commits can edit private values");

        assert!(Arc::ptr_eq(&blocks, &culler.scene().blocks), "a property commit shares the block list itself");
        assert_eq!(kept_under(&culler, 500), kept, "ink scrolled and moved is the ink a kept target shows");
        assert_eq!(shown(&culler.cull(&SceneOverrides::default(), view())), [500, 501], "the committed offset shows");
        assert_eq!(culler.acks(), CommitAcks { render_cycle: 3, ..Default::default() });
        let stats = culler.stats();
        assert_eq!((stats.scene_installs, stats.property_installs, stats.index_builds), (1, 2, 1));
        assert_eq!(stats.scroll_ack_scene_rebuilds, 0);
    }

    #[test]
    fn scene_cull_patches_share_untouched_blocks_and_move_kept_ones() {
        let mut culler = culler();
        culler.commit(&commit(0, 1, SceneDelta::Full(page(6)))).expect("the scene installs");
        let before: Vec<Arc<PaintBlock>> = culler.scene().blocks.to_vec();
        let kept: Vec<EffectKey> = (0..6).map(|at| kept_under(&culler, at)).collect();
        let repainted = block(40, Some(1), Rect::new(0.0, 4.0 * ROW, 300.0, ROW), vec![fill(Rect::new(0.0, 4.0 * ROW, 300.0, ROW))]);
        // Rows 1 and 2 swap places and row 4 is repainted under a new id.
        let patch = SceneDelta::PatchBlocks {
            property_tree: culler.scene().property_tree.clone(),
            ops: vec![
                BlockSpliceOp::ReplaceRange { start: 1, end: 3, blocks: Vec::new() },
                BlockSpliceOp::KeepBlock(PaintBlockId(2)),
                BlockSpliceOp::KeepBlock(PaintBlockId(1)),
                BlockSpliceOp::ReplaceRange { start: 4, end: 5, blocks: vec![repainted.clone()] },
            ],
            wheel_regions: Arc::from([]), embedded_surfaces: Arc::from([]), anim_tracks: Arc::from([]),
            paint_coverage: Arc::from([]),
        };
        assert_eq!(culler.commit(&commit(1, 2, patch)), Ok(Installed::Blocks));
        let after = &culler.scene().blocks;
        assert_eq!(after.iter().map(|b| b.block_id.0).collect::<Vec<_>>(), [0, 2, 1, 3, 40, 5]);
        for (now, was) in [(0, 0), (1, 2), (2, 1), (3, 3), (5, 5)] {
            assert!(Arc::ptr_eq(&after[now], &before[was]), "block {was} is the one sent before");
        }
        assert!(Arc::ptr_eq(&after[4], &repainted));
        // A kept target follows its ink to the new place, and replaced ink asks for a new one.
        assert_eq!((kept_under(&culler, 1), kept_under(&culler, 2)), (kept[2], kept[1]));
        assert_ne!(kept_under(&culler, 4), kept[4]);
        assert_eq!(culler.stats().index_builds, 2);
        assert_eq!(culler.stats().patch_items_indexed, 3, "the two moved rows and the replacement");
    }

    #[test]
    fn scene_cull_refuses_whole_and_asks_for_a_scene_only_when_one_was_lost() {
        let mut culler = culler();
        // A delta with nothing under it: the scene before it never arrived.
        let lost = culler.commit(&commit(1, 2, scroll_to(100.0, 10))).unwrap_err();
        assert_eq!(lost, CommitRefusal::Unfit(SceneRejection::MissingBase { installed: 0, base: 1 }));
        assert!(lost.wants_full_scene());

        culler.commit(&commit(0, 5, SceneDelta::Full(page(10)))).expect("the resync installs");
        let installed = culler.scene().clone();
        let refused = |culler: &mut SceneCuller, commit: SceneCommit| {
            let refusal = culler.commit(&commit).unwrap_err();
            assert!(*culler.scene() == installed, "a refused commit changes nothing");
            assert_eq!(culler.head().scene_rev, 5);
            refusal
        };
        // Out of the legal range, a node that is not there, a cycle in a patch's tree.
        let mut off = scroll_to(0.0, 10);
        if let SceneDelta::PropertiesOnly { scroll_updates, .. } = &mut off { scroll_updates[0].1.offset.y = -1.0; }
        assert_eq!(refused(&mut culler, commit(5, 6, off)), CommitRefusal::Invalid(SceneError::Value("scroll range")));
        let dangling = SceneDelta::PropertiesOnly {
            transform_updates: Vec::new(), effect_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None,
            clip_updates: vec![(PropertyNodeKey(9), ClipValue { rect: view(), radii: BorderRadii::ZERO })],
        };
        assert_eq!(refused(&mut culler, commit(5, 6, dangling)), CommitRefusal::Invalid(SceneError::Dangling("clip update")));
        let mut cyclic = tree(10, 0.0);
        cyclic.transforms[0].parent = Some(TransformNodeId(1));
        let patch = SceneDelta::PatchBlocks {
            property_tree: Arc::new(cyclic), ops: Vec::new(), wheel_regions: Arc::from([]), embedded_surfaces: Arc::from([]),
            anim_tracks: Arc::from([]), paint_coverage: Arc::from([]),
        };
        let cycle = refused(&mut culler, commit(5, 6, patch));
        assert_eq!(cycle, CommitRefusal::Invalid(SceneError::PropertyCycle { table: "transform", node: 0 }));
        assert!(cycle.wants_full_scene());
        // Resources the host has not applied.
        let ahead = refused(&mut culler, SceneCommit { resource_rev: 2, ..commit(5, 6, scroll_to(100.0, 10)) });
        assert_eq!(ahead, CommitRefusal::Unfit(SceneRejection::Resources { applied: 0, required: 2 }));
        // Another document's commit and an old whole scene lost nothing.
        let foreign = refused(&mut culler, SceneCommit { doc_incarnation: 2, ..commit(5, 6, scroll_to(100.0, 10)) });
        assert_eq!(foreign, CommitRefusal::Unfit(SceneRejection::Foreign));
        let stale = refused(&mut culler, commit(0, 5, SceneDelta::Full(page(3))));
        assert_eq!(stale, CommitRefusal::Unfit(SceneRejection::Stale { installed: 5, new: 5 }));
        assert!(!foreign.wants_full_scene() && !stale.wants_full_scene());

        let stats = culler.stats();
        assert_eq!((stats.refused, stats.resyncs_wanted, stats.index_builds), (7, 5, 1));
        // The whole scene the refusals asked for takes a scroll in without counting as a rebuild.
        let resync = SceneCommit { ack_scroll_seq: 3, ..commit(0, 7, SceneDelta::Full(page(10))) };
        assert_eq!(culler.commit(&resync), Ok(Installed::Scene));
        assert_eq!(culler.stats().scroll_ack_scene_rebuilds, 0);
        // One nobody asked for does.
        let rebuilt = SceneCommit { ack_scroll_seq: 4, ..commit(0, 8, SceneDelta::Full(page(10))) };
        assert_eq!(culler.commit(&rebuilt), Ok(Installed::Scene));
        assert_eq!(culler.stats().scroll_ack_scene_rebuilds, 1);
    }

    #[test]
    fn scene_cull_keeps_the_old_document_shown_until_the_next_ones_first_scene() {
        let mut culler = culler();
        culler.resources_applied(4);
        culler.commit(&SceneCommit { resource_rev: 4, ..commit(0, 9, SceneDelta::Full(page(4))) }).expect("installs");
        culler.retarget(2, 2);
        assert_eq!(culler.scene().blocks.len(), 4, "the old scene stays on screen");
        // The old document's late commit, then the new one's first, whose revisions start over.
        let late = culler.commit(&SceneCommit { resource_rev: 4, ..commit(9, 10, scroll_to(100.0, 4)) }).unwrap_err();
        assert_eq!(late, CommitRefusal::Unfit(SceneRejection::Foreign));
        let first = SceneCommit { doc_incarnation: 2, nav_epoch: 2, ..commit(0, 1, SceneDelta::Full(page(2))) };
        assert_eq!(culler.commit(&first), Ok(Installed::Scene));
        assert_eq!((culler.scene().blocks.len(), culler.head().scene_rev), (2, 1));
        assert_eq!(culler.stats().scroll_ack_scene_rebuilds, 0);
        culler.clear();
        assert!(shown(&culler.cull(&SceneOverrides::default(), view())).is_empty());
    }

    #[test]
    fn scene_surfaces_can_share_blocks_and_arrive_out_of_paint_order() {
        let placed = |id, block| EmbeddedSurfacePlacement {
            surface_id: SurfaceId(id), frame_id: id, content_rect: view(), clip_radii: BorderRadii::ZERO,
            property: PropertyRef::default(), block: PaintBlockId(block), hit_test_exempt: false,
        };
        let mut scene = Scene {
            blocks: Arc::from([row(41), row(8), row(2), row(10)]),
            embedded_surfaces: Arc::from([placed(1, 8), placed(2, 8), placed(3, 10)]),
            ..Default::default()
        };
        assert_eq!(surface_blocks(&scene), [1, 1, 3]);
        scene.embedded_surfaces = Arc::from([placed(3, 10), placed(1, 8), placed(4, 2), placed(2, 8)]);
        assert_eq!(surface_blocks(&scene), [3, 1, 2, 1]);
    }

    #[test]
    fn scene_cull_follows_filters_backdrops_hits_and_child_surfaces() {
        let glass = Rect::new(0.0, 0.0, 300.0, 50.0);
        let frame = Rect::new(20.0, 520.0, 200.0, 100.0);
        let region = |surface: u64, rect: Rect| DisplayItem::SurfaceHitRegion { surface_id: SurfaceId(surface), rect, radii: BorderRadii::ZERO };
        let blocks = vec![
            row(0),
            // Under the glass by its blur's reach, outside the view itself.
            block(1, None, Rect::new(0.0, -30.0, 300.0, 20.0), vec![fill(Rect::new(0.0, -30.0, 300.0, 20.0))]),
            block(2, None, glass, vec![DisplayItem::BackdropFilter(Box::new(crate::wt::BackdropFilterData {
                rect: glass, radii: BorderRadii::ZERO, ops: vec![FilterOp::Blur(10.0)],
            }))]),
            Arc::new(PaintBlock {
                resource_gens: vec![ResourceGenRef { resource: SceneResource::Surface(ExternalSurfaceId::Embedded(SurfaceId(9))), gen: 1 }],
                ..PaintBlock::clone(&block(3, Some(1), frame, vec![
                    region(4, frame),
                    DisplayItem::EmbedSurface { surface_id: SurfaceId(9), rect: frame, clip_radii: BorderRadii::ZERO },
                ]))
            }),
        ];
        let placed = EmbeddedSurfacePlacement {
            surface_id: SurfaceId(9), frame_id: 1, content_rect: frame, clip_radii: BorderRadii::ZERO,
            property: PropertyRef { transform: Some(PropertyNodeKey(1)), ..Default::default() }, block: PaintBlockId(3),
            hit_test_exempt: false,
        };
        let scene = Arc::new(Scene {
            viewport: Size::new(300.0, 200.0), blocks: blocks.into(), property_tree: Arc::new(tree(10, 0.0)),
            embedded_surfaces: Arc::from([placed]), ..Default::default()
        });
        let mut culler = culler();
        culler.resources_applied(1);
        culler.commit(&SceneCommit { resource_rev: 1, ..commit(0, 1, SceneDelta::Full(scene)) }).expect("the scene installs");

        let top = culler.cull(&SceneOverrides::default(), view());
        assert_eq!(shown(&top), [0, 1, 2], "the backdrop's reach keeps what it reads; the frame is below the view");
        assert_eq!(top.surfaces().count(), 0);
        assert_eq!(top.hits(Point::new(50.0, 150.0)).count(), 0);

        let live = SceneOverrides { scrolls: HashMap::from([(ROOT, Point::new(0.0, 500.0))]), ..Default::default() };
        let scrolled = culler.cull(&live, view());
        assert_eq!(shown(&scrolled), [1, 2, 3]);
        let surfaces: Vec<_> = scrolled.surfaces().collect();
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].1.visible_clip_rect, Rect::new(20.0, 20.0, 200.0, 100.0), "the child follows the scroll");
        assert_eq!((surfaces[0].1.transform_to_parent[12], surfaces[0].1.transform_to_parent[13]), (20.0, 20.0));
        // Topmost first, and what is under a thing already seen.
        let at = Point::new(50.0, 60.0);
        assert_eq!(scrolled.hits(at).map(|hit| hit.surface.0).collect::<Vec<_>>(), [9, 4]);
        let under = scrolled.hit_excluding(at, |hit| hit.surface == SurfaceId(9)).expect("what is under the frame");
        assert_eq!((under.surface, under.local), (SurfaceId(4), Point::new(50.0, 560.0)));
        assert_eq!(culler.stats().index_builds, 1);
        let old = culler.scene();
        let delta = SceneDelta::PatchBlocks {
            property_tree: old.property_tree.clone(), wheel_regions: old.wheel_regions.clone(),
            embedded_surfaces: old.embedded_surfaces.clone(), anim_tracks: old.anim_tracks.clone(),
            paint_coverage: old.paint_coverage.clone(),
            ops: vec![BlockSpliceOp::ReplaceRange { start: 0, end: 1, blocks: vec![row(0)] }],
        };
        culler.commit(&SceneCommit { resource_rev: 1, ..commit(1, 2, delta) }).unwrap();
        assert_eq!(culler.stats().patch_items_indexed, 1, "the unchanged glass and hit blocks were retained");
        let scrolled = culler.cull(&live, view());
        assert_eq!(shown(&scrolled), [1, 2, 3]);
        assert_eq!(scrolled.hits(at).map(|hit| hit.surface.0).collect::<Vec<_>>(), [9, 4]);
    }
}
