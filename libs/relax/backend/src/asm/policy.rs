//! Static policy for machine code Relax runs without having generated it: superoptimizer
//! candidates and cached bytes (`Kind::Function`), and the `asm!` blocks of audited leaves
//! (`Kind::Inline`, `allow_effect(inline_asm, ..)`). Decode the whole section, including
//! unreachable bytes. A branch into an immediate or a fixup rewriting an opcode would invalidate
//! the decoder's instruction boundaries. This checks instructions and control flow, not
//! arbitrary pointer arithmetic: which operand's memory an access reaches is the audit's claim.
#![forbid(unsafe_code)]

use super::dis::{self, Class, Insn};
use super::{Arch, FixKind};
use crate::rir::AsmMemContract;

/// How the code is entered and left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// a function: called, left by `ret` with the stack as it found it
    Function,
    /// an inline block: entered at its start and left by falling through its end (or branching
    /// to it). It never returns, calls, links a symbol or touches the stack or the frame.
    Inline,
}

/// A field the linker patches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fixup {
    pub at: u32,
    pub kind: FixKind,
    pub addend: i64,
    /// the symbol is a function the code may call
    pub call: bool,
}

/// What the policy found in code it accepted.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Facts {
    /// an instruction may read memory outside the stack frame
    pub reads: bool,
    /// an instruction may write memory outside the stack frame
    pub writes: bool,
    /// a branch goes to its own or an earlier instruction
    pub loops: bool,
    /// every instruction is plain register arithmetic: no memory access, branch, division or
    /// anything else that can trap or depend on more than the registers
    pub register_only: bool,
}

/// Accepts `code` under the policy of `kind` and says what it does.
pub fn check(arch: Arch, code: &[u8], fixups: &[Fixup], kind: Kind) -> Result<Facts, String> {
    let inline = kind == Kind::Inline;
    if inline && !fixups.is_empty() {
        return Err("symbol reference in inline assembly".into());
    }
    let insns = dis::decode(arch, code, 0);
    let mut starts = vec![usize::MAX; code.len() + 1];
    for (i, insn) in insns.iter().enumerate() {
        starts[insn.off as usize] = i;
    }
    // (an inline block's exit: a branch to its end leaves it)
    starts[code.len()] = insns.len();
    let mut facts = Facts { register_only: true, ..Facts::default() };
    let mut calls = fixups.iter();
    let mut stack = Vec::with_capacity(insns.len());
    for insn in &insns {
        let off = insn.off as usize;
        let bytes = &code[off..off + insn.len as usize];
        let refuse = |why: &str| format!("{} `{}` at offset {:#x}", why, insn.text(), off);
        match insn.class {
            Class::IndirectCall => return Err(refuse("indirect call")),
            Class::IndirectBranch => return Err(refuse("indirect branch")),
            Class::Unknown | Class::Other | Class::Trap | Class::Atomic => return Err(refuse("forbidden instruction")),
            Class::Ret | Class::PushPop if inline => return Err(refuse("stack operation in inline assembly")),
            Class::StackLoad | Class::StackStore if inline => return Err(refuse("frame access in inline assembly")),
            Class::Call if inline => return Err(refuse("call in inline assembly")),
            Class::Call => {
                // A patched field can only change the displacement of this exact direct call.
                let (at, kind) = if cfg!(target_arch = "aarch64") {
                    (insn.off, FixKind::A64Branch26)
                } else {
                    (insn.off + 1, FixKind::X64Branch32)
                };
                let Some(f) = calls.next() else { return Err(refuse("call without a symbol")) };
                if f.at != at || f.kind != kind || f.addend != 0 || !f.call {
                    return Err(refuse("unexpected call relocation"));
                }
            }
            Class::Branch | Class::CondBranch => {
                let target = insn.target.and_then(|t| usize::try_from(t).ok()).filter(|&t| inline || t < code.len());
                if !target.and_then(|t| starts.get(t)).is_some_and(|&i| i != usize::MAX) {
                    return Err(refuse("branch outside code or into an instruction"));
                }
                facts.loops |= target.is_some_and(|t| t <= off);
            }
            Class::Ret | Class::Nop | Class::PushPop | Class::Load | Class::Store | Class::StackLoad | Class::StackStore
            | Class::MovReg | Class::MovImm | Class::Addr | Class::Alu | Class::Mul | Class::Div | Class::Cmp
            | Class::Select | Class::Fp | Class::Vector => {}
        }
        if insn.pc_ref.is_some() {
            return Err(refuse("PC-relative data access"));
        }
        let delta = check_encoding(insn, bytes, !fixups.is_empty()).map_err(refuse)?;
        if inline && frame_register(insn) {
            return Err(refuse("stack or frame pointer use in inline assembly"));
        }
        let (reads, writes) = access(insn);
        facts.reads |= reads;
        facts.writes |= writes;
        facts.register_only &= !reads && !writes
            && matches!(insn.class, Class::MovReg | Class::MovImm | Class::Addr | Class::Alu | Class::Mul | Class::Cmp | Class::Select | Class::Fp | Class::Vector | Class::Nop);
        stack.push(delta);
    }
    if calls.next().is_some() {
        return Err("unexpected relocation outside a direct call".into());
    }

    // Propagate the depth along both edges. A loop must preserve it and a
    // return must consume the caller's return address, never a pushed register.
    let mut depths = vec![None; insns.len()];
    let mut pending = vec![(0, 0)];
    while let Some((i, depth)) = pending.pop() {
        let Some(insn) = insns.get(i) else {
            if inline && depth == 0 {
                continue;
            }
            return Err("fallthrough past the end of code".into());
        };
        if let Some(old) = depths[i] {
            if old != depth {
                return Err(format!("inconsistent stack depth at {:#x}", insn.off));
            }
            continue;
        }
        depths[i] = Some(depth);
        let next = depth + stack[i];
        if next < 0 || (insn.class == Class::Ret && next != 0) || (cfg!(target_arch = "aarch64") && next > 1) {
            return Err(format!("unbalanced return stack at {:#x}", insn.off));
        }
        if insn.class == Class::Call && next % 2 != 1 {
            return Err(format!("call without an aligned frame at {:#x}", insn.off));
        }
        if matches!(insn.class, Class::Branch | Class::CondBranch) {
            pending.push((starts[insn.target.unwrap() as usize], next));
        }
        if !matches!(insn.class, Class::Branch | Class::Ret) {
            pending.push((i + 1, next));
        }
    }
    Ok(facts)
}

/// Accepts an audited inline block under its operand-region contract: one that claims no
/// written operand writes no memory, one that claims no operand at all reads none either, and
/// one marked `bounded` has no loop.
pub fn check_contract(arch: Arch, code: &[u8], fixups: &[Fixup], c: &AsmMemContract) -> Result<Facts, String> {
    let facts = check(arch, code, fixups, Kind::Inline)?;
    if c.writes_mask == 0 && facts.writes {
        return Err("it writes memory, but its contract names no `writes(..)` operand".into());
    }
    if c.reads_mask == 0 && c.writes_mask == 0 && facts.reads {
        return Err("it reads memory, but its contract names no `reads(..)` or `writes(..)` operand".into());
    }
    if c.bounded && facts.loops {
        return Err("it branches backwards, but its contract says it is bounded".into());
    }
    Ok(facts)
}

/// An inline block the policy accepts that never branches backwards: it runs each of its
/// instructions at most once (`#[relax::bounded_loop]`).
pub fn is_loop_free(arch: Arch, code: &[u8]) -> bool {
    check(arch, code, &[], Kind::Inline).is_ok_and(|f| !f.loops)
}

/// An inline block the policy accepts that may run where the program would not have run it:
/// register arithmetic only, so it neither traps nor reads or writes memory.
pub fn is_speculatable(arch: Arch, code: &[u8]) -> bool {
    check(arch, code, &[], Kind::Inline).is_ok_and(|f| f.register_only)
}

/// (reads, writes) of memory outside the frame. A memory operand of another class reads, and
/// may write unless it is an x64 source operand (Intel syntax: destination first).
fn access(insn: &Insn) -> (bool, bool) {
    match insn.class {
        Class::Load => (true, false),
        Class::Store => (false, true),
        Class::Atomic | Class::Call | Class::IndirectCall => (true, true),
        Class::StackLoad | Class::StackStore | Class::PushPop | Class::Addr | Class::Nop => (false, false),
        _ if !insn.mem => (false, false),
        _ => {
            let first = insn.ops.split(',').next().unwrap_or("");
            (true, cfg!(target_arch = "aarch64") || first.contains('['))
        }
    }
}

/// Names the stack or frame pointer, which the enclosing function owns.
fn frame_register(insn: &Insn) -> bool {
    insn.ops.split(|c: char| !c.is_ascii_alphanumeric()).any(|s| {
        if cfg!(target_arch = "aarch64") {
            matches!(s, "sp" | "wsp" | "x29" | "w29" | "fp")
        } else {
            matches!(s, "rsp" | "esp" | "sp" | "spl" | "rbp" | "ebp" | "bp" | "bpl")
        }
    })
}

#[cfg(target_arch = "aarch64")]
fn check_encoding(insn: &Insn, bytes: &[u8], calls: bool) -> Result<i32, &'static str> {
    let word = u32::from_le_bytes(bytes.try_into().map_err(|_| "incomplete instruction")?);
    match word {
        0xd65f_03c0 | 0xd503_201f => return Ok(0), // ret x30, nop
        0xa9bf_7bfd if calls => return Ok(1), // stp x29, x30, [sp, #-16]!
        0xa8c1_7bfd if calls => return Ok(-1), // ldp x29, x30, [sp], #16
        _ => {}
    }
    // No other exceptions, hints, system instructions or register branches.
    if word & 0xfc00_0000 == 0xd400_0000 {
        return Err("forbidden instruction");
    }
    for reg in insn.ops.split(|c: char| !c.is_ascii_alphanumeric()) {
        match reg {
            "x18" | "w18" if cfg!(target_vendor = "apple") => return Err("use of the platform register in"),
            "x30" | "w30" => return Err("use of the link register in"),
            "sp" | "wsp" if calls => return Err("access to the saved return address in"),
            _ => {}
        }
    }
    Ok(0)
}

#[cfg(not(target_arch = "aarch64"))]
fn check_encoding(insn: &Insn, bytes: &[u8], calls: bool) -> Result<i32, &'static str> {
    // At most one mandatory prefix followed by an optional REX. Disallow
    // segment overrides, address-size changes and ambiguous branch lengths.
    let mut op = bytes;
    if matches!(op.first(), Some(0x66 | 0xf2 | 0xf3)) {
        op = &op[1..];
    }
    if matches!(op.first(), Some(0x40..=0x4f)) {
        op = &op[1..];
    }
    match op {
        [0x26 | 0x2e | 0x36 | 0x3e | 0x40..=0x4f | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3, ..] => return Err("forbidden prefix in"),
        [0x62 | 0xc4 | 0xc5, ..] if op != bytes => return Err("legacy prefix before vector encoding in"),
        // Group 15 includes extended-state, MXCSR and cache-control instructions.
        [0x0f, 0xae | 0x78 | 0x79, ..] | [0xfd] => return Err("forbidden instruction"),
        _ => {}
    }
    match insn.class {
        Class::Branch | Class::CondBranch | Class::Call if op != bytes => return Err("prefixed branch in"),
        Class::Ret if bytes != [0xc3] => return Err("noncanonical return"),
        Class::Nop if !matches!(op, [0x90] | [0x0f, 0x1f, ..]) => return Err("unsupported hint"),
        _ => {}
    }
    if calls {
        match bytes {
            [0x48, 0x83, 0xec, 8] | [0x48, 0x81, 0xec, 8, 0, 0, 0] => return Ok(1),
            [0x48, 0x83, 0xc4, 8] | [0x48, 0x81, 0xc4, 8, 0, 0, 0] => return Ok(-1),
            _ => {}
        }
    }
    if insn.ops.split(|c: char| !c.is_ascii_alphanumeric()).any(|s| matches!(s, "rsp" | "esp" | "sp" | "spl")) {
        return Err("explicit stack pointer use in");
    }
    if insn.class == Class::PushPop {
        return match bytes {
            [0x50..=0x57] | [0x40..=0x4f, 0x50..=0x57] => Ok(1),
            [0x58..=0x5f] | [0x40..=0x4f, 0x58..=0x5f] => Ok(-1),
            _ => Err("unsupported stack operation"),
        };
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{assemble, Format, Kind as AsmKind, Piece};

    fn bytes(src: &str) -> Vec<u8> {
        let out = assemble(Arch::host(), Format::host(), AsmKind::Inline, &[Piece::Text(src.to_string())], &[], false).unwrap();
        out.sections[0].bytes.clone()
    }

    fn contract(reads_mask: u32, writes_mask: u32) -> AsmMemContract {
        AsmMemContract { present: true, reads_mask, writes_mask, nocapture_mask: 0, bounded: false }
    }

    #[cfg(not(target_arch = "aarch64"))]
    const SRC: [&str; 5] = [
        "mov rax, qword ptr [rdi]", "mov qword ptr [rdi], rax", "add qword ptr [rdi], rax",
        "vaddps ymm0, ymm1, ymmword ptr [rsi]", "vextracti128 xmmword ptr [rdi], ymm0, 1",
    ];
    #[cfg(target_arch = "aarch64")]
    const SRC: [&str; 5] = ["ldr x0, [x1]", "str x0, [x1]", "stp x0, x2, [x1]", "ld1 {v0.4s}, [x1]", "st1 {v0.4s}, [x1]"];

    /// A store hides in a plain store, a read-modify-write or a vector op's destination: each
    /// needs a written operand in the contract, and a load a read one.
    #[test]
    fn contracts_refuse_undeclared_memory_access() {
        let writes = [false, true, true, false, true];
        for (src, w) in SRC.iter().zip(writes) {
            let code = bytes(src);
            let facts = check(Arch::host(), &code, &[], Kind::Inline).unwrap();
            assert!(facts.reads || facts.writes, "{src}");
            assert_eq!(facts.writes, w, "{src}");
            assert!(check_contract(Arch::host(), &code, &[], &contract(0, 0)).is_err(), "{src}: no operand at all");
            assert_eq!(check_contract(Arch::host(), &code, &[], &contract(1, 0)).is_ok(), !w, "{src}: reads only");
            assert!(check_contract(Arch::host(), &code, &[], &contract(0, 2)).is_ok(), "{src}: a written operand");
            assert!(!is_speculatable(Arch::host(), &code), "{src}");
        }
    }

    /// An inline leaf leaves by its end: no return, call, stack or frame use; a backward branch
    /// is a loop; register arithmetic alone may be speculated.
    #[test]
    fn inline_blocks_keep_the_frame_and_report_loops() {
        #[cfg(not(target_arch = "aarch64"))]
        let (bad, looped, forward, plain) = (
            ["ret", "push rax\npop rax", "mov rax, qword ptr [rbp-8]", "mov rbp, rax", "call 1f\n1:", "syscall", "ud2", "lock add qword ptr [rdi], 1"],
            "1: dec rcx\njnz 1b",
            "test rax, rax\njz 1f\nadd rax, 1\n1:",
            "imul rax, rcx\nvpaddd ymm0, ymm1, ymm2\nlea rdx, [rax+rcx*4]",
        );
        #[cfg(target_arch = "aarch64")]
        let (bad, looped, forward, plain) = (
            ["ret", "str x0, [sp, #-16]!", "ldr x0, [x29, #16]", "mov x29, x0", "bl 1f\n1:", "svc #0", "brk #0", "ldxr x0, [x1]"],
            "1: subs x0, x0, #1\nb.ne 1b",
            "cbz x0, 1f\nadd x0, x0, #1\n1:",
            "mul x0, x1, x2\nadd v0.4s, v1.4s, v2.4s\nadd x3, x0, x1, lsl #2",
        );
        for src in bad {
            assert!(check(Arch::host(), &bytes(src), &[], Kind::Inline).is_err(), "{src}");
        }
        assert!(!is_loop_free(Arch::host(), &bytes(looped)));
        let facts = check_contract(Arch::host(), &bytes(looped), &[], &contract(0, 0)).unwrap();
        assert!(facts.loops && !facts.register_only);
        assert!(check_contract(Arch::host(), &bytes(looped), &[], &AsmMemContract { bounded: true, ..contract(0, 0) }).is_err());
        assert!(is_loop_free(Arch::host(), &bytes(forward)) && !is_speculatable(Arch::host(), &bytes(forward)), "a branch to the end leaves the block");
        assert!(check(Arch::host(), &bytes(forward), &[], Kind::Function).is_err(), "a function never falls off its end");
        assert!(is_speculatable(Arch::host(), &bytes(plain)) && is_loop_free(Arch::host(), &bytes(plain)));
        assert!(is_loop_free(Arch::host(), &[]) && is_speculatable(Arch::host(), &[]));
    }
}
