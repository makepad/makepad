//! Late frames on arm64: what `late_common.rs` needs to know of the CPU, and the code that makes
//! the frame.

use super::*;

#[path = "../late_common.rs"]
mod common;
pub(super) use common::*;

const ARG_REGS: [u8; INT_ARGS] = [0, 1, 2, 3, 4, 5, 6, 7];
/// Words of prologue copies at most, when more than one edge makes the frame
const ENTER_MAX: usize = 48;

/// A fixup's target branched to from a bare block
pub(super) const FROM_BARE: u32 = 1 << 31;

fn callee_saved(l: Loc) -> bool {
    matches!(l, Loc::Reg(19..=28) | Loc::Flt(8..=15))
}

fn clobbers(options: &relax_session::Options, f: &Func, i: &Inst) -> u64 {
    arm64_clobbers(options, f, i)
}

/// The first caller-saved register of a bank that is not `taken`, the argument registers last.
fn stand_in(taken: &[Loc], int: bool) -> Option<Loc> {
    let free = |l: &Loc| !taken.contains(l);
    if int { (9..=13).chain(0..=7).map(Loc::Reg).find(free) } else { (16..=28).chain(0..=7).map(Loc::Flt).find(free) }
}

impl Gen<'_> {
    /// Whether the whole function needs its frame from the start.
    fn frame_first(&self) -> bool {
        self.long
    }

    /// Per block, whether it is in a loop.
    fn in_loops(&self, reach: &[bool]) -> Vec<bool> {
        if !regalloc::has_dfs_back_edge(self.f, reach) {
            return vec![false; self.f.blocks.len()];
        }
        regalloc::loop_depths(self.f, reach).into_iter().map(|d| d > 0).collect()
    }

    /// Whether the frame would hold nothing.
    fn no_frame(&self) -> bool {
        self.frame == 0
    }

    /// The instructions that save the callee-saved registers.
    fn save_steps(&self) -> usize {
        self.saved as usize / 16
    }

    /// Whether v is recomputed at each use, with no code where it is defined.
    fn rebuilt(&self, v: VReg) -> bool {
        self.al.remat[v.0 as usize].is_some()
    }

    /// Makes the frame on the way in from a bare block: the prologue, then what
    /// was away home.
    pub(super) fn enter_late(&mut self) {
        self.set_framed(true);
        self.make_frame();
        let mv: Vec<(MLoc, MLoc)> = self.late.home.iter().map(|&(v, reg)| (self.mloc(v), match reg {
            Loc::Reg(r) => MLoc::R(r),
            Loc::Flt(x) => MLoc::F(x),
            _ => unreachable!("a value waits in a register"),
        })).collect();
        self.moves(&mv);
    }
}
