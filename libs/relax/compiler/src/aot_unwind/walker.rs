#![forbid(unsafe_code)]

//! A synchronous two-pass walk of a suspended stack. Search validates the
//! path before any drops. Cleanup replays it without a heap-allocated trace.
//! The runtime owns the panic payload and transfers control to landing PCs.

use super::{Action, Arch, FrameUnwindInfo, UnwindTable};

/// Return None for unreadable or out-of-stack words. Frame records and spill
/// slots in the suspended chain must remain stable through both passes.
pub trait StackMemory {
    fn read_u64(&self, address: u64) -> Option<u64>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pc {
    Instruction(u64),
    ReturnAddress(u64),
}

/// Absolute addresses. FP is x29/rbp, SP is sp/rsp, LR is x30 (unused on
/// x64). Integer slots are x19..x28 or rbx,r12..r15. Float slots are the
/// preserved low 64 bits of d8..d15. SysV x64 has no preserved XMM registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegState {
    pub pc: Pc,
    pub fp: u64,
    pub sp: u64,
    pub lr: u64,
    pub gpr: [u64; 10],
    pub fpr: [u64; 8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicKind {
    Rust,
    Foreign,
}

/// A cleanup trampoline reports Term::Resume or a second panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupResult {
    Resume,
    Panicked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindOutcome {
    Caught(RegState),
    /// No entry in this image. Continue with these registers in the owning
    /// runtime, without subtracting one from the return address twice.
    HostBoundary(RegState),
    AbortDoublePanic,
    AbortNounwind,
    AbortCorruptFrame,
}

impl RegState {
    fn caller(mut self, stack: &impl StackMemory, arch: Arch, frame: FrameUnwindInfo<'_>) -> Option<Self> {
        let ret = if frame.kind.frameless() {
            // A leaf cannot itself have a suspended call. In particular an
            // invalid LR pointing back into a leaf cannot loop forever.
            if !matches!(self.pc, Pc::Instruction(_)) { return None; }
            if arch == Arch::X64SysV {
                let ret = stack.read_u64(self.sp)?;
                self.sp = self.sp.checked_add(8)?;
                ret
            } else {
                self.lr
            }
        } else {
            for (k, &slot) in frame.saved.iter().enumerate() {
                let value = stack.read_u64(self.fp.checked_sub(8 * (k as u64 + 1))?)?;
                if slot < 10 {
                    self.gpr[slot as usize] = value;
                } else {
                    self.fpr[slot as usize - 10] = value;
                }
            }
            self.sp = self.fp.checked_add(16)?;
            let ret = stack.read_u64(self.fp + 8)?;
            self.fp = stack.read_u64(self.fp)?;
            if arch != Arch::X64SysV { self.lr = ret; }
            ret
        };
        self.pc = Pc::ReturnAddress(ret);
        Some(self)
    }
}

/// A Rust catch handles Rust panics only. A catch-all also intercepts foreign
/// exceptions. At a handler the caller resumes with the returned register
/// state. Later panics start a fresh search at the new PC.
pub fn unwind(
    table: &UnwindTable<'_>, text_base: u64, stack: &impl StackMemory, initial: RegState,
    panic: PanicKind, mut cleanup: impl FnMut(RegState) -> CleanupResult,
) -> UnwindOutcome {
    use UnwindOutcome::*;
    let arch = table.arch();
    for execute in [false, true] {
        let mut regs = initial;
        loop {
            let pc = match regs.pc {
                Pc::Instruction(pc) => pc,
                Pc::ReturnAddress(0) => return AbortCorruptFrame,
                Pc::ReturnAddress(ret) => ret - 1,
            };
            let Some(frame) = pc.checked_sub(text_base)
                .and_then(|off| u32::try_from(off).ok())
                .and_then(|off| table.lookup(off))
            else {
                if execute { return HostBoundary(regs); }
                break;
            };
            let sp_alignment = if frame.kind.frameless() && arch == Arch::X64SysV { 8 } else { 0 };
            if regs.sp == 0 || regs.sp % 16 != sp_alignment { return AbortCorruptFrame; }
            if arch != Arch::X64SysV {
                let address = match regs.pc { Pc::Instruction(a) | Pc::ReturnAddress(a) => a };
                if (address | text_base) & 3 != 0 { return AbortCorruptFrame; }
            }
            if !frame.kind.frameless() {
                // On every step caller SP is the old FP + 16. This also proves
                // strict FP growth, with no arbitrary stack-depth limit.
                let distance = u64::from(frame.fp_offset) + u64::from(frame.staged_bytes);
                if regs.fp.checked_add(16).is_none() || regs.sp.checked_add(distance) != Some(regs.fp) {
                    return AbortCorruptFrame;
                }
            }
            if let Some(site) = frame.site {
                let (off, catches) = match site.action {
                    Action::Nounwind => return AbortNounwind,
                    Action::Cleanup(p) => (p, false),
                    Action::Catch(p) | Action::CatchAll(p) => (p, true),
                };
                let Some(target) = text_base.checked_add(u64::from(frame.fn_start_off) + u64::from(off)) else {
                    return AbortCorruptFrame;
                };
                let landing = RegState {
                    pc: Pc::Instruction(target), sp: regs.fp - u64::from(frame.fp_offset), ..regs
                };
                if catches {
                    if panic == PanicKind::Rust || matches!(site.action, Action::CatchAll(_)) {
                        if execute { return Caught(landing); }
                        break;
                    }
                } else if execute && cleanup(landing) == CleanupResult::Panicked {
                    return AbortDoublePanic;
                }
            }
            let Some(caller) = regs.caller(stack, arch, frame) else { return AbortCorruptFrame };
            regs = caller;
        }
    }
    AbortCorruptFrame
}
