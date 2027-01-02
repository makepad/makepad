#![forbid(unsafe_code)]
//! Where the compositor has a placement's scroll containers, and where a wheel moves them
//! ([`ScrollState`]).
//!
//! There is one offset per [`ScrollKey`] of the installed scene. A move stops at the ends of
//! the container's own range (whose minimum is negative where overflow grows to the left or
//! up) and nowhere else. What the scene has ink for never bounds an offset: a scrollport
//! past it shows a gap until the site's next commit ([`ScrollState::uncovered`]).
//!
//! Every move is numbered and reaches the site in a [`SyncScrolls`] stamped with the
//! `scroll_epoch` of the scene it was made on. A commit says which move its scene took in
//! (`ack_scroll_seq`): a container moved after that keeps the compositor's offset, every
//! other takes the scene's. A commit of a later epoch means the document scrolled itself
//! (`scrollTo`, anchoring, a fragment). Then every container takes the scene's offset, and
//! the moves the site had not taken in are gone here as their message is at the site.
//!
//! A wheel is placed along [`SceneSpatial::wheel_route`], innermost container first
//! ([`ScrollState::plan_wheel`]). Each container takes what fits its range, in its own
//! space; what is left over goes on to the next where the axis chains, carried back through
//! the container's transform, and what no container takes is handed back whole. Nothing is
//! rounded. The site places the wheel instead when a listener may cancel it, when the scene
//! does not settle what is under the point, when a displacement the site holds follows a
//! container that would move, and while an earlier wheel is still the site's.
//!
//! Cost: a move is O(1). A wheel is one route of the scene, even when it
//! crosses a transformed scrollport's edge. Property commits with stable
//! ranges visit updated and outstanding offsets. Others visit all ports.

use std::borrow::Borrow;
use std::collections::HashMap;

use makepad_web_paint::{SceneSpatial, WheelDelta, WheelStep};

use crate::scene_cull::CommitAcks;
use crate::wt::input::advance_scroll_axis;
use crate::wt::{Point, Rect, Scene, ScrollKey, ScrollRangeAndOffset, ScrollSync, SyncScrolls, WheelHandling};

#[derive(Clone, Copy, Debug)]
struct Container {
    /// The scrollport, and the legal offsets with the scene's own.
    port: Rect,
    range: ScrollRangeAndOffset,
    /// Where the compositor has it.
    at: Point,
    /// The number of the compositor's last move of it; zero while the scene's offset stands.
    moved_seq: u64,
    unsent: bool,
    install: u64,
}

/// Why the site places a wheel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelToSite {
    /// A listener under the point may cancel it.
    Listener,
    /// The scene does not settle what is topmost under the point.
    Target,
    /// A displacement held since the commit follows a container the wheel would move.
    HeldDisplacement,
    /// An earlier wheel left to the site is in no commit yet: this one must not overtake it.
    EarlierWheel,
}

/// What the site is told of a wheel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiteWheel {
    /// Nothing: nobody listens and the compositor placed it.
    Unheard,
    /// A listener observes it. The compositor placed it: the site scrolls nothing for it.
    Observes,
    /// The site places it as its wheel `wheel_seq`, and a commit takes it in with
    /// `ack_wheel_seq`. Nothing moved here.
    Decides { wheel_seq: u64, why: WheelToSite },
}

/// Where a wheel goes.
#[derive(Clone, Debug, PartialEq)]
pub struct WheelPlan {
    /// The offsets it leaves containers at, innermost first.
    pub moves: Vec<(ScrollKey, Point)>,
    pub site: SiteWheel,
    /// What no container took, in the placement's space: the embedding placement's to place.
    pub unused: Point,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollStats {
    /// Offsets the compositor changed.
    pub moves: u64,
    /// Moves cut short at an end of their container's range.
    pub range_clamps: u64,
    /// Moves dropped when the document scrolled itself before the site took them in.
    pub superseded: u64,
    pub site_wheels: u64,
    pub syncs: u64,
}

fn inside(range: &ScrollRangeAndOffset, at: Point) -> Point {
    Point::new(at.x.clamp(range.min.x, range.max.x), at.y.clamp(range.min.y, range.max.y))
}

fn finite(p: Point) -> bool {
    p.x.is_finite() && p.y.is_finite()
}

/// The scroll offsets of one placement's document.
#[derive(Debug, Default)]
pub struct ScrollState {
    placement_id: u64,
    doc_incarnation: u64,
    nav_epoch: u64,
    scroll_epoch: u64,
    /// The count of the compositor's own moves.
    scroll_seq: u64,
    containers: HashMap<ScrollKey, Container>,
    /// The containers moved since the last message, in the order they first moved.
    unsent: Vec<ScrollKey>,
    /// The count of wheels left to the site, and the last one a commit took in.
    wheel_seq: u64,
    acked_wheel_seq: u64,
    installs: u64,
    stats: ScrollStats,
}

impl ScrollState {
    pub fn new(placement_id: u64) -> Self {
        Self { placement_id, ..Self::default() }
    }

    /// Another document takes the placement: nothing of the old one's scrolling applies. The
    /// numbering goes on: the site counts moves and wheels per placement, not per document.
    pub fn retarget(&mut self, doc_incarnation: u64, nav_epoch: u64) {
        if (self.doc_incarnation, self.nav_epoch) == (doc_incarnation, nav_epoch) { return; }
        let (scroll_seq, wheel_seq, acked_wheel_seq) = (self.scroll_seq, self.wheel_seq, self.acked_wheel_seq);
        *self = Self {
            placement_id: self.placement_id, doc_incarnation, nav_epoch, stats: self.stats, scroll_seq, wheel_seq, acked_wheel_seq,
            ..Self::default()
        };
    }

    /// Another path numbered the placement's moves up to `scroll_seq` and its site wheels up to
    /// `wheel_seq` (the site keeps one count of each): later ones number on from there, and a
    /// compositor move waits for a commit that took in those wheels.
    pub fn number_after(&mut self, scroll_seq: u64, wheel_seq: u64) {
        self.scroll_seq = self.scroll_seq.max(scroll_seq);
        self.wheel_seq = self.wheel_seq.max(wheel_seq);
    }

    /// A canceled wheel can be answered without changing any scene value.
    pub(crate) fn acknowledge_wheel(&mut self, wheel_seq: u64) {
        self.acked_wheel_seq = self.acked_wheel_seq.max(wheel_seq);
    }

    /// An exact reversal can be acknowledged without a scene delta. Settle
    /// the acknowledged overrides against the existing committed offsets.
    pub(crate) fn acknowledge_frame(&mut self, scroll_seq: u64, wheel_seq: u64, live: &mut HashMap<ScrollKey, Point>) -> bool {
        self.acknowledge_wheel(wheel_seq);
        let mut adjusted = false;
        live.retain(|key, at| {
            let Some(container) = self.containers.get_mut(key) else { return false };
            if container.moved_seq > scroll_seq || container.unsent { return true; }
            adjusted |= *at != container.range.offset;
            (container.at, container.moved_seq) = (container.range.offset, 0);
            false
        });
        adjusted
    }

    fn begin_commit(&mut self, acks: CommitAcks) -> bool {
        let programmatic = acks.scroll_epoch > self.scroll_epoch;
        if programmatic { self.scroll_epoch = acks.scroll_epoch; }
        self.acknowledge_wheel(acks.ack_wheel_seq);
        programmatic
    }

    fn install_port(&mut self, key: ScrollKey, port: Rect, range: ScrollRangeAndOffset, ack: u64, programmatic: bool) -> bool {
        let fresh = Container { port, range, at: range.offset, moved_seq: 0, unsent: false, install: self.installs };
        let slot = self.containers.entry(key).or_insert(fresh);
        let ahead = slot.moved_seq > ack;
        if !ahead || programmatic {
            if ahead { self.stats.superseded += 1; }
            let moved = slot.at != fresh.at;
            *slot = fresh;
            return moved;
        }
        (slot.port, slot.range, slot.install) = (port, range, self.installs);
        let at = inside(&range, slot.at);
        if at == slot.at { return false; }
        // The range shrank under the compositor's offset: where it lands is a new move.
        self.scroll_seq += 1;
        (slot.at, slot.moved_seq) = (at, self.scroll_seq);
        if !std::mem::replace(&mut slot.unsent, true) { self.unsent.push(key); }
        true
    }

    /// Takes a scene's ranges and authoritative offsets. Returns whether
    /// an existing container moved relative to its live position.
    pub fn install(&mut self, scene: &Scene, acks: CommitAcks) -> bool {
        let mut moved = false;
        let programmatic = self.begin_commit(acks);
        self.installs += 1;
        for node in &scene.property_tree.scrolls {
            moved |= self.install_port(node.key, node.container, node.wheel_range(), acks.ack_scroll_seq, programmatic);
        }
        let installs = self.installs;
        self.containers.retain(|_, container| container.install == installs);
        moved
    }

    /// A property delta keeps every port. Only its changed ranges and
    /// compositor overrides can change what is shown. A stale reply may
    /// install a new committed offset while a newer local move still wins.
    pub(crate) fn install_properties(&mut self, scene: &Scene, updates: &[(ScrollKey, ScrollRangeAndOffset)],
        acks: CommitAcks, live: &mut HashMap<ScrollKey, Point>) -> bool {
        // A new range can clamp several outstanding moves. Preserve scene
        // order for assigning their sequence numbers and redraw the bars.
        if updates.iter().any(|(key, changed)| !self.containers.get(key)
            .is_some_and(|c| (c.range.min, c.range.max) == (changed.min, changed.max))) {
            self.install(scene, acks);
            self.overrides(live);
            return true;
        }
        let programmatic = self.begin_commit(acks);
        let mut changed = false;
        for &(key, range) in updates {
            let slot = self.containers.get_mut(&key).expect("a validated property update names an installed scroll port");
            slot.range = range;
            if slot.moved_seq == 0 {
                changed |= slot.at != range.offset;
                slot.at = range.offset;
            }
        }
        live.retain(|key, at| {
            let old = self.containers[key];
            changed |= self.install_port(*key, old.port, old.range, acks.ack_scroll_seq, programmatic);
            let slot = &self.containers[key];
            *at = slot.at;
            slot.moved_seq != 0
        });
        changed
    }

    pub fn scroll_epoch(&self) -> u64 {
        self.scroll_epoch
    }

    /// The number of the compositor's latest move.
    pub fn scroll_seq(&self) -> u64 {
        self.scroll_seq
    }

    /// The last wheel left to the site.
    pub fn wheel_seq(&self) -> u64 {
        self.wheel_seq
    }

    pub fn stats(&self) -> ScrollStats {
        self.stats
    }

    /// Where the compositor has `key`; `None` when the scene has no such container.
    pub fn offset(&self, key: ScrollKey) -> Option<Point> {
        self.containers.get(&key).map(|container| container.at)
    }

    /// The legal offsets of `key` with the compositor's own.
    pub fn range(&self, key: ScrollKey) -> Option<ScrollRangeAndOffset> {
        self.containers.get(&key).map(|container| ScrollRangeAndOffset { offset: container.at, ..container.range })
    }

    fn set(&mut self, key: ScrollKey, to: Point) {
        let Some(container) = self.containers.get_mut(&key) else { return };
        if container.at == to { return; }
        self.scroll_seq += 1;
        (container.at, container.moved_seq) = (to, self.scroll_seq);
        if !std::mem::replace(&mut container.unsent, true) { self.unsent.push(key); }
        self.stats.moves += 1;
    }

    /// Moves `key` to `to`, or as near as its range allows; where it is then.
    pub fn scroll_to(&mut self, key: ScrollKey, to: Point) -> Option<Point> {
        let range = self.containers.get(&key)?.range;
        if !finite(to) { return self.offset(key); }
        let at = inside(&range, to);
        if at != to { self.stats.range_clamps += 1; }
        self.set(key, at);
        Some(at)
    }

    /// Moves `key` by `delta`; the part of `delta` its range had no room for.
    pub fn scroll_by(&mut self, key: ScrollKey, delta: Point) -> Option<Point> {
        let container = *self.containers.get(&key)?;
        if !finite(delta) { return Some(Point::ZERO); }
        let (min, max) = (container.range.min, container.range.max);
        let ((x, rest_x), (y, rest_y)) = (advance_scroll_axis(container.at.x, delta.x, min.x, max.x), advance_scroll_axis(container.at.y, delta.y, min.y, max.y));
        let rest = Point::new(rest_x, rest_y);
        if rest != Point::ZERO { self.stats.range_clamps += 1; }
        self.set(key, Point::new(x, y));
        Some(rest)
    }

    /// The compositor's offsets for a [`makepad_web_paint::SceneOverrides`]: one entry per
    /// container it moved that no commit took in yet.
    pub fn overrides(&self, scrolls: &mut HashMap<ScrollKey, Point>) {
        scrolls.clear();
        scrolls.extend(self.containers.iter().filter(|(_, c)| c.moved_seq != 0).map(|(key, c)| (*key, c.at)));
    }

    /// The moves the site has not been sent, as one message; `None` when there are none.
    pub fn take_sync(&mut self) -> Option<SyncScrolls> {
        let mut updates = Vec::with_capacity(self.unsent.len());
        for key in self.unsent.drain(..) {
            let Some(container) = self.containers.get_mut(&key) else { continue };
            if std::mem::take(&mut container.unsent) {
                updates.push(ScrollSync { key, offset: container.at, seq: container.moved_seq });
            }
        }
        if updates.is_empty() { return None; }
        self.stats.syncs += 1;
        Some(SyncScrolls {
            placement_id: self.placement_id, doc_incarnation: self.doc_incarnation, nav_epoch: self.nav_epoch,
            scroll_epoch: self.scroll_epoch, scroll_seq: self.scroll_seq, updates,
        })
    }

    /// A taken message did not fit the site's channel: its moves wait for the next one.
    pub fn retry_sync(&mut self, sync: &SyncScrolls) {
        let same = (sync.doc_incarnation, sync.nav_epoch, sync.scroll_epoch) == (self.doc_incarnation, self.nav_epoch, self.scroll_epoch);
        if !same { return; }
        for update in &sync.updates {
            let Some(container) = self.containers.get_mut(&update.key) else { continue };
            // Still the compositor's offset, and not waiting again after a later move.
            if container.moved_seq >= update.seq && !container.unsent {
                container.unsent = true;
                self.unsent.push(update.key);
            }
        }
    }

    /// The scrollports that show content `scene` has no ink for at the compositor's offsets.
    /// The site paints it on taking the offsets in; until then they show a gap.
    pub fn uncovered<'a>(&'a self, scene: &'a Scene) -> impl Iterator<Item = ScrollKey> + 'a {
        scene.paint_coverage.iter().filter_map(|coverage| {
            let container = self.containers.get(&coverage.key)?;
            let (port, ink) = (container.port, coverage.covered);
            let (x, y) = (port.x + container.at.x, port.y + container.at.y);
            let covered = ink.x <= x && ink.y <= y && x + port.width <= ink.right() && y + port.height <= ink.bottom();
            (!covered).then_some(coverage.key)
        })
    }

    /// The containers `spatial` shows somewhere other than where the compositor has them,
    /// `spatial` being evaluated at [`Self::overrides`]. Only a range bounds an offset, so
    /// there are none.
    pub fn paint_window_clamps(&self, spatial: &SceneSpatial<'_>) -> usize {
        spatial.scene().property_tree.scrolls.iter().enumerate()
            .filter(|(at, node)| self.offset(node.key).is_some_and(|held| held != spatial.scroll_offset(*at)))
            .count()
    }

    /// Where a wheel of `delta` at `point` (both in the placement's space) goes. Nothing moves.
    pub fn plan_wheel(&self, spatial: &SceneSpatial<'_>, point: Point, delta: Point) -> WheelPlan {
        self.plan_wheel_with(point, delta, || spatial)
    }

    /// Do not evaluate the property tree for a wheel already ordered behind
    /// a site decision. A caller may also have live geometry to borrow.
    pub(crate) fn plan_wheel_with<'a, S: Borrow<SceneSpatial<'a>>>(
        &self, point: Point, delta: Point, geometry: impl FnOnce() -> S,
    ) -> WheelPlan {
        let unheard = WheelPlan { moves: Vec::new(), site: SiteWheel::Unheard, unused: Point::ZERO };
        if !finite(point) || !finite(delta) { return unheard; }
        let decides = |why| WheelPlan { site: SiteWheel::Decides { wheel_seq: self.wheel_seq + 1, why }, ..unheard.clone() };
        if self.wheel_seq > self.acked_wheel_seq { return decides(WheelToSite::EarlierWheel); }
        let geometry = geometry();
        let spatial: &SceneSpatial<'a> = geometry.borrow();
        let route = spatial.wheel_route(point, delta);
        if matches!(route.handling, Some(WheelHandling::Cancelable | WheelHandling::SiteScroll)) { return decides(WheelToSite::Listener); }
        if route.site_targets { return decides(WheelToSite::Target); }

        let site = if route.handling == Some(WheelHandling::Observed) { SiteWheel::Observes } else { SiteWheel::Unheard };
        self.place(&route.steps, spatial, point, delta, site)
    }

    /// Where a wheel goes that `from` and the containers around it keep, whatever `point` is
    /// over now and whichever wheels the site has out: the next step of a glide they started.
    pub fn plan_wheel_from(&self, spatial: &SceneSpatial<'_>, from: ScrollKey, point: Point, delta: Point) -> WheelPlan {
        self.place(&spatial.wheel_steps_from(from, point, delta), spatial, point, delta, SiteWheel::Unheard)
    }

    /// The container a glide by `delta` at `point` starts from once no listener canceled it;
    /// `None` when only the site can place it.
    pub fn glide_start(&self, spatial: &SceneSpatial<'_>, point: Point, delta: Point) -> Option<ScrollKey> {
        let route = spatial.wheel_route(point, delta);
        let site = route.site_targets || route.handling == Some(WheelHandling::SiteScroll) || route.steps.iter().any(|step| step.held);
        route.steps.first().filter(|_| !site).map(|step| step.scroll)
    }

    fn place(&self, steps: &[WheelStep], spatial: &SceneSpatial<'_>, point: Point, delta: Point, site: SiteWheel) -> WheelPlan {
        let mut moves = Vec::new();
        let mut wheel = WheelDelta::new(delta);
        for step in steps {
            let Some(container) = self.containers.get(&step.scroll) else { continue };
            let port = ScrollRangeAndOffset { offset: container.at, ..container.range };
            let to = wheel.advance(port, step.chain, |_| Some(step.delta), || spatial.wheel_axes(step.scroll, point));
            if to != container.at {
                if step.held {
                    let site = SiteWheel::Decides { wheel_seq: self.wheel_seq + 1, why: WheelToSite::HeldDisplacement };
                    return WheelPlan { moves: Vec::new(), site, unused: Point::ZERO };
                }
                moves.push((step.scroll, to));
            }
            if wheel.remaining() == Point::ZERO { break; }
        }
        WheelPlan { moves, site, unused: wheel.remaining() }
    }

    /// Places a wheel: moves the containers of its plan, or numbers it for the site.
    pub fn wheel(&mut self, spatial: &SceneSpatial<'_>, point: Point, delta: Point) -> WheelPlan {
        let plan = self.plan_wheel(spatial, point, delta);
        self.apply_wheel(&plan);
        plan
    }

    pub(crate) fn apply_wheel(&mut self, plan: &WheelPlan) {
        for &(key, to) in &plan.moves { self.set(key, to); }
        if plan.unused != Point::ZERO { self.stats.range_clamps += 1; }
        if let SiteWheel::Decides { wheel_seq, .. } = plan.site {
            self.wheel_seq = wheel_seq;
            self.stats.site_wheels += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene_cull::{SceneCuller, Installed};
    use crate::wt::{
        BorderRadii, Color, DisplayItem, LayoutBoxId, PaintBlock, PaintBlockId, PropertyNodeKey, PropertyRef, PropertyTree,
        SceneCommit, SceneDelta, SceneLimits, ScrollNode, ScrollNodeId, ScrollportCoverage, Size, SurfaceId, TransformNode,
        TransformNodeId, TransformOp, TransformValue, WheelRegion,
    };
    use makepad_web_paint::SceneOverrides;
    use std::sync::Arc;

    const PLACEMENT: u64 = 7;
    const ROOT: ScrollKey = ScrollKey { placement_id: PLACEMENT, scroll_node: 0 };
    const INNER: ScrollKey = ScrollKey { placement_id: PLACEMENT, scroll_node: 5 };
    const VIEW: Rect = Rect { x: 0.0, y: 0.0, width: 300.0, height: 200.0 };
    /// The inner scrollport, in the document.
    const PORT: Rect = Rect { x: 50.0, y: 50.0, width: 100.0, height: 100.0 };

    fn range(min: (f32, f32), max: (f32, f32), at: (f32, f32)) -> ScrollRangeAndOffset {
        ScrollRangeAndOffset { min: Point::new(min.0, min.1), max: Point::new(max.0, max.1), offset: Point::new(at.0, at.1) }
    }

    fn block(id: u64, transform: u32, bounds: Rect) -> Arc<PaintBlock> {
        Arc::new(PaintBlock {
            block_id: PaintBlockId(id), stacking_owner: LayoutBoxId { slot: 0, gen: 0 },
            property: PropertyRef { transform: Some(PropertyNodeKey(transform)), ..Default::default() }, local_bounds: bounds,
            items: vec![DisplayItem::FillRect { rect: bounds, color: Color::rgb(1, 2, 3), radii: BorderRadii::ZERO }],
            text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
        })
    }

    /// A document 300 x 2000 scrolling under transform 1. In it an inner scroller under
    /// `turn` (transform 2) and its own scroll (transform 3), whose content is 400 x 400 and
    /// right-to-left: its horizontal range runs from -300 to 0.
    fn scene(root: ScrollRangeAndOffset, inner: ScrollRangeAndOffset, turn: TransformOp, chain: [bool; 2]) -> Scene {
        let node = |key: u32, parent: Option<u32>, op| TransformNode {
            key: PropertyNodeKey(key), parent: parent.map(TransformNodeId), op, flattens: true, backface_hidden: false,
        };
        let tree = PropertyTree {
            transforms: vec![
                node(1, None, TransformOp::Scroll(ScrollNodeId(0))),
                node(2, Some(0), turn),
                node(3, Some(1), TransformOp::Scroll(ScrollNodeId(1))),
            ],
            scrolls: vec![
                ScrollNode { key: ROOT, parent: None, transform: None, container: VIEW, state: root, wheel: [makepad_web_types::WheelAxis::Scroll; 2] },
                ScrollNode { key: INNER, parent: Some(ScrollNodeId(0)), transform: Some(TransformNodeId(1)), container: PORT, state: inner, wheel: chain.map(|c| makepad_web_types::WheelAxis::new(true, c)) },
            ],
            ..Default::default()
        };
        Scene {
            viewport: Size::new(300.0, 200.0),
            blocks: vec![block(1, 1, Rect::new(0.0, 0.0, 300.0, 2000.0)), block(2, 3, Rect::new(-250.0, 50.0, 400.0, 400.0))].into(),
            property_tree: Arc::new(tree),
            paint_coverage: Arc::from([ScrollportCoverage { key: ROOT, covered: Rect::new(0.0, 0.0, 300.0, 600.0) }]),
            ..Default::default()
        }
    }

    fn plain(root_at: f32, inner_at: (f32, f32)) -> Scene {
        scene(range((0.0, 0.0), (0.0, 1800.0), (0.0, root_at)), range((-300.0, 0.0), (0.0, 300.0), inner_at),
            TransformOp::Matrix(TransformValue::IDENTITY), [true, true])
    }

    fn acks(ack_scroll_seq: u64, scroll_epoch: u64) -> CommitAcks {
        CommitAcks { ack_scroll_seq, scroll_epoch, ..Default::default() }
    }

    /// A culler showing `scene` and a state that took it in.
    fn shown(scene: Scene) -> (SceneCuller, ScrollState) {
        let mut culler = SceneCuller::new(PLACEMENT, SurfaceId(1), SceneLimits::DEFAULT);
        culler.retarget(1, 1);
        let commit = SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: 1, nav_epoch: 1, surface_id: SurfaceId(1), base_scene_rev: 0,
            new_scene_rev: 1, resource_rev: 0, render_cycle: 1, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0,
            delta: SceneDelta::Full(Arc::new(scene)),
        };
        assert_eq!(culler.commit(&commit), Ok(Installed::Scene));
        let mut state = ScrollState::new(PLACEMENT);
        state.retarget(1, 1);
        state.install(culler.scene(), culler.acks());
        (culler, state)
    }

    fn wheel(culler: &SceneCuller, state: &mut ScrollState, point: Point, delta: Point) -> WheelPlan {
        let mut live = SceneOverrides::default();
        state.overrides(&mut live.scrolls);
        state.wheel(&culler.spatial(&live), point, delta)
    }

    #[test]
    fn scroll_state_moves_stop_at_the_range_never_at_the_ink() {
        let (culler, mut state) = shown(plain(0.0, (0.0, 0.0)));
        // Far past the 600 px the scene has ink for: legal, and exactly where it was sent.
        assert_eq!(state.scroll_to(ROOT, Point::new(0.0, 1500.25)), Some(Point::new(0.0, 1500.25)));
        assert_eq!(state.uncovered(culler.scene()).collect::<Vec<_>>(), [ROOT]);
        let mut live = SceneOverrides::default();
        state.overrides(&mut live.scrolls);
        let spatial = culler.spatial(&live);
        assert_eq!(spatial.scroll_offset(0), Point::new(0.0, 1500.25), "the scene shows the offset the compositor holds");
        assert_eq!(state.paint_window_clamps(&spatial), 0);
        assert_eq!(state.stats().range_clamps, 0);

        // The document's own ends do stop it, and say what did not fit.
        assert_eq!(state.scroll_by(ROOT, Point::new(0.0, 400.5)), Some(Point::new(0.0, 100.75)));
        assert_eq!(state.offset(ROOT), Some(Point::new(0.0, 1800.0)));
        assert_eq!(state.scroll_to(ROOT, Point::new(0.0, -20.0)), Some(Point::ZERO));
        // A right-to-left container scrolls into its negative range.
        assert_eq!(state.scroll_by(INNER, Point::new(-120.5, 10.0)), Some(Point::ZERO));
        assert_eq!(state.offset(INNER), Some(Point::new(-120.5, 10.0)));
        assert_eq!(state.scroll_by(INNER, Point::new(-400.0, 0.0)), Some(Point::new(-220.5, 0.0)));
        assert_eq!(state.range(INNER), Some(range((-300.0, 0.0), (0.0, 300.0), (-300.0, 10.0))));
        assert_eq!(state.scroll_by(INNER, Point::new(f32::NAN, 1.0)), Some(Point::ZERO), "a delta that is no number moves nothing");
        assert_eq!(state.scroll_to(ScrollKey { placement_id: PLACEMENT, scroll_node: 99 }, Point::ZERO), None);
        assert_eq!((state.stats().moves, state.stats().range_clamps), (5, 3));
        assert!(state.uncovered(culler.scene()).next().is_none(), "back inside the ink");
    }

    #[test]
    fn scroll_state_syncs_each_move_once_and_keeps_what_the_site_has_not_taken_in() {
        let (_, mut state) = shown(plain(0.0, (0.0, 0.0)));
        assert_eq!(state.take_sync(), None);
        state.scroll_by(ROOT, Point::new(0.0, 100.0));
        state.scroll_by(INNER, Point::new(0.0, 30.0));
        state.scroll_by(ROOT, Point::new(0.0, 50.0));
        let first = state.take_sync().expect("the moves");
        assert_eq!(first, SyncScrolls {
            placement_id: PLACEMENT, doc_incarnation: 1, nav_epoch: 1, scroll_epoch: 0, scroll_seq: 3,
            updates: vec![
                ScrollSync { key: ROOT, offset: Point::new(0.0, 150.0), seq: 3 },
                ScrollSync { key: INNER, offset: Point::new(0.0, 30.0), seq: 2 },
            ],
        });
        first.validate(&SceneLimits::DEFAULT).expect("a sound message");
        assert_eq!(state.take_sync(), None, "each move is sent once");
        // The channel was full: the moves wait, with a later one of the same container.
        state.scroll_by(ROOT, Point::new(0.0, 10.0));
        state.retry_sync(&first);
        let again = state.take_sync().expect("the moves again");
        assert_eq!(again.updates, [
            ScrollSync { key: ROOT, offset: Point::new(0.0, 160.0), seq: 4 },
            ScrollSync { key: INNER, offset: Point::new(0.0, 30.0), seq: 2 },
        ]);

        // A commit that took in the first three moves: the root moved since and keeps the
        // compositor's offset, the inner one takes the site's (which snapped it).
        state.install(&plain(150.0, (0.0, 40.0)), acks(3, 0));
        assert_eq!((state.offset(ROOT), state.offset(INNER)), (Some(Point::new(0.0, 160.0)), Some(Point::new(0.0, 40.0))));
        let mut scrolls = HashMap::new();
        state.overrides(&mut scrolls);
        assert_eq!(scrolls, HashMap::from([(ROOT, Point::new(0.0, 160.0))]));
        // The content shrank under the root's offset: it lands at the new end and says so.
        let short = scene(range((0.0, 0.0), (0.0, 120.0), (0.0, 120.0)), range((-300.0, 0.0), (0.0, 300.0), (0.0, 40.0)),
            TransformOp::Matrix(TransformValue::IDENTITY), [true, true]);
        state.install(&short, acks(3, 0));
        assert_eq!(state.take_sync().map(|sync| sync.updates), Some(vec![ScrollSync { key: ROOT, offset: Point::new(0.0, 120.0), seq: 5 }]));
        state.install(&short, acks(5, 0));
        state.overrides(&mut scrolls);
        assert!(scrolls.is_empty(), "every move is in a commit");
        assert_eq!(state.stats().superseded, 0);
    }

    #[test]
    fn script_moves_an_axis_the_compositor_cannot_scroll() {
        let mut page = plain(0., (-20., 45.));
        Arc::make_mut(&mut page.property_tree).scrolls[1].wheel[1] = makepad_web_types::WheelAxis::PassThrough;
        let (_, mut state) = shown(page.clone());
        assert_eq!(state.scroll_by(INNER, Point::new(-15., 20.)), Some(Point::new(0., 20.)));
        assert_eq!(state.offset(INNER), Some(Point::new(-35., 45.)));
        let mut live = HashMap::new();
        state.overrides(&mut live);
        let port = &mut Arc::make_mut(&mut page.property_tree).scrolls[1];
        port.state.offset.y = 95.;
        let changes = [(port.key, port.state)];
        assert!(state.install_properties(&page, &changes, acks(0, 1), &mut live));
        assert!(live.is_empty());
        assert_eq!(state.range(INNER), Some(range((-300., 95.), (0., 95.), (-20., 95.))));
        assert_eq!(page.property_tree.scrolls[1].state.max.y, 300.);
    }

    #[test]
    fn property_replies_settle_the_same_offsets_as_a_full_install() {
        let (_, mut all) = shown(plain(0., (0., 0.)));
        let (_, mut changes) = shown(plain(0., (0., 0.)));
        for state in [&mut all, &mut changes] {
            state.scroll_by(ROOT, Point::new(0., 150.));
            state.scroll_by(INNER, Point::new(0., 30.));
            state.take_sync().unwrap();
            state.scroll_by(ROOT, Point::new(0., 10.));
        }
        let mut live = HashMap::new();
        changes.overrides(&mut live);
        let short = scene(range((0., 0.), (0., 120.), (0., 120.)), range((-300., 0.), (0., 300.), (0., 40.)),
            TransformOp::Matrix(TransformValue::IDENTITY), [true, true]);
        let mut supersede = short.clone();
        Arc::make_mut(&mut supersede.property_tree).scrolls[0].state.offset.y = 90.;
        for (page, ack, ports) in [
            (plain(150., (0., 40.)), acks(2, 0), &[ROOT, INNER][..]),
            (plain(150., (0., 40.)), acks(2, 0), &[][..]),
            (short, acks(2, 0), &[ROOT][..]),
            (supersede, acks(2, 1), &[ROOT][..]),
            (plain(900., (0., 0.)), acks(2, 1), &[ROOT, INNER][..]),
        ] {
            let updates: Vec<_> = page.property_tree.scrolls.iter().filter(|n| ports.contains(&n.key))
                .map(|n| (n.key, n.state)).collect();
            let moved = all.install(&page, ack);
            assert_eq!(changes.install_properties(&page, &updates, ack, &mut live), moved);
            let mut expected = HashMap::new();
            all.overrides(&mut expected);
            assert_eq!(live, expected);
            assert_eq!(changes.range(ROOT), all.range(ROOT));
            assert_eq!(changes.range(INNER), all.range(INNER));
            assert_eq!(changes.scroll_epoch(), all.scroll_epoch());
            assert_eq!(changes.stats(), all.stats());
            assert_eq!(changes.take_sync(), all.take_sync());
        }
    }

    #[test]
    fn scroll_state_a_documents_own_scroll_wins_over_moves_it_has_not_seen() {
        let (_, mut state) = shown(plain(0.0, (0.0, 0.0)));
        state.scroll_by(ROOT, Point::new(0.0, 300.0));
        let sent = state.take_sync().expect("the move");
        state.scroll_by(INNER, Point::new(0.0, 20.0));
        // `scrollTo(0, 900)` ran before the site saw either move: its commit is of a later epoch.
        state.install(&plain(900.0, (0.0, 0.0)), acks(0, 1));
        assert_eq!((state.offset(ROOT), state.offset(INNER)), (Some(Point::new(0.0, 900.0)), Some(Point::ZERO)));
        assert_eq!(state.take_sync(), None, "the unsent move is of the scene before the scroll");
        state.retry_sync(&sent);
        assert_eq!(state.take_sync(), None, "and so is a message that did not get through");
        assert_eq!(state.stats().superseded, 2);
        // Moves made from here on carry the new epoch, and a scene that has not taken one in
        // leaves it where the compositor has it.
        state.scroll_by(ROOT, Point::new(0.0, 5.0));
        let next = state.take_sync().expect("a move on the new scene");
        assert_eq!((next.scroll_epoch, next.updates[0].offset), (1, Point::new(0.0, 905.0)));
        state.install(&plain(900.0, (0.0, 0.0)), acks(next.scroll_seq - 1, 1));
        assert_eq!(state.offset(ROOT), Some(Point::new(0.0, 905.0)));

        // Another document: nothing of its scrolling carries over, but the numbering goes on, as
        // the site's does across the placement's documents.
        let seq = state.scroll_seq();
        state.retarget(2, 2);
        assert_eq!((state.offset(ROOT), state.scroll_epoch(), state.scroll_seq()), (None, 0, seq));
    }

    #[test]
    fn scroll_state_numbers_moves_and_wheels_per_placement() {
        let (mut culler, mut state) = shown(plain(0.0, (0.0, 0.0)));
        state.scroll_by(ROOT, Point::new(0.0, 40.0));
        let first = state.take_sync().expect("a move");
        // The next document's first move is numbered past every move the site has taken in.
        culler.retarget(2, 2);
        state.retarget(2, 2);
        let commit = SceneCommit {
            placement_id: PLACEMENT, doc_incarnation: 2, nav_epoch: 2, surface_id: SurfaceId(1), base_scene_rev: 0,
            new_scene_rev: 1, resource_rev: 0, render_cycle: 1, ack_scroll_seq: first.scroll_seq, ack_wheel_seq: 0, scroll_epoch: 0,
            delta: SceneDelta::Full(Arc::new(plain(0.0, (0.0, 0.0)))),
        };
        assert_eq!(culler.commit(&commit), Ok(Installed::Scene));
        state.install(culler.scene(), culler.acks());
        state.scroll_by(ROOT, Point::new(0.0, 10.0));
        let next = state.take_sync().expect("a move on the new document");
        assert!(next.scroll_seq > first.scroll_seq, "{} after {}", next.scroll_seq, first.scroll_seq);
        assert_eq!(state.offset(ROOT), Some(Point::new(0.0, 10.0)), "the site's ack of the old move does not undo the new one");
        state.install(culler.scene(), CommitAcks { ack_scroll_seq: first.scroll_seq, ..culler.acks() });
        assert_eq!(state.offset(ROOT), Some(Point::new(0.0, 10.0)));

        // Another path's wheel to the site (the display-list compositor's) holds compositor moves
        // back until a commit takes it in; its moves number past that path's.
        state.number_after(next.scroll_seq + 5, 3);
        let spatial = culler.spatial(&SceneOverrides::default());
        let plan = state.wheel(&spatial, Point::new(250.0, 20.0), Point::new(0.0, 30.0));
        assert_eq!(plan.site, SiteWheel::Decides { wheel_seq: 4, why: WheelToSite::EarlierWheel });
        state.install(culler.scene(), CommitAcks { ack_wheel_seq: 4, ..culler.acks() });
        let plan = state.wheel(&culler.spatial(&SceneOverrides::default()), Point::new(250.0, 20.0), Point::new(0.0, 30.0));
        assert_eq!(plan.site, SiteWheel::Unheard);
        assert_eq!(state.take_sync().map(|sync| sync.scroll_seq), Some(next.scroll_seq + 6));
    }

    #[test]
    fn scroll_state_keeps_a_locked_viewport_at_its_script_offset() {
        let locked = scene(range((0., 20.), (0., 20.), (0., 20.)), range((0., 0.), (0., 80.), (0., 0.)),
            TransformOp::Matrix(TransformValue::IDENTITY), [true, true]);
        let (culler, mut state) = shown(locked);
        let plan = wheel(&culler, &mut state, Point::new(100., 60.), Point::new(0., 100.));
        assert_eq!(plan.moves, [(INNER, Point::new(0., 80.))]);
        assert_eq!(plan.unused, Point::new(0., 20.));
        let outside = wheel(&culler, &mut state, Point::new(250., 20.), Point::new(0., -10.));
        assert_eq!(outside.site, SiteWheel::Unheard);
        assert!(outside.moves.is_empty());
        assert_eq!(state.offset(ROOT), Some(Point::new(0., 20.)));
    }

    #[test]
    fn scroll_state_wheels_chain_through_ranges_with_nothing_lost() {
        let (culler, mut state) = shown(plain(0.0, (-10.0, 290.5)));
        let over_inner = Point::new(100.0, 100.0);
        // The inner scroller takes what fits (9.5 px down, 10 px right up to its zero end);
        // the rest goes on to the document, which has nowhere to go sideways.
        let plan = wheel(&culler, &mut state, over_inner, Point::new(25.25, 30.0));
        assert_eq!(plan.moves, [(INNER, Point::new(0.0, 300.0)), (ROOT, Point::new(0.0, 20.5))]);
        assert_eq!((plan.site, plan.unused), (SiteWheel::Unheard, Point::new(15.25, 0.0)));
        assert_eq!(state.take_sync().map(|sync| sync.updates.len()), Some(2));
        // At its end already: the whole wheel passes through untouched.
        let plan = wheel(&culler, &mut state, over_inner, Point::new(0.0, 0.25));
        assert_eq!(plan.moves, [(ROOT, Point::new(0.0, 20.75))]);
        // Beside the scroller the document takes it; a wheel back up empties into overscroll.
        let plan = wheel(&culler, &mut state, Point::new(250.0, 20.0), Point::new(0.0, -100.0));
        assert_eq!((plan.moves, plan.unused), (vec![(ROOT, Point::ZERO)], Point::new(0.0, -79.25)));

        // `overscroll-behavior: contain` on the inner scroller's vertical axis keeps the rest.
        let contained = scene(range((0.0, 0.0), (0.0, 1800.0), (0.0, 0.0)), range((-300.0, 0.0), (0.0, 300.0), (0.0, 290.0)),
            TransformOp::Matrix(TransformValue::IDENTITY), [true, false]);
        let (culler, mut state) = shown(contained);
        let plan = wheel(&culler, &mut state, over_inner, Point::new(0.0, 30.0));
        assert_eq!((plan.moves, plan.unused), (vec![(INNER, Point::new(0.0, 300.0))], Point::ZERO));
    }

    #[test]
    fn scroll_state_overlapping_wheel_targets_must_agree_on_the_live_chain() {
        let overlap = |mut page: Scene| {
            let mut blocks = page.blocks.to_vec();
            blocks.push(block(3, 1, PORT));
            page.blocks = blocks.into();
            shown(page)
        };
        let at = Point::new(100., 100.);
        let down = Point::new(0., 10.);
        let (culler, mut state) = overlap(plain(0., (0., 0.)));
        state.scroll_to(INNER, Point::new(0., 300.));
        let plan = wheel(&culler, &mut state, at, down);
        assert_eq!((plan.site, plan.moves), (SiteWheel::Unheard, vec![(ROOT, down)]));
        assert_eq!(state.wheel_seq(), 0, "a pass-through must not fence later wheels");
        let target = SiteWheel::Decides { wheel_seq: 1, why: WheelToSite::Target };
        assert_eq!(wheel(&culler, &mut state, at, Point::new(0., -10.)).site, target, "the inner port can still move up");

        let mut contained = plain(0., (0., 300.));
        Arc::make_mut(&mut contained.property_tree).scrolls[1].wheel[1] = makepad_web_types::WheelAxis::Contain;
        let (culler, mut state) = overlap(contained);
        assert_eq!(wheel(&culler, &mut state, at, down).site, target, "the inner port keeps the overscroll");

        let mut turned = plain(0., (-20., 300.));
        Arc::make_mut(&mut turned.property_tree).transforms[1].op = TransformOp::Matrix(TransformValue {
            matrix: [0., 1., 0., 0., -1., 0., 0., 0., 0., 0., 1., 0., 200., 0., 0., 1.],
        });
        let (culler, mut state) = overlap(turned);
        assert_eq!(wheel(&culler, &mut state, at, down).site, target, "vertical motion maps to the movable x axis");
    }

    #[test]
    fn scroll_state_wheels_cross_turned_and_scaled_containers() {
        // The inner scroller is turned a quarter: a wheel down moves it along its own x.
        let quarter = TransformValue { matrix: [0., 1., 0., 0., -1., 0., 0., 0., 0., 0., 1., 0., 200., 0., 0., 1.] };
        let turned = scene(range((0.0, 0.0), (0.0, 1800.0), (0.0, 0.0)), range((-300.0, 0.0), (0.0, 300.0), (-20.0, 0.0)),
            TransformOp::Matrix(quarter), [true, true]);
        let (culler, mut state) = shown(turned);
        assert_eq!(culler.wheel_coalescing(), crate::wt::input::WheelCoalescing::Separate);
        // The scrollport (50..150 on both axes) lands at x 50..150, y 50..150 of the document.
        let plan = wheel(&culler, &mut state, Point::new(100.0, 100.0), Point::new(0.0, 50.0));
        assert_eq!(plan.moves, [(INNER, Point::new(0.0, 0.0)), (ROOT, Point::new(0.0, 30.0))], "20 px fit; 30 px go on, turned back");
        assert_eq!(plan.unused, Point::ZERO);

        // Scaled by two: 30 px of wheel are 15 px of its content, and the 10 px of content
        // that did not fit are 20 px of wheel again.
        let double = TransformValue { matrix: [2., 0., 0., 0., 0., 2., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.] };
        let scaled = scene(range((0.0, 0.0), (0.0, 1800.0), (0.0, 0.0)), range((-300.0, 0.0), (0.0, 300.0), (0.0, 295.0)),
            TransformOp::Matrix(double), [true, true]);
        let (culler, mut state) = shown(scaled);
        let plan = wheel(&culler, &mut state, Point::new(200.0, 150.0), Point::new(0.0, 30.0));
        assert_eq!(plan.moves, [(INNER, Point::new(0.0, 300.0)), (ROOT, Point::new(0.0, 20.0))]);
    }

    #[test]
    fn scroll_state_leaves_a_wheel_to_the_site_in_order() {
        let mut listening = plain(0.0, (0.0, 0.0));
        let region = |rect: Rect, handling| WheelRegion { rect, property: PropertyRef { transform: Some(PropertyNodeKey(1)), ..Default::default() }, handling };
        listening.wheel_regions = Arc::from([
            region(Rect::new(0.0, 0.0, 40.0, 200.0), WheelHandling::Cancelable),
            region(Rect::new(260.0, 0.0, 40.0, 200.0), WheelHandling::Observed),
        ]);
        let (culler, mut state) = shown(listening.clone());
        let down = Point::new(0.0, 40.0);
        // A listener that only observes: the compositor scrolls and the site still hears.
        let plan = wheel(&culler, &mut state, Point::new(280.0, 20.0), down);
        assert_eq!((plan.moves, plan.site), (vec![(ROOT, Point::new(0.0, 40.0))], SiteWheel::Observes));
        // One that may cancel: nothing moves, and the wheel is numbered for the site.
        let plan = wheel(&culler, &mut state, Point::new(20.0, 20.0), down);
        assert_eq!((plan.moves, plan.site), (Vec::new(), SiteWheel::Decides { wheel_seq: 1, why: WheelToSite::Listener }));
        // Until a commit took that one in, a later wheel anywhere follows it to the site.
        let preview = state.plan_wheel_with(Point::new(150.0, 180.0), down, || -> SceneSpatial<'static> {
            panic!("an earlier wheel already requires a site decision")
        });
        assert_eq!(preview.site, SiteWheel::Decides { wheel_seq: 2, why: WheelToSite::EarlierWheel });
        let plan = wheel(&culler, &mut state, Point::new(150.0, 180.0), down);
        assert_eq!(plan.site, SiteWheel::Decides { wheel_seq: 2, why: WheelToSite::EarlierWheel });
        state.install(&listening, CommitAcks { ack_wheel_seq: 1, ack_scroll_seq: state.scroll_seq(), ..Default::default() });
        assert_eq!(wheel(&culler, &mut state, Point::new(150.0, 180.0), down).site, SiteWheel::Decides { wheel_seq: 3, why: WheelToSite::EarlierWheel });
        state.install(&listening, CommitAcks { ack_wheel_seq: 3, ack_scroll_seq: state.scroll_seq(), ..Default::default() });
        assert_eq!(wheel(&culler, &mut state, Point::new(150.0, 180.0), down).site, SiteWheel::Unheard);
        assert_eq!(state.stats().site_wheels, 3);

        // A displacement the site holds follows the document's scroll: a wheel that would
        // move the document is the site's, one the inner scroller takes whole is not.
        let held = TransformOp::StickyHeld { offset: Point::ZERO, scrollports: [None, Some(ScrollNodeId(0))] };
        let sticky = scene(range((0.0, 0.0), (0.0, 1800.0), (0.0, 0.0)), range((-300.0, 0.0), (0.0, 300.0), (0.0, 0.0)), held, [true, true]);
        let (culler, mut state) = shown(sticky);
        let plan = wheel(&culler, &mut state, Point::new(100.0, 100.0), down);
        assert_eq!((plan.moves, plan.site), (vec![(INNER, Point::new(0.0, 40.0))], SiteWheel::Unheard));
        let plan = wheel(&culler, &mut state, Point::new(250.0, 20.0), down);
        assert_eq!((plan.moves, plan.site), (Vec::new(), SiteWheel::Decides { wheel_seq: 1, why: WheelToSite::HeldDisplacement }));
        assert_eq!(state.offset(ROOT), Some(Point::ZERO));
    }
}
