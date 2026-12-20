//! Strictly passive multi-port acoustic junctions and Wave Digital Filter (WDF) bilinear
//! reactive 1-port companion models.
//!
//! Every junction satisfies exact discrete-time energy balance (`E_out <= E_in`) unconditionally
//! at all frequencies and sample rates.

use crate::{clamp_sample_rate, flush_denormal};

/// Passive `N`-port resistive star junction in force/velocity wave form.
///
/// Computes `v_J = (2 * sum(Z_k * v_in_k) + f_ext) / (R_L + sum(Z_k))`, writes
/// `v_out_k = v_J - v_in_k`, and returns `(v_J, f_load = R_L * v_J)`.
/// With `f_ext == 0`, dissipated power is `R_L * v_J^2 >= 0` identically.
#[inline]
pub fn scatter_star_velocity(
    impedances: &[f64],
    v_in: &[f64],
    r_load: f64,
    f_ext: f64,
    v_out: &mut [f64],
) -> (f64, f64) {
    let n = impedances.len().min(v_in.len()).min(v_out.len());
    let r_load = r_load.max(0.0);
    let mut sum_z = r_load;
    let mut num = f_ext;
    for i in 0..n {
        let z = impedances[i].max(0.0);
        sum_z += z;
        num += 2.0 * z * v_in[i];
    }
    if sum_z <= 1e-30 {
        for o in &mut v_out[..n] {
            *o = 0.0;
        }
        return (0.0, 0.0);
    }
    let v_j = num / sum_z;
    for i in 0..n {
        v_out[i] = v_j - v_in[i];
    }
    (v_j, r_load * v_j)
}

/// Passive `N`-port resistive star junction in pressure/flow wave form (bore steps, tone holes).
///
/// Computes `p_J = (2 * sum(Y_k * p_in_k) + u_ext) / (G_L + sum(Y_k))`, writes
/// `p_out_k = p_J - p_in_k`, and returns `(p_J, u_load = G_L * p_J)`.
#[inline]
pub fn scatter_star_pressure(
    admittances: &[f64],
    p_in: &[f64],
    g_load: f64,
    u_ext: f64,
    p_out: &mut [f64],
) -> (f64, f64) {
    scatter_star_velocity(admittances, p_in, g_load, u_ext, p_out)
}

/// Fixed-port-count passive resistive star junction with precomputed reciprocal denominator
/// (zero division on the hot path).
#[derive(Clone, Debug)]
pub struct ResistiveStar<const N: usize> {
    weights: [f64; N],
    load: f64,
    inv_denom: f64,
}

impl<const N: usize> ResistiveStar<N> {
    /// Construct from port impedances (or admittances) and passive load `>= 0`.
    pub fn new(weights: [f64; N], load: f64) -> Self {
        let mut s = Self {
            weights: [0.0; N],
            load: 0.0,
            inv_denom: 0.0,
        };
        s.set_params(weights, load);
        s
    }

    /// Update weights and load.
    pub fn set_params(&mut self, weights: [f64; N], load: f64) {
        let mut sum = load.max(0.0);
        for i in 0..N {
            let w = weights[i].max(0.0);
            self.weights[i] = w;
            sum += w;
        }
        self.load = load.max(0.0);
        self.inv_denom = if sum > 1e-30 { 1.0 / sum } else { 0.0 };
    }

    /// Scatter `N` incoming waves with optional external excitation `ext`, returning
    /// `(junction_val, load_reaction, outgoing_waves)`.
    #[inline]
    pub fn scatter(&self, incoming: [f64; N], ext: f64) -> (f64, f64, [f64; N]) {
        let mut num = ext;
        for i in 0..N {
            num += 2.0 * self.weights[i] * incoming[i];
        }
        let j_val = num * self.inv_denom;
        let mut out = [0.0; N];
        for i in 0..N {
            out[i] = j_val - incoming[i];
        }
        (j_val, self.load * j_val, out)
    }
}

/// Bilinear Wave Digital Filter (WDF) lossless mass / inductor companion 1-port (`F = M * dv/dt`).
///
/// Companion law:
/// - `R_M = 2 * M * fs >= 0`
/// - `F[n] = R_M * v[n] - s[n - 1]`
/// - `s[n] = 2 * R_M * v[n] - s[n - 1]`
///
/// Exact discrete-time stored energy is `E[n] = s[n]^2 / (4 * R_M) >= 0`.
#[derive(Clone, Copy, Debug)]
pub struct WdfMass {
    r_m: f64,
    state: f64,
}

impl WdfMass {
    /// Construct a passive mass/inductor companion model for `mass >= 0` at `sample_rate`.
    pub fn new(sample_rate: f64, mass: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let r_m = if mass.is_finite() {
            (2.0 * mass.max(0.0) * fs).max(0.0)
        } else {
            0.0
        };
        Self { r_m, state: 0.0 }
    }

    /// Companion port resistance `R_M = 2 * M * fs >= 0`.
    #[inline]
    pub fn resistance(&self) -> f64 {
        self.r_m
    }

    /// History state `s[n - 1]` such that `F[n] = R_M * v[n] - state()`.
    #[inline]
    pub fn history_state(&self) -> f64 {
        self.state
    }

    /// Evaluate force `F[n] = R_M * v[n] - s[n - 1]` and advance the WDF memory state.
    #[inline]
    pub fn update(&mut self, v: f64) -> f64 {
        if self.r_m <= 0.0 {
            self.state = 0.0;
            return 0.0;
        }
        let f = self.r_m * v - self.state;
        self.state = 2.0 * self.r_m * v - self.state;
        f
    }

    /// Exact discrete-time stored energy `s^2 / (4 * R_M) >= 0`.
    #[inline]
    pub fn stored_energy(&self) -> f64 {
        if self.r_m <= 0.0 {
            0.0
        } else {
            (self.state * self.state) / (4.0 * self.r_m)
        }
    }

    /// Reset memory state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.state = 0.0;
    }

    /// Flush subnormal memory state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.state = flush_denormal(self.state);
    }
}

/// Bilinear Wave Digital Filter (WDF) lossless compliance / spring companion 1-port
/// (`dF/dt = v / C`, or spring `F = K * integral(v dt)` with `K = 1 / C`).
///
/// Companion law:
/// - `R_C = 1 / (2 * C * fs) = K / (2 * fs) >= 0`
/// - `F[n] = R_C * v[n] + s[n - 1]`
/// - `s[n] = 2 * R_C * v[n] + s[n - 1]`
///
/// Exact discrete-time stored energy is `E[n] = s[n]^2 / (4 * R_C) >= 0`.
#[derive(Clone, Copy, Debug)]
pub struct WdfCompliance {
    r_c: f64,
    state: f64,
}

impl WdfCompliance {
    /// Construct from compliance `c > 0` (`R_C = 1 / (2 * c * fs)`). If `c <= 0` or infinite,
    /// creates an inert zero-impedance pass-through (`R_C = 0`).
    pub fn new(sample_rate: f64, compliance: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let r_c = if compliance.is_finite() && compliance > 0.0 {
            1.0 / (2.0 * compliance * fs)
        } else {
            0.0
        };
        Self { r_c, state: 0.0 }
    }

    /// Construct from mechanical stiffness `stiffness >= 0` (`R_C = stiffness / (2 * fs)`).
    pub fn from_stiffness(sample_rate: f64, stiffness: f64) -> Self {
        let fs = clamp_sample_rate(sample_rate);
        let r_c = if stiffness.is_finite() {
            stiffness.max(0.0) / (2.0 * fs)
        } else {
            0.0
        };
        Self { r_c, state: 0.0 }
    }

    /// Companion port resistance `R_C >= 0`.
    #[inline]
    pub fn resistance(&self) -> f64 {
        self.r_c
    }

    /// History state `s[n - 1]` such that `F[n] = R_C * v[n] + history_state()`.
    #[inline]
    pub fn history_state(&self) -> f64 {
        self.state
    }

    /// Evaluate force `F[n] = R_C * v[n] + s[n - 1]` and advance the WDF memory state.
    #[inline]
    pub fn update(&mut self, v: f64) -> f64 {
        if self.r_c <= 0.0 {
            self.state = 0.0;
            return 0.0;
        }
        let f = self.r_c * v + self.state;
        self.state = 2.0 * self.r_c * v + self.state;
        f
    }

    /// Exact discrete-time stored energy `s^2 / (4 * R_C) >= 0`.
    #[inline]
    pub fn stored_energy(&self) -> f64 {
        if self.r_c <= 0.0 {
            0.0
        } else {
            (self.state * self.state) / (4.0 * self.r_c)
        }
    }

    /// Reset memory state to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.state = 0.0;
    }

    /// Flush subnormal memory state to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.state = flush_denormal(self.state);
    }
}

/// Strictly passive bilinear WDF series RLC (damper + mass + compliance) 1-port companion model:
/// `Z_L(s) = R + s * M + 1 / (s * C)`.
#[derive(Clone, Copy, Debug)]
pub struct WdfSeriesRlc {
    r: f64,
    mass: WdfMass,
    comp: WdfCompliance,
}

impl WdfSeriesRlc {
    /// Construct from resistance `r >= 0`, mass `m >= 0`, and compliance `c` (`c <= 0` omits the
    /// spring term).
    pub fn new(sample_rate: f64, r: f64, mass: f64, compliance: f64) -> Self {
        Self {
            r: if r.is_finite() { r.max(0.0) } else { 0.0 },
            mass: WdfMass::new(sample_rate, mass),
            comp: WdfCompliance::new(sample_rate, compliance),
        }
    }

    /// Construct from resistance `r >= 0`, mass `m >= 0`, and mechanical stiffness `k >= 0`.
    pub fn from_rmk(sample_rate: f64, r: f64, mass: f64, stiffness: f64) -> Self {
        Self {
            r: if r.is_finite() { r.max(0.0) } else { 0.0 },
            mass: WdfMass::new(sample_rate, mass),
            comp: WdfCompliance::from_stiffness(sample_rate, stiffness),
        }
    }

    /// Thevenin equivalent companion `(R_eq, F_hist)` before solving the junction:
    /// `F_load[n] = R_eq * v[n] + F_hist`.
    #[inline]
    pub fn thevenin(&self) -> (f64, f64) {
        let r_eq = self.r + self.mass.resistance() + self.comp.resistance();
        let f_hist = self.comp.history_state() - self.mass.history_state();
        (r_eq, f_hist)
    }

    /// Advance reactive states for solved junction velocity `v` and return total port force `F[n]`.
    #[inline]
    pub fn update(&mut self, v: f64) -> f64 {
        self.r * v + self.mass.update(v) + self.comp.update(v)
    }

    /// Scatter a single waveguide port of impedance `z0 > 0` terminated by this series RLC load.
    ///
    /// Returns `(v_port, v_out, f_port)`. Strictly satisfies `E_out <= E_in` from rest!
    #[inline]
    pub fn scatter_1port(&mut self, z0: f64, v_in: f64) -> (f64, f64, f64) {
        let z0 = z0.max(1e-12);
        let (r_eq, f_hist) = self.thevenin();
        let v = (2.0 * z0 * v_in - f_hist) / (z0 + r_eq);
        let f = self.update(v);
        let v_out = v - v_in;
        (v, v_out, f)
    }

    /// Total reactive stored energy `E_M + E_C >= 0`.
    #[inline]
    pub fn stored_energy(&self) -> f64 {
        self.mass.stored_energy() + self.comp.stored_energy()
    }

    /// Reset reactive memory states.
    #[inline]
    pub fn clear(&mut self) {
        self.mass.clear();
        self.comp.clear();
    }

    /// Flush subnormal memory states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.mass.flush_denormals();
        self.comp.flush_denormals();
    }
}

/// Strictly passive bilinear WDF parallel GCL (conductance + acoustic compliance + inertance)
/// 1-port companion model in pressure/flow wave form: `Y_L(s) = G + s * C + 1 / (s * L)`.
#[derive(Clone, Copy, Debug)]
pub struct WdfParallelGcl {
    g: f64,
    cap: WdfMass,
    ind: WdfCompliance,
}

impl WdfParallelGcl {
    /// Construct from conductance `g >= 0`, capacitance/compliance `c >= 0`, and inertance `l`
    /// (`l <= 0` omits the inertance branch).
    pub fn new(sample_rate: f64, g: f64, c: f64, l: f64) -> Self {
        Self {
            g: if g.is_finite() { g.max(0.0) } else { 0.0 },
            // Exact dual: u_C = C * dp/dt matches F_M = M * dv/dt; du_L/dt = p / L matches dF_C/dt = v / C.
            cap: WdfMass::new(sample_rate, c),
            ind: WdfCompliance::new(sample_rate, l),
        }
    }

    /// Norton equivalent companion `(G_eq, u_hist)` before solving the junction:
    /// `u_load[n] = G_eq * p[n] + u_hist`.
    #[inline]
    pub fn norton(&self) -> (f64, f64) {
        let g_eq = self.g + self.cap.resistance() + self.ind.resistance();
        let u_hist = self.ind.history_state() - self.cap.history_state();
        (g_eq, u_hist)
    }

    /// Advance reactive states for solved junction pressure `p` and return total flow `u[n]`.
    #[inline]
    pub fn update(&mut self, p: f64) -> f64 {
        self.g * p + self.cap.update(p) + self.ind.update(p)
    }

    /// Scatter a single acoustic bore port of admittance `y0 > 0` terminated by this parallel GCL.
    ///
    /// Returns `(p_port, p_out, u_port)`. Strictly satisfies `E_out <= E_in` from rest!
    #[inline]
    pub fn scatter_1port(&mut self, y0: f64, p_in: f64) -> (f64, f64, f64) {
        let y0 = y0.max(1e-12);
        let (g_eq, u_hist) = self.norton();
        let p = (2.0 * y0 * p_in - u_hist) / (y0 + g_eq);
        let u = self.update(p);
        let p_out = p - p_in;
        (p, p_out, u)
    }

    /// Total reactive stored energy `>= 0`.
    #[inline]
    pub fn stored_energy(&self) -> f64 {
        self.cap.stored_energy() + self.ind.stored_energy()
    }

    /// Reset reactive states.
    #[inline]
    pub fn clear(&mut self) {
        self.cap.clear();
        self.ind.clear();
    }

    /// Flush subnormal states.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.cap.flush_denormals();
        self.ind.flush_denormals();
    }
}

/// Output of one sample step of `CoupledBridge2x2`.
#[derive(Clone, Copy, Debug, Default)]
pub struct BridgeOutput {
    /// Solved vertical bridge velocity `v_{b,v}`.
    pub v_v: f64,
    /// Solved horizontal bridge velocity `v_{b,h}`.
    pub v_h: f64,
    /// Vertical resistive soundboard excitation force `F_{board,v}`.
    pub f_board_v: f64,
    /// Horizontal resistive soundboard excitation force `F_{board,h}`.
    pub f_board_h: f64,
}

/// Strictly passive 2x2 symmetric positive-definite coupled bridge junction with optional WDF
/// bilinear bridge inertance (vertical and horizontal masses).
///
/// Enforces `R_v > 0`, `R_h > 0`, and `|R_vh| <= 0.99 * sqrt(R_v * R_h)` so the mechanical
/// resistance matrix is strictly positive-definite (`||S(e^{jw})||_2 < 1` at all frequencies).
#[derive(Clone, Copy, Debug)]
pub struct CoupledBridge2x2 {
    r_v: f64,
    r_h: f64,
    r_vh: f64,
    mass_v: WdfMass,
    mass_h: WdfMass,
    z_sum_v: f64,
    z_sum_h: f64,
    inv00: f64,
    inv01: f64,
    inv11: f64,
}

impl CoupledBridge2x2 {
    /// Construct a passive 2x2 coupled bridge for total attached string impedances
    /// `(z_sum_v, z_sum_h)` (e.g., `N * Z_0` per polarization), bridge resistance matrix
    /// `(r_v, r_h, r_vh)`, and vertical WDF bridge mass `mass_v >= 0`.
    pub fn new(
        sample_rate: f64,
        r_v: f64,
        r_h: f64,
        r_vh: f64,
        mass_v: f64,
        z_sum_v: f64,
        z_sum_h: f64,
    ) -> Self {
        Self::with_dual_mass(
            sample_rate,
            r_v,
            r_h,
            r_vh,
            mass_v,
            0.0,
            z_sum_v,
            z_sum_h,
        )
    }

    /// Construct with both vertical and horizontal WDF bridge masses.
    #[allow(clippy::too_many_arguments)]
    pub fn with_dual_mass(
        sample_rate: f64,
        r_v: f64,
        r_h: f64,
        r_vh: f64,
        mass_v: f64,
        mass_h: f64,
        z_sum_v: f64,
        z_sum_h: f64,
    ) -> Self {
        let r_v = if r_v.is_finite() { r_v.max(1e-9) } else { 100.0 };
        let r_h = if r_h.is_finite() { r_h.max(1e-9) } else { 1800.0 };
        let max_vh = 0.99 * (r_v * r_h).sqrt();
        let r_vh = if r_vh.is_finite() {
            r_vh.clamp(-max_vh, max_vh)
        } else {
            0.0
        };
        let z_sum_v = if z_sum_v.is_finite() {
            z_sum_v.max(0.0)
        } else {
            0.0
        };
        let z_sum_h = if z_sum_h.is_finite() {
            z_sum_h.max(0.0)
        } else {
            0.0
        };
        let mass_v_wdf = WdfMass::new(sample_rate, mass_v);
        let mass_h_wdf = WdfMass::new(sample_rate, mass_h);

        let a00 = r_v + mass_v_wdf.resistance() + z_sum_v;
        let a11 = r_h + mass_h_wdf.resistance() + z_sum_h;
        let a01 = r_vh;
        let det = (a00 * a11 - a01 * a01).max(1e-30);
        let inv_det = 1.0 / det;

        Self {
            r_v,
            r_h,
            r_vh,
            mass_v: mass_v_wdf,
            mass_h: mass_h_wdf,
            z_sum_v,
            z_sum_h,
            inv00: a11 * inv_det,
            inv01: -a01 * inv_det,
            inv11: a00 * inv_det,
        }
    }

    /// Solve one sample given pre-summed incoming wave forces
    /// `sum_zv_vin = sum_i(Z_i * v_{v,i}^{in})` and `sum_zh_vin = sum_i(Z_i * v_{h,i}^{in})`,
    /// plus optional external bridge forces `(f_ext_v, f_ext_h)`.
    ///
    /// Zero divisions on the hot path. Outgoing string waves are `v_{out,i} = v_b - v_{in,i}`.
    #[inline]
    pub fn step_summed(
        &mut self,
        sum_zv_vin: f64,
        sum_zh_vin: f64,
        f_ext_v: f64,
        f_ext_h: f64,
    ) -> BridgeOutput {
        let rhs_v = 2.0 * sum_zv_vin + self.mass_v.history_state() + f_ext_v;
        let rhs_h = 2.0 * sum_zh_vin + self.mass_h.history_state() + f_ext_h;
        let v_v = self.inv00 * rhs_v + self.inv01 * rhs_h;
        let v_h = self.inv01 * rhs_v + self.inv11 * rhs_h;

        self.mass_v.update(v_v);
        self.mass_h.update(v_h);

        let f_board_v = self.r_v * v_v + self.r_vh * v_h;
        let f_board_h = self.r_vh * v_v + self.r_h * v_h;
        BridgeOutput {
            v_v,
            v_h,
            f_board_v,
            f_board_h,
        }
    }

    /// Scatter slices of equal-impedance (`z0`) vertical and horizontal incoming string waves,
    /// writing outgoing waves into `v_v_out` and `v_h_out`.
    #[inline]
    pub fn scatter(
        &mut self,
        z0: f64,
        v_v_in: &[f64],
        v_h_in: &[f64],
        f_ext_v: f64,
        f_ext_h: f64,
        v_v_out: &mut [f64],
        v_h_out: &mut [f64],
    ) -> BridgeOutput {
        let nv = v_v_in.len().min(v_v_out.len());
        let nh = v_h_in.len().min(v_h_out.len());
        let mut sv = 0.0;
        for &v in &v_v_in[..nv] {
            sv += v;
        }
        let mut sh = 0.0;
        for &h in &v_h_in[..nh] {
            sh += h;
        }
        let out = self.step_summed(z0 * sv, z0 * sh, f_ext_v, f_ext_h);
        for i in 0..nv {
            v_v_out[i] = out.v_v - v_v_in[i];
        }
        for i in 0..nh {
            v_h_out[i] = out.v_h - v_h_in[i];
        }
        out
    }

    /// Stored reactive bridge mass energy `>= 0`.
    #[inline]
    pub fn stored_energy(&self) -> f64 {
        self.mass_v.stored_energy() + self.mass_h.stored_energy()
    }

    /// Total vertical string impedance configured at construction.
    #[inline]
    pub fn z_sum_v(&self) -> f64 {
        self.z_sum_v
    }

    /// Total horizontal string impedance configured at construction.
    #[inline]
    pub fn z_sum_h(&self) -> f64 {
        self.z_sum_h
    }

    /// Reset WDF mass states to zero.
    #[inline]
    pub fn clear(&mut self) {
        self.mass_v.clear();
        self.mass_h.clear();
    }

    /// Flush subnormal WDF mass states to zero.
    #[inline]
    pub fn flush_denormals(&mut self) {
        self.mass_v.flush_denormals();
        self.mass_h.flush_denormals();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoiseGen;

    #[test]
    fn n_port_star_and_wdf_rlc_and_bridge_conserve_energy() {
        let mut rng = NoiseGen::new(12345);
        let steps = 10_000;

        // 1. N-port resistive star junction: E_in - E_out == sum(R_L * v_J^2) >= 0
        let z = [1.2, 1.5, 2.1, 0.9];
        let r_load = 4.5;
        let star = ResistiveStar::new(z, r_load);
        let mut e_in = 0.0;
        let mut e_out = 0.0;
        let mut e_diss = 0.0;
        for _ in 0..steps {
            let vin = [
                rng.next_f64(),
                rng.next_f64(),
                rng.next_f64(),
                rng.next_f64(),
            ];
            let (vj, f_load, vout) = star.scatter(vin, 0.0);
            for i in 0..4 {
                e_in += z[i] * vin[i] * vin[i];
                e_out += z[i] * vout[i] * vout[i];
            }
            e_diss += f_load * vj;
        }
        assert!(e_out <= e_in + 1e-9);
        assert!(
            ((e_in - e_out) - e_diss).abs() < 1e-8,
            "star energy balance mismatch: in-out={}, diss={}",
            e_in - e_out,
            e_diss
        );

        // 2. WDF Series RLC 1-port: E_out + E_diss + E_stored == E_in (so E_out <= E_in)
        let fs = 48_000.0;
        let z0 = 2.0;
        let r_rlc = 1.8;
        let mut rlc = WdfSeriesRlc::from_rmk(fs, r_rlc, 0.002, 5000.0);
        let mut rlc_in = 0.0;
        let mut rlc_out = 0.0;
        let mut rlc_diss = 0.0;
        for _ in 0..steps {
            let vin = rng.next_f64();
            let (v, vout, _f) = rlc.scatter_1port(z0, vin);
            rlc_in += z0 * vin * vin;
            rlc_out += z0 * vout * vout;
            rlc_diss += r_rlc * v * v;
        }
        let rlc_stored = rlc.stored_energy();
        assert!(rlc_out <= rlc_in + 1e-9, "RLC exceeded passivity!");
        assert!(
            ((rlc_in - rlc_out) - (rlc_diss + rlc_stored)).abs() < 1e-7,
            "RLC exact energy identity mismatch: in-out={}, diss+stored={}",
            rlc_in - rlc_out,
            rlc_diss + rlc_stored
        );

        // 3. WDF Parallel GCL 1-port (acoustic dual): E_out <= E_in
        let y0 = 1.5;
        let g_gcl = 0.8;
        let mut gcl = WdfParallelGcl::new(fs, g_gcl, 1e-4, 5e-4);
        let mut gcl_in = 0.0;
        let mut gcl_out = 0.0;
        let mut gcl_diss = 0.0;
        for _ in 0..steps {
            let pin = rng.next_f64();
            let (p, pout, _u) = gcl.scatter_1port(y0, pin);
            gcl_in += y0 * pin * pin;
            gcl_out += y0 * pout * pout;
            gcl_diss += g_gcl * p * p;
        }
        let gcl_stored = gcl.stored_energy();
        assert!(gcl_out <= gcl_in + 1e-9);
        assert!(((gcl_in - gcl_out) - (gcl_diss + gcl_stored)).abs() < 1e-7);

        // 4. Coupled 2x2 SPD bridge with WDF vertical mass (trichord, 3 strings x 2 pol)
        let z_str = 1.4;
        let mut bridge = CoupledBridge2x2::new(
            fs,
            80.0,
            1440.0,
            0.15 * (80.0_f64 * 1440.0).sqrt(),
            0.008,
            3.0 * z_str,
            3.0 * z_str,
        );
        let mut b_in = 0.0;
        let mut b_out = 0.0;
        let mut b_diss = 0.0;
        let mut vv_out = [0.0; 3];
        let mut vh_out = [0.0; 3];
        for _ in 0..steps {
            let vv_in = [rng.next_f64(), rng.next_f64(), rng.next_f64()];
            let vh_in = [rng.next_f64(), rng.next_f64(), rng.next_f64()];
            let bo = bridge.scatter(z_str, &vv_in, &vh_in, 0.0, 0.0, &mut vv_out, &mut vh_out);
            for i in 0..3 {
                b_in += z_str * (vv_in[i] * vv_in[i] + vh_in[i] * vh_in[i]);
                b_out += z_str * (vv_out[i] * vv_out[i] + vh_out[i] * vh_out[i]);
            }
            b_diss += bo.f_board_v * bo.v_v + bo.f_board_h * bo.v_h;
        }
        let b_stored = bridge.stored_energy();
        assert!(b_out <= b_in + 1e-9, "CoupledBridge2x2 violated passivity!");
        assert!(
            ((b_in - b_out) - (b_diss + b_stored)).abs() < 1e-6,
            "Bridge exact energy identity mismatch: in-out={}, diss+stored={}",
            b_in - b_out,
            b_diss + b_stored
        );
    }
}
