//! The strings of one note as one coupled system (Weinreich, JASA 1977).
//!
//! Every string of a unison ends on the same point of the bridge, in both
//! of its polarisations. Per partial, in the frame rotating at the partial's
//! frequency, the complex envelopes a = (vertical 1..N, horizontal 1..N)
//! follow
//!
//! ```text
//! da/dt = A a,   A[(p,i),(q,j)] = delta d_(p,i) - kappa y_pq
//! d_(v,i) = -s + j e_i              d_(h,i) = -s hl + j (e_i + e_pol)
//! kappa   = (g + j pull) / N        y = [[1, chi], [chi, eta]]
//! ```
//!
//! `s` is the string's own loss, `e_i` string i's mistuning (rad/s), `g` the
//! rate at which the bridge drains the strings moving together, `pull` its
//! reactive part and `y` the bridge's normalised admittance over the two
//! directions. The coupling term is the same for every pair of strings:
//! that is all the unison physics there is. Prompt and aftersound, the beat
//! and the lock are what this system's modes do, and none of them is put in
//! by hand:
//!
//! - strings closer together than the drain lock: one mode takes nearly the
//!   whole blow and falls at s + g, and what is left rings on at about s;
//! - strings further apart ring one mode each at s + g / N and beat;
//! - a blow that is uneven across the strings leaves an aftersound in
//!   quadrature with the prompt, which is why a well-tuned unison's
//!   aftersound has no hole where the two meet.
//!
//! The hammer sets a(0) = u, with u_(v,i) = h_i and u_(h,i) = pd h_i. The
//! bridge force is read as w_main = (1/N .. | 0 ..) vertically and
//! w_side = (0 .. | rho/N ..) horizontally, and for the modes
//! A x_m = lambda_m x_m the heard partial is sum_m R_m exp(lambda_m t) with
//! R_m = (w . x_m)(x_m . u) / (x_m . x_m), no conjugates: A is complex
//! symmetric.
//!
//! `solve` runs once per partial at construction; nothing here runs per
//! sample. The system is at most 6 x 6, so its modes come from the
//! characteristic polynomial: Faddeev-LeVerrier gives the polynomial and,
//! with it, the adjugate of z - A as a matrix polynomial, and the adjugate
//! at a root over the polynomial's derivative there is that mode's
//! projector x x^T / (x . x). No eigenvector is formed, and two modes at
//! the same frequency (strings in perfect tune) need no special case.

pub const MAX_STRINGS: usize = 3;
pub const MAX_MODES: usize = 2 * MAX_STRINGS;

/// One partial of one note: see the module notes for the symbols.
#[derive(Clone, Copy, Debug)]
pub struct Unison {
    pub strings: usize,
    /// Intrinsic loss of the vertical polarisation, 1/s.
    pub s: f64,
    /// The horizontal polarisation's loss as a multiple of `s`.
    pub hl: f64,
    /// Each string's mistuning at this partial, rad/s.
    pub e: [f64; MAX_STRINGS],
    /// Offset of the horizontal polarisation, rad/s.
    pub e_pol: f64,
    /// Reactive lateral end correction for differential motion of the
    /// bridge pins. Common horizontal translation stores no shear energy.
    pub shear: f64,
    /// In-phase drain of the whole unison, 1/s, and its reactive part.
    pub g: f64,
    pub pull: f64,
    /// Bridge cross term and horizontal share of the admittance.
    pub chi: f64,
    pub eta: f64,
    /// The hammer's sideways drive and how the horizontal force radiates.
    pub pd: f64,
    pub rho: f64,
    /// The blow on each string, mean 1.
    pub h: [f64; MAX_STRINGS],
}

/// One mode of the coupled system.
#[derive(Clone, Copy, Debug)]
pub struct Mode {
    /// Rate and frequency offset: exp(lambda t), 1/s and rad/s.
    pub lambda: C64,
    /// Residue in the vertical bridge force.
    pub main: C64,
    /// Residue in the horizontal bridge force.
    pub side: C64,
}

const ZERO: C64 = C64 { re: 0.0, im: 0.0 };
const ONE: C64 = C64 { re: 1.0, im: 0.0 };
type Matrix = [[C64; MAX_MODES]; MAX_MODES];

/// Where the modes of an even pair meet (mistuning = drain) the system has
/// one mode less than its size: the two residues grow without bound, with
/// opposite signs, and single-precision oscillators cannot cancel them. A
/// residue past this many times the whole response means the partial sits
/// on that point; its strings are moved apart by 3 % and solved again.
const RESIDUE_BOUND: f64 = 8.0;

/// The modes of one partial, in no particular order, and how many there are
/// (twice the string count).
pub fn solve(unison: &Unison) -> ([Mode; MAX_MODES], usize) {
    let mut u = *unison;
    let n = u.strings.clamp(1, MAX_STRINGS);
    let whole = u.h[..n].iter().sum::<f64>().abs() / n as f64;
    if u.e[..n].iter().all(|&e| e == u.e[0]) {
        // The equal-frequency antisymmetric subspace has exactly zero
        // bridge pickup. The same solver handles its audible 2-D complement.
        u.h[0] = u.h[..n].iter().sum::<f64>() / n as f64;
        u.strings = 1;
    }
    let mut out = decompose(&u);
    for _ in 0..4 {
        let bound = RESIDUE_BOUND * whole.max(1e-12);
        if out.0[..out.1]
            .iter()
            .all(|m| m.main.abs2().sqrt() <= bound && m.side.abs2().sqrt() <= bound * u.rho.abs().max(1e-12))
        {
            break;
        }
        u.e.iter_mut().for_each(|e| *e *= 1.03);
        out = decompose(&u);
    }
    out
}

fn decompose(u: &Unison) -> ([Mode; MAX_MODES], usize) {
    let ns = u.strings.clamp(1, MAX_STRINGS);
    let n = 2 * ns;
    let kappa = C64::new(u.g / ns as f64, u.pull / ns as f64);
    let mut a: Matrix = [[ZERO; MAX_MODES]; MAX_MODES];
    for i in 0..n {
        for j in 0..n {
            let y = match (i < ns, j < ns) {
                (true, true) => 1.0,
                (false, false) => u.eta,
                _ => u.chi,
            };
            a[i][j] = kappa.scale(-y);
            if i >= ns && j >= ns {
                a[i][j].im += u.shear * ((i == j) as u8 as f64 - 1. / ns as f64);
            }
        }
        let own = if i < ns {
            C64::new(-u.s, u.e[i])
        } else {
            C64::new(-u.s * u.hl, u.e[i - ns] + u.e_pol)
        };
        a[i][i] = a[i][i].add(own);
    }
    // Centre and scale: the roots then lie within a few units of zero
    // whatever the partial's rates are.
    let mut centre = ZERO;
    for i in 0..n {
        centre = centre.add(a[i][i]);
    }
    centre = centre.scale(1.0 / n as f64);
    let mut size = 0.0f64;
    for i in 0..n {
        a[i][i] = a[i][i].sub(centre);
        for j in 0..n {
            size = size.max(a[i][j].abs2());
        }
    }
    let size = size.sqrt().max(1e-300);
    for row in a.iter_mut().take(n) {
        for v in row.iter_mut().take(n) {
            *v = v.scale(1.0 / size);
        }
    }
    // Faddeev-LeVerrier: det(z - A) = z^n + c[1] z^(n-1) + .. + c[n] and
    // adj(z - A) = sum_k z^(n-1-k) m[k].
    let mut m = [[[ZERO; MAX_MODES]; MAX_MODES]; MAX_MODES];
    let mut c = [ZERO; MAX_MODES + 1];
    c[0] = ONE;
    for i in 0..n {
        m[0][i][i] = ONE;
    }
    // A is diagonal plus the two rank-one polarization pickups. Apply it
    // to each column of the previous coefficient in O(n²) per iteration.
    let vv = kappa.scale(-1. / size);
    let vh = vv.scale(u.chi);
    let hh = vv.scale(u.eta).sub(C64::new(0., u.shear / (ns as f64 * size)));
    let diag: [C64; MAX_MODES] = std::array::from_fn(|i| a[i][i].sub(if i < ns { vv } else { hh }));
    for k in 1..=n {
        let mut am: Matrix = [[ZERO; MAX_MODES]; MAX_MODES];
        let mut trace = ZERO;
        let previous = &m[k - 1];
        for j in 0..n {
            let vertical = previous[..ns].iter().fold(ZERO, |sum, row| sum.add(row[j]));
            let lateral = previous[ns..n].iter().fold(ZERO, |sum, row| sum.add(row[j]));
            let column = [
                vv.mul(vertical).add(vh.mul(lateral)),
                vh.mul(vertical).add(hh.mul(lateral)),
            ];
            for i in 0..n {
                am[i][j] = diag[i].mul(previous[i][j]).add(column[(i >= ns) as usize]);
            }
            trace = trace.add(am[j][j]);
        }
        c[k] = trace.scale(-1.0 / k as f64);
        if k < n {
            for i in 0..n {
                am[i][i] = am[i][i].add(c[k]);
            }
            m[k] = am;
        }
    }
    // value and derivative of the polynomial at z
    let poly = |z: C64| {
        let (mut p, mut d) = (ONE, ZERO);
        for ck in &c[1..=n] {
            d = d.mul(z).add(p);
            p = p.mul(z).add(*ck);
        }
        (p, d)
    };
    // Aberth: all roots at once, each step a Newton step that also keeps
    // the roots off one another.
    let mut z = [ZERO; MAX_MODES];
    for (k, zk) in z.iter_mut().enumerate().take(n) {
        *zk = C64::expj(core::f64::consts::TAU * k as f64 / n as f64 + 0.4).scale(0.6 + 0.07 * k as f64);
    }
    for _ in 0..200 {
        let mut moved = 0.0f64;
        for k in 0..n {
            let (p, d) = poly(z[k]);
            if p.abs2() == 0.0 {
                continue;
            }
            if d.abs2() == 0.0 {
                // on a stationary point of the polynomial: step off it
                z[k] = z[k].add(C64::new(1e-6, 1e-6));
                moved = 1.0;
                continue;
            }
            let w = p.div(d);
            if w.abs2() < 1e-23 {
                continue;
            }
            let mut repel = ZERO;
            for j in (0..n).filter(|&j| j != k) {
                let gap = z[k].sub(z[j]);
                if gap.abs2() > 0.0 {
                    repel = repel.add(ONE.div(gap));
                }
            }
            let den = ONE.sub(w.mul(repel));
            let step = if den.abs2() > 1e-24 { w.div(den) } else { w };
            z[k] = z[k].sub(step);
            moved = moved.max(step.abs2());
        }
        if moved < 1e-21 {
            break;
        }
    }
    // Two roots on the very same value would divide by a zero derivative;
    // a hair apart they share the pair's projector between them.
    for k in 1..n {
        for j in 0..k {
            if z[k].sub(z[j]).abs2() < 1e-24 {
                z[k] = z[k].add(C64::new(5e-10, 0.0));
                z[j] = z[j].sub(C64::new(5e-10, 0.0));
            }
        }
    }
    // Contract each adjugate coefficient with the excitation and the
    // bridge pickup once. Only two scalar polynomials remain per root.
    let mut pickup = [[ZERO; 2]; MAX_MODES];
    for k in 0..n {
        for i in 0..n {
            for j in 0..n {
                let blow = if j < ns { u.h[j] } else { u.pd * u.h[j - ns] };
                let direction = (i >= ns) as usize;
                pickup[k][direction] = pickup[k][direction].add(m[k][i][j].scale(blow));
            }
        }
    }
    let mut out = [Mode {
        lambda: ZERO,
        main: ZERO,
        side: ZERO,
    }; MAX_MODES];
    for (k, mode) in out.iter_mut().enumerate().take(n) {
        let (_, d) = poly(z[k]);
        mode.lambda = z[k].scale(size).add(centre);
        if d.abs2() == 0.0 {
            continue;
        }
        let mut residue = [ZERO; 2];
        for coefficient in &pickup[..n] {
            for j in 0..2 {
                residue[j] = residue[j].mul(z[k]).add(coefficient[j]);
            }
        }
        mode.main = residue[0].div(d).scale(1. / ns as f64);
        mode.side = residue[1].div(d).scale(u.rho / ns as f64);
    }
    (out, n)
}

#[derive(Clone, Copy, Debug)]
pub struct C64 {
    pub re: f64,
    pub im: f64,
}

impl C64 {
    pub(crate) fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }
    /// e^(j phase)
    pub(crate) fn expj(phase: f64) -> Self {
        let (s, c) = phase.sin_cos();
        Self::new(c, s)
    }
    pub(crate) fn conj(self) -> Self {
        Self::new(self.re, -self.im)
    }
    pub(crate) fn add(self, o: Self) -> Self {
        Self::new(self.re + o.re, self.im + o.im)
    }
    pub(crate) fn sub(self, o: Self) -> Self {
        Self::new(self.re - o.re, self.im - o.im)
    }
    pub(crate) fn mul(self, o: Self) -> Self {
        Self::new(self.re * o.re - self.im * o.im, self.re * o.im + self.im * o.re)
    }
    pub(crate) fn div(self, o: Self) -> Self {
        let d = (o.re * o.re + o.im * o.im).max(1e-30);
        Self::new(
            (self.re * o.re + self.im * o.im) / d,
            (self.im * o.re - self.re * o.im) / d,
        )
    }
    pub(crate) fn scale(self, k: f64) -> Self {
        Self::new(self.re * k, self.im * k)
    }
    pub(crate) fn abs2(self) -> f64 {
        self.re * self.re + self.im * self.im
    }
}
