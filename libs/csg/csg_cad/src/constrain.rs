//! A 2D geometric constraint solver for sketches.
//!
//! Unknowns are point coordinates and circle radii. Every constraint is a
//! residual function that is zero when it holds; all residuals are lengths
//! (angle residuals are scaled by the sketch's size), so one tolerance fits
//! them all. Jacobians are exact: each residual is evaluated once over dual
//! numbers that carry the derivatives of its few local unknowns.
//!
//! The solve is a damped, weighted minimum-norm Newton iteration:
//! `dx = -W⁻¹Jᵀ (J W⁻¹ Jᵀ + λI)⁻¹ r`. Minimum norm means an under-constrained
//! sketch moves as little as possible from where it was drawn, which is what
//! a person expects. The damping (raised when a step does not reduce the
//! residual) makes it robust far from a solution and with redundant
//! constraints.
//!
//! A drag ([`Drag`], or the one-call [`System::drag`]) has a solver of its
//! own: a trust-region Newton method on the constraint surface that moves the
//! dragged point toward the pointer and keeps the sketch on the side it had at
//! the press. Each [`DragReport`] gives the move's outcome, side enforcement and round
//! count, plus the whole sketch's residual, convergence and failing constraints.
//! At the press and release, [`Drag::report`] gives the full [`Report`] for the current pose.
//!
//! After a solve, [`Report`] gives the degrees of freedom (from the rank of
//! the Jacobian), which unknowns are fully determined (zero in every
//! null-space direction: the sketch draws them as fixed), the redundant
//! constraints (their rows add no rank) and, when no solution was reached,
//! the constraints that still fail.
//!
//! Branches (which side of a line a tangent circle sits on, internal or
//! external circle tangency, the side of a point-line distance) are taken
//! from the geometry as it is when the solve starts, so a dimension edit
//! never flips the drawing over.

use crate::region::P2;
use std::f64::consts::PI;

mod drag;
mod profile;
mod sparse;

pub use profile::{ProfileError, ProfileOptions};

/// A constraint's index in [`System::constraints`].
pub type ConstraintId = usize;

#[cfg(test)]
pub(crate) mod work {
    use std::cell::Cell;

    #[derive(Clone, Copy, Default, PartialEq, Debug)]
    pub(crate) struct Work {
        pub(crate) evaluate: u64,
        pub(crate) determinant: u64,
        pub(crate) reduced_hessian: u64,
        pub(crate) hessian_tables: u64,
        pub(crate) band_crossings: u64,
        pub(crate) band_floor: u64,
        pub(crate) strip_undone: u64,
        pub(crate) negative_pred: u64,
        pub(crate) report_qr: u64,
        pub(crate) redundant: u64,
        pub(crate) qr: u64,
        pub(crate) start_qr: u64,
        pub(crate) trial_qr: u64,
        pub(crate) projection_qr: u64,
        pub(crate) eigen_ql_ops: u64,
        pub(crate) eigen_jacobi_ops: u64,
    }

    thread_local! {
        static COUNTS: Cell<Work> = Cell::new(Work::default());
    }

    pub(crate) fn add(f: impl FnOnce(&mut Work)) {
        COUNTS.with(|counts| {
            let mut work = counts.get();
            f(&mut work);
            counts.set(work);
        });
    }

    pub(crate) fn take() -> Work {
        COUNTS.with(Cell::take)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointId(pub usize);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineId(pub usize);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CircleId(pub usize);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArcId(pub usize);

/// A line segment between two points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub a: PointId,
    pub b: PointId,
}

/// A circle: a centre point and a radius unknown (index into the unknowns).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Circle {
    pub center: PointId,
    pub r: usize,
}

/// An arc: a circle and two points on it, counter-clockwise from `start` to
/// `end`. Its two on-circle constraints are added with it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Arc {
    pub circle: CircleId,
    pub start: PointId,
    pub end: PointId,
}

/// One constraint. Dimensions (the variants with a value) are driving: the
/// value is a site in the program, the solver moves geometry to match it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Constraint {
    Coincident(PointId, PointId),
    /// The point stays at this position.
    Fix(PointId, P2),
    Horizontal(LineId),
    Vertical(LineId),
    /// Two points on one horizontal line.
    HorizontalPoints(PointId, PointId),
    /// Two points on one vertical line.
    VerticalPoints(PointId, PointId),
    Parallel(LineId, LineId),
    Perpendicular(LineId, LineId),
    EqualLength(LineId, LineId),
    EqualRadius(CircleId, CircleId),
    /// The line (extended) touches the circle.
    Tangent(LineId, CircleId),
    /// A line and a circle (an arc) that share an end point meet smoothly
    /// there: the line is perpendicular to the radius at that point. This
    /// is the well-conditioned form of a tangent join (use it with the
    /// point on both; `Tangent` alone has a double root there).
    TangentAt(LineId, CircleId, PointId),
    /// The circles touch (externally or internally, as drawn).
    TangentCircles(CircleId, CircleId),
    PointOnLine(PointId, LineId),
    PointOnCircle(PointId, CircleId),
    Midpoint(PointId, LineId),
    /// The two points mirror each other across the line.
    Symmetric(PointId, PointId, LineId),
    /// Point to point distance.
    Distance(PointId, PointId, f64),
    /// Signed horizontal distance `b.x - a.x`.
    DistanceX(PointId, PointId, f64),
    /// Signed vertical distance `b.y - a.y`.
    DistanceY(PointId, PointId, f64),
    /// Distance from a point to a line (extended), on the side it is drawn.
    PointLineDistance(PointId, LineId, f64),
    Length(LineId, f64),
    Radius(CircleId, f64),
    /// Angle from the first line's direction to the second's, radians,
    /// counter-clockwise.
    Angle(LineId, LineId, f64),
    /// The point's x stays at this value.
    FixX(PointId, f64),
    /// The point's y stays at this value.
    FixY(PointId, f64),
    /// The second line's two ends lie on the first line (extended).
    Collinear(LineId, LineId),
    /// The circles share their centre.
    Concentric(CircleId, CircleId),
    Diameter(CircleId, f64),
    /// The arc's sweep from its start to its end, radians, counter-clockwise.
    ArcAngle(ArcId, f64),
    /// Two arcs that share this point meet smoothly there: their centres and the point are
    /// in one line.
    TangentArcs(ArcId, ArcId, PointId),
}

impl Constraint {
    /// The driving value of a dimension.
    pub fn value(&self) -> Option<f64> {
        use Constraint::*;
        match *self {
            Distance(_, _, v) | DistanceX(_, _, v) | DistanceY(_, _, v) | PointLineDistance(_, _, v) | Length(_, v)
            | Radius(_, v) | Angle(_, _, v) | Diameter(_, v) | ArcAngle(_, v) => Some(v),
            _ => None,
        }
    }

    /// Sets a dimension's driving value; false for a geometric constraint.
    pub fn set_value(&mut self, value: f64) -> bool {
        use Constraint::*;
        match self {
            Distance(_, _, v) | DistanceX(_, _, v) | DistanceY(_, _, v) | PointLineDistance(_, _, v) | Length(_, v)
            | Radius(_, v) | Angle(_, _, v) | Diameter(_, v) | ArcAngle(_, v) => {
                *v = value;
                true
            }
            _ => false,
        }
    }
}

/// A solved sketch's constraint health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintStatus {
    /// Converged, with freedom left and no redundant constraints.
    UnderConstrained { dof: usize },
    /// Converged, no freedom left and no redundant constraints.
    WellConstrained,
    /// Converged, with redundant constraints that agree with the rest.
    OverConstrainedRedundant { dof: usize, redundant: usize },
    /// Not converged, or constraints that contradict each other.
    OverConstrainedConflicting { conflicting_groups: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Linearly dependent Jacobian rows whose residuals agree.
    Redundant,
    /// Linearly dependent Jacobian rows with contradictory targets.
    Conflicting,
    /// Failing constraints whose rows are independent at a generic pose, so the sketch is not
    /// over-constrained: the solve stalled before a stationary point, or at a fold where the
    /// rows line up only there (two 10 long links asked to span 100).
    GeometricallyImpossible,
}

/// A dependent or conflicting set of constraints, from the left null space of the Jacobian.
#[derive(Clone, Debug, PartialEq)]
pub struct ConflictGroup {
    pub kind: ConflictKind,
    /// The constraints that take part, ascending: relaxing one of them resolves the dependency.
    pub constraints: Vec<ConstraintId>,
    /// How far the group's targets disagree: |yᵀr| / |y| for its dependency y (sketch units).
    pub inconsistency: f64,
}

/// The directions a point can still move in, to first order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointFreedom {
    pub point: PointId,
    /// 0: locked, 1: moves along `axes[0]`, 2: free in the plane.
    pub dof: u8,
    /// Unit directions of motion, the larger first; zero where `dof` does not reach.
    pub axes: [P2; 2],
}

/// The freedom of a circle's centre and radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CircleFreedom {
    pub circle: CircleId,
    pub center_dof: u8,
    pub center_axes: [P2; 2],
    pub radius_free: bool,
}

/// How a solve went.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// Every constraint holds within the tolerance.
    pub converged: bool,
    pub iterations: usize,
    /// Largest remaining residual (sketch units).
    pub residual: f64,
    /// Degrees of freedom left: unknowns minus the Jacobian's rank.
    pub dof: usize,
    /// Per unknown: fixed by the constraints (no free direction moves it).
    pub determined: Vec<bool>,
    /// Constraints that add nothing (already implied by earlier ones).
    pub redundant: Vec<usize>,
    /// Constraints that still fail (only when not converged).
    pub failing: Vec<usize>,
    pub status: ConstraintStatus,
    /// The dependent sets among the constraints, redundant or conflicting.
    pub conflicts: Vec<ConflictGroup>,
    /// Per point, in point order.
    pub point_freedoms: Vec<PointFreedom>,
    /// Per circle, in circle order (an arc's circle included).
    pub circle_freedoms: Vec<CircleFreedom>,
    /// The measured value of each driven dimension, in constraint order.
    pub driven_values: Vec<(ConstraintId, f64)>,
}

impl Report {
    /// Fully constrained, nothing redundant, nothing failing.
    pub fn well_constrained(&self) -> bool {
        self.converged && self.dof == 0 && self.redundant.is_empty()
    }
}

/// How one drag move ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragOutcome {
    /// The dragged point is within half the tolerance of the target, and the constraints hold.
    Reached,
    /// The move stopped at the nearest pose the constraints allow: no free direction brings the
    /// point closer by more than the tolerance. A reachable target can also end here, when the
    /// stop declines a last step of at most 2/3 of the tolerance. So a cue for a pointer past the
    /// sketch's limit reads the remaining distance (more than the tolerance), not this outcome.
    Nearest,
    /// Neither: the move ended at its last accepted pose.
    NotReached,
}

/// What one drag move did.
#[derive(Clone, Debug, PartialEq)]
pub struct DragReport {
    /// How the move ended relative to the target.
    pub outcome: DragOutcome,
    /// The drag keeps the sketch on the side (assembly mode) it had at the press. False where
    /// nothing separates the two sides, so a flip is not prevented there.
    pub side_enforced: bool,
    /// Drag rounds taken by this move.
    pub rounds: usize,
    /// Largest remaining residual in the whole sketch (sketch units).
    pub residual: f64,
    /// Every constraint in the whole sketch holds within the tolerance.
    pub converged: bool,
    /// Whole-sketch constraints that still fail (only when not converged).
    pub failing: Vec<usize>,
}

/// Solver settings.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Residual tolerance relative to the sketch size (at least 1 unit).
    pub tolerance: f64,
    pub max_iterations: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options { tolerance: 1e-10, max_iterations: 100 }
    }
}

/// A drag from a press to its release. It holds what is fixed at the press, so the moves
/// of one drag agree with each other. It moves the dragged point's constraint component
/// and holds the rest of the sketch at its current pose.
/// A session keeps the last pose's factorisation for a move starting at the same pose and scale.
#[derive(Clone, Debug)]
pub struct Drag {
    point: PointId,
    opts: Options,
    last_rounds: usize,
    last_scale: f64,
    /// The pose at the press, for `cancel`.
    press: Vec<f64>,
    /// The component on which the drag solves.
    sub: System,
    /// Whole-sketch unknown index for each unknown in the component.
    map: Vec<usize>,
    /// Whole-sketch constraint branches at the press, for reporting.
    branches: Vec<f64>,
    /// The press frame: σ_press, the branches and the spare class, held across the moves of one drag.
    frame: drag::PressFrame,
    /// The last move's end pose with its evaluation and QR, for the next move's start.
    kept: Option<drag::Kept>,
    layout: Layout,
}

/// The sketch a drag's frame was built on: a change (a constraint added, removed or edited)
/// means the frame's row offsets no longer apply.
#[derive(Clone, Debug)]
struct Layout {
    unknowns: usize,
    points: Vec<usize>,
    lines: Vec<Line>,
    circles: Vec<Circle>,
    arcs: Vec<Arc>,
    constraints: Vec<Constraint>,
    driven: Vec<bool>,
}

impl Layout {
    fn of(s: &System) -> Layout {
        Layout {
            unknowns: s.x.len(), points: s.points.clone(), lines: s.lines.clone(),
            circles: s.circles.clone(), arcs: s.arcs.clone(), constraints: s.constraints.clone(),
            driven: (0..s.constraints.len()).map(|i| s.is_driven(i)).collect(),
        }
    }

    fn matches(&self, s: &System) -> bool {
        self.unknowns == s.x.len() && self.points == s.points && self.lines == s.lines
            && self.circles == s.circles && self.arcs == s.arcs && self.constraints == s.constraints
            && self.driven.iter().enumerate().all(|(i, &driven)| driven == s.is_driven(i))
    }
}

impl Drag {
    /// Moves the dragged point toward `target` and returns the move's outcome, side enforcement,
    /// rounds and whole-sketch constraint readings. Use [`Self::report`] for the full report.
    pub fn to(&mut self, s: &mut System, target: P2) -> DragReport {
        if self.point.0 >= s.points.len() {
            self.last_rounds = 0;
            self.last_scale = s.scale();
            let tol = self.opts.tolerance * self.last_scale;
            let (r, _, rows) = self.evaluate_for_report(s);
            let (residual, converged, failing) = residual_status(&r, &rows, tol);
            return DragReport {
                outcome: DragOutcome::NotReached, side_enforced: self.frame.side_enforced(),
                rounds: self.last_rounds, residual, converged, failing,
            };
        }
        if !self.layout.matches(s) {
            eprintln!("constrain: the sketch changed during a drag; its press frame is rebuilt at the current pose");
            self.kept = None;
            self.branches = s.branches();
            (self.sub, self.map) = s.drag_component(self.point, &self.branches);
            self.frame = drag::PressFrame::new(&self.sub, self.point, s.scale());
            self.layout = Layout::of(s);
        }
        let scale = s.scale();
        let tol = self.opts.tolerance * scale;
        let end = if target.iter().all(|v| v.is_finite()) {
            for (x, &g) in self.sub.x.iter_mut().zip(&self.map) {
                *x = s.x[g];
            }
            let end = drag::drag_move(&mut self.sub, self.point, target, &self.opts, &mut self.frame, scale, &mut self.kept);
            for (&x, &g) in self.sub.x.iter().zip(&self.map) {
                s.x[g] = x;
            }
            end
        } else {
            drag::MoveEnd { rounds: 0, outcome: DragOutcome::NotReached }
        };
        self.last_rounds = end.rounds;
        self.last_scale = scale;
        let (r, _, rows) = s.evaluate(&s.x, scale, &self.branches);
        #[cfg(test)]
        work::add(|w| w.evaluate -= r.len() as u64 * s.x.len() as u64);
        let (residual, converged, failing) = residual_status(&r, &rows, tol);
        DragReport {
            outcome: end.outcome, side_enforced: self.frame.side_enforced(),
            rounds: self.last_rounds, residual, converged, failing,
        }
    }

    /// Full report for the current whole-sketch pose, at the last move's scale (the press
    /// scale before any move), so it agrees with that move's [`DragReport`].
    pub fn report(&self, s: &System) -> Report {
        let tol = self.opts.tolerance * self.last_scale;
        let branches = self.report_branches(s);
        let (r, jac, rows) = self.evaluate_with(s, &branches);
        s.report_from(r, jac, rows, self.last_rounds, tol, self.last_scale, &branches)
    }

    /// If the constraints changed, their current branches replace the stale row mapping.
    fn report_branches(&self, s: &System) -> std::borrow::Cow<'_, [f64]> {
        if self.layout.constraints == s.constraints {
            std::borrow::Cow::Borrowed(&self.branches)
        } else {
            std::borrow::Cow::Owned(s.branches())
        }
    }

    fn evaluate_for_report(&self, s: &System) -> (Vec<f64>, Jac, Vec<usize>) {
        self.evaluate_with(s, &self.report_branches(s))
    }

    fn evaluate_with(&self, s: &System, branches: &[f64]) -> (Vec<f64>, Jac, Vec<usize>) {
        let (r, jac, rows) = s.evaluate(&s.x, self.last_scale, branches);
        #[cfg(test)]
        work::add(|w| w.evaluate -= r.len() as u64 * s.x.len() as u64);
        (r, jac, rows)
    }

    /// Restores the press pose if the number of unknowns is unchanged.
    pub fn cancel(&mut self, s: &mut System) {
        if s.x.len() == self.press.len() {
            s.x.copy_from_slice(&self.press);
        }
    }
}

/// A constraint sketch: geometry, unknowns and constraints.
#[derive(Clone, Debug, Default)]
pub struct System {
    /// The unknowns: point x, y pairs and radii.
    pub x: Vec<f64>,
    /// Per point, the index of its x unknown (y follows).
    pub points: Vec<usize>,
    pub lines: Vec<Line>,
    pub circles: Vec<Circle>,
    pub arcs: Vec<Arc>,
    pub constraints: Vec<Constraint>,
    /// Per constraint: driven (measured, not enforced). A missing entry is false, as are the
    /// construction flags below.
    driven: Vec<bool>,
    line_construction: Vec<bool>,
    circle_construction: Vec<bool>,
    arc_construction: Vec<bool>,
}

fn flag(flags: &[bool], i: usize) -> bool {
    flags.get(i).copied().unwrap_or(false)
}

fn set_flag(flags: &mut Vec<bool>, i: usize, len: usize, value: bool) {
    if i < len {
        if flags.len() <= i {
            flags.resize(i + 1, false);
        }
        flags[i] = value;
    }
}

impl System {
    pub fn new() -> System {
        System::default()
    }

    pub fn point(&mut self, p: P2) -> PointId {
        self.points.push(self.x.len());
        self.x.extend_from_slice(&p);
        PointId(self.points.len() - 1)
    }

    pub fn line(&mut self, a: PointId, b: PointId) -> LineId {
        self.lines.push(Line { a, b });
        LineId(self.lines.len() - 1)
    }

    pub fn circle(&mut self, center: PointId, r: f64) -> CircleId {
        self.circles.push(Circle { center, r: self.x.len() });
        self.x.push(r);
        CircleId(self.circles.len() - 1)
    }

    /// An arc on a new circle through `start` and `end`; adds the two
    /// on-circle constraints.
    pub fn arc(&mut self, center: PointId, start: PointId, end: PointId) -> ArcId {
        let c = self.at(center);
        let s = self.at(start);
        let circle = self.circle(center, ((s[0] - c[0]).powi(2) + (s[1] - c[1]).powi(2)).sqrt());
        self.constrain(Constraint::PointOnCircle(start, circle));
        self.constrain(Constraint::PointOnCircle(end, circle));
        self.arcs.push(Arc { circle, start, end });
        ArcId(self.arcs.len() - 1)
    }

    pub fn constrain(&mut self, c: Constraint) -> usize {
        // A flag left behind by a constraint removed directly from the list is not inherited.
        self.driven.truncate(self.constraints.len());
        self.constraints.push(c);
        self.constraints.len() - 1
    }

    /// Adds a driven (reference) dimension: it is measured, not enforced. It takes no freedom,
    /// and each solve reports its value in [`Report::driven_values`].
    pub fn constrain_driven(&mut self, c: Constraint) -> ConstraintId {
        let id = self.constrain(c);
        self.set_driven(id, true);
        id
    }

    pub fn set_driven(&mut self, id: ConstraintId, driven: bool) {
        set_flag(&mut self.driven, id, self.constraints.len(), driven);
    }

    pub fn is_driven(&self, id: ConstraintId) -> bool {
        flag(&self.driven, id)
    }

    /// Removes a constraint; the ids after it move down by one. False if there is none.
    pub fn remove_constraint(&mut self, id: ConstraintId) -> bool {
        if id >= self.constraints.len() {
            return false;
        }
        self.constraints.remove(id);
        if id < self.driven.len() {
            self.driven.remove(id);
        }
        true
    }

    /// Construction geometry takes part in the constraints and is left out of the profile.
    pub fn set_line_construction(&mut self, id: LineId, construction: bool) {
        set_flag(&mut self.line_construction, id.0, self.lines.len(), construction);
    }

    pub fn set_circle_construction(&mut self, id: CircleId, construction: bool) {
        set_flag(&mut self.circle_construction, id.0, self.circles.len(), construction);
    }

    pub fn set_arc_construction(&mut self, id: ArcId, construction: bool) {
        set_flag(&mut self.arc_construction, id.0, self.arcs.len(), construction);
    }

    pub fn is_line_construction(&self, id: LineId) -> bool {
        flag(&self.line_construction, id.0)
    }

    pub fn is_circle_construction(&self, id: CircleId) -> bool {
        flag(&self.circle_construction, id.0)
    }

    pub fn is_arc_construction(&self, id: ArcId) -> bool {
        flag(&self.arc_construction, id.0)
    }

    /// The current value of a dimension (`Distance`, `DistanceX`, `DistanceY`,
    /// `PointLineDistance`, `Length`, `Radius`, `Diameter`, `Angle`, `ArcAngle`) in the geometry
    /// as it is; `None` for a geometric constraint. An angle is in (-π, π], an arc's sweep in [0, 2π).
    pub fn measure_constraint(&self, c: &Constraint) -> Option<f64> {
        use Constraint::*;
        let delta = |p: PointId, q: PointId| {
            let (a, b) = (self.at(p), self.at(q));
            [b[0] - a[0], b[1] - a[1]]
        };
        let cross = |u: P2, v: P2| u[0] * v[1] - u[1] * v[0];
        let dot = |u: P2, v: P2| u[0] * v[0] + u[1] * v[1];
        let along = |l: LineId| delta(self.lines[l.0].a, self.lines[l.0].b);
        Some(match *c {
            Distance(p, q, _) => {
                let d = delta(p, q);
                d[0].hypot(d[1])
            }
            DistanceX(p, q, _) => delta(p, q)[0],
            DistanceY(p, q, _) => delta(p, q)[1],
            PointLineDistance(p, l, _) => {
                let u = along(l);
                (cross(u, delta(self.lines[l.0].a, p)) / u[0].hypot(u[1])).abs()
            }
            Length(l, _) => {
                let u = along(l);
                u[0].hypot(u[1])
            }
            Radius(c, _) => self.radius(c),
            Diameter(c, _) => 2.0 * self.radius(c),
            Angle(l1, l2, _) => {
                let (u, v) = (along(l1), along(l2));
                cross(u, v).atan2(dot(u, v))
            }
            ArcAngle(a, _) => {
                let Arc { circle, start, end } = self.arcs[a.0];
                let center = self.circles[circle.0].center;
                let (u, v) = (delta(center, start), delta(center, end));
                cross(u, v).atan2(dot(u, v)).rem_euclid(2.0 * PI)
            }
            _ => return None,
        })
    }

    /// The closed profiles as a [`crate::Sketch`]: loops of the lines and arcs, with exact
    /// [`crate::Seg::ArcRadius`] arcs, and the circles. Construction geometry is left out. Outer
    /// loops run counter-clockwise, holes clockwise.
    pub fn to_sketch(&self, opts: ProfileOptions) -> Result<crate::Sketch, ProfileError> {
        profile::extract_sketch(self, opts)
    }

    pub fn at(&self, p: PointId) -> P2 {
        let i = self.points[p.0];
        [self.x[i], self.x[i + 1]]
    }

    pub fn radius(&self, c: CircleId) -> f64 {
        self.x[self.circles[c.0].r]
    }

    /// The point's two unknowns are both determined in this report.
    pub fn point_determined(&self, report: &Report, p: PointId) -> bool {
        let i = self.points[p.0];
        report.determined.get(i).copied().unwrap_or(false) && report.determined.get(i + 1).copied().unwrap_or(false)
    }

    /// The sketch's size: residual scale for angles and the tolerance.
    fn scale(&self) -> f64 {
        let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
        for &i in &self.points {
            for k in 0..2 {
                lo[k] = lo[k].min(self.x[i + k]);
                hi[k] = hi[k].max(self.x[i + k]);
            }
        }
        let mut s: f64 = if self.points.is_empty() { 0.0 } else { (hi[0] - lo[0]).max(hi[1] - lo[1]) };
        for c in &self.circles {
            s = s.max(2.0 * self.x[c.r].abs());
        }
        s.max(1.0)
    }

    /// Solves from the current geometry.
    pub fn solve(&mut self, opts: &Options) -> Report {
        let w = vec![1.0; self.x.len()];
        self.solve_weighted(&w, opts)
    }

    /// Starts a drag of `p` at the current pose.
    pub fn start_drag(&self, p: PointId, opts: &Options) -> Drag {
        let branches = self.branches();
        let (sub, map) = self.drag_component(p, &branches);
        let scale = self.scale();
        let frame = drag::PressFrame::new(&sub, p, scale);
        Drag {
            point: p, opts: *opts, last_rounds: 0, last_scale: scale,
            press: self.x.clone(), sub, map, branches, frame, kept: None, layout: Layout::of(self),
        }
    }

    #[cfg(test)]
    fn start_drag_whole(&self, p: PointId, opts: &Options) -> Drag {
        let branches = self.branches();
        let sub = self.clone();
        let map = (0..self.x.len()).collect();
        let scale = self.scale();
        let frame = drag::PressFrame::new(&sub, p, scale);
        Drag {
            point: p, opts: *opts, last_rounds: 0, last_scale: scale,
            press: self.x.clone(), sub, map, branches, frame, kept: None, layout: Layout::of(self),
        }
    }

    /// Stop at fixed points other than the dragged point, keeping those endpoints and their Fix rows.
    /// The null space has zero rows at a fixed point, so mechanisms joined only there move independently.
    /// A sketch that no fixed point splits gives `map = 0..n` and a sub-system equal to the sketch field by field.
    fn drag_component(&self, p: PointId, branches: &[f64]) -> (System, Vec<usize>) {
        fn root(parents: &mut [usize], mut node: usize) -> usize {
            while parents[node] != node {
                parents[node] = parents[parents[node]];
                node = parents[node];
            }
            node
        }

        // A point's x and y share a node. Each radius or other unknown starts on its own.
        let mut parents: Vec<_> = (0..self.x.len()).collect();
        for &x in &self.points {
            parents[x + 1] = x;
        }
        let mut fixed = vec![false; self.x.len()];
        for (ci, c) in self.constraints.iter().enumerate() {
            if let Constraint::Fix(q, _) = *c {
                if !self.is_driven(ci) {
                    let x = self.points[q.0];
                    fixed[x..x + 2].fill(q != p);
                }
            }
        }
        let scale = self.scale();
        let mut locals = Vec::with_capacity(self.constraints.len());
        for (ci, c) in self.constraints.iter().enumerate() {
            if self.is_driven(ci) {
                locals.push(Vec::new());
                continue;
            }
            let mut ctx = Ctx { x: &self.x, sys: self, locals: Vec::new() };
            let _ = ctx.residuals(c, scale, branches[ci]);
            let mut free = ctx.locals.iter().copied().filter(|&g| !fixed[g]);
            if let Some(first) = free.next() {
                let first_root = root(&mut parents, first);
                for g in free {
                    let other_root = root(&mut parents, g);
                    parents[other_root] = first_root;
                }
            }
            locals.push(ctx.locals);
        }

        let component = root(&mut parents, self.points[p.0]);
        let mut included = vec![false; self.x.len()];
        included[component] = true;
        for vars in &locals {
            if vars.iter().any(|&g| root(&mut parents, g) == component) {
                for &g in vars {
                    if fixed[g] {
                        included[root(&mut parents, g)] = true;
                    }
                }
            }
        }
        let mut map = Vec::new();
        let mut inverse = vec![usize::MAX; self.x.len()];
        for (g, index) in inverse.iter_mut().enumerate() {
            if included[root(&mut parents, g)] {
                *index = map.len();
                map.push(g);
            }
        }
        let sub = System {
            x: map.iter().map(|&g| self.x[g]).collect(),
            points: self.points.iter().map(|&g| inverse[g]).collect(),
            lines: self.lines.clone(),
            circles: self.circles.iter().map(|c| Circle { r: inverse[c.r], ..*c }).collect(),
            arcs: self.arcs.clone(),
            constraints: self.constraints.iter().enumerate().zip(locals).filter_map(|((ci, &c), vars)| {
                (!self.is_driven(ci) && vars.iter().all(|&g| inverse[g] != usize::MAX)).then_some(c)
            }).collect(),
            driven: Vec::new(),
            line_construction: self.line_construction.clone(),
            circle_construction: self.circle_construction.clone(),
            arc_construction: self.arc_construction.clone(),
        };
        (sub, map)
    }

    /// Drags `p` in one move and returns its [`DragReport`]. Use [`Self::start_drag`]
    /// and [`Drag::to`] for a session with a full report available from [`Drag::report`].
    pub fn drag(&mut self, p: PointId, target: P2, opts: &Options) -> DragReport {
        let mut drag = self.start_drag(p, opts);
        drag.to(self, target)
    }

    /// Branch signs per constraint, from the current geometry.
    fn branches(&self) -> Vec<f64> {
        let sign = |v: f64| if v < 0.0 { -1.0 } else { 1.0 };
        self.constraints.iter().enumerate().map(|(ci, c)| match *c {
            _ if self.is_driven(ci) => 0.0,
            Constraint::Tangent(l, c) => {
                let (a, b, ctr) = (self.at(self.lines[l.0].a), self.at(self.lines[l.0].b), self.at(self.circles[c.0].center));
                sign((b[0] - a[0]) * (ctr[1] - a[1]) - (b[1] - a[1]) * (ctr[0] - a[0]))
            }
            Constraint::PointLineDistance(p, l, _) => {
                let (a, b, q) = (self.at(self.lines[l.0].a), self.at(self.lines[l.0].b), self.at(p));
                sign((b[0] - a[0]) * (q[1] - a[1]) - (b[1] - a[1]) * (q[0] - a[0]))
            }
            Constraint::TangentCircles(c1, c2) => {
                let (p, q) = (self.at(self.circles[c1.0].center), self.at(self.circles[c2.0].center));
                let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt();
                let (r1, r2) = (self.radius(c1), self.radius(c2));
                // 0: external; ±1: internal with the sign of r1 - r2.
                if (d - (r1 + r2)).abs() <= (d - (r1 - r2).abs()).abs() { 0.0 } else { sign(r1 - r2) }
            }
            _ => 0.0,
        }).collect()
    }

    fn solve_weighted(&mut self, w: &[f64], opts: &Options) -> Report {
        let scale = self.scale();
        let tol = opts.tolerance * scale;
        let branches = self.branches();
        let (r, jac, rows, iterations) = self.iterate_weighted(w, scale, &branches, tol, opts.max_iterations);
        self.report_from(r, jac, rows, iterations, tol, scale, &branches)
    }

    /// The Jacobian's QR at a generic pose near the current one: every unknown moves by
    /// 1e-5 · scale times its own fixed factor in ±[0.25, 1], far above the rank cut and far
    /// below the sketch. A dependency that holds only at a fold of the current pose is gone here.
    fn generic_qr(&self, scale: f64, branches: &[f64]) -> DragQr {
        let h = 1e-5 * scale;
        let x: Vec<f64> = self.x.iter().enumerate().map(|(j, &v)| {
            // SplitMix64 of the unknown's index.
            let mut z = (j as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            let factor = 0.25 + 0.75 * ((z >> 11) as f64 / (1u64 << 53) as f64);
            v + if z & 1 == 0 { h * factor } else { -h * factor }
        }).collect();
        let (_, jac, _) = self.evaluate(&x, scale, branches);
        DragQr::new(&jac, x.len())
    }

    #[allow(clippy::too_many_arguments)]
    fn report_from(
        &self, r: Vec<f64>, jac: Jac, rows: Vec<usize>, iterations: usize, tol: f64, scale: f64, branches: &[f64],
    ) -> Report {
        let n = self.x.len();
        let (residual, converged, failing) = residual_status(&r, &rows, tol);
        #[cfg(test)]
        work::add(|w| w.report_qr += 1);
        let qr = DragQr::new(&jac, n);
        let dof = n - qr.rank();
        let determined = (0..n).map(|j| qr.determined(j)).collect();
        let mut redundant = qr.redundant_rows(&jac);
        for row in &mut redundant {
            *row = rows[*row];
        }
        redundant.dedup();
        #[cfg(test)]
        assert_eq!(redundant, redundant_constraints(&jac.dense(), &rows, n), "the QR's redundant constraints must match the row-order sweep");
        let conflicts = conflict_groups(&qr, &jac, &r, &rows, &failing, converged, || self.generic_qr(scale, branches));
        let conflicting_groups = conflicts.iter().filter(|g| g.kind != ConflictKind::Redundant).count();
        let status = if !converged || conflicting_groups > 0 {
            ConstraintStatus::OverConstrainedConflicting { conflicting_groups }
        } else if !redundant.is_empty() {
            ConstraintStatus::OverConstrainedRedundant { dof, redundant: redundant.len() }
        } else if dof == 0 {
            ConstraintStatus::WellConstrained
        } else {
            ConstraintStatus::UnderConstrained { dof }
        };
        let point_freedoms = self.points.iter().enumerate().map(|(i, &x)| {
            let (dof, axes) = qr.point_freedom(x);
            PointFreedom { point: PointId(i), dof, axes }
        }).collect();
        let circle_freedoms = self.circles.iter().enumerate().map(|(i, c)| {
            let (center_dof, center_axes) = qr.point_freedom(self.points[c.center.0]);
            CircleFreedom { circle: CircleId(i), center_dof, center_axes, radius_free: qr.unknown_free(c.r) }
        }).collect();
        let driven_values = self.constraints.iter().enumerate()
            .filter(|&(ci, _)| self.is_driven(ci))
            .filter_map(|(ci, c)| self.measure_constraint(c).map(|v| (ci, v)))
            .collect();
        Report {
            converged, iterations, residual, dof, determined, redundant, failing,
            status, conflicts, point_freedoms, circle_freedoms, driven_values,
        }
    }

    /// Moves every unknown that exactly one driving `Fix`, `FixX` or `FixY` holds to its target
    /// and returns which unknowns those are. An unknown held twice is left to the iteration.
    fn pin_fixed(&mut self) -> Vec<bool> {
        let n = self.x.len();
        let mut pins: Vec<(usize, usize, f64)> = Vec::new();
        for (ci, c) in self.constraints.iter().enumerate() {
            if self.is_driven(ci) {
                continue;
            }
            match *c {
                Constraint::Fix(p, at) => {
                    let i = self.points[p.0];
                    pins.extend([(ci, i, at[0]), (ci, i + 1, at[1])]);
                }
                Constraint::FixX(p, x) => pins.push((ci, self.points[p.0], x)),
                Constraint::FixY(p, y) => pins.push((ci, self.points[p.0] + 1, y)),
                _ => {}
            }
        }
        let mut holds = vec![0u8; n];
        for &(_, var, target) in &pins {
            holds[var] = holds[var].saturating_add(if target.is_finite() { 1 } else { 2 });
        }
        let mut fixed = vec![false; n];
        for group in pins.chunk_by(|a, b| a.0 == b.0) {
            if group.iter().all(|&(_, var, _)| holds[var] == 1) {
                for &(_, var, target) in group {
                    fixed[var] = true;
                    self.x[var] = target;
                }
            }
        }
        fixed
    }

    /// The weighted, damped min-norm Newton iteration of [`Self::solve_weighted`] without its
    /// report: the last residuals, Jacobian, each row's constraint and the iteration count.
    fn iterate_weighted(
        &mut self, w: &[f64], scale: f64, branches: &[f64], tol: f64, max_iterations: usize,
    ) -> (Vec<f64>, Jac, Vec<usize>, usize) {
        let n = self.x.len();
        if max_iterations == 0 {
            // Nothing may move, pinned unknowns included: the pose is read as drawn.
            let (r, jac, rows) = self.evaluate(&self.x, scale, branches);
            return (r, jac, rows, 0);
        }
        // Pinned unknowns sit at their targets and are held: the rows on them see constants, so
        // groups that share only a pinned point solve apart and never move it.
        let fixed = self.pin_fixed();
        let winv: Vec<f64> = w.iter().zip(&fixed).map(|(w, &fixed)| if fixed { 0.0 } else { 1.0 / w }).collect();
        let (mut r, mut jac, mut rows) = self.evaluate(&self.x, scale, branches);
        // The rows' unknowns do not change with the pose, so one split serves every iteration.
        let mut components = sparse::split_components(n, &jac, &fixed);
        components.retain(|c| c.vars.iter().any(|&var| !fixed[var]));
        let mut cache = sparse::RcmCache::default();
        let mut y = vec![0.0; r.len()];
        let (mut rhs, mut part) = (Vec::new(), Vec::new());
        let mut lambda = 1e-9;
        let mut iterations = 0;
        while !components.is_empty() && iterations < max_iterations && max_abs(&r) > tol {
            iterations += 1;
            // A = J W⁻¹ Jᵀ, one block per component.
            let blocks: Vec<sparse::SymCsc> = components.iter().map(|c| {
                let slices: Vec<sparse::RowSlice> = c.rows.iter().map(|&i| jac.row(i)).collect();
                sparse::form_normal_matrix(c.rows.len(), n, &slices, &winv)
            }).collect();
            let max_diag = blocks.iter().fold(0.0, |m: f64, a| m.max(a.max_diag()));
            let cost = dot(&r, &r);
            let mut accepted = false;
            while lambda < 1e12 {
                let shift = lambda * max_diag.max(1e-30) + 1e-14 * max_diag;
                let solved = components.iter().zip(&blocks).all(|(c, a)| {
                    rhs.clear();
                    rhs.extend(c.rows.iter().map(|&i| r[i]));
                    part.clear();
                    part.resize(rhs.len(), 0.0);
                    let ok = sparse::solve_spd_shifted(a, shift, &rhs, &mut part, &mut cache);
                    for (&i, &v) in c.rows.iter().zip(&part) {
                        y[i] = v;
                    }
                    ok
                });
                if solved {
                    let mut trial = self.x.clone();
                    for c in &components {
                        for &i in &c.rows {
                            for &(var, value) in jac.row(i) {
                                trial[var] -= winv[var] * value * y[i];
                            }
                        }
                    }
                    let (tr, tj, trows) = self.evaluate(&trial, scale, branches);
                    if dot(&tr, &tr) < cost {
                        self.x = trial;
                        r = tr;
                        jac = tj;
                        rows = trows;
                        lambda = (lambda * 0.1).max(1e-12);
                        accepted = true;
                        break;
                    }
                }
                lambda *= 10.0;
            }
            if !accepted {
                break;
            }
        }
        (r, jac, rows, iterations)
    }

    /// Residuals, their Jacobian in compressed rows, and each row's constraint index.
    fn evaluate(&self, x: &[f64], scale: f64, branches: &[f64]) -> (Vec<f64>, Jac, Vec<usize>) {
        let n = x.len();
        let row_capacity = 2 * self.constraints.len();
        let mut r = Vec::with_capacity(row_capacity);
        let mut rows = Vec::with_capacity(row_capacity);
        let mut jac = Jac {
            n,
            start: Vec::with_capacity(row_capacity + 1),
            pairs: Vec::with_capacity(4 * row_capacity),
        };
        jac.start.push(0);
        let mut locals = Vec::with_capacity(8);
        for (ci, c) in self.constraints.iter().enumerate() {
            if self.is_driven(ci) {
                continue;
            }
            locals.clear();
            let mut ctx = Ctx { x, sys: self, locals };
            let out = ctx.residuals(c, scale, branches[ci]);
            for d in out.iter() {
                r.push(d.v);
                let base = jac.pairs.len();
                for (k, &var) in ctx.locals.iter().enumerate() {
                    jac.pairs.push((var, 0.0 + d.g[k]));
                }
                if !jac.pairs[base..].windows(2).all(|w| w[0].0 < w[1].0) {
                    jac.pairs[base..].sort_unstable_by_key(|&(var, _)| var);
                }
                jac.start.push(jac.pairs.len());
                rows.push(ci);
            }
            locals = ctx.locals;
        }
        #[cfg(test)]
        work::add(|w| w.evaluate += r.len() as u64 * n as u64);
        (r, jac, rows)
    }

    #[cfg(test)]
    fn evaluate_dense(&self, x: &[f64], scale: f64, branches: &[f64]) -> (Vec<f64>, Vec<f64>, Vec<usize>) {
        let n = x.len();
        let (mut r, mut jac, mut rows) = (Vec::new(), Vec::new(), Vec::new());
        for (ci, c) in self.constraints.iter().enumerate() {
            if self.is_driven(ci) {
                continue;
            }
            let mut ctx = Ctx { x, sys: self, locals: Vec::new() };
            let out = ctx.residuals(c, scale, branches[ci]);
            for d in out.iter() {
                r.push(d.v);
                let base = jac.len();
                jac.resize(base + n, 0.0);
                for (k, &var) in ctx.locals.iter().enumerate() {
                    jac[base + var] += d.g[k];
                }
                rows.push(ci);
            }
        }
        (r, jac, rows)
    }
}

/// Each row stores its constraint's locals sorted by unknown, including pairs with an exact zero.
/// Values accumulate as `0.0 + g` as in the dense matrix, so a −0 derivative is stored as +0.
/// Expanding with `dense()` reproduces the row-major matrix bit for bit.
#[derive(Clone, Debug)]
struct Jac {
    n: usize,
    start: Vec<usize>,
    pairs: Vec<(usize, f64)>,
}

impl Jac {
    fn rows(&self) -> usize {
        self.start.len() - 1
    }

    fn row(&self, i: usize) -> &[(usize, f64)] {
        &self.pairs[self.start[i]..self.start[i + 1]]
    }

    #[cfg(test)]
    fn dense(&self) -> Vec<f64> {
        let mut dense = vec![0.0; self.rows() * self.n];
        for i in 0..self.rows() {
            let base = i * self.n;
            for &(var, value) in self.row(i) {
                dense[base + var] = value;
            }
        }
        dense
    }
}

/// Dual number with derivatives over up to 8 local unknowns.
#[derive(Clone, Copy, Debug)]
struct D {
    v: f64,
    g: [f64; 8],
}

impl D {
    fn c(v: f64) -> D {
        D { v, g: [0.0; 8] }
    }
    fn map(self, v: f64, dv: f64) -> D {
        let mut g = self.g;
        for x in &mut g {
            *x *= dv;
        }
        D { v, g }
    }
    fn sqrt(self) -> D {
        let s = self.v.max(1e-300).sqrt();
        self.map(s, 0.5 / s)
    }
    fn atan2(self, x: D) -> D {
        let den = (self.v * self.v + x.v * x.v).max(1e-300);
        let mut g = [0.0; 8];
        for k in 0..8 {
            g[k] = (x.v * self.g[k] - self.v * x.g[k]) / den;
        }
        D { v: self.v.atan2(x.v), g }
    }
}

impl std::ops::Add for D {
    type Output = D;
    fn add(self, o: D) -> D {
        let mut g = self.g;
        for k in 0..8 {
            g[k] += o.g[k];
        }
        D { v: self.v + o.v, g }
    }
}
impl std::ops::Sub for D {
    type Output = D;
    fn sub(self, o: D) -> D {
        let mut g = self.g;
        for k in 0..8 {
            g[k] -= o.g[k];
        }
        D { v: self.v - o.v, g }
    }
}
impl std::ops::Mul for D {
    type Output = D;
    fn mul(self, o: D) -> D {
        let mut g = [0.0; 8];
        for k in 0..8 {
            g[k] = self.g[k] * o.v + self.v * o.g[k];
        }
        D { v: self.v * o.v, g }
    }
}
impl std::ops::Div for D {
    type Output = D;
    fn div(self, o: D) -> D {
        let mut g = [0.0; 8];
        let inv = 1.0 / o.v;
        for k in 0..8 {
            g[k] = (self.g[k] - self.v * inv * o.g[k]) * inv;
        }
        D { v: self.v * inv, g }
    }
}
impl std::ops::Mul<f64> for D {
    type Output = D;
    fn mul(self, s: f64) -> D {
        self.map(self.v * s, s)
    }
}
impl std::ops::Sub<f64> for D {
    type Output = D;
    fn sub(self, s: f64) -> D {
        D { v: self.v - s, g: self.g }
    }
}

type V2 = (D, D);

fn cross(a: V2, b: V2) -> D {
    a.0 * b.1 - a.1 * b.0
}
fn dotd(a: V2, b: V2) -> D {
    a.0 * b.0 + a.1 * b.1
}
fn sub(a: V2, b: V2) -> V2 {
    (a.0 - b.0, a.1 - b.1)
}
fn len(a: V2) -> D {
    dotd(a, a).sqrt()
}

struct Ctx<'a> {
    x: &'a [f64],
    sys: &'a System,
    locals: Vec<usize>,
}

impl<'a> Ctx<'a> {
    fn var(&mut self, i: usize) -> D {
        let k = match self.locals.iter().position(|&l| l == i) {
            Some(k) => k,
            None => {
                self.locals.push(i);
                self.locals.len() - 1
            }
        };
        let mut d = D::c(self.x[i]);
        d.g[k] = 1.0;
        d
    }
    fn pt(&mut self, p: PointId) -> V2 {
        let i = self.sys.points[p.0];
        (self.var(i), self.var(i + 1))
    }
    fn line(&mut self, l: LineId) -> (V2, V2) {
        let Line { a, b } = self.sys.lines[l.0];
        (self.pt(a), self.pt(b))
    }
    fn circle(&mut self, c: CircleId) -> (V2, D) {
        let Circle { center, r } = self.sys.circles[c.0];
        (self.pt(center), self.var(r))
    }

    fn residuals(&mut self, c: &Constraint, scale: f64, branch: f64) -> Vec<D> {
        use Constraint::*;
        match *c {
            Coincident(p, q) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![a.0 - b.0, a.1 - b.1]
            }
            Fix(p, at) => {
                let a = self.pt(p);
                vec![a.0 - at[0], a.1 - at[1]]
            }
            Horizontal(l) => {
                let (a, b) = self.line(l);
                vec![b.1 - a.1]
            }
            Vertical(l) => {
                let (a, b) = self.line(l);
                vec![b.0 - a.0]
            }
            HorizontalPoints(p, q) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![b.1 - a.1]
            }
            VerticalPoints(p, q) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![b.0 - a.0]
            }
            Parallel(l1, l2) => {
                let (a, b) = self.line(l1);
                let (c, d) = self.line(l2);
                let (u, v) = (sub(b, a), sub(d, c));
                vec![cross(u, v) / (len(u) * len(v)) * scale]
            }
            Perpendicular(l1, l2) => {
                let (a, b) = self.line(l1);
                let (c, d) = self.line(l2);
                let (u, v) = (sub(b, a), sub(d, c));
                vec![dotd(u, v) / (len(u) * len(v)) * scale]
            }
            EqualLength(l1, l2) => {
                let (a, b) = self.line(l1);
                let (c, d) = self.line(l2);
                vec![len(sub(b, a)) - len(sub(d, c))]
            }
            EqualRadius(c1, c2) => {
                let (_, r1) = self.circle(c1);
                let (_, r2) = self.circle(c2);
                vec![r1 - r2]
            }
            Tangent(l, c) => {
                let (a, b) = self.line(l);
                let (ctr, r) = self.circle(c);
                let u = sub(b, a);
                vec![cross(u, sub(ctr, a)) / len(u) - r * branch]
            }
            TangentAt(l, c, p) => {
                let (a, b) = self.line(l);
                // The radius does not enter. Reading it would make a ninth unknown when p is its own point.
                let ctr = self.pt(self.sys.circles[c.0].center);
                let q = self.pt(p);
                let u = sub(b, a);
                vec![dotd(u, sub(q, ctr)) / len(u)]
            }
            TangentCircles(c1, c2) => {
                let (p, r1) = self.circle(c1);
                let (q, r2) = self.circle(c2);
                let d = len(sub(p, q));
                if branch == 0.0 { vec![d - (r1 + r2)] } else { vec![d - (r1 - r2) * branch] }
            }
            PointOnLine(p, l) => {
                let q = self.pt(p);
                let (a, b) = self.line(l);
                let u = sub(b, a);
                vec![cross(u, sub(q, a)) / len(u)]
            }
            PointOnCircle(p, c) => {
                let q = self.pt(p);
                let (ctr, r) = self.circle(c);
                vec![len(sub(q, ctr)) - r]
            }
            Midpoint(p, l) => {
                let q = self.pt(p);
                let (a, b) = self.line(l);
                vec![q.0 * 2.0 - (a.0 + b.0), q.1 * 2.0 - (a.1 + b.1)]
            }
            Symmetric(p, q, l) => {
                let (s, t) = (self.pt(p), self.pt(q));
                let (a, b) = self.line(l);
                let u = sub(b, a);
                let m = ((s.0 + t.0) * 0.5, (s.1 + t.1) * 0.5);
                vec![cross(u, sub(m, a)) / len(u), dotd(sub(t, s), u) / len(u)]
            }
            Distance(p, q, v) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![len(sub(b, a)) - v]
            }
            DistanceX(p, q, v) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![b.0 - a.0 - v]
            }
            DistanceY(p, q, v) => {
                let (a, b) = (self.pt(p), self.pt(q));
                vec![b.1 - a.1 - v]
            }
            PointLineDistance(p, l, v) => {
                let q = self.pt(p);
                let (a, b) = self.line(l);
                let u = sub(b, a);
                vec![cross(u, sub(q, a)) / len(u) * branch - v]
            }
            Length(l, v) => {
                let (a, b) = self.line(l);
                vec![len(sub(b, a)) - v]
            }
            Radius(c, v) => {
                let (_, r) = self.circle(c);
                vec![r - v]
            }
            Angle(l1, l2, v) => {
                let (a, b) = self.line(l1);
                let (c, d) = self.line(l2);
                let (u, w) = (sub(b, a), sub(d, c));
                let phi = cross(u, w).atan2(dotd(u, w));
                // Wrapped to (-pi, pi]: the value jumps only half a turn
                // away from the solution, the slope is unchanged.
                let mut e = phi - v;
                e.v = (e.v + PI).rem_euclid(2.0 * PI) - PI;
                vec![e * scale]
            }
            FixX(p, x) => {
                // Only the x unknown enters, so a pinned x leaves the point's y to its own rows.
                let i = self.sys.points[p.0];
                vec![self.var(i) - x]
            }
            FixY(p, y) => {
                let i = self.sys.points[p.0];
                vec![self.var(i + 1) - y]
            }
            Collinear(l1, l2) => {
                let (a, b) = self.line(l1);
                let (c, d) = self.line(l2);
                let u = sub(b, a);
                vec![cross(u, sub(c, a)) / len(u), cross(u, sub(d, a)) / len(u)]
            }
            Concentric(c1, c2) => {
                // The radii do not enter.
                let p = self.pt(self.sys.circles[c1.0].center);
                let q = self.pt(self.sys.circles[c2.0].center);
                vec![p.0 - q.0, p.1 - q.1]
            }
            Diameter(c, v) => {
                let (_, r) = self.circle(c);
                vec![r * 2.0 - v]
            }
            ArcAngle(a, v) => {
                let Arc { circle, start, end } = self.sys.arcs[a.0];
                let ctr = self.pt(self.sys.circles[circle.0].center);
                let (u, w) = (sub(self.pt(start), ctr), sub(self.pt(end), ctr));
                let phi = cross(u, w).atan2(dotd(u, w));
                // Wrapped like `Angle`, so a sweep past half a turn has the same root.
                let mut e = phi - v;
                e.v = (e.v + PI).rem_euclid(2.0 * PI) - PI;
                vec![e * scale]
            }
            TangentArcs(a1, a2, p) => {
                let c1 = self.pt(self.sys.circles[self.sys.arcs[a1.0].circle.0].center);
                let c2 = self.pt(self.sys.circles[self.sys.arcs[a2.0].circle.0].center);
                let q = self.pt(p);
                let (u, w) = (sub(q, c1), sub(q, c2));
                vec![cross(u, w) / (len(u) * len(w)) * scale]
            }
        }
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn max_abs(a: &[f64]) -> f64 {
    a.iter().fold(0.0, |m, v| m.max(v.abs()))
}

/// The dependent sets among the rows, and the failing constraints no dependency explains.
///
/// 1. Each dependent row of the QR gives one left null vector y of J. Its support is a set of
///    constraints one of which the others imply: redundant if their residuals agree along y,
///    else conflicting.
/// 2. On a solve that did not converge, a conflicting set is checked against the QR at a generic
///    pose (`generic`, built only then). No more rank there: the dependency is structural and
///    stays conflicting. Full row rank there: it exists only at the fold the solve stalled on,
///    so the set is geometrically impossible. In between, a set is impossible when its y leaves
///    the generic left null space, by angle or by its share of yᵀr.
/// 3. The failing constraints that no conflicting or impossible set holds are joined where their
///    gradients touch, and each joined set is reported once as geometrically impossible, with
///    the constraints whose gradients touch it. A residual a stalled iteration leaves behind is
///    not failing here: the step test compares sums of squares, so beside a conflict of size
///    |r| it cannot settle a row below about 1e-8 |r|.
fn conflict_groups(
    qr: &DragQr, jac: &Jac, r: &[f64], rows: &[usize], failing: &[usize], converged: bool,
    generic: impl FnOnce() -> DragQr,
) -> Vec<ConflictGroup> {
    let m = jac.rows();
    let mut groups = Vec::new();
    let mut circuits = Vec::new();
    for y in qr.dependencies(m) {
        let cut = 1e-7 * max_abs(&y);
        let mut constraints: Vec<usize> = (0..m).filter(|&i| y[i].abs() > cut).map(|i| rows[i]).collect();
        constraints.sort_unstable();
        constraints.dedup();
        let inconsistency = dot(&y, r).abs() / dot(&y, &y).sqrt();
        let kind = if inconsistency <= 1e-5 { ConflictKind::Redundant } else { ConflictKind::Conflicting };
        if kind == ConflictKind::Conflicting {
            circuits.push((groups.len(), y));
        }
        groups.push(ConflictGroup { kind, constraints, inconsistency });
    }
    if !converged && !circuits.is_empty() {
        let generic = generic();
        let generic_rank = generic.rank();
        if generic_rank > qr.rank() && generic_rank == m {
            for (group, _) in &circuits {
                groups[*group].kind = ConflictKind::GeometricallyImpossible;
            }
        } else if generic_rank > qr.rank() {
            // An orthonormal basis of the generic left null space, by two Gram-Schmidt passes.
            let mut basis: Vec<Vec<f64>> = Vec::new();
            for mut u in generic.dependencies(m) {
                let length = dot(&u, &u).sqrt();
                u.iter_mut().for_each(|v| *v /= length);
                for _ in 0..2 {
                    for b in &basis {
                        let along = dot(b, &u);
                        u.iter_mut().zip(b).for_each(|(v, b)| *v -= along * b);
                    }
                }
                let length = dot(&u, &u).sqrt();
                if length > 1e-12 {
                    u.iter_mut().for_each(|v| *v /= length);
                    basis.push(u);
                }
            }
            for (group, y) in &circuits {
                let mut out = y.clone();
                for b in &basis {
                    let along = dot(b, &out);
                    out.iter_mut().zip(b).for_each(|(v, b)| *v -= along * b);
                }
                let angle = (dot(&out, &out) / dot(y, y)).sqrt();
                let share = dot(&out, r).abs() / dot(y, r).abs();
                if angle > 0.1 || share > 0.1 {
                    groups[*group].kind = ConflictKind::GeometricallyImpossible;
                }
            }
        }
    }

    let stall_noise = 1e-6 * max_abs(r);
    let open: Vec<usize> = failing.iter().copied().filter(|&f| {
        (0..m).any(|i| rows[i] == f && r[i].abs() > stall_noise)
            && !groups.iter().any(|g| g.kind != ConflictKind::Redundant && g.constraints.contains(&f))
    }).collect();
    if open.is_empty() {
        return groups;
    }
    const NONE: usize = usize::MAX;
    let mut slot = vec![NONE; rows.iter().max().map_or(0, |&c| c + 1)];
    for (k, &f) in open.iter().enumerate() {
        slot[f] = k;
    }
    let mut own: Vec<Vec<usize>> = vec![Vec::new(); open.len()];
    let mut by_var: Vec<Vec<usize>> = vec![Vec::new(); jac.n];
    for i in 0..m {
        if slot[rows[i]] != NONE {
            own[slot[rows[i]]].push(i);
        }
        for &(var, _) in jac.row(i) {
            by_var[var].push(i);
        }
    }
    // Two rows touch if their gradients have an inner product above rounding noise.
    let touch = |i: usize, o: usize| {
        let (a, b) = (jac.row(i), jac.row(o));
        let (mut ia, mut ib, mut sum) = (0, 0, 0.0);
        while ia < a.len() && ib < b.len() {
            match a[ia].0.cmp(&b[ib].0) {
                std::cmp::Ordering::Less => ia += 1,
                std::cmp::Ordering::Greater => ib += 1,
                std::cmp::Ordering::Equal => {
                    sum += a[ia].1 * b[ib].1;
                    ia += 1;
                    ib += 1;
                }
            }
        }
        let a2: f64 = a.iter().map(|&(_, v)| v * v).sum();
        let b2: f64 = b.iter().map(|&(_, v)| v * v).sum();
        sum.abs() > 1e-12 * (a2 * b2).sqrt()
    };
    // Each open constraint's neighbours: itself and the constraints with a row touching its own.
    let near: Vec<Vec<usize>> = own.iter().map(|own| {
        let mut near_rows: Vec<usize> = own.iter()
            .flat_map(|&o| jac.row(o).iter().flat_map(|&(var, _)| by_var[var].iter().copied()).map(move |i| (i, o)))
            .filter(|&(i, o)| i == o || touch(i, o))
            .map(|(i, _)| i)
            .collect();
        near_rows.extend(own);
        let mut near: Vec<usize> = near_rows.into_iter().map(|i| rows[i]).collect();
        near.sort_unstable();
        near.dedup();
        near
    }).collect();
    fn root(parent: &mut [usize], mut k: usize) -> usize {
        while parent[k] != k {
            parent[k] = parent[parent[k]];
            k = parent[k];
        }
        k
    }
    let mut parent: Vec<usize> = (0..open.len()).collect();
    for (k, near) in near.iter().enumerate() {
        for &c in near {
            if slot[c] != NONE {
                let (a, b) = (root(&mut parent, k), root(&mut parent, slot[c]));
                // The lower index leads, so groups come out in the order of their first constraint.
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    for lead in 0..open.len() {
        if root(&mut parent, lead) != lead {
            continue;
        }
        let (mut constraints, mut inconsistency) = (Vec::new(), 0.0f64);
        for k in lead..open.len() {
            if root(&mut parent, k) == lead {
                constraints.extend(&near[k]);
                inconsistency = own[k].iter().fold(inconsistency, |worst, &i| worst.max(r[i].abs()));
            }
        }
        constraints.sort_unstable();
        constraints.dedup();
        groups.push(ConflictGroup { kind: ConflictKind::GeometricallyImpossible, constraints, inconsistency });
    }
    groups
}

fn residual_status(r: &[f64], rows: &[usize], tol: f64) -> (f64, bool, Vec<usize>) {
    let residual = max_abs(r);
    let converged = residual <= tol;
    let failing = if converged {
        Vec::new()
    } else {
        let mut f: Vec<usize> = rows.iter().zip(r).filter(|(_, v)| v.abs() > tol).map(|(c, _)| *c).collect();
        f.dedup();
        f
    };
    (residual, converged, failing)
}

/// Pivot cut of the drag's QR, relative to the first pivot (Q7).
const RANK_CUT: f64 = 1e-9;

/// Column-pivoted Householder QR of Jᵀ. The independent columns give the drag
/// its constraint normals Y. Each stores R above the tail of its reflector.
#[derive(Clone, Debug)]
struct DragQr {
    columns: Vec<Vec<f64>>,
    /// Original row index of each column, in pivot order.
    order: Vec<usize>,
    tau: Vec<f64>,
    /// Columns of Z, the orthonormal directions in which the drag can move to first order.
    z: Vec<Vec<f64>>,
}

impl DragQr {
    /// Keep pivots larger than 1e-9 times the first pivot's magnitude.
    fn new(jac: &Jac, n: usize) -> Self {
        #[cfg(test)]
        work::add(|w| w.qr += 1);
        let m = if n == 0 { 0 } else { jac.rows() };
        let mut columns = Vec::with_capacity(m);
        for i in 0..m {
            let mut column = vec![0.0; n];
            for &(var, value) in jac.row(i) {
                column[var] = value;
            }
            columns.push(column);
        }
        let mut order: Vec<usize> = (0..m).collect();
        let mut tau = Vec::new();
        for k in 0..n.min(columns.len()) {
            let (mut best, mut squared) = (k, 0.0);
            for (j, col) in columns.iter().enumerate().skip(k) {
                let length2 = dot(&col[k..], &col[k..]);
                if length2 > squared {
                    (best, squared) = (j, length2);
                }
            }
            let length = squared.sqrt();
            if length == 0.0 || (k > 0 && length <= RANK_CUT * columns[0][0].abs()) {
                break;
            }
            columns.swap(k, best);
            order.swap(k, best);
            let (done, trailing) = columns.split_at_mut(k + 1);
            let v = &mut done[k];
            let first = v[k];
            let pivot = -length.copysign(first);
            let t = (pivot - first) / pivot;
            for entry in &mut v[k + 1..] {
                *entry /= first - pivot;
            }
            v[k] = pivot;
            tau.push(t);
            for col in trailing {
                Self::reflect(v, t, k, col);
            }
        }
        let rank = tau.len();
        let mut qr = Self { columns, order, tau, z: Vec::with_capacity(n - rank) };
        for j in rank..n {
            let mut v = vec![0.0; n];
            v[j] = 1.0;
            qr.apply_q(&mut v);
            qr.z.push(v);
        }
        qr
    }

    fn reflect(v: &[f64], tau: f64, k: usize, x: &mut [f64]) {
        let a = tau * (x[k] + dot(&v[k + 1..], &x[k + 1..]));
        x[k] -= a;
        for (xi, vi) in x[k + 1..].iter_mut().zip(&v[k + 1..]) {
            *xi -= a * vi;
        }
    }

    fn apply_q(&self, x: &mut [f64]) {
        for k in (0..self.rank()).rev() {
            Self::reflect(&self.columns[k], self.tau[k], k, x);
        }
    }

    fn rank(&self) -> usize {
        self.tau.len()
    }

    /// Returns the redundant Jacobian rows in ascending order. The last significant row in a
    /// dependency is implied by earlier rows. Eliminating it from the other dependencies
    /// recovers those earlier-row relations regardless of the QR's pivot order.
    fn redundant_rows(&self, jac: &Jac) -> Vec<usize> {
        #[cfg(test)]
        work::add(|w| w.redundant += 1);
        let m = jac.rows();
        let rank = self.rank();
        if rank == m {
            return Vec::new();
        }
        if jac.n == 0 {
            return (0..m).collect();
        }
        let norms: Vec<_> = (0..m).map(|i| {
            jac.row(i).iter().map(|&(_, value)| value * value).sum::<f64>().sqrt()
        }).collect();
        let mut redundant = Vec::with_capacity(m - rank);
        let mut dependencies = Vec::new();
        for j in rank..m {
            let d = self.order[j];
            if norms[d] == 0.0 {
                redundant.push(d);
                continue;
            }
            // Back-substitute the top of column j through R11 into y in the original row order.
            let mut y = vec![0.0; m];
            for k in (0..rank).rev() {
                let sum = (k + 1..rank).map(|l| self.columns[l][k] * y[self.order[l]]).sum::<f64>();
                y[self.order[k]] = (self.columns[j][k] - sum) / self.columns[k][k];
            }
            y[d] = -1.0;
            dependencies.push((d, y));
        }

        let highest = |d: usize, y: &[f64]| {
            let cut = 1e-8 * norms[d];
            // Each remaining vector has -1 at its own d and zero at the other remaining d's.
            (d + 1..m).rev().find(|&i| y[i].abs() * norms[i] >= cut).unwrap_or(d)
        };
        while let Some((slot, h, _)) = dependencies.iter().enumerate()
            .map(|(slot, (d, y))| (slot, highest(*d, y), *d))
            .max_by_key(|&(_, h, d)| (h, std::cmp::Reverse(d)))
        {
            let (_, pivot) = dependencies.swap_remove(slot);
            redundant.push(h);
            for (_, y) in &mut dependencies {
                if y[h] != 0.0 {
                    let factor = y[h] / pivot[h];
                    for (entry, &p) in y.iter_mut().zip(&pivot) {
                        *entry -= factor * p;
                    }
                    y[h] = 0.0;
                }
            }
        }
        redundant.sort_unstable();
        redundant
    }

    /// An unknown is determined if its row in the orthonormal null basis has length below 1e-7.
    fn determined(&self, j: usize) -> bool {
        self.z.iter().map(|v| v[j] * v[j]).sum::<f64>().sqrt() < 1e-7
    }
}

/// Solves `A y = b` for a symmetric positive definite `A` (overwritten): the dense reference for
/// the sparse solve.
#[cfg(test)]
fn cholesky_solve(a: &mut [f64], b: &[f64], m: usize) -> Option<Vec<f64>> {
    for j in 0..m {
        let mut d = a[j * m + j];
        for k in 0..j {
            d -= a[j * m + k] * a[j * m + k];
        }
        if !(d > 0.0) {
            return None;
        }
        let d = d.sqrt();
        a[j * m + j] = d;
        for i in j + 1..m {
            let mut s = a[i * m + j];
            for k in 0..j {
                s -= a[i * m + k] * a[j * m + k];
            }
            a[i * m + j] = s / d;
        }
    }
    let mut y = b.to_vec();
    for i in 0..m {
        for k in 0..i {
            y[i] -= a[i * m + k] * y[k];
        }
        y[i] /= a[i * m + i];
    }
    for i in (0..m).rev() {
        for k in i + 1..m {
            y[i] -= a[k * m + i] * y[k];
        }
        y[i] /= a[i * m + i];
    }
    Some(y)
}

/// Row-order Gram-Schmidt reference for `DragQr::redundant_rows`, with rows mapped to constraints.
#[cfg(test)]
fn redundant_constraints(jac: &[f64], rows: &[usize], n: usize) -> Vec<usize> {
    let mut basis: Vec<Vec<f64>> = Vec::new();
    let mut out = Vec::new();
    for (i, &c) in rows.iter().enumerate() {
        let mut v = jac[i * n..(i + 1) * n].to_vec();
        let norm0 = dot(&v, &v).sqrt();
        if norm0 == 0.0 {
            if out.last() != Some(&c) {
                out.push(c);
            }
            continue;
        }
        for _ in 0..2 {
            for b in &basis {
                let p = dot(&v, b);
                for k in 0..n {
                    v[k] -= p * b[k];
                }
            }
        }
        let norm = dot(&v, &v).sqrt();
        // The QR's own cut: a solve stalled beside a fold leaves rows between 1e-9 and 1e-8.
        if norm <= RANK_CUT * norm0 {
            if out.last() != Some(&c) {
                out.push(c);
            }
        } else {
            for k in 0..n {
                v[k] /= norm;
            }
            basis.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: P2, b: P2) -> bool {
        (a[0] - b[0]).abs() < 1e-7 && (a[1] - b[1]).abs() < 1e-7
    }

    /// A rough quad, its four corners and four sides.
    fn quad(s: &mut System) -> ([PointId; 4], [LineId; 4]) {
        let p = [s.point([0.5, -0.3]), s.point([37.0, 1.2]), s.point([41.0, 18.0]), s.point([-1.0, 23.0])];
        let l = [s.line(p[0], p[1]), s.line(p[1], p[2]), s.line(p[2], p[3]), s.line(p[3], p[0])];
        (p, l)
    }

    fn rect(s: &mut System) -> ([PointId; 4], [LineId; 4]) {
        let (p, l) = quad(s);
        s.constrain(Constraint::Horizontal(l[0]));
        s.constrain(Constraint::Vertical(l[1]));
        s.constrain(Constraint::Horizontal(l[2]));
        s.constrain(Constraint::Vertical(l[3]));
        (p, l)
    }

    #[test]
    fn rectangle_fully_constrained() {
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        s.constrain(Constraint::Length(l[0], 40.0));
        s.constrain(Constraint::Length(l[1], 20.0));
        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert!(close(s.at(p[2]), [40.0, 20.0]), "{:?}", s.at(p[2]));
        assert!((0..4).all(|i| s.point_determined(&r, p[i])));
    }

    #[test]
    fn under_constrained_moves_least_and_reports_freedom() {
        let mut s = System::new();
        let (p, _) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        let r = s.solve(&Options::default());
        assert!(r.converged);
        assert_eq!(r.dof, 2);
        assert!(s.point_determined(&r, p[0]));
        assert!(!s.point_determined(&r, p[2]));
        // Close to where it was drawn.
        let c = s.at(p[2]);
        assert!((c[0] - 40.0).abs() < 2.5 && (c[1] - 20.0).abs() < 3.5, "{c:?}");
    }

    #[test]
    fn redundant_and_conflicting() {
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        s.constrain(Constraint::Length(l[0], 40.0));
        s.constrain(Constraint::Length(l[1], 20.0));
        let extra = s.constrain(Constraint::Parallel(l[0], l[2]));
        let r = s.solve(&Options::default());
        assert!(r.converged && r.redundant == vec![extra], "{r:?}");
        let bad = s.constrain(Constraint::Distance(p[0], p[1], 50.0));
        let r = s.solve(&Options::default());
        assert!(!r.converged);
        assert!(r.failing.contains(&bad) || r.redundant.contains(&bad), "{r:?}");

        let opts = Options::default();
        let mut base = System::new();
        let (p, l) = quad(&mut base);
        let width = Constraint::Length(l[0], 40.0);
        let height = Constraint::Length(l[1], 20.0);
        for c in [Constraint::Fix(p[0], [0.0, 0.0]), Constraint::Horizontal(l[0]),
                  Constraint::Vertical(l[1]), Constraint::Horizontal(l[2]), Constraint::Vertical(l[3]),
                  width, height] {
            base.constrain(c);
        }
        let mut s = base.clone();
        let r = s.solve(&opts);
        assert!(r.converged, "q=0 rectangle must converge");
        assert!(r.redundant.is_empty(), "q=0 rectangle must have no redundant constraints");
        assert_eq!(r.dof, 0, "q=0 rectangle must have no free direction");

        for (case, position) in [("first", 0), ("middle", 3), ("last", base.constraints.len())] {
            let mut copy = base.clone();
            copy.constraints.insert(position, width);
            let later = copy.constraints.iter().rposition(|&c| c == width).unwrap();
            assert_eq!(copy.solve(&opts).redundant, [later],
                "with the duplicate placed {case}, only the later width constraint must be redundant");
        }

        let mut extras = Vec::new();
        for c in [width, height, Constraint::Parallel(l[0], l[2])] {
            extras.push(s.constrain(c));
            assert_eq!(s.solve(&opts).redundant, extras,
                "q={} rectangle must report all extras in insertion order", extras.len());
        }

        let zero = base.constrain(Constraint::Coincident(p[1], p[1]));
        assert_eq!(base.solve(&opts).redundant, [zero], "the zero rows of a self-coincidence must report its id once");
    }

    #[test]
    fn right_triangle_from_lengths() {
        let mut s = System::new();
        let a = s.point([0.0, 0.0]);
        let b = s.point([3.5, 0.2]);
        let c = s.point([3.2, 3.6]);
        let (ab, bc, ca) = (s.line(a, b), s.line(b, c), s.line(c, a));
        s.constrain(Constraint::Fix(a, [0.0, 0.0]));
        s.constrain(Constraint::Horizontal(ab));
        s.constrain(Constraint::Length(ab, 3.0));
        s.constrain(Constraint::Length(bc, 4.0));
        s.constrain(Constraint::Length(ca, 5.0));
        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert!(close(s.at(c), [3.0, 4.0]), "{:?}", s.at(c));
    }

    #[test]
    fn angle_and_perpendicular() {
        let mut s = System::new();
        let o = s.point([0.0, 0.0]);
        let x = s.point([10.0, 0.0]);
        let q = s.point([8.0, 3.0]);
        let (l1, l2) = (s.line(o, x), s.line(o, q));
        s.constrain(Constraint::Fix(o, [0.0, 0.0]));
        s.constrain(Constraint::Fix(x, [10.0, 0.0]));
        s.constrain(Constraint::Length(l2, 10.0));
        let ang = s.constrain(Constraint::Angle(l1, l2, 30f64.to_radians()));
        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert!(close(s.at(q), [10.0 * 30f64.to_radians().cos(), 5.0]));
        s.constraints[ang].set_value(150f64.to_radians());
        assert!(s.solve(&Options::default()).converged);
        assert!(close(s.at(q), [10.0 * 150f64.to_radians().cos(), 5.0]), "{:?}", s.at(q));
        s.constraints[ang] = Constraint::Perpendicular(l1, l2);
        assert!(s.solve(&Options::default()).well_constrained());
        assert!(close(s.at(q), [0.0, 10.0]), "{:?}", s.at(q));
    }

    #[test]
    fn tangent_line_keeps_its_side() {
        let mut s = System::new();
        let c = s.point([0.0, 0.0]);
        let circle = s.circle(c, 9.0);
        let a = s.point([-20.0, -12.0]);
        let b = s.point([20.0, -11.0]);
        let l = s.line(a, b);
        s.constrain(Constraint::Fix(c, [0.0, 0.0]));
        s.constrain(Constraint::Radius(circle, 10.0));
        s.constrain(Constraint::Horizontal(l));
        s.constrain(Constraint::Tangent(l, circle));
        assert!(s.solve(&Options::default()).converged);
        assert!((s.at(a)[1] + 10.0).abs() < 1e-7 && (s.at(b)[1] + 10.0).abs() < 1e-7, "{:?}", s.at(a));
    }

    #[test]
    fn slot_from_arcs_and_tangent_lines() {
        // Two half circles joined by tangent lines: a stadium of width 2r. With `shared` false the
        // arcs have their own end points, held on the lines' ends by Coincident, as a sketch draws them.
        for shared in [true, false] {
            let mut s = System::new();
            let c1 = s.point([0.0, 0.0]);
            let c2 = s.point([28.0, 1.0]);
            let (p1, p2, p3, p4) = (s.point([0.0, -5.5]), s.point([29.0, -4.0]), s.point([27.0, 6.0]), s.point([1.0, 5.0]));
            let [e1, e2, e3, e4] = if shared { [p1, p2, p3, p4] } else {
                [p1, p2, p3, p4].map(|p| {
                    let at = s.at(p);
                    let e = s.point(at);
                    s.constrain(Constraint::Coincident(e, p));
                    e
                })
            };
            let a1 = s.arc(c2, e2, e3);
            let a2 = s.arc(c1, e4, e1);
            let (bottom, top) = (s.line(p1, p2), s.line(p3, p4));
            let (k1, k2) = (s.arcs[a1.0].circle, s.arcs[a2.0].circle);
            s.constrain(Constraint::Fix(c1, [0.0, 0.0]));
            s.constrain(Constraint::HorizontalPoints(c1, c2));
            s.constrain(Constraint::Distance(c1, c2, 30.0));
            s.constrain(Constraint::EqualRadius(k1, k2));
            s.constrain(Constraint::Radius(k1, 5.0));
            s.constrain(Constraint::TangentAt(bottom, k2, e1));
            s.constrain(Constraint::TangentAt(bottom, k1, e2));
            s.constrain(Constraint::TangentAt(top, k1, e3));
            s.constrain(Constraint::TangentAt(top, k2, e4));
            let r = s.solve(&Options::default());
            assert!(r.well_constrained(), "shared={shared}: {r:?}");
            assert!((s.at(p1)[1] + 5.0).abs() < 1e-7 && (s.at(p2)[1] + 5.0).abs() < 1e-7, "shared={shared}: the bottom line at y = -5");
            assert!((s.at(p3)[1] - 5.0).abs() < 1e-7 && (s.at(p4)[1] - 5.0).abs() < 1e-7, "shared={shared}: the top line at y = 5");
            assert!(close(s.at(c2), [30.0, 0.0]), "shared={shared}: the second centre at 30");
        }
    }

    #[test]
    fn midpoint_symmetric_equal() {
        let mut s = System::new();
        let a = s.point([0.0, 0.0]);
        let b = s.point([0.0, 10.0]);
        let axis = s.line(a, b);
        let p = s.point([-4.0, 3.0]);
        let q = s.point([5.0, 3.5]);
        let m = s.point([1.0, 1.0]);
        s.constrain(Constraint::Fix(a, [0.0, 0.0]));
        s.constrain(Constraint::Fix(b, [0.0, 10.0]));
        s.constrain(Constraint::Symmetric(p, q, axis));
        s.constrain(Constraint::Midpoint(m, axis));
        let pq = s.line(p, q);
        s.constrain(Constraint::EqualLength(pq, axis));
        s.constrain(Constraint::DistanceY(a, p, 3.0));
        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert!(close(s.at(p), [-5.0, 3.0]) && close(s.at(q), [5.0, 3.0]), "{:?} {:?}", s.at(p), s.at(q));
        assert!(close(s.at(m), [0.0, 5.0]));
    }

    #[test]
    fn drag_follows_pointer_and_keeps_constraints() {
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        s.solve(&Options::default());
        let r = s.drag(p[2], [55.0, 31.0], &Options::default());
        assert!(r.converged, "the free-corner move must satisfy the rectangle constraints");
        assert_eq!(r.outcome, DragOutcome::Reached, "the free corner should reach the pointer");
        assert!(close(s.at(p[2]), [55.0, 31.0]), "the free corner missed the pointer at {:?}", s.at(p[2]));
        assert!(close(s.at(p[1]), [55.0, 0.0]) && close(s.at(p[3]), [0.0, 31.0]), "the adjacent corners must follow the free corner");
        // A dimensioned side cannot follow: the drag settles nearest.
        s.constrain(Constraint::Length(l[0], 40.0));
        let mut drag = s.start_drag(p[2], &Options::default());
        work::take();
        let r = drag.to(&mut s, [60.0, 25.0]);
        let move_work = work::take();
        assert_eq!(move_work.report_qr, 0, "a move must skip the full report's QR");
        assert_eq!(move_work.redundant, 0, "a move must skip the redundant-row sweep");
        assert!(r.converged, "the dimensioned-side move must satisfy the rectangle constraints");
        assert_eq!(r.outcome, DragOutcome::Nearest, "the dimensioned side holds the corner at its nearest pose");
        assert!(close(s.at(p[1]), [40.0, 0.0]), "the dimensioned side must end at its specified length");
        assert!((s.at(p[2])[1] - 25.0).abs() < 1e-6, "the dragged corner missed the pointer's height at {:?}", s.at(p[2]));

        let report = drag.report(&s);
        let report_work = work::take();
        assert_eq!(report.converged, r.converged, "the full report and move must agree on convergence");
        assert_eq!(report.failing, r.failing, "the full report and move must name the same failing constraints");
        assert_eq!(report.iterations, r.rounds, "the full report must carry the last move's round count");
        assert_eq!(report.residual.to_bits(), r.residual.to_bits(), "the full report and move residuals must match bit for bit");
        assert_eq!(report_work.report_qr, 1, "requesting the full report must build its QR once");
        assert_eq!(report_work.redundant, 1, "requesting the full report must find the redundant rows once");
    }

    #[test]
    fn drag_session_moves_and_cancels() {
        fn clone_send<T: Clone + Send>() {}
        clone_send::<Drag>();

        let mut s = System::new();
        let (p, _) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        let opts = Options::default();
        assert!(s.solve(&opts).converged, "the rectangle must satisfy its constraints at the press");
        let press = s.x.clone();
        let mut drag = s.start_drag(p[2], &opts);
        for target in [[55.0, 31.0], [48.0, 26.0]] {
            let r = drag.to(&mut s, target);
            assert_eq!(r.outcome, DragOutcome::Reached, "the move to {target:?} should report Reached");
            assert!(close(s.at(p[2]), target), "the dragged corner should be at {target:?}");
        }
        drag.cancel(&mut s);
        assert_eq!(s.x, press, "cancel should restore every unknown to its press value");
    }

    /// The chain, its last angle left out when `closed` is false: the end point swings on a circle
    /// about the point before it (one degree of freedom).
    fn chain_with(closed: bool) -> System {
        let mut s = System::new();
        let n = 50;
        let mut pts = Vec::new();
        let (mut at, mut a) = ([0.0f64, 0.0f64], 0.0f64);
        pts.push(s.point(at));
        for i in 0..n {
            at = [at[0] + 4.0 * a.cos() + 0.3 * ((i * 7 % 5) as f64 - 2.0) * 0.1, at[1] + 4.0 * a.sin()];
            pts.push(s.point(at));
            a += 6f64.to_radians();
        }
        let lines: Vec<LineId> = (0..n).map(|i| s.line(pts[i], pts[i + 1])).collect();
        s.constrain(Constraint::Fix(pts[0], [0.0, 0.0]));
        s.constrain(Constraint::Horizontal(lines[0]));
        for (i, l) in lines.iter().enumerate() {
            s.constrain(Constraint::Length(*l, 4.0));
            if i > 0 && (closed || i + 1 < lines.len()) {
                s.constrain(Constraint::Angle(lines[i - 1], *l, 6f64.to_radians()));
            }
        }
        s
    }

    fn two_link(opts: &Options) -> (System, PointId) {
        let mut two = System::new();
        let a = two.point([0.0, 0.0]);
        let b = two.point([8.0, 6.0]);
        let end = two.point([14.0, 2.0]);
        let (ab, be) = (two.line(a, b), two.line(b, end));
        two.constrain(Constraint::Fix(a, [0.0, 0.0]));
        two.constrain(Constraint::Length(ab, 10.0));
        two.constrain(Constraint::Length(be, 10.0));
        assert!(two.solve(opts).converged, "the two-link press must satisfy both link lengths and the fixed pivot");
        (two, end)
    }

    fn three_link() -> (System, PointId) {
        let mut three = System::new();
        let a = three.point([0.0, 0.0]);
        let b = three.point([10.0, 0.0]);
        let c = three.point([16.0, 8.0]);
        let end = three.point([22.0, 0.0]);
        three.constrain(Constraint::Fix(a, [0.0, 0.0]));
        for (first, second) in [(a, b), (b, c), (c, end)] {
            let l = three.line(first, second);
            three.constrain(Constraint::Length(l, 10.0));
        }
        (three, end)
    }

    fn distance(a: P2, b: P2) -> f64 {
        (a[0] - b[0]).hypot(a[1] - b[1])
    }

    fn rocker(degrees: f64) -> P2 {
        [4.0 * degrees.to_radians().cos(), 4.0 * degrees.to_radians().sin()]
    }

    fn inside_toggle(d: f64) -> P2 {
        let want = 61.0_f64.sqrt() - d;
        let theta = ((41.0 - want * want) / 40.0).acos();
        [4.0 * theta.cos(), 4.0 * theta.sin()]
    }

    // Rocker about the origin, radius 4. The two equal links from (5,0) reach
    // the rocker pin while 41 - 40 cos(theta) <= 61, hence |theta| <= 120°.
    fn four_bar(opts: &Options) -> (System, PointId) {
        let press = rocker(10.0);
        let root = [5.0, 0.0];
        let len = 61.0_f64.sqrt() / 2.0;
        let d = distance(root, press);
        let h = (len * len - d * d / 4.0).sqrt();
        let elbow = [(root[0] + press[0]) / 2.0 - h * (press[1] - root[1]) / d,
                     (root[1] + press[1]) / 2.0 + h * (press[0] - root[0]) / d];
        let mut base = System::new();
        let a = base.point([0.0, 0.0]);
        let b = base.point(root);
        let e = base.point(elbow);
        let end = base.point(press);
        base.constrain(Constraint::Fix(a, [0.0, 0.0]));
        base.constrain(Constraint::Fix(b, root));
        for (p, q, l) in [(a, end, 4.0), (b, e, len), (e, end, len)] {
            let bar = base.line(p, q);
            base.constrain(Constraint::Length(bar, l));
        }
        assert!(base.solve(opts).converged, "four-bar press must satisfy the three bar lengths and ground pivots");
        (base, end)
    }

    fn elbow_offset(x: &[f64], tip: usize) -> f64 {
        let (root, elbow) = (tip - 4, tip - 2);
        let dx = x[tip] - x[root];
        let dy = x[tip + 1] - x[root + 1];
        (dx * (x[elbow + 1] - x[root + 1]) - dy * (x[elbow] - x[root])) / dx.hypot(dy)
    }

    /// Puts the arm's last two links exactly in line, with the pin on the root-pin line
    /// at the links' full length: an exact toggle.
    fn set_collinear(s: &mut System, end: PointId) {
        let tip = s.points[end.0];
        let root = tip - 4;
        let elbow = tip - 2;
        let r0 = [s.x[root], s.x[root + 1]];
        let e = [s.x[elbow], s.x[elbow + 1]];
        let pin = [s.x[tip], s.x[tip + 1]];
        let l1 = distance(e, r0);
        let l2 = distance(pin, e);
        let dx = pin[0] - r0[0];
        let dy = pin[1] - r0[1];
        let len = dx.hypot(dy);
        let u = [dx / len, dy / len];
        s.x[elbow] = r0[0] + l1 * u[0];
        s.x[elbow + 1] = r0[1] + l1 * u[1];
        s.x[tip] = r0[0] + (l1 + l2) * u[0];
        s.x[tip + 1] = r0[1] + (l1 + l2) * u[1];
    }

    fn mirror_case(base: &System, end: PointId, opts: &Options) -> System {
        let mut mirror = base.clone();
        let tip = mirror.points[end.0];
        let root = tip - 4;
        let x = &mut mirror.x;
        let side = elbow_offset(x, tip);
        let dx = x[tip] - x[root];
        let dy = x[tip + 1] - x[root + 1];
        let length = dx.hypot(dy);
        x[tip - 2] += 2.0 * side * dy / length;
        x[tip - 1] -= 2.0 * side * dx / length;
        assert!(mirror.solve(opts).converged, "mirrored fixture must solve");
        assert!(side * elbow_offset(&mirror.x, tip) < 0.0, "mirrored fixture must reverse bend");
        mirror
    }

    fn keeps_side(s: &System, end: PointId, press_bend: f64, tol: f64) -> bool {
        let bend = elbow_offset(&s.x, s.points[end.0]);
        bend.abs() <= tol || bend.signum() == press_bend.signum()
    }

    #[test]
    fn spectators_leave_the_drag_bit_for_bit() {
        fn mechanism_bits(s: &System) -> [u64; 8] {
            std::array::from_fn(|i| s.x[i].to_bits())
        }

        let opts = Options::default();
        let mut baseline = None;
        for size in [0, 1, 200] {
            let (mut s, end) = four_bar(&opts);
            let mut free = Vec::new();
            for i in 0..size {
                let start = [0.5 + 0.2 * (i % 20) as f64, 0.05 * (i / 20) as f64];
                free.push((s.point(start), start));
            }
            let mut drag = s.start_drag(end, &opts);
            work::take();
            let mut records = Vec::new();
            for degrees in [20.0, 40.0, 60.0, 80.0, 100.0, 120.0, 130.0] {
                let r = drag.to(&mut s, rocker(degrees));
                records.push((mechanism_bits(&s), r.outcome, r.rounds, r.side_enforced));
                for &(p, start) in &free {
                    assert_eq!(s.at(p), start, "with {size} spectators {p:?} moved at {degrees}°");
                }
            }
            let counts = work::take();
            if let Some((base_records, base_counts)) = &baseline {
                assert_eq!(&records, base_records,
                    "with {size} spectators the pose bits, outcome, iterations and side enforcement must match the bare four-bar");
                assert_eq!(&counts, base_counts, "with {size} spectators the solver work must match the bare four-bar");
            } else {
                baseline = Some((records, counts));
            }

            if size > 0 {
                let before = mechanism_bits(&s);
                let mut free_drag = s.start_drag(free[0].0, &opts);
                let r = free_drag.to(&mut s, [2.0, 0.25]);
                assert_eq!(r.outcome, DragOutcome::Reached, "with {size} spectators the free point must reach its target");
                assert_eq!(mechanism_bits(&s), before, "with {size} spectators dragging the free point moved the four-bar");
            }
        }
    }

    fn attach_arm(s: &mut System, joint: PointId, j: usize, links: usize) -> Vec<(PointId, P2)> {
        let mut points = Vec::with_capacity(links);
        let mut previous = joint;
        for l in 0..links {
            // Integer tenths preserve the original two heights, 0.1 and 0.3, exactly.
            let start = [0.5 + 0.5 * l as f64 + 0.4 * j as f64, (1 + 2 * l) as f64 / 10.0];
            let point = s.point(start);
            let line = s.line(previous, point);
            let length = distance(s.at(previous), s.at(point));
            s.constrain(Constraint::Length(line, length));
            points.push((point, start));
            previous = point;
        }
        points
    }

    #[test]
    fn a_fixed_point_separates_the_mechanisms_on_it() {
        let opts = Options::default();
        let mut baseline = None;
        for arms in [0, 1, 8] {
            let (mut s, end) = four_bar(&opts);
            let ground = PointId(0);
            let mut arm_points = Vec::new();
            for j in 0..arms {
                arm_points.extend(attach_arm(&mut s, ground, j, 2));
            }
            let mut drag = s.start_drag(end, &opts);
            assert_eq!(drag.sub.x.len(), 8, "with {arms} extra arms the drag should contain only the four-bar");
            work::take();
            let mut records = Vec::new();
            for degrees in [20.0, 40.0, 60.0, 80.0, 100.0, 120.0, 130.0] {
                let r = drag.to(&mut s, rocker(degrees));
                let bits: [u64; 8] = std::array::from_fn(|i| s.x[i].to_bits());
                records.push((bits, r.outcome, r.rounds, r.side_enforced));
                for &(p, start) in &arm_points {
                    assert_eq!(s.at(p), start, "with {arms} extra arms {p:?} moved at {degrees}°");
                }
            }
            let counts = work::take();
            if let Some((base_records, base_counts)) = &baseline {
                assert_eq!(&records, base_records,
                    "with {arms} extra arms the pose bits, outcome, iterations and side enforcement must match the bare four-bar");
                assert_eq!(&counts, base_counts, "with {arms} extra arms solver work must match the bare four-bar");
            } else {
                baseline = Some((records, counts));
            }
        }
    }

    #[test]
    fn a_free_shared_point_keeps_both_sides() {
        let opts = Options::default();
        let (base, end) = four_bar(&opts);
        let elbow = PointId(2);
        let sweep = [20.0, 40.0, 60.0, 80.0, 100.0, 120.0, 130.0];
        let pose_bits = |s: &System| s.x.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        for (fixture, joint, links, unknowns) in [
            ("two links on the elbow", elbow, 2, 12),
            ("three links on the elbow", elbow, 3, 14),
            ("two links on the dragged end", end, 2, 12),
        ] {
            work::take();
            let mut s = base.clone();
            let arm = attach_arm(&mut s, joint, 0, links);
            let press = s.clone();
            let pin = press.at(end);
            let mut plain = Vec::new();
            let mut drag = s.start_drag(end, &opts);
            assert_eq!(drag.sub.x.len(), unknowns, "the component must include the four-bar and {fixture}");
            let mut negative_pred = 0;
            for degrees in sweep {
                let target = rocker(degrees);
                let tol = opts.tolerance * s.scale();
                let r = drag.to(&mut s, target);
                let w = work::take();
                negative_pred += w.negative_pred;
                assert!(w.strip_undone <= 2 * r.rounds as u64,
                    "with {fixture} the move to {degrees}° undid the strip on {} trials in {} rounds: a radius far beyond the sketch", w.strip_undone, r.rounds);
                assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                    "with {fixture} the move to {degrees}° should settle, got {:?}", r.outcome);
                assert!(r.converged, "with {fixture} the constraints must hold at {degrees}°");
                if degrees < 130.0 {
                    assert!(distance(s.at(end), target) <= tol, "with {fixture} the dragged point missed {degrees}°");
                }
                plain.push((pose_bits(&s), r.outcome, r.side_enforced));
            }
            for (p, start) in arm {
                assert_ne!(s.at(p), start, "with {fixture} arm point {p:?} must follow the joint");
            }
            assert_eq!(negative_pred, 0, "with {fixture} a trial the judge sees must predict a gain");

            let mut s = press.clone();
            let mut drag = s.start_drag(end, &opts);
            let r = drag.to(&mut s, pin);
            assert_eq!(r.outcome, DragOutcome::Reached, "with {fixture} a zero first pull must reach the press position");
            assert!(!r.side_enforced, "with {fixture} a zero first pull must classify the spare as coupled");
            for (degrees, (pose, outcome, side)) in sweep.into_iter().zip(plain) {
                let r = drag.to(&mut s, rocker(degrees));
                assert_eq!(pose_bits(&s), pose, "with {fixture} a zero first pull changed the pose bits at {degrees}°");
                assert_eq!(r.outcome, outcome, "with {fixture} a zero first pull changed the outcome at {degrees}°");
                assert_eq!(r.side_enforced, side, "with {fixture} a zero first pull changed side enforcement at {degrees}°");
            }

            let mut s = press;
            let mut drag = s.start_drag(end, &opts);
            let radius = pin[0].hypot(pin[1]);
            let target = [pin[0] + 1e-3 * pin[0] / radius, pin[1] + 1e-3 * pin[1] / radius];
            let r = drag.to(&mut s, target);
            assert!(!r.side_enforced, "with {fixture} a normal first pull must classify the spare as coupled");
            for degrees in sweep {
                let r = drag.to(&mut s, rocker(degrees));
                assert!(!r.side_enforced, "with {fixture} the spare must stay coupled at {degrees}° after a normal first pull");
            }
        }
    }

    #[test]
    fn component_drag_agrees_with_the_whole_sketch_drag() {
        let opts = Options::default();
        let compare = |fixture: &str, size: usize, mut s: System, end: PointId, targets: &[P2]| {
            let mechanism_len = s.x.len() - 2 * size;
            let mut whole = s.clone();
            let mut drag = s.start_drag(end, &opts);
            let mut whole_drag = whole.start_drag_whole(end, &opts);
            for (i, &target) in targets.iter().enumerate() {
                let step = i + 1;
                let tol = opts.tolerance * s.scale();
                let r = drag.to(&mut s, target);
                let reference = whole_drag.to(&mut whole, target);
                assert_eq!(r.outcome, reference.outcome, "{fixture} with {size} spectators: outcome at move {step}");
                assert_eq!(r.side_enforced, reference.side_enforced,
                    "{fixture} with {size} spectators: side enforcement at move {step}");
                for g in 0..mechanism_len {
                    assert!((s.x[g] - whole.x[g]).abs() <= 10.0 * tol,
                        "{fixture} with {size} spectators: unknown {g} at move {step} differs ({} vs {}, tol {tol})", s.x[g], whole.x[g]);
                }
            }
        };

        let sweep = [20.0, 40.0, 60.0, 80.0, 100.0, 120.0, 130.0].map(rocker);
        for size in [1, 4, 10] {
            let (mut s, end) = four_bar(&opts);
            for i in 0..size {
                s.point([10.0 + i as f64, 10.0]);
            }
            compare("four-bar", size, s, end, &sweep);
        }
        let (mut s, end) = three_link();
        s.point([30.0, 30.0]);
        let targets: Vec<_> = (1..=60).map(|k| [22.0 - 10.0 * k as f64 / 60.0, 6.0 * k as f64 / 60.0]).collect();
        compare("three-link arm", 1, s, end, &targets);
    }

    #[test]
    fn one_component_sketch_is_its_own_sub_system() {
        let opts = Options::default();
        let (chain, end, _) = coupled_chain(&opts);
        for (name, (s, p)) in [("four-bar", four_bar(&opts)), ("two-link arm", two_link(&opts)), ("coupled chain", (chain, end))] {
            let drag = s.start_drag(p, &opts);
            assert_eq!(drag.sub.x, s.x, "{name} unknowns");
            assert_eq!(drag.sub.points, s.points, "{name} points");
            assert_eq!(drag.sub.lines, s.lines, "{name} lines");
            assert_eq!(drag.sub.circles, s.circles, "{name} circles");
            assert_eq!(drag.sub.arcs, s.arcs, "{name} arcs");
            assert_eq!(drag.sub.constraints, s.constraints, "{name} constraints");
            assert_eq!(drag.map, (0..s.x.len()).collect::<Vec<_>>(), "{name} identity map");
        }
    }

    #[test]
    fn free_points_add_no_band_floor_work() {
        let opts = Options::default();
        for size in [0, 10, 40] {
            let (mut s, end) = four_bar(&opts);
            let mut free = Vec::new();
            for i in 0..size {
                let start = [(i % 10) as f64 * 0.5, (i / 10) as f64];
                free.push((s.point(start), start));
            }
            work::take();
            let mut drag = s.start_drag(end, &opts);
            let mut rounds = 0;
            let mut reached = 0;
            for degrees in [20.0, 40.0, 60.0, 80.0, 100.0, 120.0] {
                let r = drag.to(&mut s, rocker(degrees));
                assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                    "with {size} free points the move to {degrees}° should settle, got {:?}", r.outcome);
                assert!(r.converged, "with {size} free points the constraints must hold at {degrees}°");
                rounds += r.rounds as u64;
                if r.outcome == DragOutcome::Reached { reached += 1; }
                for &(p, start) in &free {
                    assert_eq!(s.at(p), start, "with {size} free points {p:?} moved at {degrees}°");
                }
            }
            let counts = work::take();
            assert_eq!(counts.band_floor, 0, "with {size} free points no move should need the cofactor sum");
            assert_eq!(counts.hessian_tables, rounds - reached,
                "with {size} free points each round must build one curvature table except the last round of a Reached move");
        }
    }

    #[test]
    fn drag_past_the_limit_ends_nearest() {
        let opts = Options::default();
        let (base, end) = four_bar(&opts);
        let mirror = mirror_case(&base, end, &opts);
        for mut s in [base, mirror] {
            let press_bend = elbow_offset(&s.x, s.points[end.0]);
            let mut drag = s.start_drag(end, &opts);
            for k in (2..=11).chain(std::iter::once(13)).chain((1..=11).rev()) {
                let degrees = 10.0 * k as f64;
                let before = s.at(end);
                let tol = opts.tolerance * s.scale();
                let r = drag.to(&mut s, rocker(degrees));
                assert!(r.converged, "four-bar constraints failed at {degrees}°");
                assert!(keeps_side(&s, end, press_bend, tol), "four-bar changed side at {degrees}°");
                if k == 13 {
                    assert_eq!(r.outcome, DragOutcome::Nearest, "130° is beyond the four-bar limit");
                    assert!(distance(s.at(end), before) > tol, "the pin froze at its 110° pose");
                    assert!(distance(s.at(end), rocker(120.0)) <= tol, "the nearest pin should be at 120°");
                } else {
                    assert_eq!(r.outcome, DragOutcome::Reached, "the four-bar should reach {degrees}°");
                    assert!(distance(s.at(end), rocker(degrees)) <= tol / 2.0, "the pin missed {degrees}°");
                }
            }
        }
    }

    #[test]
    fn toggle_approach_then_one_call_return_keeps_the_side() {
        let opts = Options::default();
        let (base, end) = four_bar(&opts);
        let mirror = mirror_case(&base, end, &opts);
        for press in [base, mirror] {
            let press_bend = elbow_offset(&press.x, press.points[end.0]);
            let mut s = press.clone();
            let mut drag = s.start_drag(end, &opts);
            for target in [rocker(119.999), press.at(end)] {
                let tol = opts.tolerance * s.scale();
                let r = drag.to(&mut s, target);
                assert!(r.converged, "the near-toggle move to {target:?} lost a constraint");
                // The pin rule may stop a reachable move up to 2/3 tol short, as the reference does.
                assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                    "the near-toggle move to {target:?} should settle");
                assert!(distance(s.at(end), target) <= tol, "the near-toggle move missed {target:?}");
                assert!(keeps_side(&s, end, press_bend, tol), "the near-toggle move to {target:?} flipped the elbow");
            }
            // From the press the move to the exact toggle stops on the pin rule, within tol of it.
            let mut s = press;
            let mut drag = s.start_drag(end, &opts);
            let tol = opts.tolerance * s.scale();
            let r = drag.to(&mut s, rocker(120.0));
            assert!(r.converged, "the exact toggle must satisfy all four-bar constraints");
            assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                "the move to the exact toggle should settle");
            assert!(distance(s.at(end), rocker(120.0)) <= tol, "the pin missed the exact toggle");
            assert!(keeps_side(&s, end, press_bend, tol), "the move to the exact toggle flipped the elbow");
        }
    }

    #[test]
    fn return_beside_the_toggle_takes_rule_b() {
        let opts = Options::default();
        let (mut s, end) = four_bar(&opts);
        let press_bend = elbow_offset(&s.x, s.points[end.0]);
        let mut drag = s.start_drag(end, &opts);
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, rocker(130.0));
        assert_eq!(r.outcome, DragOutcome::Nearest, "130° should stop at the four-bar limit");
        assert!(r.converged, "the limit pose must satisfy the four-bar constraints");
        assert!(distance(s.at(end), rocker(120.0)) <= tol, "the pin must stop at the 120° toggle");

        let target = inside_toggle(1e-9);
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, target);
        assert_eq!(r.outcome, DragOutcome::Reached, "the pin should reach the target just inside the toggle");
        assert!(r.converged, "the return from the toggle must satisfy the constraints");
        assert!(distance(s.at(end), target) <= tol / 2.0, "the returning pin missed its target");
        assert!(keeps_side(&s, end, press_bend, tol), "the elbow flipped on the return from the toggle");
        assert!(r.rounds <= 4,
            "rule (b) should answer the return beside the toggle in about 2 rounds (14 without it)");
    }

    #[test]
    fn offset_start_beside_the_toggle_takes_rule_b() {
        let opts = Options::default();
        let (mut s, end) = four_bar(&opts);
        let tip = s.points[end.0];
        let press_bend = elbow_offset(&s.x, tip);
        let mut drag = s.start_drag(end, &opts);
        let r = drag.to(&mut s, rocker(130.0));
        assert_eq!(r.outcome, DragOutcome::Nearest, "the offset fixture must first settle at the limit");
        assert!(r.converged, "the limit pose must satisfy the constraints before shifting the elbow");

        let (root, elbow) = (tip - 4, tip - 2);
        let offset = 3e-5;
        let mut got = elbow_offset(&s.x, tip);
        let side = if got >= 0.0 { 1.0 } else { -1.0 };
        for _ in 0..6 {
            let (dx, dy) = (s.x[tip] - s.x[root], s.x[tip + 1] - s.x[root + 1]);
            let len = dx.hypot(dy);
            let shift = side * offset - got;
            s.x[elbow] += shift * (-dy) / len;
            s.x[elbow + 1] += shift * dx / len;
            assert!(s.solve(&opts).converged, "the shifted elbow must project onto the four-bar constraints");
            got = elbow_offset(&s.x, tip);
            if (got - side * offset).abs() <= 1e-3 * offset { break; }
        }
        assert!((got - side * offset).abs() <= 1e-3 * offset, "the projected elbow missed its starting offset");

        let target = inside_toggle(1e-9);
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, target);
        // The reference ends this start on the pin rule, 0.59 tol short, in 2 rounds.
        assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
            "the pin should settle at the target from the offset start");
        assert!(r.converged, "the return from the offset start must satisfy the constraints");
        assert!(distance(s.at(end), target) <= tol, "the pin missed its target from the offset start");
        assert!(keeps_side(&s, end, press_bend, tol), "the elbow flipped on the return from the offset start");
        assert!(r.rounds <= 4,
            "rule (b) should answer the return from the offset start in about 2 rounds (the probe's start took 16 without it)");
    }

    #[test]
    fn toggle_form_answers_a_return_from_the_exact_toggle() {
        work::take();
        let opts = Options::default();
        let (base, end) = four_bar(&opts);
        let mut s = mirror_case(&base, end, &opts);
        let press_bend = elbow_offset(&s.x, s.points[end.0]);
        let mut drag = s.start_drag(end, &opts);
        let r = drag.to(&mut s, rocker(130.0));
        assert_eq!(r.outcome, DragOutcome::Nearest, "the mirrored four-bar should settle at its limit at 130°");

        set_collinear(&mut s, end);
        let target = inside_toggle(1e-9);
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, target);
        assert_eq!(r.outcome, DragOutcome::Reached, "the mirrored four-bar should reach the target inside the toggle");
        assert!(r.converged, "the return must satisfy the mirrored four-bar constraints");
        assert!(distance(s.at(end), target) <= tol / 2.0, "the mirrored pin missed its return target");
        assert!(keeps_side(&s, end, press_bend, tol), "the mirrored elbow flipped on the return");
        assert!(r.rounds <= 2,
            "the toggle form of rule (b) answers the return from the exact toggle in 2 rounds (3 without it)");

        let (mut s, end) = two_link(&opts);
        let press_bend = elbow_offset(&s.x, s.points[end.0]);
        let mut drag = s.start_drag(end, &opts);
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, [30.0, 0.0]);
        assert_eq!(r.outcome, DragOutcome::Nearest, "the two-link arm should settle at full stretch");
        assert!(distance(s.at(end), [20.0, 0.0]) <= tol, "the two-link pin missed its full-stretch position");

        set_collinear(&mut s, end);
        let target = [19.9, 0.0];
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, target);
        assert_eq!(r.outcome, DragOutcome::Reached, "the two-link arm should reach its return target");
        assert!(r.converged, "the return must satisfy the two-link constraints");
        assert!(distance(s.at(end), target) <= tol / 2.0, "the two-link pin missed its return target");
        assert!(keeps_side(&s, end, press_bend, tol), "the two-link elbow flipped on the return");
        assert!(r.rounds <= 4,
            "the toggle form of rule (b) answers the return from the exact toggle in 4 rounds (5 without it)");
        let counts = work::take();
        assert!(counts.band_crossings > 0 && counts.band_floor == 0,
            "the returns cross the sheet in refused trials, and the screen keeps the cofactor sum off them");
    }

    #[test]
    fn k10_full_stretch_one_call_and_sixty_moves() {
        let opts = Options::default();
        let (base, end) = two_link(&opts);
        let mirror = mirror_case(&base, end, &opts);
        for press in [base, mirror] {
            let elbow = PointId(end.0 - 1);
            let root = press.at(PointId(end.0 - 2));
            let p0 = press.at(end);
            let l1 = distance(root, press.at(elbow));
            let l2 = distance(press.at(elbow), p0);
            let limit = l1 + l2;
            let lh = l1 * l2 / limit;
            let press_bend = elbow_offset(&press.x, press.points[end.0]);
            let (dx, dy) = (30.0 - root[0], 0.0 - root[1]);
            let unit = [dx / dx.hypot(dy), dy / dx.hypot(dy)];
            let straight_elbow = [root[0] + l1 * unit[0], root[1] + l1 * unit[1]];
            for d in [0.0, 1e-3] {
                let target = [root[0] + (limit + d) * unit[0], root[1] + (limit + d) * unit[1]];
                let mut final_pins = [[0.0; 2]; 2];
                for (pin, moves) in final_pins.iter_mut().zip([60, 1]) {
                    let mut s = press.clone();
                    let mut drag = s.start_drag(end, &opts);
                    for k in 1..=moves {
                        let t = k as f64 / moves as f64;
                        let pt = [p0[0] + (target[0] - p0[0]) * t, p0[1] + (target[1] - p0[1]) * t];
                        let v = [pt[0] - root[0], pt[1] - root[1]];
                        let r = v[0].hypot(v[1]);
                        let foot = if r > limit { [root[0] + v[0] * limit / r, root[1] + v[1] * limit / r] } else { pt };
                        let tol = opts.tolerance * s.scale();
                        let result = drag.to(&mut s, pt);
                        assert!(result.converged, "arm constraints failed at move {k}/{moves}, d={d}");
                        assert!(distance(s.at(end), foot) <= tol, "pin missed its foot at move {k}/{moves}, d={d}");
                        assert!(keeps_side(&s, end, press_bend, tol), "arm flipped at move {k}/{moves}, d={d}");
                        if k == moves {
                            if d > 0.0 {
                                assert_eq!(result.outcome, DragOutcome::Nearest, "the arm should settle at full stretch");
                            } else {
                                assert!(matches!(result.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                                    "the move to the exact limit should settle");
                            }
                            let allowance = tol + 2.0 * (2.0 * tol * lh).sqrt();
                            assert!(distance(s.at(elbow), straight_elbow) <= allowance,
                                "elbow missed its straight pose after {moves} moves, d={d}");
                        }
                    }
                    *pin = s.at(end);
                }
                let tol = opts.tolerance * press.scale();
                assert!(distance(final_pins[0], final_pins[1]) <= 2.0 * tol,
                    "one move and sixty moves disagree at full stretch, d={d}");
            }
        }
    }

    fn coupled_chain(opts: &Options) -> (System, PointId, f64) {
        let mut s = chain_with(false);
        let n = s.lines.len();
        let end = PointId(s.points.len() - 1);
        s.constraints.retain(|c| !matches!(c, Constraint::Angle(_, l, _) if l.0 == n - 2));
        let y = s.at(end)[1];
        s.constrain(Constraint::DistanceY(PointId(0), end, y));
        assert!(s.solve(opts).converged, "the height-constrained chain must solve at the press");
        (s, end, y)
    }

    #[test]
    fn coupled_chain_at_its_limit() {
        let opts = Options::default();
        let (mut s, end, y) = coupled_chain(&opts);
        let at = s.at(end);
        let root = s.at(PointId(end.0 - 2));
        let half_width = (8.0_f64.powi(2) - (y - root[1]).powi(2)).sqrt();
        let press_bend = elbow_offset(&s.x, s.points[end.0]);
        let mut drag = s.start_drag(end, &opts);
        for k in 1..=30 {
            let x = at[0] - 0.2 * k as f64;
            let tol = opts.tolerance * s.scale();
            let r = drag.to(&mut s, [x, at[1] + 3.0]);
            assert!(r.converged, "the coupled chain lost a constraint at move {k}");
            if k >= 28 {
                let foot = [x.clamp(root[0] - half_width, root[0] + half_width), y];
                assert_eq!(r.outcome, DragOutcome::Nearest, "the coupled pin should settle at move {k}");
                assert!(distance(s.at(end), foot) <= tol, "the coupled pin missed its foot at move {k}");
                assert!(keeps_side(&s, end, press_bend, tol), "the coupled chain flipped at move {k}");
            }
        }
    }

    #[test]
    fn coupled_loose_point_keeps_its_side() {
        let opts = Options::default();
        let (mut s, end, y) = coupled_chain(&opts);
        let loose = s.point([0.0, 0.0]);
        let at = s.at(end);
        let root = s.at(PointId(end.0 - 2));
        let half_width = (8.0_f64.powi(2) - (y - root[1]).powi(2)).sqrt();
        let tip = s.points[end.0];
        let press_bend = elbow_offset(&s.x, tip);
        let mut drag = s.start_drag(end, &opts);
        // Out to the limit and back: the return to k = 28 starts at the rank-0 limit pose, as move 32
        // of the reference's 60-move series does, and ends at the same pose.
        for k in [1, 30, 28] {
            let x = at[0] - 0.2 * k as f64;
            let target = [x, at[1] + 3.0];
            let foot = [x.clamp(root[0] - half_width, root[0] + half_width), y];
            let tol = opts.tolerance * s.scale();
            let mut copy = s.clone();
            let mut fresh = copy.start_drag(end, &opts);
            let fresh_result = fresh.to(&mut copy, target);
            let r = drag.to(&mut s, target);
            assert!(r.converged, "the chain lost a constraint at k={k}");
            assert_eq!(r.outcome, DragOutcome::Nearest, "the target lies above the height constraint at k={k}");
            assert!(distance(s.at(end), foot) <= tol, "the pin missed its closest point at k={k}");
            assert!(keeps_side(&s, end, press_bend, tol), "the elbow changed sides at k={k}");
            // The class is judged once, at the press. A frame built at the limit pose itself (the start
            // of the return to k = 28) judges the spare coupled, so only the regular starts compare.
            assert!(r.side_enforced, "the press's spare class must hold at k={k} (a frame judged at the limit reads it coupled)");
            if k != 28 {
                assert_eq!(r.side_enforced, fresh_result.side_enforced, "the fresh and frozen spare classes differ at k={k}");
            }
            assert_eq!(s.at(loose), [0.0, 0.0], "the loose point moved at k={k}");
            if k == 28 {
                let bend = elbow_offset(&s.x, tip);
                assert!((bend - (-0.45877)).abs() <= 1e-4, "the elbow missed its reference offset on the return to k=28: {bend}");
            }
        }
    }

    #[test]
    fn mirror_neg_answers_a_return_from_the_exact_limit() {
        let opts = Options::default();
        let (mut s, end, y) = coupled_chain(&opts);
        let loose = s.point([0.0, 0.0]);
        let at = s.at(end);
        let root = s.at(PointId(end.0 - 2));
        let half_width = (8.0_f64.powi(2) - (y - root[1]).powi(2)).sqrt();
        let tip = s.points[end.0];
        let press_bend = elbow_offset(&s.x, tip);
        let mut drag = s.start_drag(end, &opts);
        let r = drag.to(&mut s, [at[0] - 0.2 * 30.0, at[1] + 3.0]);
        assert_eq!(r.outcome, DragOutcome::Nearest, "the coupled chain should settle at its limit at k=30");

        set_collinear(&mut s, end);
        let x = at[0] - 0.2 * 28.0;
        let target = [x, at[1] + 3.0];
        let foot = [x.clamp(root[0] - half_width, root[0] + half_width), y];
        let tol = opts.tolerance * s.scale();
        let r = drag.to(&mut s, target);
        assert_eq!(r.outcome, DragOutcome::Nearest, "the return should settle below the target at k=28");
        assert!(r.converged, "the return must satisfy the coupled chain constraints");
        assert!(distance(s.at(end), foot) <= tol, "the coupled pin missed its foot on the return");
        assert!(keeps_side(&s, end, press_bend, tol), "the coupled elbow flipped on the return");
        assert!(r.side_enforced, "the return must enforce the side chosen at the press");
        assert_eq!(s.at(loose), [0.0, 0.0], "the loose point moved on the return");
        let bend = elbow_offset(&s.x, tip);
        assert!((bend - (-0.45877)).abs() <= 1e-4,
            "MIRROR_NEG should carry the return from the exact limit to its foot (without it the drag stalls there, NotReached)");
    }

    #[test]
    fn open_centre_stays_where_it_is() {
        let opts = Options::default();
        let mut s = chain_with(false);
        assert!(s.solve(&opts).converged, "the open chain must satisfy its constraints at the press");
        let end = PointId(s.points.len() - 1);
        let centre = s.at(PointId(end.0 - 1));
        let start = s.at(end);
        let tol = opts.tolerance * s.scale();
        let mut drag = s.start_drag(end, &opts);
        let r = drag.to(&mut s, centre);
        assert_eq!(r.outcome, DragOutcome::Nearest, "the centre is equally far from every allowed pin pose");
        assert!(r.converged, "the open chain must keep its constraints when dragged to the centre");
        assert!((distance(s.at(end), centre) - 4.0).abs() <= tol, "the pin left its circle around the centre");
        assert!(distance(s.at(end), start) <= tol, "the pin should stay where it started on a continuum of nearest poses");
    }

    #[test]
    fn three_link_reaches_with_a_spare_freedom() {
        let opts = Options::default();
        let (mut s, end) = three_link();
        let spare = s.point([30.0, 30.0]);
        {
            let mut copy = s.clone();
            let mut drag = copy.start_drag(end, &opts);
            let target = copy.at(end);
            for (state, tables) in [("unjudged", 1), ("judged", 0)] {
                work::take();
                let r = drag.to(&mut copy, target);
                let counts = work::take();
                assert_eq!(r.outcome, DragOutcome::Reached, "the stationary pin must be Reached when the spare is {state}");
                assert_eq!(r.rounds, 1, "the stationary move must finish in one round when the spare is {state}");
                assert_eq!(counts.hessian_tables, tables, "the stationary move has the wrong curvature table count when the spare is {state}");
            }
        }
        let mut drag = s.start_drag(end, &opts);
        for k in 1..=60 {
            let target = [22.0 - 10.0 * k as f64 / 60.0, 6.0 * k as f64 / 60.0];
            let tol = opts.tolerance * s.scale();
            work::take();
            let r = drag.to(&mut s, target);
            let counts = work::take();
            if r.outcome == DragOutcome::Reached {
                assert_eq!(counts.hessian_tables, r.rounds as u64 - 1,
                    "Reached move {k} must build a curvature table in every round except its last");
            }
            assert!(r.converged, "the three-link arm lost a constraint at move {k}");
            assert!(!r.side_enforced, "the three-link arm's spare freedom couples to its fold, so no sheet separates its sides");
            // Some moves stop on the pin rule up to 2/3 tol short of the target, as the reference does.
            assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                "the three-link arm should settle at target {k}");
            assert!(distance(s.at(end), target) <= tol, "the three-link pin missed target {k}");
            assert_eq!(s.at(spare), [30.0, 30.0], "the unrelated point moved at target {k}");
        }
    }

    #[test]
    fn curved_drag_keeps_its_branch() {
        let opts = Options::default();
        let mut s = System::new();
        let center = s.point([0.0, 0.0]);
        let circle = s.circle(center, 10.0);
        let fixed = [-20.0, -10.0];
        let a = s.point(fixed);
        let b = s.point([20.0, -10.0]);
        let line = s.line(a, b);
        s.constrain(Constraint::Fix(center, [0.0, 0.0]));
        s.constrain(Constraint::Radius(circle, 10.0));
        s.constrain(Constraint::Fix(a, fixed));
        s.constrain(Constraint::Tangent(line, circle));
        let side = |s: &System| {
            let (a, b, c) = (s.at(a), s.at(b), s.at(center));
            (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
        };
        let press_side = side(&s);
        let mut drag = s.start_drag(b, &opts);
        // At 90° the nearest point on the press tangent coincides with the fixed end.
        for k in 1..=60 {
            let angle = (k as f64).to_radians();
            let target = [fixed[0] + 40.0 * angle.cos(), fixed[1] + 40.0 * angle.sin()];
            let r = drag.to(&mut s, target);
            assert!(r.converged, "the line lost tangency at move {k}");
            assert!(matches!(r.outcome, DragOutcome::Reached | DragOutcome::Nearest),
                "the tangent endpoint failed to settle at move {k}");
            assert!(side(&s) * press_side > 0.0, "the centre must stay on its press side of the tangent at move {k}");
        }
    }

    #[test]
    fn stale_drag_session_rebuilds() {
        fn compare_move(drag: &mut Drag, s: &mut System, k: usize) -> (DragOutcome, work::Work) {
            let target = rocker(20.0 + k as f64);
            let mut cold = drag.clone();
            cold.kept = None;
            let mut copy = s.clone();
            let expected = cold.to(&mut copy, target);

            work::take();
            let r = drag.to(s, target);
            let counts = work::take();
            assert_eq!(s.x.len(), copy.x.len(), "move {k} must preserve the cold pose's length");
            for (i, (x, y)) in s.x.iter().zip(&copy.x).enumerate() {
                assert_eq!(x.to_bits(), y.to_bits(), "move {k} must match the cold pose bits at unknown {i}");
            }
            assert_eq!(r.outcome, expected.outcome, "move {k} must match the cold outcome");
            assert_eq!(r.rounds, expected.rounds, "move {k} must match the cold round count");
            (r.outcome, counts)
        }

        let opts = Options::default();
        let (mut s, end) = four_bar(&opts);
        let elbow = PointId(end.0 - 1);
        let press = s.at(end);
        let mut drag = s.start_drag(end, &opts);
        for k in 0..60 {
            let (outcome, counts) = compare_move(&mut drag, &mut s, k);
            // Reached asks for half the tolerance; a move that stops between half and the whole
            // tolerance reads Nearest (move 42 here), so the series checks the miss itself.
            let miss = distance(s.at(end), rocker(20.0 + k as f64));
            assert!(outcome != DragOutcome::NotReached && miss <= opts.tolerance * s.scale(),
                "move {k} should end within the tolerance of its rocker target ({outcome:?}, miss {miss:e})");
            if k == 0 {
                assert_eq!(counts.start_qr, 1, "the first move must build one round-start QR");
            } else {
                assert_eq!(counts.start_qr, 0, "move {k} should reuse the preceding move's QR");
                assert_eq!(counts.qr, counts.trial_qr + counts.projection_qr, "move {k} should factor only trials and projections");
            }
        }
        let pin_x = s.points[end.0];
        s.x[pin_x] = f64::from_bits(s.x[pin_x].to_bits() + 1);
        let (_, counts) = compare_move(&mut drag, &mut s, 60);
        assert_eq!(counts.start_qr, 1, "a one-ulp pin edit must cause a fresh round-start QR");
        drag.cancel(&mut s);

        s.constrain(Constraint::Fix(elbow, s.at(elbow)));
        let tol = opts.tolerance * s.scale();
        work::take();
        let r = drag.to(&mut s, rocker(20.0));
        assert_eq!(work::take().start_qr, 1, "the first move on the changed layout must build a fresh round-start QR");
        assert!(r.converged, "the rebuilt frame must satisfy the added elbow constraint");
        assert_eq!(r.outcome, DragOutcome::Nearest, "the fixed elbow should hold the pin at its nearest pose");
        assert!(distance(s.at(end), press) <= tol, "the newly constrained pin moved away from its press");
        let r = drag.to(&mut s, press);
        assert!(r.converged, "the rebuilt frame must keep its constraints on a second move");
        assert_eq!(r.outcome, DragOutcome::Reached, "a second move to the fixed pin should reach it");
    }

    #[test]
    fn long_chain_converges() {
        // A 60-link zigzag pinned at one end with lengths and angles.
        let mut s = System::new();
        let mut prev = s.point([0.0, 0.0]);
        s.constrain(Constraint::Fix(prev, [0.0, 0.0]));
        let mut last_line: Option<LineId> = None;
        for i in 0..60 {
            let p = s.point([(i + 1) as f64 * 4.7, if i % 2 == 0 { 2.5 } else { -0.4 }]);
            let l = s.line(prev, p);
            s.constrain(Constraint::Length(l, 5.0));
            match last_line {
                Some(ll) => s.constrain(Constraint::Angle(ll, l, if i % 2 == 0 { 0.6 } else { -0.6 })),
                None => s.constrain(Constraint::Horizontal(l)),
            };
            last_line = Some(l);
            prev = p;
        }
        let r = s.solve(&Options::default());
        assert!(r.converged && r.dof == 0, "{:?} {} {}", r.converged, r.dof, r.residual);
    }

    fn bits(values: &[f64]) -> Vec<u64> {
        values.iter().map(|value| value.to_bits()).collect()
    }

    fn check_null_basis(qr: &DragQr, jac: &[f64], scale: f64) {
        for (i, zi) in qr.z.iter().enumerate() {
            for (j, zj) in qr.z.iter().enumerate().take(i + 1) {
                let error = (dot(zi, zj) - if i == j { 1.0 } else { 0.0 }).abs();
                assert!(error <= 8.0 * f64::EPSILON, "ZᵀZ differs from I at ({i}, {j}) by {error:e}");
            }
            for (j, row) in jac.chunks_exact(zi.len()).enumerate() {
                let error = dot(row, zi).abs();
                assert!(error <= 8.0 * f64::EPSILON * scale, "JZ differs from zero at ({j}, {i}) by {error:e}");
            }
        }
    }

    #[test]
    fn redundant_rectangle_null_basis_and_report() {
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        s.constrain(Constraint::Length(l[0], 40.0));
        s.constrain(Constraint::Parallel(l[0], l[2]));
        s.constrain(Constraint::Length(l[0], 40.0));
        s.x.copy_from_slice(&[0.0, 0.0, 40.0, 0.0, 40.0, 25.0, 0.0, 25.0]);
        let scale = s.scale();
        let branches = s.branches();
        let (r, jac, rows) = s.evaluate(&s.x, scale, &branches);
        let (reference_r, reference_jac, reference_rows) = s.evaluate_dense(&s.x, scale, &branches);
        let dense = jac.dense();
        assert_eq!(bits(&r), bits(&reference_r), "rectangle residuals must match the dense evaluation bit for bit");
        assert_eq!(rows, reference_rows, "rectangle rows must have the same constraint indices as the dense evaluation");
        assert_eq!(bits(&dense), bits(&reference_jac), "rectangle Jacobian entries must match the dense evaluation bit for bit");
        assert!(jac.pairs.iter().any(|&(_, value)| value.to_bits() == 0), "the rectangle must store a positive-zero derivative among its row pairs");
        let qr = DragQr::new(&jac, s.x.len());
        assert_eq!(r.len(), 9, "redundant rectangle has nine scalar rows");
        assert_eq!(qr.rank(), 7, "redundant rectangle has seven independent rows");
        assert_eq!(qr.z.len(), 1, "rectangle has one free height");
        check_null_basis(&qr, &dense, scale);

        let report = s.solve(&Options::default());
        assert_eq!(report.dof, 1, "the rectangle report must leave its height free");
        assert_eq!(report.determined, [true, true, true, true, true, false, true, false],
            "only the two top y coordinates can move");
    }

    #[test]
    fn chain_null_basis_and_report() {
        let mut s = System::new();
        let mut end = s.point([0.0, 0.0]);
        s.constrain(Constraint::Fix(end, [0.0, 0.0]));
        let mut lines = Vec::new();
        let headings = [0.0_f64, 6.0, 12.0, 18.0, 0.0, 0.0, 0.0, 90.0];
        for (i, degrees) in headings.iter().enumerate() {
            let a = degrees.to_radians();
            let [x, y] = s.at(end);
            let next = s.point([x + 4.0 * a.cos(), y + 4.0 * a.sin()]);
            let line = s.line(end, next);
            s.constrain(Constraint::Length(line, 4.0));
            if i == 0 {
                s.constrain(Constraint::Horizontal(line));
            } else if i != 4 && i != headings.len() - 1 {
                s.constrain(Constraint::Angle(lines[i - 1], line, a - headings[i - 1].to_radians()));
            }
            lines.push(line);
            end = next;
        }
        let scale = s.scale();
        let branches = s.branches();
        let (r, jac, rows) = s.evaluate(&s.x, scale, &branches);
        let (reference_r, reference_jac, reference_rows) = s.evaluate_dense(&s.x, scale, &branches);
        let dense = jac.dense();
        assert_eq!(bits(&r), bits(&reference_r), "chain residuals must match the dense evaluation bit for bit");
        assert_eq!(rows, reference_rows, "chain rows must have the same constraint indices as the dense evaluation");
        assert_eq!(bits(&dense), bits(&reference_jac), "chain Jacobian entries must match the dense evaluation bit for bit");
        let qr = DragQr::new(&jac, s.x.len());
        assert_eq!(qr.z.len(), 2, "the two free joints must give two tangent directions");
        check_null_basis(&qr, &dense, scale);

        let report = s.solve(&Options::default());
        assert_eq!(report.dof, 2, "the chain report must count both free joints");
        assert_eq!(&report.determined[..10], &[true; 10], "the first four links and their base are fixed");
        assert_eq!(&report.determined[10..], &[true, false, true, false, true, false, false, false],
            "the horizontal arm can swing vertically and the tip can also move sideways");
    }
    #[test]
    fn trial_cap_ends_one_move_and_the_drag_goes_on() {
        let opts = Options::default();
        let (base, end) = four_bar(&opts);
        let mirror = mirror_case(&base, end, &opts);
        let (arm, arm_end) = two_link(&opts);
        for (name, s0, end, target) in [("mirror four-bar", mirror, end, rocker(130.0)), ("two-link arm", arm, arm_end, [30.0, 0.0])] {
            let tol = opts.tolerance * s0.scale();
            let press_bend = elbow_offset(&s0.x, s0.points[end.0]);
            let mut free = s0.clone();
            let whole = free.start_drag(end, &opts).to(&mut free, target);
            assert_eq!(whole.outcome, DragOutcome::Nearest, "{name}: the uncapped move should settle at the limit");

            let mut s = s0.clone();
            let mut drag = s.start_drag(end, &opts);
            let cap = drag.frame.trial_cap;
            drag.frame.trial_cap = 1;
            let r = drag.to(&mut s, target);
            assert_eq!(r.outcome, DragOutcome::NotReached, "{name}: a round at the trial cap ends only this move");
            assert!(r.rounds < whole.rounds, "{name}: the capped move should end before the uncapped one");
            assert!(r.converged, "{name}: the capped move must keep its last accepted pose, which holds the constraints");
            assert!(keeps_side(&s, end, press_bend, tol), "{name}: the capped move flipped the elbow");

            drag.frame.trial_cap = cap;
            let r = drag.to(&mut s, target);
            assert_eq!(r.outcome, whole.outcome, "{name}: the next move of the same drag should finish the work");
            assert!(distance(s.at(end), free.at(end)) <= tol, "{name}: the drag after the cap should end where the uncapped move ends");
            assert!(keeps_side(&s, end, press_bend, tol), "{name}: the elbow flipped after the cap");
            assert_eq!(r.side_enforced, whole.side_enforced, "{name}: the cap must not change the press's side class");
        }
    }

    /// The iteration as it was before the sparse solve: one dense Cholesky of the whole
    /// `J Jᵀ + λI`, no component split and no pinning. Returns the last residual.
    fn solve_dense_reference(s: &mut System, opts: &Options) -> f64 {
        let n = s.x.len();
        let scale = s.scale();
        let tol = opts.tolerance * scale;
        let branches = s.branches();
        let (mut r, mut jac, _) = s.evaluate(&s.x, scale, &branches);
        let mut lambda = 1e-9;
        let mut row = vec![0.0; n];
        for _ in 0..opts.max_iterations {
            if max_abs(&r) <= tol {
                break;
            }
            let m = r.len();
            let mut a = vec![0.0; m * m];
            let mut max_diag: f64 = 0.0;
            for i in 0..m {
                for &(var, value) in jac.row(i) {
                    row[var] = value;
                }
                for j in 0..=i {
                    let sum = jac.row(j).iter().map(|&(var, value)| value * row[var]).sum::<f64>();
                    a[i * m + j] = sum;
                    a[j * m + i] = sum;
                }
                for &(var, _) in jac.row(i) {
                    row[var] = 0.0;
                }
                max_diag = max_diag.max(a[i * m + i]);
            }
            let cost = dot(&r, &r);
            let mut accepted = false;
            while lambda < 1e12 {
                let mut damped = a.clone();
                for i in 0..m {
                    damped[i * m + i] += lambda * max_diag.max(1e-30) + 1e-14 * max_diag;
                }
                if let Some(y) = cholesky_solve(&mut damped, &r, m) {
                    let mut trial = s.x.clone();
                    for i in 0..m {
                        for &(var, value) in jac.row(i) {
                            trial[var] -= value * y[i];
                        }
                    }
                    let (tr, tj, _) = s.evaluate(&trial, scale, &branches);
                    if dot(&tr, &tr) < cost {
                        s.x = trial;
                        r = tr;
                        jac = tj;
                        lambda = (lambda * 0.1).max(1e-12);
                        accepted = true;
                        break;
                    }
                }
                lambda *= 10.0;
            }
            if !accepted {
                break;
            }
        }
        max_abs(&r)
    }

    #[test]
    fn sparse_matches_dense_on_200_entity_truss() {
        // A 20 x 10 grid of joints, each held by two members to joints before it: 200 points,
        // 400 unknowns, 400 rows, rigid. Drawn off its true shape by up to 0.16.
        let (nx, ny, pitch) = (20, 10, 10.0);
        let mut s = System::new();
        let mut grid = Vec::new();
        for j in 0..ny {
            for i in 0..nx {
                let k = j * nx + i;
                let wobble = |salt: usize| (((k * 37 + salt * 11) % 17) as f64 - 8.0) * 0.02;
                grid.push(s.point([i as f64 * pitch + wobble(1), j as f64 * pitch + wobble(2)]));
            }
        }
        let at = |i: usize, j: usize| grid[j * nx + i];
        s.constrain(Constraint::Fix(at(0, 0), [0.0, 0.0]));
        for i in 1..nx {
            s.constrain(Constraint::Distance(at(i - 1, 0), at(i, 0), pitch));
            s.constrain(Constraint::HorizontalPoints(at(0, 0), at(i, 0)));
        }
        for j in 1..ny {
            s.constrain(Constraint::Distance(at(0, j - 1), at(0, j), pitch));
            s.constrain(Constraint::Distance(at(1, j - 1), at(0, j), pitch * 2f64.sqrt()));
            for i in 1..nx {
                s.constrain(Constraint::Distance(at(i - 1, j), at(i, j), pitch));
                s.constrain(Constraint::Distance(at(i, j - 1), at(i, j), pitch));
            }
        }

        // One coupled component, large enough for the sparse factorisation.
        let scale = s.scale();
        let branches = s.branches();
        let fixed = s.clone().pin_fixed();
        let (r, jac, _) = s.evaluate(&s.x, scale, &branches);
        let components: Vec<_> = sparse::split_components(s.x.len(), &jac, &fixed).into_iter()
            .filter(|c| c.vars.iter().any(|&var| !fixed[var])).collect();
        assert_eq!(components.len(), 1, "the truss is one coupled component");
        let m = components[0].rows.len();
        assert_eq!((m, components[0].vars.len()), (398, 398), "every row and unknown off the fixed joint is in it");

        // The sparse factorisation solves the damped normal equations it was given.
        let winv: Vec<f64> = fixed.iter().map(|&fixed| if fixed { 0.0 } else { 1.0 }).collect();
        let slices: Vec<sparse::RowSlice> = components[0].rows.iter().map(|&i| jac.row(i)).collect();
        let a = sparse::form_normal_matrix(m, s.x.len(), &slices, &winv);
        let mut order = sparse::rcm_order(&a);
        order.sort_unstable();
        assert!(order.iter().copied().eq(0..m), "the ordering must be a permutation of the rows");
        let rhs: Vec<f64> = components[0].rows.iter().map(|&i| r[i]).collect();
        let shift = 1e-9 * a.max_diag();
        let mut y = vec![0.0; m];
        assert!(sparse::solve_spd_shifted(&a, shift, &rhs, &mut y, &mut sparse::RcmCache::default()), "the damped truss matrix must factor");
        let mut back = vec![0.0; m];
        for col in 0..m {
            for p in a.col_ptr[col]..a.col_ptr[col + 1] {
                let (row, value) = (a.row_idx[p], a.values[p]);
                back[row] += value * y[col];
                if row != col {
                    back[col] += value * y[row];
                }
            }
            back[col] += shift * y[col];
        }
        let worst = back.iter().zip(&rhs).fold(0.0, |w: f64, (b, r)| w.max((b - r).abs()));
        assert!(worst <= 1e-9 * max_abs(&rhs), "the sparse solve leaves (A + λI)y - r at {worst:e}");

        // The whole solve ends where the dense iteration ends.
        let opts = Options { tolerance: 1e-13, max_iterations: 100 };
        let mut dense = s.clone();
        let dense_residual = solve_dense_reference(&mut dense, &opts);
        let report = s.solve(&opts);
        assert!(report.residual < 1e-10, "the sparse solve left a residual of {:e}", report.residual);
        assert!(dense_residual < 1e-10, "the dense reference left a residual of {dense_residual:e}");
        assert_eq!(report.dof, 0, "the truss is rigid");
        let apart = s.x.iter().zip(&dense.x).fold(0.0, |w: f64, (a, b)| w.max((a - b).abs()));
        assert!(apart < 1e-9, "the sparse and dense solutions are {apart:e} apart");
        assert!(close(s.at(at(nx - 1, ny - 1)), [190.0, 90.0]), "the far corner is at {:?}", s.at(at(nx - 1, ny - 1)));
    }

    #[test]
    fn components_split_at_fixed_points() {
        // Two rectangles that share only their fixed corner at the origin.
        let build = |second_width: f64| {
            let mut s = System::new();
            let origin = s.point([0.3, -0.2]);
            s.constrain(Constraint::Fix(origin, [0.0, 0.0]));
            let mut corners = Vec::new();
            for (sign, width) in [(1.0, 40.0), (-1.0, second_width)] {
                let p = [origin, s.point([sign * 37.0, 1.2]), s.point([sign * 41.0, sign * 18.0]), s.point([-1.0, sign * 23.0])];
                let l = [s.line(p[0], p[1]), s.line(p[1], p[2]), s.line(p[2], p[3]), s.line(p[3], p[0])];
                for c in [Constraint::Horizontal(l[0]), Constraint::Vertical(l[1]), Constraint::Horizontal(l[2]),
                          Constraint::Vertical(l[3]), Constraint::Length(l[0], width), Constraint::Length(l[1], 20.0)] {
                    s.constrain(c);
                }
                corners.push(p);
            }
            (s, origin, corners)
        };
        let (mut s, origin, corners) = build(25.0);
        let fixed = s.clone().pin_fixed();
        assert_eq!(fixed.iter().filter(|&&f| f).count(), 2, "only the origin's two unknowns are pinned");
        let (_, jac, _) = s.evaluate(&s.x, s.scale(), &s.branches());
        let components = sparse::split_components(s.x.len(), &jac, &fixed);
        let coupled: Vec<_> = components.iter().filter(|c| c.vars.iter().any(|&var| !fixed[var])).collect();
        assert_eq!(coupled.len(), 2, "the fixed origin must separate the two rectangles");
        for c in &coupled {
            assert_eq!((c.vars.len(), c.rows.len()), (6, 6), "each rectangle has three free corners and six rows");
            assert!(c.vars.iter().all(|&var| !fixed[var]), "a component must not hold the pinned origin");
        }
        assert!(coupled[0].vars.iter().all(|var| !coupled[1].vars.contains(var)), "the rectangles share no unknown");
        assert_eq!(components.len(), 4, "the origin's two Fix rows stand alone");

        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert_eq!(s.at(origin), [0.0, 0.0], "the shared fixed point sits exactly at its target");
        assert!(close(s.at(corners[0][2]), [40.0, 20.0]) && close(s.at(corners[1][2]), [-25.0, -20.0]),
            "{:?} {:?}", s.at(corners[0][2]), s.at(corners[1][2]));
        // Another width on the second rectangle leaves the first where it was.
        let (mut other, _, other_corners) = build(33.0);
        assert!(other.solve(&Options::default()).well_constrained());
        for (&p, &q) in corners[0].iter().zip(&other_corners[0]) {
            assert!(distance(s.at(p), other.at(q)) < 1e-9, "the first rectangle moved with the second's width");
        }
    }

    #[test]
    fn conflict_sets_distinguish_redundant_conflicting_impossible() {
        let opts = Options::default();
        // Both opposite sides of a rectangle given the same length: the second is implied.
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        let first = s.constrain(Constraint::Length(l[0], 40.0));
        s.constrain(Constraint::Length(l[1], 20.0));
        let second = s.constrain(Constraint::Length(l[2], 40.0));
        let r = s.solve(&opts);
        assert_eq!(r.status, ConstraintStatus::OverConstrainedRedundant { dof: 0, redundant: 1 }, "{r:?}");
        assert_eq!(r.conflicts.len(), 1, "one dependency: {:?}", r.conflicts);
        let group = &r.conflicts[0];
        assert_eq!(group.kind, ConflictKind::Redundant);
        assert!(group.inconsistency < 1e-9, "the lengths agree: {}", group.inconsistency);
        assert!(group.constraints.contains(&first) && group.constraints.contains(&second), "{:?}", group.constraints);

        // A horizontal line 10 long whose ends are 12 apart in x.
        let mut s = System::new();
        let (a, b) = (s.point([0.0, 0.0]), s.point([9.0, 0.5]));
        let line = s.line(a, b);
        s.constrain(Constraint::Fix(a, [0.0, 0.0]));
        s.constrain(Constraint::Horizontal(line));
        let length = s.constrain(Constraint::Length(line, 10.0));
        let across = s.constrain(Constraint::DistanceX(a, b, 12.0));
        let r = s.solve(&opts);
        assert_eq!(r.status, ConstraintStatus::OverConstrainedConflicting { conflicting_groups: 1 }, "{r:?}");
        assert_eq!(r.conflicts.len(), 1, "one dependency: {:?}", r.conflicts);
        let group = &r.conflicts[0];
        assert_eq!(group.kind, ConflictKind::Conflicting);
        assert!(group.constraints.contains(&length) && group.constraints.contains(&across) && group.constraints.len() <= 3,
            "the circuit is the two dimensions: {:?}", group.constraints);
        assert!(group.inconsistency > 1.0, "10 against 12: {}", group.inconsistency);

        // Two radius 10 circles on centres fixed 100 apart cannot touch.
        let mut s = System::new();
        let (c1, c2) = (s.point([0.0, 0.0]), s.point([100.0, 0.0]));
        let (k1, k2) = (s.circle(c1, 10.0), s.circle(c2, 10.0));
        s.constrain(Constraint::Fix(c1, [0.0, 0.0]));
        s.constrain(Constraint::Fix(c2, [100.0, 0.0]));
        s.constrain(Constraint::Radius(k1, 10.0));
        s.constrain(Constraint::Radius(k2, 10.0));
        let touch = s.constrain(Constraint::TangentCircles(k1, k2));
        let r = s.solve(&opts);
        assert_eq!(r.status, ConstraintStatus::OverConstrainedConflicting { conflicting_groups: 1 }, "{r:?}");
        assert_eq!(r.conflicts.len(), 1, "one structural conflict: {:?}", r.conflicts);
        assert_eq!((s.at(c1), s.at(c2)), ([0.0, 0.0], [100.0, 0.0]), "the fixed centres stay");
        let group = &r.conflicts[0];
        assert_eq!(group.kind, ConflictKind::Conflicting, "7 rows over 6 unknowns is structurally conflicting: {group:?}");
        assert!(group.constraints.contains(&touch) && group.inconsistency > 30.0, "{group:?}");

        // Two 10 long links between joints fixed 100 apart: 6 rows over 6 unknowns, independent
        // at a generic pose, so not over-constrained but geometrically impossible. The same one
        // group whether the solve stalls on the collinear fold, beside it, or never moves.
        for (label, b_start, solve_opts) in [
            ("collinear stationary", [50.0, 0.0], opts),
            ("off-axis default solve", [50.0, 30.0], opts),
            ("off-axis non-stationary", [50.0, 30.0], Options { max_iterations: 0, ..opts }),
        ] {
            let mut s = System::new();
            let (a, b, c) = (s.point([0.0, 0.0]), s.point(b_start), s.point([100.0, 0.0]));
            let fix_a = s.constrain(Constraint::Fix(a, [0.0, 0.0]));
            let fix_c = s.constrain(Constraint::Fix(c, [100.0, 0.0]));
            let d_ab = s.constrain(Constraint::Distance(a, b, 10.0));
            let d_bc = s.constrain(Constraint::Distance(b, c, 10.0));
            let r = s.solve(&solve_opts);
            assert_eq!(r.status, ConstraintStatus::OverConstrainedConflicting { conflicting_groups: 1 }, "{label}: {r:?}");
            assert_eq!(r.conflicts.len(), 1, "{label}: {:?}", r.conflicts);
            let group = &r.conflicts[0];
            assert_eq!(group.kind, ConflictKind::GeometricallyImpossible, "{label}: {group:?}");
            assert_eq!(group.constraints, vec![fix_a, fix_c, d_ab, d_bc], "{label}: {group:?}");
            assert!(group.inconsistency > 30.0, "{label}: {}", group.inconsistency);
        }
    }

    #[test]
    fn point_freedom_reports_line_slide_and_circle_orbit() {
        let mut s = System::new();
        let (a, b) = (s.point([0.0, 0.0]), s.point([10.0, 5.0]));
        let line = s.line(a, b);
        s.constrain(Constraint::Fix(a, [0.0, 0.0]));
        s.constrain(Constraint::Fix(b, [10.0, 5.0]));
        let slider = s.point([4.0, 2.4]);
        s.constrain(Constraint::PointOnLine(slider, line));
        let centre = s.point([0.0, 20.0]);
        let ring = s.circle(centre, 5.0);
        s.constrain(Constraint::Fix(centre, [0.0, 20.0]));
        s.constrain(Constraint::Radius(ring, 5.0));
        let orbiter = s.point([3.2, 24.1]);
        s.constrain(Constraint::PointOnCircle(orbiter, ring));
        let loose_centre = s.point([30.0, 30.0]);
        let loose = s.circle(loose_centre, 2.0);
        let r = s.solve(&Options::default());
        assert_eq!(r.status, ConstraintStatus::UnderConstrained { dof: 5 }, "{r:?}");
        assert_eq!((r.point_freedoms.len(), r.circle_freedoms.len()), (s.points.len(), s.circles.len()));
        let cross = |u: P2, v: P2| (u[0] * v[1] - u[1] * v[0]).abs();
        let unit = |u: P2| (u[0].hypot(u[1]) - 1.0).abs() < 1e-12;

        let free = r.point_freedoms[slider.0];
        assert_eq!((free.point, free.dof), (slider, 1), "a point on a line slides: {free:?}");
        assert!(unit(free.axes[0]) && cross(free.axes[0], [10.0, 5.0]) < 1e-9 && free.axes[1] == [0.0, 0.0], "along the line: {free:?}");
        let free = r.point_freedoms[orbiter.0];
        let radial = [s.at(orbiter)[0], s.at(orbiter)[1] - 20.0];
        assert_eq!(free.dof, 1, "a point on a circle orbits: {free:?}");
        assert!(unit(free.axes[0]) && (free.axes[0][0] * radial[0] + free.axes[0][1] * radial[1]).abs() < 1e-9, "tangent to the circle: {free:?}");
        assert_eq!(r.point_freedoms[a.0], PointFreedom { point: a, dof: 0, axes: [[0.0; 2]; 2] }, "a fixed point is locked");
        let free = r.point_freedoms[loose_centre.0];
        assert!(free.dof == 2 && unit(free.axes[0]) && unit(free.axes[1])
            && (free.axes[0][0] * free.axes[1][0] + free.axes[0][1] * free.axes[1][1]).abs() < 1e-12, "a loose point is free in the plane: {free:?}");

        let held = r.circle_freedoms[ring.0];
        assert_eq!((held.circle, held.center_dof, held.radius_free), (ring, 0, false), "{held:?}");
        let free = r.circle_freedoms[loose.0];
        assert_eq!((free.center_dof, free.radius_free), (2, true), "{free:?}");
    }

    #[test]
    fn driven_dimension_does_not_remove_dof() {
        let opts = Options::default();
        let mut s = System::new();
        let (p, l) = rect(&mut s);
        s.constrain(Constraint::Fix(p[0], [0.0, 0.0]));
        s.constrain(Constraint::Length(l[0], 40.0));
        let before = s.clone().solve(&opts);
        assert_eq!(before.dof, 1, "the height is free");
        assert!(before.driven_values.is_empty());

        let diagonal = s.constrain_driven(Constraint::Distance(p[0], p[2], 0.0));
        let radius_free = s.constrain_driven(Constraint::Horizontal(l[1]));
        let r = s.solve(&opts);
        assert!(r.converged, "a driven dimension is not enforced: {r:?}");
        assert_eq!((r.dof, r.status), (1, ConstraintStatus::UnderConstrained { dof: 1 }), "a driven dimension takes no freedom");
        assert!(r.redundant.is_empty() && r.conflicts.is_empty());
        let (q0, q2) = (s.at(p[0]), s.at(p[2]));
        let measured = (q2[0] - q0[0]).hypot(q2[1] - q0[1]);
        assert_eq!(r.driven_values, [(diagonal, measured)], "the diagonal is reported as solved; a driven geometric constraint has no value");
        assert!((measured - 40f64.hypot(q2[1])).abs() < 1e-9, "{measured}");
        assert!(s.is_driven(diagonal) && s.is_driven(radius_free) && !s.is_driven(0));
        assert_eq!(s.measure_constraint(&Constraint::Length(l[0], 0.0)), Some(distance(s.at(p[0]), s.at(p[1]))));
        assert_eq!(s.measure_constraint(&Constraint::Horizontal(l[0])), None);

        // A drag neither enforces the driven dimension nor trips on it.
        let moved = s.drag(p[2], [40.0, 31.0], &opts);
        assert!(moved.converged && close(s.at(p[2]), [40.0, 31.0]), "{moved:?} {:?}", s.at(p[2]));

        // Made driving, it takes the last freedom; removed, the freedom is back.
        assert!(s.remove_constraint(radius_free) && !s.remove_constraint(99));
        s.constraints[diagonal].set_value(50.0);
        s.set_driven(diagonal, false);
        let r = s.solve(&opts);
        assert!(r.well_constrained() && r.driven_values.is_empty(), "{r:?}");
        assert!(close(s.at(p[2]), [40.0, 30.0]), "a 30-40-50 triangle: {:?}", s.at(p[2]));
        s.set_driven(diagonal, true);
        assert!(s.remove_constraint(diagonal));
        let id = s.constrain(Constraint::Horizontal(l[0]));
        assert!(!s.is_driven(id), "a new constraint must not inherit a removed one's flag");
        assert_eq!(s.solve(&opts).dof, 1);
    }

    #[test]
    fn new_constraints_fix_xy_collinear_concentric_diameter_arc_angle_tangent_arcs() {
        let mut s = System::new();
        // Two collinear lines on y = 2 from a point fixed by its coordinates.
        let p: Vec<_> = [[0.7, 2.3], [10.4, 1.6], [15.2, 2.9], [19.5, 1.2]].into_iter().map(|at| s.point(at)).collect();
        let (l1, l2) = (s.line(p[0], p[1]), s.line(p[2], p[3]));
        s.constrain(Constraint::FixX(p[0], 1.0));
        s.constrain(Constraint::FixY(p[0], 2.0));
        s.constrain(Constraint::Horizontal(l1));
        s.constrain(Constraint::Length(l1, 10.0));
        s.constrain(Constraint::Collinear(l1, l2));
        s.constrain(Constraint::DistanceX(p[1], p[2], 5.0));
        s.constrain(Constraint::Length(l2, 4.0));
        // Two concentric circles by their diameters.
        let (q1, q2) = (s.point([0.2, 9.7]), s.point([1.1, 10.6]));
        let (k1, k2) = (s.circle(q1, 3.5), s.circle(q2, 6.6));
        s.constrain(Constraint::Fix(q1, [0.0, 10.0]));
        s.constrain(Constraint::Concentric(k1, k2));
        let small = s.constrain(Constraint::Diameter(k1, 8.0));
        s.constrain(Constraint::Diameter(k2, 12.0));
        // A quarter arc, and a half arc that leaves its end smoothly.
        let (o1, s1, e1) = (s.point([30.0, 0.0]), s.point([35.0, 0.0]), s.point([30.6, 4.8]));
        let a1 = s.arc(o1, s1, e1);
        s.constrain(Constraint::Fix(o1, [30.0, 0.0]));
        s.constrain(Constraint::Fix(s1, [35.0, 0.0]));
        let quarter = s.constrain(Constraint::ArcAngle(a1, PI / 2.0));
        let (o2, e2) = (s.point([30.4, 8.3]), s.point([29.5, 11.2]));
        let a2 = s.arc(o2, e1, e2);
        s.constrain(Constraint::Radius(s.arcs[a2.0].circle, 3.0));
        s.constrain(Constraint::TangentArcs(a1, a2, e1));
        s.constrain(Constraint::ArcAngle(a2, PI));

        // The analytic Jacobian against central differences, at the pose as drawn.
        let scale = s.scale();
        let branches = s.branches();
        let n = s.x.len();
        let (r, jac, rows) = s.evaluate(&s.x, scale, &branches);
        let dense = jac.dense();
        let h = 1e-6;
        for var in 0..n {
            let (mut plus, mut minus) = (s.x.clone(), s.x.clone());
            plus[var] += h;
            minus[var] -= h;
            let (rp, _, _) = s.evaluate(&plus, scale, &branches);
            let (rm, _, _) = s.evaluate(&minus, scale, &branches);
            for i in 0..r.len() {
                let error = ((rp[i] - rm[i]) / (2.0 * h) - dense[i * n + var]).abs();
                assert!(error < 1e-7, "{:?}: d(row {i})/d(x{var}) is off by {error:e}", s.constraints[rows[i]]);
            }
        }

        let r = s.solve(&Options::default());
        assert!(r.well_constrained(), "{r:?}");
        assert_eq!(s.at(p[0]), [1.0, 2.0], "FixX and FixY pin the point exactly");
        assert!(close(s.at(p[1]), [11.0, 2.0]) && close(s.at(p[2]), [16.0, 2.0]) && close(s.at(p[3]), [20.0, 2.0]),
            "Collinear puts the second line on the first: {:?} {:?}", s.at(p[2]), s.at(p[3]));
        assert!(close(s.at(q2), [0.0, 10.0]), "Concentric moves the second centre: {:?}", s.at(q2));
        assert!((s.radius(k1) - 4.0).abs() < 1e-7 && (s.radius(k2) - 6.0).abs() < 1e-7, "Diameter sets twice the radius");
        assert!(close(s.at(e1), [30.0, 5.0]), "ArcAngle ends the quarter arc: {:?}", s.at(e1));
        assert!(close(s.at(o2), [30.0, 8.0]), "TangentArcs lines the centres up with the shared point: {:?}", s.at(o2));
        assert!(close(s.at(e2), [30.0, 11.0]), "ArcAngle ends the half arc: {:?}", s.at(e2));

        let quarter_c = s.constraints[quarter];
        assert!((s.measure_constraint(&quarter_c).unwrap() - PI / 2.0).abs() < 1e-9);
        assert!((s.measure_constraint(&s.constraints[small]).unwrap() - 8.0).abs() < 1e-9);
        assert_eq!((quarter_c.value(), s.constraints[small].value()), (Some(PI / 2.0), Some(8.0)));
        // A sweep past half a turn is a root of the same wrapped residual.
        assert!(s.constraints[quarter].set_value(1.5 * PI) && s.constraints[small].set_value(9.0));
        let r = s.solve(&Options::default());
        assert!(r.converged, "{r:?}");
        assert!(close(s.at(e1), [30.0, -5.0]) && (s.radius(k1) - 4.5).abs() < 1e-7, "{:?} {}", s.at(e1), s.radius(k1));
        assert!((s.measure_constraint(&s.constraints[quarter]).unwrap() - 1.5 * PI).abs() < 1e-9);
    }

    #[test]
    fn to_sketch_extracts_rounded_slot_with_hole_and_skips_construction() {
        use crate::sketch::{Seg, Shape, Tolerance};
        // A slot of two half circles and two tangent lines, as a sketch draws it: the arcs' ends
        // are their own points, held on the lines' ends by Coincident.
        let mut s = System::new();
        let c1 = s.point([0.0, 0.0]);
        let c2 = s.point([28.0, 1.0]);
        let (p1, p2, p3, p4) = (s.point([0.0, -5.5]), s.point([29.0, -4.0]), s.point([27.0, 6.0]), s.point([1.0, 5.0]));
        let [e1, e2, e3, e4] = [p1, p2, p3, p4].map(|p| {
            let at = s.at(p);
            let e = s.point(at);
            s.constrain(Constraint::Coincident(e, p));
            e
        });
        let a1 = s.arc(c2, e2, e3);
        let a2 = s.arc(c1, e4, e1);
        let (bottom, top) = (s.line(p1, p2), s.line(p3, p4));
        let (k1, k2) = (s.arcs[a1.0].circle, s.arcs[a2.0].circle);
        for c in [Constraint::Fix(c1, [0.0, 0.0]), Constraint::HorizontalPoints(c1, c2), Constraint::Distance(c1, c2, 30.0),
                  Constraint::EqualRadius(k1, k2), Constraint::Radius(k1, 5.0), Constraint::TangentAt(bottom, k2, e1),
                  Constraint::TangentAt(bottom, k1, e2), Constraint::TangentAt(top, k1, e3), Constraint::TangentAt(top, k2, e4)] {
            s.constrain(c);
        }
        // A hole in the middle, on the crossing of two construction centre lines.
        let mid = s.point([14.0, 0.5]);
        let hole = s.circle(mid, 2.2);
        let axis = s.line(c1, c2);
        let (up, down) = (s.point([15.5, 8.0]), s.point([14.5, -8.0]));
        let cross_axis = s.line(down, up);
        for c in [Constraint::Midpoint(mid, axis), Constraint::Radius(hole, 2.0), Constraint::Midpoint(mid, cross_axis),
                  Constraint::Vertical(cross_axis), Constraint::Length(cross_axis, 16.0)] {
            s.constrain(c);
        }
        assert!(s.solve(&Options::default()).well_constrained());

        // The centre lines as profile lines dangle and branch.
        assert!(matches!(s.to_sketch(ProfileOptions::default()), Err(ProfileError::OpenEdge { .. })), "a centre line is an open edge until it is construction");
        s.set_line_construction(axis, true);
        s.set_line_construction(cross_axis, true);
        assert!(s.is_line_construction(axis) && !s.is_line_construction(bottom));

        let sketch = s.to_sketch(ProfileOptions::default()).expect("the slot is closed");
        assert_eq!(sketch.shapes.len(), 2, "one path and one circle, no arc circles and no centre lines: {:?}", sketch.shapes);
        let Shape::Path { start, segs } = &sketch.shapes[0] else { panic!("the slot is a path: {:?}", sketch.shapes[0]) };
        // Counter-clockwise from the bottom line's start: line, right arc, line, left arc.
        assert!(close(*start, [0.0, -5.0]), "{start:?}");
        let ends = [[30.0, -5.0], [30.0, 5.0], [0.0, 5.0], [0.0, -5.0]];
        assert_eq!(segs.len(), 4);
        for (i, (seg, end)) in segs.iter().zip(ends).enumerate() {
            match (i % 2, seg) {
                (0, Seg::Line(to)) => assert!(close(*to, end), "segment {i} ends at {to:?}"),
                (1, Seg::ArcRadius { to, r, .. }) => {
                    assert!(close(*to, end), "segment {i} ends at {to:?}");
                    assert!((r - 5.0).abs() < 1e-7, "the arc keeps its exact radius, counter-clockwise: {r}");
                }
                _ => panic!("segment {i} is {seg:?}"),
            }
        }
        let Shape::Circle { center, r } = sketch.shapes[1] else { panic!("the hole is a circle: {:?}", sketch.shapes[1]) };
        assert!(close(center, [15.0, 0.0]) && (r - 2.0).abs() < 1e-7, "{center:?} {r}");
        let regions = sketch.regions(&Tolerance::default()).unwrap();
        assert_eq!((regions.len(), regions[0].holes.len()), (1, 1), "the circle is a hole in the slot");
        let area = 30.0 * 10.0 + PI * 25.0 - PI * 4.0;
        assert!((regions[0].area() - area).abs() < 1.0, "area {} against {area}", regions[0].area());

        // The same slot as an island's hole runs clockwise: arcs walked backwards, negative radius.
        let mut nested = s.clone();
        let far = [nested.point([-20.0, -20.0]), nested.point([50.0, -20.0]), nested.point([50.0, 20.0]), nested.point([-20.0, 20.0])];
        for i in 0..4 {
            nested.line(far[i], far[(i + 1) % 4]);
        }
        let sketch = nested.to_sketch(ProfileOptions::default()).unwrap();
        assert_eq!(sketch.shapes.len(), 3);
        let Shape::Path { segs, .. } = &sketch.shapes[0] else { panic!() };
        assert!(segs.iter().filter(|seg| matches!(seg, Seg::ArcRadius { r, .. } if (r + 5.0).abs() < 1e-7)).count() == 2, "a hole's arcs are clockwise: {segs:?}");
        let regions = sketch.regions(&Tolerance::default()).unwrap();
        assert_eq!(regions.len(), 2, "the plate with the slot cut out, and the island the circle leaves in it");
        assert!((regions.iter().map(|r| r.area()).sum::<f64>() - (70.0 * 40.0 - (30.0 * 10.0 + PI * 25.0) + PI * 4.0)).abs() < 1.0);

        // A three-quarter arc closed by its chord keeps the long way round.
        let mut d = System::new();
        let (o, from, to) = (d.point([0.0, 0.0]), d.point([5.0, 0.0]), d.point([0.0, -5.0]));
        let arc = d.arc(o, from, to);
        let chord = d.line(to, from);
        let sketch = d.to_sketch(ProfileOptions::default()).unwrap();
        let Shape::Path { start, segs } = &sketch.shapes[0] else { panic!() };
        assert_eq!((*start, segs.as_slice()), ([0.0, -5.0], [Seg::Line([5.0, 0.0]), Seg::ArcRadius { to: [0.0, -5.0], r: 5.0, large: true }].as_slice()));
        assert!((sketch.regions(&Tolerance::default()).unwrap()[0].area() - (0.75 * PI * 25.0 + 12.5)).abs() < 0.6);

        // What cannot be a profile says why.
        let stub = d.line(from, o);
        assert_eq!(d.to_sketch(ProfileOptions::default()), Err(ProfileError::OpenEdge { line_or_arc: "line 1".into(), endpoint: [0.0, 0.0] }));
        let open = ProfileOptions { require_closed: false, ..ProfileOptions::default() };
        assert_eq!(d.to_sketch(open).unwrap(), sketch, "without require_closed a dangling edge is left out");
        d.line(o, to);
        assert_eq!(d.to_sketch(ProfileOptions::default()), Err(ProfileError::BranchVertex { at: [5.0, 0.0], degree: 3 }));
        d.set_line_construction(stub, true);
        d.set_line_construction(LineId(2), true);
        d.set_line_construction(chord, true);
        d.set_arc_construction(arc, true);
        assert!(d.is_arc_construction(arc));
        assert_eq!(d.to_sketch(ProfileOptions::default()), Err(ProfileError::Empty), "an arc's backing circle is never a shape");
        d.set_arc_construction(arc, false);
        d.set_line_construction(chord, false);
        let lone = d.circle(o, 1.0);
        d.set_circle_construction(lone, true);
        assert!(d.is_circle_construction(lone));
        assert_eq!(d.to_sketch(ProfileOptions::default()).unwrap(), sketch, "a construction circle is left out");
    }
}
