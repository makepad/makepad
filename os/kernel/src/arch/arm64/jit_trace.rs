//! Fault-time frame records for the resident AArch64 JIT host.
use core::{fmt::Write, ops::Range, sync::atomic::{AtomicU64, Ordering}};
use makepad_os_core::{
    abi::{VA_HEAP_BASE, VA_JIT_HOST_END, VA_STACK_BASE},
    elf::{ElfSegment, MAX_ELF_SEGMENTS, PF_X},
};

// Bound both the number of guarded reads and the size of the fatal report.
const MAX_FRAMES: usize = 16;
const _: () = assert!(VA_JIT_HOST_END <= u32::MAX as u64);

/// One atomic pair of 32-bit addresses per loadable segment. The fault path
/// cannot take the mapping lock, which might already be held by the caller.
pub(super) struct JitText([AtomicU64; MAX_ELF_SEGMENTS]);

impl JitText {
    pub(super) const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; MAX_ELF_SEGMENTS])
    }

    /// Called once, with the validated ELF, before publishing its first thread.
    pub(super) fn publish(&self, segments: &[ElfSegment]) {
        for (slot, seg) in self.0.iter().zip(segments.iter().filter(|s| s.flags & PF_X != 0)) {
            slot.store(seg.vaddr | ((seg.vaddr + seg.filesz) << 32), Ordering::Release);
        }
    }

    fn contains(&self, pc: u64) -> bool {
        if pc & 3 != 0 { return false; }
        for slot in &self.0 {
            let pair = slot.load(Ordering::Acquire);
            if pair == 0 { break; }
            if pc >= u64::from(pair as u32) && pc < pair >> 32 { return true; }
        }
        false
    }

    /// AAPCS64 records hold the preceding FP and the saved LR. A missing
    /// frame pointer or a transition out of the resident image ends the walk.
    pub(super) fn report(&self, w: &mut dyn Write, stack: Range<u64>, sp: u64, mut fp: u64, elr: u64,
                         mut read: impl FnMut(u64) -> Option<(u64, u64)>) {
        if stack.start < VA_STACK_BASE || stack.end > VA_HEAP_BASE
            || sp & 15 != 0 || !stack.contains(&sp) || !self.contains(elr)
        {
            return;
        }
        let mut started = false;
        for _ in 0..MAX_FRAMES {
            if fp & 15 != 0 || fp < sp || fp > stack.end.saturating_sub(16) { break; }
            let Some((prev, lr)) = read(fp) else { break };
            if !self.contains(lr) { break; }
            if !started {
                let _ = write!(w, "  jit return PCs");
                started = true;
            }
            let _ = write!(w, " {lr:#x}");
            if prev <= fp { break; }
            fp = prev;
        }
        if started { let _ = writeln!(w); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::VA_JIT_HOST_BASE as PC;

    const SP: u64 = VA_STACK_BASE + 0x10000;
    const TOP: u64 = SP + 0x1000;

    fn image() -> JitText {
        let text = JitText::new();
        let code = ElfSegment { vaddr: PC, filesz: 0x100, memsz: 0x200, flags: PF_X, ..Default::default() };
        text.publish(&[code, ElfSegment { flags: 0, vaddr: PC + 0x200, ..code },
            ElfSegment { vaddr: PC + 0x400, ..code }]);
        text
    }

    #[test]
    fn jit_trace_follows_only_file_backed_executable_returns() {
        let text = image();
        let mut out = String::new();
        text.report(&mut out, SP..TOP, SP, SP + 16, PC, |fp| {
            if fp == SP + 16 { return Some((TOP - 16, PC + 4)); }
            assert_eq!(fp, TOP - 16);
            Some((0, PC + 0x400))
        });
        assert_eq!(out, format!("  jit return PCs {:#x} {:#x}\n", PC + 4, PC + 0x400));
        for lr in [0, PC + 2, PC + 0x100, PC + 0x200, u64::MAX - 3] {
            out.clear();
            text.report(&mut out, SP..TOP, SP, SP, PC, |_| Some((SP + 16, lr)));
            assert!(out.is_empty());
        }
    }

    #[test]
    fn jit_trace_checks_stack_and_pc_before_reading() {
        let text = image();
        let mut out = String::new();
        for (sp, fp, pc) in [
            (SP - 16, SP, PC), (SP + 8, SP + 16, PC), (SP + 16, SP, PC),
            (SP, SP + 8, PC), (SP, TOP, PC), (SP, u64::MAX - 15, PC),
            (SP, SP, PC + 0x200), (SP, SP, PC + 1),
        ] {
            text.report(&mut out, SP..TOP, sp, fp, pc, |_| panic!("invalid frame read"));
        }
        text.report(&mut out, 0..TOP, SP, SP, PC, |_| panic!("invalid stack read"));
        text.report(&mut out, SP..TOP, SP, SP, PC, |_| None);
        assert!(out.is_empty());
    }

    #[test]
    fn jit_trace_stops_at_cycles_unmapped_records_and_depth_limit() {
        let text = image();
        for (prev, expected) in [(SP + 16, 1), (SP, 1), (TOP, 1), (SP + 32, MAX_FRAMES)] {
            let mut reads = 0;
            let mut out = String::new();
            text.report(&mut out, SP..TOP, SP, SP + 16, PC, |fp| {
                reads += 1;
                Some((if reads == 1 { prev } else { fp + 16 }, PC + 4))
            });
            assert_eq!(reads, expected);
        }
        let mut out = String::new();
        text.report(&mut out, SP..TOP, SP, SP, PC, |fp| (fp == SP).then_some((SP + 16, PC)));
        assert_eq!(out, format!("  jit return PCs {PC:#x}\n"));
    }
}
