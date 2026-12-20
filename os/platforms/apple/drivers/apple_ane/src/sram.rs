//! SRAM planning for one sequence tile of an FP16 feed-forward layer.
//! The mock keeps both weight tiles resident and applies GELU in place.

use crate::layout::{Element, LayoutError, TensorLayout, ROW_ALIGNMENT};
use core::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SramBudget {
    pub bytes: usize,
    /// Persistent reservations, including DMA staging and caller scratch.
    pub reserved_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    Layout(LayoutError),
    InsufficientSram,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfnTile {
    pub channels: usize,
    pub hidden: usize,
    pub sequence: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveBytes {
    /// Two weight matrices, input, hidden activation and output.
    pub projection_subtotal: usize,
    /// Also includes the up bias and any partial down-projection accumulator.
    pub projection: usize,
    /// Bias and residual can reuse the released weights and hidden activation.
    pub finish: usize,
}

impl FfnTile {
    pub fn live_bytes(self, hidden_tile: usize) -> Result<LiveBytes, LayoutError> {
        if hidden_tile == 0 || hidden_tile > self.hidden {
            return Err(LayoutError::InvalidGeometry);
        }
        let matrix = |rows, cols, element| {
            TensorLayout::new([1, rows, 1, cols], 1, element).map(|layout| layout.byte_len())
        };
        let sum = |sizes: &[usize]| {
            sizes.iter().copied().try_fold(0usize, usize::checked_add).ok_or(LayoutError::Overflow)
        };
        let c = self.channels;
        let io = matrix(c, self.sequence, Element::Fp16)?;
        let projection_subtotal = sum(&[
            matrix(hidden_tile, c, Element::Fp16)?,
            matrix(c, hidden_tile, Element::Fp16)?,
            io, matrix(hidden_tile, self.sequence, Element::Fp16)?, io,
        ])?;
        // A split stages each partial in the output buffer and keeps an FP32 sum
        // until the final add. Stage the residual only after the last projection.
        let accumulator = if hidden_tile < self.hidden {
            matrix(c, self.sequence, Element::Fp32)?
        } else {
            0
        };
        Ok(LiveBytes {
            projection_subtotal,
            projection: sum(&[projection_subtotal, matrix(1, hidden_tile, Element::Fp16)?, accumulator])?,
            finish: sum(&[io, io, matrix(1, c, Element::Fp16)?, accumulator])?,
        })
    }

    /// Try the direct path separately because splitting adds an accumulator.
    /// Split footprints are monotonic, so finding the widest fit costs O(log hidden).
    pub fn plan(self, budget: SramBudget) -> Result<FfnPlan, PlanError> {
        let reserved = budget.reserved_bytes.checked_next_multiple_of(ROW_ALIGNMENT)
            .ok_or(PlanError::Layout(LayoutError::Overflow))?;
        let peak = |width| {
            let live = self.live_bytes(width).map_err(PlanError::Layout)?;
            reserved.checked_add(live.projection.max(live.finish))
                .ok_or(PlanError::Layout(LayoutError::Overflow))
        };
        let hidden = self.hidden;
        let direct = peak(hidden)?;
        if direct <= budget.bytes {
            return Ok(FfnPlan { hidden, width: hidden, peak_bytes: direct });
        }
        let (mut width, mut end) = (0, hidden);
        while end - width > 1 {
            let mid = width + (end - width) / 2;
            if peak(mid)? <= budget.bytes {
                width = mid;
            } else {
                end = mid;
            }
        }
        if width == 0 {
            return Err(PlanError::InsufficientSram);
        }
        Ok(FfnPlan { hidden, width, peak_bytes: peak(width)? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfnPlan {
    hidden: usize,
    width: usize,
    pub peak_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownProjection {
    Direct,
    StartSum,
    Accumulate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FfnStep {
    Project { hidden: Range<usize>, down: DownProjection },
    AddBiasResidual,
}

impl FfnPlan {
    /// Every slice computes its own up projection, up bias and activation.
    /// Apply the down bias and residual once, after all partial projections.
    pub fn steps(self) -> impl Iterator<Item = FfnStep> {
        (0..self.hidden).step_by(self.width).map(move |start| {
            let down = if self.width == self.hidden {
                DownProjection::Direct
            } else if start == 0 {
                DownProjection::StartSum
            } else {
                DownProjection::Accumulate
            };
            let end = start + self.width.min(self.hidden - start);
            FfnStep::Project { hidden: start..end, down }
        }).chain(core::iter::once(FfnStep::AddBiasResidual))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE: FfnTile = FfnTile { channels: 1280, hidden: 5120, sequence: 512 };
    const MIB: usize = 1 << 20;

    #[test]
    fn large_ffn_exceeds_32_mib_before_bias_and_splits() {
        let full = LARGE.live_bytes(LARGE.hidden).unwrap();
        assert_eq!(full.projection_subtotal, 32 * MIB + MIB / 2);
        let budget = SramBudget { bytes: 32 * MIB, reserved_bytes: 0 };
        let plan = LARGE.plan(budget).unwrap();
        assert!(plan.peak_bytes <= budget.bytes);
        assert!(plan.width < LARGE.hidden);
        let live = LARGE.live_bytes(plan.width).unwrap();
        assert_eq!(live.projection - live.projection_subtotal,
            (2 * plan.width).next_multiple_of(64) + 1280 * 512 * 4);
        assert!(LARGE.live_bytes(plan.width + 1).unwrap().projection > budget.bytes);

        let mut covered = 0;
        let mut steps = plan.steps();
        while covered < LARGE.hidden {
            let Some(FfnStep::Project { hidden, down }) = steps.next() else { panic!() };
            assert_eq!(hidden.start, covered);
            assert_eq!(down, if covered == 0 { DownProjection::StartSum } else { DownProjection::Accumulate });
            assert!(hidden.end > covered);
            covered = hidden.end;
        }
        assert_eq!(covered, LARGE.hidden);
        assert_eq!(steps.next(), Some(FfnStep::AddBiasResidual));
        assert_eq!(steps.next(), None);
    }

    #[test]
    fn direct_projection_reuses_storage_for_final_add() {
        let live = LARGE.live_bytes(LARGE.hidden).unwrap();
        assert!(live.finish < live.projection);
        let budget = SramBudget { bytes: live.projection + 64, reserved_bytes: 1 };
        let plan = LARGE.plan(budget).unwrap();
        assert_eq!(plan.peak_bytes, budget.bytes);
        assert!(plan.steps().eq([
            FfnStep::Project { hidden: 0..LARGE.hidden, down: DownProjection::Direct },
            FfnStep::AddBiasResidual,
        ]));
    }

    #[test]
    fn tight_budget_counts_row_padding_and_rejects_insufficient_space() {
        let tile = FfnTile { channels: 1, hidden: 3, sequence: 1 };
        let budget = SramBudget { bytes: 7 * 64, reserved_bytes: 0 };
        assert_eq!(tile.plan(budget).unwrap().steps().count(), 4);
        assert_eq!(tile.plan(SramBudget { reserved_bytes: 1, ..budget }), Err(PlanError::InsufficientSram));
        assert_eq!(tile.live_bytes(0), Err(LayoutError::InvalidGeometry));
        assert_eq!(tile.live_bytes(4), Err(LayoutError::InvalidGeometry));
        let large = FfnTile { channels: usize::MAX / 128, ..tile };
        assert_eq!(large.plan(budget), Err(PlanError::Layout(LayoutError::Overflow)));
    }
}
