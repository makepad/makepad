//! Slot table and step scheduling for multi-slot (continuous-batching) decode.
//!
//! One session holds one copy of the weights and `N` slots. Every decode step
//! batches **only the slots that are generating right now**, so idle slots cost
//! nothing and a single active client runs at single-client speed. That is the
//! whole point: a 4-slot box must not make a solo chat 45 % slower for nothing.
//!
//! This module is deliberately pure host bookkeeping — no graph, no device, no
//! session. It owns three things that decide how the batch behaves:
//!
//! * where a slot's rows live in the shared caches ([`Slot::kv_base`],
//!   [`Slot::state_base`]),
//! * which slots run in the next step and how wide that step is
//!   ([`SlotTable::plan_step`]),
//! * how much speculation the step can afford ([`draft_depth_for`]).

use std::collections::BTreeMap;

use crate::error::{LlamaError, Result};
use crate::runtime::{HybridDecodeBatchLayout, HybridDecodeRun};

/// Widths a decode step is allowed to take.
///
/// Padding the active count to a small set bounds the compiled-graph space: an
/// active set of 3 runs as 4 with one dead column, which costs one column of
/// decode and saves a whole graph family. `1` stays first and is exact, so a
/// solo client always gets the solo graph with zero overhead.
pub const BATCH_WIDTHS: [usize; 5] = [1, 2, 4, 8, 16];

/// Sections in an M-RoPE position vector: `[t][h][w][unused]`.
///
/// The pre-expanded layout the graph reads is section-major over the whole
/// batch — all tokens' `t`, then all tokens' `h`, and so on — not
/// token-major. Getting that transposed ropes every token at its neighbour's
/// offset, which reads as fluent text about the wrong part of the page.
pub(crate) const MROPE_COMPONENTS: usize = 4;

/// The most columns the cheap quantised mat-vec path serves in one pass for
/// dense models.
///
/// `MMVQ_MAX_BATCH_SIZE` in `mmvq.cuh`, mirrored by `MMV_MAX_COLUMNS` in the
/// CUDA executor. Past it the dispatcher falls into a dequantise-the-whole-
/// model hole that costs several times the weight bandwidth, so
/// `width * (draft + 1) <= COLUMN_BUDGET` is a wall, not a preference.
///
/// Sparse MoE models running grouped expert kernels use [`MOE_COLUMN_BUDGET`]
/// instead so continuous-batching decode widens up to 16 active slots without
/// clipping the solo speculation rung.
pub const COLUMN_BUDGET: usize = 8;

/// Column budget for sparse MoE models backed by grouped expert kernels.
///
/// With grouped MoE decode/verify, 16 active columns reuse hot experts across
/// slots rather than hitting the dense full-model dequant wall, letting the
/// draft-depth ladder degrade smoothly across widths 1..=16.
pub const MOE_COLUMN_BUDGET: usize = 16;

/// The **measured** single-stream speculation sweet spot, and therefore the
/// **minimum allocation ceiling** a batched session may be built with.
///
/// Measured on warm chat: n3 beats n5 both with the full draft head (106.3 vs
/// 101.3 tok/s) and with the restricted sidecar head (121.6 vs 119.8), so the
/// solo service runs depth 3 and the dynamic ladder degrades from there.
///
/// Two things at once, and they have to be the same number:
///
/// * it is what a solo client must get — the solo lane runs today's
///   single-stream fast path, not a batched-path compromise, so its draft depth
///   is the shipped `spec_draft_max`, not something reduced to suit many slots;
/// * because the ladder only ever *narrows* from the allocation, sizing the
///   allocation any lower would clip the solo rung and there would be no error
///   to notice.
///
/// With the pooled checkpoint bank ([`RecurrentCheckpointBank`]), recurrent
/// state allocation is `slots + CHECKPOINT_BANK_EXTRA_ROWS` (`N_slots + 4`,
/// e.g. 20 rows at 16 slots) instead of `slots * (SOLO_DRAFT_MAX + 2)` (80
/// rows at 16 slots): only slots actively running `draft_depth > 0` check out
/// rollback rows on demand.
pub const SOLO_DRAFT_MAX: usize = 3;

/// Extra recurrent-state rows pooled across all slots for speculative verify
/// rollback when speculation is enabled (`SOLO_DRAFT_MAX + 1 = 4`).
///
/// Guarantees a lone active slot always has non-destructive rollback rows even
/// when every other slot is parked, while keeping 16-slot recurrent VRAM at
/// `16 + 4 = 20` rows instead of `16 * 5 = 80` rows.
pub const CHECKPOINT_BANK_EXTRA_ROWS: usize = SOLO_DRAFT_MAX + 1;

/// Extra pooled checkpoint rows needed beyond `N_slots` live rows for a given
/// speculative allocation ceiling.
pub fn pooled_checkpoint_extra_rows(draft_max: usize) -> usize {
    if draft_max == 0 {
        0
    } else {
        (draft_max + 1).max(CHECKPOINT_BANK_EXTRA_ROWS)
    }
}

/// Total recurrent-state rows allocated for `slots` slots under the pooled
/// checkpoint bank: `slots` when speculation is off, `slots + max(draft_max + 1, 4)`
/// when speculation is on (`N_slots + 4` for `SOLO_DRAFT_MAX`).
pub fn pooled_state_arena_rows(slots: usize, draft_max: usize) -> usize {
    slots + pooled_checkpoint_extra_rows(draft_max)
}

/// Speculative draft depth a step of this width can afford.
///
/// This is the dynamic-degradation ladder, and it is why one active client
/// stays at today's speed instead of dropping to the unspeculated rate: the
/// column budget freed by idle slots is spent on draft depth.
///
/// `draft_max` is the session's **allocation** ceiling — how many draft tokens
/// its recurrent rows were sized for (`draft_max + 2` rows per slot). It is
/// deliberately NOT the depth that happens to be optimal when running solo.
///
/// That distinction is a trap worth naming, because it is invisible until the
/// column budget moves. Measurement says a raised cap's value is not more slots
/// but **more draft depth at 4 slots** — at a 16-column budget, 4 slots can
/// afford depth 3, and speculation is what carries 4 slots over the playability
/// floor. If this were configured to the solo optimum (2), that rung would be
/// silently capped at 2 and the whole point of raising the cap would be lost
/// with no error anywhere. Size the allocation for the deepest rung any width
/// may take, and let this function do the narrowing.
pub fn draft_depth_for(width: usize, draft_max: usize) -> usize {
    draft_depth_for_budget(width, draft_max, COLUMN_BUDGET)
}

/// [`draft_depth_for`] against an explicit column budget.
///
/// The budget is a parameter so the ladder can be evaluated — and tested — at a
/// raised cap before the cap itself moves. When the cap raise lands with both
/// its verdicts (faster AND numerically sound), [`COLUMN_BUDGET`] is the single
/// value that changes.
pub fn draft_depth_for_budget(width: usize, draft_max: usize, column_budget: usize) -> usize {
    if width == 0 || draft_max == 0 {
        return 0;
    }
    // width * (draft + 1) <= column_budget
    let affordable = column_budget / width;
    affordable.saturating_sub(1).min(draft_max)
}

/// Measured cost of one decode step, and of one batched draft forward.
///
/// The step cost is indexed by TOTAL columns: a speculative round with lanes at
/// depths `k_i` runs one verify batch of `sum(k_i + 1)` columns and the same
/// number of logit rows, which is exactly the shape the `n_outputs = B` sweep
/// measured.
#[derive(Clone, Debug)]
pub struct StepCostModel {
    /// Which box's measurements these are, for the worker's boot line. A cost
    /// model that cannot say where it came from cannot be checked against the
    /// card it is running on.
    calibration: &'static str,
    /// `step_ms[c]` is the cost of a `c`-column step. Index 0 is unused.
    step_ms: Vec<f32>,
    draft_base_ms: f32,
    draft_per_lane_ms: f32,
    /// A fused multi-lane VERIFY batch is not a plain step of the same width,
    /// and assuming it was is what made speculation look profitable when it
    /// is not. Measured separately; see [`Self::verify_ms`].
    verify_base_ms: f32,
    verify_per_column_ms: f32,
    /// Optional piecewise-interpolated verify cost table for models whose
    /// verify curve changes slope across kernel regimes (e.g. MoE switching
    /// from fused MMVQ at `<= 8` columns to grouped GEMM at `> 8` columns).
    verify_ms: Option<Vec<f32>>,
}

impl StepCostModel {
    /// The cost model for the card a session is running on, by device name.
    ///
    /// Keyed on the driver's device name rather than probed at start-up, and
    /// that is a choice worth defending. A probe would have to run verify
    /// batches at every width on a cold, un-captured graph set before the
    /// worker serves its first turn — seconds of GPU time on a box that is
    /// live for everyone else, measuring exactly the compile-and-capture churn
    /// the bench had to be taught to exclude. Two card classes have been
    /// measured on their own hardware (an RTX PRO workstation card and a
    /// 32 GB GeForce); the name picks the measurement, the boot line says
    /// which one was picked, and any other card falls to the **consumer**
    /// fit. That fallback is the safe direction on purpose: it is the most
    /// expensive verify curve measured, so an unknown card is under-speculated
    /// rather than over-speculated until someone runs
    /// `llama-batch-bench --verify-widths` on it.
    pub fn for_device(device_name: &str) -> Self {
        let name = device_name.to_ascii_lowercase();
        if name.contains("rtx pro") {
            Self::measured_workstation()
        } else {
            Self::measured_consumer()
        }
    }

    /// Cost model keyed on both device class and architecture family (dense vs
    /// sparse MoE). Dense sessions keep [`Self::for_device`] unchanged; MoE
    /// sessions select the calibrated Qwen4-35B-A3B curve so the scheduler
    /// widens cleanly across 1..=16 slots.
    pub fn for_device_and_model(device_name: &str, is_moe: bool) -> Self {
        if !is_moe {
            return Self::for_device(device_name);
        }
        let name = device_name.to_ascii_lowercase();
        if name.contains("rtx pro") {
            Self::measured_qwen4_moe()
        } else {
            Self::measured_qwen4_moe_consumer()
        }
    }

    /// Calibrated step-cost model for `Qwen4-35B-A3B` (3B active MoE, 30
    /// DeltaNet + 10 QSA layers, 2B MTP draft head) on a workstation-class GPU.
    ///
    /// Reflects grouped expert reuse across columns (sublinear plain decode
    /// through 16 columns) and the fused-MMVQ (`<= 8` cols) to grouped-GEMM
    /// (`> 8` cols) transition on verify batches. Under [`SchedulerConfig::for_moe`]
    /// and [`MEASURED_CHAT_ACCEPTANCE`], this selects `draft_depth = 3` at
    /// widths 1–2, `1` at widths 4–8, and `0` at width 16.
    pub fn measured_qwen4_moe() -> Self {
        const STEP_POINTS: &[(usize, f32)] = &[
            (1, 3.80),
            (2, 4.30),
            (4, 5.30),
            (8, 6.90),
            (16, 10.20),
        ];
        const VERIFY_POINTS: &[(usize, f32)] = &[
            (1, 4.10),
            (2, 4.65),
            (4, 5.55),
            (6, 6.45),
            (8, 7.05),
            (12, 9.75),
            (16, 10.75),
        ];
        let mut model = Self::from_points(STEP_POINTS, 0.16, 0.025)
            .with_verify_points(VERIFY_POINTS);
        model.calibration = "qwen4-moe-workstation";
        model
    }

    /// Conservative consumer-GPU calibration for `Qwen4-35B-A3B` (~1.6x lower
    /// memory bandwidth than workstation-class cards).
    pub fn measured_qwen4_moe_consumer() -> Self {
        const STEP_POINTS: &[(usize, f32)] = &[
            (1, 6.00),
            (2, 6.80),
            (4, 8.40),
            (8, 11.00),
            (16, 16.50),
        ];
        const VERIFY_POINTS: &[(usize, f32)] = &[
            (1, 6.50),
            (2, 7.35),
            (4, 8.80),
            (6, 10.20),
            (8, 11.20),
            (12, 15.60),
            (16, 17.40),
        ];
        let mut model = Self::from_points(STEP_POINTS, 0.28, 0.04)
            .with_verify_points(VERIFY_POINTS);
        model.calibration = "qwen4-moe-consumer";
        model
    }

    /// Where this model's numbers were measured: `"consumer"` or `"workstation"`.
    pub fn calibration(&self) -> &'static str {
        self.calibration
    }

    /// The measured curves on a 96 GB RTX PRO workstation card (Q4_K_M,
    /// fill-4096, `llama-batch-bench`, 2026-08-25).
    ///
    /// Plain `n_outputs = 1` steps: 1 → 14.24, 2 → 17.16, 4 → 20.65,
    /// 8 → 31.60 ms — a marginal column costs ~2.1–2.5 ms, against the consumer card's
    /// ~3.7. Verify batches, read off `SpeculativeStats::verify_nanos` at
    /// widths 2..8: 20.0, 21.2, 26.1, 26.6, 34.0, 38.7, 39.1 ms, which fit
    /// `13.7 + 3.17 * columns`. Per column the verify batch gets CHEAPER with
    /// width (10.0 ms at 2, 4.9 at 8), so 8 columns — the MMVQ cap — is the
    /// efficient point, and the consumer fit's `17.5 + 5.73 * B` over-charges this
    /// card by ~1.8x on the per-column term. That over-charge is not a
    /// rounding matter: it is the difference between an allocator that can
    /// take a deeper round when acceptance is there and one that never does.
    ///
    /// Same caveat as the consumer curve: the plain points are a lower bound on a
    /// real multi-slot step, and the verify fit is single-lane, so the
    /// [`SPECULATION_MARGIN`] stands.
    pub fn measured_workstation() -> Self {
        const MEASURED: &[(usize, f32)] = &[(1, 14.24), (2, 17.16), (4, 20.65), (8, 31.60)];
        let mut model = Self::from_points(MEASURED, 1.80, 0.30).with_verify_cost(13.7, 3.17);
        model.calibration = "workstation";
        model
    }

    /// The measured `n_outputs = B` curve on a 32 GB GeForce card (Q4_K_M, fill-4096,
    /// medians of 12 after 3 warm-ups).
    ///
    /// **Lower bound**: the verify-batch shape carries neither the per-slot
    /// recurrent state reads nor the unified-cache attention span, so a real
    /// multi-slot step costs at least this. Columns 1..8 are measured points;
    /// 9..16 come from the raised-cap sweep with the gaps linearly
    /// interpolated, and are only reachable if the cap raise is ever taken.
    pub fn measured_consumer() -> Self {
        const MEASURED: &[(usize, f32)] = &[
            (1, 14.113),
            (2, 17.889),
            (3, 21.770),
            (4, 24.286),
            (5, 26.891),
            (6, 31.991),
            (7, 37.730),
            (8, 39.986),
            // raised-cap sweep
            (10, 52.559),
            (12, 58.010),
            (16, 75.034),
        ];
        // Measured draft-forward cost per DRAFTED token with the full
        // 248,320-row draft head: 1.72-1.87 ms. Verify dominates a round; the
        // draft chain is comparatively cheap.
        let mut model = Self::from_points(MEASURED, 1.80, 0.30);
        model.calibration = "consumer";
        model
    }

    /// Cost of a fused multi-lane VERIFY batch of `columns` columns.
    ///
    /// **This is not [`step_ms`](Self::step_ms) and the difference is the
    /// whole story.** The `n_outputs = B` sweep that produced `step_ms`
    /// measured the plain decode graph at B columns. A verify batch runs a
    /// different graph — the one that checkpoints the recurrent state after
    /// every token so a rejected draft can be rolled back — and on the 32 GB card it
    /// costs **2.5x more per column**:
    ///
    /// | shape | measured | `step_ms` says |
    /// |---|---|---|
    /// | 4 columns, 2 lanes | 40.3 ms | 24.3 |
    /// | 6 columns, 2 lanes | 51.5 ms | 32.0 |
    /// | 8 columns, 2 lanes | 63.2 ms | 40.0 |
    /// | 6 columns, 3 lanes | 54.4 ms | 32.0 |
    /// | 8 columns, 4 lanes | 70.9 ms | 40.0 |
    ///
    /// Fitted: `17.5 + 5.73 * columns`, against the plain graph's
    /// `14.4 + 2.24 * columns` over the same runs. The lane count shows up
    /// only weakly (8 columns costs 63.2 at 2 lanes and 70.9 at 4), so it is
    /// not modelled — columns are what this is priced by.
    ///
    /// **Fitted at `n_seqs >= 2` and it does not describe `n_seqs == 1`.** A
    /// solo 4-column verify measures ~28 ms, not the 40.4 this returns: going
    /// from one sequence to two costs ~13 ms, going from two to four costs
    /// ~8. Applying it at width 1 is therefore pessimistic, which is the safe
    /// direction and affects only a lone lane that is not on slot 0 — the real
    /// solo path is session-native and never asks this.
    ///
    /// Assuming the plain curve here is what made a batched speculative round
    /// look like a 7-20 % win when the box says it is a 15-35 % loss at every
    /// width. Measured on `llama-lane-spec-probe --measure`, 160-step windows,
    /// acceptance ~0.8 on real prose; the same numbers came back within 3 % on
    /// a 64-step window, so graph-capture churn is not in them.
    pub fn verify_ms(&self, columns: usize) -> f32 {
        if let Some(table) = self.verify_ms.as_ref() {
            if let Some(&ms) = table.get(columns) {
                if ms > 0.0 {
                    return ms;
                }
            }
        }
        self.verify_base_ms + self.verify_per_column_ms * columns as f32
    }

    /// Override the verify curve with a linear fit, for a box that has
    /// measured its own.
    pub fn with_verify_cost(mut self, base_ms: f32, per_column_ms: f32) -> Self {
        self.verify_base_ms = base_ms;
        self.verify_per_column_ms = per_column_ms;
        self.verify_ms = None;
        self
    }

    /// Override the verify curve with sparse measured points (linearly
    /// interpolated across gaps, with tail-slope extrapolation past the table).
    pub fn with_verify_points(mut self, points: &[(usize, f32)]) -> Self {
        let table = interpolate_points(points);
        if points.len() >= 2 {
            let (c0, t0) = points[points.len() - 2];
            let (c1, t1) = points[points.len() - 1];
            let slope = (t1 - t0) / (c1.saturating_sub(c0).max(1)) as f32;
            self.verify_per_column_ms = slope;
            self.verify_base_ms = t1 - slope * c1 as f32;
        } else if let Some(&(c, t)) = points.first() {
            self.verify_base_ms = t;
            self.verify_per_column_ms = if c > 0 { t / c as f32 } else { 0.0 };
        }
        self.verify_ms = Some(table);
        self
    }

    /// Build from sparse measured points, linearly interpolating the gaps.
    pub fn from_points(points: &[(usize, f32)], draft_base_ms: f32, draft_per_lane_ms: f32) -> Self {
        let step_ms = interpolate_points(points);
        Self {
            calibration: "custom",
            step_ms,
            draft_base_ms,
            draft_per_lane_ms,
            // Measured on the 32 GB card; see `verify_ms`.
            verify_base_ms: 17.5,
            verify_per_column_ms: 5.73,
            verify_ms: None,
        }
    }

    /// Cost of a step of `columns` columns, or `None` past the measured range.
    pub fn step_ms(&self, columns: usize) -> Option<f32> {
        self.step_ms.get(columns).copied().filter(|ms| *ms > 0.0)
    }

    /// Cost of one draft forward shared by `lanes` lanes.
    pub fn draft_forward_ms(&self, lanes: usize) -> f32 {
        if lanes == 0 {
            return 0.0;
        }
        self.draft_base_ms + (lanes - 1) as f32 * self.draft_per_lane_ms
    }

    /// Scale the draft forward, e.g. once a restricted-vocab draft head makes it
    /// cheaper. The sidecar shrinks exactly this term, and it is the term that
    /// decides whether deeper drafts pay.
    pub fn with_draft_cost(mut self, base_ms: f32, per_lane_ms: f32) -> Self {
        self.draft_base_ms = base_ms;
        self.draft_per_lane_ms = per_lane_ms;
        self
    }

    /// The restricted-vocabulary (`.draftvocab`) draft head.
    ///
    /// Measured at ~0.52 ms per drafted token against 1.72-1.87 ms for the full
    /// head — 3.3x cheaper — and **acceptance is identical** (0.7647, same
    /// counts) because the restricted set covers 99.8 % of chat output tokens.
    /// So it models as a pure draft-cost reduction with no acceptance penalty,
    /// and nothing in the allocator's demand side changes.
    pub fn with_restricted_draft_head(self) -> Self {
        match self.calibration {
            "qwen4-moe-workstation" => self.with_draft_cost(0.08, 0.015),
            "qwen4-moe-consumer" => self.with_draft_cost(0.14, 0.02),
            _ => self.with_draft_cost(0.52, 0.10),
        }
    }
}

fn interpolate_points(points: &[(usize, f32)]) -> Vec<f32> {
    let max = points.iter().map(|(c, _)| *c).max().unwrap_or(1);
    let mut table = vec![0.0f32; max + 1];
    for window in points.windows(2) {
        let (c0, t0) = window[0];
        let (c1, t1) = window[1];
        for c in c0..=c1 {
            let t = (c - c0) as f32 / (c1 - c0).max(1) as f32;
            table[c] = t0 + (t1 - t0) * t;
        }
    }
    if let Some(&(c, t)) = points.first() {
        table[c] = t;
        for row in 1..c {
            table[row] = t;
        }
    }
    table
}

/// Measured per-draft-token acceptance on warm chat, full or restricted head
/// alike. The allocator's default assumption before a lane has an EMA of its
/// own.
pub const MEASURED_CHAT_ACCEPTANCE: f32 = 0.7647;

/// The acceptance the BATCHED round's uniform depth is chosen at.
///
/// Measured on the 32 GB card serving real chat turns through the lane worker:
/// 0.51-0.62 across turns, 2.5-2.9 tokens per round. The campaign's 0.7647 is a
/// warm-chat figure from a different prompt mix, and using it here would pick
/// depth 1 at width 4 — which on the measured cost curve is a **10 % aggregate
/// loss**. The pessimistic number is the safe one: over-estimating acceptance
/// buys columns that are then thrown away, and every thrown-away column is paid
/// for at the full step cost.
pub const BATCHED_CHAT_ACCEPTANCE: f32 = 0.58;

/// The ONE draft depth a fused multi-lane verify batch may run at.
///
/// **Uniform, because the batch shape says so.** `build_hybrid_decode_graph`
/// requires `n_tokens % n_seqs == 0` and the delta-net scan reshapes the batch
/// as `[w, n_tokens / n_seqs, n_seqs]`, so every lane in one verify batch
/// contributes the same token count. [`allocate_depths`]'s heterogeneous
/// allocation is not expressible in one batch: it would need padded columns,
/// and a padded column costs exactly the column it is trying to save. Running a
/// separate `n_seqs == 1` verify per lane instead is a measured regression
/// against not speculating at all (4 lanes x 2 columns = 71.6 ms for ~1.9
/// tokens each, against 24.3 ms for one 4-column step). So the step picks one
/// depth, and heterogeneous depth is a recorded non-goal.
///
/// **Chosen at a fixed acceptance, deliberately NOT at any lane's live EMA.**
/// Under uniformity a depth derived from lane 1's acceptance is a depth applied
/// to lane 0, which makes one conversation's output depend on another's — the
/// shared-state class this whole lane exists to prevent — and it destroys the
/// only correctness property the batched speculative path can be gated on.
/// B.14 of `feasibility.md` closed the cross-width form (spec-on/off
/// bit-identity is structurally absent on the Q8_1 route), which leaves
/// neighbour-invariance at a fixed width timeline as the gate; a
/// neighbour-dependent depth would fail it by construction rather than by bug.
///
/// With one acceptance and one depth every lane's modelled rate is the same, so
/// the aggregate and max-min objectives agree and the floor cannot pick between
/// candidates. That is why this scans a single scalar instead of running the
/// allocator's greedy pass.
pub fn uniform_allocation(
    width: usize,
    draft_max: usize,
    acceptance: f32,
    config: &SchedulerConfig,
    costs: &StepCostModel,
) -> Option<Allocation> {
    if width == 0 {
        return None;
    }
    let ceiling = draft_depth_for_budget(width, draft_max, config.column_budget);
    let demand = LaneDemand {
        slot: 0,
        acceptance,
    };
    let mut best: Option<Allocation> = None;
    for depth in 0..=ceiling {
        let columns = width * (depth + 1);
        // Depth 0 is the PLAIN step — one token per lane through the ordinary
        // decode graph, which is what the executor actually runs there. Any
        // depth above it is a fused verify batch, and that is a different
        // graph with a different price. Scoring both against one curve is the
        // mistake that made speculation look profitable here.
        let batch_ms = if depth == 0 {
            match costs.step_ms(columns) {
                Some(ms) => ms,
                None => continue,
            }
        } else {
            costs.verify_ms(columns)
        };
        // Every drafting lane rides the SAME draft forward — that is the whole
        // reason a batched round is cheaper than N solo ones — so a round pays
        // `depth` forwards of `width` lanes, not `width * depth` forwards.
        let round_ms = batch_ms + depth as f32 * costs.draft_forward_ms(width);
        if round_ms <= 0.0 {
            continue;
        }
        let per_lane = demand.expected_tokens(depth) / (round_ms / 1000.0);
        let candidate = Allocation {
            depths: vec![depth; width],
            columns,
            round_ms,
            aggregate_tok_s: per_lane * width as f32,
            per_client_tok_s: vec![per_lane; width],
            meets_floor: per_lane >= config.floor_tok_s,
        };
        // Better by a MARGIN, so a tie — or a hair's win the cost model cannot
        // actually resolve — keeps the shallower depth. See
        // [`SPECULATION_MARGIN`]: the curve is a lower bound and depth is what
        // it under-charges for.
        let better = match &best {
            None => true,
            Some(current) => {
                candidate.aggregate_tok_s > current.aggregate_tok_s * SPECULATION_MARGIN
            }
        };
        if better {
            best = Some(candidate);
        }
    }
    best
}

/// How much a deeper uniform round must beat a shallower one by before it is
/// taken.
///
/// Not a fudge factor — a correction for a bias whose SIGN is known.
/// [`StepCostModel::measured_consumer`] is explicitly a **lower bound** on a real
/// multi-slot step: the `n_outputs = B` sweep it came from carries neither the
/// per-slot recurrent state reads nor the unified-cache attention span, and
/// both of those grow with the column count. Depth buys tokens by adding
/// columns, so the model is optimistic about exactly the thing depth costs.
///
/// The case that forces the issue is real: at width 3 on the measured curve,
/// depth 1 beats depth 0 by **0.02 %** — three draft-head reads, a catch-up and
/// a doubled column count, for two hundredths of a token per second. A model
/// that is a lower bound cannot resolve a margin that thin, and the shallow
/// side is the one that cannot be wrong.
const SPECULATION_MARGIN: f32 = 1.05;

/// The uniform depth [`uniform_allocation`] picks, or 0 when nothing pays.
pub fn batched_draft_depth(
    width: usize,
    draft_max: usize,
    acceptance: f32,
    config: &SchedulerConfig,
    costs: &StepCostModel,
) -> usize {
    uniform_allocation(width, draft_max, acceptance, config, costs)
        .and_then(|allocation| allocation.depths.first().copied())
        .unwrap_or(0)
}

/// Measured acceptance on expander-prose prompts, where speculation LOSES
/// outright (0.66x greedy at depth 5). Kept as a named constant because it is
/// the case the allocator has to get right: a lane like this must fall to depth
/// 0 on its own and hand its columns to lanes that will spend them.
pub const MEASURED_EXPANDER_ACCEPTANCE: f32 = 0.219;

/// One active lane's live demand, as the allocator sees it.
#[derive(Clone, Copy, Debug)]
pub struct LaneDemand {
    pub slot: usize,
    /// EMA of per-draft-token acceptance, in `[0, 1]`. A lane on a long
    /// accepted run earns depth; a lane that keeps rejecting drops to depth 0
    /// and hands its columns to lanes that will use them.
    pub acceptance: f32,
}

impl LaneDemand {
    /// Expected tokens a round yields at draft depth `k`: `1 + a + ... + a^k`.
    ///
    /// Concave in `k` — the marginal value of one more draft column is
    /// `a^(k+1)`, which strictly decreases. That concavity is what makes the
    /// greedy allocation in [`allocate_depths`] optimal rather than a heuristic.
    fn expected_tokens(&self, k: usize) -> f32 {
        let a = self.acceptance.clamp(0.0, 1.0);
        (0..=k).map(|j| a.powi(j as i32)).sum()
    }

    fn marginal(&self, k: usize) -> f32 {
        self.acceptance.clamp(0.0, 1.0).powi(k as i32 + 1)
    }
}

/// What the allocator is optimising for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerObjective {
    /// Maximise aggregate accepted tokens/second, subject to the per-client
    /// floor. This is the shipped objective.
    MaxAggregate,
    /// Maximise the slowest lane's rate. Reserved for a future latency mode;
    /// also the fallback when no allocation can satisfy the floor.
    MaxMinLatency,
}

/// Scheduler policy. The objective and the floor are config, not constants,
/// because they are a product decision rather than a hardware fact.
#[derive(Clone, Copy, Debug)]
pub struct SchedulerConfig {
    pub column_budget: usize,
    pub draft_max: usize,
    /// Per-client tokens/second below which an allocation is considered to have
    /// broken the promise. 0 disables the constraint.
    pub floor_tok_s: f32,
    pub objective: SchedulerObjective,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            column_budget: COLUMN_BUDGET,
            draft_max: SOLO_DRAFT_MAX,
            floor_tok_s: 50.0,
            objective: SchedulerObjective::MaxAggregate,
        }
    }
}

impl SchedulerConfig {
    /// Policy preset for sparse MoE models (`column_budget = MOE_COLUMN_BUDGET`),
    /// widening continuous batching across 1..=16 active slots without clipping
    /// solo speculation depth.
    pub fn for_moe() -> Self {
        Self {
            column_budget: MOE_COLUMN_BUDGET,
            ..Self::default()
        }
    }

    /// Override the active column budget (e.g. `8` for dense, `16` for MoE).
    pub fn with_column_budget(mut self, column_budget: usize) -> Self {
        self.column_budget = column_budget;
        self
    }
}

/// A chosen split of the column budget across lanes.
#[derive(Clone, Debug, PartialEq)]
pub struct Allocation {
    /// Draft depth per lane, parallel to the input slice. Need NOT be uniform.
    pub depths: Vec<usize>,
    pub columns: usize,
    pub round_ms: f32,
    pub aggregate_tok_s: f32,
    pub per_client_tok_s: Vec<f32>,
    /// Whether every lane cleared the configured floor.
    pub meets_floor: bool,
}

impl Allocation {
    fn min_per_client(&self) -> f32 {
        self.per_client_tok_s
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min)
    }
}

/// Allocate the column budget across active lanes to maximise the objective.
///
/// **Not the shipped decision, and its cost basis is optimistic.** Per-lane
/// depths cannot be expressed in one fused verify batch (see
/// [`uniform_allocation`]), so nothing runs this; it is the design's
/// heterogeneous allocator, kept because it is what the ladder would become if
/// a ragged batch ever became expressible. It prices every candidate with
/// [`StepCostModel::step_ms`], the PLAIN decode curve, which on the 32 GB card
/// under-states a real verify batch by 55-75 %. Anything that starts using
/// this for a speculative allocation has to price the `k > 0` candidates with
/// [`StepCostModel::verify_ms`] first, or it will reach the same wrong answer
/// the uniform version did before the box corrected it.
///
/// Each lane always holds one column (its own next token); the surplus is
/// distributed as draft depth. For every affordable total column count we take
/// the greedy allocation — repeatedly hand the next column to the lane with the
/// highest marginal `a^(k+1)` — which is exactly optimal for a separable
/// concave objective under a cardinality constraint, then score the resulting
/// round and keep the best.
///
/// That makes this a scan over at most `column_budget` candidates, each a
/// greedy pass, so it is a table-lookup-scale computation per step and not a
/// solver in the hot path.
///
/// Degenerate cases fall out rather than being special-cased: one lane takes
/// the whole budget as depth (the solo fast path), and equal acceptances
/// reproduce the uniform ladder.
pub fn allocate_depths(
    lanes: &[LaneDemand],
    config: &SchedulerConfig,
    costs: &StepCostModel,
) -> Option<Allocation> {
    let width = lanes.len();
    if width == 0 {
        return None;
    }
    let mut best: Option<Allocation> = None;
    for columns in width..=config.column_budget {
        let Some(step_ms) = costs.step_ms(columns) else {
            continue;
        };
        let mut depths = vec![0usize; width];
        for _ in 0..(columns - width) {
            let pick = (0..width)
                .filter(|&i| depths[i] < config.draft_max)
                .max_by(|&a, &b| {
                    lanes[a]
                        .marginal(depths[a])
                        .partial_cmp(&lanes[b].marginal(depths[b]))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            match pick {
                // A positive marginal is always worth taking for the numerator;
                // whether the extra column pays for itself is decided by the
                // ratio, which is why every column count is scored.
                Some(index) if lanes[index].marginal(depths[index]) > 0.0 => depths[index] += 1,
                _ => break,
            }
        }
        let used: usize = depths.iter().map(|k| k + 1).sum();
        if used != columns {
            // Could not spend the budget (every lane at draft_max, or zero
            // acceptance everywhere); a narrower candidate already covered it.
            continue;
        }
        let rounds = depths.iter().copied().max().unwrap_or(0);
        let draft_ms: f32 = (0..rounds)
            .map(|round| {
                let drafting = depths.iter().filter(|&&k| k > round).count();
                costs.draft_forward_ms(drafting)
            })
            .sum();
        let round_ms = step_ms + draft_ms;
        if round_ms <= 0.0 {
            continue;
        }
        let per_client: Vec<f32> = lanes
            .iter()
            .zip(&depths)
            .map(|(lane, &k)| lane.expected_tokens(k) / (round_ms / 1000.0))
            .collect();
        let aggregate: f32 = per_client.iter().sum();
        let candidate = Allocation {
            meets_floor: per_client.iter().all(|rate| *rate >= config.floor_tok_s),
            depths,
            columns,
            round_ms,
            aggregate_tok_s: aggregate,
            per_client_tok_s: per_client,
        };
        best = Some(match best {
            None => candidate,
            Some(current) => pick_better(current, candidate, config.objective),
        });
    }
    best
}

/// Floor first, then the objective. An allocation that keeps every client above
/// the promised rate always beats one that does not, however much aggregate the
/// latter wins — that is what makes the floor a constraint rather than a wish.
///
/// **When NO allocation can meet the floor, the objective switches to
/// max-min.** Chasing aggregate through an unmeetable floor picks winners among
/// identical clients: at 4 lanes on measured costs, max-aggregate prefers
/// `[0,0,0,1]` over `[1,1,1,1]` for **0.4 % more aggregate and a 1.76x spread
/// between clients doing the same thing**. Once the promise is already broken,
/// breaking it evenly is the only defensible degradation.
fn pick_better(
    current: Allocation,
    candidate: Allocation,
    objective: SchedulerObjective,
) -> Allocation {
    match (current.meets_floor, candidate.meets_floor) {
        (true, false) => return current,
        (false, true) => return candidate,
        (false, false) => {
            return if candidate.min_per_client() > current.min_per_client() {
                candidate
            } else {
                current
            }
        }
        (true, true) => {}
    }
    let better = match objective {
        SchedulerObjective::MaxAggregate => candidate.aggregate_tok_s > current.aggregate_tok_s,
        SchedulerObjective::MaxMinLatency => candidate.min_per_client() > current.min_per_client(),
    };
    if better {
        candidate
    } else {
        current
    }
}

/// Whether admitting one more lane improves things.
///
/// Admission is part of the same optimisation, not a separate capacity check:
/// a lane is admitted only if the post-admission allocation still clears the
/// floor for everyone AND raises expected aggregate. So a box at its speed
/// limit stops admitting before it starts degrading the clients it already has.
pub fn should_admit(
    active: &[LaneDemand],
    candidate: LaneDemand,
    config: &SchedulerConfig,
    costs: &StepCostModel,
) -> bool {
    let mut widened = active.to_vec();
    widened.push(candidate);
    let Some(after) = allocate_depths(&widened, config, costs) else {
        return false;
    };
    if !after.meets_floor && config.floor_tok_s > 0.0 {
        return false;
    }
    match allocate_depths(active, config, costs) {
        None => true,
        Some(before) => after.aggregate_tok_s > before.aggregate_tok_s,
    }
}

/// What a slot is doing between steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotPhase {
    /// No job attached. Contributes nothing to a step and costs nothing.
    Idle,
    /// Ingesting a prompt. Contributes a chunk, not a single token.
    Prefilling { cursor: usize },
    /// Generating. Contributes exactly one token per step.
    Decoding,
}

/// Slot-local attention KV slice for a single-slot prefill or draft catch-up chunk.
///
/// Guarantees a prefill on slot `k` slices ONLY `[kv_offset .. kv_offset + bucketed_key_count)`
/// bounded by `per_slot_context`, never `0 .. (kv_offset + fill)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrefillKvWindow {
    /// First absolute attention-KV row of this slot's region (`slot.kv_base`).
    pub kv_offset: usize,
    /// Exact slot-local KV length after this chunk (`start + chunk_len`).
    pub kv_len: usize,
    /// Bucketed graph key width, strictly `<= per_slot_context`.
    pub bucketed_key_count: usize,
}

/// Compute and validate a slot-local `(kv_offset, kv_len)` prefill window.
///
/// Rejects chunks that would overflow the slot's own `per_slot_context` into
/// a neighbour's KV region or exceed the attention arena.
pub fn prefill_kv_window(
    kv_base: usize,
    start: usize,
    chunk_len: usize,
    per_slot_context: usize,
    arena_rows: usize,
    bucket: usize,
) -> Result<PrefillKvWindow> {
    if chunk_len == 0 {
        return Err(LlamaError::format(
            "a prefill chunk needs at least one token",
        ));
    }
    if per_slot_context == 0 {
        return Err(LlamaError::format(
            "prefill window requires a non-zero per-slot context",
        ));
    }
    let kv_len = start.checked_add(chunk_len).ok_or_else(|| {
        LlamaError::format("prefill KV window length overflows")
    })?;
    if kv_len > per_slot_context {
        return Err(LlamaError::format(format!(
            "prefill chunk [{start}..{kv_len}) exceeds slot capacity {per_slot_context}"
        )));
    }
    let slot_end = kv_base.checked_add(per_slot_context).ok_or_else(|| {
        LlamaError::format("slot attention KV range overflows")
    })?;
    if slot_end > arena_rows {
        return Err(LlamaError::format(format!(
            "slot KV range [{kv_base}..{slot_end}) exceeds {arena_rows}-row attention arena"
        )));
    }
    let bucket = bucket.max(1);
    let bucketed_key_count = kv_len
        .next_multiple_of(bucket)
        .min(per_slot_context)
        .max(1);
    Ok(PrefillKvWindow {
        kv_offset: kv_base,
        kv_len,
        bucketed_key_count,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecurrentRowOwner {
    Free,
    /// Pinned as a slot's live (active or parked) recurrent state.
    SlotLive(usize),
    /// Temporarily checked out as a speculative verify rollback row.
    Checkpoint { slot: usize },
}

/// Active checkout of verify checkpoint rows from a [`RecurrentCheckpointBank`].
///
/// Must be resolved via [`RecurrentCheckpointBank::commit`] or
/// [`RecurrentCheckpointBank::rollback`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckpointLease {
    /// Participating slots in batch order.
    pub slots: Vec<usize>,
    /// Each slot's committed recurrent row before the verify batch.
    pub resume_rows: Vec<usize>,
    /// Per-slot verify checkpoint write rows `[w_0, ..., w_depth]`, length `depth + 1`.
    pub write_rows: Vec<Vec<usize>>,
    /// True when checkpoint 0 reuses `resume_rows[i]` in place (only used when
    /// free rows are between `width * depth` and `width * (depth + 1)`).
    pub reuses_resume_row: bool,
}

/// Pack per-lane resume rows and arbitrary per-lane checkpoint write rows into
/// the delta-net verify kernel's checkpoint-plane order:
/// `[resume_0..resume_{w-1}] ++ [write_rows[s][t] for t in 0..per_lane for s in 0..w]`.
pub fn pooled_checkpointed_state_rows(
    resume_rows: &[usize],
    write_rows: &[Vec<usize>],
    per_lane: usize,
) -> Result<Vec<i32>> {
    if resume_rows.is_empty() {
        return Err(LlamaError::format(
            "a checkpointed batch needs at least one sequence",
        ));
    }
    if resume_rows.len() != write_rows.len() {
        return Err(LlamaError::format(format!(
            "checkpointed batch has {} resume rows but {} write-row tables",
            resume_rows.len(),
            write_rows.len()
        )));
    }
    if per_lane == 0 {
        return Err(LlamaError::format(
            "a checkpointed batch needs at least one token per sequence",
        ));
    }
    for (lane_idx, rows) in write_rows.iter().enumerate() {
        if rows.len() != per_lane {
            return Err(LlamaError::format(format!(
                "lane {lane_idx} has {} checkpoint write rows, expected {per_lane}",
                rows.len()
            )));
        }
    }
    let width = resume_rows.len();
    let mut out = Vec::with_capacity(width + width * per_lane);
    for &row in resume_rows {
        out.push(
            i32::try_from(row)
                .map_err(|_| LlamaError::format("resume state row does not fit in i32"))?,
        );
    }
    for step in 0..per_lane {
        for rows in write_rows {
            out.push(
                i32::try_from(rows[step])
                    .map_err(|_| LlamaError::format("checkpoint write row does not fit in i32"))?,
            );
        }
    }
    Ok(out)
}

/// Pooled recurrent-state checkpoint bank (`N_slots + extra` rows).
///
/// Replaces static per-slot `slots * (SOLO_DRAFT_MAX + 2)` allocation with a
/// shared pool where each active or parked slot pins 1 live row, idle unparked
/// slots pin 0 rows, and slots running `draft_depth > 0` check out rollback
/// rows on demand.
#[derive(Clone, Debug)]
pub struct RecurrentCheckpointBank {
    owners: Vec<RecurrentRowOwner>,
    slots: usize,
}

impl RecurrentCheckpointBank {
    pub fn new(slots: usize, extra_rows: usize) -> Result<Self> {
        if slots == 0 {
            return Err(LlamaError::format(
                "checkpoint bank needs at least one slot",
            ));
        }
        let total = slots.checked_add(extra_rows).ok_or_else(|| {
            LlamaError::format("checkpoint bank row count overflows")
        })?;
        Ok(Self {
            owners: vec![RecurrentRowOwner::Free; total],
            slots,
        })
    }

    pub fn total_rows(&self) -> usize {
        self.owners.len()
    }

    pub fn free_rows(&self) -> usize {
        self.owners
            .iter()
            .filter(|owner| matches!(owner, RecurrentRowOwner::Free))
            .count()
    }

    pub fn pinned_rows(&self) -> usize {
        self.owners
            .iter()
            .filter(|owner| matches!(owner, RecurrentRowOwner::SlotLive(_)))
            .count()
    }

    pub fn checked_out_rows(&self) -> usize {
        self.owners
            .iter()
            .filter(|owner| matches!(owner, RecurrentRowOwner::Checkpoint { .. }))
            .count()
    }

    pub fn slot_row(&self, slot: usize) -> Option<usize> {
        self.owners
            .iter()
            .position(|owner| *owner == RecurrentRowOwner::SlotLive(slot))
    }

    /// Pin one live recurrent row for `slot`, preferring its home row `slot`
    /// when free so a solo session on slot 0 stays anchored at row 0.
    pub fn acquire_slot_row(&mut self, slot: usize) -> Result<usize> {
        if slot >= self.slots {
            return Err(LlamaError::format(format!(
                "slot {slot} is outside checkpoint bank capacity 0..{}",
                self.slots
            )));
        }
        if let Some(existing) = self.slot_row(slot) {
            return Ok(existing);
        }
        let chosen = if self.owners.get(slot) == Some(&RecurrentRowOwner::Free) {
            Some(slot)
        } else {
            self.owners
                .iter()
                .position(|owner| *owner == RecurrentRowOwner::Free)
        };
        let row = chosen.ok_or_else(|| {
            LlamaError::format(format!(
                "checkpoint bank exhausted acquiring live row for slot {slot}"
            ))
        })?;
        self.owners[row] = RecurrentRowOwner::SlotLive(slot);
        Ok(row)
    }

    /// Release `slot`'s live row back to the free pool (on retirement).
    pub fn release_slot_row(&mut self, slot: usize) {
        for owner in &mut self.owners {
            if *owner == RecurrentRowOwner::SlotLive(slot) {
                *owner = RecurrentRowOwner::Free;
            }
        }
    }

    /// Move `slot`'s live ownership onto `new_row`, refusing any row owned by
    /// another slot.
    pub fn adopt_row(&mut self, slot: usize, new_row: usize) -> Result<()> {
        if slot >= self.slots {
            return Err(LlamaError::format(format!(
                "slot {slot} is outside checkpoint bank capacity 0..{}",
                self.slots
            )));
        }
        let Some(&owner) = self.owners.get(new_row) else {
            return Err(LlamaError::format(format!(
                "slot {slot} would resume from row {new_row} outside the {}-row checkpoint bank, \
                 which is another slot's state",
                self.owners.len()
            )));
        };
        match owner {
            RecurrentRowOwner::Free => {}
            RecurrentRowOwner::SlotLive(other) if other == slot => return Ok(()),
            RecurrentRowOwner::Checkpoint { slot: other } if other == slot => {}
            RecurrentRowOwner::SlotLive(other) | RecurrentRowOwner::Checkpoint { slot: other } => {
                return Err(LlamaError::format(format!(
                    "slot {slot} would resume from row {new_row} owned by slot {other}, \
                     which is another slot's state"
                )));
            }
        }
        self.release_slot_row(slot);
        self.owners[new_row] = RecurrentRowOwner::SlotLive(slot);
        Ok(())
    }

    /// Maximum uniform speculative draft depth `width` active lanes can check
    /// out simultaneously given current free rows.
    pub fn max_draft_depth(&self, width: usize, draft_max: usize) -> usize {
        if width == 0 || draft_max == 0 {
            return 0;
        }
        (self.free_rows() / width).min(draft_max)
    }

    /// Check out rollback checkpoint rows for a speculative verify batch of
    /// `slots.len()` lanes at uniform `depth` (`per_lane = depth + 1`).
    ///
    /// When `free_rows >= width * (depth + 1)` (always true for solo decode
    /// even when every other slot is parked), every write row is freshly checked
    /// out so `resume_rows` stay completely untouched until commit. When free
    /// rows are tighter (`width * depth <= free_rows < width * (depth + 1)`),
    /// checkpoint 0 reuses each lane's own `resume_row` in place.
    pub fn checkout(&mut self, slots: &[usize], depth: usize) -> Result<CheckpointLease> {
        if slots.is_empty() {
            return Err(LlamaError::format(
                "checkpoint checkout needs at least one slot",
            ));
        }
        if self.checked_out_rows() > 0 {
            return Err(LlamaError::format(
                "checkpoint bank already has an active verify lease",
            ));
        }
        let mut resume_rows = Vec::with_capacity(slots.len());
        for (i, &slot) in slots.iter().enumerate() {
            if slots[..i].contains(&slot) {
                return Err(LlamaError::format(format!(
                    "duplicate slot {slot} in checkpoint checkout"
                )));
            }
            let row = self.slot_row(slot).ok_or_else(|| {
                LlamaError::format(format!(
                    "slot {slot} has no pinned live recurrent row to verify from"
                ))
            })?;
            resume_rows.push(row);
        }
        let per_lane = depth + 1;
        let width = slots.len();
        let free: Vec<usize> = self
            .owners
            .iter()
            .enumerate()
            .filter_map(|(idx, owner)| (*owner == RecurrentRowOwner::Free).then_some(idx))
            .collect();
        let (reuses_resume_row, write_rows) = if free.len() >= width * per_lane {
            let mut cursor = 0usize;
            let mut tables = Vec::with_capacity(width);
            for &slot in slots {
                let mut lane_rows = Vec::with_capacity(per_lane);
                for _ in 0..per_lane {
                    let row = free[cursor];
                    cursor += 1;
                    self.owners[row] = RecurrentRowOwner::Checkpoint { slot };
                    lane_rows.push(row);
                }
                tables.push(lane_rows);
            }
            (false, tables)
        } else if depth == 0 {
            let tables = resume_rows.iter().map(|&r| vec![r]).collect();
            (true, tables)
        } else if free.len() >= width * depth {
            let mut cursor = 0usize;
            let mut tables = Vec::with_capacity(width);
            for (lane_idx, &slot) in slots.iter().enumerate() {
                let mut lane_rows = Vec::with_capacity(per_lane);
                lane_rows.push(resume_rows[lane_idx]);
                for _ in 0..depth {
                    let row = free[cursor];
                    cursor += 1;
                    self.owners[row] = RecurrentRowOwner::Checkpoint { slot };
                    lane_rows.push(row);
                }
                tables.push(lane_rows);
            }
            (true, tables)
        } else {
            return Err(LlamaError::format(format!(
                "checkpoint bank has {} free rows, need at least {} for {width} lanes at depth {depth}",
                free.len(),
                width * depth
            )));
        };
        Ok(CheckpointLease {
            slots: slots.to_vec(),
            resume_rows,
            write_rows,
            reuses_resume_row,
        })
    }

    /// Commit a verify lease: each lane adopts `write_rows[i][commit_indices[i]]`
    /// as its new live row, and all rejected/superseded rows return to `Free`.
    pub fn commit(
        &mut self,
        lease: CheckpointLease,
        commit_indices: &[usize],
    ) -> Result<Vec<usize>> {
        if commit_indices.len() != lease.slots.len() {
            return Err(LlamaError::format(format!(
                "checkpoint commit expected {} indices, got {}",
                lease.slots.len(),
                commit_indices.len()
            )));
        }
        let mut winners = Vec::with_capacity(lease.slots.len());
        for (i, &commit) in commit_indices.iter().enumerate() {
            let &winner = lease.write_rows[i].get(commit).ok_or_else(|| {
                LlamaError::format(format!(
                    "slot {} commit index {commit} out of range 0..{}",
                    lease.slots[i],
                    lease.write_rows[i].len()
                ))
            })?;
            winners.push(winner);
        }
        for (i, &slot) in lease.slots.iter().enumerate() {
            let winner = winners[i];
            let old = lease.resume_rows[i];
            if old != winner {
                self.owners[old] = RecurrentRowOwner::Free;
            }
            for &row in &lease.write_rows[i] {
                if row != winner {
                    self.owners[row] = RecurrentRowOwner::Free;
                }
            }
            self.owners[winner] = RecurrentRowOwner::SlotLive(slot);
        }
        Ok(winners)
    }

    /// Abort a verify lease: release all checked-out rollback rows while
    /// keeping every lane's pre-verify `resume_row` pinned.
    pub fn rollback(&mut self, lease: CheckpointLease) {
        for (i, &slot) in lease.slots.iter().enumerate() {
            let resume = lease.resume_rows[i];
            for &row in &lease.write_rows[i] {
                if row != resume && self.owners[row] == (RecurrentRowOwner::Checkpoint { slot }) {
                    self.owners[row] = RecurrentRowOwner::Free;
                }
            }
            self.owners[resume] = RecurrentRowOwner::SlotLive(slot);
        }
    }

    /// Check out `extra_needed` exclusive rollback rows for a session-native
    /// solo speculative chunk on `slot`. Returns `(live_row, extra_rows)`.
    pub fn checkout_solo(&mut self, slot: usize, extra_needed: usize) -> Result<(usize, Vec<usize>)> {
        if self.checked_out_rows() > 0 {
            return Err(LlamaError::format(
                "checkpoint bank already has checked-out rows",
            ));
        }
        let live_row = self.slot_row(slot).ok_or_else(|| {
            LlamaError::format(format!("solo slot {slot} has no pinned live recurrent row"))
        })?;
        let free: Vec<usize> = self
            .owners
            .iter()
            .enumerate()
            .filter_map(|(idx, owner)| (*owner == RecurrentRowOwner::Free).then_some(idx))
            .collect();
        if free.len() < extra_needed {
            return Err(LlamaError::format(format!(
                "checkpoint bank has {} free rows, solo slot {slot} needs {extra_needed}",
                free.len()
            )));
        }
        let extra = free[..extra_needed].to_vec();
        for &row in &extra {
            self.owners[row] = RecurrentRowOwner::Checkpoint { slot };
        }
        Ok((live_row, extra))
    }

    /// Release a solo checkout: pin `new_live_row` as `SlotLive(slot)` and
    /// return every other row in `{old_live_row} U pool_rows` back to `Free`.
    pub fn release_solo(
        &mut self,
        slot: usize,
        new_live_row: usize,
        pool_rows: &[usize],
    ) -> Result<()> {
        let old_live = self.slot_row(slot);
        let valid = old_live == Some(new_live_row) || pool_rows.contains(&new_live_row);
        if !valid {
            return Err(LlamaError::format(format!(
                "solo slot {slot} tried to commit row {new_live_row} outside its checked-out set"
            )));
        }
        if let Some(old) = old_live {
            self.owners[old] = RecurrentRowOwner::Free;
        }
        for &row in pool_rows {
            if self.owners.get(row) == Some(&RecurrentRowOwner::Checkpoint { slot })
                || self.owners.get(row) == Some(&RecurrentRowOwner::SlotLive(slot))
            {
                self.owners[row] = RecurrentRowOwner::Free;
            }
        }
        self.owners[new_live_row] = RecurrentRowOwner::SlotLive(slot);
        Ok(())
    }
}

/// Metadata entry for a pre-ingested shared system/repo prompt prefix in
/// [`SharedPrefixCache`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SharedPrefixEntry {
    /// Caller-supplied cache key (e.g. system prompt + repo map version).
    pub prefix_id: String,
    /// Exact token sequence stored in this prefix snapshot.
    pub tokens: Vec<i32>,
    /// First absolute attention-KV row of the read-only shared prefix block.
    pub kv_offset: usize,
    /// Number of KV rows in the shared prefix block (`tokens.len()`).
    pub kv_len: usize,
    /// M-RoPE position immediately following the prefix.
    pub rope_pos_next: i64,
    /// Optional resident recurrent row holding the post-prefix Gated DeltaNet
    /// state for fast device-to-device cloning.
    pub recurrent_state_row: Option<usize>,
    last_used_seq: u64,
}

impl SharedPrefixEntry {
    pub fn new(
        prefix_id: impl Into<String>,
        tokens: Vec<i32>,
        kv_offset: usize,
        rope_pos_next: i64,
        recurrent_state_row: Option<usize>,
    ) -> Self {
        let kv_len = tokens.len();
        Self {
            prefix_id: prefix_id.into(),
            tokens,
            kv_offset,
            kv_len,
            rope_pos_next,
            recurrent_state_row,
            last_used_seq: 0,
        }
    }

    pub fn kv_end(&self) -> usize {
        self.kv_offset + self.kv_len
    }

    /// When `prompt_tokens` strictly extends this prefix, returns the suffix
    /// tokens that a worker slot still needs to ingest.
    pub fn suffix_for<'a>(&self, prompt_tokens: &'a [i32]) -> Option<&'a [i32]> {
        if prompt_tokens.len() > self.tokens.len() && prompt_tokens.starts_with(&self.tokens) {
            Some(&prompt_tokens[self.tokens.len()..])
        } else {
            None
        }
    }
}

/// Active binding from a slot to a shared read-only prefix KV block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SharedPrefixAttachment {
    pub prefix_id: String,
    /// Read-only shared attention KV slice `[kv_offset .. kv_offset + kv_len)`.
    pub kv_offset: usize,
    pub kv_len: usize,
}

/// Hybrid shared-prefix snapshot for multi-slot swarm workers.
///
/// Combines two distinct storage strategies matching hybrid Attention + Gated
/// DeltaNet models:
///
/// * **Attention KV (`kv_offset`, `kv_len`):** references the read-only shared
///   prefix block `[kv_offset .. kv_offset + kv_len)` with zero copy when
///   `attention_layer_kv` is `None`, and optionally caches per-layer KV slice
///   bytes for single-span materialisation.
/// * **Recurrent Gated DeltaNet state (`recurrent_layer_rows`):** snapshots
///   the constant-size post-prefix `(r_cache, s_cache)` single-row payloads
///   keyed by layer index so restoring into ANY worker slot's `live_state_row`
///   is an O(1) row write — no re-prefill of the shared system/repo prompt.
#[derive(Clone, Debug)]
pub struct SharedPrefixSnapshot {
    prefix_id: String,
    token_ids: Vec<i32>,
    rope_pos_next: i64,
    kv_offset: usize,
    kv_len: usize,
    source_state_row: Option<usize>,
    recurrent_layer_rows: BTreeMap<u32, (Vec<u8>, Vec<u8>)>,
    attention_layer_kv: Option<BTreeMap<u32, (Vec<u8>, Vec<u8>)>>,
    last_run: Option<HybridDecodeRun>,
}

impl SharedPrefixSnapshot {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        prefix_id: impl Into<String>,
        token_ids: Vec<i32>,
        rope_pos_next: i64,
        kv_offset: usize,
        source_state_row: Option<usize>,
        recurrent_layer_rows: BTreeMap<u32, (Vec<u8>, Vec<u8>)>,
        attention_layer_kv: Option<BTreeMap<u32, (Vec<u8>, Vec<u8>)>>,
        last_run: Option<HybridDecodeRun>,
    ) -> Result<Self> {
        let prefix_id = prefix_id.into();
        if prefix_id.is_empty() {
            return Err(LlamaError::format("shared prefix snapshot needs a non-empty prefix_id"));
        }
        if token_ids.is_empty() {
            return Err(LlamaError::format("shared prefix snapshot needs at least one token"));
        }
        let kv_len = token_ids.len();
        Ok(Self {
            prefix_id,
            token_ids,
            rope_pos_next,
            kv_offset,
            kv_len,
            source_state_row,
            recurrent_layer_rows,
            attention_layer_kv,
            last_run,
        })
    }

    pub fn prefix_id(&self) -> &str {
        &self.prefix_id
    }

    pub fn token_ids(&self) -> &[i32] {
        &self.token_ids
    }

    pub fn token_count(&self) -> usize {
        self.token_ids.len()
    }

    pub fn rope_pos_next(&self) -> i64 {
        self.rope_pos_next
    }

    pub fn kv_offset(&self) -> usize {
        self.kv_offset
    }

    pub fn kv_len(&self) -> usize {
        self.kv_len
    }

    pub fn source_state_row(&self) -> Option<usize> {
        self.source_state_row
    }

    pub fn recurrent_layer_rows(&self) -> &BTreeMap<u32, (Vec<u8>, Vec<u8>)> {
        &self.recurrent_layer_rows
    }

    pub fn attention_layer_kv(&self) -> Option<&BTreeMap<u32, (Vec<u8>, Vec<u8>)>> {
        self.attention_layer_kv.as_ref()
    }

    pub fn last_run(&self) -> Option<&HybridDecodeRun> {
        self.last_run.as_ref()
    }

    /// True when attention KV is referenced zero-copy in place rather than
    /// buffered for per-slot materialisation.
    pub fn is_zero_copy_kv(&self) -> bool {
        self.attention_layer_kv.is_none()
    }

    /// Constant recurrent DeltaNet state payload bytes cloned per worker slot.
    pub fn recurrent_bytes(&self) -> usize {
        self.recurrent_layer_rows
            .values()
            .map(|(r, s)| r.len() + s.len())
            .sum()
    }

    /// Buffered attention KV bytes (`0` in zero-copy shared-KV mode).
    pub fn attention_kv_bytes(&self) -> usize {
        self.attention_layer_kv
            .as_ref()
            .map(|layers| layers.values().map(|(k, v)| k.len() + v.len()).sum())
            .unwrap_or(0)
    }

    /// Returns the suffix tokens if `prompt_tokens` strictly extends this prefix.
    pub fn matches_prompt<'a>(&self, prompt_tokens: &'a [i32]) -> Option<&'a [i32]> {
        if prompt_tokens.len() > self.token_ids.len() && prompt_tokens.starts_with(&self.token_ids)
        {
            Some(&prompt_tokens[self.token_ids.len()..])
        } else {
            None
        }
    }

    /// Build the lightweight scheduler metadata entry for [`SharedPrefixCache`].
    pub fn to_cache_entry(&self) -> SharedPrefixEntry {
        SharedPrefixEntry::new(
            self.prefix_id.clone(),
            self.token_ids.clone(),
            self.kv_offset,
            self.rope_pos_next,
            self.source_state_row,
        )
    }
}

/// Host bookkeeping for shared prefixes keyed by `prefix_id`, tracking
/// per-slot attachments so in-use prefixes are never evicted.
#[derive(Clone, Debug, Default)]
pub struct SharedPrefixCache {
    entries: BTreeMap<String, SharedPrefixEntry>,
    /// Slot index -> attached `prefix_id`. Single source of truth for refcounts.
    slot_attachments: BTreeMap<usize, String>,
    access_seq: u64,
}

impl SharedPrefixCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_kv_rows(&self) -> usize {
        self.entries.values().map(|e| e.kv_len).sum()
    }

    pub fn get(&self, prefix_id: &str) -> Option<&SharedPrefixEntry> {
        self.entries.get(prefix_id)
    }

    /// Register a pre-ingested prefix. Rejects empty ids/tokens, mismatched
    /// lengths, duplicate ids, or KV slices overlapping another registered prefix.
    pub fn register(&mut self, mut entry: SharedPrefixEntry) -> Result<()> {
        if entry.prefix_id.is_empty() {
            return Err(LlamaError::format("shared prefix id must not be empty"));
        }
        if entry.tokens.is_empty() || entry.kv_len != entry.tokens.len() {
            return Err(LlamaError::format(format!(
                "shared prefix '{}' has {} tokens but kv_len {}",
                entry.prefix_id,
                entry.tokens.len(),
                entry.kv_len
            )));
        }
        if self.entries.contains_key(&entry.prefix_id) {
            return Err(LlamaError::format(format!(
                "shared prefix '{}' is already registered",
                entry.prefix_id
            )));
        }
        let start = entry.kv_offset;
        let end = entry.kv_offset.checked_add(entry.kv_len).ok_or_else(|| {
            LlamaError::format("shared prefix KV range overflows")
        })?;
        for existing in self.entries.values() {
            let ex_start = existing.kv_offset;
            let ex_end = existing.kv_end();
            if start < ex_end && ex_start < end {
                return Err(LlamaError::format(format!(
                    "shared prefix '{}' KV slice [{start}..{end}) overlaps '{}' [{ex_start}..{ex_end})",
                    entry.prefix_id, existing.prefix_id
                )));
            }
        }
        self.access_seq += 1;
        entry.last_used_seq = self.access_seq;
        self.entries.insert(entry.prefix_id.clone(), entry);
        Ok(())
    }

    /// Longest registered prefix that `prompt_tokens` strictly extends.
    pub fn find_longest_match(&self, prompt_tokens: &[i32]) -> Option<&SharedPrefixEntry> {
        self.entries
            .values()
            .filter(|entry| entry.suffix_for(prompt_tokens).is_some())
            .max_by_key(|entry| (entry.kv_len, entry.last_used_seq))
    }

    /// Pin `prefix_id` for `slot`, detaching any previous prefix held by `slot`.
    pub fn attach_slot(&mut self, prefix_id: &str, slot: usize) -> Result<SharedPrefixAttachment> {
        self.access_seq += 1;
        let seq = self.access_seq;
        let entry = self.entries.get_mut(prefix_id).ok_or_else(|| {
            LlamaError::format(format!("unknown shared prefix '{prefix_id}'"))
        })?;
        entry.last_used_seq = seq;
        let attachment = SharedPrefixAttachment {
            prefix_id: entry.prefix_id.clone(),
            kv_offset: entry.kv_offset,
            kv_len: entry.kv_len,
        };
        self.slot_attachments.insert(slot, entry.prefix_id.clone());
        Ok(attachment)
    }

    pub fn detach_slot(&mut self, slot: usize) -> Option<String> {
        self.slot_attachments.remove(&slot)
    }

    pub fn slot_prefix(&self, slot: usize) -> Option<&str> {
        self.slot_attachments.get(&slot).map(String::as_str)
    }

    pub fn attached_slots(&self, prefix_id: &str) -> Vec<usize> {
        self.slot_attachments
            .iter()
            .filter_map(|(&slot, id)| (id == prefix_id).then_some(slot))
            .collect()
    }

    pub fn ref_count(&self, prefix_id: &str) -> usize {
        self.slot_attachments
            .values()
            .filter(|id| id.as_str() == prefix_id)
            .count()
    }

    /// Evict `prefix_id`. Refuses while any slot still references it.
    pub fn evict(&mut self, prefix_id: &str) -> Result<SharedPrefixEntry> {
        let refs = self.ref_count(prefix_id);
        if refs > 0 {
            return Err(LlamaError::format(format!(
                "cannot evict shared prefix '{prefix_id}' while referenced by {refs} slot(s)"
            )));
        }
        self.entries.remove(prefix_id).ok_or_else(|| {
            LlamaError::format(format!("unknown shared prefix '{prefix_id}'"))
        })
    }

    /// Evict the least-recently-used prefix with zero attached slots.
    pub fn evict_lru(&mut self) -> Option<SharedPrefixEntry> {
        let victim = self
            .entries
            .values()
            .filter(|entry| self.ref_count(&entry.prefix_id) == 0)
            .min_by_key(|entry| entry.last_used_seq)
            .map(|entry| entry.prefix_id.clone())?;
        self.entries.remove(&victim)
    }

    /// Remove every prefix that currently has zero attached slots.
    pub fn clear_unpinned(&mut self) -> Vec<SharedPrefixEntry> {
        let victims: Vec<String> = self
            .entries
            .keys()
            .filter(|id| self.ref_count(id) == 0)
            .cloned()
            .collect();
        victims
            .into_iter()
            .filter_map(|id| self.entries.remove(&id))
            .collect()
    }
}

/// One slot's place in the shared caches and its position counters.
#[derive(Clone, Debug)]
pub struct Slot {
    index: usize,
    kv_base: usize,
    state_base: usize,
    capacity: usize,
    phase: SlotPhase,
    /// Tokens this slot's KV region currently holds.
    fill: usize,
    /// Next M-RoPE position. Tracks `fill` for pure text; falls behind after an
    /// image span, whose n_pos is max(tokens_w, tokens_h), not its token count.
    rope_pos_next: i64,
    /// Which of the slot's own recurrent rows is live, as an offset inside its
    /// block (or the absolute pooled row when `state_base == 0` under a
    /// [`RecurrentCheckpointBank`]).
    live_state_offset: usize,
    /// Tokens of this slot's history the DRAFT head's KV holds.
    ///
    /// Lags `fill` — the draft head only ever ingests what it drafted from,
    /// and a rejected draft is not something it may keep. Per slot for the
    /// same reason everything else here is: two conversations sharing one
    /// number would each catch the draft head up over the other's tokens.
    mtp_filled: usize,
    /// Optional read-only shared prefix KV slice attached to this slot.
    shared_prefix: Option<SharedPrefixAttachment>,
}

impl Slot {
    /// First absolute attention-cache row this slot owns.
    ///
    /// Slot-major, so slot 0's base is 0 and a solo session on slot 0 writes
    /// exactly the rows a single-sequence session writes today. The solo
    /// determinism gate rests on that.
    pub fn kv_base(&self) -> usize {
        self.kv_base
    }

    /// First recurrent-state row this slot owns (or `0` when rows are
    /// dynamically assigned by a [`RecurrentCheckpointBank`]).
    pub fn state_base(&self) -> usize {
        self.state_base
    }

    /// The recurrent row the non-speculative graphs read and write for this
    /// slot.
    pub fn live_state_row(&self) -> usize {
        self.state_base + self.live_state_offset
    }

    /// Offset inside the slot's recurrent block that the next scan resumes
    /// from (or the live pooled row index when `state_base == 0`).
    pub fn live_state_offset(&self) -> usize {
        self.live_state_offset
    }

    /// Offset inside the slot's recurrent block that the next scan resumes
    /// from. Set from a speculative round's commit point.
    pub fn set_live_state_offset(&mut self, offset: usize) {
        self.live_state_offset = offset;
    }

    /// Tokens of this slot's history the draft head's KV holds.
    pub fn mtp_filled(&self) -> usize {
        self.mtp_filled
    }

    pub fn set_mtp_filled(&mut self, filled: usize) {
        self.mtp_filled = filled;
    }

    pub fn shared_prefix(&self) -> Option<&SharedPrefixAttachment> {
        self.shared_prefix.as_ref()
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn phase(&self) -> SlotPhase {
        self.phase
    }

    pub fn fill(&self) -> usize {
        self.fill
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn rope_pos_next(&self) -> i64 {
        self.rope_pos_next
    }

    pub fn remaining_context(&self) -> usize {
        self.capacity.saturating_sub(self.fill)
    }

    /// Absolute cache row the slot's next token will occupy.
    pub fn next_write_row(&self) -> usize {
        self.kv_base + self.fill
    }

    /// Highest absolute row this slot occupies (including any attached shared
    /// prefix slice), or `None` while empty.
    fn high_water(&self) -> Option<usize> {
        let own = (self.fill > 0).then(|| self.kv_base + self.fill - 1);
        let prefix = self
            .shared_prefix
            .as_ref()
            .filter(|p| p.kv_len > 0)
            .map(|p| p.kv_offset + p.kv_len - 1);
        match (own, prefix) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn is_active(&self) -> bool {
        !matches!(self.phase, SlotPhase::Idle)
    }
}

/// One slot's contribution to a planned step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotStep {
    /// Which slot, so the caller can map logit rows back to jobs.
    pub slot: usize,
    /// Absolute cache row this token writes: `kv_base + fill`.
    pub write_row: usize,
    /// First absolute row it may attend to. Feeds
    /// `HybridDecodeBatchLayout::attention_key_lower_bounds`.
    pub key_lower_bound: usize,
    /// Within-slot position. Drives the cache write row and the mask, and —
    /// when it equals `rope_pos` — RoPE as well.
    pub position: usize,
    /// M-RoPE position of this token, which is NOT always `position`.
    ///
    /// An image span occupies `tokens_w * tokens_h` cache rows but advances
    /// M-RoPE by only `max(tokens_w, tokens_h)`, so every token a lane decodes
    /// after a page sits at a rope position far below its within-slot index.
    /// Feeding `position` there ropes the whole answer at the wrong offset —
    /// fluent text that drifts off the page it was supposed to be reading.
    ///
    /// For a pure-text lane the two are equal and the layout carries no
    /// override at all, which is what keeps the chat lanes byte-identical.
    pub rope_pos: i64,
    /// Recurrent row this slot reads and writes this step.
    pub state_row: usize,
}

/// The decode step to run next.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepPlan {
    /// Slots contributing a token, in batch order. Logit row `i` belongs to
    /// `slots[i]`.
    pub slots: Vec<SlotStep>,
    /// Graph width — the exact number of contributing slots. Every column is
    /// live; there are no dead columns to reason about.
    pub width: usize,
    /// Speculative draft depth this step can afford, from [`draft_depth_for`].
    pub draft_depth: usize,
    /// Attention key span the graph must cover: one past the highest occupied
    /// absolute row across ACTIVE slots.
    pub attention_key_count: usize,
}

impl StepPlan {
    /// Columns this step spends, against [`COLUMN_BUDGET`].
    pub fn columns(&self) -> usize {
        self.width * (self.draft_depth + 1)
    }

    /// Turn the plan into the decode batch layout the graph is fed.
    ///
    /// One token per slot, one logit row per slot, in plan order — so logit row
    /// `i` belongs to `self.slots[i].slot`.
    ///
    /// `positions` stay WITHIN-slot (they drive RoPE), while
    /// `attention_write_indices` are absolute arena rows. For a single sequence
    /// on slot 0 those coincide, and the lower-bound vector is left empty, so
    /// this produces byte-for-byte the layout a single-sequence decode produces
    /// today. That is what keeps one active client on today's numbers.
    pub fn to_batch_layout(&self) -> Result<HybridDecodeBatchLayout> {
        if self.slots.is_empty() {
            return Err(LlamaError::format(
                "a decode step plan needs at least one slot",
            ));
        }
        let as_i32 = |value: usize, what: &str| -> Result<i32> {
            i32::try_from(value)
                .map_err(|_| LlamaError::format(format!("{what} {value} does not fit in i32")))
        };

        let positions = self
            .slots
            .iter()
            .map(|step| as_i32(step.position, "slot position"))
            .collect::<Result<Vec<_>>>()?;
        let attention_write_indices = self
            .slots
            .iter()
            .map(|step| as_i32(step.write_row, "slot write row"))
            .collect::<Result<Vec<_>>>()?;
        let recurrent_state_rows = self
            .slots
            .iter()
            .map(|step| as_i32(step.state_row, "slot state row"))
            .collect::<Result<Vec<_>>>()?;
        let output_ids = (0..self.slots.len())
            .map(|index| as_i32(index, "slot output id"))
            .collect::<Result<Vec<_>>>()?;
        // All-zero bounds mean "one sequence from row 0", and the mask builder
        // has a dedicated path for that. Keeping the vector empty there is what
        // makes the solo lane byte-identical rather than merely equivalent.
        let attention_key_lower_bounds = if self
            .slots
            .iter()
            .all(|step| step.key_lower_bound == 0)
        {
            Vec::new()
        } else {
            self.slots
                .iter()
                .map(|step| as_i32(step.key_lower_bound, "slot key lower bound"))
                .collect::<Result<Vec<_>>>()?
        };

        // M-RoPE override, and only when a lane actually needs one.
        //
        // A lane that has ingested an image span ropes below its within-slot
        // index for the rest of its life, and lanes in one batch diverge by
        // different amounts — lane 0 may be four thousand rows into a page
        // while lane 1 is still on pure text. The override is per token, so
        // one batch carries both without either lane knowing about the other.
        //
        // Emitted only when some lane diverges. When none does (every chat
        // lane, always) the field stays `None` and the graph broadcasts
        // `positions` exactly as it did before this existed — which is what
        // keeps the text-only batched path byte-identical rather than merely
        // equivalent. It also keeps a non-M-RoPE model out of the four-plane
        // encoding it has no components for: such a model can never ingest an
        // image span, so it can never diverge.
        let rope_positions = if self
            .slots
            .iter()
            .any(|step| step.rope_pos != step.position as i64)
        {
            let width = self.slots.len();
            let mut planes = vec![0i32; width * MROPE_COMPONENTS];
            for (index, step) in self.slots.iter().enumerate() {
                let pos = i32::try_from(step.rope_pos).map_err(|_| {
                    LlamaError::format(format!(
                        "slot rope position {} does not fit in i32",
                        step.rope_pos
                    ))
                })?;
                // Text ropes isotropically: the t/h/w sections all take the
                // same scalar and the fourth section is unused. That is what
                // the single-stream path writes for text after an image.
                planes[index] = pos;
                planes[width + index] = pos;
                planes[2 * width + index] = pos;
            }
            Some(planes)
        } else {
            None
        };

        let layout = HybridDecodeBatchLayout {
            positions,
            attention_write_indices,
            attention_key_count: self.attention_key_count,
            recurrent_state_rows,
            output_ids,
            rope_positions,
            hidden_read_rows: Vec::new(),
            hidden_write_rows: Vec::new(),
            attention_key_lower_bounds,
            // A batched decode step spans several slots at once, so its window
            // is the whole arena from row 0 — one graph cannot be anchored on
            // two bases. Only a single-slot prefill is windowed.
            attention_key_base: 0,
        };
        layout.validate()?;
        if let Some(&highest) = layout.attention_write_indices.iter().max() {
            if usize::try_from(highest).unwrap_or(usize::MAX) >= self.attention_key_count {
                return Err(LlamaError::format(format!(
                    "step plan writes cache row {} but only spans {} keys",
                    highest, self.attention_key_count
                )));
            }
        }
        Ok(layout)
    }
}

/// The slot table: `N` slots over one flat KV arena and one recurrent arena.
#[derive(Clone, Debug)]
pub struct SlotTable {
    slots: Vec<Slot>,
    per_slot_context: usize,
    state_rows_per_slot: usize,
    solo_draft_max: usize,
    column_budget: usize,
    /// When present, recurrent rows are managed by a pooled bank of
    /// `N_slots + pooled_checkpoint_extra_rows(solo_draft_max)` rows instead
    /// of static per-slot blocks.
    checkpoint_bank: Option<RecurrentCheckpointBank>,
}

impl SlotTable {
    /// Static-block slot table: `per_slot_context` is the context one slot may
    /// hold (`slots * per_slot_context` attention rows) and `state_rows_per_slot`
    /// consecutive recurrent rows belong to each slot.
    ///
    /// Prefer [`Self::new_pooled`] for multi-slot speculative sessions to avoid
    /// static `slots * (SOLO_DRAFT_MAX + 2)` recurrent state bloat.
    pub fn new(
        slots: usize,
        per_slot_context: usize,
        state_rows_per_slot: usize,
        solo_draft_max: usize,
    ) -> Result<Self> {
        if slots == 0 {
            return Err(LlamaError::format("slot table needs at least one slot"));
        }
        if per_slot_context == 0 {
            return Err(LlamaError::format(
                "slot table needs a non-zero per-slot context",
            ));
        }
        if state_rows_per_slot == 0 {
            return Err(LlamaError::format(
                "slot table needs at least one recurrent state row per slot",
            ));
        }
        let slots = (0..slots)
            .map(|index| Slot {
                index,
                kv_base: index * per_slot_context,
                state_base: index * state_rows_per_slot,
                capacity: per_slot_context,
                phase: SlotPhase::Idle,
                fill: 0,
                rope_pos_next: 0,
                live_state_offset: 0,
                mtp_filled: 0,
                shared_prefix: None,
            })
            .collect();
        Ok(Self {
            slots,
            per_slot_context,
            state_rows_per_slot,
            solo_draft_max,
            column_budget: COLUMN_BUDGET,
            checkpoint_bank: None,
        })
    }

    /// Pooled-checkpoint slot table: allocates `slots + pooled_checkpoint_extra_rows(solo_draft_max)`
    /// recurrent rows (`N_slots + 4` for `SOLO_DRAFT_MAX = 3`) so only slots
    /// actively verifying `draft_depth > 0` check out extra rollback rows.
    pub fn new_pooled(
        slots: usize,
        per_slot_context: usize,
        solo_draft_max: usize,
    ) -> Result<Self> {
        if slots == 0 {
            return Err(LlamaError::format("slot table needs at least one slot"));
        }
        if per_slot_context == 0 {
            return Err(LlamaError::format(
                "slot table needs a non-zero per-slot context",
            ));
        }
        let extra = pooled_checkpoint_extra_rows(solo_draft_max);
        let bank = RecurrentCheckpointBank::new(slots, extra)?;
        let slots = (0..slots)
            .map(|index| Slot {
                index,
                kv_base: index * per_slot_context,
                state_base: 0,
                capacity: per_slot_context,
                phase: SlotPhase::Idle,
                fill: 0,
                rope_pos_next: 0,
                live_state_offset: index,
                mtp_filled: 0,
                shared_prefix: None,
            })
            .collect();
        Ok(Self {
            slots,
            per_slot_context,
            state_rows_per_slot: 1,
            solo_draft_max,
            column_budget: COLUMN_BUDGET,
            checkpoint_bank: Some(bank),
        })
    }

    /// Configure the active column budget (`COLUMN_BUDGET = 8` for dense,
    /// `MOE_COLUMN_BUDGET = 16` for sparse MoE).
    pub fn with_column_budget(mut self, column_budget: usize) -> Self {
        self.column_budget = column_budget.max(1);
        self
    }

    pub fn column_budget(&self) -> usize {
        self.column_budget
    }

    pub fn is_pooled(&self) -> bool {
        self.checkpoint_bank.is_some()
    }

    pub fn checkpoint_bank(&self) -> Option<&RecurrentCheckpointBank> {
        self.checkpoint_bank.as_ref()
    }

    pub fn per_slot_context(&self) -> usize {
        self.per_slot_context
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Rows in the shared attention arena: `slots * per_slot_context`.
    pub fn attention_arena_rows(&self) -> usize {
        self.slots.len() * self.per_slot_context
    }

    /// Rows in the shared recurrent arena.
    pub fn state_arena_rows(&self) -> usize {
        match self.checkpoint_bank.as_ref() {
            Some(bank) => bank.total_rows(),
            None => self.slots.len() * self.state_rows_per_slot,
        }
    }

    /// Maximum uniform speculative draft depth supported by the checkpoint
    /// bank for `width` concurrent lanes.
    pub fn max_pooled_draft_depth(&self, width: usize) -> usize {
        match self.checkpoint_bank.as_ref() {
            Some(bank) => bank.max_draft_depth(width, self.solo_draft_max),
            None => self.solo_draft_max,
        }
    }

    /// Check out rollback rows from the pooled checkpoint bank for a verify
    /// batch. Returns `Ok(None)` for legacy static-block tables.
    pub fn checkout_checkpoints(
        &mut self,
        slots: &[usize],
        depth: usize,
    ) -> Result<Option<CheckpointLease>> {
        let Some(bank) = self.checkpoint_bank.as_mut() else {
            return Ok(None);
        };
        Ok(Some(bank.checkout(slots, depth)?))
    }

    /// Commit a pooled verify lease and update each participating slot's live
    /// recurrent row to its accepted checkpoint.
    pub fn commit_checkpoints(
        &mut self,
        lease: CheckpointLease,
        commit_indices: &[usize],
    ) -> Result<Vec<usize>> {
        let slots = lease.slots.clone();
        let bank = self.checkpoint_bank.as_mut().ok_or_else(|| {
            LlamaError::format("commit_checkpoints called on a non-pooled slot table")
        })?;
        let winners = bank.commit(lease, commit_indices)?;
        for (slot_idx, &row) in slots.iter().zip(&winners) {
            if let Some(slot) = self.slots.get_mut(*slot_idx) {
                slot.live_state_offset = row;
            }
        }
        Ok(winners)
    }

    /// Abort a pooled verify lease, releasing checked-out rows without losing
    /// any slot's pre-verify live row.
    pub fn rollback_checkpoints(&mut self, lease: CheckpointLease) {
        if let Some(bank) = self.checkpoint_bank.as_mut() {
            bank.rollback(lease);
        }
    }

    /// Check out exclusive rollback rows for a session-native solo chunk.
    pub fn checkout_solo_checkpoints(
        &mut self,
        slot: usize,
        extra_needed: usize,
    ) -> Result<Option<(usize, Vec<usize>)>> {
        let Some(bank) = self.checkpoint_bank.as_mut() else {
            return Ok(None);
        };
        Ok(Some(bank.checkout_solo(slot, extra_needed)?))
    }

    /// Release exclusive solo rollback rows and pin `new_live_row` on `slot`.
    pub fn release_solo_checkpoints(
        &mut self,
        slot: usize,
        new_live_row: usize,
        pool_rows: &[usize],
    ) -> Result<()> {
        let Some(bank) = self.checkpoint_bank.as_mut() else {
            return Ok(());
        };
        bank.release_solo(slot, new_live_row, pool_rows)?;
        if let Some(entry) = self.slots.get_mut(slot) {
            entry.live_state_offset = new_live_row;
        }
        Ok(())
    }

    pub fn slot(&self, index: usize) -> Option<&Slot> {
        self.slots.get(index)
    }

    pub fn slot_mut(&mut self, index: usize) -> Option<&mut Slot> {
        self.slots.get_mut(index)
    }

    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_active()).count()
    }

    pub fn idle_count(&self) -> usize {
        self.slots.len() - self.active_count()
    }

    /// Claim the lowest free slot, or `None` when all are busy.
    ///
    /// Lowest-first matters: with one client it always lands on slot 0, whose
    /// `kv_base` is 0, so the solo lane is today's layout exactly.
    ///
    /// Admission needs no cache clearing — a slot's stale rows sit above its
    /// new `fill` and are masked exactly by the lower/upper span.
    pub fn admit(&mut self) -> Option<usize> {
        let index = self
            .slots
            .iter()
            .position(|slot| matches!(slot.phase, SlotPhase::Idle))?;
        self.admit_at(index).ok()?;
        Some(index)
    }

    /// Claim a SPECIFIC slot, cleared. Used when the scheduler has already
    /// chosen which slot a conversation gets — sticky affinity picks by who
    /// was there, not by who is lowest.
    pub fn admit_at(&mut self, index: usize) -> Result<()> {
        let len = self.slots.len();
        if index >= len {
            return Err(LlamaError::format(format!(
                "slot {index} is out of range 0..{len}"
            )));
        }
        let live_offset = if let Some(bank) = self.checkpoint_bank.as_mut() {
            bank.release_slot_row(index);
            bank.acquire_slot_row(index)?
        } else {
            0
        };
        let slot = &mut self.slots[index];
        slot.phase = SlotPhase::Prefilling { cursor: 0 };
        slot.fill = 0;
        slot.rope_pos_next = 0;
        slot.live_state_offset = live_offset;
        // The draft head's rows for this slot describe whoever had it last.
        // Admission is the moment that stops being true.
        slot.mtp_filled = 0;
        slot.shared_prefix = None;
        Ok(())
    }

    /// Attach a pre-ingested shared prefix to a freshly admitted slot, setting
    /// its logical cursor to the end of the shared prefix so only the suffix
    /// needs prefill.
    pub fn attach_shared_prefix(
        &mut self,
        index: usize,
        attachment: SharedPrefixAttachment,
        rope_pos_next: i64,
    ) -> Result<()> {
        let per_slot_context = self.per_slot_context;
        if attachment.kv_len >= per_slot_context {
            return Err(LlamaError::format(format!(
                "shared prefix '{}' ({} tokens) leaves no room in {per_slot_context}-token slot {index}",
                attachment.prefix_id, attachment.kv_len
            )));
        }
        let slot = self.require_mut(index)?;
        slot.fill = attachment.kv_len;
        slot.rope_pos_next = rope_pos_next;
        slot.phase = SlotPhase::Prefilling {
            cursor: attachment.kv_len,
        };
        slot.mtp_filled = 0;
        slot.shared_prefix = Some(attachment);
        Ok(())
    }

    /// Release a slot AND forget what it held. Pure bookkeeping: nothing on the
    /// device is touched, but the next occupant starts from position 0.
    pub fn retire(&mut self, index: usize) -> Result<()> {
        let len = self.slots.len();
        if index >= len {
            return Err(LlamaError::format(format!(
                "slot {index} is out of range 0..{len}"
            )));
        }
        if let Some(bank) = self.checkpoint_bank.as_mut() {
            bank.release_slot_row(index);
        }
        let slot = &mut self.slots[index];
        slot.phase = SlotPhase::Idle;
        slot.fill = 0;
        slot.rope_pos_next = 0;
        slot.live_state_offset = if self.checkpoint_bank.is_some() { index } else { 0 };
        slot.mtp_filled = 0;
        slot.shared_prefix = None;
        Ok(())
    }

    /// Release a slot but KEEP its cache state, so the conversation that was
    /// here can come back and append instead of re-ingesting itself.
    ///
    /// The rows are still there — nothing was ever erased, retirement only
    /// ever reset counters — so parking is exactly "do not reset the counters".
    /// What makes it safe to resume from is that the recurrent state, which
    /// cannot be rewound, is left describing precisely `fill` tokens.
    ///
    /// The caller must only resume a parked slot for a prompt that extends its
    /// ENTIRE history. Attention rows could be truncated; the delta-net scan
    /// cannot, and resuming a parked slot at anything short of `fill` would
    /// decode against a recurrent state from a future the tokens no longer
    /// contain.
    pub fn park(&mut self, index: usize) -> Result<()> {
        let slot = self.require_mut(index)?;
        slot.phase = SlotPhase::Idle;
        Ok(())
    }

    /// Prepare a parked slot to be resumed: it decodes again with everything
    /// it already holds.
    pub fn resume(&mut self, index: usize) -> Result<()> {
        let slot = self.require_mut(index)?;
        slot.phase = SlotPhase::Prefilling { cursor: slot.fill };
        Ok(())
    }

    /// Move a slot from prefill to decode.
    pub fn begin_decoding(&mut self, index: usize) -> Result<()> {
        let slot = self.require_mut(index)?;
        if matches!(slot.phase, SlotPhase::Idle) {
            return Err(LlamaError::format(format!(
                "slot {index} cannot start decoding while idle"
            )));
        }
        slot.phase = SlotPhase::Decoding;
        Ok(())
    }

    /// Record that a slot ingested or generated `count` tokens.
    pub fn advance(&mut self, index: usize, count: usize) -> Result<()> {
        let per_slot_context = self.per_slot_context;
        let slot = self.require_mut(index)?;
        let fill = slot.fill + count;
        if fill > per_slot_context {
            return Err(LlamaError::format(format!(
                "slot {index} would hold {fill} tokens, past its {per_slot_context}-token capacity"
            )));
        }
        slot.fill = fill;
        slot.rope_pos_next += count as i64;
        Ok(())
    }

    /// Record that a slot ingested an image span: `tokens` cache rows that
    /// advance M-RoPE by only `n_pos`.
    ///
    /// The split is the whole reason [`Slot::rope_pos_next`] exists separately
    /// from [`Slot::fill`]. A page is `tokens_w * tokens_h` rows — thousands —
    /// but Qwen's M-RoPE gives the whole grid `max(tokens_w, tokens_h)`
    /// positions, so the text that follows resumes a few dozen positions after
    /// the image started rather than thousands. `advance` would move both
    /// counters together and rope the entire answer off the end of the page.
    pub fn advance_image_span(&mut self, index: usize, tokens: usize, n_pos: usize) -> Result<()> {
        let per_slot_context = self.per_slot_context;
        let slot = self.require_mut(index)?;
        let fill = slot.fill + tokens;
        if fill > per_slot_context {
            return Err(LlamaError::format(format!(
                "slot {index} would hold {fill} tokens, past its {per_slot_context}-token capacity"
            )));
        }
        slot.fill = fill;
        slot.rope_pos_next += n_pos as i64;
        Ok(())
    }

    /// Take over a slot's speculative bookkeeping from a path that advanced it
    /// outside this table.
    ///
    /// Two facts move on their own inside a speculative round — which
    /// checkpoint plane the next scan resumes from, and how far the draft
    /// head's KV has been filled — and the session-native solo path owns both
    /// of them while it runs. When that lane hands over to the batched path,
    /// the table's copy is stale by exactly as many tokens as the last round
    /// committed, and a stale resume row is not an error: it decodes fluently
    /// against the state of a different number of tokens.
    ///
    /// Validated rather than assigned. An offset outside the slot's own block
    /// (or owned by another slot in pooled mode) would read a NEIGHBOUR's
    /// recurrent state, and a draft head claiming to be ahead of the model is
    /// reset to zero so its next catch-up rebuilds cleanly.
    pub fn adopt_state(
        &mut self,
        index: usize,
        live_state_offset: usize,
        mtp_filled: usize,
    ) -> Result<()> {
        let len = self.slots.len();
        if index >= len {
            return Err(LlamaError::format(format!(
                "slot {index} is out of range 0..{len}"
            )));
        }
        if let Some(bank) = self.checkpoint_bank.as_mut() {
            bank.adopt_row(index, live_state_offset)?;
        } else {
            let rows = self.state_rows_per_slot;
            if live_state_offset >= rows {
                return Err(LlamaError::format(format!(
                    "slot {index} would resume from offset {live_state_offset} of a {rows}-row block, \
                     which is another slot's state"
                )));
            }
        }
        let slot = &mut self.slots[index];
        slot.live_state_offset = live_state_offset;
        slot.mtp_filled = if mtp_filled > slot.fill { 0 } else { mtp_filled };
        Ok(())
    }

    /// Attention key span the next graph must cover: one past the highest
    /// occupied absolute row across ACTIVE slots.
    ///
    /// Retired slots are excluded, so a step never pays for a region nobody is
    /// reading. With only slot 0 active this is exactly that slot's fill —
    /// i.e. today's key count.
    pub fn attention_key_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.is_active())
            .filter_map(|slot| slot.high_water())
            .max()
            .map(|row| row + 1)
            .unwrap_or(0)
    }

    /// Plan the next decode step from the slots that are decoding right now.
    ///
    /// Returns `None` when nothing is decoding — the caller should block rather
    /// than run an empty step. Slots that are still prefilling are excluded:
    /// prefill rides its own step (a chunk, not a token).
    pub fn plan_step(&self) -> Option<StepPlan> {
        let slots: Vec<SlotStep> = self
            .slots
            .iter()
            .filter(|slot| matches!(slot.phase, SlotPhase::Decoding))
            .map(|slot| SlotStep {
                slot: slot.index,
                write_row: slot.next_write_row(),
                key_lower_bound: slot.kv_base,
                position: slot.fill,
                rope_pos: slot.rope_pos_next,
                state_row: slot.live_state_row(),
            })
            .collect();
        if slots.is_empty() {
            return None;
        }
        // EXACT active width, not padded. Padding to {1,2,4,8,16} would save
        // compiled-graph families, but a dead column has to point its KV write
        // and state row somewhere; `pad_batch_width` stays available when
        // fixed-bucket graphs are preferred.
        let width = slots.len();
        // The span must cover the rows this step WRITES, not just the rows
        // already occupied — the highest writer may be a slot that is one token
        // ahead of everyone else.
        let write_span = slots
            .iter()
            .map(|step| step.write_row + 1)
            .max()
            .unwrap_or(0);
        let budget_depth = draft_depth_for_budget(width, self.solo_draft_max, self.column_budget);
        let draft_depth = budget_depth.min(self.max_pooled_draft_depth(width));
        Some(StepPlan {
            width,
            draft_depth,
            attention_key_count: self.attention_key_count().max(write_span),
            slots,
        })
    }

    fn require_mut(&mut self, index: usize) -> Result<&mut Slot> {
        let len = self.slots.len();
        self.slots
            .get_mut(index)
            .ok_or_else(|| LlamaError::format(format!("slot {index} is out of range 0..{len}")))
    }
}

/// Round an active count up to a compiled graph width.
///
/// Counts past the largest width are clamped to it; the caller is responsible
/// for never activating more slots than the table holds.
pub fn pad_batch_width(active: usize) -> usize {
    BATCH_WIDTHS
        .iter()
        .copied()
        .find(|&width| width >= active)
        .unwrap_or_else(|| BATCH_WIDTHS[BATCH_WIDTHS.len() - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_draft_ladder_spends_exactly_the_free_column_budget() {
        // Every rung must fit the column budget — past it a step falls off the
        // MMVQ cliff into a dequantise-the-whole-model path.
        for (width, expected) in [(1, 2), (2, 2), (3, 1), (4, 1)] {
            let depth = draft_depth_for(width, 2);
            assert_eq!(depth, expected, "ladder rung for width {width}");
            assert!(
                width * (depth + 1) <= COLUMN_BUDGET,
                "width {width} draft {depth} spends {} of {COLUMN_BUDGET} columns",
                width * (depth + 1)
            );
        }
        assert_eq!(draft_depth_for(8, 2), 0);
        assert_eq!(draft_depth_for(9, 2), 0);
        // A session that disabled speculation never gets it back.
        assert_eq!(draft_depth_for(1, 0), 0);
    }

    fn lanes(acceptances: &[f32]) -> Vec<LaneDemand> {
        acceptances
            .iter()
            .enumerate()
            .map(|(slot, &acceptance)| LaneDemand { slot, acceptance })
            .collect()
    }

    #[test]
    fn the_batched_depth_never_spends_more_than_the_column_budget() {
        // The wall the whole ladder exists for. A uniform depth that broke it
        // would not error — it would fall off the MMVQ cliff and get slower,
        // which is the failure mode nobody notices.
        for width in 1..=8usize {
            for acceptance in [0.0f32, 0.3, 0.58, 0.7647, 0.99] {
                let depth = batched_draft_depth(
                    width,
                    SOLO_DRAFT_MAX,
                    acceptance,
                    &SchedulerConfig::default(),
                    &StepCostModel::measured_consumer(),
                );
                assert!(
                    width * (depth + 1) <= COLUMN_BUDGET,
                    "width {width} acceptance {acceptance} chose depth {depth}"
                );
                assert!(depth <= SOLO_DRAFT_MAX);
            }
        }
    }

    #[test]
    fn a_verify_batch_is_priced_as_a_verify_batch() {
        // The guard against collapsing the two curves back into one. Doing that
        // is not a simplification — it is a 55-75 % under-estimate of the graph
        // the round actually runs, and it is exactly what made a batched
        // speculative round look like a win before the 32 GB card was asked.
        let costs = StepCostModel::measured_consumer();
        for columns in 2..=8usize {
            let plain = costs.step_ms(columns).expect("measured column");
            assert!(
                costs.verify_ms(columns) > plain * 1.4,
                "a {columns}-column verify batch priced at {} against a plain step's {plain}",
                costs.verify_ms(columns)
            );
        }
        // The measured anchor, so a re-fit that drifts far from the box shows up
        // here rather than in a throughput report a week later.
        assert!((costs.verify_ms(4) - 40.4).abs() < 2.0, "{}", costs.verify_ms(4));
        assert!((costs.verify_ms(8) - 63.3).abs() < 2.0, "{}", costs.verify_ms(8));
    }

    #[test]
    fn a_batched_round_does_not_speculate_at_the_measured_verify_cost() {
        // What the 32 GB card said, and it said it at every width: a fused verify batch
        // costs so much more per column than a plain step that no acceptance
        // rate can pay for it. Measured aggregates, 160-step windows:
        //
        //   2 lanes  105.8 at depth 0   against  89.1 at depth 1
        //   3 lanes  132.9 at depth 0   against  98.9 at depth 1
        //   4 lanes  156.5 at depth 0   against 101.8 at depth 1
        //
        // The acceptance sweep is the load-bearing part, and it runs to 0.9 —
        // the campaign's PROSE figure, the highest acceptance ever measured on
        // this model, well above served chat's 0.51-0.62 and above the ~0.8
        // the sweep above saw. Speculation loses across all of it.
        //
        // It does not lose at every conceivable acceptance: around 0.97, with
        // the restricted draft head, depth 3 at width 2 starts to win. That
        // number is the useful one to carry — it says how far from paying this
        // is. Not "a bit under", but "needs an acceptance nothing has ever
        // produced", which is the same as saying the verify batch has to get
        // cheaper.
        let config = SchedulerConfig::default();
        for costs in [
            StepCostModel::measured_consumer(),
            StepCostModel::measured_consumer().with_restricted_draft_head(),
        ] {
            for width in 2..=4usize {
                for acceptance in [BATCHED_CHAT_ACCEPTANCE, 0.8, 0.9] {
                    assert_eq!(
                        batched_draft_depth(width, SOLO_DRAFT_MAX, acceptance, &config, &costs),
                        0,
                        "width {width} at acceptance {acceptance} chose to speculate"
                    );
                }
            }
        }
    }

    #[test]
    fn a_cheaper_draft_head_cannot_rescue_a_verify_batch() {
        // The restricted-vocabulary sidecar makes a draft forward 3.3x cheaper
        // at identical acceptance, and on the OLD cost basis that was enough to
        // flip width 3 into speculating. Against the measured verify curve it
        // changes nothing at any width, because the draft chain was never the
        // binding term: at 2 lanes and depth 1 the round is 40.3 ms of verify
        // and 0.6 ms of draft.
        //
        // Worth asserting rather than assuming, because "get a cheaper draft
        // head" is the obvious next idea and this says, in advance, that it is
        // aimed at the wrong 2 % of the round.
        let config = SchedulerConfig::default();
        let full = StepCostModel::measured_consumer();
        let restricted = StepCostModel::measured_consumer().with_restricted_draft_head();
        for width in 1..=4usize {
            assert_eq!(
                batched_draft_depth(width, SOLO_DRAFT_MAX, 0.9, &config, &full),
                batched_draft_depth(width, SOLO_DRAFT_MAX, 0.9, &config, &restricted),
                "width {width}: the sidecar changed the verdict, so the draft chain has \
                 become the binding term and the round should be re-measured"
            );
        }
    }

    #[test]
    fn the_batched_depth_is_blind_to_who_the_neighbours_are() {
        // The property the on-hardware gate rests on: at one width, the depth
        // is the same number whatever the lanes are doing. A depth derived from
        // a live per-lane EMA would make lane 0's stream depend on lane 1's
        // acceptance, which is neighbour influence introduced by the scheduler
        // rather than by the kernels — and it would fail the invariance gate by
        // construction.
        let config = SchedulerConfig::default();
        let costs = StepCostModel::measured_consumer();
        let a = batched_draft_depth(2, SOLO_DRAFT_MAX, BATCHED_CHAT_ACCEPTANCE, &config, &costs);
        let b = batched_draft_depth(2, SOLO_DRAFT_MAX, BATCHED_CHAT_ACCEPTANCE, &config, &costs);
        assert_eq!(a, b);
        // And the signature takes no lane state at all, which is what makes
        // that true by construction rather than by discipline.
        let allocation =
            uniform_allocation(2, SOLO_DRAFT_MAX, BATCHED_CHAT_ACCEPTANCE, &config, &costs)
                .expect("allocation");
        assert_eq!(allocation.depths, vec![a, a], "every lane, one depth");
        assert!(
            allocation
                .per_client_tok_s
                .windows(2)
                .all(|w| w[0] == w[1]),
            "one acceptance and one depth means one rate: {:?}",
            allocation.per_client_tok_s
        );
    }

    #[test]
    fn a_session_with_speculation_off_never_gets_it_back_through_the_batch() {
        let config = SchedulerConfig::default();
        let costs = StepCostModel::measured_consumer();
        for width in 1..=4usize {
            assert_eq!(
                batched_draft_depth(width, 0, 0.99, &config, &costs),
                0,
                "width {width} conjured speculation out of a session that has no draft head"
            );
        }
    }

    /// Floor off, so tests exercise the objective rather than the constraint.
    fn open_config() -> SchedulerConfig {
        SchedulerConfig {
            floor_tok_s: 0.0,
            ..SchedulerConfig::default()
        }
    }

    #[test]
    fn the_cost_model_is_picked_by_the_card_it_runs_on() {
        // The two names the driver actually reports on the fleet, verbatim.
        assert_eq!(
            StepCostModel::for_device("NVIDIA RTX PRO Test Workstation Edition")
                .calibration(),
            "workstation"
        );
        assert_eq!(
            StepCostModel::for_device("NVIDIA GeForce Test 32 GB").calibration(),
            "consumer"
        );
        // Anything unmeasured falls to the consumer fit — the dearest verify curve
        // on file, so an unknown card under-speculates rather than over.
        assert_eq!(
            StepCostModel::for_device("NVIDIA GeForce Test 24 GB").calibration(),
            "consumer"
        );
        assert_eq!(StepCostModel::for_device("metal").calibration(), "consumer");
        assert_eq!(StepCostModel::for_device("").calibration(), "consumer");
    }

    #[test]
    fn the_workstation_verify_curve_is_the_measured_one() {
        let card = StepCostModel::measured_workstation();
        // Measured anchors from the workstation card's sweep (recipe §11, Step C), so a
        // re-fit that drifts from the box shows up here.
        for (columns, measured) in [(2usize, 20.03f32), (4, 26.09), (8, 39.05)] {
            assert!(
                (card.verify_ms(columns) - measured).abs() < 2.0,
                "{columns} columns priced {} against measured {measured}",
                card.verify_ms(columns)
            );
        }
        // Per column the verify batch gets cheaper with width — that is the
        // whole reason 8 columns is the operating point.
        assert!(card.verify_ms(8) / 8.0 < card.verify_ms(2) / 2.0);
        // And it is cheaper than the consumer fit at every width the cap allows.
        let fit = StepCostModel::measured_consumer();
        for columns in 2..=8usize {
            assert!(card.verify_ms(columns) < fit.verify_ms(columns), "{columns}");
        }
        // The plain curve is measured too: the marginal column on this card is
        // ~2.1-2.5 ms, not the consumer card's ~3.7.
        let (one, eight) = (card.step_ms(1).unwrap(), card.step_ms(8).unwrap());
        assert!((eight - one) / 7.0 < 2.6, "{}", (eight - one) / 7.0);
    }

    #[test]
    fn the_workstation_ladder_never_spends_more_than_the_column_budget() {
        // The wall holds for the cheaper curve exactly as it does for the
        // consumer one: `width * (depth + 1) <= 8`, whatever the acceptance.
        for costs in [
            StepCostModel::measured_workstation(),
            StepCostModel::measured_workstation().with_restricted_draft_head(),
        ] {
            for width in 1..=8usize {
                for acceptance in [0.0f32, 0.3, 0.58, 0.72, 0.9, 0.99] {
                    let depth = batched_draft_depth(
                        width,
                        SOLO_DRAFT_MAX,
                        acceptance,
                        &SchedulerConfig::default(),
                        &costs,
                    );
                    assert!(
                        width * (depth + 1) <= COLUMN_BUDGET,
                        "width {width} acceptance {acceptance} chose depth {depth}"
                    );
                    assert!(depth <= SOLO_DRAFT_MAX);
                }
            }
        }
    }

    #[test]
    fn what_the_workstation_curve_changes_and_what_it_does_not() {
        // The honest verdict, pinned, at the restricted draft head the box
        // serves with. The corrected curve is ~1.8x cheaper per verify column
        // than the consumer fit, and that changes the allocator's answer at ONE
        // width, not all of them:
        //
        // * width 1 (a lone lane off slot 0, the only place the batched path
        //   prices a single lane): depth 1 now pays — a 2-column verify at
        //   20.6 ms for 1.58 expected tokens beats a 14.2 ms plain step for
        //   one (76.8 vs 70.2 tok/s), by more than the margin. On the consumer card
        //   fit it did not.
        // * width 2 at the served-chat acceptance (0.58): still depth 0. A
        //   4-column verify (27.0 ms incl. draft) yields 1.58 tokens per lane,
        //   117.0 aggregate, against 116.6 for the plain 2-column step at
        //   17.2 ms — inside the margin, and rightly so.
        // * width 2 at the production canary's 0.72: depth 1 (127.4 vs
        //   116.6). Depth 2 and 3 model to 131.8 and 127.6 — depth 2 is a
        //   3.5 % hair over depth 1 and the margin keeps the shallower one.
        // * width 4: depth 0 at every acceptance ever measured, up to 0.9. An
        //   8-column verify costs 39.9 ms for 1.58-1.9 tokens per lane
        //   (158-191 aggregate) against a plain 4-column step's 20.65 ms for
        //   one (193.7). The 8-column batch is the cheapest verify PER
        //   COLUMN, but a depth-1 column buys only `a` of a token, and at
        //   four lanes the plain step's own columns are 5.2 ms each.
        //
        // So "B = 8 as the operating point" is what a block drafter with ~5
        // accepted tokens per round earns; a depth-1 MTP round at four lanes
        // does not, on this curve, and the allocator must keep saying so.
        let config = SchedulerConfig::default();
        let card = StepCostModel::measured_workstation().with_restricted_draft_head();
        let fit = StepCostModel::measured_consumer().with_restricted_draft_head();
        let depth = |width: usize, acceptance: f32, costs: &StepCostModel| {
            batched_draft_depth(width, SOLO_DRAFT_MAX, acceptance, &config, costs)
        };

        assert_eq!(depth(1, BATCHED_CHAT_ACCEPTANCE, &card), 1);
        assert_eq!(depth(1, BATCHED_CHAT_ACCEPTANCE, &fit), 0);

        assert_eq!(depth(2, BATCHED_CHAT_ACCEPTANCE, &card), 0);
        assert_eq!(depth(2, 0.72, &card), 1);
        assert_eq!(depth(2, 0.72, &fit), 0);

        for acceptance in [BATCHED_CHAT_ACCEPTANCE, 0.72, 0.9] {
            assert_eq!(depth(4, acceptance, &card), 0, "width 4 at {acceptance}");
        }

        // The arithmetic behind the width-2 verdicts, so a drift in either
        // curve is caught as a number and not as a changed depth.
        let plain = uniform_allocation(2, SOLO_DRAFT_MAX, BATCHED_CHAT_ACCEPTANCE, &config, &card)
            .expect("plain");
        assert_eq!(plain.columns, 2);
        assert!((plain.aggregate_tok_s - 116.6).abs() < 1.0, "{}", plain.aggregate_tok_s);
        let deeper = uniform_allocation(2, SOLO_DRAFT_MAX, 0.72, &config, &card)
            .expect("deeper");
        assert_eq!(deeper.columns, 4);
        assert!((deeper.round_ms - 27.0).abs() < 0.5, "{}", deeper.round_ms);
        assert!((deeper.aggregate_tok_s - 127.4).abs() < 1.0, "{}", deeper.aggregate_tok_s);
    }

    #[test]
    fn one_client_gets_the_whole_budget_as_depth() {
        // The solo case must fall OUT of the optimiser, not be special-cased:
        // with nothing to share with, every spare column becomes speculation.
        let allocation = allocate_depths(
            &lanes(&[0.9]),
            &open_config(),
            &StepCostModel::measured_consumer(),
        )
        .expect("allocation");
        assert_eq!(allocation.depths.len(), 1);
        assert!(
            allocation.depths[0] >= 1,
            "a solo lane with a 0.9 accept rate must speculate, got {:?}",
            allocation.depths
        );
        assert!(allocation.columns <= COLUMN_BUDGET);
    }

    #[test]
    fn a_lane_that_keeps_rejecting_gives_its_columns_to_one_that_does_not() {
        // The user's example: depths need not be uniform. A lane whose drafts
        // keep missing should not hold columns a productive lane could spend.
        let allocation = allocate_depths(
            &lanes(&[0.95, 0.02]),
            &open_config(),
            &StepCostModel::measured_consumer(),
        )
        .expect("allocation");
        assert!(
            allocation.depths[0] > allocation.depths[1],
            "the accepting lane must out-earn the rejecting one, got {:?}",
            allocation.depths
        );
        assert_eq!(
            allocation.depths[1], 0,
            "a near-zero-acceptance lane should hold no draft columns"
        );
    }

    #[test]
    fn equal_acceptance_spreads_columns_evenly() {
        // With nothing to distinguish lanes the optimiser must not play
        // favourites — an even split is the only defensible answer.
        let allocation = allocate_depths(
            &lanes(&[0.9, 0.9, 0.9, 0.9]),
            &open_config(),
            &StepCostModel::measured_consumer(),
        )
        .expect("allocation");
        let min = allocation.depths.iter().copied().min().unwrap_or(0);
        let max = allocation.depths.iter().copied().max().unwrap_or(0);
        assert!(
            max - min <= 1,
            "equal lanes must differ by at most a rounding column, got {:?}",
            allocation.depths
        );
    }

    #[test]
    fn an_allocation_never_overspends_the_column_budget() {
        // Overspending falls off the MMVQ cliff, so this is the one invariant
        // that must hold for every demand shape.
        let costs = StepCostModel::measured_consumer();
        for shape in [
            vec![0.9],
            vec![0.9, 0.5],
            vec![0.99, 0.99, 0.99],
            vec![0.9, 0.8, 0.7, 0.6],
            vec![0.5; 6],
            vec![0.9; 8],
        ] {
            let config = open_config();
            let allocation =
                allocate_depths(&lanes(&shape), &config, &costs).expect("allocation");
            let spent: usize = allocation.depths.iter().map(|k| k + 1).sum();
            assert_eq!(spent, allocation.columns);
            assert!(
                spent <= config.column_budget,
                "{} lanes overspent: {:?}",
                shape.len(),
                allocation.depths
            );
            assert!(allocation.depths.iter().all(|k| *k <= config.draft_max));
        }
    }

    #[test]
    fn the_floor_outranks_aggregate() {
        // A floor-satisfying allocation must win even when a floor-breaking one
        // scores more aggregate, or the floor is decoration.
        let costs = StepCostModel::measured_consumer();
        let demand = lanes(&[0.9, 0.9]);
        let open = allocate_depths(&demand, &open_config(), &costs).expect("open");
        let strict = allocate_depths(
            &demand,
            &SchedulerConfig {
                floor_tok_s: open.min_per_client() + 5.0,
                ..SchedulerConfig::default()
            },
            &costs,
        )
        .expect("strict");
        // Either it found something clearing the raised floor, or nothing could
        // and it fell back — but it must never report a false pass.
        if strict.meets_floor {
            assert!(strict.min_per_client() >= open.min_per_client());
        }
    }

    #[test]
    fn admission_stops_before_it_degrades_the_clients_already_there() {
        let costs = StepCostModel::measured_consumer();
        let config = SchedulerConfig {
            floor_tok_s: 50.0,
            ..SchedulerConfig::default()
        };
        let newcomer = LaneDemand {
            slot: 9,
            acceptance: 0.9,
        };
        // An idle box admits.
        assert!(should_admit(&[], newcomer, &config, &costs));
        // A box already past the floor must refuse rather than degrade further.
        let crowded = lanes(&[0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9]);
        assert!(!should_admit(&crowded, newcomer, &config, &costs));
    }

    #[test]
    fn a_lane_that_loses_under_speculation_switches_itself_off() {
        // Measured: expander-prose accepts 0.219 and speculation makes it
        // SLOWER (0.66x greedy at depth 5). The allocator has to reach depth 0
        // for that lane on its own — per-class policy falling out of measured
        // demand, with no prompt-class special case anywhere in the planner.
        let costs = StepCostModel::measured_consumer();
        let solo_expander = allocate_depths(
            &lanes(&[MEASURED_EXPANDER_ACCEPTANCE]),
            &open_config(),
            &costs,
        )
        .expect("allocation");
        assert_eq!(
            solo_expander.depths,
            vec![0],
            "a lane that loses under speculation must not speculate"
        );

        // And mixed with a healthy chat lane, the chat lane takes the columns.
        let mixed = allocate_depths(
            &lanes(&[MEASURED_CHAT_ACCEPTANCE, MEASURED_EXPANDER_ACCEPTANCE]),
            &open_config(),
            &costs,
        )
        .expect("allocation");
        assert!(mixed.depths[0] > 0, "chat lane should speculate");
        assert_eq!(mixed.depths[1], 0, "expander lane should not");
    }

    #[test]
    fn an_unmeetable_floor_degrades_everyone_evenly() {
        // Once the promise is already broken, chasing aggregate picks winners
        // among identical clients. On measured costs at 4 lanes, max-aggregate
        // prefers [0,0,0,1] over [1,1,1,1] for 0.4% more aggregate and a 1.76x
        // spread between clients doing the exact same thing. Refuse that trade.
        let costs = StepCostModel::measured_consumer();
        let demand = lanes(&[MEASURED_CHAT_ACCEPTANCE; 4]);
        let config = SchedulerConfig {
            floor_tok_s: 50.0,
            ..SchedulerConfig::default()
        };
        let allocation = allocate_depths(&demand, &config, &costs).expect("allocation");
        assert!(
            !allocation.meets_floor,
            "this fixture is meant to exercise the unmeetable-floor path"
        );
        let min = allocation.min_per_client();
        let max = allocation
            .per_client_tok_s
            .iter()
            .copied()
            .fold(0.0f32, f32::max);
        assert!(
            max / min < 1.2,
            "identical clients must degrade together, got {:?}",
            allocation.per_client_tok_s
        );
    }

    #[test]
    fn a_cheaper_draft_forward_buys_more_depth() {
        // The sidecar's whole effect on this lane: it shrinks the draft
        // forward, and the depth economics move with it. Pinning the direction
        // means the recalibration is a number change, not a redesign.
        let demand = lanes(&[0.9, 0.9, 0.9, 0.9]);
        let config = open_config();
        let full_head = StepCostModel::measured_consumer();
        let sidecar = StepCostModel::measured_consumer().with_draft_cost(0.8, 0.1);
        let before = allocate_depths(&demand, &config, &full_head).expect("before");
        let after = allocate_depths(&demand, &config, &sidecar).expect("after");
        let depth_before: usize = before.depths.iter().sum();
        let depth_after: usize = after.depths.iter().sum();
        assert!(
            depth_after >= depth_before,
            "a cheaper draft must never buy LESS depth: {depth_before} -> {depth_after}"
        );
        assert!(after.aggregate_tok_s > before.aggregate_tok_s);
    }

    #[test]
    fn the_solo_rung_is_campaign_grade_speculation_not_a_batched_compromise() {
        // The product requirement, encoded: one client gets the WHOLE column
        // budget spent on speculation — today's single-stream fast path, at the
        // shipped depth. A four-slot server must not quietly cost the solo chat
        // anything, and the only way that regresses is if someone sizes the
        // allocation for the wide rungs.
        assert_eq!(draft_depth_for(1, SOLO_DRAFT_MAX), SOLO_DRAFT_MAX);
        assert!(
            1 * (SOLO_DRAFT_MAX + 1) <= COLUMN_BUDGET,
            "the solo rung must fit the budget it is allowed to spend"
        );
        // And it survives a raised cap unchanged — the solo path is the one
        // thing a cap change must never move.
        assert_eq!(draft_depth_for_budget(1, SOLO_DRAFT_MAX, 16), SOLO_DRAFT_MAX);
    }

    #[test]
    fn columns_move_from_draft_depth_to_lanes_as_clients_join() {
        // The dynamic reallocation the user asked for: idle capacity is spent
        // on depth, and each joining client trades depth for a lane, per step,
        // with no mode flip. Pinned at the shipped allocation.
        //
        // This is the affordability CEILING, not the chosen depth — the
        // allocator narrows further when measurement says a shallower draft
        // scores better, which at 2 lanes on the measured curve it does.
        let rungs: Vec<usize> = [1usize, 2, 3, 4]
            .iter()
            .map(|&w| draft_depth_for(w, SOLO_DRAFT_MAX))
            .collect();
        assert_eq!(rungs, vec![3, 3, 1, 1], "cap-8 affordability ladder");
        // Depth is monotonically non-increasing in width: joining a client can
        // never somehow buy the others MORE speculation.
        for pair in rungs.windows(2) {
            assert!(pair[0] >= pair[1], "ladder must not rise with width");
        }
        // Every rung spends what it is allowed and no more.
        for (index, &k) in rungs.iter().enumerate() {
            let width = index + 1;
            assert!(width * (k + 1) <= COLUMN_BUDGET);
        }
        // Under a raised cap the wide rungs get their depth back; this is the
        // whole and only benefit of raising it.
        let raised: Vec<usize> = [1usize, 2, 3, 4]
            .iter()
            .map(|&w| draft_depth_for_budget(w, SOLO_DRAFT_MAX, 16))
            .collect();
        assert_eq!(raised, vec![3, 3, 3, 3], "cap-16 affordability ladder");
    }

    #[test]
    fn the_allocation_ceiling_narrows_the_ladder_and_is_not_the_solo_optimum() {
        // The trap this guards: `draft_max` is how many draft tokens the
        // slot's recurrent rows were SIZED for, not the depth that happens to
        // be best when running solo. Configure it to the solo optimum and the
        // wider rungs get silently clipped, with no error anywhere.
        //
        // At a 16-column budget 4 slots can afford depth 3...
        assert_eq!(draft_depth_for_budget(4, 8, 16), 3);
        // ...but an allocation sized for the solo optimum caps it at 2, and
        // nothing reports that the extra depth was unavailable.
        assert_eq!(draft_depth_for_budget(4, 2, 16), 2);
    }

    #[test]
    fn a_raised_budget_changes_only_the_rungs_above_eight_columns() {
        // Measured: widths <= 8 columns are point-for-point identical at both
        // caps, so raising the cap cannot move the shipped solo path. Every
        // rung that already fit in 8 columns must be unchanged.
        for width in [1usize, 2, 3, 4, 8] {
            let at8 = draft_depth_for_budget(width, 8, 8);
            let at16 = draft_depth_for_budget(width, 8, 16);
            if width * (at8 + 1) <= 8 && width * (at16 + 1) <= 8 {
                assert_eq!(at8, at16, "rung for width {width} moved without needing to");
            }
            assert!(width * (at8 + 1) <= 8);
            assert!(width * (at16 + 1) <= 16);
        }
        // The one rung a raised cap actually buys, and the reason the cap
        // raise is argued for at all.
        assert_eq!(draft_depth_for_budget(4, 8, 8), 1);
        assert_eq!(draft_depth_for_budget(4, 8, 16), 3);
    }

    #[test]
    fn batch_widths_pad_up_and_keep_solo_exact() {
        assert_eq!(pad_batch_width(1), 1, "a solo client must get the solo graph");
        assert_eq!(pad_batch_width(2), 2);
        assert_eq!(pad_batch_width(3), 4);
        assert_eq!(pad_batch_width(4), 4);
    }

    fn table() -> SlotTable {
        SlotTable::new(4, 100, 1, 2).expect("table")
    }

    #[test]
    fn slot_bases_partition_both_arenas() {
        let table = SlotTable::new(4, 100, 3, 2).expect("table");
        assert_eq!(table.attention_arena_rows(), 400);
        assert_eq!(table.state_arena_rows(), 12);
        for index in 0..4 {
            let slot = table.slot(index).expect("slot");
            assert_eq!(slot.kv_base(), index * 100);
            assert_eq!(slot.state_base(), index * 3);
        }
        // Slot 0 is the solo lane, and its bases are the ones a
        // single-sequence session uses today.
        assert_eq!(table.slot(0).expect("slot").kv_base(), 0);
        assert_eq!(table.slot(0).expect("slot").state_base(), 0);
    }

    #[test]
    fn admission_takes_the_lowest_slot_so_solo_lands_on_slot_zero() {
        let mut table = table();
        assert_eq!(table.admit(), Some(0));
        assert_eq!(table.admit(), Some(1));
        table.retire(0).expect("retire");
        // Slot 0 frees and is reclaimed first, so one client is always on the
        // zero-base lane.
        assert_eq!(table.admit(), Some(0));
        assert_eq!(table.admit(), Some(2));
        assert_eq!(table.admit(), Some(3));
        assert_eq!(table.admit(), None, "a full table must refuse, not overflow");
    }

    #[test]
    fn an_idle_table_plans_nothing() {
        let table = table();
        assert!(table.plan_step().is_none());
        assert_eq!(table.attention_key_count(), 0);
    }

    #[test]
    fn a_prefilling_slot_does_not_join_the_decode_batch() {
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 10).expect("advance");
        // Still Prefilling — a prefill chunk rides its own step.
        assert!(table.plan_step().is_none());
        table.begin_decoding(0).expect("decode");
        assert!(table.plan_step().is_some());
    }

    #[test]
    fn one_active_slot_plans_exactly_todays_step() {
        // The whole dynamic-degradation promise in one assertion: with one
        // client the step is width 1, full draft depth, and a key count equal
        // to that slot's own fill — indistinguishable from single-stream.
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 10).expect("advance");
        table.begin_decoding(0).expect("decode");

        let plan = table.plan_step().expect("plan");
        assert_eq!(plan.width, 1);
        assert_eq!(plan.draft_depth, 2);
        assert_eq!(plan.attention_key_count, 11);
        assert_eq!(
            plan.slots,
            vec![SlotStep {
                slot: 0,
                write_row: 10,
                key_lower_bound: 0,
                position: 10,
                rope_pos: 10,
                state_row: 0,
            }]
        );
    }

    #[test]
    fn idle_slots_cost_nothing_in_a_planned_step() {
        // Three slots exist and hold history; only one is decoding. The step
        // must be width 1, and the key count must ignore the parked slots
        // entirely rather than spanning their regions.
        let mut table = table();
        for _ in 0..3 {
            table.admit().expect("admit");
        }
        table.advance(0, 5).expect("advance");
        table.advance(1, 40).expect("advance");
        table.advance(2, 60).expect("advance");
        for index in 0..3 {
            table.begin_decoding(index).expect("decode");
        }
        assert_eq!(table.plan_step().expect("plan").width, 3);

        table.retire(1).expect("retire");
        table.retire(2).expect("retire");
        let plan = table.plan_step().expect("plan");
        assert_eq!(plan.width, 1, "retired slots must not widen the step");
        assert_eq!(plan.draft_depth, 2, "and their columns come back as depth");
        assert_eq!(
            plan.attention_key_count, 6,
            "a retired slot's rows must not be swept"
        );
    }

    #[test]
    fn a_step_spans_every_active_slot_and_the_rows_it_writes() {
        let mut table = table();
        for _ in 0..2 {
            table.admit().expect("admit");
        }
        table.advance(0, 5).expect("advance");
        table.advance(1, 30).expect("advance");
        table.begin_decoding(0).expect("decode");
        table.begin_decoding(1).expect("decode");

        let plan = table.plan_step().expect("plan");
        assert_eq!(plan.width, 2);
        assert_eq!(plan.draft_depth, 2);
        assert_eq!(plan.columns(), 6);
        assert!(plan.columns() <= COLUMN_BUDGET);
        // Slot 1 writes absolute row 130, so the span must reach 131 even
        // though the highest OCCUPIED row is 129.
        assert_eq!(plan.attention_key_count, 131);
        assert_eq!(
            plan.slots,
            vec![
                SlotStep {
                    slot: 0,
                    write_row: 5,
                    key_lower_bound: 0,
                    position: 5,
                    rope_pos: 5,
                    state_row: 0,
                },
                SlotStep {
                    slot: 1,
                    write_row: 130,
                    key_lower_bound: 100,
                    position: 30,
                    rope_pos: 30,
                    state_row: 1,
                },
            ]
        );
    }

    #[test]
    fn three_active_slots_run_three_wide() {
        let mut table = table();
        for _ in 0..3 {
            table.admit().expect("admit");
        }
        for index in 0..3 {
            table.advance(index, 7).expect("advance");
            table.begin_decoding(index).expect("decode");
        }
        let plan = table.plan_step().expect("plan");
        assert_eq!(plan.slots.len(), 3);
        assert_eq!(plan.width, 3, "every column is live");
        assert_eq!(plan.draft_depth, 1);
        assert_eq!(plan.columns(), 6);
        assert!(plan.columns() <= COLUMN_BUDGET);
    }

    #[test]
    fn slot_lower_bounds_never_reach_into_another_slot() {
        let mut table = table();
        for _ in 0..4 {
            table.admit().expect("admit");
        }
        for index in 0..4 {
            table.advance(index, 20 + index).expect("advance");
            table.begin_decoding(index).expect("decode");
        }
        let plan = table.plan_step().expect("plan");
        for step in &plan.slots {
            let base = table.slot(step.slot).expect("slot").kv_base();
            assert_eq!(step.key_lower_bound, base);
            assert!(step.write_row >= base);
            assert!(
                step.write_row < base + 100,
                "slot {} wrote outside its region",
                step.slot
            );
        }
    }

    #[test]
    fn a_solo_plan_builds_todays_single_sequence_layout() {
        // End of the byte-identity chain: a solo client on slot 0 must produce
        // a layout indistinguishable from single-sequence decode, INCLUDING an
        // empty lower-bound vector so the mask takes its single-sequence path.
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 12).expect("advance");
        table.begin_decoding(0).expect("decode");

        let layout = table
            .plan_step()
            .expect("plan")
            .to_batch_layout()
            .expect("layout");
        assert_eq!(layout.positions, vec![12]);
        assert_eq!(layout.attention_write_indices, vec![12]);
        assert_eq!(
            layout.attention_write_indices, layout.positions,
            "on slot 0 the write row IS the position"
        );
        assert!(
            layout.attention_key_lower_bounds.is_empty(),
            "an all-zero bound list must stay empty, not become zeros"
        );
        assert!(layout.attention_key_lower_bounds().is_none());
        assert_eq!(layout.recurrent_state_rows, vec![0]);
        assert_eq!(layout.output_ids, vec![0]);
        assert_eq!(layout.attention_key_count, 13);
    }

    #[test]
    fn a_batched_plan_keeps_rope_within_slot_and_writes_absolute() {
        // The distinction the whole layout rests on: positions are within-slot
        // (they drive RoPE), write rows are absolute arena rows.
        let mut table = SlotTable::new(4, 100, 3, 2).expect("table");
        for _ in 0..2 {
            table.admit().expect("admit");
        }
        table.advance(0, 4).expect("advance");
        table.advance(1, 9).expect("advance");
        table.begin_decoding(0).expect("decode");
        table.begin_decoding(1).expect("decode");

        let layout = table
            .plan_step()
            .expect("plan")
            .to_batch_layout()
            .expect("layout");
        assert_eq!(layout.positions, vec![4, 9], "RoPE stays within the slot");
        assert_eq!(
            layout.attention_write_indices,
            vec![4, 109],
            "cache writes are absolute"
        );
        assert_eq!(layout.attention_key_lower_bounds, vec![0, 100]);
        assert_eq!(
            layout.recurrent_state_rows,
            vec![0, 3],
            "each slot reads its own recurrent block"
        );
        assert_eq!(
            layout.output_ids,
            vec![0, 1],
            "one logit row per slot, in plan order"
        );
        layout.validate().expect("batched layout is valid");
    }

    #[test]
    fn a_text_only_batch_carries_no_rope_override() {
        // The property the chat lanes rest on: with nothing but text in the
        // table the layout must be the one that existed before image spans
        // did, override field and all. `None` here is not a nicety — the
        // graph broadcasts `positions` in that case, and a four-plane vector
        // is a DIFFERENT encoding, so emitting one unconditionally would
        // change every chat lane's bytes for no reason.
        let mut table = table();
        for _ in 0..2 {
            table.admit().expect("admit");
        }
        table.advance(0, 5).expect("advance");
        table.advance(1, 30).expect("advance");
        table.begin_decoding(0).expect("decode");
        table.begin_decoding(1).expect("decode");
        let layout = table
            .plan_step()
            .expect("plan")
            .to_batch_layout()
            .expect("layout");
        assert!(
            layout.rope_positions.is_none(),
            "a text-only batch must rope from `positions`"
        );
    }

    #[test]
    fn an_image_span_parts_the_rope_cursor_from_the_fill() {
        // A page is thousands of cache rows and a few dozen rope positions.
        // Both counters have to move, by different amounts, or the answer
        // ropes off the end of the page it is reading.
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 7).expect("prefix");
        // An 8x9 grid: 72 rows, 9 positions.
        table.advance_image_span(0, 8 * 9, 9).expect("image");
        table.advance(0, 4).expect("suffix");
        let slot = table.slot(0).expect("slot");
        assert_eq!(slot.fill(), 7 + 72 + 4);
        assert_eq!(slot.rope_pos_next(), 7 + 9 + 4);
    }

    #[test]
    fn a_lane_that_read_an_image_ropes_below_its_fill_and_its_neighbour_does_not() {
        // The batch's whole job: two lanes at different rope offsets in one
        // step. Lane 0 has read a page and ropes far below its within-slot
        // index; lane 1 is pure text and ropes at it. One override vector
        // carries both, section-major over the batch.
        let mut table = table();
        for _ in 0..2 {
            table.admit().expect("admit");
        }
        table.advance(0, 3).expect("prefix");
        table.advance_image_span(0, 40, 8).expect("image");
        table.advance(1, 6).expect("text lane");
        table.begin_decoding(0).expect("decode");
        table.begin_decoding(1).expect("decode");

        let plan = table.plan_step().expect("plan");
        assert_eq!(plan.slots[0].position, 43, "lane 0 writes row 43 of its slot");
        assert_eq!(plan.slots[0].rope_pos, 11, "but ropes at 3 + 8");
        assert_eq!(plan.slots[1].position, 6);
        assert_eq!(plan.slots[1].rope_pos, 6, "the text lane is unchanged");

        let layout = plan.to_batch_layout().expect("layout");
        // Cache writes and the mask still follow `positions`; only rope moves.
        assert_eq!(layout.positions, vec![43, 6]);
        assert_eq!(layout.attention_write_indices, vec![43, 106]);
        let planes = layout.rope_positions.expect("an image lane needs an override");
        assert_eq!(planes.len(), 2 * MROPE_COMPONENTS);
        // Section-major: [t0 t1][h0 h1][w0 w1][unused].
        assert_eq!(planes, vec![11, 6, 11, 6, 11, 6, 0, 0]);
    }

    #[test]
    fn an_image_span_cannot_overrun_a_slot() {
        let mut table = table();
        table.admit().expect("admit");
        assert!(
            table.advance_image_span(0, 1000, 8).is_err(),
            "a page that does not fit the lane must be refused, not truncated"
        );
    }

    #[test]
    fn a_plan_that_outruns_its_key_span_is_refused() {
        // A layout whose write row sits outside the mask would attend to
        // nothing, which reads as a plausible-looking zero rather than an
        // error, so it has to be caught here.
        let plan = StepPlan {
            slots: vec![SlotStep {
                slot: 0,
                write_row: 40,
                key_lower_bound: 0,
                position: 40,
            rope_pos: 40,
            state_row: 0,
            }],
            width: 1,
            draft_depth: 0,
            attention_key_count: 8,
        };
        assert!(plan.to_batch_layout().is_err());
    }

    #[test]
    fn an_empty_plan_cannot_become_a_layout() {
        let plan = StepPlan {
            slots: Vec::new(),
            width: 1,
            draft_depth: 0,
            attention_key_count: 8,
        };
        assert!(plan.to_batch_layout().is_err());
    }

    #[test]
    fn a_slot_cannot_be_filled_past_its_capacity() {
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 100).expect("fill to capacity");
        assert_eq!(table.slot(0).expect("slot").remaining_context(), 0);
        assert!(
            table.advance(0, 1).is_err(),
            "overrunning a slot would corrupt its neighbour's rows"
        );
    }

    /// A handover must never kill the turn over the draft head's bookkeeping.
    ///
    /// The solo path advances the session's own draft-head fill with no idea
    /// which slot it occupies, so when a slot changes hands the number it
    /// carries across belongs to the PREVIOUS conversation. On the 32 GB card that
    /// surfaced as `draft head at 8366 tokens, ahead of the model's 1024` and
    /// reached the player as a raw gguf-layer error on every ~20k prompt.
    #[test]
    fn a_stale_draft_head_fill_restarts_instead_of_failing_the_turn() {
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 10).expect("the new occupant's prefill");

        // The previous occupant left the session's draft head far ahead.
        table
            .adopt_state(0, 0, 8366)
            .expect("a handover may not fail over an optimisation's bookkeeping");
        assert_eq!(
            table.slot(0).expect("slot").mtp_filled(),
            0,
            "ZERO, not the model's fill: rows below it hold the previous \
             occupant's tokens too, and conditioning the drafter on someone \
             else's conversation is the bug this is avoiding"
        );

        // A fill the slot can actually justify is carried across untouched.
        table.adopt_state(0, 0, 7).expect("adopt");
        assert_eq!(table.slot(0).expect("slot").mtp_filled(), 7);
    }

    /// The other half of the guard is unchanged: a resume offset outside the
    /// slot's own block would read a NEIGHBOUR's recurrent state, and that
    /// really is fatal — it changes what the model computes, where a wrong
    /// draft fill only changes how often a proposal survives.
    #[test]
    fn a_resume_offset_from_another_slots_block_is_still_refused() {
        let mut table = table();
        table.admit().expect("admit");
        table.advance(0, 10).expect("prefill");
        assert!(table.adopt_state(0, usize::MAX, 0).is_err());
    }

    #[test]
    fn out_of_range_slots_are_refused() {
        let mut table = table();
        assert!(table.retire(9).is_err());
        assert!(table.advance(9, 1).is_err());
        assert!(table.begin_decoding(9).is_err());
        assert!(table.slot(9).is_none());
    }

    #[test]
    fn an_idle_slot_cannot_be_told_to_decode() {
        let mut table = table();
        assert!(
            table.begin_decoding(0).is_err(),
            "decoding an unclaimed slot would emit tokens for no job"
        );
    }

    #[test]
    fn degenerate_tables_are_refused() {
        assert!(SlotTable::new(0, 100, 1, 2).is_err());
        assert!(SlotTable::new(4, 0, 1, 2).is_err());
        assert!(SlotTable::new(4, 100, 0, 2).is_err());
        assert!(SlotTable::new_pooled(0, 100, 3).is_err());
        assert!(SlotTable::new_pooled(4, 0, 3).is_err());
    }

    #[test]
    fn batch_widths_widen_to_sixteen_with_exact_solo_width() {
        assert_eq!(BATCH_WIDTHS, [1, 2, 4, 8, 16]);
        assert_eq!(BATCH_WIDTHS[0], 1, "solo must always stay first and exact");
        for (active, padded) in [
            (1, 1),
            (2, 2),
            (3, 4),
            (4, 4),
            (5, 8),
            (6, 8),
            (8, 8),
            (9, 16),
            (12, 16),
            (16, 16),
            (20, 16),
        ] {
            assert_eq!(pad_batch_width(active), padded, "active={active}");
        }
    }

    #[test]
    fn moe_column_budget_scales_smoothly_across_sixteen_slots_without_clipping_solo() {
        assert_eq!(COLUMN_BUDGET, 8);
        assert_eq!(MOE_COLUMN_BUDGET, 16);
        let dense_cfg = SchedulerConfig::default();
        let moe_cfg = SchedulerConfig::for_moe();
        assert_eq!(dense_cfg.column_budget, 8);
        assert_eq!(moe_cfg.column_budget, 16);

        let ladder: Vec<usize> = BATCH_WIDTHS
            .iter()
            .map(|&w| draft_depth_for_budget(w, SOLO_DRAFT_MAX, moe_cfg.column_budget))
            .collect();
        assert_eq!(ladder, vec![3, 3, 3, 1, 0]);
        for pair in ladder.windows(2) {
            assert!(pair[0] >= pair[1], "MoE ladder must be non-increasing");
        }
        for (&w, &d) in BATCH_WIDTHS.iter().zip(&ladder) {
            assert!(w * (d + 1) <= moe_cfg.column_budget);
        }

        // Solo on 1 of 16 pooled slots produces the exact single-sequence layout.
        let mut table = SlotTable::new_pooled(16, 4096, SOLO_DRAFT_MAX)
            .expect("pooled table")
            .with_column_budget(MOE_COLUMN_BUDGET);
        assert_eq!(table.column_budget(), 16);
        assert_eq!(table.admit(), Some(0));
        table.advance(0, 64).expect("advance");
        table.begin_decoding(0).expect("decode");
        let plan = table.plan_step().expect("solo plan");
        assert_eq!(plan.width, 1);
        assert_eq!(plan.draft_depth, SOLO_DRAFT_MAX);
        assert_eq!(plan.attention_key_count, 65);
        let layout = plan.to_batch_layout().expect("solo layout");
        assert_eq!(layout.positions, vec![64]);
        assert_eq!(layout.attention_write_indices, vec![64]);
        assert!(layout.attention_key_lower_bounds.is_empty());
        assert_eq!(layout.recurrent_state_rows, vec![0]);

        // All 16 slots active: width 16, depth 0, 16 columns.
        for _ in 1..16 {
            let slot = table.admit().expect("admit");
            table.advance(slot, 32).expect("advance");
            table.begin_decoding(slot).expect("decode");
        }
        let wide = table.plan_step().expect("wide plan");
        assert_eq!(wide.width, 16);
        assert_eq!(wide.draft_depth, 0);
        assert_eq!(wide.columns(), 16);
    }

    #[test]
    fn calibrated_qwen4_moe_cost_model_selects_optimal_depths_across_widths() {
        let ws = StepCostModel::for_device_and_model("NVIDIA RTX PRO Test Workstation", true);
        let cons = StepCostModel::for_device_and_model("NVIDIA GeForce Test Card", true);
        assert_eq!(ws.calibration(), "qwen4-moe-workstation");
        assert_eq!(cons.calibration(), "qwen4-moe-consumer");
        // Dense selection stays unchanged.
        assert_eq!(
            StepCostModel::for_device_and_model("NVIDIA RTX PRO Test Workstation", false)
                .calibration(),
            "workstation"
        );
        assert_eq!(
            StepCostModel::for_device_and_model("NVIDIA GeForce Test Card", false).calibration(),
            "consumer"
        );

        // Physical monotonicity: verify >= plain step for all 1..=16 columns,
        // and restricted draft head is strictly cheaper than full draft head.
        for model in [&ws, &cons] {
            for c in 1..=16usize {
                let plain = model.step_ms(c).expect("plain step_ms");
                let verify = model.verify_ms(c);
                assert!(
                    verify >= plain,
                    "{}: verify_ms({c})={verify} < step_ms({c})={plain}",
                    model.calibration()
                );
            }
            let restricted = model.clone().with_restricted_draft_head();
            assert!(restricted.draft_forward_ms(1) < model.draft_forward_ms(1));
            assert!(restricted.draft_forward_ms(4) < model.draft_forward_ms(4));
        }

        // Workstation Qwen4 MoE ladder at warm chat acceptance:
        // width 1..=2 -> depth 3, width 4..=8 -> depth 1, width 16 -> depth 0.
        let moe_cfg = SchedulerConfig::for_moe();
        let depths: Vec<usize> = BATCH_WIDTHS
            .iter()
            .map(|&w| batched_draft_depth(w, SOLO_DRAFT_MAX, MEASURED_CHAT_ACCEPTANCE, &moe_cfg, &ws))
            .collect();
        assert_eq!(depths, vec![3, 3, 1, 1, 0]);

        // Expander prose drops cleanly to depth 0 across all widths.
        for &w in &BATCH_WIDTHS {
            assert_eq!(
                batched_draft_depth(w, SOLO_DRAFT_MAX, MEASURED_EXPANDER_ACCEPTANCE, &moe_cfg, &ws),
                0
            );
        }
        // Conservative batched chat acceptance never overspends MOE_COLUMN_BUDGET.
        for &w in &BATCH_WIDTHS {
            let d = batched_draft_depth(w, SOLO_DRAFT_MAX, BATCHED_CHAT_ACCEPTANCE, &moe_cfg, &ws);
            assert!(w * (d + 1) <= MOE_COLUMN_BUDGET);
        }
    }

    #[test]
    fn pooled_checkpoint_bank_allocates_n_slots_plus_four_and_protects_concurrent_slots() {
        // 16 slots + 4 pooled rollback rows = 20 rows (vs 80 static rows).
        assert_eq!(pooled_state_arena_rows(16, SOLO_DRAFT_MAX), 20);
        assert_eq!(pooled_state_arena_rows(16, 0), 16);
        assert_eq!(pooled_state_arena_rows(1, SOLO_DRAFT_MAX), 5);

        let mut table = SlotTable::new_pooled(16, 2048, SOLO_DRAFT_MAX)
            .expect("pooled table")
            .with_column_budget(MOE_COLUMN_BUDGET);
        assert!(table.is_pooled());
        assert_eq!(table.state_arena_rows(), 20);

        // Admit all 16 slots and park 1..16 so slot 0 runs solo alongside 15 parked slots.
        for i in 0..16 {
            table.admit_at(i).expect("admit slot");
            table.advance(i, 16).expect("advance");
            if i == 0 {
                table.begin_decoding(i).expect("decode 0");
            } else {
                table.park(i).expect("park");
            }
        }
        {
            let bank = table.checkpoint_bank().expect("bank");
            assert_eq!(bank.pinned_rows(), 16);
            assert_eq!(bank.free_rows(), 4);
            assert_eq!(bank.checked_out_rows(), 0);
        }

        // Solo slot 0 STILL gets full SOLO_DRAFT_MAX = 3 with non-destructive rollback!
        let plan = table.plan_step().expect("solo plan");
        assert_eq!(plan.width, 1);
        assert_eq!(plan.draft_depth, 3);
        let lease = table
            .checkout_checkpoints(&[0], 3)
            .expect("checkout")
            .expect("pooled lease");
        assert!(!lease.reuses_resume_row, "solo rollback must be non-destructive");
        assert_eq!(lease.resume_rows, vec![0]);
        assert_eq!(lease.write_rows[0].len(), 4);
        // None of the checked-out rows may alias any parked slot's row (1..16) or slot 0's resume row (0).
        for &row in &lease.write_rows[0] {
            assert!(row >= 16 && row < 20, "unexpected solo checkpoint row {row}");
        }
        // Rollback frees all 4 rows cleanly while preserving slot 0 on row 0.
        table.rollback_checkpoints(lease);
        assert_eq!(table.slot(0).expect("slot 0").live_state_row(), 0);
        assert_eq!(table.checkpoint_bank().expect("bank").free_rows(), 4);

        // Commit rotates slot 0 onto write_rows[0][2] and returns row 0 + other 3 to free pool.
        let lease = table
            .checkout_checkpoints(&[0], 3)
            .expect("checkout")
            .expect("pooled lease");
        let expected_winner = lease.write_rows[0][2];
        let packed = pooled_checkpointed_state_rows(&lease.resume_rows, &lease.write_rows, 4)
            .expect("packed");
        assert_eq!(packed.len(), 1 + 4);
        assert_eq!(packed[0], 0);
        assert_eq!(packed[3], expected_winner as i32);
        let winners = table.commit_checkpoints(lease, &[2]).expect("commit");
        assert_eq!(winners, vec![expected_winner]);
        assert_eq!(table.slot(0).expect("slot 0").live_state_row(), expected_winner);
        assert_eq!(table.checkpoint_bank().expect("bank").free_rows(), 4);
        assert_eq!(table.checkpoint_bank().expect("bank").pinned_rows(), 16);

        // Adopting another slot's pinned row is refused.
        let slot1_row = table.slot(1).expect("slot 1").live_state_row();
        assert!(table.adopt_state(0, slot1_row, 0).is_err());

        // Resume slots 1, 2, 3 (4 active + 12 parked -> 4 free rows -> depth 1 in-place checkpoint 0).
        for s in 1..4 {
            table.resume(s).expect("resume");
            table.begin_decoding(s).expect("decode");
        }
        let plan4 = table.plan_step().expect("4-wide plan");
        assert_eq!(plan4.width, 4);
        assert_eq!(plan4.draft_depth, 1);
        let lease4 = table
            .checkout_checkpoints(&[0, 1, 2, 3], 1)
            .expect("checkout 4")
            .expect("lease 4");
        assert!(lease4.reuses_resume_row);
        // Verify checkpoint-plane packing: [resume_0..3, w[0][0], w[1][0], w[2][0], w[3][0], w[0][1]..w[3][1]]
        let packed4 = pooled_checkpointed_state_rows(&lease4.resume_rows, &lease4.write_rows, 2)
            .expect("packed 4");
        assert_eq!(packed4.len(), 4 + 8);
        assert_eq!(packed4[4], lease4.write_rows[0][0] as i32);
        assert_eq!(packed4[5], lease4.write_rows[1][0] as i32);
        assert_eq!(packed4[8], lease4.write_rows[0][1] as i32);
        assert_eq!(packed4[11], lease4.write_rows[3][1] as i32);
        let mut all_written: Vec<usize> = lease4.write_rows.iter().flatten().copied().collect();
        let count_before = all_written.len();
        all_written.sort_unstable();
        all_written.dedup();
        assert_eq!(all_written.len(), count_before, "all verify write rows must be distinct");
        // No parked slot (4..16) row is touched.
        for parked_idx in 4..16 {
            let parked_row = table.slot(parked_idx).expect("parked").live_state_row();
            assert!(!all_written.contains(&parked_row), "parked slot {parked_idx} row clobbered");
        }
        table.commit_checkpoints(lease4, &[0, 1, 0, 1]).expect("commit 4");
        assert_eq!(table.checkpoint_bank().expect("bank").free_rows(), 4);

        // Retire slots 8..16 (8 idle unparked slots free 8 more rows -> 12 free rows total).
        for s in 8..16 {
            table.retire(s).expect("retire");
        }
        for s in 4..8 {
            table.resume(s).expect("resume");
            table.begin_decoding(s).expect("decode");
        }
        let plan8 = table.plan_step().expect("8-wide plan");
        assert_eq!(plan8.width, 8);
        assert_eq!(plan8.draft_depth, 1, "8 active + 8 idle unparked affords depth 1");
    }

    #[test]
    fn prefill_kv_window_slices_slot_local_range_and_refuses_cross_slot_bleed() {
        let per_slot = 65_536;
        let arena = 16 * per_slot;
        // Slot 0 and slot 15 prefilling 512 tokens get identical bucketed key counts (512),
        // NOT `15 * 65536 + 512`.
        let w0 = prefill_kv_window(0, 0, 512, per_slot, arena, 256).expect("slot 0");
        let w15 = prefill_kv_window(15 * per_slot, 0, 512, per_slot, arena, 256).expect("slot 15");
        assert_eq!(w0.kv_offset, 0);
        assert_eq!(w0.kv_len, 512);
        assert_eq!(w0.bucketed_key_count, 512);
        assert_eq!(w15.kv_offset, 15 * per_slot);
        assert_eq!(w15.kv_len, 512);
        assert_eq!(w15.bucketed_key_count, 512);

        // Near-capacity chunk stays bounded by per_slot_context.
        let near_end = prefill_kv_window(3 * per_slot, per_slot - 100, 100, per_slot, arena, 256)
            .expect("near end");
        assert_eq!(near_end.kv_offset, 3 * per_slot);
        assert_eq!(near_end.kv_len, per_slot);
        assert_eq!(near_end.bucketed_key_count, per_slot);

        // Crossing into the next slot's region is refused.
        assert!(prefill_kv_window(3 * per_slot, per_slot - 10, 11, per_slot, arena, 256).is_err());
        assert!(prefill_kv_window(16 * per_slot, 0, 1, per_slot, arena, 256).is_err());
        assert!(prefill_kv_window(0, 0, 0, per_slot, arena, 256).is_err());
    }

    #[test]
    fn shared_prefix_cache_lifecycle_sharing_and_pin_protected_eviction() {
        let mut recurrent = BTreeMap::new();
        recurrent.insert(0, (vec![1u8; 64], vec![2u8; 256]));
        recurrent.insert(1, (vec![3u8; 64], vec![4u8; 256]));

        let snap_a = SharedPrefixSnapshot::new(
            "repo-v1",
            vec![10, 20, 30, 40],
            4,
            0,
            Some(0),
            recurrent.clone(),
            None,
            None,
        )
        .expect("zero-copy snapshot");
        assert!(snap_a.is_zero_copy_kv());
        assert_eq!(snap_a.recurrent_bytes(), 2 * (64 + 256));
        assert_eq!(snap_a.attention_kv_bytes(), 0);
        assert_eq!(snap_a.matches_prompt(&[10, 20, 30, 40, 99]), Some(&[99][..]));
        assert_eq!(snap_a.matches_prompt(&[10, 20, 30, 40]), None);
        assert_eq!(snap_a.matches_prompt(&[10, 20, 99, 40, 50]), None);

        let snap_b = SharedPrefixSnapshot::new(
            "repo-v2",
            vec![10, 20, 30, 40, 50, 60],
            6,
            1024,
            Some(1),
            recurrent,
            None,
            None,
        )
        .expect("second snapshot");

        let mut cache = SharedPrefixCache::new();
        cache.register(snap_a.to_cache_entry()).expect("register a");
        cache.register(snap_b.to_cache_entry()).expect("register b");
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_kv_rows(), 10);

        // Overlapping KV range or duplicate id is rejected.
        let overlap = SharedPrefixEntry::new("overlap", vec![1, 2], 2, 2, None);
        assert!(cache.register(overlap).is_err());
        assert!(cache.register(snap_a.to_cache_entry()).is_err());

        // Longest-prefix match picks repo-v2 (6 tokens) over repo-v1 (4 tokens).
        let matched = cache
            .find_longest_match(&[10, 20, 30, 40, 50, 60, 77])
            .expect("match");
        assert_eq!(matched.prefix_id, "repo-v2");

        // Share repo-v1 across 16 concurrent slots.
        for slot in 0..16 {
            let att = cache.attach_slot("repo-v1", slot).expect("attach");
            assert_eq!(att.kv_offset, 0);
            assert_eq!(att.kv_len, 4);
        }
        assert_eq!(cache.ref_count("repo-v1"), 16);
        assert_eq!(cache.ref_count("repo-v2"), 0);

        // Pinned prefix cannot be evicted; LRU evicts unpinned repo-v2 first.
        assert!(cache.evict("repo-v1").is_err());
        let lru = cache.evict_lru().expect("evict unpinned lru");
        assert_eq!(lru.prefix_id, "repo-v2");
        assert!(cache.evict_lru().is_none(), "only pinned prefix remains");

        // Detach all 16 slots -> eviction now succeeds cleanly.
        for slot in 0..16 {
            assert_eq!(cache.detach_slot(slot).as_deref(), Some("repo-v1"));
        }
        assert_eq!(cache.ref_count("repo-v1"), 0);
        let evicted = cache.evict("repo-v1").expect("evict after detach");
        assert_eq!(evicted.prefix_id, "repo-v1");
        assert!(cache.is_empty());
    }
}
