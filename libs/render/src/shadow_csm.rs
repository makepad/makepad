//! Cascaded shadow-map fitting for the Realtime and settled shadow tiers.
//!
//! Realtime sun shadows are a classic CSM: per frame, before the main pass,
//! the sun's depth renders into `CSM_CASCADES` ortho cascades fitted to
//! slices of the VIEW frustum, and every material shader takes its sun
//! visibility from a PCF depth compare against them. One receive path for
//! everything — statics, dynamics and characters sample the same maps — so
//! no class of receiver can inherit another class's shadow bookkeeping
//! (the failure mode the ground-projected atlas path had for movers).
//!
//! This module is the pure half: given the camera slice and the sun, fit
//! the cascade matrices. The pass encoding lives in gpu_lightmap.rs (it
//! owns the pre-main-pass chain machinery), the sampling in shaders.rs.
//!
//! # Fitting rules (each earned by a classic CSM artifact)
//!
//! * Cascades fit the BOUNDING SPHERE of their frustum slice, not its
//!   tight OBB: a sphere's radius is invariant under camera rotation, so
//!   the shadow texel footprint never changes size as the camera pans —
//!   size-breathing edges shimmer.
//! * The cascade origin snaps to whole shadow texels in the sun's frame:
//!   sub-texel camera translation otherwise re-rasterizes every edge each
//!   frame — the crawling-edge artifact.
//! * The z range extends from the slice back to the SCENE bound toward the
//!   sun, so a tower far outside the slice still casts into it.

use makepad_draw::*;

/// Cascade count: three detail cascades over the configured range plus a
/// far cascade that reaches [`FAR_REACH`] times further, so a town's distant
/// houses still cast (the old three-cascade set ended in a hard cut at the
/// range). The fitting math is count-agnostic.
pub const CSM_CASCADES: usize = 4;

/// The cascade tiles sit in a 2x2 grid in one texture (tile i at column
/// i % 2, row i / 2, row 0 on top): a square target keeps the texture edge
/// at 2x the tile edge on every backend instead of 4x in a strip.
pub const CSM_GRID: usize = 2;

/// How far the last cascade reaches, as a multiple of the configured
/// `far_range`: 80 m of detail range reaches 320 m.
pub const FAR_REACH: f32 = 4.0;

/// Practical split scheme (Zhang et al.): split end i is
/// `LAMBDA * log_i + (1 - LAMBDA) * uniform_i` over `[SPLIT_NEAR, reach]`.
/// With four cascades over 0.5..320 m this puts the ends near 10 / 27 / 81 /
/// 320 m — the detail ladder the three-cascade set had, plus the far tile.
/// A lower lambda (0.75) would stretch cascade 0 to 22 m and blur the
/// contact shadows the player looks at most.
const SPLIT_LAMBDA: f32 = 0.9;
const SPLIT_NEAR: f32 = 0.5;

/// Cascade radii are rounded UP to this many steps per octave, so a slow
/// FOV / aspect / zoom change re-rasterizes the maps once per ~4% of size
/// instead of every frame (size-breathing texels shimmer).
const RADIUS_STEPS_PER_OCTAVE: f32 = 16.0;

/// The light basis follows the sun in 0.1-degree steps: a day cycle that
/// rotated the grid every frame would re-rasterize every edge every frame.
/// One step moves a 10 m caster's shadow by under 2 cm.
const SUN_STEP_RAD: f32 = 0.001_745;

/// The receiver filter's rotation cells repeat every this many shadow
/// texels of a cascade's world grid ([`CsmCascade::grid`]).
pub const CSM_CELL_PERIOD: f64 = 1024.0;

/// The cascades render into an R32F colour target: a device without float
/// colour targets keeps unshadowed lighting rather than an incomplete target.
pub fn csm_available(float_color_targets: bool) -> bool { float_color_targets }

/// Metre-sized floors shrink below the outdoor ladder's 10 m detail range.
fn range_scale(range: f32) -> f32 {
    (range / 10.0).clamp(f32::EPSILON, 1.0)
}

/// Split ends as fractions of `reach` (the last is 1).
pub fn split_fractions(reach: f32) -> [f32; CSM_CASCADES] {
    let near = SPLIT_NEAR * range_scale(reach / FAR_REACH);
    let reach = reach.max(near * 2.0);
    let mut out = [1.0; CSM_CASCADES];
    for (i, f) in out.iter_mut().enumerate().take(CSM_CASCADES - 1) {
        let t = (i + 1) as f32 / CSM_CASCADES as f32;
        let log = near * (reach / near).powf(t);
        let uni = near + (reach - near) * t;
        *f = (SPLIT_LAMBDA * log + (1.0 - SPLIT_LAMBDA) * uni) / reach;
    }
    out
}

/// Tile i's top-left corner in the texture's uv space (tiles are 0.5 wide).
pub fn csm_tile_origin(i: usize) -> (f32, f32) {
    let g = CSM_GRID as f32;
    ((i % CSM_GRID) as f32 / g, (i / CSM_GRID) as f32 / g)
}

/// Tile i as the depth shaders' clip-space mapping (sx, sy, ox, oy):
/// ndc (x, y) of the cascade lands at (x*sx + ox, y*sy + oy) of the target.
pub fn csm_tile_clip(i: usize) -> Vec4f {
    csm_layout_clip(CsmLayout::Grid, i)
}

/// How the four tiles share the cascade target (`2 * res` texels square).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CsmLayout {
    /// Four equal tiles in a 2x2 grid ([`csm_tile_origin`]): every tier's
    /// view- or eye-fitted ladder.
    #[default]
    Grid,
    /// A settled world's play area ([`fit_play_area_frame`]): tile 0 holds
    /// the static play area, drawn once and kept; tile 1 the movers that can
    /// shadow it, fitted around them every frame; tiles 2 and 3 the rings
    /// around the eye outside it. Tile 0 takes the half of the target (or
    /// the quadrant) whose shape matches the area's along the sun.
    PlayArea(PlayAreaAspect),
}

/// The play area's footprint along the sun, and with it tile 0's shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayAreaAspect {
    /// More than sqrt(2) times wider (along the light basis's right) than
    /// tall: tile 0 is the target's top half (2:1).
    Wide,
    /// More than sqrt(2) times taller than wide: the left half (1:2).
    Tall,
    /// Neither: the top left quadrant (1:1), as in the grid.
    Square,
}

impl CsmLayout {
    /// Does tile `i` draw the world's casters (everything but the movers)?
    /// The play area's mover tile draws movers alone.
    pub fn draws_world(self, i: usize) -> bool {
        !matches!(self, Self::PlayArea(_)) || i != 1
    }

    /// Does tile `i` draw the movers? The play area's static tile never does.
    pub fn draws_movers(self, i: usize) -> bool {
        !matches!(self, Self::PlayArea(_)) || i != 0
    }

    /// The tile that serves the shadows of tile `i`'s casters first, for
    /// shadow LOD ([`cascade_holds_shadow`]): the next finer cascade in the
    /// grid; in the play area the static tile for the world's casters and
    /// the mover tile for movers, ahead of the inner ring.
    pub fn finer(self, i: usize, mover: bool) -> Option<usize> {
        match self {
            Self::Grid => i.checked_sub(1),
            Self::PlayArea(_) => match i {
                0 | 1 => None,
                2 => Some(if mover { 1 } else { 0 }),
                _ => Some(i - 1),
            },
        }
    }
}

/// Tile i of `layout` in the target's uv space: (u, v, width, height), v down.
/// The play area's halves are powers of two of a power-of-two target: the
/// static tile is the whole edge by half of it (or a quadrant), the far ring
/// a quadrant, the mover tile and the inner ring a quarter of the edge square.
pub fn csm_tile_rect(layout: CsmLayout, i: usize) -> [f32; 4] {
    match layout {
        CsmLayout::Grid | CsmLayout::PlayArea(PlayAreaAspect::Square) => {
            let (u, v) = csm_tile_origin(i);
            let g = 1.0 / CSM_GRID as f32;
            [u, v, g, g]
        }
        CsmLayout::PlayArea(PlayAreaAspect::Wide) => {
            [[0.0, 0.0, 1.0, 0.5], [0.75, 0.5, 0.25, 0.25], [0.5, 0.5, 0.25, 0.25], [0.0, 0.5, 0.5, 0.5]][i]
        }
        CsmLayout::PlayArea(PlayAreaAspect::Tall) => {
            [[0.0, 0.0, 0.5, 1.0], [0.5, 0.75, 0.25, 0.25], [0.5, 0.5, 0.25, 0.25], [0.5, 0.0, 0.5, 0.5]][i]
        }
    }
}

/// Tile i of `layout` as the depth shaders' clip-space mapping (sx, sy, ox, oy).
pub fn csm_layout_clip(layout: CsmLayout, i: usize) -> Vec4f {
    let [u, v, du, dv] = csm_tile_rect(layout, i);
    Vec4f { x: du, y: dv, z: 2.0 * u + du - 1.0, w: 1.0 - (2.0 * v + dv) }
}

/// Tile i of `layout` in target texels: (x, y, width, height) of the
/// `res * CSM_GRID` square target.
pub fn csm_tile_pixels(layout: CsmLayout, i: usize, res: usize) -> [u32; 4] {
    let edge = (res * CSM_GRID) as f32;
    csm_tile_rect(layout, i).map(|f| (f * edge).round() as u32)
}

/// Round a radius up to the quantized ladder.
fn quantize_radius(r: f32) -> f32 {
    let steps = (r.log2() * RADIUS_STEPS_PER_OCTAVE).ceil();
    (steps / RADIUS_STEPS_PER_OCTAVE).exp2()
}

fn cascade_extents(radius: f32, scale: f32, res: f32) -> (f32, f32) {
    let radius = quantize_radius(radius.max(0.5 * scale));
    (radius, radius * (1.0 + 2.0 / res))
}

/// The four rings share a grid of one eighth of the second ring's padded diameter.
/// At Low, a half-cell offset along one axis leaves about 2 m of the near ring
/// around the eye. The second ring gives about 2.7× fewer grid crossings
/// over the same travel than snapping on the near ring.
pub(crate) fn settled_cell(range: f32, res: f32) -> f32 {
    let base = range * FAR_REACH;
    let (_, extent) = cascade_extents(base * split_fractions(base)[1] * 0.5, range_scale(range), res);
    2.0 * extent / 8.0
}

/// The fit uses the supplied view in Realtime. Settled rings share one snapped
/// eye in world coordinates and ignore the camera axes, including on a flat stage.
pub(crate) fn cascade_camera(
    view: Option<&CsmView>,
    eye: Vec3f,
    settled_cell: Option<f32>,
) -> (Option<&CsmView>, Vec3f) {
    let Some(cell) = settled_cell else { return (view, eye) };
    let snap = |x: f32| (x / cell + 0.5).floor() * cell;
    (None, v3(snap(eye.x), snap(eye.y), snap(eye.z)))
}

/// The direction the cascades' light basis takes for a key toward `centre`: `centre` snapped
/// to the basis's angular grid (`SUN_STEP_RAD`), so a moving sun re-rasterizes once a step,
/// not every frame. With `disc` (a still recording's point of the key's disc and the cosine of
/// its angular radius, [`crate::sun::sun_disc_direction`]) it is that point of a disc centred
/// on the snapped direction, exactly: the grid holds the centre still, and the host's points
/// stay where it put them around the centre its other recordings use.
pub fn cascade_light_dir(centre: Vec3f, disc: Option<([f32; 2], f32)>) -> Vec3f {
    let snapped = quantize_sun(centre);
    match disc {
        Some((point, cos_radius)) => crate::sun::sun_disc_direction(snapped, cos_radius, point),
        None => snapped,
    }
}

/// Snap the sun direction to the angular grid the cascades use.
fn quantize_sun(d: Vec3f) -> Vec3f {
    let d = d.normalize();
    let el = d.y.clamp(-1.0, 1.0).asin();
    let az = d.z.atan2(d.x);
    let q = |a: f32| (a / SUN_STEP_RAD).round() * SUN_STEP_RAD;
    let (el, az) = (q(el), q(az));
    v3(el.cos() * az.cos(), el.sin(), el.cos() * az.sin())
}

/// One fitted cascade: world -> shadow-map rows, in exactly the sun-depth
/// shader's convention — `dot(row.xyz, world) + row.w` gives ndc x / ndc y
/// / z01.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CsmCascade {
    pub rx: Vec4f,
    pub ry: Vec4f,
    pub rz: Vec4f,
    /// World units one shadow texel covers (receiver-side bias input).
    pub texel_world: f32,
    /// Depth bias in z01 units: three quarters of a texel plus up to 2 mm. The
    /// receiver shader adds a normal/slope offset at grazing angles; keeping
    /// this base small preserves crisp roof/wall contact without acne.
    pub bias01: f32,
    /// z01 units per world unit along the sun (1 / the z window's depth):
    /// the receiver converts its world-space slope bias with this.
    pub z_per_world: f32,
    /// The view frustum's footprint in this tile (ndc x, y; convex,
    /// counter-clockwise): the eye and the frustum's corners projected
    /// along the sun. Every receiver on screen lies inside it, so a caster
    /// whose footprint misses it (by more than the receivers' filter
    /// reach) shadows nothing anyone sees ([`cascade_sees`]). `view_hull_n`
    /// below 3 (no view: XR rings, a degenerate projection) culls nothing.
    pub view_hull: [[f32; 2]; VIEW_POINTS],
    pub view_hull_n: u8,
    /// The same frustum in the world: its four sides and far plane, outward
    /// (`n.dot(p) + w > 0` is outside), set with `view_hull`.
    pub view_planes: [Vec4f; 5],
    /// The scene's lowest point: nothing below it receives a shadow.
    pub floor: f32,
    /// Where the tile's texels sit on the cascade's WORLD texel grid, modulo
    /// [`CSM_CELL_PERIOD`]: x is the grid column of the tile's uv origin
    /// (columns run along `rx`), y the grid row of the tile's uv origin
    /// (rows run along `ry`, against v). The receiver's filter turns its
    /// disk by a hash of the world texel it samples (tile uv x resolution
    /// plus this), so the texel snap of a moving camera keeps every
    /// receiver's rotation. Hashing the tile-local texel dealt the
    /// penumbra's noise anew at every snap: walking, every shadow edge
    /// boiled, and it froze when the camera stopped.
    pub grid: [f32; 2],
}

/// The frame's fitted cascade set.
#[derive(Clone, Copy, Debug, Default)]
pub struct CsmFrame {
    /// The eye used for caster LOD, snapped together with the settled rings.
    pub caster_eye: Vec3f,
    pub cascades: [CsmCascade; CSM_CASCADES],
    /// False for the off-tier binding (fallback texture, `csm_vis` = 1).
    pub on: bool,
    /// True when the active binding contains settled static casters.
    pub settled: bool,
    /// The filter's rotation seed (`csm_p.z`): 0 is the stable pattern; a
    /// host averaging several recordings of a still view turns it per
    /// recording, so the penumbra's sampling noise averages out.
    pub seed: f32,
    /// How the tiles share the target.
    pub layout: CsmLayout,
    /// The play area's mover tile holds movers this frame; without any it
    /// is neither drawn nor read.
    pub movers: bool,
    /// The receivers' soft filter (`csm_pcss`): mode (0 the fixed 2.5 cm
    /// disk, 1 contact-hardening, 2 the same turning each frame for the
    /// temporal resolve), sun tangent, contact and widest penumbra (m).
    pub pcss: [f32; 4],
}

/// The eye and the frustum's corners: what a view's footprint in a tile is the hull of.
const VIEW_POINTS: usize = 9;

/// The camera slice the cascades cover: eye position plus the four far-plane
/// corners (unprojected clip corners at z = far, which both depth
/// conventions put at +w) and the four where the picture starts (clip z = 0:
/// on the same rays in perspective, a whole picture's width from the eye in
/// an orthographic view). `None` at the call site (XR — the runtime owns
/// the eye matrices) falls back to view-independent rings around the eye.
///
/// `focus_distance` is the look-at depth along the view axis (orbit zoom,
/// metres). When it is > 0, cascade 0 is fitted to a tight slab around that
/// plane so one shadow texel stays about one screen pixel as the camera
/// zooms. 0 keeps the village-scale `[0, range]` ladder (first-person walk,
/// XR rings).
#[derive(Clone, Copy, Debug)]
pub struct CsmView {
    pub cam: Vec3f,
    pub near_corners: [Vec3f; 4],
    pub far_corners: [Vec3f; 4],
    pub focus_distance: f32,
}

fn v3(x: f32, y: f32, z: f32) -> Vec3f {
    Vec3f { x, y, z }
}

/// Sphere center + radius for one frustum slice `[f0, f1]` (fractions of
/// the far corners): centroid of the 8 slice corners, radius to the
/// farthest. Rotation-invariant by construction (the slice is rigid), which
/// is the property the texel-snap needs.
fn slice_sphere(view: &CsmView, f0: f32, f1: f32) -> (Vec3f, f32) {
    let mut c = v3(0.0, 0.0, 0.0);
    let mut corners = [v3(0.0, 0.0, 0.0); 8];
    for (i, fc) in view.far_corners.iter().enumerate() {
        let d = *fc - view.cam;
        corners[i] = view.cam + d * f0;
        corners[i + 4] = view.cam + d * f1;
    }
    for p in &corners {
        c = c + *p;
    }
    c = c * (1.0 / 8.0);
    let mut r: f32 = 0.0;
    for p in &corners {
        r = r.max((*p - c).length());
    }
    (c, r)
}

/// View-axis far (camera → centre of the far plane). Focus depths are
/// measured along this axis (orbit `look.distance`), not along a corner ray.
fn view_far(view: &CsmView, scale: f32) -> f32 {
    let mut mid = v3(0.0, 0.0, 0.0);
    for fc in &view.far_corners {
        mid = mid + *fc;
    }
    mid = mid * 0.25;
    (mid - view.cam).length().max(scale)
}

/// Cascade-0 depth window around `focus`, as fractions of the far plane.
///
/// Slack is half the focus so a subject that fills the view stays inside
/// the tight cascade, with a 0.9 m floor at outdoor ranges, scaled down for
/// smaller scenes.
fn focus_window(focus: f32, far: f32, scale: f32) -> (f32, f32) {
    let slack = (focus * 0.5).max(0.9 * scale);
    let z0 = (focus - slack).max(0.05 * scale);
    let z1 = (focus + slack).min(far);
    ((z0 / far).clamp(0.0, 1.0), (z1 / far).clamp(0.0, 1.0))
}

/// The light basis (right, up, fwd) of a direction toward the sun: fwd is
/// the direction sunlight TRAVELS (away from the sun), the same frame
/// fit_sun_cam builds for the bake.
fn light_basis(sun_dir: Vec3f) -> (Vec3f, Vec3f, Vec3f) {
    let fwd = (sun_dir * -1.0).normalize();
    let up_hint = if fwd.y.abs() > 0.99 {
        v3(1.0, 0.0, 0.0)
    } else {
        v3(0.0, 1.0, 0.0)
    };
    let right = Vec3f::cross(up_hint, fwd).normalize();
    let up = Vec3f::cross(fwd, right);
    (right, up, fwd)
}

/// Fit one cascade around a sphere: ortho extents = radius, origin snapped
/// to the texel grid in the sun's frame, z reaching back to the scene
/// bounds toward the sun.
fn fit_cascade(
    center: Vec3f,
    radius: f32,
    sun_dir: Vec3f,
    scene_min: Vec3f,
    scene_max: Vec3f,
    scale: f32,
    res: f32,
) -> CsmCascade {
    let (right, up, fwd) = light_basis(sun_dir);
    // About one texel of pad so the PCF kernel never reads past the fitted
    // edge. The snap quantum must be the FINAL map texel (2*ex/res, pad
    // included) — snapping by any other stride leaves sub-texel phase
    // drift, exactly the shimmer the snap exists to kill.
    let (radius, ex) = cascade_extents(radius, scale, res);
    let texel = 2.0 * ex / res;
    // Texel snap: quantize the center's right/up coordinates to whole
    // texels of the world grid (column kr, row ku).
    let kr = (right.dot(center) / texel).floor();
    let ku = (up.dot(center) / texel).floor();
    let cr = kr * texel;
    let cu = ku * texel;
    let cf = fwd.dot(center);
    let c = right * cr + up * cu + fwd * cf;
    // z window: from the whole scene toward the sun (a caster far outside
    // the slice still shadows into it) to the slice's far side.
    let mut z_min = cf - radius;
    for i in 0..8 {
        let p = v3(
            if i & 1 == 0 { scene_min.x } else { scene_max.x },
            if i & 2 == 0 { scene_min.y } else { scene_max.y },
            if i & 4 == 0 { scene_min.z } else { scene_max.z },
        );
        z_min = z_min.min(fwd.dot(p));
    }
    // The sun-side end steps outward on a world grid of `scale` along the
    // sun, as the centre steps by texels: a scene bound that moves less than
    // a step (a struck prop meshed on its voxel grid, a piece in flight)
    // keeps every stored depth and its bias.
    let z0 = ((z_min - 0.5 * scale) / scale).floor() * scale;
    let z1 = cf + radius + 0.5 * scale;
    let zr = (z1 - z0).max(0.01 * scale);
    let bias_world = texel * 0.75 + 0.002 * scale;
    CsmCascade {
        rx: Vec4f {
            x: right.x / ex,
            y: right.y / ex,
            z: right.z / ex,
            w: -right.dot(c) / ex,
        },
        ry: Vec4f {
            x: up.x / ex,
            y: up.y / ex,
            z: up.z / ex,
            w: -up.dot(c) / ex,
        },
        rz: Vec4f {
            x: fwd.x / zr,
            y: fwd.y / zr,
            z: fwd.z / zr,
            // `z0` and `z1` already are absolute light-space world
            // coordinates. Subtracting the snapped cascade centre here as
            // well shifts the depth interval whenever the camera orbits;
            // casters then clip while receivers still address the tile.
            w: -z0 / zr,
        },
        texel_world: texel,
        bias01: bias_world / zr,
        z_per_world: 1.0 / zr,
        view_hull: [[0.0; 2]; VIEW_POINTS],
        view_hull_n: 0,
        view_planes: [Vec4f::default(); 5],
        floor: scene_min.y,
        // u = 0 is half a tile left of the snapped centre; v = 0 half a tile
        // above it (v runs down).
        grid: [
            (kr as f64 - res as f64 * 0.5).rem_euclid(CSM_CELL_PERIOD) as f32,
            (ku as f64 + res as f64 * 0.5).rem_euclid(CSM_CELL_PERIOD) as f32,
        ],
    }
}

/// Record the view frustum's footprint in cascade `c` (see
/// [`CsmCascade::view_hull`]): the convex hull of the eye and the frustum's
/// corners, projected along the sun into the tile's ndc. The frustum lies in
/// their convex hull, and an orthographic projection of a convex hull is the
/// hull of the projected points.
fn set_view_hull(c: &mut CsmCascade, view: &CsmView) {
    let mut pts = [[0.0f32; 2]; VIEW_POINTS];
    for (i, p) in std::iter::once(view.cam).chain(view.near_corners).chain(view.far_corners).enumerate() {
        let q = cascade_project(c, p);
        if !(q.x.is_finite() && q.y.is_finite()) {
            return;
        }
        pts[i] = [q.x, q.y];
    }
    // Monotone chain, counter-clockwise, collinear points dropped.
    pts.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    let cross = |o: [f32; 2], a: [f32; 2], b: [f32; 2]| (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
    let chain = |forward: bool| {
        let (mut out, mut n) = ([[0.0f32; 2]; VIEW_POINTS], 0usize);
        for k in 0..VIEW_POINTS {
            let p = pts[if forward { k } else { VIEW_POINTS - 1 - k }];
            while n >= 2 && cross(out[n - 2], out[n - 1], p) <= 0.0 {
                n -= 1;
            }
            out[n] = p;
            n += 1;
        }
        (out, n)
    };
    let ((lower, nl), (upper, nu)) = (chain(true), chain(false));
    let (mut hull, mut n) = ([[0.0f32; 2]; 2 * VIEW_POINTS], 0usize);
    for p in lower[..nl - 1].iter().chain(&upper[..nu - 1]) {
        hull[n] = *p;
        n += 1;
    }
    if !(3..=VIEW_POINTS).contains(&n) {
        return;
    }
    let hull = &hull[..n];
    for (i, p) in hull.iter().enumerate() {
        c.view_hull[i] = *p;
    }
    c.view_hull_n = hull.len() as u8;
    // The corners go (-,-) (+,-) (-,+) (+,+): the sides run around them.
    let (near, far) = (view.near_corners, view.far_corners);
    let mid = (far[0] + far[1] + far[2] + far[3]) * 0.25;
    let plane = |a: Vec3f, b: Vec3f, on: Vec3f, inside: Vec3f| {
        let n = Vec3f::cross(a, b).normalize();
        let n = if n.dot(inside - on) > 0.0 { n * -1.0 } else { n };
        Vec4f { x: n.x, y: n.y, z: n.z, w: -n.dot(on) }
    };
    let side = |i: usize, j: usize| plane(far[i] - near[i], far[j] - near[i], near[i], mid);
    c.view_planes = [side(0, 1), side(1, 3), side(3, 2), side(2, 0), plane(far[1] - far[0], far[2] - far[0], far[0], near[0])];
}

/// Shadow-map texels a receiver's filter can reach from its own position:
/// the soft kernel's disk (up to 3 texels) and its bilinear footprint, the
/// normal offset (up to 2.5 texels), with room to spare.
const VIEW_HULL_MARGIN_TEXELS: f32 = 16.0;

/// Can a caster with this world AABB put depth where a receiver on screen
/// reads cascade `c`? A shadow falls along the sun, so caster and receiver
/// share their light-space footprint (ndc x, y); every receiver on screen
/// lies in the view frustum, whose footprint is `view_hull`. Separating
/// axes between the caster's footprint rectangle and the hull grown by the
/// filter margin: false only when one separates them, so the cascade drops
/// casters behind and beside the camera and keeps every texel a visible
/// pixel samples exactly as before.
pub fn cascade_sees(c: &CsmCascade, min: Vec3f, max: Vec3f) -> bool {
    let n = c.view_hull_n as usize;
    if n < 3 {
        return true;
    }
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    let span = |r: Vec4f| {
        let at = r.x * center.x + r.y * center.y + r.z * center.z + r.w;
        let ext = r.x.abs() * half.x + r.y.abs() * half.y + r.z.abs() * half.z;
        (at, ext)
    };
    let ((cx, ex), (cy, ey)) = (span(c.rx), span(c.ry));
    // One texel of the tile in ndc (rx's xyz is the light axis / extent).
    let texel = c.texel_world * (c.rx.x * c.rx.x + c.rx.y * c.rx.y + c.rx.z * c.rx.z).sqrt();
    let m = VIEW_HULL_MARGIN_TEXELS * texel;
    if !(m.is_finite() && cx.is_finite() && cy.is_finite() && ex.is_finite() && ey.is_finite()) {
        return true;
    }
    let hull = &c.view_hull[..n];
    let (mut hx0, mut hx1, mut hy0, mut hy1) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    for p in hull {
        hx0 = hx0.min(p[0]);
        hx1 = hx1.max(p[0]);
        hy0 = hy0.min(p[1]);
        hy1 = hy1.max(p[1]);
    }
    if cx - ex > hx1 + m || cx + ex < hx0 - m || cy - ey > hy1 + m || cy + ey < hy0 - m {
        return false;
    }
    for i in 0..n {
        let (a, b) = (hull[i], hull[(i + 1) % n]);
        // Outward normal of a counter-clockwise edge.
        let (nx, ny) = (b[1] - a[1], a[0] - b[0]);
        let len = (nx * nx + ny * ny).sqrt();
        if len <= 0.0 {
            continue;
        }
        let (nx, ny) = (nx / len, ny / len);
        let rect_min = cx * nx + cy * ny - (ex * nx.abs() + ey * ny.abs());
        if rect_min > a[0] * nx + a[1] * ny + m {
            return false;
        }
    }
    true
}

/// Can a caster with this world AABB shadow anything on screen? Tighter than
/// [`cascade_sees`], which takes the sun's whole line through the caster: a
/// shadow only runs away from the sun and ends at the scene's floor, so the
/// volume it can reach is the box swept along the light down to there. False
/// when one plane of the view has that whole volume outside it, with the
/// receivers' filter reach to spare. No view culls nothing.
pub fn cascade_shadow_in_view(c: &CsmCascade, min: Vec3f, max: Vec3f) -> bool {
    let light = v3(c.rz.x, c.rz.y, c.rz.z).normalize();
    if c.view_hull_n < 3 || light.y >= 0.0 {
        return true;
    }
    let m = VIEW_HULL_MARGIN_TEXELS * c.texel_world;
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    // Every corner lands at or below the floor once the top ones do.
    let end = center + light * ((max.y - c.floor + m) / -light.y).max(0.0);
    let distance = |p: Vec4f, at: Vec3f| p.x * at.x + p.y * at.y + p.z * at.z + p.w - (p.x.abs() * half.x + p.y.abs() * half.y + p.z.abs() * half.z);
    c.view_planes.iter().all(|p| distance(*p, center) <= m || distance(*p, end) <= m)
}

/// Fit the frame's cascades. `range` is the detail range (the third
/// cascade ends near it); the far cascade reaches `range * FAR_REACH`.
/// `res` is one cascade's edge in texels.
///
/// With a view: slices of the camera frustum. Without one (XR — the eye
/// matrices belong to the runtime): view-independent rings around `eye`,
/// radii proportional to the same split ladder, so a headset still gets
/// nested cascades that follow the player.
///
/// `sun_dir` points toward the sun; this snaps it ([`cascade_light_dir`]).
pub fn fit_cascades(
    view: Option<&CsmView>,
    eye: Vec3f,
    sun_dir: Vec3f,
    scene_min: Vec3f,
    scene_max: Vec3f,
    range: f32,
    res: f32,
) -> CsmFrame {
    fit_cascades_reach(view, eye, quantize_sun(sun_dir), scene_min, scene_max, range, 0.0, res)
}

/// [`fit_cascades`] with the FAR cascade stretched to `far_reach` metres
/// (0 or anything shorter than `range * FAR_REACH` = the default). The three
/// detail cascades keep their ladder; only the last tile reaches further —
/// what a city skyline needs, where towers kilometres away should still
/// stand in their own shadows. `sun_dir` is the light basis's direction as
/// given: a key's comes from [`cascade_light_dir`].
#[allow(clippy::too_many_arguments)]
pub fn fit_cascades_reach(
    view: Option<&CsmView>,
    eye: Vec3f,
    sun_dir: Vec3f,
    scene_min: Vec3f,
    scene_max: Vec3f,
    range: f32,
    far_reach: f32,
    res: f32,
) -> CsmFrame {
    let mut frame = CsmFrame { caster_eye: eye, ..Default::default() };
    let scale = range_scale(range);
    let base = range * FAR_REACH;
    let reach = if far_reach.is_finite() { far_reach.max(base) } else { base };
    let mut splits = split_fractions(base);
    if view.is_some() && reach > base {
        for f in splits.iter_mut().take(CSM_CASCADES - 1) { *f *= base / reach; }
        splits[CSM_CASCADES - 1] = 1.0;
    }
    // The slice's corner rays are scaled so fractions measure `reach`
    // rather than the projection's own far plane.
    let corner_scale = |view: &CsmView, d: f32| {
        let mut m = 0.0f32;
        for fc in &view.far_corners {
            m = m.max((*fc - view.cam).length());
        }
        (d / m.max(scale)).min(1.0)
    };
    match view {
        Some(view) if view.focus_distance > 0.0 => {
            // Pixel-stable orbit: cascade 0 is a tight slab around the
            // look-at so its texel footprint tracks the screen as the
            // camera zooms. Cascade 1 is a 2x nest; cascade 2 keeps the
            // configured reach for ground that is still in frame and the
            // far cascade the extended one.
            let far = view_far(view, scale);
            let (lo, hi) = focus_window(view.focus_distance, far, scale);
            let mid = (lo + hi) * 0.5;
            let half = (hi - lo) * 0.5;
            let windows = [
                (lo, hi),
                ((mid - 2.0 * half).max(0.0), (mid + 2.0 * half).min(1.0)),
                (0.0, corner_scale(view, range)),
                (0.0, corner_scale(view, reach)),
            ];
            for (i, (f0, f1)) in windows.iter().enumerate() {
                let (c, r) = slice_sphere(view, *f0, *f1);
                frame.cascades[i] = fit_cascade(c, r, sun_dir, scene_min, scene_max, scale, res);
                set_view_hull(&mut frame.cascades[i], view);
            }
        }
        Some(view) => {
            // Split distances are anchored to `reach`, then clamped to the
            // view's own far plane (a short far plane collapses the outer
            // cascades rather than compressing the near ladder).
            let mut f0 = 0.0;
            for (i, f1) in splits.iter().enumerate() {
                let (a, b) = (corner_scale(view, f0 * reach), corner_scale(view, f1 * reach));
                let (c, r) = slice_sphere(view, a, b);
                frame.cascades[i] = fit_cascade(c, r, sun_dir, scene_min, scene_max, scale, res);
                set_view_hull(&mut frame.cascades[i], view);
                f0 = *f1;
            }
        }
        None => {
            for (i, f1) in splits.iter().enumerate() {
                let diameter = if i == CSM_CASCADES - 1 { reach } else { base * f1 };
                frame.cascades[i] = fit_cascade(eye, diameter * 0.5, sun_dir, scene_min, scene_max, scale, res);
            }
        }
    }
    frame
}

/// Tighten the near cascade to a region that holds what matters up close (a work surface, a
/// table): cascade 0 becomes the region's bounding sphere when that is smaller than the slice or
/// ring it had, so its texels shrink with it. Receivers outside it read the next cascade, as they
/// would past cascade 0's edge anyway. Its constant depth bias shrinks with its texel (it is 2 mm
/// at outdoor ranges): millimetre parts lying on the surface keep their contact shadows.
/// `sun_dir` is the light basis's direction as given, the one the other cascades took.
#[allow(clippy::too_many_arguments)]
pub fn fit_near(frame: &mut CsmFrame, view: Option<&CsmView>, near_min: Vec3f, near_max: Vec3f, sun_dir: Vec3f, scene_min: Vec3f, scene_max: Vec3f, range: f32, res: f32) {
    let center = (near_min + near_max) * 0.5;
    let radius = (near_max - near_min).length() * 0.5;
    let now = &frame.cascades[0];
    let now_half = 1.0 / v3(now.rx.x, now.rx.y, now.rx.z).length().max(1e-12);
    if !(radius > 0.0 && radius * (1.0 + 2.0 / res) < now_half) {
        return;
    }
    let scale = range_scale(range);
    let mut c = fit_cascade(center, radius, sun_dir, scene_min, scene_max, scale, res);
    let bias_world = c.texel_world * 0.75 + (c.texel_world * 4.0).min(0.002 * scale);
    c.bias01 = bias_world * c.z_per_world;
    if let Some(view) = view {
        set_view_hull(&mut c, view);
    }
    frame.cascades[0] = c;
}

/// The share of its tile's half extent the play area (and the movers'
/// union) fills: no receiver inside reads a cross-fade band (0.93 on the
/// soft path, 0.9 on the fast one), and [`cascade_holds_shadow`]'s core is
/// the same.
const PLAY_AREA_CORE: f32 = 0.9;

/// Light-space span (min, max) of an AABB along a basis axis.
fn axis_span(axis: Vec3f, min: Vec3f, max: Vec3f) -> (f32, f32) {
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    let at = axis.dot(center);
    let ext = axis.x.abs() * half.x + axis.y.abs() * half.y + axis.z.abs() * half.z;
    (at - ext, at + ext)
}

/// The play area's shape along the sun (`sun_dir` toward it, as the
/// cascades take it): its footprint's extent along the light basis's right
/// against its up. A half of the target pays for halving the other tiles
/// only where it more than doubles the texels on the area.
pub fn play_area_aspect(min: Vec3f, max: Vec3f, sun_dir: Vec3f) -> PlayAreaAspect {
    let (right, up, _) = light_basis(sun_dir);
    let (r0, r1) = axis_span(right, min, max);
    let (u0, u1) = axis_span(up, min, max);
    let (w, h) = (r1 - r0, u1 - u0);
    if w > h * std::f32::consts::SQRT_2 {
        PlayAreaAspect::Wide
    } else if h > w * std::f32::consts::SQRT_2 {
        PlayAreaAspect::Tall
    } else {
        PlayAreaAspect::Square
    }
}

/// A cascade over the light-space rectangle `r` x `u` (right, up) in a tile
/// of `w` x `h` texels: square world texels, the larger of the two the
/// rectangle needs to fill [`PLAY_AREA_CORE`] with texels to spare, the
/// centre snapped to whole texels of the world grid (the texels stay put as
/// the rectangle moves), depth from `z.0` (toward the sun) to `z.1`.
#[allow(clippy::too_many_arguments)]
fn fit_rect(basis: (Vec3f, Vec3f, Vec3f), r: (f32, f32), u: (f32, f32), w: u32, h: u32, z: (f32, f32), floor: f32, scale: f32) -> CsmCascade {
    let (right, up, fwd) = basis;
    let (wf, hf) = (w.max(8) as f32, h.max(8) as f32);
    let texel = ((r.1 - r.0) / PLAY_AREA_CORE / (wf - 4.0))
        .max((u.1 - u.0) / PLAY_AREA_CORE / (hf - 4.0))
        .max(1.0e-4 * scale);
    let (ex, ey) = (texel * wf * 0.5, texel * hf * 0.5);
    let kr = ((r.0 + r.1) * 0.5 / texel).floor();
    let ku = ((u.0 + u.1) * 0.5 / texel).floor();
    // The sun-side end on the world grid of `scale`, as fit_cascade does.
    let z0 = ((z.0 - 0.5 * scale) / scale).floor() * scale;
    let zr = (z.1 + 0.5 * scale - z0).max(0.01 * scale);
    let row = |axis: Vec3f, extent: f32, at: f32| Vec4f { x: axis.x / extent, y: axis.y / extent, z: axis.z / extent, w: -at / extent };
    CsmCascade {
        rx: row(right, ex, kr * texel),
        ry: row(up, ey, ku * texel),
        rz: row(fwd, zr, z0),
        texel_world: texel,
        bias01: (texel * 0.75 + (texel * 4.0).min(0.002 * scale)) / zr,
        z_per_world: 1.0 / zr,
        floor,
        grid: [
            (kr as f64 - wf as f64 * 0.5).rem_euclid(CSM_CELL_PERIOD) as f32,
            (ku as f64 + hf as f64 * 0.5).rem_euclid(CSM_CELL_PERIOD) as f32,
        ],
        ..Default::default()
    }
}

/// Fit a settled world's cascades ([`CsmLayout::PlayArea`]). Tile 0 holds
/// the static play area `area` whole, inside its unblended core and free of
/// the camera, so it stays drawn while the sun and the world stand still.
/// Tile 1 holds the movers whose light-space footprint meets tile 0's (the
/// others shadow only the rings, which draw every mover), a square on the
/// radius ladder around them; with none, [`CsmFrame::movers`] is false and
/// no receiver reads it. Tiles 2 and 3 are the inner and far rings around
/// `eye` snapped to settled cells. `movers` are world AABBs; `sun_dir` is
/// the light basis's direction as given ([`cascade_light_dir`]).
#[allow(clippy::too_many_arguments)]
pub fn fit_play_area_frame(
    area: (Vec3f, Vec3f),
    movers: &[(Vec3f, Vec3f)],
    eye: Vec3f,
    sun_dir: Vec3f,
    scene_min: Vec3f,
    scene_max: Vec3f,
    range: f32,
    far_reach: f32,
    res: usize,
) -> CsmFrame {
    let scale = range_scale(range);
    let lo = v3(area.0.x.min(area.1.x), area.0.y.min(area.1.y), area.0.z.min(area.1.z));
    let hi = v3(area.0.x.max(area.1.x), area.0.y.max(area.1.y), area.0.z.max(area.1.z));
    // The area's casters are part of the scene every depth window reaches back to.
    let scene_min = v3(scene_min.x.min(lo.x), scene_min.y.min(lo.y), scene_min.z.min(lo.z));
    let scene_max = v3(scene_max.x.max(hi.x), scene_max.y.max(hi.y), scene_max.z.max(hi.z));
    let layout = CsmLayout::PlayArea(play_area_aspect(lo, hi, sun_dir));
    let basis = light_basis(sun_dir);
    let (right, up, fwd) = basis;
    let (toward_sun, scene_far) = axis_span(fwd, scene_min, scene_max);
    let texels = |i: usize| {
        let [_, _, w, h] = csm_tile_pixels(layout, i, res);
        (w, h)
    };
    let mut frame = CsmFrame { layout, ..Default::default() };
    let (w, h) = texels(0);
    frame.cascades[0] = fit_rect(basis, axis_span(right, lo, hi), axis_span(up, lo, hi), w, h, (toward_sun, axis_span(fwd, lo, hi).1), scene_min.y, scale);
    let tile0 = frame.cascades[0];
    let meets = |a: Vec3f, b: Vec3f| {
        let span = |row: Vec4f| {
            let (s0, s1) = axis_span(v3(row.x, row.y, row.z), a, b);
            (s0 + row.w, s1 + row.w)
        };
        let ((x0, x1), (y0, y1)) = (span(tile0.rx), span(tile0.ry));
        x0 <= 1.0 && x1 >= -1.0 && y0 <= 1.0 && y1 >= -1.0
    };
    // In light-space xy only: a mover above the world's highest static
    // still shadows the area, and the mover tile's window reaches up to it.
    let mut union: Option<((f32, f32), (f32, f32), f32)> = None;
    for &(a, b) in movers.iter().filter(|(a, b)| meets(*a, *b)) {
        let (r, u, z) = (axis_span(right, a, b), axis_span(up, a, b), axis_span(fwd, a, b).0);
        union = Some(match union {
            None => (r, u, z),
            Some((r0, u0, z0)) => ((r0.0.min(r.0), r0.1.max(r.1)), (u0.0.min(u.0), u0.1.max(u.1)), z0.min(z)),
        });
    }
    match union {
        Some((r, u, z)) => {
            // Movers walking about keep the tile's texel size (the radius
            // ladder) and its world grid (the snap): their edges hold still.
            let half = quantize_radius(((r.1 - r.0).max(u.1 - u.0) * 0.5).max(0.5 * scale));
            let (cr, cu) = ((r.0 + r.1) * 0.5, (u.0 + u.1) * 0.5);
            let (w, h) = texels(1);
            frame.cascades[1] = fit_rect(basis, (cr - half, cr + half), (cu - half, cu + half), w, h, (toward_sun.min(z), scene_far), scene_min.y, scale);
            frame.movers = true;
        }
        // Every receiver's depth falls before the window: nothing reads it.
        None => frame.cascades[1].rz.w = -1.0,
    }
    let (_, ring_eye) = cascade_camera(None, eye, Some(settled_cell(range, res as f32)));
    frame.caster_eye = ring_eye;
    let base = range * FAR_REACH;
    let reach = if far_reach.is_finite() { far_reach.max(base) } else { base };
    let splits = split_fractions(base);
    for (i, f) in splits.iter().enumerate().skip(2) {
        let diameter = if i == CSM_CASCADES - 1 { reach } else { base * f };
        frame.cascades[i] = fit_cascade(ring_eye, diameter * 0.5, sun_dir, scene_min, scene_max, scale, texels(i).0 as f32);
    }
    frame
}

/// The clip-space z window the cascade tiles render into:
/// `z_clip = z01 * scale + offset` (the top sixteenth of the depth range).
pub const CSM_DEPTH_WINDOW: (f32, f32) = (1.0 / 16.0, 15.0 / 16.0);

/// The light-space bounds of a world AABB, in tile NDC and cascade depth.
pub(crate) fn cascade_bounds(c: &CsmCascade, min: Vec3f, max: Vec3f) -> (Vec3f, Vec3f) {
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    let span = |r: Vec4f| {
        let at = r.x * center.x + r.y * center.y + r.z * center.z + r.w;
        let ext = r.x.abs() * half.x + r.y.abs() * half.y + r.z.abs() * half.z;
        (at - ext, at + ext)
    };
    let (x0, x1) = span(c.rx);
    let (y0, y1) = span(c.ry);
    let (z0, z1) = span(c.rz);
    (v3(x0, y0, z0), v3(x1, y1, z1))
}

/// Can a caster with this world AABB put depth into cascade `c`'s tile?
/// Its light-space box must overlap the tile's square and reach the z
/// window: a caster farther from the sun than the slice cannot shadow it,
/// and one outside the square projects outside the tile (ortho along z).
pub fn cascade_overlaps(c: &CsmCascade, min: Vec3f, max: Vec3f) -> bool {
    let (a, b) = cascade_bounds(c, min, max);
    a.x <= 1.0 && b.x >= -1.0 && a.y <= 1.0 && b.y >= -1.0 && a.z <= 1.0 && b.z >= 0.0
}

/// A thin caster still matters whenever it covers even one depth texel.
/// Test the actual tile dimensions, including rectangular play areas.
pub(crate) fn cascade_samples(c: &CsmCascade, min: Vec3f, max: Vec3f, tile: [u32; 4]) -> bool {
    let (a, b) = cascade_bounds(c, min, max);
    a.x <= 1.0 && b.x >= -1.0 && a.y <= 1.0 && b.y >= -1.0 && a.z <= 1.0 && b.z >= 0.0
        && crate::renderer::hits_sample(a.x, b.x, tile[2] as f32)
        && crate::renderer::hits_sample(a.y, b.y, tile[3] as f32)
}

/// Does a caster with this world AABB project wholly inside cascade `c`'s
/// tile (light-space XY within the square)? Then none of its fragments can
/// land in a neighbour tile, and it needs no per-fragment tile clip.
pub fn cascade_contains_xy(c: &CsmCascade, min: Vec3f, max: Vec3f) -> bool {
    let (a, b) = cascade_bounds(c, min, max);
    a.x >= -1.0 && b.x <= 1.0 && a.y >= -1.0 && b.y <= 1.0
}

/// Does cascade `c` alone serve every receiver a caster in `min..max` can
/// shadow? Receivers read the tightest cascade that holds them and
/// cross-fade into the next one only in the outer band (|ndc| > 0.9 for
/// the fast path, 0.93 for the soft one). A shadow lies at the caster's own
/// light-space XY, farther along the sun, so when the caster's XY is inside
/// that unblended core and its depth pushed `reach` metres down the light
/// stays in the z window, no receiver of its shadow reads a coarser
/// cascade and the coarser tiles need not draw it. The reach is the length
/// of the shadow the box casts onto ground `drop` metres below its base:
/// (height + drop) / sin(sun elevation) at the true elevation. (It was
/// capped at a 6 degree sun: below that a held caster's shadow ran past the
/// finer tile's depth window into a coarser one that no longer drew it, and
/// the tail ended in a straight cut across the ground.)
pub fn cascade_holds_shadow(c: &CsmCascade, min: Vec3f, max: Vec3f, drop: f32) -> bool {
    const CORE: f32 = 0.9;
    let (a, b) = cascade_bounds(c, min, max);
    let dir = v3(c.rz.x, c.rz.y, c.rz.z);
    let sin_elev = (dir.y.abs() / dir.length().max(1e-6)).max(1e-3);
    let reach = (max.y - min.y + drop) / sin_elev;
    a.x >= -CORE && b.x <= CORE && a.y >= -CORE && b.y <= CORE && a.z >= 0.0 && b.z + reach * c.z_per_world <= 1.0
}

/// Project a world point through a cascade: (ndc_x, ndc_y, z01).
pub fn cascade_project(c: &CsmCascade, p: Vec3f) -> Vec3f {
    v3(
        c.rx.x * p.x + c.rx.y * p.y + c.rx.z * p.z + c.rx.w,
        c.ry.x * p.x + c.ry.y * p.y + c.ry.z * p.z + c.ry.w,
        c.rz.x * p.x + c.rz.y * p.y + c.rz.z * p.z + c.rz.w,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascades_need_float_colour_targets() {
        assert!(!csm_available(false));
        assert!(csm_available(true));
    }

    fn test_view() -> CsmView {
        // A camera at y=1.7 looking down +z with a ~60 degree fov, far 100.
        let cam = v3(3.0, 1.7, -5.0);
        CsmView {
            cam,
            near_corners: [
                cam + v3(-0.58, -0.4, 1.0),
                cam + v3(0.58, -0.4, 1.0),
                cam + v3(-0.58, 0.4, 1.0),
                cam + v3(0.58, 0.4, 1.0),
            ],
            far_corners: [
                cam + v3(-58.0, -40.0, 100.0),
                cam + v3(58.0, -40.0, 100.0),
                cam + v3(-58.0, 40.0, 100.0),
                cam + v3(58.0, 40.0, 100.0),
            ],
            focus_distance: 0.0,
        }
    }

    fn sun() -> Vec3f {
        v3(0.55, 0.62, 0.56).normalize()
    }

    /// A caster behind the camera, whose shadow runs away from the view, is
    /// dropped from every cascade; one in view, and one outside the view
    /// whose shadow falls into it (toward the sun from a visible point),
    /// are kept in every cascade that holds them.
    #[test]
    fn casters_whose_shadow_no_one_sees_are_dropped() {
        let view = test_view();
        let frame = fit_cascades(Some(&view), view.cam, sun(), v3(-400.0, -2.0, -400.0), v3(400.0, 40.0, 400.0), 80.0, 2048.0);
        let boxed = |p: Vec3f| (p - v3(0.5, 0.5, 0.5), p + v3(0.5, 0.5, 0.5));
        let behind = boxed(view.cam + v3(0.0, 0.0, -40.0));
        let visible = view.cam + v3(0.0, -1.2, 20.0);
        let in_view = boxed(visible);
        let toward_sun = boxed(visible + sun() * 30.0);
        for (i, c) in frame.cascades.iter().enumerate() {
            assert!(c.view_hull_n >= 3, "a view gives every cascade its footprint");
            assert!(!cascade_sees(c, behind.0, behind.1), "cascade {i}: the caster behind the camera shadows nothing in view");
            assert!(cascade_sees(c, in_view.0, in_view.1), "cascade {i}: the caster in view must stay");
            assert!(cascade_sees(c, toward_sun.0, toward_sun.1), "cascade {i}: the caster casting into view must stay");
        }
        // No view (XR rings): nothing is dropped.
        let rings = fit_cascades(None, view.cam, sun(), v3(-400.0, -2.0, -400.0), v3(400.0, 40.0, 400.0), 80.0, 2048.0);
        assert!(rings.cascades.iter().all(|c| cascade_sees(c, behind.0, behind.1)));
    }

    /// A shadow counts from the caster down to the scene's floor. [`cascade_sees`]
    /// keeps both dropped casters here, since the sun's line through each crosses
    /// the view: on the sun's side of the caster, and below the floor.
    #[test]
    fn a_shadow_counts_from_the_caster_to_the_floor() {
        let view = test_view();
        let fit = |floor: f32| fit_cascades(Some(&view), view.cam, sun(), v3(-400.0, view.cam.y + floor, -400.0), v3(400.0, 40.0, 400.0), 80.0, 2048.0).cascades[0];
        let boxed = |p: Vec3f| (p - v3(0.2, 0.2, 0.2), p + v3(0.2, 0.2, 0.2));
        let in_view = |c: &CsmCascade, b: (Vec3f, Vec3f)| cascade_shadow_in_view(c, b.0, b.1);

        // Out of view toward the sun, its shadow on the floor in view: it stays.
        let (high, low) = (fit(-30.0), fit(-1.0));
        let on_floor = view.cam + v3(0.0, -1.0, 20.0);
        assert!(in_view(&low, boxed(on_floor)), "a caster in view stays");
        assert!(in_view(&low, boxed(on_floor + sun() * 30.0)), "a caster out of view shadowing into it stays");

        // The view is on its sun side, its shadow runs the other way.
        let away = boxed(view.cam + v3(0.0, -1.2, 20.0) - sun() * 30.0);
        assert!(cascade_sees(&high, away.0, away.1));
        assert!(!in_view(&high, away), "the view lies toward the sun from this caster");

        // Its shadow's line enters the view only below the floor.
        let below = view.cam + v3(10.6, -6.0, 20.0);
        let beside = boxed(below + sun() * (5.8 / sun().y));
        assert!(cascade_sees(&low, beside.0, beside.1));
        assert!(!in_view(&low, beside), "this shadow ends on the floor beside the view");
        assert!(in_view(&fit(-10.0), beside), "with the floor lower the same shadow reaches the view");

        // No view (XR rings): nothing is dropped.
        let rings = fit_cascades(None, view.cam, sun(), v3(-400.0, -2.0, -400.0), v3(400.0, 40.0, 400.0), 80.0, 2048.0);
        assert!(rings.cascades.iter().all(|c| cascade_shadow_in_view(c, away.0, away.1)));
    }

    /// An orthographic view is as wide at the eye as at the far plane: a shadow
    /// falling in its corner, near the eye and far from the eye's rays to the far
    /// corners, keeps its caster.
    #[test]
    fn an_orthographic_views_corner_keeps_its_caster() {
        let cam = v3(0.0, 40.0, -40.0);
        let side = |z: f32| [v3(-30.0, -20.0, z), v3(30.0, -20.0, z), v3(-30.0, 20.0, z), v3(30.0, 20.0, z)].map(|p| cam + p);
        let view = CsmView { cam, near_corners: side(1.0), far_corners: side(100.0), focus_distance: 0.0 };
        let frame = fit_cascades(Some(&view), cam, sun(), v3(-400.0, -2.0, -400.0), v3(400.0, 60.0, 400.0), 80.0, 2048.0);
        let at = cam + v3(28.0, -18.0, 5.0) + sun() * 10.0;
        let (lo, hi) = (at - v3(0.2, 0.2, 0.2), at + v3(0.2, 0.2, 0.2));
        for (i, c) in frame.cascades.iter().enumerate() {
            assert!(cascade_sees(c, lo, hi), "cascade {i}: its footprint holds the corner");
            assert!(cascade_shadow_in_view(c, lo, hi), "cascade {i}: the corner is in view");
        }
    }

    /// The fitted z interval is expressed in absolute light-space world
    /// coordinates. Projecting it must therefore subtract `z0` exactly
    /// once; coupling the offset to the cascade centre makes the interval
    /// slide as an orbit camera rotates and eventually clips whole casters.
    #[test]
    fn z_row_maps_the_absolute_fitted_interval() {
        let center = v3(37.0, 4.0, -23.0);
        let radius = 7.0;
        let scene_min = v3(-60.0, -2.0, -60.0);
        let scene_max = v3(60.0, 35.0, 60.0);
        let sun_dir = sun();
        let c = fit_cascade(
            center,
            radius,
            sun_dir,
            scene_min,
            scene_max,
            1.0,
            2048.0,
        );
        let fwd = (sun_dir * -1.0).normalize();
        let cf = fwd.dot(center);
        let radius = quantize_radius(radius);
        let mut z_min = cf - radius;
        for i in 0..8 {
            let p = v3(
                if i & 1 == 0 { scene_min.x } else { scene_max.x },
                if i & 2 == 0 { scene_min.y } else { scene_max.y },
                if i & 4 == 0 { scene_min.z } else { scene_max.z },
            );
            z_min = z_min.min(fwd.dot(p));
        }
        let z0 = (z_min - 0.5).floor();
        let z1 = cf + radius + 0.5;
        let expected = (cf - z0) / (z1 - z0);
        let actual = cascade_project(&c, center).z;
        assert!(
            (actual - expected).abs() < 1.0e-6,
            "cascade z offset moved with its centre: actual {actual}, expected {expected}"
        );
    }

    /// A struck prop meshed on its voxel grid grows its bound by part of a
    /// cell. Every other shadow in the scene must keep its depths: the
    /// sun-side end of the z window moves only when the scene's bound
    /// crosses a step of the grid.
    #[test]
    fn a_bound_moving_inside_one_step_keeps_the_depth_window() {
        // Sunlight travels along (0, -0.6, -0.8): the sun-most corner is the
        // scene's top at its +z side, -0.6 * top - 8 along the sun.
        let sun_dir = v3(0.0, 0.6, 0.8);
        let fit = |top: f32| {
            let c = fit_cascade(v3(0.0, 1.0, 0.0), 3.0, sun_dir, v3(-10.0, 0.0, -10.0), v3(10.0, top, 10.0), 1.0, 2048.0);
            [c.rz.x, c.rz.y, c.rz.z, c.rz.w, c.bias01, c.z_per_world].map(f32::to_bits)
        };
        assert_eq!(fit(5.04), fit(5.0), "4 cm of height moves the sun-most corner 2.4 cm, inside one step");
        assert_ne!(fit(7.0), fit(5.0), "2 m of height moves it 1.2 m, past a step");
    }

    /// The one shared csm_vis (shaders/csm.rs, spread by every lit family)
    /// must fall through when a point is outside a cascade's DEPTH interval,
    /// not merely its xy square. Sampling a cleared tile with ref01 > 1
    /// paints the uncovered footprint solid black—the 90-degree-orbit
    /// cascade hole.
    #[test]
    fn shader_selection_requires_full_xyz_coverage() {
        let src = crate::shaders::SHADER_SOURCE;
        assert_eq!(src.matches("csm_vis: fn").count(), 1, "one shared receive path");
        assert_eq!(src.matches("..mod.draw.SunCascades").count(), 5, "every lit family, including water, spreads it");
        assert_eq!(src.matches("self.csm_vis_fast(p, vec3(0.0, 1.0, 0.0), max(l.y, 0.0))").count(), 2, "sea and Sierra");
        assert_eq!(
            src.matches("q.z < 0.0 || q.z > 1.0").count(),
            1,
            "the one coverage test must reject uncovered z"
        );
        // The search keeps the first cascade whose full-XYZ test passes
        // (a for loop since 08c2d52fc; the while form found none on Metal).
        assert!(src.contains("self.csm_inside(qc, 0.99) > 0.5"), "selection walks the cascades by full XYZ coverage");
    }

    /// Every slice corner must land inside its cascade's ndc square and z
    /// window — a slice the cascade does not cover shows as a hole in the
    /// shadows at that distance.
    #[test]
    fn each_cascade_contains_its_frustum_slice() {
        let view = test_view();
        let frame = fit_cascades(
            Some(&view),
            view.cam,
            sun(),
            v3(-60.0, 0.0, -60.0),
            v3(60.0, 12.0, 60.0),
            80.0,
            2048.0,
        );
        let reach = 80.0 * FAR_REACH;
        let far = view
            .far_corners
            .iter()
            .map(|fc| (*fc - view.cam).length())
            .fold(1.0f32, f32::max);
        let mut f0 = 0.0;
        for (i, f1) in split_fractions(reach).iter().enumerate() {
            for fc in &view.far_corners {
                let d = *fc - view.cam;
                for f in [f0, *f1] {
                    let p = view.cam + d * (f * reach / far).min(1.0);
                    let n = cascade_project(&frame.cascades[i], p);
                    assert!(
                        n.x.abs() <= 1.0 && n.y.abs() <= 1.0,
                        "cascade {i} misses slice corner: {n:?}"
                    );
                    assert!(
                        (-0.01..=1.01).contains(&n.z),
                        "cascade {i} z window misses slice corner: {n:?}"
                    );
                }
            }
            f0 = *f1;
        }
    }

    /// Texel snapping's real guarantee: as the camera translates, a FIXED
    /// world point's position on the shadow map moves by WHOLE texels only
    /// (the map's world-space grid phase never drifts) — sub-texel phase
    /// drift is what re-rasterizes every edge each frame and makes them
    /// crawl. The origin itself may legitimately step, so comparing rows
    /// directly over-asserts. And the receiver filter's world texel (the
    /// cell `csm_sample` hashes its disk rotation from) stays the point's
    /// own: keyed to the tile, every snap re-dealt the penumbra's noise.
    #[test]
    fn texel_snap_keeps_the_grid_phase_through_camera_motion() {
        let view = test_view();
        let fit = |cam_off: Vec3f| {
            let moved = CsmView {
                cam: view.cam + cam_off,
                near_corners: view.near_corners.map(|p| p + cam_off),
                far_corners: [
                    view.far_corners[0] + cam_off,
                    view.far_corners[1] + cam_off,
                    view.far_corners[2] + cam_off,
                    view.far_corners[3] + cam_off,
                ],
                focus_distance: 0.0,
            };
            fit_cascades(
                Some(&moved),
                moved.cam,
                sun(),
                v3(-60.0, 0.0, -60.0),
                v3(60.0, 12.0, 60.0),
                80.0,
                2048.0,
            )
        };
        let res = 2048.0;
        let probe = v3(1.2, 0.3, 4.5);
        let a = fit(v3(0.0, 0.0, 0.0));
        for off in [
            v3(0.001, 0.0, 0.001),
            v3(0.4, 0.0, -0.7),
            v3(-1.3, 0.2, 2.9),
        ] {
            let b = fit(off);
            for i in 0..CSM_CASCADES {
                let (ca, cb) = (&a.cascades[i], &b.cascades[i]);
                // Same extents (the slice is rigid under translation)...
                assert!(
                    (ca.texel_world - cb.texel_world).abs() < 1.0e-4,
                    "cascade {i} breathed under camera translation"
                );
                // ...and integer-texel phase for a fixed world point.
                let pa = cascade_project(ca, probe);
                let pb = cascade_project(cb, probe);
                for (u, v) in [(pa.x, pb.x), (pa.y, pb.y)] {
                    let du = (u - v) * 0.5 * res; // ndc -> texels
                    assert!(
                        (du - du.round()).abs() < 0.05,
                        "cascade {i} drifted {du} texels (fraction {})",
                        du - du.round()
                    );
                }
                // The shader's world texel: tile uv x resolution plus the
                // tile's grid place, wrapped at the period.
                let period = CSM_CELL_PERIOD as f32;
                let world_texel = |c: &CsmCascade, q: Vec3f| {
                    let wrap = |x: f32| x - (x / period).floor() * period;
                    [wrap((q.x * 0.5 + 0.5) * res + c.grid[0]), wrap(c.grid[1] - (0.5 - q.y * 0.5) * res)]
                };
                let (ta, tb) = (world_texel(ca, pa), world_texel(cb, pb));
                for k in 0..2 {
                    let d = (ta[k] - tb[k]).abs();
                    assert!(
                        d.min(period - d) < 0.05,
                        "cascade {i}: the filter's world texel moved {} texels with the camera",
                        d.min(period - d)
                    );
                }
            }
        }
    }

    /// A caster at the scene bound toward the sun must land inside the z
    /// window (z01 >= 0), or tall off-slice geometry loses its shadow.
    #[test]
    fn z_window_reaches_the_scene_bound_toward_the_sun() {
        let view = test_view();
        let s_min = v3(-60.0, 0.0, -60.0);
        let s_max = v3(60.0, 40.0, 60.0);
        let frame = fit_cascades(Some(&view), view.cam, sun(), s_min, s_max, 80.0, 2048.0);
        // The scene corner nearest the sun.
        let sun_most = v3(s_max.x, s_max.y, s_max.z);
        for (i, c) in frame.cascades.iter().enumerate() {
            let n = cascade_project(c, sun_most);
            assert!(n.z >= 0.0, "cascade {i} clips the sun-most scene corner");
        }
    }

    /// A focused orbit camera must put the look-at plane inside cascade 0
    /// and shrink that cascade's texel when the camera zooms in, so shadow
    /// resolution stays roughly constant in pixel space instead of blowing
    /// up into unfiltered blocks.
    #[test]
    fn focus_tightens_cascade0_and_tracks_zoom() {
        let base = test_view();
        let scene_min = v3(-60.0, 0.0, -60.0);
        let scene_max = v3(60.0, 12.0, 60.0);
        let fit = |focus: f32| {
            let view = CsmView {
                focus_distance: focus,
                ..base
            };
            fit_cascades(
                Some(&view),
                view.cam,
                sun(),
                scene_min,
                scene_max,
                80.0,
                2048.0,
            )
        };
        // Mid-plane of the default test view is ~100 units out; pick a
        // preview-scale focus well inside that.
        let wide = fit(4.2);
        let tight = fit(1.0);
        let axis = {
            let mut mid = v3(0.0, 0.0, 0.0);
            for fc in &base.far_corners {
                mid = mid + *fc;
            }
            (mid * 0.25 - base.cam).normalize()
        };
        let probe = |focus: f32| base.cam + axis * focus;
        for focus in [4.2, 1.0] {
            let frame = fit(focus);
            let n = cascade_project(&frame.cascades[0], probe(focus));
            assert!(
                n.x.abs() <= 1.0 && n.y.abs() <= 1.0 && (0.0..=1.0).contains(&n.z),
                "cascade 0 must cover the look-at at focus {focus}: {n:?}"
            );
        }
        assert!(
            tight.cascades[0].texel_world < wide.cascades[0].texel_world * 0.55,
            "zooming in 4.2 → 1.0 must shrink cascade 0 texels (wide {}, tight {})",
            wide.cascades[0].texel_world,
            tight.cascades[0].texel_world
        );
        // Screen-space stability: texel / focus is the pixel footprint of
        // one shadow texel at the look-at. It must stay in the same band
        // across a 4× zoom (not grow like the unfocused 80 m ladder).
        let wide_px = wide.cascades[0].texel_world / 4.2;
        let tight_px = tight.cascades[0].texel_world / 1.0;
        let ratio = tight_px / wide_px;
        assert!(
            (0.4..=2.5).contains(&ratio),
            "pixel-space texel drifted under zoom: wide {wide_px}, tight {tight_px}, ratio {ratio}"
        );
        // Unfocused fitting must NOT shrink with a focus we didn't set —
        // the village ladder is independent of look-at depth.
        let unfocused = fit_cascades(
            Some(&base),
            base.cam,
            sun(),
            scene_min,
            scene_max,
            80.0,
            2048.0,
        );
        assert!(
            wide.cascades[0].texel_world < unfocused.cascades[0].texel_world,
            "focused cascade 0 ({}) must be finer than village cascade 0 ({})",
            wide.cascades[0].texel_world,
            unfocused.cascades[0].texel_world
        );
    }

    /// The ring fallback (no view) still produces nested cascades centered
    /// on the eye.
    #[test]
    fn ring_fallback_nests_around_the_eye() {
        let eye = v3(5.0, 1.6, 7.0);
        let frame = fit_cascades(
            None,
            eye,
            sun(),
            v3(-60.0, 0.0, -60.0),
            v3(60.0, 12.0, 60.0),
            80.0,
            2048.0,
        );
        let mut last = 0.0;
        for c in &frame.cascades {
            let n = cascade_project(&c.clone(), eye);
            assert!(n.x.abs() <= 1.0 && n.y.abs() <= 1.0);
            assert!(c.texel_world > last, "cascades must coarsen outward");
            last = c.texel_world;
        }

        let cell = settled_cell(80.0, 2048.0);
        assert_eq!(cell, frame.cascades[1].texel_world * 2048.0 / 8.0);
        let low_cell = settled_cell(40.0, 1024.0);
        let low_eye = |x| cascade_camera(None, v3(x, 0.0, 0.0), Some(low_cell)).1;
        assert!((low_cell - 2.09).abs() < 0.005, "Low uses the padded second ring");
        assert_eq!(low_eye(-low_cell * 0.51).x, -low_cell);
        assert_eq!(low_eye(-low_cell * 0.49).x, 0.0);
        assert_eq!(low_eye(low_cell * 0.49).x, 0.0);
        assert_eq!(low_eye(low_cell * 0.51).x, low_cell);
        let view = test_view();
        let (_, centre) = cascade_camera(Some(&view), view.cam, Some(cell));
        let fit = |view: &CsmView, eye| {
            let (slice, snapped) = cascade_camera(Some(view), eye, Some(cell));
            assert!(slice.is_none());
            fit_cascades(slice, snapped, sun(), v3(-60.0, 0.0, -60.0), v3(60.0, 12.0, 60.0), 80.0, 2048.0).cascades
        };
        let rings = fit(&view, centre);
        let mut turned = view;
        for p in turned.near_corners.iter_mut().chain(&mut turned.far_corners) {
            let d = *p - view.cam;
            *p = view.cam + v3(d.z, d.y, -d.x);
        }
        let bits = |c: CsmCascade| {
            let row = |v: Vec4f| [v.x, v.y, v.z, v.w].map(f32::to_bits);
            (
                [c.rx, c.ry, c.rz].map(row),
                [c.texel_world, c.bias01, c.z_per_world, c.floor].map(f32::to_bits),
                c.grid.map(f32::to_bits), c.view_hull.map(|p| p.map(f32::to_bits)),
                c.view_planes.map(row), c.view_hull_n,
            )
        };
        for same in [fit(&view, centre + v3(0.25, -0.25, 0.25) * cell), fit(&turned, centre)] {
            assert_eq!(same.map(bits), rings.map(bits), "sub-cell translation and rotation keep all four fits bit-identical");
        }
        for step in [v3(cell, 0.0, 0.0), v3(0.0, cell, 0.0), v3(0.0, 0.0, cell)] {
            assert_ne!(fit(&view, centre + step), rings, "crossing a grid cell changes the fit on every axis");
        }
    }

    /// The practical split keeps the near detail ladder (cascade 0 about
    /// 10 m, cascade 2 about the configured 80 m) and adds the far tile.
    #[test]
    fn practical_splits_keep_the_detail_ladder_and_reach_far() {
        let reach = 80.0 * FAR_REACH;
        let f = split_fractions(reach);
        let ends: Vec<f32> = f.iter().map(|f| f * reach).collect();
        assert!(ends.windows(2).all(|w| w[0] < w[1]), "{ends:?}");
        assert!((8.0..=13.0).contains(&ends[0]), "cascade 0 end {}", ends[0]);
        assert!((70.0..=95.0).contains(&ends[2]), "cascade 2 end {}", ends[2]);
        assert_eq!(ends[3], reach);
    }

    /// A small FOV/zoom drift must not change the fitted texel size: the
    /// radius sits on a quantized ladder, so the maps re-rasterize once per
    /// step instead of every frame.
    #[test]
    fn radius_quantization_holds_texels_through_small_fov_drift() {
        let base = test_view();
        let fit = |k: f32| {
            let mut v = base;
            for fc in &mut v.far_corners {
                let d = *fc - v.cam;
                *fc = v.cam + v3(d.x * k, d.y * k, d.z);
            }
            fit_cascades(Some(&v), v.cam, sun(), v3(-60.0, 0.0, -60.0), v3(60.0, 12.0, 60.0), 80.0, 2048.0)
        };
        let a = fit(1.0);
        let mut same = 0;
        for k in [1.0005, 1.001, 1.002] {
            let b = fit(k);
            same += (0..CSM_CASCADES)
                .filter(|i| a.cascades[*i].texel_world == b.cascades[*i].texel_world)
                .count();
        }
        assert!(same >= 3 * CSM_CASCADES - 2, "radius ladder re-quantized too often ({same})");
    }

    /// The sun basis moves in fixed angular steps: a sub-step drift fits the
    /// identical cascade rows.
    #[test]
    fn sun_quantization_holds_the_grid_through_a_slow_day_cycle() {
        let view = test_view();
        let fit = |d: Vec3f| {
            fit_cascades(Some(&view), view.cam, d, v3(-60.0, 0.0, -60.0), v3(60.0, 12.0, 60.0), 80.0, 2048.0)
        };
        let s0 = quantize_sun(sun());
        let s1 = (s0 + v3(0.00005, 0.0, -0.00005)).normalize();
        let (a, b) = (fit(s0), fit(s1));
        for i in 0..CSM_CASCADES {
            assert_eq!(a.cascades[i].rx.x, b.cascades[i].rx.x);
            assert_eq!(a.cascades[i].ry.w, b.cascades[i].ry.w);
        }
        let err = (quantize_sun(sun()) - sun().normalize()).length();
        assert!(err < SUN_STEP_RAD, "quantized sun strays {err}");
    }

    /// The clip-space tile mapping and the uv origin describe the same
    /// quadrant (ndc +y is the top row, uv v grows downward).
    #[test]
    fn tile_clip_and_uv_origin_agree() {
        for i in 0..CSM_CASCADES {
            let t = csm_tile_clip(i);
            let (u0, v0) = csm_tile_origin(i);
            // ndc (-1, +1) of the cascade = its tile's top-left corner.
            let x = -t.x + t.z;
            let y = t.y + t.w;
            assert!(((x * 0.5 + 0.5) - u0).abs() < 1e-6);
            assert!(((0.5 - y * 0.5) - v0).abs() < 1e-6);
        }
    }

    /// Per-cascade culling keeps a caster inside a cascade's box and drops
    /// one outside its square or beyond its slice from the sun.
    #[test]
    fn cascade_culling_keeps_inside_and_drops_outside() {
        let view = test_view();
        let frame = fit_cascades(Some(&view), view.cam, sun(), v3(-60.0, 0.0, -60.0), v3(60.0, 12.0, 60.0), 80.0, 2048.0);
        let c = &frame.cascades[0];
        let at = view.cam + v3(0.0, -1.7, 4.0);
        let h = v3(0.5, 0.5, 0.5);
        assert!(cascade_overlaps(c, at - h, at + h));
        let far = view.cam + v3(0.0, -1.7, 90.0);
        assert!(!cascade_overlaps(c, far - h, far + h), "a caster 90 m out is not in cascade 0");
        assert!(cascade_overlaps(&frame.cascades[3], far - h, far + h));
    }

    /// Shadow LOD for live casters: a figure near the eye is held by
    /// cascade 0 (every receiver of its shadow on ground down to 1.5 m
    /// below its feet reads cascade 0 unblended),
    /// one 90 m out is not, and whatever cascade 0 holds, each point of the
    /// shadow's reach projects inside its core and z window.
    #[test]
    fn a_near_figure_is_held_by_the_finest_cascade_only() {
        let view = test_view();
        let frame = fit_cascades(Some(&view), view.cam, sun(), v3(-60.0, 0.0, -60.0), v3(60.0, 12.0, 60.0), 80.0, 2048.0);
        let c = &frame.cascades[0];
        let h = v3(0.4, 0.9, 0.4);
        let near = view.cam + v3(0.0, -0.8, 5.0);
        assert!(cascade_holds_shadow(c, near - h, near + h, 1.5));
        let far = view.cam + v3(0.0, -0.8, 90.0);
        assert!(!cascade_holds_shadow(c, far - h, far + h, 1.5));
        let mut held = 0;
        for i in 0..40 {
            for j in 0..40 {
                let at = view.cam + v3(i as f32 * 2.0 - 40.0, -0.8, j as f32 * 2.0 - 10.0);
                if !cascade_holds_shadow(c, at - h, at + h, 1.5) { continue; }
                held += 1;
                // The shadow's far tip: the top of the box traced along the
                // light down to 1.5 m below its base.
                let reach = (2.0 * h.y + 1.5) / sun().y;
                for t in [0.0, reach * 0.5, reach] {
                    for corner in [at - h, at + h] {
                        let q = cascade_project(c, corner - sun() * t);
                        assert!(q.x.abs() <= 0.9 && q.y.abs() <= 0.9 && q.z >= 0.0 && q.z <= 1.0, "{q:?}");
                    }
                }
            }
        }
        assert!(held > 0);
    }

    /// The same guarantee at an evening sun 3.7 degrees up (citydrive at
    /// 18:54): a caster the finest cascade holds is left out of the next
    /// one, so its whole shadow — a 13 m tree's is 200 m long — must stay in
    /// the finest tile's depth window. Reach fitted for a 6 degree sun ended
    /// held shadows in a straight cut where the next cascade took over.
    #[test]
    fn a_held_caster_keeps_its_whole_shadow_under_a_grazing_sun() {
        let view = test_view();
        let low = v3(-0.939, 0.065, -0.337).normalize();
        let frame = fit_cascades(Some(&view), view.cam, low, v3(-600.0, 0.0, -600.0), v3(600.0, 20.0, 600.0), 80.0, 2048.0);
        let mut held = 0;
        for (ci, c) in frame.cascades.iter().enumerate().take(CSM_CASCADES - 1) {
            for (h, half) in [(1.8, 0.4), (6.0, 0.3), (13.0, 4.0)] {
                let hv = v3(half, h * 0.5, half);
                for i in 0..60 {
                    for j in 0..60 {
                        let at = view.cam + v3(i as f32 * 4.0 - 120.0, h * 0.5 - 1.7, j as f32 * 4.0 - 60.0);
                        if !cascade_holds_shadow(c, at - hv, at + hv, 2.0) { continue; }
                        held += 1;
                        // The tip: the top of the box traced down the light
                        // to 2 m below its base.
                        let reach = (h + 2.0) / low.y;
                        for t in [0.0, reach * 0.5, reach] {
                            for corner in [at - hv, at + hv] {
                                let q = cascade_project(c, corner - low * t);
                                assert!(q.x.abs() <= 0.9 && q.y.abs() <= 0.9 && q.z >= 0.0 && q.z <= 1.0,
                                    "cascade {ci} holds a {h} m caster whose shadow leaves it: {q:?}");
                            }
                        }
                    }
                }
            }
        }
        assert!(held > 0, "some casters are held");
    }

    fn area() -> (Vec3f, Vec3f) {
        (v3(-30.0, 0.0, -12.0), v3(30.0, 6.0, 12.0))
    }

    fn fit_area(movers: &[(Vec3f, Vec3f)], eye: Vec3f) -> CsmFrame {
        fit_play_area_frame(area(), movers, eye, sun(), v3(-400.0, -2.0, -400.0), v3(400.0, 40.0, 400.0), 80.0, 0.0, 2048)
    }

    fn inside_core(c: &CsmCascade, lo: Vec3f, hi: Vec3f) -> bool {
        (0..8).all(|i| {
            let p = v3(
                if i & 1 == 0 { lo.x } else { hi.x },
                if i & 2 == 0 { lo.y } else { hi.y },
                if i & 4 == 0 { lo.z } else { hi.z },
            );
            let q = cascade_project(c, p);
            q.x.abs() <= PLAY_AREA_CORE && q.y.abs() <= PLAY_AREA_CORE && (0.0..=1.0).contains(&q.z)
        })
    }

    /// The play area's tiles pack the target in power-of-two texel rects that
    /// never overlap, where the depth shaders' clip mapping puts them: a
    /// footprint more than sqrt(2) times wider than tall along the sun takes
    /// the top half, a taller one the left half, a squarer one a quadrant.
    /// The mover tile is square; the grid keeps its 2x2 quadrants.
    #[test]
    fn play_area_tiles_pack_by_the_areas_shape_along_the_sun() {
        // With the sun overhead the light basis's right runs along -z, its up along +x.
        let overhead = v3(0.0, 1.0, 0.0);
        let aspect = |lo: Vec3f, hi: Vec3f| play_area_aspect(lo, hi, overhead);
        assert_eq!(aspect(v3(-5.0, 0.0, -20.0), v3(5.0, 3.0, 20.0)), PlayAreaAspect::Wide);
        assert_eq!(aspect(v3(-20.0, 0.0, -5.0), v3(20.0, 3.0, 5.0)), PlayAreaAspect::Tall);
        assert_eq!(aspect(v3(-10.0, 0.0, -12.0), v3(10.0, 3.0, 12.0)), PlayAreaAspect::Square);
        assert_eq!(aspect(v3(0.0, 0.0, 0.0), v3(0.0, 0.0, 0.0)), PlayAreaAspect::Square, "a degenerate area");
        let res = 2048;
        let edge = (res * CSM_GRID) as u32;
        for layout in [CsmLayout::Grid, CsmLayout::PlayArea(PlayAreaAspect::Wide), CsmLayout::PlayArea(PlayAreaAspect::Tall), CsmLayout::PlayArea(PlayAreaAspect::Square)] {
            let tiles: Vec<[u32; 4]> = (0..CSM_CASCADES).map(|i| csm_tile_pixels(layout, i, res)).collect();
            for (i, a) in tiles.iter().enumerate() {
                assert!(a[0] + a[2] <= edge && a[1] + a[3] <= edge, "{layout:?} tile {i} leaves the target");
                assert!(a[2].is_power_of_two() && a[3].is_power_of_two(), "{layout:?} tile {i}: {a:?}");
                for b in &tiles[i + 1..] {
                    assert!(a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0] || a[1] + a[3] <= b[1] || b[1] + b[3] <= a[1], "{layout:?}: {a:?} overlaps {b:?}");
                }
                // ndc (-1, +1) of the cascade is its tile's top-left texel, (+1, -1) its bottom right.
                let t = csm_layout_clip(layout, i);
                let texel = |x: f32, y: f32| (((x * t.x + t.z) * 0.5 + 0.5) * edge as f32, (0.5 - (y * t.y + t.w) * 0.5) * edge as f32);
                assert_eq!(texel(-1.0, 1.0), (a[0] as f32, a[1] as f32));
                assert_eq!(texel(1.0, -1.0), ((a[0] + a[2]) as f32, (a[1] + a[3]) as f32));
            }
            assert_eq!(tiles[1][2], tiles[1][3], "{layout:?}: the second tile is square");
        }
        let static_tile = |aspect| csm_tile_pixels(CsmLayout::PlayArea(aspect), 0, res);
        assert_eq!(static_tile(PlayAreaAspect::Wide)[2..], [4096, 2048]);
        assert_eq!(static_tile(PlayAreaAspect::Tall)[2..], [2048, 4096]);
        assert_eq!(static_tile(PlayAreaAspect::Square)[2..], [2048, 2048]);
        for i in 0..CSM_CASCADES {
            let (u, v) = csm_tile_origin(i);
            assert_eq!(csm_tile_rect(CsmLayout::Grid, i), [u, v, 0.5, 0.5]);
        }
    }

    /// The static tile holds the whole play area inside its unblended core
    /// (no cascade seam crosses it) in square world texels, finer than a
    /// grid tile fitted around it, and it is free of the camera: another eye
    /// leaves it bit for bit while the rings follow the eye.
    #[test]
    fn the_static_tile_holds_the_play_area_inside_its_unblended_core() {
        let (lo, hi) = area();
        let frame = fit_area(&[], v3(0.0, 1.7, 0.0));
        let c = &frame.cascades[0];
        assert!(matches!(frame.layout, CsmLayout::PlayArea(_)));
        assert!(inside_core(c, lo, hi), "the play area leaves the static tile's core");
        let [_, _, w, h] = csm_tile_pixels(frame.layout, 0, 2048);
        let extent = |r: Vec4f| 1.0 / v3(r.x, r.y, r.z).length();
        let texel = (2.0 * extent(c.rx) / w as f32, 2.0 * extent(c.ry) / h as f32);
        assert!((texel.0 - c.texel_world).abs() < 1e-4 * c.texel_world && (texel.1 - c.texel_world).abs() < 1e-4 * c.texel_world, "texels {texel:?} are not square");
        let grid = fit_cascade((lo + hi) * 0.5, (hi - lo).length() * 0.5, sun(), lo, hi, 1.0, 2048.0);
        assert!(c.texel_world < grid.texel_world, "the static tile {} is not finer than a grid tile {}", c.texel_world, grid.texel_world);
        let moved = fit_area(&[], v3(25.0, 1.7, 9.0));
        assert_eq!(moved.cascades[0], frame.cascades[0], "the static tile follows the camera");
        assert_ne!(moved.cascades[2], frame.cascades[2], "the inner ring stays behind the eye");
    }

    /// The mover tile bounds exactly the movers that can shadow the play
    /// area, much finer than the static tile, and keeps its texel size and
    /// world grid while they step about; without such movers it is skipped
    /// and no receiver reads it.
    #[test]
    fn the_mover_tile_bounds_the_movers_and_is_skipped_without_them() {
        let boxed = |p: Vec3f| (p - v3(0.3, 0.0, 0.3), p + v3(0.3, 1.8, 0.3));
        let walkers = [boxed(v3(-4.0, 0.0, 2.0)), boxed(v3(3.0, 0.0, -1.0))];
        let far_away = boxed(v3(300.0, 0.0, 300.0));
        let eye = v3(0.0, 1.7, 0.0);
        let frame = fit_area(&[walkers[0], far_away, walkers[1]], eye);
        assert!(frame.movers);
        let tile = &frame.cascades[1];
        for (lo, hi) in walkers {
            assert!(inside_core(tile, lo, hi), "a walker leaves the mover tile's core");
        }
        assert_eq!(fit_area(&walkers, eye).cascades[1], *tile, "the far mover widened the tile");
        assert!(tile.texel_world * 2.0 < frame.cascades[0].texel_world, "mover texels {} vs static {}", tile.texel_world, frame.cascades[0].texel_world);
        // A 5 cm step keeps the texel size and the grid's phase in the world.
        let step = v3(0.05, 0.0, 0.03);
        let stepped = fit_area(&[(walkers[0].0 + step, walkers[0].1 + step), walkers[1]], eye).cascades[1];
        assert_eq!(stepped.texel_world, tile.texel_world);
        for c in [tile, &stepped] {
            let k = c.rx.w * (1.0 / v3(c.rx.x, c.rx.y, c.rx.z).length()) / c.texel_world;
            assert!((k - k.round()).abs() < 1e-2, "the tile's origin is off the world's texel grid: {k}");
        }
        for movers in [&[][..], &[far_away][..]] {
            let skipped = fit_area(movers, eye);
            assert!(!skipped.movers);
            assert!(cascade_project(&skipped.cascades[1], eye).z < 0.0, "a skipped mover tile must reject every receiver");
            assert_eq!(skipped.cascades[0], frame.cascades[0], "movers never touch the static tile");
        }
    }

    /// The contact-hardening filter costs no texture slot and no raw depth
    /// read: `csm_map` stays one hardware-compared depth texture (WebGL2's
    /// sampler2DShadow has no raw read), read at one place; each filter's
    /// taps are one call site in one loop (a D3D compile inlines every
    /// site); and the lit PBR family compiles on every backend inside a
    /// draw call's budgets with the new uniforms.
    #[test]
    fn pcss_takes_only_hardware_compares_and_fits_every_backend() {
        let csm = include_str!("shaders/csm.rs");
        assert_eq!(csm.matches("csm_map.").count(), 1, "one read of the cascade map");
        assert!(csm.contains("self.csm_map.sample_compare("));
        assert_eq!(csm.matches("self.csm_visibility_rect(").count(), 2, "the soft filter's disk tap and the one-tap path");
        assert_eq!(csm.matches("self.csm_disk_vis(").count(), 4, "one disk tap site per loop of a tap group");
        assert_eq!(csm.matches("self.csm_sample(").count(), 1, "one soft filter call site");
        use makepad_draw::makepad_platform::makepad_script::script_eval;
        use makepad_draw::makepad_platform::{DRAW_CALL_MAX_UNIFORM_FLOATS, DRAW_CALL_TEXTURE_SLOTS};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            let program = script_eval!(vm, { mod.draw.DrawScenePbr }).as_object().expect("DrawScenePbr declared");
            crate::shaders::compile_scene_webgl2(vm, program, "DrawScenePbr");
            crate::shaders::check_scene_backends(vm, program, "DrawScenePbr");
            let mut draw = crate::shaders::DrawScenePbr::script_new_with_default(vm);
            let id = draw.skinned.draw_vars.shader_id_in(vm).expect("DrawScenePbr registered");
            let mapping = &vm.cx().draw_shaders[id.index].mapping;
            for name in [live_id!(csm_pcss), live_id!(csm_rect0), live_id!(csm_rect3), live_id!(csm_mover_ctl)] {
                assert!(mapping.dyn_uniforms.inputs.iter().any(|u| u.id == name), "{name:?} is not a uniform");
            }
            assert!(mapping.dyn_uniforms.total_slots <= DRAW_CALL_MAX_UNIFORM_FLOATS, "{} uniform floats", mapping.dyn_uniforms.total_slots);
            assert!(mapping.textures.len() <= DRAW_CALL_TEXTURE_SLOTS);
            assert!(mapping.textures.iter().filter(|t| t.id != live_id!(morph_map)).count() <= 16, "WebGL2 guarantees 16 fragment textures");
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
        });
    }
}
