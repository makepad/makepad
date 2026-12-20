#![forbid(unsafe_code)]
//! 3D planes in the GPU plan (CSS Transforms 2).
//!
//! A plane (`BeginPlane3D`, or a lone projective `PushTransform3D`) is drawn directly, never
//! through a layer: its items keep their own affine maps in the plane's local space, and the
//! painter hands the draws of a plane the plane's homography, the rows and columns {x, y, w}
//! of its 4×4. The GPU divides by w per pixel, so edges, text and pictures stay sharp at any
//! angle and the 2D path pays nothing.
//!
//! The planes of one 3D rendering context (`PushScene3D`) are cut into pieces where a child
//! plane interrupts its parent's content, and at the end of the context the pieces are drawn
//! back to front by the depth of their plane's centre. Planes that intersect are not split, as
//! the software rasterizer's BSP does; the nearer centre draws last.
//!
//! In a plane, clips become the draws' rounded clip (local to the plane); effects that read
//! what is under them (backdrop filters, blend modes, clip shapes and masks) are drawn without
//! that effect; opacity and filters keep their layers, which are drawn flat in the plane's
//! space and composited through its homography.
//!
//! Cost: O(1) per plane item, plus a stable sort of each context's pieces.

use super::{intersect, is_empty, union_rect, FrameKind, Planner, PlanOp};
use crate::affine::Affine;
use crate::draw_web_box::RoundedClip;
use crate::wt;
use makepad_web_paint::{from_affine, homography, inv3, is_singular_4x4, mul4, projected_bounds, shows_back, Mat4};

/// Points nearer the viewer's plane than this w are behind it.
const NEAR_W: f64 = 1e-4;

/// A plane of the plan: what the painter needs to draw it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanePlan {
    /// Plane-local `(x, y, 1)` to `(X w, Y w, w)` in the space the plane sits in, row-major.
    pub homography: [f32; 9],
}

/// A piece of a context: ops `start..end` of the plan, all of one plane.
#[derive(Clone, Copy, Debug)]
pub(super) struct Piece {
    plane: u32,
    start: usize,
    end: usize,
}

/// An open 3D rendering context.
#[derive(Clone, Debug)]
pub(super) struct Scene {
    /// The context's space in the space it sits in.
    base: Mat4,
    /// The clip and the scope where it opened, in that space.
    clip: Option<wt::Rect>,
    scope: usize,
    /// Where its ops start.
    ops: usize,
    /// Where its pieces start in the shared piece list.
    pieces: usize,
    /// The stack depth of its frame.
    depth: usize,
    /// The plane whose piece is open, and where it started.
    open: Option<(u32, usize)>,
}

/// The order key and visibility of each plane, kept beside the plan's planes.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlaneSort {
    /// z / w of its centre: larger is nearer.
    depth: f64,
    visible: bool,
    /// Its homography in the space its context sits in (or its own space without one).
    absolute: [[f64; 3]; 3],
    /// How many contexts were open when it opened, when it is a plane of the innermost one.
    scene: Option<usize>,
}

pub(crate) const IDENTITY3: [f32; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

/// Row-major 3×3 product: `b` first, then `a`.
pub(crate) fn mul3(a: &[f32; 9], b: &[f32; 9]) -> [f32; 9] {
    std::array::from_fn(|i| (0..3).map(|k| a[i / 3 * 3 + k] * b[k * 3 + i % 3]).sum())
}

pub(crate) fn translation3(p: wt::Point) -> [f32; 9] {
    [1., 0., p.x, 0., 1., p.y, 0., 0., 1.]
}

fn flat(h: [[f64; 3]; 3]) -> [f32; 9] {
    std::array::from_fn(|i| h[i / 3][i % 3] as f32)
}

fn mul33(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn project(m: &Mat4, x: f64, y: f64) -> [f64; 4] {
    std::array::from_fn(|r| m[r] * x + m[4 + r] * y + m[12 + r])
}

impl Planner<'_> {
    pub(super) fn scene(&mut self) {
        self.push(FrameKind::Scene);
        let base = from_affine(self.state.transform.to_array());
        let (ops, pieces, depth) = (self.plan.ops.len(), self.plan.pieces.len(), self.stack.len());
        let (clip, scope) = (self.state.bounds, self.state.scope);
        self.plan.scenes.push(Scene { base, clip, scope, ops, pieces, depth, open: None });
    }

    /// Opens a plane. `matrix` is in its scene's space for a plane of a context, else in the
    /// current space (`PushTransform3D`); `bounds` are the plane's local bounds when known.
    pub(super) fn plane(&mut self, matrix: &[f32; 16], bounds: Option<wt::Rect>, backface_hidden: bool, of_scene: bool) {
        let m: Mat4 = matrix.map(f64::from);
        let in_scene = of_scene && self.open[FrameKind::Scene as usize] > 0;
        // A plane of a context is placed, clipped and inked in the space the context sits in.
        let (base, clip, scope) = match self.plan.scenes.last() {
            Some(scene) if in_scene => (scene.base, scene.clip, scene.scope),
            _ => (from_affine(self.state.transform.to_array()), self.state.bounds, self.state.scope),
        };
        let m = mul4(&base, &m);
        let center = bounds.map_or((0.0, 0.0), |b| (f64::from(b.x + b.width * 0.5), f64::from(b.y + b.height * 0.5)));
        let c = project(&m, center.0, center.1);
        let depth = if c[3] > NEAR_W { c[2] / c[3] } else { f64::NEG_INFINITY };
        let image = bounds.map(|b| projected_bounds(&m, b));
        let behind = bounds.is_some_and(|b| {
            let (x0, y0, x1, y1) = (f64::from(b.x), f64::from(b.y), f64::from(b.right()), f64::from(b.bottom()));
            [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].iter().all(|&(x, y)| !(project(&m, x, y)[3] > NEAR_W))
        });
        // Where the plane lands in the space it sits in: everything the clip shows when part of
        // it is behind the viewer.
        let landing = match image {
            Some(Some(r)) => Some(match clip { Some(clip) => intersect(r, clip), None => r }),
            _ => clip,
        };
        let visible = !is_singular_4x4(&m) && !(backface_hidden && shows_back(&m)) && !behind
            && landing.is_none_or(|r| !is_empty(r));
        if self.measuring && visible {
            // The plane's ink, as the scope it sits in sees it. Inside, its draws are local.
            if let Some(r) = landing {
                self.scopes[scope].add(r, 1);
                self.note_ink(None);
            }
        }
        // A plane of a context whose frame is on top, or right inside such a plane, is a piece
        // of it; any other is drawn where it is.
        let piece = !self.measuring && in_scene && self.plan.scenes.last().is_some_and(|scene| {
            self.stack.len() == scene.depth || (self.state.piece && self.stack.last().is_some_and(|f| f.kind == FrameKind::Plane))
        });
        let absolute = homography(&m);
        let scenes = self.plan.scenes.len();
        // A plane of a context drawn inside another of its planes is drawn through that one's
        // homography too: it is given relative to it.
        let parent = self.state.plane.map(|p| self.plan.plane_sort[p as usize]).filter(|p| in_scene && !piece && p.scene == Some(scenes));
        let relative = parent.and_then(|p| inv3(p.absolute)).map_or(absolute, |inv| mul33(inv, absolute));
        let index = self.plan.planes.len() as u32;
        self.plan.planes.push(PlanePlan { homography: flat(relative) });
        self.plan.plane_sort.push(PlaneSort { depth, visible, absolute, scene: in_scene.then_some(scenes) });
        let at = self.plan.ops.len();
        if piece {
            let scene = self.plan.scenes.last_mut().unwrap();
            if let Some((plane, start)) = scene.open.replace((index, at)) {
                self.plan.pieces.push(Piece { plane, start, end: at });
            }
        } else if !self.measuring {
            self.plan.ops.push(PlanOp::BeginPlane(index));
        }
        self.push(FrameKind::Plane);
        if self.state.rounded.is_some() {
            self.plan.stats.approximated_clips += 1;
        }
        self.state.plane = Some(index);
        self.state.piece = piece;
        self.state.ink_owner = Some(self.state.scope);
        self.state.transform = Affine::IDENTITY;
        self.state.rounded = None;
        self.state.on_grid = false;
        self.state.bounds = if visible { bounds } else { Some(wt::Rect::ZERO) };
    }

    /// The end of the plane on top of the stack, before its frame restores `parent`'s state.
    pub(super) fn close_plane(&mut self, parent: &super::State) {
        if self.measuring {
            return;
        }
        if !self.state.piece {
            self.plan.ops.push(PlanOp::EndPlane);
            return;
        }
        let at = self.plan.ops.len();
        let Some(scene) = self.plan.scenes.last_mut() else { return };
        if let Some((plane, start)) = scene.open.take() {
            self.plan.pieces.push(Piece { plane, start, end: at });
        }
        // The parent's content after this child is a piece of its own, after the child's.
        if let (true, Some(plane)) = (parent.piece, parent.plane) {
            scene.open = Some((plane, at));
        }
    }

    /// The end of the context on top of the stack: its pieces, back to front.
    pub(super) fn close_scene(&mut self) {
        let Some(mut scene) = self.plan.scenes.pop() else { return };
        if self.measuring {
            return;
        }
        let end = self.plan.ops.len();
        if let Some((plane, start)) = scene.open.take() {
            self.plan.pieces.push(Piece { plane, start, end });
        }
        let mut pieces = std::mem::take(&mut self.plan.piece_scratch);
        pieces.clear();
        pieces.extend(self.plan.pieces.drain(scene.pieces..).filter(|p| p.end > p.start));
        // Ops outside every piece (from a malformed list) keep the list's order.
        let covered: usize = pieces.iter().map(|p| p.end - p.start).sum();
        if covered == end - scene.ops {
            let sort = &self.plan.plane_sort;
            pieces.sort_by(|a, b| sort[a.plane as usize].depth.total_cmp(&sort[b.plane as usize].depth));
        } else {
            pieces.sort_by_key(|p| p.start);
        }
        let mut ops = std::mem::take(&mut self.plan.scene_ops);
        ops.clear();
        ops.extend(self.plan.ops.drain(scene.ops..));
        let mut next = scene.ops;
        for piece in &pieces {
            if covered != end - scene.ops {
                // Ops before this piece that no piece holds.
                self.plan.ops.extend(ops[next - scene.ops..piece.start - scene.ops].iter_mut().map(take_op));
                next = piece.end;
            }
            if !self.plan.plane_sort[piece.plane as usize].visible {
                continue;
            }
            self.plan.ops.push(PlanOp::BeginPlane(piece.plane));
            self.plan.ops.extend(ops[piece.start - scene.ops..piece.end - scene.ops].iter_mut().map(take_op));
            self.plan.ops.push(PlanOp::EndPlane);
        }
        if covered != end - scene.ops {
            self.plan.ops.extend(ops[next - scene.ops..].iter_mut().map(take_op));
        }
        ops.clear();
        self.plan.scene_ops = ops;
        pieces.clear();
        self.plan.piece_scratch = pieces;
    }

    /// A clip inside a plane: its draws take it as their rounded clip, in the plane's space.
    pub(super) fn plane_clip(&mut self, mapped: wt::Rect, bounds: wt::Rect, radii: wt::BorderRadii) {
        if !self.state.transform.is_axis_aligned() {
            self.plan.stats.approximated_clips += 1;
        }
        let rounded = super::has_radii(radii);
        self.state.rounded = Some(match self.state.rounded {
            None if rounded => RoundedClip { rect: mapped, radii: super::transform_radii(radii, self.state.transform) },
            None => RoundedClip { rect: bounds, radii: wt::BorderRadii::ZERO },
            Some(outer) if rounded => {
                self.plan.stats.approximated_clips += usize::from(!super::rect_inside_rounded_clip(mapped, outer));
                RoundedClip { rect: mapped, radii: super::transform_radii(radii, self.state.transform) }
            }
            Some(outer) if !super::has_radii(outer.radii) => RoundedClip { rect: intersect(outer.rect, bounds), radii: outer.radii },
            Some(outer) => {
                let inside = union_rect(outer.rect, bounds) == bounds;
                self.plan.stats.approximated_clips += usize::from(!inside);
                outer
            }
        });
    }
}

fn take_op(op: &mut PlanOp) -> PlanOp {
    std::mem::replace(op, PlanOp::EndPlane)
}

#[cfg(test)]
#[path = "paint_plan_3d_tests.rs"]
mod tests;
