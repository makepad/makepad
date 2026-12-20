//! Input follows the indices in the installed list. A compositor scroll can change
//! the root, fixed and sticky transforms in place without rebuilding this index.
use crate::{wt, WebResourceStore};
use crate::compositor::{LayerOverrides, LayerValue};
use makepad_web_paint::{from_affine, mul4, rounded_rect_sdf, shape_contains, shows_back, unproject, Mat4};

#[derive(Default)]
pub(crate) struct SurfacePaths(Vec<(usize, Vec<usize>)>);

#[derive(PartialEq)]
pub struct SurfaceHit {
    pub id: wt::SurfaceId,
    pub point: wt::Point,
    transform: Mat4,
    parent: wt::Point,
    rect: wt::Rect,
}

impl SurfaceHit {
    pub fn mixes_wheel_axes(&self) -> bool { makepad_web_paint::WheelDelta::mixes_axes(&self.transform) }

    /// Converts the endpoints independently so a wheel over a projected plane follows it.
    pub fn child_delta(&self, dx: f32, dy: f32) -> wt::Point {
        let p = wt::Point::new(self.parent.x + dx, self.parent.y + dy);
        let Some((p, _)) = unproject(&self.transform, p) else { return wt::Point::ZERO };
        wt::Point::new(p.x - self.rect.x - self.point.x, p.y - self.rect.y - self.point.y)
    }

    pub fn parent_delta(&self, delta: wt::Point) -> wt::Point {
        let x = f64::from(self.rect.x + self.point.x + delta.x);
        let y = f64::from(self.rect.y + self.point.y + delta.y);
        let m = &self.transform;
        let h = |i: usize| m[i]*x + m[4+i]*y + m[12+i];
        let w = h(3);
        if w <= 0. { return wt::Point::ZERO; }
        wt::Point::new((h(0)/w) as f32 - self.parent.x, (h(1)/w) as f32 - self.parent.y)
    }
}

impl SurfacePaths {
    pub(crate) fn build(list: &wt::DisplayList) -> Self {
        use wt::DisplayItem::*;
        let mut paths = Self::default();
        if !list.items.iter().any(|i| matches!(i, EmbedSurface { .. })) { return paths; }
        let explicit = list.items.iter().any(|i| matches!(i, SurfaceHitRegion { .. }));
        let mut path = Vec::new();
        for (index, item) in list.items.iter().enumerate() {
            match item {
                PushClip { .. } | PushClipShape(_) | PushSvgClipPath(_) | PushScroll { .. } | PushTransform(_)
                | PushTransform3D(_) | BeginPlane3D(_) => path.push(index),
                PopClip | PopScroll | PopTransform | PopTransform3D | EndPlane3D => { path.pop(); }
                SurfaceHitRegion { surface_id, .. } if *surface_id != wt::SurfaceId::LOCAL || !paths.0.is_empty() =>
                    paths.0.push((index, path.clone())),
                EmbedSurface { .. } if !explicit => paths.0.push((index, path.clone())),
                _ => {}
            }
        }
        paths
    }

    pub(crate) fn hit(&self, list: &wt::DisplayList, resources: &WebResourceStore, parent: wt::Point, overrides: &LayerOverrides) -> Option<SurfaceHit> {
        use wt::DisplayItem::*;
        self.0.iter().rev().find_map(|(index, path)| {
            let (surface_id, rect, clip_radii) = match list.items[*index] {
                EmbedSurface { surface_id, rect, clip_radii } => (surface_id, rect, clip_radii),
                SurfaceHitRegion { surface_id, rect, radii } => (surface_id, rect, radii),
                _ => return None,
            };
            if !(rect.width > 0. && rect.height > 0.) { return None; }
            let transform = hit_path(list, path, parent, |i| overrides.get(i))?;
            let (p, _) = unproject(&transform, parent)?;
            if !rect.contains(p) || rounded_rect_sdf(p, rect, clip_radii) > 0. { return None; }
            if surface_id == wt::SurfaceId::LOCAL { return Some(None); }
            let viewport = resources.surface_compositor(surface_id)?.committed.as_ref()?.viewport;
            if !(viewport.width > 0. && viewport.height > 0.) { return Some(None); }
            let point = wt::Point::new(p.x - rect.x, p.y - rect.y);
            Some(Some(SurfaceHit { id: surface_id, point, parent, transform, rect }))
        }).flatten()
    }
}

/// Re-evaluate the ancestor clips at the currently displayed offsets, including
/// the rounded scrollport itself, before dispatching a wheel or iframe input.
pub(crate) fn hit_path(list: &wt::DisplayList, path: &[usize], parent: wt::Point,
    value: impl Fn(usize) -> Option<LayerValue>) -> Option<Mat4> {
    use wt::DisplayItem::*;
    let mut transform = from_affine([1.,0.,0.,1.,0.,0.]);
    for &i in path {
        let m = match &list.items[i] {
            PushScroll { offset, .. } => {
                let offset = match value(i) { Some(LayerValue::Scroll(p)) => p, _ => *offset };
                from_affine([1.,0.,0.,1.,-offset.x,-offset.y])
            }
            PushTransform(a) => from_affine(match value(i) { Some(LayerValue::Transform(m)) => m, _ => *a }),
            PushTransform3D(t) => {
                let m = t.matrix.map(f64::from);
                if t.backface_hidden && shows_back(&mul4(&transform, &m)) { return None; }
                m
            }
            BeginPlane3D(t) => {
                let m = t.matrix.map(f64::from);
                if t.backface_hidden && shows_back(&mul4(&transform, &m)) { return None; }
                m
            }
            PushClip { rect, radii } => {
                let (p, _) = unproject(&transform, parent)?;
                let (rect, radii) = match value(i) {
                    Some(LayerValue::ClipPath(r, b)) => (r, b),
                    _ => (*rect, *radii),
                };
                if !rect.contains(p) || rounded_rect_sdf(p, rect, radii) > 0. { return None; }
                continue;
            }
            PushClipShape(shape) => {
                if !shape_contains(shape, unproject(&transform, parent)?.0) { return None; }
                continue;
            }
            _ => continue,
        };
        transform = mul4(&transform, &m);
    }
    Some(transform)
}
