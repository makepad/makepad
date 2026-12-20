//! In-order QPU scheduling. Input already includes the control instructions
//! and their architectural slots. Those windows are kept intact on relocation.

use alloc::{format, string::String, vec, vec::Vec};
use crate::encode::encode;
use crate::isa::*;
use crate::validate::{destination, program, validate_with_z, Delay, Issue, Scoreboard};

// Limit pairing to side-effect-free operations and direct RF uniform loads.
// Neither flags, stream order nor the number of immediate signal slots may change.
fn pairable(a: Alu) -> bool {
    a.cond == Cond::NONE
        && matches!(a.sig, Sig::None | Sig::Ldunifrf)
        && a.destinations().iter().all(|d| matches!(d, Dst::Rf(_) | Dst::Magic(Magic::Nop)))
        && matches!(a.add.op, Add::Nop | Add::Fadd | Add::Faddnf | Add::Fsub | Add::Fmin
            | Add::Fmax | Add::Add | Add::Sub | Add::Mov | Add::Fmov | Add::Ffloor
            | Add::Fceil | Add::Fround | Add::Ftoin | Add::Ftoiz | Add::Itof | Add::Utof
            | Add::And | Add::Or | Add::Xor | Add::Shl | Add::Shr | Add::Asr
            | Add::Vpack | Add::Vfpack)
        && matches!(a.mul.op, Mul::Nop | Mul::Add | Mul::Sub | Mul::Fmul
            | Mul::Fmov | Mul::Mov | Mul::Vftounorm8)
        && a != Alu::default()
}

fn pair(first: &Issue, next: &Issue) -> Option<(Issue, u64)> {
    if first.delay != Delay::None || next.delay != Delay::None || next.target
        || first.writes & (next.reads | next.writes) != 0 || first.reads & next.writes != 0
    {
        return None;
    }
    let (Instruction::Alu(mut a), Instruction::Alu(b)) = (first.insn, next.insn) else {
        return None;
    };
    if !pairable(a) || !pairable(b)
        || (a.add.op != Add::Nop && b.add.op != Add::Nop)
        || (a.mul.op != Mul::Nop && b.mul.op != Mul::Nop)
        || (a.sig != Sig::None && b.sig != Sig::None)
    {
        return None;
    }
    if b.add.op != Add::Nop {
        a.add = b.add;
    }
    if b.mul.op != Mul::Nop {
        a.mul = b.mul;
    }
    if b.sig != Sig::None {
        a = a.signal(b.sig, b.sig_dst);
    }
    let insn = Instruction::Alu(a);
    Some((Issue::new(insn).ok()?, encode(insn).ok()?))
}

/// Co-issue adjacent independent operations, insert stalls and relocate
/// relative branches. Reject protocol errors that padding cannot repair.
pub fn schedule(words: &[u64], threads: u8) -> Result<Vec<u64>, String> {
    schedule_with_z(words, threads, &[])
}

/// Depth writes are identified by their word indices before scheduling.
pub fn schedule_with_z(words: &[u64], threads: u8, z_writes: &[usize]) -> Result<Vec<u64>, String> {
    let ops = program(words, threads, z_writes)?;
    let nop = encode(Instruction::Alu(Alu::default()))?;
    let mut score = Scoreboard::new();
    let mut out = Vec::with_capacity(words.len());
    let mut positions = vec![0; words.len()];
    let mut pc = 0;
    while pc < words.len() {
        let mut op = ops[pc];
        let mut word = words[pc];
        let (when, why) = score.earliest(&op);
        if when > out.len() {
            if op.delay != Delay::None {
                return Err(format!("pc {pc}: cannot stall in delay slot: {why}"));
            }
            out.resize(when, nop);
        }
        positions[pc] = out.len();
        if let Some(next) = ops.get(pc + 1) {
            if score.earliest(next).0 <= out.len() {
                if let Some((bundle, encoded)) = pair(&op, next) {
                    op = bundle;
                    word = encoded;
                    pc += 1;
                    positions[pc] = out.len();
                }
            }
        }
        score.issue(out.len(), &op);
        out.push(word);
        pc += 1;
    }

    for (pc, op) in ops.iter().enumerate() {
        if let Instruction::Branch(mut b) = op.insn {
            let from = positions[pc];
            let to = positions[destination(pc, b, words.len())?];
            let offset = (to as i64 - (from as i64 + 4)) * 8;
            b.offset = i32::try_from(offset).map_err(|_| "branch offset overflow")? as u32;
            out[from] = encode(Instruction::Branch(b))?;
        }
    }
    let depth: Vec<_> = z_writes.iter().map(|&pc| positions[pc]).collect();
    validate_with_z(&out, threads, &depth)?;
    Ok(out)
}
