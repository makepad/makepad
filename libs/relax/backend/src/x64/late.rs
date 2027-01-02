//! Late frames on x86-64: what `late_common.rs` needs to know of the CPU, and the code that makes
//! the frame.
//!
//! A branch target is a block's index, or that plus the number of blocks for its bare entry
//! (`Gen::entry`); `Gen::block_pos` has a place for both.

use super::*;

#[path = "../late_common.rs"]
mod common;
pub(super) use common::*;

const ARG_REGS: [u8; 6] = INT_ARGS;
/// Instructions of prologue copies at most, when more than one edge makes the frame
const ENTER_MAX: usize = 32;

fn callee_saved(l: Loc) -> bool {
    matches!(l, Loc::Reg(r) if CALLEE_SAVED.contains(&r))
}

fn clobbers(options: &relax_session::Options, f: &Func, i: &Inst) -> u64 {
    x64_clobbers(options, f, i)
}

/// The first caller-saved register of a bank that is not `taken`.
fn stand_in(taken: &[Loc], int: bool) -> Option<Loc> {
    let free = |l: &Loc| !taken.contains(l);
    if int { INT_ARGS.into_iter().map(Loc::Reg).find(free) } else { (0..14).map(Loc::Flt).find(free) }
}

impl Gen<'_> {
    /// Whether the whole function needs its frame from the start.
    fn frame_first(&self) -> bool {
        false
    }

    /// Per block, whether it is in a loop (every cycle has a block with a depth, also one with
    /// several entries).
    fn in_loops(&self, _reach: &[bool]) -> Vec<bool> {
        self.depth.iter().map(|d| *d > 0).collect()
    }

    /// Whether the frame would hold nothing.
    fn no_frame(&self) -> bool {
        self.frame == 0 && self.saved == 0
    }

    /// The instructions that save the callee-saved registers.
    fn save_steps(&self) -> usize {
        self.al.used_callee_int.len()
    }

    /// Whether v is recomputed at each use, with no code where it is defined.
    fn rebuilt(&self, v: VReg) -> bool {
        self.al.loc[v.0 as usize] == Loc::None && self.al.remat[v.0 as usize].is_some()
    }

    /// Whether the function runs without a frame throughout.
    pub(super) fn all_bare(&self) -> bool {
        !self.late.state.is_empty() && self.late.state.iter().all(|s| s & FRAMED == 0)
    }

    /// Where a branch emitted here enters block b.
    pub(super) fn entry(&self, b: u32) -> u32 {
        if self.framed { b } else { b + self.f.blocks.len() as u32 }
    }

    /// Makes the frame on the way into block b from a bare one: the prologue, then what was
    /// away home.
    pub(super) fn enter_late(&mut self, b: usize) {
        self.set_framed(false);
        self.block_pos[self.f.blocks.len() + b] = self.a.pos();
        self.set_framed(true);
        self.make_frame();
        let moves: Vec<(MLoc, MLoc)> = self.late.home.iter().filter_map(|&(v, reg)| Some((self.mloc(v)?, match reg {
            Loc::Reg(r) => MLoc::R(r),
            Loc::Flt(x) => MLoc::F(x),
            _ => unreachable!("a value waits in a register"),
        }))).collect();
        for (d, s) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s);
        }
    }
}
