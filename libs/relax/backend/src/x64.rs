//! x86-64 backend (O1): liveness, linear-scan register allocation over
//! hull intervals, instruction selection and encoding. The JIT can use absolute
//! address pools. [`compile_hosted_pic`] emits SysV64 code with only link-time displacements.
//!
//! ABI (Relax's own, on every x86-64 OS, and the runtime's host entries): int args rdi rsi rdx
//! rcx r8 r9, float args xmm0-7, int returns rax rdx, float returns xmm0 xmm1. Callee-saved
//! rbx rbp r12-r15. Reserved scratch: rax rcx rdx r10 r11, xmm0 xmm1 xmm14 xmm15.
//! C-family boundaries (CHost / CIndirect / CFn calls and bodies) use the signature's convention:
//! the host's C ABI, explicit SysV, or explicit Win64 (rcx rdx r8 r9 / xmm0-3 by position, shadow
//! space; a Win64 body also keeps rsi, rdi and xmm6-15, which Relax's own convention clobbers).

use crate::cabi::{self, ArgPlan, PLoc, Plan, RetPlan};
use crate::regalloc::{self, Alloc, Loc, MLoc, RegConfig, Remat};
use crate::rir::*;
use relax_base::fxhash::HashMap as FxHashMap;

#[path = "fast_emit_x64.rs"]
mod fast_emit;

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSP: u8 = 4;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;

const INT_ARGS: [u8; 6] = [RDI, RSI, RDX, RCX, R8, R9];
/// Integer argument registers of a signature's C ABI (`PLoc::Int(k)` of a cabi plan).
fn c_int_args(target: cabi::Target) -> &'static [u8] {
    match target {
        cabi::Target::Win64 => &[RCX, RDX, R8, R9],
        _ => &INT_ARGS,
    }
}
/// Win64 C bodies: rsi, rdi, then xmm6-15 (16 bytes each) saved below the frame's other areas
const WIN64_SAVES: i32 = 16 + 10 * 16;
/// the segment register of the thread block the runtime's TLS key indexes (fs: Linux static TLS,
/// gs: Windows TEB.TlsSlots)
const TLS_SEG: u8 = match cabi::HOST {
    cabi::Target::Win64 => 0x65,
    _ => 0x64,
};
/// The thread-local block fetch takes two loads, `seg:[key >> 32]` (sign-extended: `sar`) then
/// `[that + key as u32]`, instead of one (`fs:[key]`): Windows (the TEB word, then the TlsAlloc
/// index's word: `win_tls_key`) and a runtime that Relax itself runs on Linux (the outermost
/// runtime's block cell, then this runtime's word in that block: compiler os/tls.rs). A
/// constant of the build, so a native runtime's code is as it was.
pub const TLS_TWO_LOAD: bool = matches!(cabi::HOST, cabi::Target::Win64) || (cfg!(target_os = "linux") && cfg!(relax));
const CALLEE_SAVED: [u8; 5] = [RBX, R12, R13, R14, R15];
/// bytes per slot thunk (`thunk`) and lazy stub (`stub`); a power of two (sandbox thunk masks)
pub const THUNK_SIZE: usize = 32;
pub const STUB_SIZE: usize = 32;
const CALLER_SAVED_ALLOC: [u8; 4] = [RSI, RDI, R8, R9];
const XS: u8 = 15; // float scratch
const XS2: u8 = 14;


pub use crate::rir::Compiled;

/// Hosted SysV64 placement policy. By default all addresses are image-local
/// and no space is spent aligning loops, even with profile data.
#[derive(Clone, Copy, Default)]
pub struct PicOptions<'a> {
    pub align_loops: bool,
    /// For an imported address, `got[id]` names a separate pointer cell in RELRO.
    /// Missing entries are local. Direct calls still name the original symbol,
    /// which the linker binds to its local PLT stub.
    pub got: &'a [Option<Sym>],
    /// Non-unwinding SysV accessor (descriptor address -> variable address).
    /// Each TLS symbol names its descriptor. The runtime owns the writable key.
    pub tls_accessor: Option<Sym>,
}

impl PicOptions<'_> {
    fn got_cell(self, s: Sym) -> Option<Sym> {
        self.got.get(s.id as usize).copied().flatten()
    }
}

/// Place `body.code[..code_len]` at a multiple of `code_align`. This includes
/// literal data. The ordinary Compiled unwind trailer stays available separately
/// via `rir::split_unwind_info`, without padding tiny functions in the image.
pub struct PicObject {
    pub body: Compiled,
    pub code_len: usize,
    pub code_align: usize,
}

static RIR_MAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Resolve the host's private calls and keep both functions in one installable body.
pub fn join_part(host: Compiled, part: Compiled) -> Result<Compiled, String> {
    crate::rir::join_native_part(host, part, |site, p_off| {
        let d = i64::from(p_off) - (i64::from(site) + 4);
        i32::try_from(d).map(|d| d as u32).map_err(|_| "private call exceeds rel32 range")
    })
}

/// Record `Compiled::rir_map` (code offset -> RIR block/instruction) in later compiles.
pub fn set_rir_map(on: bool) {
    RIR_MAP.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Addresses the backend needs from the runtime.
pub struct Env {
    /// where the function slots' tables and thunks are
    pub slots: SlotsPtr,
    /// where the runtime's per-thread block pointer is: native Linux the fs-relative offset of
    /// its static-TLS cell; Linux under Relax and Windows (`win_tls_key`) a two-load key (`TLS_TWO_LOAD`)
    pub tls_key: u64,
    /// glue that allocates the calling thread's block: returns it in r11, preserves all else
    pub tls_slow: u64,
    /// `Term::Resume`'s call target (the runtime's resume trampoline; never returns)
    pub resume: u64,
    /// thorough register allocation (live-range splitting at loops, copy coalescing): for code
    /// that runs hot (O3, compute kernels); first compiles take the quicker allocation
    pub opt_regs: bool,
    /// the embedder's symbol value table (u64 per `Sym::id`)
    pub syms: u64,
    /// how each symbol may be encoded (`SymClass` as u8 per `Sym::id`; 0 = no table: all Far)
    pub sym_class: u64,
    /// the embedder links branch fields (`X64Branch32` / `A64Branch26`) with veneers for targets
    /// out of reach (`rir::link_with`): host and runtime calls become direct `call`/`bl`. Off:
    /// they call through pool words (position-independent code, e.g. stored compute kernels).
    pub near: bool,
}

impl Env {
    /// The environment of standalone code (code outside Relax's Rust JIT): no function slots, no
    /// thread-local block, no resume trampoline, no symbol table; host calls go through pool words, so
    /// the code is position independent. `opt_regs`: thorough register allocation.
    pub fn standalone(opt_regs: bool) -> Env {
        Env { slots: SlotsPtr::NONE, tls_key: 0, tls_slow: 0, resume: 0, opt_regs, syms: 0, sym_class: 0, near: false }
    }

    /// The current value of a relocated word.
    pub fn reloc_value(&self, r: Reloc) -> u64 {
        match r {
            Reloc::Sym(s) => unsafe { s.value(self.syms) },
            Reloc::Slot(id) => self.slots.table(id),
            Reloc::Thunk(id) => self.slots.callable(id),
            Reloc::Call(id) => self.slots.thunk(id),
            Reloc::Body(id) => self.slots.body(id),
            // Native Linux encodes the signed fs displacement as a four-byte field.
            Reloc::TlsKey => if TLS_TWO_LOAD {
                self.tls_key
            } else {
                debug_assert!(i32::try_from(self.tls_key as i64).is_ok());
                self.tls_key as u32 as u64
            },
            Reloc::TlsSlow => self.tls_slow,
            Reloc::Resume => self.resume,
            Reloc::Value(v) => v,
        }
    }
}

#[derive(Clone, Default)]
struct Asm {
    b: Vec<u8>,
    used_features: IrFeatureMask,
    /// the instruction-set extensions the code uses, as `options.cpu` names them: each encoder
    /// notes what its instruction needs (`isa_excess` checks them against what was allowed)
    isa: relax_session::options::CpuFeatures,
    /// pending scaled index (index reg, shift) for the next memory operand
    sib: Option<(u8, u8)>,
    /// Flags an instruction set for a later jcc (`mark_flags`): where the run of it and the
    /// flag-neutral code after it ends. The neutral encoders (mov, load, store, lea, movsx /
    /// movzx) extend the run (`neutral`); any other byte leaves the code past it, and the flags
    /// count as gone (`flags_kept`): what reads them makes them again.
    flags: Option<usize>,
}

impl Asm {
    /// The flags of the instruction just emitted are read later, past flag-neutral code only.
    fn mark_flags(&mut self) {
        self.flags = Some(self.pos());
    }
    /// The flags `mark_flags` marked still hold here.
    fn flags_kept(&self) -> bool {
        self.flags == Some(self.pos())
    }
    /// A flag-neutral encoder wrote the bytes from `p` on: a run of marked flags it continues
    /// goes on (it may start inside the run: one neutral encoder calling another).
    fn neutral(&mut self, p: usize) {
        if let Some(e) = self.flags {
            self.flags = (p <= e).then_some(self.pos());
        }
    }
    fn byte(&mut self, x: u8) {
        self.b.push(x);
    }
    fn u32(&mut self, x: u32) {
        self.b.extend_from_slice(&x.to_le_bytes());
    }
    fn u64(&mut self, x: u64) {
        self.b.extend_from_slice(&x.to_le_bytes());
    }
    fn pos(&self) -> usize {
        self.b.len()
    }

    fn rex(&mut self, w: bool, r: u8, x: u8, b: u8, force: bool) {
        let x = match self.sib {
            Some((ix, _)) => ix,
            None => x,
        };
        // xmm16..31 need EVEX (evex_*): a legacy encoding would silently name xmm(n & 15)
        assert!(r < 16 && x < 16 && b < 16, "x64: register {} {} {} in a REX encoding", r, x, b);
        let v = 0x40 | ((w as u8) << 3) | (((r >> 3) & 1) << 2) | (((x >> 3) & 1) << 1) | ((b >> 3) & 1);
        if v != 0x40 || force {
            self.byte(v);
        }
    }

    /// ModRM for register-register.
    fn modrm_rr(&mut self, reg: u8, rm: u8) {
        assert!(reg < 16 && rm < 16, "x64: register {} {} in a legacy/VEX ModRM", reg, rm);
        self.byte(0xc0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// ModRM + SIB + disp for [base + disp].
    fn modrm_mem(&mut self, reg: u8, base: u8, disp: i32) {
        assert!(reg < 16 && base < 16, "x64: register {} {} in a legacy/VEX ModRM", reg, base);
        if let Some((ix, sh)) = self.sib.take() {
            // [base + index << sh + disp]: rm = 100, SIB follows
            let r = (reg & 7) << 3;
            let sib = (sh << 6) | ((ix & 7) << 3) | (base & 7);
            if disp == 0 && base & 7 != 5 {
                self.byte(r | 4);
                self.byte(sib);
            } else if (-128..128).contains(&disp) {
                self.byte(0x40 | r | 4);
                self.byte(sib);
                self.byte(disp as i8 as u8);
            } else {
                self.byte(0x80 | r | 4);
                self.byte(sib);
                self.u32(disp as u32);
            }
            return;
        }
        let r = (reg & 7) << 3;
        let bb = base & 7;
        if disp == 0 && bb != 5 {
            self.byte(r | bb);
            if bb == 4 {
                self.byte(0x24);
            }
        } else if (-128..128).contains(&disp) {
            self.byte(0x40 | r | bb);
            if bb == 4 {
                self.byte(0x24);
            }
            self.byte(disp as i8 as u8);
        } else {
            self.byte(0x80 | r | bb);
            if bb == 4 {
                self.byte(0x24);
            }
            self.u32(disp as u32);
        }
    }

    // ---- integer

    /// op r/m64, r64 style (`opc` = e.g. 0x01 add, 0x29 sub, 0x21 and, 0x09 or, 0x31 xor, 0x39 cmp, 0x89 mov)
    fn alu_rr(&mut self, opc: u8, dst: u8, src: u8) {
        self.rex(true, src, 0, dst, false);
        self.byte(opc);
        self.modrm_rr(src, dst);
    }
    /// 32-bit ALU op (writes zero-extend the destination: free u32 re-extension)
    fn alu_rr32(&mut self, opc: u8, dst: u8, src: u8) {
        self.rex(false, src, 0, dst, false);
        self.byte(opc);
        self.modrm_rr(src, dst);
    }
    fn mov_rr(&mut self, dst: u8, src: u8) {
        if dst != src {
            let p = self.pos();
            self.alu_rr(0x89, dst, src);
            self.neutral(p);
        }
    }
    /// mov_ri that leaves the flags alone (no `xor r, r` for 0): operands materialised between a
    /// fused compare and its jcc / cmovcc / setcc
    fn mov_ri_nf(&mut self, dst: u8, v: i64) {
        let p = self.pos();
        if v == 0 {
            self.rex(false, 0, 0, dst, false);
            self.byte(0xb8 + (dst & 7));
            self.u32(0);
        } else {
            self.mov_ri(dst, v);
        }
        self.neutral(p);
    }
    fn mov_ri(&mut self, dst: u8, v: i64) {
        if v == 0 {
            // xor r32, r32
            self.rex(false, dst, 0, dst, false);
            self.byte(0x31);
            self.modrm_rr(dst, dst);
        } else if v >= 0 && v <= u32::MAX as i64 {
            self.rex(false, 0, 0, dst, false);
            self.byte(0xb8 + (dst & 7));
            self.u32(v as u32);
        } else if v >= i32::MIN as i64 && v <= i32::MAX as i64 {
            self.rex(true, 0, 0, dst, false);
            self.byte(0xc7);
            self.modrm_rr(0, dst);
            self.u32(v as i32 as u32);
        } else {
            self.rex(true, 0, 0, dst, false);
            self.byte(0xb8 + (dst & 7));
            self.u64(v as u64);
        }
    }
    fn load64(&mut self, dst: u8, base: u8, disp: i32) {
        let p = self.pos();
        self.rex(true, dst, 0, base, false);
        self.byte(0x8b);
        self.modrm_mem(dst, base, disp);
        self.neutral(p);
    }
    /// add dst, [base + disp] (64-bit)
    fn add_load64(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst, 0, base, false);
        self.byte(0x03);
        self.modrm_mem(dst, base, disp);
    }
    fn store64(&mut self, base: u8, disp: i32, src: u8) {
        let p = self.pos();
        self.rex(true, src, 0, base, false);
        self.byte(0x89);
        self.modrm_mem(src, base, disp);
        self.neutral(p);
    }
    fn lea(&mut self, dst: u8, base: u8, disp: i32) {
        let p = self.pos();
        self.rex(true, dst, 0, base, false);
        self.byte(0x8d);
        self.modrm_mem(dst, base, disp);
        self.neutral(p);
    }
    /// `lea dst, [base + disp32]` with a zero disp32 in the long form, to be relocated: its
    /// position
    fn lea_disp32(&mut self, dst: u8, base: u8) -> usize {
        let p = self.pos();
        self.rex(true, dst, 0, base, false);
        self.byte(0x8d);
        self.byte(0x80 | ((dst & 7) << 3) | (base & 7));
        // rsp / r12 as a base take a SIB
        if base & 7 == 4 {
            self.byte(0x24);
        }
        let at = self.pos();
        self.u32(0);
        self.neutral(p);
        at
    }
    /// `dst = src * ((1 + (1 << scale)) << shift)` (lea_multiple): lea, then shl.
    fn mul_lea(&mut self, w: bool, dst: u8, src: u8, (scale, shift): (u8, u8)) {
        self.sib = Some((src, scale));
        self.rex(w, dst, 0, src, false);
        self.byte(0x8d);
        self.modrm_mem(dst, src, 0);
        if shift != 0 {
            self.rex(w, 0, 0, dst, false);
            self.byte(0xc1);
            self.modrm_rr(4, dst);
            self.byte(shift);
        }
    }
    /// and dst, k (64-bit, k sign-extended)
    fn and_ri(&mut self, dst: u8, k: i32) {
        self.rex(true, 0, 0, dst, false);
        if (-128..128).contains(&k) {
            self.byte(0x83);
            self.modrm_rr(4, dst);
            self.byte(k as i8 as u8);
        } else {
            self.byte(0x81);
            self.modrm_rr(4, dst);
            self.u32(k as u32);
        }
    }
    fn imul_rr(&mut self, dst: u8, src: u8) {
        self.rex(true, dst, 0, src, false);
        self.byte(0x0f);
        self.byte(0xaf);
        self.modrm_rr(dst, src);
    }
    /// group 3 (F7): /3 neg, /2 not, /6 div, /7 idiv
    /// F3 REX.W 0F op /r: popcnt (b8), tzcnt (bc), lzcnt (bd) -- d = op(a)
    fn f3_rr(&mut self, op: u8, d: u8, a: u8) {
        match op {
            0xb8 => self.isa.popcnt = true,
            0xbc => self.isa.bmi1 = true,
            _ => self.isa.lzcnt = true,
        }
        self.byte(0xf3);
        self.rex(true, d, 0, a, false);
        self.byte(0x0f);
        self.byte(op);
        self.modrm_rr(d, a);
    }
    /// REX.W 0F op /r: baseline bsf (bc) or bsr (bd) -- sets ZF=1 iff a==0.
    fn bsf_bsr(&mut self, op: u8, d: u8, a: u8) {
        self.rex(true, d, 0, a, false);
        self.byte(0x0f);
        self.byte(op);
        self.modrm_rr(d, a);
    }
    /// REX.W 0F (40+cc) /r: cmovcc d, a
    fn cmov_rr(&mut self, cc: u8, d: u8, a: u8) {
        self.rex(true, d, 0, a, false);
        self.byte(0x0f);
        self.byte(0x40 + cc);
        self.modrm_rr(d, a);
    }
    /// REX.W 83 /6 imm8: xor d, sign_extend(imm8)
    fn xor_ri8(&mut self, d: u8, imm: u8) {
        self.rex(true, 0, 0, d, false);
        self.byte(0x83);
        self.modrm_rr(6, d);
        self.byte(imm);
    }
    fn bswap(&mut self, r: u8) {
        self.rex(true, 0, 0, r, false);
        self.byte(0x0f);
        self.byte(0xc8 + (r & 7));
    }
    /// `movbe r, [base + disp]` (the pending index too) of 2, 4 or 8 bytes; the 16-bit form
    /// writes only r's low half, so a `movzx` clears the rest.
    fn movbe(&mut self, bytes: u8, r: u8, base: u8, disp: i32) {
        self.isa.movbe = true;
        let p = self.pos();
        if bytes == 2 {
            self.byte(0x66);
        }
        self.rex(bytes == 8, r, 0, base, false);
        for b in [0x0f, 0x38, 0xf0] {
            self.byte(b);
        }
        self.modrm_mem(r, base, disp);
        if bytes == 2 {
            self.rex(false, r, 0, r, false);
            self.byte(0x0f);
            self.byte(0xb7);
            self.modrm_rr(r, r);
        }
        self.neutral(p);
    }
    fn grp3(&mut self, ext: u8, r: u8) {
        self.rex(true, 0, 0, r, false);
        self.byte(0xf7);
        self.modrm_rr(ext, r);
    }
    /// shifts by cl: /4 shl, /5 shr, /7 sar
    fn shift_cl(&mut self, ext: u8, r: u8) {
        self.rex(true, 0, 0, r, false);
        self.byte(0xd3);
        self.modrm_rr(ext, r);
    }
    /// rol of the low `bits` (8, 16, 32 or 64) of r by cl (k None) or by k: the operand size
    /// follows the type; upper bits: 32-bit form zero, 8/16-bit forms keep r's (re-extend after)
    fn rol(&mut self, bits: u8, r: u8, k: Option<i64>) {
        if bits == 16 {
            self.byte(0x66);
        }
        self.rex(bits == 64, 0, 0, r, bits == 8 && r >= 4);
        self.byte(match (bits == 8, k.is_some()) {
            (true, false) => 0xd2,
            (false, false) => 0xd3,
            (true, true) => 0xc0,
            (false, true) => 0xc1,
        });
        self.modrm_rr(0, r);
        if let Some(k) = k {
            self.byte((k as u64 % bits as u64) as u8);
        }
    }
    fn cqo(&mut self) {
        self.byte(0x48);
        self.byte(0x99);
    }
    fn test_rr(&mut self, a: u8, b: u8) {
        self.rex(true, b, 0, a, false);
        self.byte(0x85);
        self.modrm_rr(b, a);
    }
    fn setcc(&mut self, cc: u8, r: u8) {
        self.rex(false, 0, 0, r, r >= 4);
        self.byte(0x0f);
        self.byte(0x90 | cc);
        self.modrm_rr(0, r);
    }
    /// movzx r32, r8 (a 32-bit write zero-extends: the r64 form's REX.W is a wasted byte)
    fn movzx8(&mut self, dst: u8, src: u8) {
        self.rex(false, dst, 0, src, src >= 4);
        self.byte(0x0f);
        self.byte(0xb6);
        self.modrm_rr(dst, src);
    }
    /// sign/zero extension of the low `bits` of `r` in place
    fn extend(&mut self, r: u8, bits: u8, signed: bool) {
        self.extend_from(r, r, bits, signed);
    }
    /// d = the low `bits` of s, sign/zero extended: one instruction, no copy first (movzx / movsx
    /// read any source register)
    fn extend_from(&mut self, d: u8, s: u8, bits: u8, signed: bool) {
        let p = self.pos();
        match (bits, signed) {
            (8, true) => {
                self.rex(true, d, 0, s, s >= 4);
                self.byte(0x0f);
                self.byte(0xbe);
                self.modrm_rr(d, s);
            }
            (8, false) => self.movzx8(d, s),
            (16, true) => {
                self.rex(true, d, 0, s, false);
                self.byte(0x0f);
                self.byte(0xbf);
                self.modrm_rr(d, s);
            }
            (16, false) => {
                // movzx r32, r16 (zero-extends to 64)
                self.rex(false, d, 0, s, false);
                self.byte(0x0f);
                self.byte(0xb7);
                self.modrm_rr(d, s);
            }
            (32, true) => {
                // movsxd r64, r32
                self.rex(true, d, 0, s, false);
                self.byte(0x63);
                self.modrm_rr(d, s);
            }
            (32, false) => {
                // mov r32, r32 zero-extends
                self.rex(false, s, 0, d, false);
                self.byte(0x89);
                self.modrm_rr(s, d);
            }
            _ => self.mov_rr(d, s),
        }
        self.neutral(p);
    }
    fn load_ext(&mut self, dst: u8, base: u8, disp: i32, bytes: u8, signed: bool) {
        match (bytes, signed) {
            // (zero extension: the 32-bit form, which zero-extends to 64, needs no REX.W)
            (1, s) => {
                self.rex(s, dst, 0, base, false);
                self.byte(0x0f);
                self.byte(if s { 0xbe } else { 0xb6 });
                self.modrm_mem(dst, base, disp);
            }
            (2, s) => {
                self.rex(s, dst, 0, base, false);
                self.byte(0x0f);
                self.byte(if s { 0xbf } else { 0xb7 });
                self.modrm_mem(dst, base, disp);
            }
            (4, true) => {
                self.rex(true, dst, 0, base, false);
                self.byte(0x63);
                self.modrm_mem(dst, base, disp);
            }
            (4, false) => {
                self.rex(false, dst, 0, base, false);
                self.byte(0x8b);
                self.modrm_mem(dst, base, disp);
            }
            _ => self.load64(dst, base, disp),
        }
    }
    /// mov [base + disp], imm (imm32 sign-extended for 8 bytes)
    fn store_imm(&mut self, base: u8, disp: i32, k: i64, bytes: u8) {
        if bytes == 2 {
            self.byte(0x66);
        }
        self.rex(bytes == 8, 0, 0, base, false);
        self.byte(if bytes == 1 { 0xc6 } else { 0xc7 });
        self.modrm_mem(0, base, disp);
        match bytes {
            1 => self.byte(k as u8),
            2 => {
                self.byte(k as u8);
                self.byte((k >> 8) as u8);
            }
            _ => self.u32(k as i32 as u32),
        }
    }
    fn store_n(&mut self, base: u8, disp: i32, src: u8, bytes: u8) {
        match bytes {
            1 => {
                self.rex(false, src, 0, base, src >= 4);
                self.byte(0x88);
                self.modrm_mem(src, base, disp);
            }
            2 => {
                self.byte(0x66);
                self.rex(false, src, 0, base, false);
                self.byte(0x89);
                self.modrm_mem(src, base, disp);
            }
            4 => {
                self.rex(false, src, 0, base, false);
                self.byte(0x89);
                self.modrm_mem(src, base, disp);
            }
            _ => self.store64(base, disp, src),
        }
    }
    fn push(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0x50 + (r & 7));
    }
    fn pop(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0x58 + (r & 7));
    }
    fn sub_rsp(&mut self, n: u32) {
        if n == 0 {
            return;
        }
        self.byte(0x48);
        if n < 128 {
            self.byte(0x83);
            self.modrm_rr(5, RSP);
            self.byte(n as u8);
        } else {
            self.byte(0x81);
            self.modrm_rr(5, RSP);
            self.u32(n);
        }
    }
    fn call_r(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0xff);
        self.modrm_rr(2, r);
    }
    fn call_mem(&mut self, base: u8, disp: i32) {
        self.rex(false, 0, 0, base, false);
        self.byte(0xff);
        self.modrm_mem(2, base, disp);
    }
    fn jmp_mem(&mut self, base: u8, disp: i32) {
        self.rex(false, 0, 0, base, false);
        self.byte(0xff);
        self.modrm_mem(4, base, disp);
    }
    fn jmp_r(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0xff);
        self.modrm_rr(4, r);
    }
    fn ret(&mut self) {
        self.byte(0xc3);
    }
    fn ud2(&mut self) {
        self.byte(0x0f);
        self.byte(0x0b);
    }
    /// jmp rel32; returns the patch position
    fn jmp32(&mut self) -> usize {
        self.byte(0xe9);
        let p = self.pos();
        self.u32(0);
        p
    }
    fn jcc32(&mut self, cc: u8) -> usize {
        self.byte(0x0f);
        self.byte(0x80 | cc);
        let p = self.pos();
        self.u32(0);
        p
    }
    /// `n` bytes of padding as multi-byte nops (the recommended 1..9-byte forms)
    fn nops(&mut self, mut n: usize) {
        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while n > 0 {
            let k = n.min(9);
            self.b.extend_from_slice(NOPS[k - 1]);
            n -= k;
        }
    }
    fn patch(&mut self, at: usize, target: usize) {
        let rel = target as i64 - (at as i64 + 4);
        // rel32 (jmp / jcc / rip-relative pool loads): +-2 GB, never truncated
        assert!(rel >= i32::MIN as i64 && rel <= i32::MAX as i64, "x64 rel32 out of range: {}", rel);
        self.b[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
    }

    /// One naturally aligned entry per bit pattern. Drain in place so the
    /// thread's emission scratch retains its allocation.
    fn literals<T: Copy + Eq + std::hash::Hash, const N: usize>(&mut self, pool: &mut Vec<(usize, T)>, bytes: fn(T) -> [u8; N]) -> usize {
        if pool.is_empty() {
            return 1;
        }
        while self.pos() % N != 0 {
            self.byte(0xcc);
        }
        let mut placed = FxHashMap::default();
        for (at, bits) in pool.drain(..) {
            let addr = *placed.entry(bits).or_insert_with(|| {
                let addr = self.pos();
                self.b.extend_from_slice(&bytes(bits));
                addr
            });
            self.patch(at, addr);
        }
        N
    }

    // ---- SSE: `pfx` F2 (sd) / F3 (ss) / 66

    fn sse_rr(&mut self, pfx: u8, op: u8, dst: u8, src: u8, w: bool) {
        if pfx != 0 {
            self.byte(pfx);
        }
        self.rex(w, dst, 0, src, false);
        self.byte(0x0f);
        self.byte(op);
        self.modrm_rr(dst, src);
    }
    fn sse_rip(&mut self, pfx: u8, op: u8, xd: u8) -> usize {
        self.byte(pfx);
        self.rex(false, xd, 0, 0, false);
        self.byte(0x0f);
        self.byte(op);
        self.byte(((xd & 7) << 3) | 5);
        let at = self.pos();
        self.u32(0);
        at
    }
    fn sse_rm(&mut self, pfx: u8, op: u8, reg: u8, base: u8, disp: i32) {
        if reg >= 16 {
            // movups / movss / movsd load and store: vmovups / vmovss / vmovsd (EVEX)
            assert!(matches!(op, 0x10 | 0x11), "x64: sse op {:#x} with xmm{}", op, reg);
            let (pp, w) = match pfx { 0 => (0, false), 0xf3 => (2, false), 0xf2 => (3, true), _ => panic!("x64: sse prefix {:#x} with xmm{}", pfx, reg) };
            self.evex_m(pp, 1, w, false, op, reg, 0, base, disp);
            return;
        }
        if pfx != 0 {
            self.byte(pfx);
        }
        self.rex(false, reg, 0, base, false);
        self.byte(0x0f);
        self.byte(op);
        self.modrm_mem(reg, base, disp);
    }
    /// [pfx] [rex] 0F esc op /r (esc 0x38 / 0x3A), memory form [base + disp] (or the pending SIB)
    fn sse_ext_m(&mut self, pfx: u8, esc: u8, op: u8, reg: u8, base: u8, disp: i32) {
        if pfx != 0 {
            self.byte(pfx);
        }
        self.rex(false, reg, 0, base, false);
        self.byte(0x0f);
        self.byte(esc);
        self.byte(op);
        self.modrm_mem(reg, base, disp);
    }
    /// [pfx] [rex] 0F esc op /r (esc 0x38 / 0x3A), register form
    fn sse_ext(&mut self, pfx: u8, esc: u8, op: u8, reg: u8, rm: u8) {
        if pfx != 0 {
            self.byte(pfx);
        }
        self.rex(false, reg, 0, rm, false);
        self.byte(0x0f);
        self.byte(esc);
        self.byte(op);
        self.modrm_rr(reg, rm);
    }
    /// 66 [rex.w] 0F [esc] op /r with an explicit REX.W (mixed xmm / general register forms)
    fn sse_w(&mut self, esc: u8, op: u8, reg: u8, rm: u8, w: bool) {
        self.byte(0x66);
        self.rex(w, reg, 0, rm, false);
        self.byte(0x0f);
        if esc != 0 {
            self.byte(esc);
        }
        self.byte(op);
        self.modrm_rr(reg, rm);
    }
    /// 66 0F op /ext ib: the shift-by-immediate groups (71 w, 72 d, 73 q / byte shifts)
    fn sse_grp_imm(&mut self, op: u8, ext: u8, rm: u8, imm: u8) {
        self.byte(0x66);
        self.rex(false, 0, 0, rm, false);
        self.byte(0x0f);
        self.byte(op);
        self.modrm_rr(ext, rm);
        self.byte(imm);
    }
    /// VEX (3-byte) register form, 128-bit: map 1 = 0F, 2 = 0F38, 3 = 0F3A; pp 1 = 66
    fn vex_rr(&mut self, pp: u8, map: u8, w: bool, op: u8, reg: u8, vvvv: u8, rm: u8) {
        if reg >= 16 || vvvv >= 16 || rm >= 16 {
            let ew = evex_direct(pp, map, op).unwrap_or_else(|| panic!("x64: vex op {:#x} (pp {} map {}) with xmm{} {} {}", op, pp, map, reg, vvvv, rm));
            self.evex_rr(pp, map, ew, false, op, reg, vvvv, rm);
            return;
        }
        self.note_vex(pp, map, op, false, true);
        self.byte(0xc4);
        self.byte(((!(reg >> 3) & 1) << 7) | (1 << 6) | ((!(rm >> 3) & 1) << 5) | map);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | pp);
        self.byte(op);
        self.modrm_rr(reg, rm);
    }
    /// VEX register form, or EVEX (same opcode, W given) when a register is xmm16..31: for ops
    /// whose EVEX encoding exists with the same W (scalar FMA, ...)
    fn vex_rr_any(&mut self, pp: u8, map: u8, w: bool, op: u8, reg: u8, vvvv: u8, rm: u8) {
        if reg >= 16 || vvvv >= 16 || rm >= 16 {
            self.evex_rr(pp, map, w, false, op, reg, vvvv, rm);
        } else {
            self.vex_rr(pp, map, w, op, reg, vvvv, rm);
        }
    }
    /// VEX (3-byte) register form with the vector length: `y` = 256-bit (L = 1)
    fn vex_l(&mut self, pp: u8, map: u8, w: bool, y: bool, op: u8, reg: u8, vvvv: u8, rm: u8) {
        if (reg >= 16 || rm >= 16) && pp == 0 && map == 1 && op == 0x28 && vvvv == 0 {
            // vmovaps ymm, ymm (EVEX)
            self.evex_rr(0, 1, w, y, 0x28, reg, 0, rm);
            return;
        }
        assert!(vvvv < 16, "x64: vvvv {}", vvvv);
        self.note_vex(pp, map, op, y, true);
        self.byte(0xc4);
        self.byte(((!(reg >> 3) & 1) << 7) | (1 << 6) | ((!(rm >> 3) & 1) << 5) | map);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | ((y as u8) << 2) | pp);
        self.byte(op);
        self.modrm_rr(reg, rm);
    }
    /// VEX (3-byte) [base + disp] form with the vector length (an index from `sib` too)
    fn vex_lm(&mut self, pp: u8, map: u8, w: bool, y: bool, op: u8, reg: u8, vvvv: u8, base: u8, disp: i32) {
        if reg >= 16 {
            // vmovups ymm/xmm load and store (EVEX)
            assert!(pp == 0 && map == 1 && vvvv == 0 && matches!(op, 0x10 | 0x11), "x64: vex op {:#x} with xmm{}", op, reg);
            self.evex_m(0, 1, w, y, op, reg, 0, base, disp);
            return;
        }
        assert!(vvvv < 16, "x64: vvvv {}", vvvv);
        self.note_vex(pp, map, op, y, false);
        let x = self.sib.map_or(0, |s| s.0);
        self.byte(0xc4);
        self.byte(((!(reg >> 3) & 1) << 7) | ((!(x >> 3) & 1) << 6) | ((!(base >> 3) & 1) << 5) | map);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | ((y as u8) << 2) | pp);
        self.byte(op);
        self.modrm_mem(reg, base, disp);
    }
    /// VEX.LIG.66.0F38.W{0,1} op reg, vvvv, [base + disp]: the scalar FMA with c from memory
    fn vex_m_fma(&mut self, w: bool, op: u8, reg: u8, vvvv: u8, base: u8, disp: i32) {
        if reg >= 16 || vvvv >= 16 {
            self.evex_m(1, 2, w, false, op, reg, vvvv, base, disp);
            return;
        }
        self.note_vex(1, 2, op, false, false);
        let x = self.sib.map_or(0, |s| s.0);
        self.byte(0xc4);
        self.byte(((!(reg >> 3) & 1) << 7) | ((!(x >> 3) & 1) << 6) | ((!(base >> 3) & 1) << 5) | 2);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | 1);
        self.byte(op);
        self.modrm_mem(reg, base, disp);
    }
    /// vzeroupper: no dirty upper ymm state into code using legacy SSE (callees, callers)
    fn vzeroupper(&mut self) {
        self.isa.avx = true;
        self.byte(0xc5);
        self.byte(0xf8);
        self.byte(0x77);
    }
    /// What a VEX instruction needs (`isa`): the general-register forms BMI1 / BMI2 alone; every
    /// other one AVX, the fused multiply-adds FMA3 too, and AVX2 the integer ops on ymm, the lane
    /// permutes and 128-bit moves of the integer domain, the per-lane shifts and the broadcasts
    /// from a register or of integers (at any width). `from_reg`: a register source operand.
    fn note_vex(&mut self, pp: u8, map: u8, op: u8, y: bool, from_reg: bool) {
        match (map, op, pp) {
            (2, 0xf2 | 0xf3, 0) | (2, 0xf7, 0) => {
                self.isa.bmi1 = true;
                return;
            }
            (2, 0xf5 | 0xf6 | 0xf7, _) | (3, 0xf0, 3) => {
                self.isa.bmi2 = true;
                return;
            }
            _ => {}
        }
        self.isa.avx = true;
        let avx2 = match (map, pp) {
            (2, 1) => match op {
                0x96..=0xbf => {
                    self.isa.fma = true;
                    false
                }
                0x16 | 0x36 | 0x45..=0x47 | 0x58..=0x5a | 0x78 | 0x79 | 0x8c | 0x8e | 0x90..=0x93 => true,
                0x18 | 0x19 => from_reg,
                0x00..=0x0b | 0x1c..=0x1e | 0x20..=0x25 | 0x28..=0x2b | 0x30..=0x35 | 0x37..=0x40 => y,
                _ => false,
            },
            (3, 1) => matches!(op, 0x00..=0x02 | 0x38 | 0x39 | 0x46) || (y && matches!(op, 0x0e | 0x0f | 0x42 | 0x4c)),
            // the integer ops of 66 0F (not its moves, float and conversion forms)
            (1, 1) => y && matches!(op, 0x60..=0x6d | 0x70..=0x76 | 0xd1..=0xd5 | 0xd7..=0xe5 | 0xe8..=0xf6 | 0xf8..=0xfe),
            (1, 2 | 3) => y && op == 0x70,
            _ => false,
        };
        self.isa.avx2 |= avx2;
    }
    /// VEX (3-byte) [rip + disp32] form, 128-bit; returns the disp32 patch position
    fn vex_rip(&mut self, pp: u8, map: u8, w: bool, op: u8, reg: u8, vvvv: u8) -> usize {
        assert!(reg < 16 && vvvv < 16, "x64: register {} {} in a VEX encoding", reg, vvvv);
        self.note_vex(pp, map, op, false, false);
        self.byte(0xc4);
        self.byte(((!(reg >> 3) & 1) << 7) | (1 << 6) | (1 << 5) | map);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | pp);
        self.byte(op);
        self.byte(((reg & 7) << 3) | 5);
        let at = self.pos();
        self.u32(0);
        at
    }
    fn movf_rr(&mut self, f64_: bool, dst: u8, src: u8) {
        if dst != src {
            if dst >= 16 || src >= 16 {
                // vmovaps xmm, xmm (EVEX: xmm16..31)
                self.evex_rr(0, 1, false, false, 0x28, dst, 0, src);
            } else {
                // movaps xmm, xmm (full register copy)
                self.sse_rr(0, 0x28, dst, src, false);
            }
        }
        let _ = f64_;
    }
    /// EVEX prefix (62 P0 P1 P2), no broadcast: `reg` and `vvvv` up to 31; `x` / `b` = the index /
    /// base (or rm) whose bit 3 is EVEX.X / EVEX.B (a register rm's bit 4 goes in as `x`'s bit 3).
    /// `vl`: the vector length (0 = xmm, 1 = ymm, 2 = zmm: EVEX.L'L); `aaa`: the opmask register
    /// (0 = none), `zeroing`: its masked-off lanes become 0 (EVEX.z; a load or register form only).
    fn evex_prefix(&mut self, pp: u8, map: u8, w: bool, vl: u8, aaa: u8, zeroing: bool, reg: u8, vvvv: u8, x: u8, b: u8) {
        debug_assert!(vl < 3 && aaa < 8);
        self.used_features |= IrFeature::SimdAvx512.bit();
        self.isa.avx512 = true;
        self.byte(0x62);
        self.byte(((!(reg >> 3) & 1) << 7) | ((!(x >> 3) & 1) << 6) | ((!(b >> 3) & 1) << 5) | ((!(reg >> 4) & 1) << 4) | map);
        self.byte(((w as u8) << 7) | ((!vvvv & 15) << 3) | (1 << 2) | pp);
        self.byte(((zeroing as u8) << 7) | (vl << 5) | ((!(vvvv >> 4) & 1) << 3) | (aaa & 7));
    }
    /// EVEX register form: op reg, [vvvv,] rm (each 0..31)
    fn evex_rr(&mut self, pp: u8, map: u8, w: bool, y: bool, op: u8, reg: u8, vvvv: u8, rm: u8) {
        self.evex_rrk(pp, map, w, y as u8, 0, false, op, reg, vvvv, rm);
    }
    /// `evex_rr` with the vector length `vl` and opmask `aaa` / `zeroing` (`evex_prefix`)
    fn evex_rrk(&mut self, pp: u8, map: u8, w: bool, vl: u8, aaa: u8, zeroing: bool, op: u8, reg: u8, vvvv: u8, rm: u8) {
        // for a register rm, EVEX.X carries its bit 4 and EVEX.B its bit 3
        self.evex_prefix(pp, map, w, vl, aaa, zeroing, reg, vvvv, (rm >> 4) << 3, rm);
        self.byte(op);
        self.byte(0xc0 | ((reg & 7) << 3) | (rm & 7));
    }
    /// vmovaps zmm dst, zmm src (EVEX.512.0F.W0 28 /r): the whole 512-bit register
    fn zmov_rr(&mut self, dst: u8, src: u8) {
        if dst != src {
            self.evex_rrk(0, 1, false, 2, 0, false, 0x28, dst, 0, src);
        }
    }
    /// vmovups zmm x, [base + disp] (`store`: vmovups [base + disp], zmm x; EVEX.512.0F.W0 10 /
    /// 11; an index from `sib` too). Unaligned: a 64-byte spill slot sits on 64 bytes of the
    /// spill area, which need not be 64 bytes of memory.
    fn zmov_m(&mut self, store: bool, x: u8, base: u8, disp: i32) {
        self.evex_mk(0, 1, false, 2, 0, false, if store { 0x11 } else { 0x10 }, x, 0, base, disp);
    }
    /// EVEX [rip + disp32] form; returns the disp32 patch position
    fn evex_rip(&mut self, pp: u8, map: u8, w: bool, op: u8, reg: u8, vvvv: u8) -> usize {
        self.evex_rip_vl(pp, map, w, 0, op, reg, vvvv)
    }
    /// `evex_rip` with the vector length `vl` (`evex_prefix`)
    fn evex_rip_vl(&mut self, pp: u8, map: u8, w: bool, vl: u8, op: u8, reg: u8, vvvv: u8) -> usize {
        assert!(self.sib.is_none());
        self.evex_prefix(pp, map, w, vl, 0, false, reg, vvvv, 0, 0);
        self.byte(op);
        self.byte(((reg & 7) << 3) | 5);
        let at = self.pos();
        self.u32(0);
        at
    }
    /// EVEX [base + disp] form (an index from `sib` too). The displacement is always a disp32 (or
    /// none): EVEX's disp8 is scaled by the operand size (disp8*N), which this encoder does not track.
    fn evex_m(&mut self, pp: u8, map: u8, w: bool, y: bool, op: u8, reg: u8, vvvv: u8, base: u8, disp: i32) {
        self.evex_mk(pp, map, w, y as u8, 0, false, op, reg, vvvv, base, disp);
    }
    /// `evex_m` with the vector length `vl` and opmask `aaa` / `zeroing` (`evex_prefix`)
    fn evex_mk(&mut self, pp: u8, map: u8, w: bool, vl: u8, aaa: u8, zeroing: bool, op: u8, reg: u8, vvvv: u8, base: u8, disp: i32) {
        let ix = self.sib.map_or(0, |s| s.0);
        assert!(base < 16 && ix < 16, "x64: evex base {} index {}", base, ix);
        self.evex_prefix(pp, map, w, vl, aaa, zeroing, reg, vvvv, ix, base);
        self.byte(op);
        let r = (reg & 7) << 3;
        if let Some((ix, sh)) = self.sib.take() {
            let sib = (sh << 6) | ((ix & 7) << 3) | (base & 7);
            if disp == 0 && base & 7 != 5 {
                self.byte(r | 4);
                self.byte(sib);
            } else {
                self.byte(0x80 | r | 4);
                self.byte(sib);
                self.u32(disp as u32);
            }
            return;
        }
        let bb = base & 7;
        if disp == 0 && bb != 5 {
            self.byte(r | bb);
        } else {
            self.byte(0x80 | r | bb);
        }
        if bb == 4 {
            self.byte(0x24);
        }
        if !(disp == 0 && bb != 5) {
            self.u32(disp as u32);
        }
    }
    /// kmovw / kmovd / kmovq k, r (VEX.L0.0F.W0 92, VEX.L0.F2.0F.W0 92, VEX.L0.F2.0F.W1 92): the
    /// low 16, 32 or 64 bits of general register r as opmask k, as `lanes` lanes need (kmovw:
    /// AVX-512F; kmovd / kmovq: AVX-512BW). Returns the bits moved.
    fn kmov_kr(&mut self, k: u8, r: u8, lanes: u32) -> u32 {
        let (pp, w, bits) = match lanes {
            0..=16 => (0, false, 16),
            17..=32 => (3, false, 32),
            _ => (3, true, 64),
        };
        self.isa.avx512 = true;
        self.isa.avx512bw |= bits > 16;
        self.byte(0xc4);
        self.byte(0xc0 | ((!(r >> 3) & 1) << 5) | 1);
        self.byte(((w as u8) << 7) | (15 << 3) | pp);
        self.byte(0x92);
        self.byte(0xc0 | ((k & 7) << 3) | (r & 7));
        bits
    }
    /// vmovdqu8 / 16 / 32 / 64 (by lane width `w`; 8 and 16 are AVX-512BW) under opmask k1, `vl` as
    /// `evex_prefix`: a store `[base + disp] {k1} = reg` (F3/F2 0F 7F), else the zero-masking load
    /// `reg {k1}{z} = [base + disp]` (0F 6F). The lanes k1 leaves out are not accessed.
    fn vmovdqu_k1(&mut self, w: VW, vl: u8, store: bool, reg: u8, base: u8, disp: i32) {
        let (pp, ew) = match w {
            VW::B => (3, false),
            VW::H => (3, true),
            VW::S => (2, false),
            VW::D => (2, true),
        };
        self.isa.avx512bw |= pp == 3;
        self.evex_mk(pp, 1, ew, vl, 1, !store, if store { 0x7f } else { 0x6f }, reg, 0, base, disp);
    }
    fn loadf(&mut self, f64_: bool, dst: u8, base: u8, disp: i32) {
        self.sse_rm(if f64_ { 0xf2 } else { 0xf3 }, 0x10, dst, base, disp);
    }
    fn storef(&mut self, f64_: bool, base: u8, disp: i32, src: u8) {
        self.sse_rm(if f64_ { 0xf2 } else { 0xf3 }, 0x11, src, base, disp);
    }
    /// movq xmm, r64 (or movd for 32 bits)
    fn movq_xr(&mut self, x: u8, r: u8, w: bool) {
        if x >= 16 {
            // vmovq / vmovd xmm, r (EVEX.128.66.0F.W{1,0} 6E /r)
            self.evex_rr(1, 1, w, false, 0x6e, x, 0, r);
            return;
        }
        self.sse_rr(0x66, 0x6e, x, r, w);
    }
    /// movq r64, xmm (or movd)
    fn movq_rx(&mut self, r: u8, x: u8, w: bool) {
        if x >= 16 {
            // vmovq / vmovd r, xmm (EVEX.128.66.0F.W{1,0} 7E /r: reg = xmm, rm = gpr)
            self.evex_rr(1, 1, w, false, 0x7e, x, 0, r);
            return;
        }
        // 66 REX.W 0F 7E /r : reg = xmm, rm = gpr
        self.byte(0x66);
        self.rex(w, x, 0, r, false);
        self.byte(0x0f);
        self.byte(0x7e);
        self.modrm_rr(x, r);
    }
    /// `xorps x, x` before an instruction that writes only x's low lane: breaks the false
    /// dependency on x's old value (a loop-carried latency chain otherwise)
    fn break_dep(&mut self, x: u8, src: u8) {
        if x != src {
            self.sse_rr(0, 0x57, x, x, false);
        }
    }
    fn roundf(&mut self, f64_: bool, dst: u8, src: u8, mode: u8) {
        self.break_dep(dst, src);
        self.byte(0x66);
        self.rex(false, dst, 0, src, false);
        self.byte(0x0f);
        self.byte(0x3a);
        self.byte(if f64_ { 0x0b } else { 0x0a });
        self.modrm_rr(dst, src);
        self.byte(mode | 8);
    }
}

// condition codes
const CC_O: u8 = 0;
const CC_B: u8 = 2;
const CC_AE: u8 = 3;
const CC_E: u8 = 4;
const CC_NE: u8 = 5;
const CC_BE: u8 = 6;
const CC_A: u8 = 7;
const CC_P: u8 = 0xa;
const CC_NP: u8 = 0xb;
const CC_L: u8 = 0xc;
const CC_GE: u8 = 0xd;
const CC_LE: u8 = 0xe;
const CC_G: u8 = 0xf;

fn icc(c: Cond, signed: bool) -> u8 {
    match (c, signed) {
        (Cond::Eq, _) => CC_E,
        (Cond::Ne, _) => CC_NE,
        (Cond::Lt, true) => CC_L,
        (Cond::Le, true) => CC_LE,
        (Cond::Gt, true) => CC_G,
        (Cond::Ge, true) => CC_GE,
        (Cond::Lt, false) => CC_B,
        (Cond::Le, false) => CC_BE,
        (Cond::Gt, false) => CC_A,
        (Cond::Ge, false) => CC_AE,
    }
}

/// The 128-bit / scalar VEX three-operand ops whose EVEX form (AVX-512F / VL, same opcode) the
/// emitter writes when an operand is in xmm16..31: Some(EVEX.W). Float add/mul/sub/div/min/max
/// (ps/pd/ss/sd: W1 for the double forms) and the dword/qword integer and/add/sub/or/xor/andn.
fn evex_direct(pp: u8, map: u8, op: u8) -> Option<bool> {
    match (map, pp, op) {
        (1, _, 0x58 | 0x59 | 0x5c | 0x5e | 0x5d | 0x5f) => Some(pp == 1 || pp == 3),
        (1, 1, 0xfe | 0xfa | 0xdb | 0xdf | 0xeb | 0xef) => Some(false),
        (1, 1, 0xd4 | 0xfb) => Some(true),
        // vinsertps (EVEX.128.66.0F3A.W0 21)
        (3, 1, 0x21) => Some(false),
        // vpshufd (EVEX.128.66.0F.W0 70 /r ib; no vvvv operand)
        (1, 1, 0x70) => Some(false),
        _ => None,
    }
}

/// rcx and rdx as an instruction's own scratch: divisions and multiply-high (rdx:rax), variable
/// shifts (cl), conversions, cmpxchg loops. Values live there go to other registers.
/// xmm0 / xmm1 (bits 32, 33) likewise for every instruction whose emitter may use them as fixed
/// temporaries: all but `keeps_xmm01`. The allocator keeps a float value out of a clobbered
/// register over the whole instruction (its operands and results included).
fn x64_clobbers(options: &relax_session::Options, f: &Func, i: &Inst) -> u64 {
    let xmm01 = if keeps_xmm01(options, f, i) { 0 } else { (1 << 32) | (1 << 33) };
    let rax = if keeps_rax(options, f, i) { 0 } else { 1 << RAX };
    xmm01 | rax | x64_int_clobbers(options, i)
}

fn avx_f64vec(options: &relax_session::Options) -> bool {
    host_avx(options) && !crate::stats::opt_off(options, "-x64f64vec")
}

/// The new 128-bit unary and broadcast forms have no implicit scratch operands.
fn direct_float_op(op: VX) -> bool {
    matches!(op, VX::FAbs(VW::S | VW::D) | VX::FNeg(VW::S | VW::D)
        | VX::FSqrt(VW::S | VW::D, NanBits::Host | NanBits::Intel) | VX::Splat(VW::D))
}

/// C calls that stage aggregate arguments or results through rax in Gen::copy_bytes.
fn c_call_uses_copy_bytes(sig: &CSig) -> bool {
    if sig.ret.is_none() && sig.args.iter().all(|a| matches!(a, CArg::Scalar(_))) {
        return false;
    }
    let plan = cabi::plan(sig, sig.conv.target());
    matches!(plan.ret, RetPlan::Parts(_)) || plan.args.iter().any(|a| matches!(a, ArgPlan::Parts(_) | ArgPlan::Stack(..)))
}

/// Whether rax can hold an operand, result, or live value at this instruction. Ordinary calls
/// save live values before staging arguments and restore them after the result moves.
fn keeps_rax(options: &relax_session::Options, f: &Func, i: &Inst) -> bool {
    match i {
        // (the rdx:rax operations read their dividend / multiplicand there: Gen::rdx_rax_op)
        Inst::IBinI(op, ..) => !matches!(op, IOp::Div | IOp::Rem | IOp::MulHi),
        Inst::Iconst(..) | Inst::ICmpI(..) | Inst::ICmp(..) | Inst::IBit(..) | Inst::INeg(..) | Inst::INot(..) => true,
        Inst::IBin(IOp::Shl | IOp::Shr | IOp::Rotl, ..) if !crate::stats::opt_off(options, "-x64clobber") => true,
        Inst::IBin(op, ..) => matches!(op, IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul) || (matches!(op, IOp::Shl | IOp::Shr) && host_bmi2(options)),
        Inst::Addr(..) | Inst::AtomicLoad(..) => !crate::stats::opt_off(options, "-x64clobber"),
        Inst::AtomicStore(_, ord, ..) => *ord != AtomOrd::SeqCst && !crate::stats::opt_off(options, "-x64clobber"),
        Inst::Call(c, ..) if !crate::stats::opt_off(options, "-x64clobber") => match c {
            Callee::Fn(_) | Callee::Part(_) | Callee::Indirect(_) | Callee::Host(_) => true,
            Callee::CFn(_, sig) | Callee::CHost(_, sig) | Callee::CIndirect(_, sig) => !c_call_uses_copy_bytes(sig),
            Callee::Asm(_) => false,
        },
        Inst::SlotAddr(..) | Inst::FnAddr(..) | Inst::Mov(..) | Inst::Load(..) | Inst::Store(..) | Inst::LoadX(..) | Inst::StoreX(..) => true,
        Inst::Conv(Conv::IntToInt(_), ..) | Inst::Sel(..) | Inst::SelCmp(..) => true,
        // scalar float arithmetic (Gen::inst arms and Gen::fma): float registers, r10 / r11 only;
        // vector ops (Gen::vinst, index_operands) and int <-> float conversions use rax
        Inst::Fconst(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::FMulAdd(..) => true,
        Inst::VX(op, d, ..) => f.vregs[d.0 as usize] == Cls::V128 && direct_float_op(*op) && avx_f64vec(options),
        _ => false,
    }
}

/// The instructions whose emitter arms (and the helpers they call) never name xmm0 / xmm1: they
/// reach float registers only through use_f / def_f / fin_f and the scratch registers XS / XS2.
/// Checked against `Gen::inst` arm by arm; anything not listed clobbers xmm0 / xmm1.
fn keeps_xmm01(options: &relax_session::Options, f: &Func, i: &Inst) -> bool {
    let y = |v: &VReg| matches!(f.vregs[v.0 as usize], Cls::V256 | Cls::V512);
    match i {
        Inst::Iconst(..) | Inst::IBinI(..) | Inst::ICmpI(..) | Inst::ICmp(..) | Inst::IBin(..) | Inst::IBit(..) | Inst::INeg(..) | Inst::INot(..) => true,
        Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::Mov(..) | Inst::Load(..) | Inst::Store(..) | Inst::LoadX(..) | Inst::StoreX(..) => true,
        Inst::Fconst(..) | Inst::VLoad(..) | Inst::VStore(..) | Inst::VLoadX(..) | Inst::VStoreX(..) | Inst::VConst(..) => true,
        Inst::VMaskLoad(..) | Inst::VMaskStore(..) => true,
        // the NaN-correct min / max uses xmm0 / xmm1 (and the constant-operand form is chosen later)
        Inst::FBin(op, ..) => !matches!(op, FOp::Min | FOp::Max),
        // round-half-away builds its addend in xmm0; the sign masks, sqrt and roundss do not
        Inst::FUnary(op, ..) => *op != FUn::RoundAway,
        Inst::FCmp(..) => true,
        // Gen::fma's VEX / EVEX form (the destination register or XS takes a)
        Inst::FMulAdd(..) => options.cpu.avx,
        // Gen::vinst's vinsertps form
        Inst::VInsert(_, _, _, s) => options.cpu.avx && f.vregs[s.0 as usize] != Cls::I,
        // the 128-bit float lane ops that go straight to v3's VEX / EVEX three-operand form
        Inst::VX(op, d, ..) if options.cpu.avx && !y(d) => direct_float_op(*op) && avx_f64vec(options) || matches!(
            op,
            VX::FAdd(VW::S | VW::D, NanBits::Host | NanBits::Intel)
                | VX::FSub(VW::S | VW::D, NanBits::Host | NanBits::Intel)
                | VX::FMul(VW::S | VW::D, NanBits::Host | NanBits::Intel)
                | VX::FDiv(VW::S | VW::D, NanBits::Host | NanBits::Intel)
                | VX::FMinLt(VW::S | VW::D)
                | VX::FMaxGt(VW::S | VW::D)
        ),
        _ => false,
    }
}

fn avx_int_to_float(options: &relax_session::Options) -> bool {
    host_avx(options) && options.target != "x86_64-unknown-none" && !crate::stats::opt_off(options, "-xinttof")
}

fn x64_int_clobbers(options: &relax_session::Options, i: &Inst) -> u64 {
    match i {
        Inst::IBin(IOp::Shl | IOp::Shr | IOp::Bzhi, _, _, _, _) if host_bmi2(options) => 0,
        Inst::IBin(IOp::Shl | IOp::Shr | IOp::Rotl | IOp::Bzhi, ..) if !crate::stats::opt_off(options, "-x64clobber") => 1 << RCX,
        Inst::IBin(IOp::Div | IOp::Rem | IOp::MulHi, ..) | Inst::IBinI(IOp::Div | IOp::Rem | IOp::MulHi, ..) if !crate::stats::opt_off(options, "-x64clobber") => 1 << RDX,
        // of the conversions only u64 -> float works in rcx / rdx (halve with a sticky bit); a
        // movzx / movsx clobbering them pushed byte casts out of rcx / rdx and into spill slots
        Inst::Conv(Conv::IntToF(from, _), _, _) if from.bits == 64 && !from.signed && !(options.cpu.avx512 && avx_int_to_float(options)) => (1 << RCX) | (1 << RDX),
        Inst::Conv(..) => 0,
        Inst::IBin(IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr | IOp::Rotl | IOp::MulHi | IOp::Bzhi, _, _, _, _) | Inst::IBinI(IOp::Div | IOp::Rem | IOp::MulHi, ..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) => (1 << RCX) | (1 << RDX),
        // an asm! block: every register it names (regalloc also keeps its results out of them)
        Inst::Call(Callee::Asm(b), _, _) => b.regs,
        _ => 0,
    }
}

/// BMI2 (shlx / shrx / sarx) on this CPU, unless RELAX_NO_BMI2: the JIT uses what the machine has.
/// RELAX_CHECK_WINDOWS=1: every read of a spill window's register checks it against the value's
/// slot and traps (ud2) when they differ -- finds a window whose register something clobbered.
fn check_windows(options: &relax_session::Options) -> bool {
    options.check_windows
}

pub fn host_bmi2(options: &relax_session::Options) -> bool {
    options.cpu.bmi2 && options.target != "x86_64-unknown-none"
}

pub fn reg_config(options: &relax_session::Options) -> RegConfig {
    let mut flt = Vec::with_capacity(if options.cpu.avx512 { 30 } else { 14 });
    for x in 2..14u8 {
        flt.push(x);
    }
    // xmm0 / xmm1: allocatable except over the instructions that use them as temporaries
    // (x64_clobbers); last among the low registers, which those instructions leave alone
    flt.push(0);
    flt.push(1);
    // AVX-512VL: xmm16..31 (caller-saved in both ABIs). Only EVEX reaches them, so the emitter
    // treats a value there like a spilled one (use_f / def_f / fin_f move it through the
    // instruction's scratch register with an EVEX vmovaps) except for the moves, loads and stores
    // that have EVEX forms here (movf_rr, loadf / storef, movups, vmovups ymm, movq).
    if options.cpu.avx512 {
        for x in 16..32u8 {
            flt.push(x);
        }
    }
    let mut int_caller = Vec::with_capacity(CALLER_SAVED_ALLOC.len() + 3);
    int_caller.extend_from_slice(&CALLER_SAVED_ALLOC);
    if !options.no_rcx {
        int_caller.push(RCX);
        int_caller.push(RDX);
    }
    let defers = match (options.cpu.movbe && !crate::stats::opt_off(options, "-movbe"), x64_bmi1_andn_on(options)) {
        (false, false) => x64_defers,
        (true, false) => x64_defers_movbe,
        (false, true) => x64_defers_bmi1,
        (true, true) => x64_defers_movbe_bmi1,
    };
    RegConfig {
        int_caller, int_callee: CALLEE_SAVED.to_vec(), abi_arg_int: &INT_ARGS, abi_ret_int: &[RAX, RDX],
        flt_caller: flt, flt_callee: Vec::new(), slot_index_free: true, clobbers: Some(x64_clobbers), sym_class: 0,
        store_imm: |k| k == k as i32 as i64, remat_cost: |_| 1, defers,
        fconst_remat: !crate::stats::opt_off(options, "-xfremat"),
        float_windows: !crate::stats::opt_off(options, "-xfwin"),
        pair_cells: false,
    }
}

/// Allocatable registers for a body. c_ret stages integer aggregate parts in rax/rdx.
pub fn reg_config_for_func(options: &relax_session::Options, f: &Func) -> RegConfig {
    let mut cfg = reg_config(options);
    let has_c_int_parts_ret = f.cabi.as_ref().is_some_and(|s| {
        matches!(cabi::plan(s, s.conv.target()).ret, RetPlan::Parts(ref parts) if parts.iter().any(|p| matches!(p.loc, PLoc::Int(_))))
    });
    if !has_c_int_parts_ret && !crate::stats::opt_off(options, "-rax") {
        cfg.int_caller.push(RAX);
    }
    cfg
}

/// RegConfig::defers: the instructions the block loop emits at the next one's position -- a
/// compare whose one use is the next select (flags + cmov), a float load into the next AVX float op
/// / fma / insert as its memory operand, and before a branch on c: `t = x & K; c = t ==/!= 0`
/// (test), `t = load [p + o]; c = t cmp K` (cmp [p + o], K), `s = m >> t; c = s & 1` (bt). The
/// first result is read only by the second. The emitter's own conditions only narrow these
/// shapes; the loop asks this before each deferral.
/// `t = load; c = fcmp x, y` (t one of them) as `ucomiss reg, [mem]`: the load must be the operand
/// the compare reads from r/m -- y for `>`/`>=`/`==`/`!=` (`ucomiss x, y`), x for `<`/`<=`
/// (`ucomiss y, x`); `==`/`!=` are symmetric. (Swapping the operands instead would need the
/// below/carry conditions, which are true for unordered operands.)
fn fload_cmp_ok(cond: Cond, t: VReg, x: VReg, y: VReg) -> bool {
    x != y
        && match cond {
            Cond::Eq | Cond::Ne => x == t || y == t,
            Cond::Lt | Cond::Le => x == t,
            Cond::Gt | Cond::Ge => y == t,
        }
}

/// A bits conversion and lane operation whose integer intermediate can disappear.
fn x64_lane_pair(first: &Inst, second: &Inst) -> Option<VReg> {
    match (first, second) {
        (Inst::VX(VX::Extract(w @ (VW::D | VW::S), _), t, _, _), Inst::Conv(Conv::BitsToF(wide), _, x)) if x == t && *wide == (*w == VW::D) => Some(*t),
        (Inst::Conv(Conv::FToBits(true), t, _), next) if regalloc::vector_build_reads(next, *t) => Some(*t),
        _ => None,
    }
}

fn x64_defers(b: &Block, k: usize, uses: &[u32]) -> bool {
    let once = |t: VReg| uses[t.0 as usize] == 1;
    // into the branch's compare: test x, K / cmp [p + o], K / cmp [p + o], r / ucomiss r, [p + o]
    // (against a register only a 64-bit load: compares read whole registers)
    let (bcmp, ne) = regalloc::branch_compare(b, uses);
    if let Some(cmp) = bcmp {
        if k + 1 == ne {
            return match (&b.insts[k], cmp) {
                (Inst::IBinI(IOp::And, _, t, x, _), Cmp::K(Cond::Eq | Cond::Ne, _, t2, 0)) => x != t && once(*t) && t2 == *t,
                (Inst::Load(Mem::Int(_, _), t, base, _), Cmp::K(_, _, t2, _)) => base != t && once(*t) && t2 == *t,
                (Inst::Load(Mem::Int(sz, _), t, base, _), Cmp::R(_, _, x, y)) => base != t && once(*t) && *sz == 8 && (x == *t) != (y == *t),
                (Inst::Load(Mem::F32 | Mem::F64, t, _, _), Cmp::F(cond, _, x, y)) => once(*t) && fload_cmp_ok(cond, *t, x, y),
                _ => false,
            };
        }
    }
    let n = b.insts.len();
    if k + 1 >= n {
        return false;
    }
    let next = &b.insts[k + 1];
    if x64_lane_pair(&b.insts[k], next).is_some_and(once) {
        return true;
    }
    let branch_on = |c: VReg| matches!(b.term, Term::Branch(c2, _, _) if c2 == c) && once(c) && k + 2 == n;
    match b.insts[k] {
        // into a select on it, or a carry compare into the add of its carry (not the checked add
        // whose overflow the branch reads)
        Inst::ICmp(_, _, d, _, _) | Inst::ICmpI(_, _, d, _, _) | Inst::FCmp(_, _, d, _, _) if once(d) => {
            let checked = matches!(b.term, Term::BranchCmp(Cmp::O(..), ..)) && k + 2 == n;
            matches!(*next, Inst::Sel(_, c, _, _) if c == d) || (!checked && regalloc::carry_compare(&b.insts[k]).is_some() && regalloc::carry_add(next, d).is_some())
        }
        Inst::Load(Mem::F32 | Mem::F64, t, _, _) | Inst::LoadX(Mem::F32 | Mem::F64, t, _, _, _, _) if once(t) => match *next {
            Inst::FBin(_, _, _, x, y) => (x == t) != (y == t),
            Inst::FMulAdd(_, _, _, _, a, b2, c) => b2 != t && (a == t) != (c == t),
            Inst::VInsert(_, _, _, s2) => s2 == t,
            _ => false,
        },
        Inst::IBin(IOp::Shr, it, s, m, t) if it.bits == 64 && !it.signed && m != s && t != s && once(s) => matches!(*next, Inst::IBinI(IOp::And, _, d, s2, 1) if s2 == s && branch_on(d)),
        _ => false,
    }
}

/// `t = load; s = bswap t` with t read only there, as `movbe`: for 8 bytes s is the result; for
/// 2 or 4 the swapped bytes sit at the top of s, so s must be read only by the shift right after
/// that brings them down (a big-endian read: u16::from_be_bytes). Returns the load's bytes and s,
/// which `movbe` leaves holding the shifted-down value.
fn movbe_load(b: &Block, k: usize, uses: &[u32]) -> Option<(u8, VReg)> {
    let (bytes, t, base, index) = match *b.insts.get(k)? {
        Inst::Load(Mem::Int(n, _), t, base, _) => (n, t, base, None),
        Inst::LoadX(Mem::Int(n, _), t, base, index, _, _) => (n, t, base, Some(index)),
        _ => return None,
    };
    if uses[t.0 as usize] != 1 || t == base || index == Some(t) {
        return None;
    }
    let Some(&Inst::IBit(BitOp::Bswap, s, x)) = b.insts.get(k + 1) else { return None };
    if x != t {
        return None;
    }
    match bytes {
        8 => Some((bytes, s)),
        2 | 4 => match b.insts.get(k + 2) {
            Some(&Inst::IBinI(IOp::Shr, it, _, y, n)) if y == s && it.bits == 64 && !it.signed && n == 64 - 8 * bytes as i64 && uses[s.0 as usize] == 1 => Some((bytes, s)),
            _ => None,
        },
        _ => None,
    }
}

/// BMI1 `andn` is enabled ONLY on non-kernel targets (strict no-VEX invariant on `x86_64-unknown-none`).
fn x64_bmi1_andn_on(options: &relax_session::Options) -> bool {
    options.cpu.bmi1 && options.target != "x86_64-unknown-none" && !crate::stats::opt_off(options, "-bmi1")
}

/// `t = !a; d = other & t` (`t` used once, 64-bit or unsigned 32-bit) as BMI1 `andn`.
/// Returns `(type, dest, negated_operand, other_operand)`.
fn x64_bmi1_andn_pair(first: &Inst, next: &Inst, uses: &[u32]) -> Option<(IntTy, VReg, VReg, VReg)> {
    let Inst::INot(it, t, a) = *first else { return None };
    if !(it.bits == 64 || it == U32) || a == t || uses[t.0 as usize] != 1 {
        return None;
    }
    let Inst::IBin(IOp::And, n, d, x, y) = *next else { return None };
    let width_ok = if it.bits == 64 { n.bits == 64 } else { n == U32 };
    if !width_ok || (x == t) == (y == t) {
        return None;
    }
    let other = if x == t { y } else { x };
    Some((it, d, a, other))
}

/// RegConfig::defers with `movbe`: a byte-swapped load reads its address at the swap.
fn x64_defers_movbe(b: &Block, k: usize, uses: &[u32]) -> bool {
    movbe_load(b, k, uses).is_some() || x64_defers(b, k, uses)
}

/// RegConfig::defers with BMI1 `andn`.
fn x64_defers_bmi1(b: &Block, k: usize, uses: &[u32]) -> bool {
    (k + 1 < b.insts.len() && x64_bmi1_andn_pair(&b.insts[k], &b.insts[k + 1], uses).is_some()) || x64_defers(b, k, uses)
}

/// RegConfig::defers with both `movbe` and BMI1 `andn`.
fn x64_defers_movbe_bmi1(b: &Block, k: usize, uses: &[u32]) -> bool {
    movbe_load(b, k, uses).is_some()
        || (k + 1 < b.insts.len() && x64_bmi1_andn_pair(&b.insts[k], &b.insts[k + 1], uses).is_some())
        || x64_defers(b, k, uses)
}

/// `h = mulhi(a, b)` and then `l = a * b` (either operand order) on 64 bits, h no operand of the
/// second.
fn mul_pair(first: &Inst, second: &Inst) -> bool {
    match (first, second) {
        (&Inst::IBin(IOp::MulHi, it, h, a, b), &Inst::IBin(IOp::Mul, low, _, x, y)) => it.bits == 64 && low.bits == 64 && h != a && h != b && ((x, y) == (a, b) || (x, y) == (b, a)),
        _ => false,
    }
}

/// The selects x64 makes on a compare's flags (Gen::sel_on): cmov on any integer compare and on an
/// ordered float one (`a` / `ae`, false when unordered), a float select on any compare. A float
/// `==` / `!=` needs the parity flag too, which one cmov cannot take.
pub fn x64_sel_ok(c: &Cmp, data: Cls) -> bool {
    match (c, data) {
        (Cmp::F(Cond::Eq | Cond::Ne, ..), Cls::I) => false,
        (Cmp::F(..), Cls::I | Cls::F32 | Cls::F64) => true,
        (Cmp::F(..), _) => false,
        _ => true,
    }
}

// ------------------------------------------------------------ code generation

#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchMode {
    Plain,
    TwoPass,
    Compact,
}

#[derive(Clone, Copy)]
enum BranchFragment {
    Jump { op: u8, target: u32 },
    Align { block: usize },
}

#[derive(Clone)]
struct BranchSite {
    raw: usize,
    pos: usize,
    len: usize,
    fragment: BranchFragment,
}

impl BranchSite {
    fn raw_len(&self) -> usize {
        match self.fragment {
            BranchFragment::Jump { op: 0xeb, .. } => 5,
            BranchFragment::Jump { .. } => 6,
            BranchFragment::Align { .. } => 1,
        }
    }
}

fn loop_padding(pos: usize, fit: usize) -> usize {
    let pad = pos.wrapping_neg() % 16;
    if fit > 0 && (pos + pad) % LOOP_LINE + fit > LOOP_LINE {
        pos.wrapping_neg() % LOOP_LINE
    } else {
        pad
    }
}

// Most metadata is in emission order. Inline asm fixups can be out of order.
// The align sentinel separates an offset just before padding from one just after.
struct OffsetCursor<'a> {
    sites: &'a [BranchSite],
    passed: usize,
}
impl OffsetCursor<'_> {
    fn at(&mut self, raw: usize) -> usize {
        let ends_before = |s: &BranchSite| s.raw + s.raw_len() <= raw;
        if self.passed > 0 && !ends_before(&self.sites[self.passed - 1]) {
            self.passed = self.sites.partition_point(ends_before);
        } else {
            while self.passed < self.sites.len() && ends_before(&self.sites[self.passed]) {
                self.passed += 1;
            }
        }
        if self.passed == 0 { return raw; }
        let s = &self.sites[self.passed - 1];
        s.pos + s.len + (raw - (s.raw + s.raw_len()))
    }
}

// Start short and widen only. Every nonfinal sweep widens at least one jump,
// so even a chain of borderline branches terminates in at most jumps + 1 sweeps.
fn relax_branches(sites: &mut [BranchSite], raw_blocks: &[usize], blocks: &mut [usize], fit_len: &[u32]) {
    loop {
        let (mut raw_end, mut end) = (0, 0);
        for s in &mut *sites {
            s.pos = end + (s.raw - raw_end);
            if let BranchFragment::Align { block } = s.fragment {
                s.len = loop_padding(s.pos, fit_len[block] as usize);
            }
            raw_end = s.raw + s.raw_len();
            end = s.pos + s.len;
        }
        let mut offsets = OffsetCursor { sites, passed: 0 };
        for (&raw, out) in raw_blocks.iter().zip(&mut *blocks) {
            if raw != usize::MAX { *out = offsets.at(raw); }
        }
        let mut expanded = false;
        for s in &mut *sites {
            if let BranchFragment::Jump { target, .. } = s.fragment {
                if s.len == 2 && i8::try_from(blocks[target as usize] as i64 - (s.pos as i64 + 2)).is_err() {
                    s.len = s.raw_len();
                    expanded = true;
                }
            }
        }
        if !expanded { break; }
    }
}

/// The emitter's buffers, kept per thread between functions (capacity only: a function starts
/// with every one empty, `take`), handed back once its code is copied out (`give`). A settle
/// rebuild retires them (memo_local); a buffer an arena holds (a two-pass clone's) or past
/// regalloc::MAX_RETAIN_BYTES is not kept as it is (regalloc::scratch_keep).
#[derive(Default)]
struct EmitScratch {
    b: Vec<u8>,
    /// compact_branches' second code buffer (the raw code and the relaxed one swap)
    b_spare: Vec<u8>,
    fixups: Vec<(usize, u32)>,
    fpool: Vec<(usize, u64)>,
    vpool: Vec<(usize, u128)>,
    apool: Vec<(usize, Reloc)>,
    block_pos: Vec<usize>,
    next_block: Vec<u32>,
    thru: Vec<u32>,
    slot_off: Vec<i32>,
    slot_cell: Vec<i32>,
    slot_pos: Vec<i64>,
    pc_map: Vec<(u32, u64)>,
    relocs: Vec<RelocAt>,
    /// the block branches relax_branches shortens (Gen's compact mode, the Tier-1.5 emitter)
    sites: Vec<BranchSite>,
}

relax_session::memo_local! {
    static EMIT_SCRATCH: std::cell::Cell<EmitScratch>;
}

impl EmitScratch {
    /// This thread's buffers, empty (a nested compile on the thread starts from fresh ones)
    fn take() -> EmitScratch {
        let mut s = EMIT_SCRATCH.try_with(|c| c.take()).unwrap_or_default();
        regalloc::scratch_ready(&mut s.b, 256);
        regalloc::scratch_ready(&mut s.b_spare, 256);
        regalloc::scratch_ready(&mut s.fixups, 16);
        regalloc::scratch_ready(&mut s.fpool, 4);
        regalloc::scratch_ready(&mut s.vpool, 4);
        regalloc::scratch_ready(&mut s.apool, 4);
        regalloc::scratch_ready(&mut s.block_pos, 8);
        regalloc::scratch_ready(&mut s.next_block, 8);
        regalloc::scratch_ready(&mut s.thru, 8);
        regalloc::scratch_ready(&mut s.slot_off, 4);
        regalloc::scratch_ready(&mut s.slot_cell, 4);
        regalloc::scratch_ready(&mut s.slot_pos, 16);
        regalloc::scratch_ready(&mut s.pc_map, 16);
        regalloc::scratch_ready(&mut s.relocs, 4);
        regalloc::scratch_ready(&mut s.sites, 16);
        s
    }

    /// `g`'s buffers back to this thread (`g` keeps empty ones).
    fn give(g: &mut Gen<'_>) {
        let mut s = EmitScratch {
            b: std::mem::take(&mut g.a.b),
            b_spare: std::mem::take(&mut g.b_spare),
            fixups: std::mem::take(&mut g.fixups),
            fpool: std::mem::take(&mut g.fpool),
            vpool: std::mem::take(&mut g.vpool),
            apool: std::mem::take(&mut g.apool),
            block_pos: std::mem::take(&mut g.block_pos),
            next_block: std::mem::take(&mut g.next_block),
            thru: std::mem::take(&mut g.thru),
            slot_off: std::mem::take(&mut g.slot_off),
            slot_cell: std::mem::take(&mut g.slot_cell),
            slot_pos: std::mem::take(&mut g.slot_pos),
            pc_map: std::mem::take(&mut g.pc_map),
            relocs: std::mem::take(&mut g.relocs),
            sites: std::mem::take(&mut g.sites_spare),
        };
        regalloc::scratch_keep(&mut s.b);
        regalloc::scratch_keep(&mut s.b_spare);
        regalloc::scratch_keep(&mut s.fixups);
        regalloc::scratch_keep(&mut s.fpool);
        regalloc::scratch_keep(&mut s.vpool);
        regalloc::scratch_keep(&mut s.apool);
        regalloc::scratch_keep(&mut s.block_pos);
        regalloc::scratch_keep(&mut s.next_block);
        regalloc::scratch_keep(&mut s.thru);
        regalloc::scratch_keep(&mut s.slot_off);
        regalloc::scratch_keep(&mut s.slot_cell);
        regalloc::scratch_keep(&mut s.slot_pos);
        regalloc::scratch_keep(&mut s.pc_map);
        regalloc::scratch_keep(&mut s.relocs);
        regalloc::scratch_keep(&mut s.sites);
        let _ = EMIT_SCRATCH.try_with(|c| c.set(s));
    }
}

#[derive(Clone)]
struct Gen<'a> {
    /// compact_branches' second code buffer (EmitScratch::b_spare)
    b_spare: Vec<u8>,
    /// the function has 256-bit vectors (vzeroupper before calls and returns)
    ymm: bool,
    /// the upper ymm state is tracked (ymm_flow): vzeroupper only where it may be dirty, and before
    /// the terminators of `ymm_clear_end`. False (no `ymm`, or RELAX_OPT=-ymmdirty): before every
    /// call and return when `ymm`
    ymm_exact: bool,
    /// per block: the upper ymm state may be dirty at its start (ymm_flow)
    ymm_in_dirty: Vec<bool>,
    /// per block: a vzeroupper before its terminator, which enters a loop free of ymm work while no
    /// 256-bit value is live in a register (ymm_flow)
    ymm_clear_end: Vec<bool>,
    /// emission: the upper ymm state may be dirty here
    ymm_dirty: bool,
    /// emission: the mask vreg whose low bits (the count given) opmask k1 holds, a private scratch
    /// of the masked moves (`VMaskLoad` / `VMaskStore`): back-to-back ones share one kmov. Cleared
    /// at block starts, by any def of that vreg, and by any instruction that may call
    k1_mask: Option<(VReg, u32)>,
    a: Asm,
    f: &'a Func,
    pic: Option<PicOptions<'a>>,
    code_align: usize,
    al: Alloc,
    /// rbp offset base for spills/slots: [rbp - (saved + x)]
    saved: i32,
    slot_off: Vec<i32>,
    /// per slot: the rbp displacement of the cell that holds its aligned address when its
    /// alignment is above the frame base's (frame::FRAME_BASE_ALIGN; 0: its slot_off is its address)
    slot_cell: Vec<i32>,
    /// the over-aligned storages the prologue aligns: (start displacement, alignment, cell)
    realign: Vec<(i32, u32, i32)>,
    /// per value: its frame position when it is a slot address (frame::slot_addr_positions)
    slot_pos: Vec<i64>,
    block_pos: Vec<usize>,
    branch_sites: Option<Vec<BranchSite>>,
    /// the kept buffer branch_sites takes (EmitScratch::sites), empty
    sites_spare: Vec<BranchSite>,
    fixups: Vec<(usize, u32)>,
    pc_map: Vec<(u32, u64)>,
    /// position (regalloc numbering) of the instruction being emitted
    cur_pos: u32,
    /// float constant pool: (patch offset, bits)
    fpool: Vec<(usize, u64)>,
    /// Hosted scalar single-precision operands need only four bytes.
    f32_pool: Vec<(usize, u32)>,
    /// splatted 32-bit vector constants: (patch offset, lane bits), 16-byte entries
    vpool: Vec<(usize, u128)>,
    /// address pool: (disp32 patch offset, relocated value), 8-byte entries
    apool: Vec<(usize, Reloc)>,
    /// asm! rel32 branches to symbols: (field, symbol), sent through veneers after the text
    asm_veneers: Vec<(usize, Sym)>,
    /// `Env::sym_class`: how each symbol is encoded (SymClass::Domain: an offset in the domain block)
    sym_class: u64,
    /// `Env::near`: host and runtime calls are `call rel32` (the embedder places veneers)
    near: bool,
    /// how a call or tail call of a slot reaches its thunk (`Dispatch::slot_site`)
    slot_form: DispatchForm,
    /// Wrapped slots reached through their replaceable body words (Reloc::Body). Without
    /// an entry profile a full build records every such callee as reached with its caller.
    bypass: bool,
    /// `bypass` for the block being emitted
    bypass_here: bool,
    /// rbp offset of the frame word holding the domain base (0: the function names no domain symbol)
    dom_slot: i32,
    /// per block: whether its start reads the domain base into that slot (block 0: the prologue;
    /// empty: the function names no domain symbol)
    dom_read: Vec<bool>,
    /// a register nothing else in the function touches, holding the domain base instead of the
    /// frame slot (pick_dom_reg)
    dom_reg: Option<u8>,
    /// Native Linux cache bodies always use a single fs-relative load.
    tls_two_load: bool,
    /// inline TLS reads whose `tls_slow` call is out of line (tls_cold_stubs): (the jz to
    /// the stub, a second one of a two-load key, where the stub jumps back to)
    tls_cold: Vec<(usize, Option<usize>, usize)>,
    relocs: Vec<RelocAt>,
    part_calls: Vec<u32>,
    /// emission order successor of each block (u32::MAX for the last)
    next_block: Vec<u32>,
    /// block -> where its code goes on: blocks that emit only their jump (moves the allocator
    /// coalesced, edge blocks of split ranges) are passed through by the jumps into them
    thru: Vec<u32>,
    frame: i32,
    /// no rbp frame at all (frameless_leaf)
    frameless: bool,
    /// per block: the index of its sibling call (tail::sibling_calls; empty: none)
    tail: Vec<Option<usize>>,
    text_len: u32,
    /// An adjacent or rematerialized constant the next FBin reads from the pool.
    mem_const: Option<(VReg, u64)>,
    /// (t, base, (index, shift), off): a float Load or LoadX of t that the next instruction (an
    /// AVX FBin, FMulAdd or VInsert, t's only use) reads as its memory operand instead
    mem_load: Option<(VReg, VReg, Option<(VReg, u8)>, i32)>,
    /// the block ends `t = x & K; t ==/!= 0; branch`: emitted as test x, K (the And skipped)
    test_fuse: Option<(VReg, i64)>,
    /// the block ends `s = m >> t; c = s & 1; branch c` (s, c used once): emitted as bt m, t
    /// (the bit-test switch clusters), the shift and mask skipped -- (m, t)
    bt_fuse: Option<(VReg, VReg)>,
    /// `t = load [base + off]; c = t cmp K` feeding the branch (t used once): cmp [base + off], K
    /// in the load's width -- (base, off, bytes, K)
    load_fuse: Option<(VReg, i32, u8, i64)>,
    /// `t = load64 [base + off]; c = t cmp r` (or `r cmp t`) feeding the branch (t used once):
    /// cmp [base + off], r / cmp r, [base + off] -- (base, off, r, the load is the left operand)
    load_cmp: Option<(VReg, i32, VReg, bool)>,
    /// `t = load f32/f64 [base + off]; branch on fcmp with t`: (base, off, t) -- ucomiss reg, [mem]
    fload_cmp: Option<(VReg, i32, VReg)>,
    /// per block: its loop depth (a branch whose targets are both laid out above jumps
    /// conditionally to the deeper one: the loop's back edge)
    depth: Vec<u32>,
    /// the last spill store emitted: (rbp displacement, register, position right after it)
    last_spill: Option<(i32, u8, usize)>,
    /// r11 holds the spill slot at this rbp displacement, from the base reload of the load that
    /// ended at this code position: the next load through the same spilled base, with nothing
    /// emitted between, reads r11 (`mov r11, [rbp-0x60]` once for `at[c]`, `at[c + 1]`)
    r11_base: Option<(i32, usize)>,
    /// spill windows (Alloc::windows): vreg -> (first use pos, last use pos, register); and the
    /// loads to emit before the instruction at a position
    win: regalloc::PosLists<(u32, u32, u8)>,
    win_start: regalloc::PosLists<(u32, u8)>,
    /// passes::low_bits_only: narrow results whose re-extension nobody reads
    low_only: Vec<bool>,
    /// passes::zero_above: values whose register is zero above that many bits
    zero_above: Vec<u8>,
    /// switch::switch_in_range: per block, its Switch needs no range test
    switch_in_range: Vec<bool>,
    rir_map: Vec<(u32, u32, u32)>,
    rir_map_on: bool,
    /// (register, code position right after it): the last instruction emitted was an integer ALU op
    /// (add/sub/and/or/xor, not lea) writing that register; its ZF says whether the result is 0
    last_alu: Option<(u8, usize)>,
    /// table entries to fill once blocks are placed: (byte position, table start, target)
    jt_fix: Vec<(usize, usize, u32)>,
    /// Per vreg: 0 unseen, 1 single non-NaN f32, 2 single non-NaN f64, 3 disqualified.
    non_nan_fconst: Vec<u8>,
    memconst: bool,
    /// AVX: three-operand VEX forms of scalar float ops (and memory-operand constants)
    avx: bool,
    /// Bare-metal integer-only `x86_64-unknown-none` kernel target: zero SIMD/AVX, zero trailing pools/inline jump tables in `.text`.
    none_kernel: bool,
    lane_moves: bool,
    /// Values whose bytes are all 0x00 / 0xff, so VSel can use a byte blend.
    byte_masks: Vec<bool>,
    /// the compare fused into the next select
    sel_cmp: Option<Cmp>,
    /// the integer compare the flags hold, made by the instruction just emitted (a compare for its
    /// value, or a select on it): its condition code. A select or branch on it next reads them.
    sel_flags: Option<(Cmp, u8)>,
    /// instructions came after the compare that set `sel_flags`: the flags still hold only while
    /// nothing but flag-neutral code was emitted (Asm::flags_kept)
    sel_gap: bool,
    /// the carry compare deferred into the add that follows it (add_carry)
    carry: Option<(Cmp, VReg)>,
    /// sink_cold_blocks moved blocks of this function
    sunk: bool,
    /// `mul` computed both halves: the low one waits in r11 for the multiply right after
    mul_low: bool,
    /// the instruction being emitted is a `mulhi` whose pair keeps the low half
    keep_low: bool,
    /// the load deferred into the byte swap after it (`movbe`): its index in the block
    movbe: Option<usize>,
    /// the swapped value `movbe` left already shifted down: the shift after it is a copy
    movbe_shifted: Option<VReg>,
    /// The overflow branch (`Cmp::O`) this block ends with, when the block's last instruction is
    /// its op: `ibin` makes that op once with flags that are the check's (`ovf_form`)
    ovf_op: Option<Cmp>,
    /// `ibin` is making `ovf_op`'s op now: in a form whose overflow flag is the check's
    ovf_form: bool,
    /// `ovf_op`'s op set the flags (`Asm::mark_flags`): its branch is a `jo` while they are
    /// kept (`Asm::flags_kept`: flag-neutral code only between)
    ovf_flags: Option<Cmp>,
    /// C ABI body: its plan, per-argument buffer (rbp disp, 0 = none), result buffer,
    /// the cell keeping an indirect result address for rax
    cplan: Option<Plan>,
    cbuf: Vec<i32>,
    cret_buf: i32,
    cret_ptr: i32,
    /// Win64 C body: rbp disp of the rsi / rdi / xmm6-15 save area
    win_saves: i32,
    /// rbp disp of the C call staging cells (8 bytes each, ascending)
    stage: i32,
    /// code offset right after the last call instruction (its return address)
    last_call_ret: usize,
    /// invoked calls: (return offset, caller-saved values to reload, cleanup pad block)
    pads: Vec<(usize, Vec<(VReg, i32)>, u32)>,
    /// (return offset, landing stub offset) of each invoked call
    unwind_tab: Vec<(u32, u32)>,
    /// (instruction position, return offset) of every call: the variable table's sites (dbgloc)
    var_calls: Vec<(u32, u32)>,
    /// (return offset, bytes) of each call made with its stack arguments below the body's rsp:
    /// the frame walk's sp-only step adds them (rir::unwind_info_words)
    staged: Vec<(u32, u32)>,
    /// forward block jumps (jump_to / jcc_to to a block not placed yet), in emission order: where
    /// each started -- the first pass of a two-pass emit records them (short_jumps)
    fwd_at: Vec<usize>,
    /// the second pass: the first pass's forward-jump starts and block positions. A jump whose
    /// first-pass distance fits rel8 is emitted short (code between only shrinks in this pass)
    fwd_hint: Option<std::rc::Rc<(Vec<usize>, Vec<usize>, Vec<u32>, Vec<u32>)>>,
    /// rel8 fields of short forward jumps: (byte position, target block)
    fixups8: Vec<(usize, u32)>,
    /// a short forward jump that did not reach (the first pass's code is used)
    short_miss: bool,
    /// align loop heads to 16 bytes (optimised code), and the block frequencies that pick them
    align_loops: bool,
    freq: Option<&'a [f32]>,
    /// per forward jump (fwd_at): loop-head paddings emitted before it; per block: before its start
    /// (a padding may grow by up to 15 bytes in the second pass, a fitted loop's by up to
    /// LOOP_LINE - 1: short_fwd's bound counts them, `pad_room`)
    fwd_pads: Vec<u32>,
    block_pads: Vec<u32>,
    pads_n: u32,
    /// fit small hot loops into one fetch line (`fit_lens`; O3 code starts on a line: the
    /// compiler's jit::hot_align)
    loop_fit: bool,
    /// the second pass: per block, the length of the innermost loop it heads when that fits a
    /// line (0: none); per padding (in order), the bytes it may take
    fit_len: Vec<u32>,
    pad_room: Vec<u32>,
}

/// The fetch line a small hot loop is kept inside: 64 bytes (the op cache's and the uop
/// cache's windows; O3 code starts on one). A 25-byte loop over a line ran at IPC 4.5 on a Zen 4
/// part, inside one at 7.7.
const LOOP_LINE: usize = 64;

impl<'a> Gen<'a> {
    /// Saves (or restores) a caller-saved register's value around a call: 16, 32 or 64 bytes for
    /// a vector (unaligned moves: `Asm::zmov_m`).
    fn save_restore(&mut self, v: VReg, slot: i32, save: bool) {
        let d = self.spill_disp(slot);
        if self.f.vregs[v.0 as usize] == Cls::V512 {
            if let Loc::Flt(x) = self.al.loc[v.0 as usize] {
                // vmovups [rbp+d], zmm / vmovups zmm, [rbp+d]
                self.a.zmov_m(save, x, RBP, d);
                self.ymm_dirty = true;
            }
            return;
        }
        if self.f.vregs[v.0 as usize] == Cls::V256 {
            if let Loc::Flt(x) = self.al.loc[v.0 as usize] {
                // vmovups [rbp+d], ymm / vmovups ymm, [rbp+d]
                self.a.vex_lm(0, 1, false, true, if save { 0x11 } else { 0x10 }, x, 0, RBP, d);
                self.ymm_dirty = true;
            }
            return;
        }
        if self.f.vregs[v.0 as usize] == Cls::V128 {
            if let Loc::Flt(x) = self.al.loc[v.0 as usize] {
                // movups [rbp+d], x / movups x, [rbp+d]
                self.a.sse_rm(0, if save { 0x11 } else { 0x10 }, x, RBP, d);
            }
            return;
        }
        if let Some(r) = self.mloc(v) {
            if save {
                self.mv(MLoc::M(d), r);
            } else {
                self.mv(r, MLoc::M(d));
            }
        }
    }

    /// a single-def float constant of this width that is not NaN
    fn non_nan_const(&self, v: VReg, f64_: bool) -> bool {
        self.non_nan_fconst.get(v.0 as usize).copied() == Some(if f64_ { 2 } else { 1 })
    }

    fn spill_disp(&self, off: i32) -> i32 {
        -(self.saved + off)
    }

    /// rbp displacement of a scalar float value that lives in its spill slot
    fn spill_of(&self, v: VReg) -> Option<i32> {
        match self.al.loc[v.0 as usize] {
            Loc::Stack(_) if matches!(self.f.vregs[v.0 as usize], Cls::F32 | Cls::F64) => self.reload_disp(v),
            _ => None,
        }
    }

    /// Integer operand in a register (loads spills into `scratch`).
    fn use_i(&mut self, options: &relax_session::Options, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => r,
            Loc::Stack(o) => {
                // held in a register over this run of uses (Alloc::windows)
                if let Some(ws) = self.win.get(&v.0) {
                    let p = self.cur_pos;
                    if let Some(&(_, _, r)) = ws.iter().find(|(a, z, _)| *a <= p && p <= *z) {
                        // (a value with dead stores home has a stale slot: not checked)
                        if check_windows(options) && !self.al.store_skip.iter().any(|x| x.1 == v.0) {
                            // the slot stays the value's home: the register must still equal it
                            // (pushfq; cmp r, [rbp+d]; je +2; ud2; popfq -- flags kept)
                            let d = self.spill_disp(o);
                            self.a.byte(0x9c);
                            self.a.rex(true, r, 0, RBP, false);
                            self.a.byte(0x3b);
                            self.a.modrm_mem(r, RBP, d);
                            self.a.byte(0x74);
                            self.a.byte(0x02);
                            self.a.byte(0x0f);
                            self.a.byte(0x0b);
                            self.a.byte(0x9d);
                        }
                        return r;
                    }
                }
                if let Some(&r) = self.al.copy_reg.get(&(self.cur_pos, v.0)) {
                    return r;
                }
                let d = self.spill_disp(o);
                self.load_spill(scratch, d);
                scratch
            }
            _ => {
                if let Some(r) = self.win_reg(v) {
                    return r;
                }
                if let Remat::Offset(b, k) = self.al.remat[v.0 as usize] {
                    let (rb, d) = self.base_disp(options, b, scratch, k);
                    self.a.lea(scratch, rb, d);
                } else {
                    self.remat_into(scratch, v);
                }
                scratch
            }
        }
    }
    /// Where an operand is read at the current position: a spilled value a window (Alloc::windows,
    /// region windows) holds in a register here reads that register. The memory-operand fast paths
    /// (cmp / op r, [slot], loads straight into the result) use this, so the window's load pays.
    fn uloc(&self, v: VReg) -> Loc {
        if crate::stats::opt_env_off("-uloc") {
            return self.al.loc[v.0 as usize];
        }
        match self.al.loc[v.0 as usize] {
            Loc::Stack(o) => match self.win_reg(v).or_else(|| self.al.copy_reg.get(&(self.cur_pos, v.0)).copied()) {
                Some(r) => Loc::Reg(r),
                None => Loc::Stack(o),
            },
            l => l,
        }
    }
    /// The register of a window (Alloc::windows) holding v at the current position.
    fn win_reg(&self, v: VReg) -> Option<u8> {
        let p = self.cur_pos;
        self.win.get(&v.0)?.iter().find(|(a, z, _)| *a <= p && p <= *z).map(|w| w.2)
    }
    /// A store's value that is a recomputed constant the store can write as an immediate.
    fn store_const(&self, v: VReg) -> Option<i64> {
        match (self.al.loc[v.0 as usize], self.al.remat[v.0 as usize]) {
            (Loc::None, Remat::Const(k)) if k == k as i32 as i64 && self.win_reg(v).is_none() => Some(k),
            _ => None,
        }
    }
    /// The region windows that begin at `at`: their values into their registers (from the slot, or
    /// recomputed)
    fn window_loads(&mut self, at: u32) {
        {
            for k in self.win_start.span(at) {
                let (v, r) = *self.win_start.item(k);
                if self.f.vregs[v as usize] != Cls::I {
                    self.load_float(VReg(v), r);
                } else if let Loc::Stack(o) = self.al.loc[v as usize] {
                    let d = self.spill_disp(o);
                    self.load_spill(r, d);
                } else {
                    self.remat_into(r, VReg(v));
                }
            }
        }
    }
    /// Recomputes a value without a location (Alloc::remat) into r, flags-preserving: a fused
    /// compare may have set them for the next jcc / cmov.
    fn remat_into(&mut self, r: u8, v: VReg) {
        self.remat_kind_into(r, self.al.remat[v.0 as usize]);
    }
    /// remat_into for a recomputation kind.
    fn remat_kind_into(&mut self, r: u8, k: Remat) {
        match k {
            Remat::Const(k) => self.a.mov_ri_nf(r, k),
            Remat::Slot(s) => self.slot_addr_into(r, s),
            // mov r, [rip + pool] leaves the flags alone
            Remat::Addr(a) => self.mov_reloc(r, Reloc::Sym(a)),
            Remat::FnAddr(id) => self.mov_reloc(r, Reloc::Thunk(id)),
            Remat::Offset(..) => unreachable!("base + k moves through use_i"),
            Remat::VConst(_) => unreachable!("a vector constant is made by use_f"),
            // Overflow arguments and integer ABI locations carry the raw bits.
            Remat::FConst(bits, _) => self.a.mov_ri_nf(r, bits as i64),
            _ => self.a.mov_ri_nf(r, 0),
        }
    }
    /// Slot `s`'s address into r: rbp's displacement, or an over-aligned storage's cell
    /// (flags-preserving either way)
    fn slot_addr_into(&mut self, r: u8, s: u32) {
        match self.slot_cell[s as usize] {
            0 => self.a.lea(r, RBP, -(self.saved + self.slot_off[s as usize])),
            cell => self.a.load64(r, RBP, cell),
        }
    }
    /// A load/store base and displacement: a stack-slot address that has no register (see
    /// Alloc::remat) folds into [rbp + disp] (an over-aligned one is its cell's address).
    fn base_disp(&mut self, options: &relax_session::Options, base: VReg, scratch: u8, off: i32) -> (u8, i32) {
        match (self.al.loc[base.0 as usize], self.al.remat[base.0 as usize]) {
            (Loc::None, Remat::Slot(s)) if self.slot_cell[s as usize] != 0 => {
                self.a.load64(scratch, RBP, self.slot_cell[s as usize]);
                return (scratch, off);
            }
            (Loc::None, Remat::Slot(s)) => {
                let so = self.slot_off[s as usize];
                return (RBP, off - (self.saved + so));
            }
            // base + k without a register: k folds into the displacement
            (Loc::None, Remat::Offset(b, k)) => {
                if let Some(o) = off.checked_add(k) {
                    return self.base_disp(options, b, scratch, o);
                }
            }
            _ => {}
        }
        (self.use_i(options, base, scratch), off)
    }
    fn def_win(&self, v: VReg) -> Option<u8> {
        self.win.get(&v.0)?.iter().find(|w| w.0 == self.cur_pos + 1).map(|w| w.2)
    }
    fn def_i(&self, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => r,
            // a window that starts at this definition (regalloc def windows): computed into its
            // register, which keeps the value after fin_i stores it home
            Loc::Stack(_) => self.def_win(v).unwrap_or(scratch),
            _ => scratch,
        }
    }
    fn fin_i(&mut self, v: VReg, r: u8) {
        if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
            // nobody reads this store home (Alloc::store_skip): the window's register only
            if self.al.store_skip.contains(&(self.cur_pos, v.0)) {
                self.def_win_copy(v, r);
                return;
            }
            let d = self.spill_disp(o);
            self.a.store64(RBP, d, r);
            self.last_spill = Some((d, r, self.a.pos()));
            self.def_win_copy(v, r);
        }
    }
    /// A window that starts at this definition (def windows, regions over redefining blocks)
    /// holds the result: computed elsewhere (a scratch), it is copied there.
    fn def_win_copy(&mut self, v: VReg, r: u8) {
        if let Some(c) = self.def_win(v) {
            self.a.mov_rr(c, r);
        }
    }
    /// The rbp displacement `use_i` reloads `v` from (a spilled value with no window or copy
    /// register at this position).
    fn reload_disp(&self, v: VReg) -> Option<i32> {
        let Loc::Stack(o) = self.al.loc[v.0 as usize] else { return None };
        let p = self.cur_pos;
        if self.win.get(&v.0).is_some_and(|ws| ws.iter().any(|(a, z, _)| *a <= p && p <= *z)) || self.al.copy_reg.contains_key(&(p, v.0)) {
            return None;
        }
        Some(self.spill_disp(o))
    }
    /// A load's base: r11 when it still holds the base's slot from the load before (`held`,
    /// ending where this instruction starts, `p0`; what this one emitted before its base -- a
    /// spilled index -- went to r10), else as base_disp.
    fn base_disp_held(&mut self, options: &relax_session::Options, base: VReg, off: i32, held: Option<(i32, usize)>, p0: usize) -> (u8, i32, Option<i32>) {
        let sd = self.reload_disp(base);
        if sd.is_some() && held == sd.map(|d| (d, p0)) {
            return (R11, off, sd);
        }
        let (rb, o) = self.base_disp(options, base, R11, off);
        (rb, o, sd.filter(|_| rb == R11))
    }
    /// After a load through a base reloaded into r11 (`sd`): r11 keeps it unless the load's
    /// result went home to that same slot.
    fn keep_r11_base(&mut self, sd: Option<i32>, def: Option<VReg>) {
        let Some(d) = sd else { return };
        if let Some(v) = def {
            if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
                if self.spill_disp(o) == d {
                    return;
                }
            }
        }
        self.r11_base = Some((d, self.a.pos()));
    }
    /// dst = the spill slot at disp: a register move (or nothing) when the slot was stored from a
    /// register by the very last instruction emitted (same block: block starts clear it)
    fn load_spill(&mut self, dst: u8, disp: i32) {
        if let Some((d, r, p)) = self.last_spill {
            if d == disp && p == self.a.pos() {
                self.a.mov_rr(dst, r);
                return;
            }
        }
        self.a.load64(dst, RBP, disp);
    }
    /// Alloc::exit_stores at position p (a block's start or its terminator): region registers home
    fn exit_stores(&mut self, p: u32) {
        let Some(st) = self.al.exit_stores.get(&p).cloned() else { return };
        for (v, r) in st {
            if let Loc::Stack(o) = self.al.loc[v as usize] {
                let d = self.spill_disp(o);
                self.a.store64(RBP, d, r);
            }
        }
    }
    /// Alloc::entry_saves at a preheader's terminator: registers into their save slots.
    fn entry_saves(&mut self, p: u32) {
        for k in self.al.entry_saves.span(p) {
            let (v, slot) = *self.al.entry_saves.item(k);
            self.save_restore(v, slot, true);
        }
    }
    /// `movbe` for the byte-swapped load `load` (movbe_load) into `d`: the big-endian value,
    /// zero-extended. Spilled address parts go through r11 (base) and r10 (index; the value may
    /// land in r10 too: the instruction reads its address first).
    fn movbe_load_swapped(&mut self, options: &relax_session::Options, load: &Inst, bytes: u8, d: VReg) {
        let (rb, off) = match *load {
            Inst::Load(_, _, base, off) => self.base_disp(options, base, R11, off),
            Inst::LoadX(_, _, base, index, shift, off) => {
                let ri = self.use_i(options, index, R10);
                let at = self.base_disp(options, base, R11, off);
                self.a.sib = Some((ri, shift));
                at
            }
            _ => unreachable!("movbe_load takes loads"),
        };
        let rd = self.def_i(d, R10);
        self.a.movbe(bytes, rd, rb, off);
        self.fin_i(d, rd);
    }
    /// Spill-window loads happen before the instruction at position p.
    fn pos_events(&self, p: u32) -> bool {
        self.win_start.contains_key(&p)
    }
    /// A full register copy of v's class between any two of xmm0..31 (ymm for V256, zmm for V512).
    fn mov_cls(&mut self, v: VReg, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        if self.f.vregs[v.0 as usize] == Cls::V512 {
            self.a.zmov_rr(dst, src);
        } else if self.f.vregs[v.0 as usize] == Cls::V256 {
            self.a.vex_l(0, 1, false, true, 0x28, dst, 0, src); // vmovaps ymm, ymm
        } else {
            self.a.movf_rr(true, dst, src);
        }
    }
    fn float_reg(&self, v: VReg) -> Option<u8> {
        match self.al.loc[v.0 as usize] {
            Loc::Flt(x) => Some(x),
            Loc::Stack(_) => self.win_reg(v).or_else(|| self.al.copy_reg.get(&(self.cur_pos, v.0)).copied()),
            _ => self.win_reg(v),
        }
    }
    /// Instructions with an EVEX form can read xmm16..31 directly.
    fn use_fx(&mut self, v: VReg, scratch: u8) -> u8 {
        if let Some(x) = self.float_reg(v) {
            return x;
        }
        self.load_float(v, scratch);
        scratch
    }
    fn def_fx(&self, v: VReg, scratch: u8) -> u8 {
        match self.al.loc[v.0 as usize] {
            Loc::Flt(x) => x,
            Loc::Stack(_) => self.def_win(v).unwrap_or(scratch),
            _ => scratch,
        }
    }
    fn use_f(&mut self, v: VReg, scratch: u8) -> u8 {
        let x = self.use_fx(v, scratch);
        if x < 16 { return x; }
        self.mov_cls(v, scratch, x);
        scratch
    }
    /// Fill a scratch or a newly opened window directly from its home.
    fn load_float(&mut self, v: VReg, x: u8) {
        let cls = self.f.vregs[v.0 as usize];
        match self.al.loc[v.0 as usize] {
            Loc::Stack(o) => {
                let d = self.spill_disp(o);
                match cls {
                    Cls::V512 => self.a.zmov_m(false, x, RBP, d),
                    Cls::V256 => self.a.vex_lm(0, 1, false, true, 0x10, x, 0, RBP, d),
                    Cls::V128 => self.a.sse_rm(0, 0x10, x, RBP, d),
                    _ => self.a.loadf(cls == Cls::F64, x, RBP, d),
                }
            }
            Loc::None => match self.al.remat[v.0 as usize] {
                Remat::FConst(bits, wide) => self.fconst_into(x, bits, wide),
                // (EVEX reaches every register)
                Remat::VConst(bits) if cls == Cls::V512 => self.zconst(x, bits),
                Remat::VConst(bits) => {
                    let tmp = if x < 16 { x } else { XS };
                    if cls == Cls::V256 {
                        self.vconst_y(tmp, bits);
                    } else {
                        self.vconst_into(tmp, bits);
                    }
                    self.mov_cls(v, x, tmp);
                }
                _ => {}
            },
            _ => unreachable!("float reload from a register"),
        }
    }
    fn fconst_into(&mut self, x: u8, bits: u64, wide: bool) {
        if bits == 0 {
            if x >= 16 {
                self.a.evex_rr(1, 1, false, false, 0xef, x, x, x); // vpxord
            } else if self.avx {
                self.a.vex_rr(0, 1, false, 0x57, x, x, x); // vxorps
            } else {
                self.a.sse_rr(0, 0x57, x, x, false);
            }
        } else if self.avx {
            self.vex_pool(if wide { 3 } else { 2 }, 0x10, x, 0, bits);
        } else {
            self.sse_pool(if wide { 0xf2 } else { 0xf3 }, 0x10, x, bits);
        }
    }
    fn remat_float(&self, v: VReg) -> Option<u64> {
        match (self.al.loc[v.0 as usize], self.al.remat[v.0 as usize]) {
            (Loc::None, Remat::FConst(bits, _)) => Some(bits),
            _ => None,
        }
    }
    /// xmm xd = every lane `bits`: xorps for zero, else movups from the code's constant pool
    fn vconst_into(&mut self, xd: u8, bits: u32) {
        if bits == 0 {
            self.a.sse_rr(0, 0x57, xd, xd, false); // xorps xd, xd
            return;
        }
        // movups xd, [rip + entry]
        self.a.rex(false, xd, 0, 0, false);
        self.a.byte(0x0f);
        self.a.byte(0x10);
        self.a.byte(((xd & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.vpool.push((at, bits as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001));
    }
    /// ymm xd = every lane `bits`: vxorps for zero, else vbroadcastss from the constant pool
    fn vconst_y(&mut self, xd: u8, bits: u32) {
        if bits == 0 {
            self.a.vex_l(0, 1, false, true, 0x57, xd, xd, xd); // vxorps
            return;
        }
        self.ybcast(xd, bits);
    }
    fn def_f(&self, v: VReg, scratch: u8) -> u8 {
        let x = self.def_fx(v, scratch);
        if x < 16 { x } else { scratch }
    }
    fn fin_f(&mut self, v: VReg, x: u8) {
        if let Loc::Flt(h) = self.al.loc[v.0 as usize] {
            if h >= 16 {
                self.mov_cls(v, h, x);
            }
            return;
        }
        if let Loc::Stack(o) = self.al.loc[v.0 as usize] {
            if let Some(r) = self.def_win(v) {
                self.mov_cls(v, r, x);
                if self.al.store_skip.contains(&(self.cur_pos, v.0)) {
                    return;
                }
            }
            let d = self.spill_disp(o);
            match self.f.vregs[v.0 as usize] {
                Cls::V512 => self.a.zmov_m(true, x, RBP, d),
                Cls::V256 => self.a.vex_lm(0, 1, false, true, 0x11, x, 0, RBP, d),
                Cls::V128 => self.a.sse_rm(0, 0x11, x, RBP, d),
                cls => self.a.storef(cls == Cls::F64, RBP, d, x),
            }
        }
    }
    fn mloc(&self, v: VReg) -> Option<MLoc> {
        match self.al.loc[v.0 as usize] {
            Loc::Reg(r) => Some(MLoc::R(r)),
            Loc::Flt(x) => Some(MLoc::F(x)),
            Loc::Stack(o) => Some(MLoc::M(self.spill_disp(o))),
            Loc::None if self.al.remat[v.0 as usize].is_some() => Some(MLoc::K(v.0)),
            Loc::None => None,
        }
    }

    /// One move between locations (memory is [rbp + disp], 8 bytes).
    fn mv(&mut self, d: MLoc, s: MLoc) {
        match (d, s) {
            (MLoc::R(a), MLoc::R(b)) => self.a.mov_rr(a, b),
            (MLoc::R(a), MLoc::M(o)) => self.a.load64(a, RBP, o),
            (MLoc::M(o), MLoc::R(b)) => self.a.store64(RBP, o, b),
            (MLoc::F(a), MLoc::F(b)) => self.a.movf_rr(true, a, b),
            (MLoc::F(a), MLoc::M(o)) => self.a.loadf(true, a, RBP, o),
            (MLoc::M(o), MLoc::F(b)) => self.a.storef(true, RBP, o, b),
            (MLoc::M(o), MLoc::M(p)) => {
                self.a.load64(R10, RBP, p);
                self.a.store64(RBP, o, R10);
            }
            (MLoc::R(a), MLoc::F(b)) => self.a.movq_rx(a, b, true),
            (MLoc::F(a), MLoc::R(b)) => self.a.movq_xr(a, b, true),
            (MLoc::F(x), MLoc::K(v)) => self.load_float(VReg(v), x),
            (MLoc::R(a), MLoc::K(v)) => self.remat_into(a, VReg(v)),
            (MLoc::M(o), MLoc::K(v)) => {
                self.remat_into(R10, VReg(v));
                self.a.store64(RBP, o, R10);
            }
            (MLoc::K(_), _) => unreachable!("move {:?} <- {:?}", d, s),
        }
    }

    fn prepare(&mut self, options: &relax_session::Options) -> (Vec<bool>, Vec<bool>) {
        let reach = regalloc::reachable(self.f);
        self.depth = regalloc::loop_depths(self.f, &reach);
        if !self.f.naked {
            self.prepare_frame(options, &reach);
        }
        self.ymm_flow(options, &reach);
        let align = self.prepare_blocks(&reach);
        (reach, align)
    }

    fn prepare_frame(&mut self, options: &relax_session::Options, reach: &[bool]) {
        let reads = regalloc::domain_base_blocks(self.f, self.sym_class, reach);
        if !reads.is_empty() {
            self.dom_reg = self.pick_dom_reg(options, reach);
            self.dom_read = vec![false; self.f.blocks.len()];
            for b in reads {
                self.dom_read[b] = true;
            }
        }
        // prologue (emitted once the frame is known: a frameless leaf has none)
        self.saved = 8 * self.al.used_callee_int.len() as i32;
        // only slots something addresses take space; slots whose lifetimes cannot overlap share
        // it (frame::slot_layout)
        // (the layout counts from the frame's base, 16-aligned, so a slot's alignment holds there:
        // the saves come first and may be an odd number of words)
        let (at, end, over) = crate::frame::slot_layout(self.f, (self.saved + self.al.spill_bytes as i32) as i64, !crate::stats::opt_off(options, "-slotcolor"), true);
        let at: Vec<i64> = at.iter().map(|&x| x - self.saved as i64).collect();
        self.slot_off.extend(at.iter().map(|&x| x as i32));
        // (without slots no value is a slot address)
        // (into the kept buffer: EmitScratch)
        self.slot_pos.clear();
        if self.f.slots.is_empty() {
            self.slot_pos.resize(self.f.vregs.len(), i64::MIN);
        } else {
            self.slot_pos.extend_from_slice(&crate::frame::slot_addr_positions(self.f, &at));
        }
        let mut off = (end - self.saved as i64) as i32;
        off = (off + 7) / 8 * 8;
        // a storage aligned above rbp's 16 (laid out with room for it): its aligned address,
        // made once by the prologue, in a cell every address of its slots loads (a load leaves
        // the flags alone, as a rematerialised address must)
        self.slot_cell.clear();
        self.slot_cell.resize(at.len(), 0);
        for s in 0..at.len() {
            if over[s] == 0 {
                continue;
            }
            let start = -(self.saved + at[s] as i32);
            if let Some(&(_, _, cell)) = self.realign.iter().find(|r| r.0 == start) {
                self.slot_cell[s] = cell;
                continue;
            }
            off += 8;
            let cell = -(self.saved + off);
            self.realign.push((start, over[s], cell));
            self.slot_cell[s] = cell;
        }
        // C ABI body: buffers rebuilding aggregate params from registers, the result buffer
        if let Some(sig) = &self.f.cabi {
            let plan = cabi::plan(sig, sig.conv.target());
            for (k, a) in plan.args.iter().enumerate() {
                match (a, &sig.args[k]) {
                    (ArgPlan::Parts(_), CArg::Agg(ag)) => {
                        off += ((ag.size as i32 + 7) & !7) + 8;
                        self.cbuf.push(-(self.saved + off));
                    }
                    _ => self.cbuf.push(0),
                }
            }
            match (&plan.ret, &sig.ret) {
                (RetPlan::Parts(_), Some(ag)) => {
                    off += ((ag.size as i32 + 7) & !7) + 8;
                    self.cret_buf = -(self.saved + off);
                }
                (RetPlan::Indirect, Some(_)) => {
                    off += 8;
                    self.cret_ptr = -(self.saved + off);
                }
                _ => {}
            }
            self.cplan = Some(plan);
            if sig.conv.target() == cabi::Target::Win64 {
                off += WIN64_SAVES;
                self.win_saves = -(self.saved + off);
            }
        }
        // staging cells for C calls (cell 0: the result address; then aggregate pieces)
        let mut cells = 0i32;
        for b in &self.f.blocks {
            for i in &b.insts {
                if let Inst::Call(Callee::CHost(_, sig) | Callee::CIndirect(_, sig) | Callee::CFn(_, sig), _, _) = i {
                    let plan = cabi::plan(sig, sig.conv.target());
                    let mut n = 0i32;
                    for ap in &plan.args {
                        if let ArgPlan::Parts(ps) = ap {
                            n += ps.len() as i32;
                        }
                    }
                    if let RetPlan::Parts(ps) = &plan.ret {
                        n = n.max(ps.len() as i32);
                    }
                    cells = cells.max(1 + n);
                }
            }
        }
        off += 8 * cells;
        self.stage = -(self.saved + off);
        if !self.dom_read.is_empty() && self.dom_reg.is_none() {
            off += 8;
            self.dom_slot = -(self.saved + off);
        }
        let mut frame = (off + 7) / 8 * 8;
        // keep rsp 16-aligned at calls
        while (self.saved + frame) % 16 != 0 {
            frame += 8;
        }
        self.frame = frame;
        self.frameless = frame == 0 && self.frameless_leaf(options, reach);
        self.tail = crate::tail::sibling_calls(options, self.f, reach, crate::tail::Arch::X64);
    }

    fn emit_prologue(&mut self, options: &relax_session::Options) {
        let frame = self.frame;
        if !self.frameless {
            self.a.push(RBP);
            self.a.mov_rr(RBP, RSP);
            for r in self.al.used_callee_int.clone() {
                self.a.push(r);
            }
        }
        self.stack_probe(frame);
        self.a.sub_rsp(frame as u32);
        // (r11: neither an argument nor rax's variadic count)
        for (start, align, cell) in self.realign.clone() {
            self.a.lea(R11, RBP, start + align as i32 - 1);
            self.a.and_ri(R11, -(align as i32));
            self.a.store64(RBP, cell, R11);
        }
        if self.dom_read.first() == Some(&true) {
            self.dom_base();
        }
        if self.cplan.is_some() {
            self.win64_saves(true);
            self.c_prologue(options);
        } else {
            self.params_prologue();
        }
    }

    /// Relax ABI params: ABI registers -> allocated locations (parallel move).
    fn params_prologue(&mut self) {
        let mut ni = 0;
        let mut nf = 0;
        let mut nstack = 0;
        let mut moves = Vec::new();
        for p in &self.f.params {
            let src = match self.f.vregs[p.0 as usize] {
                Cls::I if ni < 6 => {
                    ni += 1;
                    MLoc::R(INT_ARGS[ni - 1])
                }
                Cls::F32 | Cls::F64 if nf < 8 => {
                    nf += 1;
                    MLoc::F(nf as u8 - 1)
                }
                _ => {
                    // SysV: overflow arguments on the caller's stack, in order
                    nstack += 1;
                    MLoc::M(16 + 8 * (nstack - 1))
                }
            };
            if let Some(d) = self.mloc(*p) {
                moves.push((d, src));
            }
        }
        for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s2);
        }
    }

    fn prepare_blocks(&mut self, reach: &[bool]) -> Vec<bool> {
        let nb = self.f.blocks.len();
        self.next_block.clear();
        self.next_block.resize(nb, u32::MAX);
        let mut prev: Option<usize> = None;
        for bi in 0..nb {
            if reach[bi] {
                if let Some(p) = prev {
                    self.next_block[p] = bi as u32;
                }
                prev = Some(bi);
            }
        }
        self.thru_blocks(reach);
        self.loop_heads(reach)
    }

    fn emit_passes(&mut self, options: &relax_session::Options, mode: BranchMode) {
        if mode == BranchMode::Compact {
            self.branch_sites = Some(std::mem::take(&mut self.sites_spare));
            let (reach, align) = self.prepare(options);
            self.emit_body(options, &reach, &align);
        } else {
            self.emit_passes_two_pass(options, mode == BranchMode::TwoPass);
        }
    }

    fn emit_passes_two_pass(&mut self, options: &relax_session::Options, two_pass: bool) {
        let (reach, align) = self.prepare(options);
        let second = two_pass.then(|| self.clone());
        self.emit_body(options, &reach, &align);
        if let Some(mut g2) = second {
            if !self.fwd_at.is_empty() {
                g2.fwd_hint = Some(std::rc::Rc::new((std::mem::take(&mut self.fwd_at), self.block_pos.clone(), std::mem::take(&mut self.fwd_pads), std::mem::take(&mut self.block_pads))));
                g2.emit_body(options, &reach, &align);
                if !g2.short_miss {
                    *self = g2;
                }
            }
        }
    }

    fn emit_body(&mut self, options: &relax_session::Options, reach: &[bool], align: &[bool]) {
        if !self.f.naked {
            self.emit_prologue(options);
        }
        self.blocks_and_pool(options, reach, align);
    }

    fn blocks_and_pool(&mut self, options: &relax_session::Options, reach: &[bool], align: &[bool]) {
        // Loop sizes and padding in the second pass depend on first-pass forward-branch hints.
        let nb = self.f.blocks.len();
        self.block_pos.clear();
        self.block_pos.resize(nb, usize::MAX);
        let compact = self.branch_sites.is_some();
        let mut block_end_raw = Vec::new();
        if compact {
            if self.loop_fit && align.contains(&true) {
                block_end_raw.resize(nb, 0);
            }
        } else {
            self.fit_len = self.fit_lens(align, reach);
            self.pad_room = (0..nb).filter(|&b| reach[b] && align.get(b) == Some(&true)).map(|b| if self.fit_len[b] > 0 { LOOP_LINE as u32 - 1 } else { 15 }).collect();
            self.block_pads = vec![0; nb];
        }
        let avx2 = self.avx && options.cpu.avx2;
        for bi in 0..nb {
            if !reach[bi] {
                continue;
            }
            if align.get(bi) == Some(&true) {
                self.code_align = 16;
                let p = self.a.pos();
                if let Some(sites) = &mut self.branch_sites {
                    sites.push(BranchSite { raw: p, pos: 0, len: 0, fragment: BranchFragment::Align { block: bi } });
                    self.a.byte(0x90);
                } else {
                    self.a.nops(loop_padding(p, self.fit_len[bi] as usize));
                    self.pads_n += 1;
                }
            }
            if !compact { self.block_pads[bi] = self.pads_n; }
            self.block_pos[bi] = self.a.pos();
            self.ymm_dirty = self.ymm_in_dirty.get(bi).copied().unwrap_or(self.ymm);
            self.k1_mask = None;
            // a region's register home on the way out of the region (Alloc::exit_stores)
            self.exit_stores(self.al.block_start[bi]);
            if bi != 0 && self.dom_read.get(bi) == Some(&true) {
                // a value live into this block may be in rax (keeps_rax): the TLS read's slow path
                // keeps every register but rax / r11, so rax waits in r10
                self.a.mov_rr(R10, RAX);
                self.dom_base();
                self.a.mov_rr(RAX, R10);
            }
            let b = &self.f.blocks[bi];
            self.a.used_features |= b.term.ir_features();
            let n = b.insts.len();
            self.bypass_here = self.bypass && (b.count > 0.0 || self.f.blocks[0].count <= 0.0);
            // the compare the branch reads (fused into cmp + jcc): the instructions before it
            let (bcmp, ne) = regalloc::branch_compare(b, &self.al.uses);
            let fused = bcmp.is_some();
            // `t = x & K` and a branch on `t ==/!= 0` (t used once): test x, K
            self.test_fuse = None;
            if let (Some(Cmp::K(Cond::Eq | Cond::Ne, _, t2, 0)), true) = (bcmp, ne >= 1) {
                if let Inst::IBinI(IOp::And, it, t, x, k) = &b.insts[ne - 1] {
                    // a mask within 32 bits tests the low half (test r32, imm32: any of its bits); a
                    // negative imm32 is sign-extended by the 64-bit form, so only for 64-bit values
                    // (a narrower value's mask must not reach its upper bits)
                    let ok = (0..=u32::MAX as i64).contains(k) || (it.bits == 64 && (i32::MIN as i64..0).contains(k));
                    if *t == t2 && *x != *t && self.al.uses[t.0 as usize] == 1 && ok && x64_defers(b, ne - 1, &self.al.uses) {
                        self.test_fuse = Some((*x, *k));
                    }
                }
            }
            // `t = load [p + o]` and a branch on `t cmp K` (t used once): cmp [p + o], K
            self.load_fuse = None;
            if let (Some(Cmp::K(cond, signed, t2, k)), true, None) = (bcmp, ne >= 1, self.test_fuse) {
                if let Inst::Load(Mem::Int(sz, sx), t, base, off) = &b.insts[ne - 1] {
                    if *t == t2 && base != t && self.al.uses[t.0 as usize] == 1 && load_cmp_fits(*sz, *sx, cond, signed, k) && x64_defers(b, ne - 1, &self.al.uses) {
                        self.load_fuse = Some((*base, *off, *sz, k));
                    }
                }
            }
            self.load_cmp = None;
            if let (Some(Cmp::R(_, _, x, y)), true) = (bcmp, ne >= 1) {
                if let Inst::Load(Mem::Int(8, _), t, base, off) = &b.insts[ne - 1] {
                    if !crate::stats::opt_off(options, "-loadcmp") && (x == *t) != (y == *t) && base != t && self.al.uses[t.0 as usize] == 1 && x64_defers(b, ne - 1, &self.al.uses) {
                        self.load_cmp = Some((*base, *off, if x == *t { y } else { x }, x == *t));
                    }
                }
            }
            // `t = load [p + o]` and a branch on `fcmp x, y` (t one of them, used once):
            // ucomiss reg, [p + o]
            self.fload_cmp = None;
            if let (Some(Cmp::F(..)), true) = (bcmp, ne >= 1) {
                if let Inst::Load(Mem::F32 | Mem::F64, t, base, off) = &b.insts[ne - 1] {
                    if !crate::stats::opt_off(options, "-loadcmp") && self.al.uses[t.0 as usize] == 1 && x64_defers(b, ne - 1, &self.al.uses) {
                        self.fload_cmp = Some((*base, *off, *t));
                    }
                }
            }
            // a branch on bit t of m: bt m, t (CF = bit t mod 64, as the 64-bit shift reads t)
            self.bt_fuse = None;
            if !fused && n >= 2 {
                if let (Term::Branch(c, _, _), Inst::IBin(IOp::Shr, it, s, m, t), Inst::IBinI(IOp::And, _, d, s2, 1)) = (&b.term, &b.insts[n - 2], &b.insts[n - 1]) {
                    if d == c && s == s2 && it.bits == 64 && !it.signed && m != s && t != s && self.al.uses[c.0 as usize] == 1 && self.al.uses[s.0 as usize] == 1 && x64_defers(b, n - 2, &self.al.uses) {
                        self.bt_fuse = Some((*m, *t));
                    }
                }
            }
            // a branch on a loaded value itself (a bool field): cmp [p + o], 0
            if !fused && n >= 1 {
                if let (Term::Branch(c, _, _), Inst::Load(Mem::Int(sz, _), t, base, off)) = (&b.term, &b.insts[n - 1]) {
                    if c == t && base != t && self.al.uses[t.0 as usize] == 1 {
                        self.load_fuse = Some((*base, *off, *sz, 0));
                    }
                }
            }
            // a checked op that ends the block, its overflow the branch's: made once, flags kept
            self.ovf_op = None;
            self.ovf_flags = None;
            self.a.flags = None;
            if let (Some(cmp @ Cmp::O(op, t, x, y)), true) = (bcmp, ne >= 1) {
                if let Inst::IBin(op2, t2, _, a2, b2) = &b.insts[ne - 1] {
                    if (*op2, *t2) == (op, t) && ((*a2, *b2) == (x, y) || (op != IOp::Sub && (*a2, *b2) == (y, x))) && !crate::stats::opt_off(options, "-ovfonce") {
                        self.ovf_op = Some(cmp);
                    }
                }
            }
            // the instruction emitted with the branch
            let into_branch = self.test_fuse.is_some() || self.load_cmp.is_some() || self.fload_cmp.is_some() || self.load_fuse.is_some();
            // a block start can be a jump target: no spill store before it carries over, nor
            // the flags of the ALU op that ended the block above (a jump arrives with other ones)
            self.last_spill = None;
            self.last_alu = None;
            self.r11_base = None;
            // window lookups of this block never see the previous block's last position
            self.cur_pos = self.al.block_start[bi];
            self.sel_flags = None;
            let mut widened_at = None;
            let mut lane_at = None;
            let mut andn_at = None;
            for (ii, inst) in b.insts.iter().enumerate().take(ne) {
                self.a.used_features |= inst.ir_features();
                self.pc_map.push((self.a.pos() as u32, b.pos[ii]));
                if self.rir_map_on {
                    self.rir_map.push((self.a.pos() as u32, bi as u32, ii as u32));
                }
                self.cur_pos = self.al.inst_pos(bi, ii);
                if let Some((m, _)) = self.k1_mask {
                    let mut redefined = false;
                    regalloc::for_defs(inst, |d| redefined |= d == m);
                    if redefined || !keeps_k1(inst) {
                        self.k1_mask = None;
                    }
                }
                // (as ymm_transfer: a call sets the state itself, around its vzeroupper)
                if self.ymm_exact && !matches!(inst, Inst::Call(..)) && inst_dirties_ymm(self.f, inst, avx2) {
                    self.ymm_dirty = true;
                }
                // the flags of a compare serve the selects, the branch and the carry add on it that
                // follow, past instructions that write none of its operands and emit only
                // flag-neutral code (moves, loads, stores, lea). RELAX_OPT=-selgap: the select
                // right after it only
                if self.sel_gap && !self.a.flags_kept() {
                    self.sel_flags = None;
                }
                if let Some((fc, _)) = self.sel_flags {
                    if self.carry.is_none() && !matches!(inst, Inst::SelCmp(_, c, ..) if *c == fc) {
                        let mut written = false;
                        regalloc::for_defs(inst, |d| written |= fc.reads(d));
                        if written || crate::stats::opt_off(options, "-selgap") {
                            self.sel_flags = None;
                        } else {
                            self.sel_gap = true;
                        }
                    }
                }
                self.window_loads(self.cur_pos);
                if into_branch && ii + 1 == ne {
                    break;
                }
                if self.bt_fuse.is_some() && ii + 2 >= ne {
                    continue;
                }
                if let Some(at) = lane_at.take() {
                    self.emit_lane_pair(&b.insts[at], inst);
                    continue;
                }
                if ii + 1 < ne && self.lane_moves && x64_lane_pair(inst, &b.insts[ii + 1]).is_some_and(|t| self.al.uses[t.0 as usize] == 1)
                    && x64_defers(b, ii, &self.al.uses) {
                    lane_at = Some(ii);
                    continue;
                }
                // a compare whose one use is the select right after it: the select's own (the
                // tiers that run no compares_into_readers)
                if ii + 1 < ne {
                    if let (Some((cd, cmp)), Inst::Sel(sd, sc, ..)) = (Cmp::of(inst), &b.insts[ii + 1]) {
                        if *sc == cd && self.al.uses[cd.0 as usize] == 1 && x64_sel_ok(&cmp, self.f.vregs[sd.0 as usize]) && x64_defers(b, ii, &self.al.uses) {
                            self.sel_cmp = Some(cmp);
                            continue;
                        }
                    }
                }
                // a carry compare whose one use is the add right after it: `adc` there
                if ii + 1 < ne && !crate::stats::opt_off(options, "-adc") {
                    if let (Some((c, ..)), Some((_, cmp))) = (regalloc::carry_compare(inst), Cmp::of(inst)) {
                        if regalloc::carry_add(&b.insts[ii + 1], c).is_some() && x64_defers(b, ii, &self.al.uses) {
                            self.carry = Some((cmp, c));
                            continue;
                        }
                    }
                }
                if let Some((cmp, c)) = self.carry.take() {
                    let (d, x, it) = regalloc::carry_add(inst, c).expect("a deferred carry compare's add");
                    self.add_carry(options, cmp, d, x, it);
                    continue;
                }
                // a load whose value is only byte-swapped: one `movbe` at the swap (movbe_load)
                if options.cpu.movbe && ii + 1 < ne && !crate::stats::opt_off(options, "-movbe") && movbe_load(b, ii, &self.al.uses).is_some() {
                    self.movbe = Some(ii);
                    continue;
                }
                if let Some(at) = self.movbe.take() {
                    let (bytes, swapped) = movbe_load(b, at, &self.al.uses).expect("a deferred byte-swapped load");
                    self.movbe_load_swapped(options, &b.insts[at], bytes, swapped);
                    self.movbe_shifted = (bytes < 8).then_some(swapped);
                    continue;
                }
                if let Some(s) = self.movbe_shifted.take() {
                    let Inst::IBinI(IOp::Shr, _, d, x, _) = *inst else { unreachable!("the shift of a byte-swapped load") };
                    debug_assert!(x == s);
                    let rx = self.use_i(options, s, R10);
                    let rd = self.def_i(d, R10);
                    self.a.mov_rr(rd, rx);
                    self.fin_i(d, rd);
                    continue;
                }
                if let Some(at) = andn_at.take() {
                    let (it, d, a, other) = x64_bmi1_andn_pair(&b.insts[at], inst, &self.al.uses).expect("a deferred bmi1 andn pair");
                    let ra = self.use_i(options, a, R10);
                    let r_other = self.use_i(options, other, R11);
                    let rd = self.def_i(d, R10);
                    self.a.vex_rr(0, 2, it.bits == 64, 0xf2, rd, ra, r_other);
                    self.fin_i(d, rd);
                    continue;
                }
                if x64_bmi1_andn_on(options) && ii + 1 < ne && x64_bmi1_andn_pair(inst, &b.insts[ii + 1], &self.al.uses).is_some() {
                    andn_at = Some(ii);
                    continue;
                }
                // The one-use load and its widening occupy adjacent positions. Read the
                // address at the load's allocated position, before an index window can end.
                if widened_at == Some(ii) {
                    continue;
                }
                if let Some(Inst::VX(VX::WidenLoU(VW::S), d, a, _)) = b.insts.get(ii + 1) {
                    if self.f.vregs[d.0 as usize] == Cls::V256 && self.al.uses[a.0 as usize] == 1 {
                        let address = match *inst {
                            Inst::VLoad(t, base, off) if t == *a => Some(self.base_disp(options, base, R11, off)),
                            Inst::VLoadX(t, base, idx, sh, off) if t == *a => {
                                let (ri, rb, off) = self.index_operands(options, base, idx, off);
                                self.a.sib = Some((ri, sh));
                                Some((rb, off))
                            }
                            _ => None,
                        };
                        if let Some((rb, off)) = address {
                            let xd = self.def_f(*d, XS);
                            self.a.vex_lm(1, 2, false, true, 0x35, xd, 0, rb, off);
                            self.fin_f(*d, xd);
                            widened_at = Some(ii + 1);
                            continue;
                        }
                    }
                }
                // a float Load used once, by the next instruction: an AVX FBin's second operand
                // (either operand of a commutative op) or an FMA's addend / factor a, read straight
                // from memory (vmulss xd, xa, [base + off]; vfmadd213ss xd, xb, [base + off]); a
                // LoadX as [base + index * scale + off]
                let fload = match *inst {
                    Inst::Load(m @ (Mem::F32 | Mem::F64), t, base, off) => Some((m, t, base, None, off)),
                    Inst::LoadX(m @ (Mem::F32 | Mem::F64), t, base, idx, sh, off) => Some((m, t, base, Some((idx, sh)), off)),
                    _ => None,
                };
                if let Some((m, t, base, index, off)) = fload {
                    if self.avx && self.al.uses[t.0 as usize] == 1 && ii + 1 < ne {
                        let w = m == Mem::F64;
                        let ok = match b.insts[ii + 1] {
                            Inst::FBin(op @ (FOp::Add | FOp::Sub | FOp::Mul | FOp::Div), w2, _, x, y) => {
                                w2 == w && ((y == t && x != t) || (matches!(op, FOp::Add | FOp::Mul) && x == t && y != t))
                            }
                            // not b: the forms reading memory as a factor (231, 132) put it second, and
                            // b must stay the first factor (a NaN result is b's first: rir::fma_nan_f32)
                            Inst::FMulAdd(_, _, w2, _, a, b2, c) => w2 == w && b2 != t && [a, c].iter().filter(|v| **v == t).count() == 1,
                            // vinsertps xd, xv, [m], lane << 4
                            Inst::VInsert(_, _, _, s2) => !w && s2 == t,
                            _ => false,
                        };
                        if ok && x64_defers(b, ii, &self.al.uses) {
                            self.mem_load = Some((t, base, index, off));
                            continue;
                        }
                    }
                }
                // Fconst used once by the next FBin as its second operand (or either
                // operand of a commutative op, when the other one is not the same const)
                if let Inst::Fconst(cd, bits, _) = inst {
                    if self.memconst && self.al.uses[cd.0 as usize] == 1 && ii + 1 < ne {
                        if let Inst::FBin(op @ (FOp::Add | FOp::Sub | FOp::Mul | FOp::Div), _, _, x, y) = &b.insts[ii + 1] {
                            let comm = matches!(op, FOp::Add | FOp::Mul);
                            if (y == cd && x != cd) || (comm && x == cd && y != cd) {
                                self.mem_const = Some((*cd, *bits));
                                continue;
                            }
                        }
                    }
                }
                if let Inst::FBin(op @ (FOp::Add | FOp::Sub | FOp::Mul | FOp::Div), _, _, x, y) = inst {
                    if self.memconst && self.mem_load.is_none() && self.mem_const.is_none() {
                        self.mem_const = self.remat_float(*y).map(|bits| (*y, bits)).or_else(|| {
                            if matches!(op, FOp::Add | FOp::Mul) {
                                self.remat_float(*x).map(|bits| (*x, bits))
                            } else {
                                None
                            }
                        });
                    }
                }
                if self.tail.get(bi) == Some(&Some(ii)) {
                    if let Inst::Call(c, args, _) = inst {
                        self.tail_call(options, c, args);
                    }
                    break;
                }
                // the low half of a product `mul` already made (below)
                if std::mem::take(&mut self.mul_low) {
                    let &Inst::IBin(IOp::Mul, _, d, _, _) = inst else { unreachable!("the multiply after its high half") };
                    let rd = self.def_i(d, R10);
                    self.a.mov_rr(rd, R11);
                    self.fin_i(d, rd);
                    continue;
                }
                // `mulhi(a, b)` then `a * b`: one `mul` makes both. RELAX_OPT=-mulpair: off
                // (not where the branch reads the multiply's own overflow flag)
                if ii + 1 < ne && mul_pair(inst, &b.insts[ii + 1]) && !(self.ovf_op.is_some() && ii + 2 == ne) && !crate::stats::opt_off(options, "-mulpair") {
                    self.keep_low = true;
                    self.mul_low = true;
                }
                // an add whose carry the next two instructions read: a real `add`, its flags kept
                if ii + 2 < ne && !crate::stats::opt_off(options, "-adc") {
                    if let (Some((_, low, high)), &Inst::IBin(IOp::Add, _, d, x, y)) = (regalloc::carry_chain(&b.insts, ii), inst) {
                        self.add_setting_carry(options, d, x, y);
                        self.keep_flags(Cmp::R(Cond::Lt, false, low, high), CC_B);
                        continue;
                    }
                }
                self.ovf_form = self.ovf_op.is_some() && ii + 1 == ne;
                self.inst(options, inst);
                self.ovf_form = false;
                // an integer compare made for its value leaves its flags for a select or branch on it next
                if let Some((d, cmp @ (Cmp::R(cc, sg, ..) | Cmp::K(cc, sg, ..)))) = Cmp::of(inst) {
                    if !cmp.reads(d) {
                        self.keep_flags(cmp, icc(cc, sg));
                    }
                }
            }
            // a block whose one instruction is the compare fused into its branch: the compare reads
            // where it stands, its windows loaded first, as unfused (with an instruction before it,
            // it reads after that one ran, which regalloc accounts for). Read at the block's start, a
            // window entered live there (from block_start + 1) had not begun: a value the region
            // holds in a register came from its slot, stale where the region skips its stores (the
            // empty block's case below; with RELAX_OPT=-cmpread, or a compare that writes its operand)
            if fused && ne == 0 && n == 1 {
                self.cur_pos = self.al.inst_pos(bi, 0);
                self.window_loads(self.cur_pos);
            }
            // a sibling call ended the block: its Ret is the callee's
            if self.tail.get(bi).is_some_and(|t| t.is_some()) {
                if !block_end_raw.is_empty() { block_end_raw[bi] = self.a.pos(); }
                continue;
            }
            self.pc_map.push((self.a.pos() as u32, b.term_pos));
            if self.rir_map_on {
                self.rir_map.push((self.a.pos() as u32, bi as u32, u32::MAX));
            }
            // region windows entered from here: loaded before the terminator (regalloc edge loads);
            // the region's register home before it (exit stores)
            if matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..)) {
                let tp = self.al.block_end[bi] - 1;
                self.exit_stores(tp);
                self.entry_saves(tp);
                {
                    for k in self.win_start.span(tp) {
                        let (v, r) = *self.win_start.item(k);
                        if let Loc::Stack(o) = self.al.loc[v as usize] {
                            let d = self.spill_disp(o);
                            self.load_spill(r, d);
                        }
                    }
                }
            }
            // an empty block's terminator reads where regalloc puts terminator uses (block_end - 1),
            // where a region's window entered live starts: read at the block's start, a value the
            // region holds in a register came from its slot, stale where the region skips its
            // stores (an app's slicer `gaps` at O3: `cap + 1 < cap` rebuilt from cap's slot)
            if b.insts.is_empty() {
                self.cur_pos = self.al.block_end[bi] - 1;
            }
            // (ymm_flow) the upper state cleared once before a loop free of ymm work, not at each
            // call in it; flag-neutral, as a compare's flags may reach the branch past it
            if self.ymm_dirty && self.ymm_clear_end.get(bi) == Some(&true) {
                let p0 = self.a.pos();
                self.a.vzeroupper();
                self.a.neutral(p0);
                self.ymm_dirty = false;
            }
            self.term(options, &b.term, bi, bcmp);
            if !block_end_raw.is_empty() { block_end_raw[bi] = self.a.pos(); }
        }
        if let Some(sites) = self.branch_sites.take() {
            if !sites.is_empty() {
                let mut fit = Vec::new();
                if align.contains(&true) {
                    fit = self.loop_fit_lengths(align, reach, &self.block_pos, |latch| block_end_raw.get(latch).copied());
                }
                self.compact_branches(sites, &fit);
            } else {
                self.sites_spare = sites;
            }
        }
        self.bypass_here = false;
        // landing stubs of invoked calls: the unwinder resumes here with rbp, rsp and the
        // callee-saved registers of this frame restored; reload the caller-saved values the
        // call's normal path reloads, then the cleanup pad
        let mut unwind_tab: Vec<(u32, u32)> = Vec::new();
        for (ret, saves, pad) in std::mem::take(&mut self.pads) {
            // only the values the pad reads come back (live into the pad block); none: the
            // unwinder lands on the pad itself
            let at = self.al.block_start[pad as usize];
            let reload: Vec<(VReg, i32)> = saves.into_iter().filter(|(v, _)| self.al.start[v.0 as usize] <= at && self.al.end[v.0 as usize] >= at).collect();
            if reload.is_empty() {
                unwind_tab.push((ret as u32, self.block_pos[pad as usize] as u32));
                continue;
            }
            let stub = self.a.pos();
            for (v, slot) in &reload {
                self.save_restore(*v, *slot, false);
            }
            let p = self.a.jmp32();
            self.fixups.push((p, pad));
            unwind_tab.push((ret as u32, stub as u32));
        }
        self.unwind_tab = unwind_tab;
        // drained in place: the emptied buffer stays the thread's (EmitScratch)
        let mut kept = std::mem::take(&mut self.fixups);
        for (at, t) in kept.drain(..) {
            let target = self.block_pos[t as usize];
            self.a.patch(at, target);
        }
        if self.fixups.capacity() == 0 {
            self.fixups = kept;
        }
        for (at, t) in std::mem::take(&mut self.fixups8) {
            match i8::try_from(self.block_pos[t as usize] as i64 - (at as i64 + 1)) {
                Ok(rel) => self.a.b[at] = rel as u8,
                Err(_) => self.short_miss = true,
            }
        }
        for (at, start, t) in std::mem::take(&mut self.jt_fix) {
            let rel = self.block_pos[t as usize] as i64 - start as i64;
            let disp = i32::try_from(rel).expect("x64 switch target out of rel32 range");
            self.a.b[at..at + 4].copy_from_slice(&disp.to_le_bytes());
        }
        self.tls_cold_stubs();
        // asm! branches to symbols: one veneer per distinct symbol, jmp qword ptr [rip + pool]
        // (or direct jmp rel32 on x86_64-unknown-none so .text stays pure instructions)
        let mut veneers = FxHashMap::default();
        for (at, s) in std::mem::take(&mut self.asm_veneers) {
            let v = *veneers.entry(s).or_insert_with(|| {
                let v = self.a.pos();
                if self.none_kernel {
                    self.a.byte(0xe9);
                    let p = self.a.pos();
                    self.a.u32(0);
                    self.relocs.push(RelocAt { at: p as u32, kind: RelocKind::X64Branch32, target: Reloc::Sym(s) });
                } else {
                    self.a.byte(0xff);
                    self.a.byte(0x25);
                    let p = self.a.pos();
                    self.a.u32(0);
                    self.apool.push((p, Reloc::Sym(s)));
                }
                v
            });
            self.a.patch(at, v);
        }
        self.text_len = self.a.pos() as u32;
        if self.none_kernel {
            debug_assert!(self.fpool.is_empty() && self.apool.is_empty() && self.vpool.is_empty() && self.jt_fix.is_empty(),
                "x86_64-unknown-none emitted non-instruction pool/table data in .text");
        }
        // A hosted object's widest literal determines its placement. Packed
        // operands have full vector entries, so no scalar over-read guard is needed.
        if self.pic.is_some() {
            let vector = self.a.literals(&mut self.vpool, u128::to_le_bytes);
            let double = self.a.literals(&mut self.fpool, u64::to_le_bytes);
            let single = self.a.literals(&mut self.f32_pool, u32::to_le_bytes);
            self.code_align = self.code_align.max(vector).max(double).max(single);
        } else if !self.fpool.is_empty() {
            self.a.literals(&mut self.fpool, u64::to_le_bytes);
            // 128-bit memory operands of the last entry may read 8 bytes past it
            self.a.u64(0);
        }
        // address pool (one 8-byte word per distinct relocated value; Compiled::relocs)
        if !self.apool.is_empty() {
            while self.a.pos() % 8 != 0 {
                self.a.byte(0xcc);
            }
            let mut placed = FxHashMap::default();
            // drained in place: the emptied buffer stays the thread's (EmitScratch)
            let mut kept = std::mem::take(&mut self.apool);
            for (at, r) in kept.drain(..) {
                let addr = *placed.entry(r).or_insert_with(|| {
                    let a2 = self.a.pos();
                    self.a.u64(0);
                    self.relocs.push(RelocAt { at: a2 as u32, kind: RelocKind::Pool64, target: r });
                    a2
                });
                self.a.patch(at, addr);
            }
            if self.apool.capacity() == 0 {
                self.apool = kept;
            }
        }
        if self.pic.is_none() {
            self.a.literals(&mut self.vpool, u128::to_le_bytes);
        }
    }

    fn compact_branches(&mut self, mut sites: Vec<BranchSite>, fit: &[u32]) {
        let raw_blocks = self.block_pos.clone();
        relax_branches(&mut sites, &raw_blocks, &mut self.block_pos, fit);
        let mut offsets = OffsetCursor { sites: &sites, passed: 0 };
        // the relaxed code goes to the spare buffer, the raw one becomes the spare (EmitScratch)
        let raw = std::mem::replace(&mut self.a.b, std::mem::take(&mut self.b_spare));
        self.a.b.clear();
        self.a.b.reserve_exact(offsets.at(raw.len()));
        let mut copied = 0;
        for s in &sites {
            self.a.b.extend_from_slice(&raw[copied..s.raw]);
            debug_assert_eq!(self.a.pos(), s.pos);
            copied = s.raw + s.raw_len();
            match s.fragment {
                BranchFragment::Align { .. } => self.a.nops(s.len),
                BranchFragment::Jump { op, target } => {
                    let dest = self.block_pos[target as usize];
                    if s.len == 2 {
                        let rel = i8::try_from(dest as i64 - (s.pos as i64 + 2)).expect("relaxed x64 branch");
                        self.a.b.extend_from_slice(&[op, rel as u8]);
                    } else {
                        self.a.b.extend_from_slice(&raw[s.raw..copied]);
                        self.a.patch(s.pos + s.len - 4, dest);
                    }
                }
            }
        }
        self.a.b.extend_from_slice(&raw[copied..]);

        for (p, _) in &mut self.fixups { *p = offsets.at(*p); }
        for (p, start, _) in &mut self.jt_fix { *p = offsets.at(*p); *start = offsets.at(*start); }
        for (p, _, _) in &mut self.pads { *p = offsets.at(*p); }
        for (p, _) in &mut self.staged { *p = offsets.at(*p as usize) as u32; }
        for (_, p) in &mut self.var_calls { *p = offsets.at(*p as usize) as u32; }
        for p in &mut self.part_calls { *p = offsets.at(*p as usize) as u32; }
        for (p, none, back) in &mut self.tls_cold {
            *p = offsets.at(*p);
            if let Some(n) = none { *n = offsets.at(*n); }
            *back = offsets.at(*back);
        }
        for (p, _) in &mut self.asm_veneers { *p = offsets.at(*p); }
        for (p, _) in &mut self.pc_map { *p = offsets.at(*p as usize) as u32; }
        for (p, _, _) in &mut self.rir_map { *p = offsets.at(*p as usize) as u32; }
        for r in &mut self.relocs { r.at = offsets.at(r.at as usize) as u32; }
        for (p, _) in &mut self.fpool { *p = offsets.at(*p); }
        for (p, _) in &mut self.f32_pool { *p = offsets.at(*p); }
        for (p, _) in &mut self.apool { *p = offsets.at(*p); }
        for (p, _) in &mut self.vpool { *p = offsets.at(*p); }
        self.b_spare = raw;
        sites.clear();
        self.sites_spare = sites;
    }

    fn float_literal(&mut self, at: usize, bits: u64, bytes: usize) {
        match bytes {
            4 if self.pic.is_some() => self.f32_pool.push((at, bits as u32)),
            16 if self.pic.is_some() => self.vpool.push((at, u128::from(bits))),
            _ => self.fpool.push((at, bits)),
        }
    }

    /// The packed logic forms read 16 bytes even when only the low lane is used.
    fn vex_pool(&mut self, pp: u8, op: u8, xd: u8, xa: u8, bits: u64) {
        let at = if xd >= 16 || xa >= 16 {
            self.a.evex_rip(pp, 1, pp == 3 || pp == 1, op, xd, xa)
        } else {
            self.a.vex_rip(pp, 1, false, op, xd, xa)
        };
        let bytes = match pp {
            0 | 2 => 4, // vucomiss or scalar single
            1 if op != 0x2e => 16, // packed logic
            _ => 8, // vucomisd or scalar double
        };
        self.float_literal(at, bits, bytes);
    }

    /// Prologue of a C-family body: aggregate params are rebuilt in frame
    /// buffers (their address is the param), memory-class ones are addressed in the
    /// caller's argument area, an indirect result pointer is kept for rax.
    fn c_prologue(&mut self, options: &relax_session::Options) {
        let plan = self.cplan.clone().unwrap();
        let sig = self.f.cabi.clone().unwrap();
        let int_args = c_int_args(sig.conv.target());
        let params = self.f.params.clone();
        let has_ret = sig.ret.is_some();
        let pargs: Vec<VReg> = if has_ret { params[1..].to_vec() } else { params.clone() };
        for (k, ap) in plan.args.iter().enumerate() {
            if let ArgPlan::Parts(parts) = ap {
                let buf = self.cbuf[k];
                for pt in parts {
                    match pt.loc {
                        PLoc::Int(r) => self.a.store64(RBP, buf + pt.off as i32, int_args[r as usize]),
                        PLoc::Flt(x) => self.a.storef(true, RBP, buf + pt.off as i32, x),
                        PLoc::Stack(_) => {}
                    }
                }
            }
        }
        let mut moves = Vec::new();
        if let (RetPlan::Indirect, true) = (&plan.ret, has_ret) {
            self.a.store64(RBP, self.cret_ptr, int_args[0]);
            if let Some(d) = self.mloc(params[0]) {
                moves.push((d, MLoc::R(int_args[0])));
            }
        }
        for (k, ap) in plan.args.iter().enumerate() {
            let d = match self.mloc(pargs[k]) {
                Some(d) => d,
                None => continue,
            };
            match ap {
                ArgPlan::Scalar(PLoc::Int(r), _) | ArgPlan::ByRef(PLoc::Int(r)) => moves.push((d, MLoc::R(int_args[*r as usize]))),
                ArgPlan::Scalar(PLoc::Flt(x), _) => moves.push((d, MLoc::F(*x))),
                _ => {}
            }
        }
        for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s2);
        }
        for (k, ap) in plan.args.iter().enumerate() {
            let p = pargs[k];
            if self.al.loc[p.0 as usize] == Loc::None {
                continue;
            }
            let m = match &sig.args[k] {
                CArg::Scalar(m) => *m,
                CArg::Agg(_) => Mem::Int(8, false),
            };
            match ap {
                ArgPlan::Scalar(PLoc::Stack(o), _) | ArgPlan::ByRef(PLoc::Stack(o)) => {
                    let disp = 16 + *o as i32;
                    match m {
                        Mem::Int(n, sg) => {
                            let rd = self.def_i(p, R10);
                            self.a.load_ext(rd, RBP, disp, n, sg);
                            self.fin_i(p, rd);
                        }
                        _ => {
                            let xd = self.def_f(p, XS);
                            self.a.loadf(m == Mem::F64, xd, RBP, disp);
                            self.fin_f(p, xd);
                        }
                    }
                }
                ArgPlan::Parts(_) => {
                    let rd = self.def_i(p, R10);
                    self.a.lea(rd, RBP, self.cbuf[k]);
                    self.fin_i(p, rd);
                }
                ArgPlan::Stack(o, _) => {
                    let rd = self.def_i(p, R10);
                    self.a.lea(rd, RBP, 16 + *o as i32);
                    self.fin_i(p, rd);
                }
                ArgPlan::Scalar(PLoc::Int(_), _) => {
                    // C leaves the upper bits of narrow integer arguments undefined
                    if let Mem::Int(n, sg) = m {
                        if n < 8 {
                            let r = self.use_i(options, p, R10);
                            self.a.extend(r, n * 8, sg);
                            self.fin_i(p, r);
                        }
                    }
                }
                _ => {}
            }
        }
        if let (RetPlan::Parts(_), true) = (&plan.ret, has_ret) {
            if self.al.loc[params[0].0 as usize] != Loc::None {
                let rd = self.def_i(params[0], R10);
                self.a.lea(rd, RBP, self.cret_buf);
                self.fin_i(params[0], rd);
            }
        }
    }

    /// Ret of an `extern "C"` body: an aggregate result into rax/rdx/xmm0/xmm1, or the
    /// indirect result address into rax.
    fn c_ret(&mut self) {
        let plan = match &self.cplan {
            Some(p) => p.clone(),
            None => return,
        };
        match &plan.ret {
            RetPlan::Parts(parts) => {
                for pt in parts {
                    let disp = self.cret_buf + pt.off as i32;
                    match pt.loc {
                        PLoc::Int(r) => self.a.load64(if r == 0 { RAX } else { RDX }, RBP, disp),
                        PLoc::Flt(x) => self.a.loadf(true, x, RBP, disp),
                        PLoc::Stack(_) => {}
                    }
                }
            }
            RetPlan::Indirect if self.f.cabi.as_ref().map(|s| s.ret.is_some()).unwrap_or(false) => self.a.load64(RAX, RBP, self.cret_ptr),
            _ => {}
        }
    }

    /// Touches every page of a frame larger than a page, top down (guard page first).
    fn stack_probe(&mut self, frame: i32) {
        const PAGE: i32 = 4096;
        if frame <= PAGE {
            return;
        }
        // mov r11, rsp
        self.a.mov_rr(R11, RSP);
        let n = frame / PAGE;
        let body = |a: &mut Asm| {
            // sub r11, 4096 ; or byte [r11], 0
            a.b.extend_from_slice(&[0x49, 0x81, 0xeb, 0x00, 0x10, 0x00, 0x00]);
            a.b.extend_from_slice(&[0x41, 0x80, 0x0b, 0x00]);
        };
        if n <= 16 {
            for _ in 0..n {
                body(&mut self.a);
            }
            return;
        }
        self.a.mov_ri(RAX, n as i64);
        let top = self.a.pos();
        body(&mut self.a);
        // dec rax ; jnz top
        self.a.b.extend_from_slice(&[0x48, 0xff, 0xc8]);
        let p = self.a.jcc32(CC_NE);
        self.a.patch(p, top);
    }

    /// Copies `size` bytes [src + so] -> [dst + do_] through rax.
    fn copy_bytes(&mut self, dst: u8, do_: i32, src: u8, so: i32, size: u32) {
        let mut o = 0i32;
        let size = size as i32;
        while o < size {
            let n = if size - o >= 8 {
                8
            } else if size - o >= 4 {
                4
            } else if size - o >= 2 {
                2
            } else {
                1
            };
            self.a.load_ext(RAX, src, so + o, n as u8, false);
            self.a.store_n(dst, do_ + o, RAX, n as u8);
            o += n;
        }
    }

    /// A call under the signature's C-family convention.
    fn c_call(&mut self, options: &relax_session::Options, c: &Callee, sig: &CSig, args: &[VReg], rets: &[VReg]) {
        let target = sig.conv.target();
        let plan = cabi::plan(sig, target);
        let int_args = c_int_args(target);
        let saves = self.al.saves.get(&self.cur_pos).cloned().unwrap_or_default();
        for (v, slot) in &saves {
            // Alloc::save_skip: the slot already holds it / nobody reads the register
            if !self.al.save_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, true);
            }
        }
        let has_ret = sig.ret.is_some();
        let cargs: Vec<VReg> = if has_ret { args[1..].to_vec() } else { args.to_vec() };
        let st = self.stage;
        if has_ret {
            let r = self.use_i(options, args[0], R10);
            self.a.store64(RBP, st, r);
        }
        if let Callee::CIndirect(v, _) = c {
            let r = self.use_i(options, *v, R11);
            self.a.mov_rr(R11, r);
        }
        let stack_bytes = plan.stack_bytes;
        if stack_bytes > 0 {
            self.a.sub_rsp(stack_bytes);
        }
        let mut moves = Vec::new();
        let mut cell = 1i32;
        for (k, ap) in plan.args.iter().enumerate() {
            let v = cargs[k];
            match ap {
                ArgPlan::Scalar(PLoc::Int(r), _) | ArgPlan::ByRef(PLoc::Int(r)) => {
                    if let Some(s2) = self.mloc(v) {
                        moves.push((MLoc::R(int_args[*r as usize]), s2));
                    }
                }
                ArgPlan::Scalar(PLoc::Flt(x), _) => {
                    if let Some(s2) = self.mloc(v) {
                        moves.push((MLoc::F(*x), s2));
                    }
                }
                ArgPlan::Scalar(PLoc::Stack(o), _) | ArgPlan::ByRef(PLoc::Stack(o)) => {
                    if self.f.vregs[v.0 as usize] == Cls::I {
                        let r = self.use_i(options, v, R10);
                        self.a.store64(RSP, *o as i32, r);
                    } else {
                        let x = self.use_f(v, XS);
                        self.a.storef(true, RSP, *o as i32, x);
                    }
                }
                ArgPlan::ByRef(PLoc::Flt(_)) => {}
                ArgPlan::Parts(parts) => {
                    let ra = self.use_i(options, v, R10);
                    for pt in parts {
                        let cd = st + 8 * cell;
                        self.copy_bytes(RBP, cd, ra, pt.off as i32, pt.size);
                        match pt.loc {
                            PLoc::Int(r) => moves.push((MLoc::R(int_args[r as usize]), MLoc::M(cd))),
                            PLoc::Flt(x) => moves.push((MLoc::F(x), MLoc::M(cd))),
                            PLoc::Stack(_) => {}
                        }
                        cell += 1;
                    }
                }
                ArgPlan::Stack(o, size) => {
                    let ra = self.use_i(options, v, R10);
                    self.copy_bytes(RSP, *o as i32, ra, 0, *size);
                }
            }
        }
        if let (RetPlan::Indirect, true) = (&plan.ret, has_ret) {
            moves.push((MLoc::R(int_args[0]), MLoc::M(st)));
        }
        for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s2);
        }
        if self.ymm_clear_needed() {
            self.a.vzeroupper();
        }
        // (a 256-bit value restored after the call dirties it again: save_restore)
        self.ymm_dirty = false;
        match c {
            Callee::CFn(id, _) => dispatch_branch(&mut self.a, &mut self.relocs, &mut self.apool, Reloc::Call(*id), false, self.slot_form),
            Callee::CHost(sym, _) => {
                if !self.near {
                    self.mov_reloc(R11, Reloc::Sym(*sym));
                }
                if target == cabi::Target::SysV {
                    // SysV variadic calls: the number of vector registers used, in al
                    self.a.mov_ri(RAX, plan.n_flt as i64);
                }
                if self.near {
                    self.call_reloc(Reloc::Sym(*sym));
                } else {
                    self.a.call_r(R11);
                }
            }
            _ => {
                if target == cabi::Target::SysV {
                    self.a.mov_ri(RAX, plan.n_flt as i64);
                }
                self.a.call_r(R11);
            }
        }
        // a C-unwind call is invoked like a Relax one: its landing stub is keyed by this address
        self.last_call_ret = self.a.pos();
        self.var_calls.push((self.cur_pos, self.a.pos() as u32));
        if stack_bytes > 0 {
            self.staged.push((self.a.pos() as u32, stack_bytes));
            // add rsp, imm32
            self.a.byte(0x48);
            self.a.byte(0x81);
            self.a.modrm_rr(0, RSP);
            self.a.u32(stack_bytes);
        }
        // C leaves a narrow integer result's upper bits undefined
        if let Some(it) = sig.ret_narrow {
            self.a.extend(RAX, it.bits, it.signed);
        }
        if let RetPlan::Parts(parts) = &plan.ret {
            for (j, pt) in parts.iter().enumerate() {
                let cd = st + 8 * (1 + j as i32);
                match pt.loc {
                    PLoc::Int(r) => self.a.store64(RBP, cd, if r == 0 { RAX } else { RDX }),
                    PLoc::Flt(x) => self.a.storef(true, RBP, cd, x),
                    PLoc::Stack(_) => {}
                }
            }
        }
        let mut ri = 0;
        let mut rf = 0;
        let mut ret_moves = Vec::new();
        for r in rets {
            let src = match self.f.vregs[r.0 as usize] {
                Cls::I => {
                    ri += 1;
                    MLoc::R(if ri == 1 { RAX } else { RDX })
                }
                _ => {
                    rf += 1;
                    MLoc::F(rf as u8 - 1)
                }
            };
            if let Some(d) = self.mloc(*r) {
                ret_moves.push((d, src));
            }
        }
        for (d, s2) in regalloc::seq_moves(&ret_moves, R10, XS) {
            self.mv(d, s2);
        }
        for (v, slot) in &saves {
            // Alloc::restore_skip: the slot already holds it / nobody reads the register
            if !self.al.restore_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, false);
            }
        }
        if let RetPlan::Parts(parts) = &plan.ret {
            self.a.load64(R10, RBP, st);
            for (j, pt) in parts.iter().enumerate() {
                let cd = st + 8 * (1 + j as i32);
                self.copy_bytes(R10, pt.off as i32, RBP, cd, pt.size);
            }
        }
    }

    /// `[lock] op [base], reg` with the operand width of `bytes` (0F-prefixed when `ext`).
    fn mem_rw(&mut self, lock: bool, ext: bool, op8: u8, bytes: u8, reg: u8, base: u8) {
        if lock {
            self.a.byte(0xf0);
        }
        if bytes == 2 {
            self.a.byte(0x66);
        }
        self.a.rex(bytes == 8, reg, 0, base, bytes == 1 && reg >= 4);
        if ext {
            self.a.byte(0x0f);
        }
        self.a.byte(if bytes == 1 { op8 } else { op8 + 1 });
        self.a.modrm_mem(reg, base, 0);
    }

    fn atomic(&mut self, options: &relax_session::Options, i: &Inst) {
        let width = |m: &Mem| -> (u8, bool) {
            match m {
                Mem::Int(n, s) => (*n, *s),
                _ => (8, false),
            }
        };
        match i {
            Inst::AtomicLoad(m, _, d, a) => {
                // x86 loads are acquire; SeqCst stores are xchg, so a plain load suffices
                let (n, sg) = width(m);
                let rb = self.use_i(options, *a, R11);
                let rd = self.def_i(*d, R10);
                self.a.load_ext(rd, rb, 0, n, sg);
                self.fin_i(*d, rd);
            }
            Inst::AtomicStore(m, o, a, v) => {
                let (n, _) = width(m);
                let rb = self.use_i(options, *a, R11);
                let rv = self.use_i(options, *v, R10);
                if *o == AtomOrd::SeqCst {
                    self.a.mov_rr(RAX, rv);
                    // xchg [rb], rax (locked implicitly)
                    self.mem_rw(false, false, 0x86, n, RAX, rb);
                } else {
                    self.a.store_n(rb, 0, rv, n);
                }
            }
            Inst::AtomicRmw(op, m, _, d, a, v) => {
                let (n, sg) = width(m);
                let bits = n * 8;
                let ra = self.use_i(options, *a, R11);
                let rv = self.use_i(options, *v, R10);
                match op {
                    RmwOp::Xchg => {
                        self.a.mov_rr(RAX, rv);
                        self.mem_rw(false, false, 0x86, n, RAX, ra);
                    }
                    RmwOp::Add | RmwOp::Sub => {
                        self.a.mov_rr(RAX, rv);
                        if *op == RmwOp::Sub {
                            self.a.grp3(3, RAX);
                        }
                        // lock xadd [ra], rax
                        self.mem_rw(true, true, 0xc0, n, RAX, ra);
                    }
                    _ => {
                        // rax = old; loop { rcx = f(rax, v); lock cmpxchg [ra], rcx }
                        self.a.load_ext(RAX, ra, 0, n, false);
                        let top = self.a.pos();
                        self.a.mov_rr(RCX, RAX);
                        match op {
                            RmwOp::And => self.a.alu_rr(0x21, RCX, rv),
                            RmwOp::Or => self.a.alu_rr(0x09, RCX, rv),
                            RmwOp::Xor => self.a.alu_rr(0x31, RCX, rv),
                            RmwOp::Nand => {
                                self.a.alu_rr(0x21, RCX, rv);
                                self.a.grp3(2, RCX);
                            }
                            _ => {
                                // max/min: compare the extended old value with v, cmov v in
                                let signed = matches!(op, RmwOp::Max | RmwOp::Min);
                                if bits < 64 {
                                    self.a.extend(RCX, bits, signed);
                                }
                                self.a.alu_rr(0x39, RCX, rv);
                                let cc = match op {
                                    RmwOp::Max => CC_L,
                                    RmwOp::Min => CC_G,
                                    RmwOp::UMax => CC_B,
                                    _ => CC_A,
                                };
                                // cmovcc rcx, rv
                                self.a.rex(true, RCX, 0, rv, false);
                                self.a.byte(0x0f);
                                self.a.byte(0x40 | cc);
                                self.a.modrm_rr(RCX, rv);
                            }
                        }
                        self.mem_rw(true, true, 0xb0, n, RCX, ra);
                        let p = self.a.jcc32(CC_NE);
                        self.a.patch(p, top);
                    }
                }
                if bits < 64 {
                    self.a.extend(RAX, bits, sg);
                }
                let rd = self.def_i(*d, R10);
                self.a.mov_rr(rd, RAX);
                self.fin_i(*d, rd);
            }
            Inst::AtomicCas(m, _, _, d, a, e, nw) => {
                let (n, sg) = width(m);
                let ra = self.use_i(options, *a, R11);
                let re = self.use_i(options, *e, R10);
                let rn = self.use_i(options, *nw, RDX);
                self.a.mov_rr(RAX, re);
                self.mem_rw(true, true, 0xb0, n, rn, ra);
                if n < 8 {
                    self.a.extend(RAX, n * 8, sg);
                }
                let rd = self.def_i(*d, R10);
                self.a.mov_rr(rd, RAX);
                self.fin_i(*d, rd);
            }
            Inst::Fence(o, single) => {
                if !*single && *o == AtomOrd::SeqCst {
                    // mfence
                    self.a.b.extend_from_slice(&[0x0f, 0xae, 0xf0]);
                }
            }
            _ => {}
        }
    }

    // Snapshot operands before touching fixed registers. Preserve all CPUID clobbers,
    // including callee-saved RBX, so allocator values remain valid on SysV and Win64.
    // Frames/spills are RBP-relative; temporary pushes need no frame reservation.
    fn cpuid(&mut self, options: &relax_session::Options, ds: [VReg; 4], leaf: VReg, subleaf: VReg) {
        let a = self.use_i(options, leaf, R10);
        self.a.mov_rr(R10, a);
        let b = self.use_i(options, subleaf, R11);
        self.a.mov_rr(R11, b);
        for r in [RAX, RBX, RCX, RDX] { self.a.push(r); }
        self.a.mov_rr(RAX, R10);
        self.a.mov_rr(RCX, R11);
        self.a.b.extend_from_slice(&[0x0f, 0xa2]);
        // Save every result before restoring live registers or assigning destinations.
        for r in [RAX, RBX, RCX, RDX] { self.a.push(r); }
        for (i, r) in [RDX, RCX, RBX, RAX].iter().enumerate() {
            self.a.load64(*r, RSP, 32 + i as i32 * 8);
        }
        for d in ds.iter().rev() {
            let rd = self.def_i(*d, R10);
            self.a.pop(rd);
            self.fin_i(*d, rd);
        }
        for _ in 0..4 { self.a.pop(R11); }
    }

    fn xgetbv(&mut self, options: &relax_session::Options, d: VReg, index: VReg) {
        let a = self.use_i(options, index, R10);
        self.a.mov_rr(R10, a);
        self.a.push(RCX);
        self.a.push(RDX);
        self.a.mov_rr(RCX, R10);
        self.a.b.extend_from_slice(&[0x0f, 0x01, 0xd0]);
        // shl rdx, 32; or rax, rdx (both outputs are zero-extended by XGETBV).
        self.a.b.extend_from_slice(&[0x48, 0xc1, 0xe2, 0x20, 0x48, 0x09, 0xd0]);
        self.a.pop(RDX);
        self.a.pop(RCX);
        let rd = self.def_i(d, R10);
        self.a.mov_rr(rd, RAX);
        self.fin_i(d, rd);
    }

    /// MXCSR: stmxcsr / ldmxcsr take a memory operand, so the word goes through a stack slot
    /// pushed for the instruction (push / pop leave the flags alone; frames are rbp-based):
    /// read `push rax; stmxcsr [rsp]; pop rd; mov rd32, rd32`, write `push rx; ldmxcsr [rsp];
    /// pop rx`.
    fn fp_env(&mut self, options: &relax_session::Options, set: bool, v: VReg) {
        let push = |a: &mut Asm, r: u8| {
            if r >= 8 {
                a.byte(0x41);
            }
            a.byte(0x50 | (r & 7));
        };
        let pop = |a: &mut Asm, r: u8| {
            if r >= 8 {
                a.byte(0x41);
            }
            a.byte(0x58 | (r & 7));
        };
        if set {
            let rx = self.use_i(options, v, R10);
            push(&mut self.a, rx);
            // 0F AE /2: ldmxcsr m32
            self.a.b.extend_from_slice(&[0x0f, 0xae, 0x14, 0x24]);
            pop(&mut self.a, rx);
        } else {
            let rd = self.def_i(v, R10);
            push(&mut self.a, RAX);
            // 0F AE /3: stmxcsr m32
            self.a.b.extend_from_slice(&[0x0f, 0xae, 0x1c, 0x24]);
            pop(&mut self.a, rd);
            // mov rd32, rd32: zero-extends the 32-bit word
            self.a.rex(false, rd, 0, rd, false);
            self.a.byte(0x89);
            self.a.modrm_rr(rd, rd);
            self.fin_i(v, rd);
        }
    }

    /// r11 = this thread's thread-local block, slow path `tls_slow` when it is still null (keeps
    /// every register but rax/r11), called from a stub after the body (tls_cold_stubs) so that the
    /// read falls straight through. Native Linux: `mov r11, fs:[key]` (the runtime's static-TLS
    /// cell). Windows and Linux under Relax: the signed high half selects a gs/fs-relative word,
    /// then the low half selects this runtime's word in the block it points to (`TLS_TWO_LOAD`).
    fn tls_block_r11(&mut self) {
        let (p, none) = if self.tls_two_load {
            self.mov_reloc(RAX, Reloc::TlsKey);
            // mov r11, rax; sar r11, 32; mov r11, seg:[r11]
            self.a.b.extend_from_slice(&[0x49, 0x89, 0xc3, 0x49, 0xc1, 0xfb, 0x20, TLS_SEG, 0x4d, 0x8b, 0x1b]);
            self.a.test_rr(R11, R11);
            let none = self.a.jcc32(CC_E);
            // mov eax, eax; mov r11, [r11 + rax]
            self.a.b.extend_from_slice(&[0x89, 0xc0, 0x4d, 0x8b, 0x1c, 0x03]);
            self.a.test_rr(R11, R11);
            (self.a.jcc32(CC_E), Some(none))
        } else {
            // mov r11, fs:[disp32]
            self.a.b.extend_from_slice(&[0x64, 0x4c, 0x8b, 0x1c, 0x25]);
            let at = self.a.pos() as u32;
            self.a.u32(0);
            self.relocs.push(RelocAt { at, kind: RelocKind::Imm32, target: Reloc::TlsKey });
            self.a.test_rr(R11, R11);
            (self.a.jcc32(CC_E), None)
        };
        let back = self.a.pos();
        self.tls_cold.push((p, none, back));
    }

    /// The `tls_slow` calls of the inline TLS reads (tls_block_r11), after the body: a thread runs
    /// one at most once. A frameless function's stub makes a frame record around its call, which
    /// aligns rsp for it and keeps the caller in a stack walk.
    fn tls_cold_stubs(&mut self) {
        for (p, none, back) in std::mem::take(&mut self.tls_cold) {
            let at = self.a.pos();
            self.a.patch(p, at);
            if let Some(none) = none {
                self.a.patch(none, at);
            }
            if self.frameless {
                self.a.push(RBP);
                self.a.mov_rr(RBP, RSP);
            }
            if self.near {
                self.call_reloc(Reloc::TlsSlow);
            } else {
                self.mov_reloc(RAX, Reloc::TlsSlow);
                self.a.call_r(RAX);
            }
            if self.frameless {
                self.a.pop(RBP);
            }
            let j = self.a.jmp32();
            self.a.patch(j, back);
        }
    }

    /// Reserve an unused register for the domain base before laying out the frame. A leaf
    /// uses a caller-saved register. Repeated accesses can pay for a save across calls.
    fn pick_dom_reg(&mut self, options: &relax_session::Options, reach: &[bool]) -> Option<u8> {
        if self.f.cabi.is_some() {
            return None;
        }
        let mut busy = 0u64;
        let ni = self.f.params.iter().filter(|p| self.f.vregs[p.0 as usize] == Cls::I).count();
        for r in INT_ARGS.iter().take(ni) {
            busy |= 1 << r;
        }
        for l in &self.al.loc {
            if let Loc::Reg(r) = *l {
                busy |= 1 << r;
            }
        }
        for &(v, _, _, r) in self.al.windows.iter().chain(&self.al.chained) {
            if self.f.vregs[v as usize] == Cls::I {
                busy |= 1 << r;
            }
        }
        for &(v, r) in self.al.exit_stores.values().flatten() {
            if self.f.vregs[v as usize] == Cls::I {
                busy |= 1 << r;
            }
        }
        let mut has_call = false;
        let mut domain_uses = 0;
        let mut in_loop = false;
        for (bi, b) in self.f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            if matches!(b.term, Term::Invoke(..) | Term::Resume) {
                return None;
            }
            for i in &b.insts {
                match i {
                    Inst::Call(Callee::Asm(b), ..) if b.is_empty() && b.writes == 0 => {}
                    Inst::Call(Callee::Asm(..), ..) => return None,
                    Inst::Call(..) => has_call = true,
                    Inst::Addr(_, s) if SymClass::of(self.sym_class, s.id) == SymClass::Domain => {
                        domain_uses += 1;
                        in_loop |= self.depth[bi] > 0;
                    }
                    _ => {}
                }
                busy |= x64_clobbers(options, self.f, i) & 0xffff_ffff;
            }
        }
        if !has_call {
            return [R9, R8, RCX, RSI, RDI].into_iter().find(|&r| busy & (1 << r) == 0 && (r != RCX || !options.no_rcx));
        }
        if domain_uses < 2 && !in_loop {
            return None;
        }
        let r = CALLEE_SAVED.into_iter().rev().find(|r| busy & (1 << r) == 0 && !self.al.used_callee_int.contains(r))?;
        self.al.used_callee_int.push(r);
        Some(r)
    }

    /// d = this thread's thread-local block + off.
    fn tls_addr(&mut self, d: VReg, off: Sym) {
        self.tls_block_r11();
        // the variable's offset in the block (a symbol: it is assigned per run)
        let rd = self.def_i(d, R10);
        self.mov_reloc(rd, Reloc::Sym(off));
        self.a.alu_rr(0x01, rd, R11);
        self.fin_i(d, rd);
    }

    /// d = the thread pointer + off: `mov rd, fs:[0]` (the TCB's self pointer is the thread
    /// pointer, x86-64 TLS ABI) then `lea rd, [rd + off]` (off a symbol: assigned per process).
    fn tls_static(&mut self, d: VReg, off: Sym) {
        let rd = self.def_i(d, R10);
        // mov rd, fs:[0] (absolute disp32 through a SIB with no base and no index)
        self.a.byte(0x64);
        self.a.rex(true, rd, 0, 0, false);
        self.a.b.extend_from_slice(&[0x8b, 0x04 | ((rd & 7) << 3), 0x25, 0, 0, 0, 0]);
        let at = self.a.lea_disp32(rd, rd);
        self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::Imm32, target: Reloc::Sym(off) });
        self.fin_i(d, rd);
    }

    /// The running thread's domain base (slot 0 of its thread-local block) into its register
    /// (dom_reg) or the frame's domain slot: the inline TLS read, the shared routine only for a
    /// thread that has no block yet.
    fn dom_base(&mut self) {
        self.a.used_features |= IrFeature::TlsAccess.bit();
        self.tls_block_r11();
        // mov reg / r11, [r11]: the domain base
        match self.dom_reg {
            Some(r) => self.a.load64(r, R11, 0),
            None => {
                self.a.load64(R11, R11, 0);
                self.a.store64(RBP, self.dom_slot, R11);
            }
        }
    }

    /// rd = the running thread's domain static block + `off` (a domain symbol: the offset in
    /// the block, assigned per run): `lea rd, [base + off]`, the base in dom_reg or first loaded
    /// from its slot. An offset the instruction cannot carry (rir::domain_off_fits_imm) comes
    /// from the pool and is added.
    fn dom_addr(&mut self, rd: u8, off: Sym) {
        if !crate::rir::domain_off_fits_imm(off) {
            self.mov_reloc(rd, Reloc::Sym(off));
            match self.dom_reg {
                Some(base) => self.a.alu_rr(0x01, rd, base),
                None => self.a.add_load64(rd, RBP, self.dom_slot),
            }
            return;
        }
        let base = match self.dom_reg {
            Some(base) => base,
            None => {
                self.a.load64(rd, RBP, self.dom_slot);
                rd
            }
        };
        let at = self.a.lea_disp32(rd, base);
        self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::Imm32, target: Reloc::Sym(off) });
    }

    /// `call rel32` to a relocated target (a slot's thunk, a near host or runtime entry): the
    /// embedder links the field, through a veneer when the target is out of reach.
    fn call_reloc(&mut self, r: Reloc) {
        self.a.byte(0xe8);
        let at = self.a.pos();
        self.a.u32(0);
        self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::X64Branch32, target: r });
    }

    /// A call of a host / runtime entry `r` with no register argument of its own: `call rel32`
    /// (near), else through r11 loaded from the pool.
    fn call_far(&mut self, r: Reloc) {
        if self.near {
            self.call_reloc(r);
        } else {
            self.mov_reloc(R11, r);
            self.a.call_r(R11);
        }
    }

    /// Local PIC addresses use LEA, imports load their GOT cell. Like the JIT's
    /// address-pool load, both preserve flags during rematerialization.
    fn mov_reloc(&mut self, rd: u8, r: Reloc) {
        let got = match (self.pic, r) {
            (Some(pic), Reloc::Sym(s)) => pic.got_cell(s),
            _ => None,
        };
        let relative = self.none_kernel || self.pic.is_some();
        self.a.rex(true, rd, 0, 0, false);
        self.a.byte(if relative && got.is_none() { 0x8d } else { 0x8b });
        self.a.byte(((rd & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        if relative {
            let target = got.map_or(r, Reloc::Sym);
            self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::X64Rel32, target });
        } else {
            self.apool.push((at, r));
        }
    }

    /// Win64 C body: rsi, rdi and xmm6-15 are callee-saved for its C caller but scratch in Relax's
    /// own convention (the body's code and its callees use them): stored after the prologue,
    /// reloaded before every return.
    fn win64_saves(&mut self, store: bool) {
        if self.win_saves == 0 {
            return;
        }
        let b = self.win_saves;
        if store {
            self.a.store64(RBP, b, RSI);
            self.a.store64(RBP, b + 8, RDI);
        } else {
            self.a.load64(RSI, RBP, b);
            self.a.load64(RDI, RBP, b + 8);
        }
        for k in 0..10u8 {
            // movups [rbp + d], xmm / movups xmm, [rbp + d]
            self.a.sse_rm(0, if store { 0x11 } else { 0x10 }, 6 + k, RBP, b + 16 + 16 * k as i32);
        }
    }

    /// A function that needs no frame (K6 frame elision): no frame bytes (no slots, spills or call
    /// staging), no callee-saved register, no call of any kind (Call, Invoke, Resume, TlsAddr), a
    /// domain base only in a register (its TLS read's cold stub makes its own frame record), no
    /// stack or C-ABI parameters, and no loop. Nothing in its body addresses rbp, and it is
    /// never mid-call: an unwind never walks through it, and without a loop the hang watchdog never
    /// stops it, so the frame chain only misses it as the faulting frame of undefined behaviour
    /// (Unreachable). Saves push rbp / mov rbp, rsp / pop rbp per call of small helpers.
    /// RELAX_OPT=-frameless: always a frame.
    fn frameless_leaf(&self, options: &relax_session::Options, reach: &[bool]) -> bool {
        if crate::stats::opt_off(options, "-frameless") || !self.al.used_callee_int.is_empty() || self.cplan.is_some() || self.f.cabi.is_some() || (!self.dom_read.is_empty() && self.dom_reg.is_none()) {
            return false;
        }
        let (mut ni, mut nf) = (0, 0);
        for p in &self.f.params {
            match self.f.vregs[p.0 as usize] {
                Cls::I => ni += 1,
                Cls::F32 | Cls::F64 => nf += 1,
                _ => return false,
            }
        }
        if ni > 6 || nf > 8 {
            return false;
        }
        for (bi, b) in self.f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            if matches!(b.term, Term::Invoke(..) | Term::Resume) || b.insts.iter().any(|i| matches!(i, Inst::Call(..) | Inst::TlsAddr(..))) {
                return false;
            }
        }
        self.depth.iter().all(|&d| d == 0)
    }

    fn epilogue(&mut self) {
        self.frame_exit();
        self.a.ret();
    }

    /// The epilogue up to its `ret`: the frame gone, callee-saved registers back.
    fn frame_exit(&mut self) {
        self.win64_saves(false);
        if self.frame != 0 {
            self.a.lea(RSP, RBP, -self.saved);
        }
        let saved = self.al.used_callee_int.clone();
        let mut i = saved.len();
        while i > 0 {
            i -= 1;
            self.a.pop(saved[i]);
        }
        if !self.frameless {
            self.a.pop(RBP);
        }
        if self.ymm_clear_needed() {
            self.a.vzeroupper();
        }
    }

    /// A sibling call (tail::sibling_calls): the arguments into the callee's registers, this
    /// frame gone, then a jump: the callee returns to this function's caller.
    fn tail_call(&mut self, options: &relax_session::Options, c: &Callee, args: &[VReg]) {
        self.a.used_features |= IrFeature::TailCall.bit();
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            let r = self.use_i(options, *v, R11);
            self.a.mov_rr(R11, r);
        }
        let mut moves = Vec::new();
        let mut n_flt = 0;
        match c {
            Callee::CFn(_, sig) | Callee::CIndirect(_, sig) => {
                let plan = cabi::plan(sig, sig.conv.target());
                n_flt = plan.n_flt;
                for (k, ap) in plan.args.iter().enumerate() {
                    let dst = match ap {
                        ArgPlan::Scalar(PLoc::Int(r), _) => MLoc::R(INT_ARGS[*r as usize]),
                        ArgPlan::Scalar(PLoc::Flt(x), _) => MLoc::F(*x),
                        _ => unreachable!("tail call with a memory argument"),
                    };
                    if let Some(s2) = self.mloc(args[k]) {
                        moves.push((dst, s2));
                    }
                }
            }
            _ => {
                let (mut ni, mut nf) = (0, 0);
                for a in args {
                    let dst = if self.f.vregs[a.0 as usize] == Cls::I {
                        ni += 1;
                        MLoc::R(INT_ARGS[ni - 1])
                    } else {
                        nf += 1;
                        MLoc::F(nf as u8 - 1)
                    };
                    if let Some(s2) = self.mloc(*a) {
                        moves.push((dst, s2));
                    }
                }
            }
        }
        for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s2);
        }
        if matches!(c, Callee::CIndirect(..)) {
            // SysV: al = vector registers used (as the call sets it)
            self.a.mov_ri(RAX, n_flt as i64);
        }
        self.frame_exit();
        match c {
            // through the callee's body word (`bypass`)
            Callee::Fn(id) if self.bypass_here => {
                self.mov_reloc(R11, Reloc::Body(*id));
                self.a.jmp_mem(R11, 0);
            }
            Callee::Fn(id) | Callee::CFn(id, _) => dispatch_branch(&mut self.a, &mut self.relocs, &mut self.apool, Reloc::Call(*id), true, self.slot_form),
            _ => self.a.jmp_r(R11),
        }
    }

    /// Blocks whose code is only their `jmp`: a block (not the entry) of moves the allocator
    /// placed in one location, no spill-window loads, ending in a jump elsewhere. `thru` maps
    /// every block to the end of such a chain (itself otherwise).
    fn thru_blocks(&mut self, reach: &[bool]) {
        let nb = self.f.blocks.len();
        let mut step: Vec<u32> = (0..nb as u32).collect();
        for bi in 1..nb {
            let b = &self.f.blocks[bi];
            let Term::Jump(t) = b.term else { continue };
            // the block that reads the domain base is not skipped, whatever else it holds
            // nor a block that loads a region window before its jump, or stores a region's
            // register home (Alloc::exit_stores)
            let (bs, tp) = (self.al.block_start[bi], self.al.block_end[bi] - 1);
            if !reach[bi] || t as usize == bi || self.dom_read.get(bi) == Some(&true) || self.pos_events(tp) || self.al.exit_stores.contains_key(&bs) || self.al.exit_stores.contains_key(&tp) || self.al.entry_saves.contains_key(&tp) || self.ymm_clear_end.get(bi) == Some(&true) {
                continue;
            }
            let silent = b.insts.iter().enumerate().all(|(ii, i)| match *i {
                Inst::Mov(d, s2) => {
                    let (ld, ls) = (self.al.loc[d.0 as usize], self.al.loc[s2.0 as usize]);
                    ld == ls && matches!(ld, Loc::Reg(_) | Loc::Flt(_) | Loc::Stack(_)) && !self.pos_events(self.al.inst_pos(bi, ii))
                }
                _ => false,
            });
            if silent {
                step[bi] = t;
            }
        }
        self.thru.clear();
        self.thru.extend((0..nb as u32)
            .map(|b| {
                let mut x = b;
                for _ in 0..8 {
                    if step[x as usize] == x {
                        break;
                    }
                    x = step[x as usize];
                }
                x
            })
            );
    }

    /// A vzeroupper before a call or return: where the upper ymm state may be dirty (ymm_exact),
    /// else in every function with 256-bit code.
    fn ymm_clear_needed(&self) -> bool {
        if self.ymm_exact { self.ymm_dirty } else { self.ymm }
    }

    /// The call at `pos` saves (restores: `restore`) a 256- or 512-bit value in a register around
    /// it: its restore after the call's vzeroupper dirties the upper state again.
    fn call_v256_save(&self, pos: u32, restore: bool) -> bool {
        let skip = if restore { &self.al.restore_skip } else { &self.al.save_skip };
        self.al.saves.get(&pos).is_some_and(|l| {
            l.iter().any(|(v, _)| matches!(self.f.vregs[v.0 as usize], Cls::V256 | Cls::V512) && matches!(self.al.loc[v.0 as usize], Loc::Flt(_)) && !skip.contains(&(pos, v.0)))
        })
    }

    /// The upper ymm state at the end of block `bi` entered with `dirty` (the emission's own
    /// steps: a call clears it and its 256-bit restores dirty it again, an `asm!` block dirties it,
    /// as does any 256-bit instruction, inst_dirties_ymm); clean after a `clear_end` vzeroupper.
    fn ymm_transfer(&self, bi: usize, mut dirty: bool, clear_end: bool, avx2: bool) -> bool {
        for (ii, i) in self.f.blocks[bi].insts.iter().enumerate() {
            match i {
                Inst::Call(Callee::Asm(_), ..) => dirty = true,
                Inst::Call(..) => dirty = self.call_v256_save(self.al.inst_pos(bi, ii), true),
                _ if inst_dirties_ymm(self.f, i, avx2) => dirty = true,
                _ => {}
            }
        }
        dirty && !clear_end
    }

    /// The forward may-dirty fixpoint over the reachable blocks: (dirty at each start, at each
    /// end). The entry starts clean (a caller clears its state before a call, as this code
    /// does); a landing pad starts dirty (what the unwinder and the landing stub's restores leave).
    fn ymm_fixpoint(&self, rpo: &[u32], preds: &[Vec<u32>], pads: &[bool], clear: &[bool], avx2: bool) -> (Vec<bool>, Vec<bool>) {
        let nb = self.f.blocks.len();
        let (mut ins, mut outs) = (vec![false; nb], vec![false; nb]);
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo {
                let b = b as usize;
                let i = pads[b] || preds[b].iter().any(|&p| outs[p as usize]);
                let o = self.ymm_transfer(b, i, clear[b], avx2);
                if (i, o) != (ins[b], outs[b]) {
                    (ins[b], outs[b]) = (i, o);
                    changed = true;
                }
            }
        }
        (ins, outs)
    }

    /// Per block: a 256- or 512-bit value in a register is live into one of its successors (a
    /// vzeroupper at its end would cut that value's upper bits). Backward liveness over those values.
    fn v256_live_out(&self, rpo: &[u32]) -> Vec<bool> {
        let nb = self.f.blocks.len();
        let mut idx = vec![u32::MAX; self.f.vregs.len()];
        let mut n = 0u32;
        for (v, c) in self.f.vregs.iter().enumerate() {
            if matches!(c, Cls::V256 | Cls::V512) && matches!(self.al.loc[v], Loc::Flt(_)) {
                idx[v] = n;
                n += 1;
            }
        }
        if n == 0 {
            return vec![false; nb];
        }
        let w = (n as usize).div_ceil(64);
        let (mut gen, mut kill) = (vec![0u64; nb * w], vec![0u64; nb * w]);
        let mut tu = Vec::new();
        for &b in rpo {
            let b = b as usize;
            let (g, k) = (&mut gen[b * w..(b + 1) * w], &mut kill[b * w..(b + 1) * w]);
            let use_v = |v: VReg, g: &mut [u64], k: &[u64]| {
                let x = idx[v.0 as usize];
                if x != u32::MAX && k[x as usize / 64] & (1 << (x % 64)) == 0 {
                    g[x as usize / 64] |= 1 << (x % 64);
                }
            };
            for i in &self.f.blocks[b].insts {
                regalloc::for_uses(i, |u| use_v(u, g, k));
                regalloc::for_defs(i, |d| {
                    let x = idx[d.0 as usize];
                    if x != u32::MAX {
                        k[x as usize / 64] |= 1 << (x % 64);
                    }
                });
            }
            regalloc::term_uses(&self.f.blocks[b].term, &mut tu);
            for &u in &tu {
                use_v(u, g, k);
            }
        }
        let (mut live_in, mut live_out) = (vec![0u64; nb * w], vec![0u64; nb * w]);
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo.iter().rev() {
                let b = b as usize;
                for j in 0..w {
                    let out = self.f.blocks[b].term.succs().fold(0u64, |a, s| a | live_in[s as usize * w + j]);
                    let inn = gen[b * w + j] | (out & !kill[b * w + j]);
                    if out != live_out[b * w + j] || inn != live_in[b * w + j] {
                        live_out[b * w + j] = out;
                        live_in[b * w + j] = inn;
                        changed = true;
                    }
                }
            }
        }
        (0..nb).map(|b| live_out[b * w..(b + 1) * w].iter().any(|&x| x != 0)).collect()
    }

    /// The upper ymm state per block (`ymm_in_dirty`) and the loop entries cleared once
    /// (`ymm_clear_end`), so vzeroupper goes only where the state may be dirty: a call or return
    /// after none since the last one (a loop calling scalar code, its 256-bit work before it) has
    /// none. RELAX_OPT=-ymmdirty (or no 256-bit code): before every call and return when `ymm`.
    /// Three steps: the dirty fixpoint; the ends that enter a loop free of ymm work while dirty
    /// with no 256-bit value live in a register; the fixpoint again with those cleared.
    fn ymm_flow(&mut self, options: &relax_session::Options, reach: &[bool]) {
        let nb = self.f.blocks.len();
        self.ymm_exact = self.ymm && !crate::stats::opt_off(options, "-ymmdirty");
        if !self.ymm_exact {
            self.ymm_in_dirty = vec![self.ymm; nb];
            self.ymm_clear_end = vec![false; nb];
            return;
        }
        let avx2 = self.avx && options.cpu.avx2;
        let rpo: Vec<u32> = crate::frame::block_rpo(self.f).into_iter().filter(|&b| reach[b as usize]).collect();
        let preds = regalloc::preds_of(self.f, reach);
        let mut pads = vec![false; nb];
        for (bi, b) in self.f.blocks.iter().enumerate() {
            if let (true, Term::Invoke(_, u)) = (reach[bi], &b.term) {
                pads[*u as usize] = true;
            }
        }
        let none = vec![false; nb];
        let (_, out) = self.ymm_fixpoint(&rpo, &preds, &pads, &none, avx2);
        let live = self.v256_live_out(&rpo);
        // per loop header: its body does ymm work (a vzeroupper before it would be undone inside)
        let mut loop_has_ymm = vec![false; nb];
        for (h, members) in regalloc::natural_loops(self.f, reach, &preds, true) {
            loop_has_ymm[h as usize] = members.iter().enumerate().any(|(b, &m)| {
                m && self.f.blocks[b].insts.iter().enumerate().any(|(ii, i)| match i {
                    Inst::Call(Callee::Asm(_), ..) => true,
                    Inst::Call(..) => self.call_v256_save(self.al.inst_pos(b, ii), true),
                    _ => inst_dirties_ymm(self.f, i, avx2),
                })
            });
        }
        let mut clear: Vec<bool> = (0..nb)
            .map(|p| reach[p] && out[p] && !live[p] && self.f.blocks[p].term.succs().any(|s| self.depth[p] < self.depth[s as usize] && !loop_has_ymm[s as usize]))
            .collect();
        let (ins, _) = self.ymm_fixpoint(&rpo, &preds, &pads, &clear, avx2);
        // (an end that the final state reaches clean emits nothing: not kept from thru_blocks)
        for p in 0..nb {
            clear[p] = clear[p] && self.ymm_transfer(p, ins[p], false, avx2);
        }
        self.ymm_in_dirty = ins;
        self.ymm_clear_end = clear;
    }

    /// The loop heads aligned to 16 bytes (LLVM MachineBlockPlacement::alignBlocks, x86's 16-byte
    /// loop alignment): a block that a later block jumps back to, not cold next to the entry
    /// (frequency >= entry / 5), entered mostly by its back edges: the block laid out before it
    /// does not fall into it, or what falls in is at most a fifth of its frequency. Only with
    /// frequencies.
    fn loop_heads(&self, reach: &[bool]) -> Vec<bool> {
        let nb = self.f.blocks.len();
        let mut a = vec![false; nb];
        // (no frequencies, as in builds below O3: no padding -- aligning every head of every loop,
        // cold ones included, cost reconcile 3.5% of its bytes in nops; the allocator's loop split
        // hands on frequencies for its blocks)
        if !self.align_loops || self.freq.is_none() {
            return a;
        }
        for bj in 0..nb {
            if !reach[bj] || self.is_sunk(bj) {
                continue;
            }
            for s in self.f.blocks[bj].term.succs() {
                let t = self.thru(s) as usize;
                if t <= bj && t > 0 && reach[t] {
                    a[t] = true;
                }
            }
        }
        if let Some(fr) = &self.freq {
            let entry = fr.first().copied().unwrap_or(0.0);
            let mut prev: Option<usize> = None;
            for b in 0..nb {
                if !reach[b] {
                    continue;
                }
                if a[b] {
                    let h = fr[b];
                    let fall = prev.map_or(0.0, |p| {
                        let into = self.f.blocks[p].term.succs().filter(|&x| self.thru(x) as usize == b).count();
                        if into == 0 { 0.0 } else { fr[p] * into as f32 / self.f.blocks[p].term.succs().count().max(1) as f32 }
                    });
                    a[b] = h >= entry * 0.2 && fall <= h * 0.2;
                }
                prev = Some(b);
            }
        }
        a
    }

    /// The second pass: per loop head `align` picked, the bytes from its start to the end of its
    /// last latch in the first pass, when that is at most a fetch line and the loop is innermost
    /// (no other aligned head between: an inner padding may grow in this pass, the code around it
    /// only shrinks, so the first pass's length bounds this pass's); 0 otherwise. The first pass
    /// knows no lengths yet: its paddings are the 16-byte ones.
    fn fit_lens(&self, align: &[bool], reach: &[bool]) -> Vec<u32> {
        let Some(h) = self.fwd_hint.as_ref().filter(|_| self.loop_fit) else { return vec![0; self.f.blocks.len()] };
        self.loop_fit_lengths(align, reach, &h.1, |l| self.next_block.get(l).and_then(|&n| h.1.get(n as usize)).copied())
    }

    fn loop_fit_lengths(&self, align: &[bool], reach: &[bool], starts: &[usize], end_of: impl Fn(usize) -> Option<usize>) -> Vec<u32> {
        let nb = self.f.blocks.len();
        let mut out = vec![0; nb];
        if !self.loop_fit { return out; }
        let mut latch = vec![usize::MAX; nb];
        for bj in 0..nb {
            if !reach[bj] || self.is_sunk(bj) {
                continue;
            }
            for s in self.f.blocks[bj].term.succs() {
                let t = self.thru(s) as usize;
                if t <= bj && align.get(t) == Some(&true) && (latch[t] == usize::MAX || latch[t] < bj) {
                    latch[t] = bj;
                }
            }
        }
        for t in 0..nb {
            let l = latch[t];
            if l == usize::MAX || (t + 1..=l).any(|b| align.get(b) == Some(&true)) {
                continue;
            }
            let start = starts[t];
            let end = end_of(l).unwrap_or(usize::MAX);
            if start != usize::MAX && end != usize::MAX && end > start && end - start <= LOOP_LINE {
                out[t] = (end - start) as u32;
            }
        }
        out
    }

    /// A never-run block that sink_cold_blocks (or the profile layout before it) put behind the
    /// hot code: its jump back to a block before it closes no loop.
    fn is_sunk(&self, b: usize) -> bool {
        self.sunk && self.f.blocks[b].count == 0.0
    }

    fn thru(&self, b: u32) -> u32 {
        self.thru.get(b as usize).copied().unwrap_or(b)
    }

    fn jump_to(&mut self, target: u32, bi: usize) {
        let target = self.thru(target);
        if self.thru(self.next_block[bi]) != target {
            if let Some(sites) = &mut self.branch_sites {
                sites.push(BranchSite { raw: self.a.pos(), pos: 0, len: 2, fragment: BranchFragment::Jump { op: 0xeb, target } });
                self.a.jmp32();
                return;
            }
            // a backward jump (loop back edge) to a placed block in rel8 range: jmp rel8
            if let Some(rel) = self.short_back(target) {
                self.a.byte(0xeb);
                self.a.byte(rel as u8);
                return;
            }
            if self.short_fwd(target) {
                self.a.byte(0xeb);
                self.fixups8.push((self.a.pos(), target));
                self.a.byte(0);
                return;
            }
            let p = self.a.jmp32();
            self.fixups.push((p, target));
        }
    }

    fn jcc_to(&mut self, cc: u8, target: u32) {
        let target = self.thru(target);
        if let Some(sites) = &mut self.branch_sites {
            sites.push(BranchSite { raw: self.a.pos(), pos: 0, len: 2, fragment: BranchFragment::Jump { op: 0x70 | cc, target } });
            self.a.jcc32(cc);
            return;
        }
        if let Some(rel) = self.short_back(target) {
            self.a.byte(0x70 | cc);
            self.a.byte(rel as u8);
            return;
        }
        if self.short_fwd(target) {
            self.a.byte(0x70 | cc);
            self.fixups8.push((self.a.pos(), target));
            self.a.byte(0);
            return;
        }
        let p = self.a.jcc32(cc);
        self.fixups.push((p, target));
    }

    /// A forward jump to `target` (not placed yet) starts here: recorded for the second pass; in
    /// the second pass, whether it fits rel8. Between the jump and its target the second pass
    /// emits the same instructions as the first, some jumps shorter, none longer, so the
    /// first pass's distance bounds this one (the patch checks it: `short_miss`).
    fn short_fwd(&mut self, target: u32) -> bool {
        let k = self.fwd_at.len();
        self.fwd_at.push(self.a.pos());
        self.fwd_pads.push(self.pads_n);
        let Some(h) = &self.fwd_hint else { return false };
        match (h.0.get(k), h.1.get(target as usize), h.2.get(k), h.3.get(target as usize)) {
            (Some(&c1), Some(&t1), Some(&p1), Some(&pt)) if t1 != usize::MAX && t1 > c1 => {
                let room: usize = self.pad_room.get(p1 as usize..(pt as usize).max(p1 as usize)).map_or(15 * pt.saturating_sub(p1) as usize, |r| r.iter().map(|&x| x as usize).sum());
                t1 - c1 - 2 + room <= 127
            }
            _ => false,
        }
    }

    /// rel8 of a two-byte jump emitted here to an already placed block, when it fits (forward
    /// targets are not placed yet: they keep rel32 and a fixup)
    fn short_back(&self, target: u32) -> Option<i8> {
        let at = *self.block_pos.get(target as usize)?;
        if at == usize::MAX {
            return None;
        }
        i8::try_from(at as i64 - (self.a.pos() as i64 + 2)).ok()
    }

    /// cmp r, imm32 (sign-extended)
    /// cmp x, y (flags of x - y); a spilled operand is read by the compare itself
    /// (cmp r, [rbp - o] / cmp [rbp - o], r) instead of loaded into a scratch first
    fn cmp_vregs(&mut self, options: &relax_session::Options, x: VReg, y: VReg) {
        match (self.uloc(x), self.uloc(y)) {
            (_, Loc::Stack(o)) => {
                let rx = self.use_i(options, x, R10);
                let d = self.spill_disp(o);
                // REX.W 3B /r: cmp r64, r/m64
                self.a.rex(true, rx, 0, RBP, false);
                self.a.byte(0x3b);
                self.a.modrm_mem(rx, RBP, d);
            }
            (Loc::Stack(o), _) => {
                let ry = self.use_i(options, y, R11);
                let d = self.spill_disp(o);
                // REX.W 39 /r: cmp r/m64, r64
                self.a.rex(true, ry, 0, RBP, false);
                self.a.byte(0x39);
                self.a.modrm_mem(ry, RBP, d);
            }
            _ => {
                let rx = self.use_i(options, x, R10);
                let ry = self.use_i(options, y, R11);
                self.a.alu_rr(0x39, rx, ry);
            }
        }
    }

    fn cmp_imm(&mut self, r: u8, k: i64) {
        if k == 0 {
            // test r, r: the flags of cmp r, 0 (CF = OF = 0), one byte shorter
            self.a.alu_rr(0x85, r, r);
            return;
        }
        if k as i32 as i64 != k {
            // no 64-bit immediate form: compare against the value in the scratch register
            self.a.mov_ri(R11, k);
            self.a.alu_rr(0x39, r, R11);
            return;
        }
        self.a.rex(true, 0, 0, r, false);
        if (-128..128).contains(&k) {
            self.a.byte(0x83);
            self.a.modrm_rr(7, r);
            self.a.byte(k as i8 as u8);
        } else {
            self.a.byte(0x81);
            self.a.modrm_rr(7, r);
            self.a.u32(k as i32 as u32);
        }
    }

    /// cmp <sz bytes> [rb + disp], k (k fits the width's immediate: load_cmp_fits)
    fn cmp_mem_imm(&mut self, rb: u8, disp: i32, sz: u8, k: i64) {
        let small = (-128..128).contains(&k);
        if sz == 2 {
            self.a.byte(0x66);
        }
        self.a.rex(sz == 8, 0, 0, rb, false);
        match sz {
            1 => self.a.byte(0x80),
            _ if small => self.a.byte(0x83),
            _ => self.a.byte(0x81),
        }
        self.a.modrm_mem(7, rb, disp);
        match sz {
            1 => self.a.byte(k as u8),
            _ if small => self.a.byte(k as i8 as u8),
            2 => {
                self.a.byte(k as u8);
                self.a.byte((k >> 8) as u8);
            }
            _ => self.a.u32(k as i32 as u32),
        }
    }

    fn term(&mut self, options: &relax_session::Options, t: &Term, bi: usize, fused: Option<Cmp>) {
        match t {
            Term::Jump(target) => self.jump_to(*target, bi),
            Term::Branch(_, tt, ff) | Term::BranchCmp(_, tt, ff) => {
                let next = self.next_block[bi];
                // integer condition code for the branch's condition true
                let icond: Option<u8> = match fused {
                    // the flags of the compare just made for its value (or a select on it)
                    Some(cmp @ (Cmp::R(..) | Cmp::K(..))) if self.sel_flags.is_some_and(|(fc, _)| fc == cmp) && (!self.sel_gap || self.a.flags_kept()) => self.sel_flags.map(|(_, cc)| cc),
                    Some(Cmp::R(cond, signed, _, _)) if self.load_cmp.is_some() => {
                        let (base, off, other, load_lhs) = self.load_cmp.take().unwrap();
                        let ro = self.use_i(options, other, R10);
                        let (rb, disp) = self.base_disp(options, base, R11, off);
                        // REX.W 39 /r: cmp r/m64, r64 (load - r); REX.W 3B /r: cmp r64, r/m64 (r - load)
                        self.a.rex(true, ro, 0, rb, false);
                        self.a.byte(if load_lhs { 0x39 } else { 0x3b });
                        self.a.modrm_mem(ro, rb, disp);
                        Some(icc(cond, signed))
                    }
                    Some(Cmp::R(cond, signed, x, y)) => {
                        self.cmp_vregs(options, x, y);
                        Some(icc(cond, signed))
                    }
                    Some(Cmp::K(cond, signed, _, _)) if self.load_fuse.is_some() => {
                        let (base, off, sz, k) = self.load_fuse.take().unwrap();
                        let (rb, disp) = self.base_disp(options, base, R11, off);
                        self.cmp_mem_imm(rb, disp, sz, k);
                        Some(icc(cond, signed))
                    }
                    Some(Cmp::K(cond, signed, x, k)) => match self.test_fuse.take() {
                        Some((src, mask)) => {
                            // test src, imm32 (F7 /0 id): 32-bit for a mask within 32 bits, REX.W
                            // for a negative one (sign-extended to 64)
                            let rs = self.use_i(options, src, R10);
                            self.a.rex(mask < 0, 0, 0, rs, false);
                            self.a.byte(0xf7);
                            self.a.modrm_rr(0, rs);
                            self.a.u32(mask as i32 as u32);
                            Some(icc(cond, signed))
                        }
                        None => {
                            let rx = self.use_i(options, x, R10);
                            // ZF of the ALU instruction that just wrote x is x == 0
                            if !(k == 0 && matches!(cond, Cond::Eq | Cond::Ne) && self.last_alu == Some((rx, self.a.pos()))) {
                                self.cmp_imm(rx, k);
                            }
                            Some(icc(cond, signed))
                        }
                    },
                    // the op just made for its value set them (ovf_op), and only flag-neutral code
                    // came after it
                    Some(cmp @ Cmp::O(..)) if self.ovf_flags == Some(cmp) && self.a.flags_kept() => Some(CC_O),
                    Some(cmp @ Cmp::O(..)) => Some(self.cmp_flags(options, cmp).0),
                    Some(Cmp::F(cond, f64_, x, y)) => {
                        let (cc, parity) = if let Some((base, off, t)) = self.fload_cmp.take() {
                            // fload_cmp_ok ensures the loaded operand goes on the right.
                            let ro = self.use_f(if x == t { y } else { x }, XS);
                            let (rb, disp) = self.base_disp(options, base, R11, off);
                            self.a.sse_rm(if f64_ { 0x66 } else { 0 }, 0x2e, ro, rb, disp);
                            Self::float_cc(cond)
                        } else {
                            self.float_flags(cond, f64_, x, y, true)
                        };
                        if let Some(unordered) = parity {
                            self.jcc_to(CC_P, if unordered { *tt } else { *ff });
                        }
                        Some(cc)
                    }
                    None if self.load_fuse.is_some() => {
                        let (base, off, sz, k) = self.load_fuse.take().unwrap();
                        let (rb, disp) = self.base_disp(options, base, R11, off);
                        self.cmp_mem_imm(rb, disp, sz, k);
                        Some(CC_NE)
                    }
                    None if self.bt_fuse.is_some() => {
                        let (m, t) = self.bt_fuse.take().unwrap();
                        let rm = self.use_i(options, m, R10);
                        let rt = self.use_i(options, t, R11);
                        // bt rm, rt (REX.W 0F A3 /r): CF = bit rt of rm
                        self.a.rex(true, rt, 0, rm, false);
                        self.a.byte(0x0f);
                        self.a.byte(0xa3);
                        self.a.modrm_rr(rt, rm);
                        Some(CC_B)
                    }
                    None => {
                        let Term::Branch(c, ..) = t else { unreachable!("a BranchCmp carries its compare") };
                        let r = self.use_i(options, *c, R10);
                        self.a.test_rr(r, r);
                        Some(CC_NE)
                    }
                };
                let cc = icond.unwrap();
                // a target laid out at or before this block: a loop's back edge (taken while it runs)
                let back = |s: &Self, b: u32| s.block_pos.get(s.thru(b) as usize).map_or(false, |p| *p != usize::MAX);
                if self.thru(*tt) == self.thru(next) {
                    // fall into the true block: branch on the inverted condition
                    self.jcc_to(cc ^ 1, *ff);
                } else if self.thru(*ff) != self.thru(next) && back(self, *ff) && (!back(self, *tt) || (self.thru(*ff) == bi as u32 && self.thru(*tt) != bi as u32)
                    // both laid out above (a latch whose exit is a shared epilogue): the jcc takes
                    // the loop's back edge, the deeper target (cmp; jne loop -- not je exit; jmp loop)
                    || self.thru(*tt) != bi as u32 && self.depth.get(self.thru(*ff) as usize) > self.depth.get(self.thru(*tt) as usize)) {
                    // neither falls through and the false edge loops: the conditional jump takes the
                    // back edge (one taken branch per iteration instead of a not-taken jcc + jmp)
                    self.jcc_to(cc ^ 1, *ff);
                    self.jump_to(*tt, bi);
                } else {
                    self.jcc_to(cc, *tt);
                    self.jump_to(*ff, bi);
                }
            }
            Term::Switch(x, tab) => {
                // r10 = x - min; if r10 >u len - 1 { default }; jump through the table (scratch
                // r10 / r11 only: a value live into the targets may be in rax)
                // a spilled value loads straight into r10
                let r = self.use_i(options, *x, R10);
                if r != R10 {
                    self.a.mov_rr(R10, r);
                }
                if tab.min == 0 {
                } else if tab.min as i32 as i64 == tab.min {
                    // sub r10, imm32
                    for b in [0x49, 0x81, 0xea] {
                        self.a.byte(b);
                    }
                    self.a.u32(tab.min as i32 as u32);
                } else {
                    self.a.mov_ri(R11, tab.min);
                    self.a.alu_rr(0x29, R10, R11);
                }
                // cmp r10, imm32 (len - 1 < 4096), unless every way in bounds it (switch_in_range)
                if !self.switch_in_range.get(bi).copied().unwrap_or(false) {
                    for b in [0x49, 0x81, 0xfa] {
                        self.a.byte(b);
                    }
                    self.a.u32(tab.targets.len() as u32 - 1);
                    self.jcc_to(CC_A, tab.default);
                }
                if self.none_kernel {
                    // Keep x86_64-unknown-none .text pure instructions (no inline jump-table bytes).
                    if let Some((&last_t, init)) = tab.targets.split_last() {
                        for (idx, &t) in init.iter().enumerate() {
                            if idx <= 127 {
                                self.a.b.extend_from_slice(&[0x49, 0x83, 0xfa, idx as u8]);
                            } else {
                                self.a.b.extend_from_slice(&[0x49, 0x81, 0xfa]);
                                self.a.u32(idx as u32);
                            }
                            self.jcc_to(CC_E, t);
                        }
                        self.jump_to(last_t, bi);
                    } else {
                        self.jump_to(tab.default, bi);
                    }
                    return;
                }
                // lea r11, [rip + table]
                self.a.byte(0x4c);
                self.a.byte(0x8d);
                self.a.byte(0x1d);
                let at = self.a.pos();
                self.a.u32(0);
                // movsxd r10, dword [r11 + r10 * 4]; add r10, r11; jmp r10
                for b in [0x4f, 0x63, 0x14, 0x93, 0x4d, 0x01, 0xda, 0x41, 0xff, 0xe2] {
                    self.a.byte(b);
                }
                let start = self.a.pos();
                self.a.patch(at, start);
                for &t in &tab.targets {
                    let p = self.a.pos();
                    self.a.u32(0);
                    self.jt_fix.push((p, start, t));
                }
            }
            Term::Ret(vals) => {
                self.c_ret();
                let mut ni = 0;
                let mut nf = 0;
                let mut moves = Vec::new();
                for v in vals {
                    let dst = match self.f.vregs[v.0 as usize] {
                        Cls::I => {
                            ni += 1;
                            MLoc::R(if ni == 1 { RAX } else { RDX })
                        }
                        _ => {
                            nf += 1;
                            MLoc::F(nf as u8 - 1)
                        }
                    };
                    if let Some(s2) = self.mloc(*v) {
                        moves.push((dst, s2));
                    }
                }
                for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
                    self.mv(d, s2);
                }
                self.epilogue();
            }
            Term::Unreachable => self.a.ud2(),
            Term::Invoke(normal, unwind) => {
                // the call was the block's last instruction: unwinding returns to a landing
                // stub (see blocks_and_pool) that reloads what the normal path reloads
                let saves = self.al.saves.get(&self.cur_pos).cloned().unwrap_or_default();
                self.pads.push((self.last_call_ret, saves, *unwind));
                self.jump_to(*normal, bi);
            }
            Term::Resume => {
                self.call_far(Reloc::Resume);
                self.a.ud2();
            }
        }
    }

    /// Opmask k1 = the low `lanes` bits of mask vreg `m`, unless it holds them already (`k1_mask`)
    fn k1_from(&mut self, options: &relax_session::Options, m: VReg, lanes: u32) {
        if matches!(self.k1_mask, Some((v, bits)) if v == m && bits >= lanes) {
            return;
        }
        let r = self.use_i(options, m, R10);
        let bits = self.a.kmov_kr(1, r, lanes);
        self.k1_mask = Some((m, bits));
    }

    fn inst(&mut self, options: &relax_session::Options, i: &Inst) {
        match i {
            // recomputed at each use (Alloc::remat)
            Inst::Iconst(d, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::Mov(d, _) | Inst::IBinI(IOp::Add, _, d, _, _) if self.al.remat[d.0 as usize].is_some() => {}
            Inst::Sel(d, c, a, b) => self.sel(options, *d, *c, *a, *b),
            Inst::SelCmp(d, c, a, b) => self.sel_on(options, *d, *c, *a, *b),
            Inst::VMaskLoad(d, base, off, w, m) => {
                let vl = evex_vl(self.f.vregs[d.0 as usize]);
                self.k1_from(options, *m, mask_lanes(self.f, *d, *w));
                let (rb, off) = self.base_disp(options, *base, R11, *off);
                let xd = self.def_f(*d, XS);
                self.a.vmovdqu_k1(*w, vl, false, xd, rb, off);
                self.fin_f(*d, xd);
            }
            Inst::VMaskStore(base, off, v, w, m) => {
                let vl = evex_vl(self.f.vregs[v.0 as usize]);
                self.k1_from(options, *m, mask_lanes(self.f, *v, *w));
                let (rb, off) = self.base_disp(options, *base, R11, *off);
                let xv = self.use_f(*v, XS);
                self.a.vmovdqu_k1(*w, vl, true, xv, rb, off);
            }
            _ if self.ymm && z_inst(self.f, i) => self.z(options, i),
            _ if self.ymm && y_inst(self.f, i) => self.y(options, i),
            Inst::VShuffle(..) | Inst::VSel(..) | Inst::VFma(..) | Inst::VSplat(..) | Inst::VExtract(..) | Inst::VInsert(..) | Inst::VLoad(..) | Inst::VStore(..) | Inst::VAny(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::VConst(..) => self.vinst(options, i),
            Inst::VLoadX(d, base, idx, sh, off) => {
                let (ri, rb, off) = self.index_operands(options, *base, *idx, *off);
                let xd = self.def_f(*d, XS);
                self.a.sib = Some((ri, *sh));
                if self.f.vregs[d.0 as usize] == Cls::V256 {
                    self.a.vex_lm(0, 1, false, true, 0x10, xd, 0, rb, off); // vmovups ymm
                } else {
                    self.a.sse_rm(0, 0x10, xd, rb, off); // movups
                }
                self.fin_f(*d, xd);
            }
            Inst::VStoreX(base, idx, sh, off, v) => {
                let xv = self.use_f(*v, XS);
                let (ri, rb, off) = self.index_operands(options, *base, *idx, *off);
                self.a.sib = Some((ri, *sh));
                if self.f.vregs[v.0 as usize] == Cls::V256 {
                    self.a.vex_lm(0, 1, false, true, 0x11, xv, 0, rb, off);
                } else {
                    self.a.sse_rm(0, 0x11, xv, rb, off);
                }
            }
            Inst::VX(op, d, a, b) => self.vx(options, *op, *d, *a, *b),
            Inst::VX3(op, d, a, b, c) => self.vx3(*op, *d, *a, *b, *c),
            Inst::FMulAdd(np, na, w, d, a, b, c) => self.fma(options, *np, *na, *w, *d, *a, *b, *c),
            Inst::Coverage { .. } => unreachable!("coverage lowered before native emission"),
            // (removed by the coroutine transform before any pass)
            Inst::StorageDead(..) => {}
            Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) => self.atomic(options, i),
            Inst::TlsAddr(d, off) => self.tls_addr(*d, *off),
            Inst::TlsStatic(d, off) => self.tls_static(*d, *off),
            Inst::FpEnv(set, v) => self.fp_env(options, *set, *v),
            Inst::Cpuid(ds, a, b) => self.cpuid(options, *ds, *a, *b),
            Inst::Xgetbv(d, a) => self.xgetbv(options, *d, *a),
            Inst::IBinI(op, it, d, a, k) => self.ibin_imm(options, *op, *it, *d, *a, *k),
            Inst::ICmpI(c, signed, d, a, k) => {
                let ra = self.use_i(options, *a, R10);
                self.cmp_imm(ra, *k);
                let rd = self.def_i(*d, R10);
                self.a.setcc(icc(*c, *signed), rd);
                self.a.movzx8(rd, rd);
                self.fin_i(*d, rd);
            }
            Inst::Iconst(d, v) => {
                let r = self.def_i(*d, R10);
                self.a.mov_ri(r, *v);
                self.fin_i(*d, r);
            }
            Inst::Fconst(d, ..) if self.al.loc[d.0 as usize] == Loc::None => {}
            Inst::Fconst(d, bits, f64_) => {
                let x = self.def_fx(*d, XS);
                self.fconst_into(x, *bits, *f64_);
                self.fin_f(*d, x);
            }
            // pieces of one split value sharing a slot
            Inst::Mov(d, s) if matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) && self.al.loc[d.0 as usize] == self.al.loc[s.0 as usize] => {}
            Inst::Mov(d, s) => match self.f.vregs[d.0 as usize] {
                Cls::I => match (self.al.loc[d.0 as usize], self.uloc(*s)) {
                    // straight between a register and a spill slot
                    (Loc::Stack(o), Loc::Reg(r)) => {
                        if !self.al.store_skip.contains(&(self.cur_pos, d.0)) {
                            let disp = self.spill_disp(o);
                            self.a.store64(RBP, disp, r);
                        }
                        self.def_win_copy(*d, r);
                    }
                    (Loc::Reg(r), Loc::Stack(o)) => {
                        let disp = self.spill_disp(o);
                        self.load_spill(r, disp);
                    }
                    _ => {
                        let rs = self.use_i(options, *s, R10);
                        let rd = self.def_i(*d, R10);
                        self.a.mov_rr(rd, rs);
                        self.fin_i(*d, rd);
                    }
                },
                Cls::V256 => {
                    let xs = self.use_f(*s, XS);
                    let xd = self.def_f(*d, XS);
                    if xd != xs {
                        self.a.vex_l(0, 1, false, true, 0x28, xd, 0, xs); // vmovaps ymm
                    }
                    self.fin_f(*d, xd);
                }
                c => {
                    let xs = self.use_fx(*s, XS);
                    let xd = self.def_fx(*d, XS);
                    self.a.movf_rr(c == Cls::F64, xd, xs);
                    self.fin_f(*d, xd);
                }
            },
            Inst::IBin(op, it, d, a, b) => self.ibin(options, *op, *it, *d, *a, *b),
            Inst::IBit(o, d, a) => {
                let ra = self.use_i(options, *a, R10);
                let rd = self.def_i(*d, R10);
                let baseline_none = options.target == "x86_64-unknown-none";
                match o {
                    BitOp::Popcnt => self.a.f3_rr(0xb8, rd, ra),
                    BitOp::Ctz if baseline_none => {
                        // Universal x86_64 baseline (no BMI1 tzcnt): bsf + zero-input cmov 64.
                        self.a.bsf_bsr(0xbc, rd, ra);
                        self.a.mov_ri(R11, 64);
                        self.a.cmov_rr(CC_E, rd, R11);
                    }
                    BitOp::Clz if baseline_none => {
                        // Universal x86_64 baseline (no ABM lzcnt): bsr + cmovz 127 + xor 63.
                        // Zero input: 127 ^ 63 == 64; nonzero input: bit_index ^ 63 == 63 - bit_index.
                        self.a.bsf_bsr(0xbd, rd, ra);
                        self.a.mov_ri(R11, 127);
                        self.a.cmov_rr(CC_E, rd, R11);
                        self.a.xor_ri8(rd, 63);
                    }
                    BitOp::Ctz => self.a.f3_rr(0xbc, rd, ra),
                    BitOp::Clz => self.a.f3_rr(0xbd, rd, ra),
                    // bit reverse is expanded before allocation (no x86 instruction)
                    BitOp::Bswap | BitOp::Rev => {
                        self.a.mov_rr(rd, ra);
                        self.a.bswap(rd);
                    }
                }
                self.fin_i(*d, rd);
            }
            Inst::INeg(it, d, a) | Inst::INot(it, d, a) => {
                let ra = self.use_i(options, *a, R10);
                let rd = self.def_i(*d, R10);
                self.a.mov_rr(rd, ra);
                let ext = if matches!(i, Inst::INeg(..)) { 3 } else { 2 };
                self.a.grp3(ext, rd);
                if !self.low_only[d.0 as usize] {
                    self.a.extend(rd, it.bits, it.signed);
                }
                self.fin_i(*d, rd);
            }
            Inst::ICmp(c, signed, d, a, b) => {
                self.cmp_vregs(options, *a, *b);
                let rd = self.def_i(*d, R10);
                self.a.setcc(icc(*c, *signed), rd);
                self.a.movzx8(rd, rd);
                self.fin_i(*d, rd);
            }
            // min/max with a constant that is not NaN: x86 minsd/maxsd return their second
            // operand when either is NaN, which is then the constant -- Rust's answer -- in one
            // instruction. Equal operands (`0.0` and `-0.0`) give the constant too, on either side,
            // as rustc's code does (it moves a constant second and gives it on a tie)
            Inst::FBin(op @ (FOp::Min | FOp::Max), f64_, d, a, b) if self.mem_const.is_none() && (self.non_nan_const(*a, *f64_) || self.non_nan_const(*b, *f64_)) => {
                let (x, c) = if self.non_nan_const(*b, *f64_) { (*a, *b) } else { (*b, *a) };
                let xo = self.use_f(x, XS);
                let xc = self.use_f(c, XS2);
                let xd = self.def_f(*d, XS);
                let pfx = if *f64_ { 0xf2 } else { 0xf3 };
                let opc = if *op == FOp::Min { 0x5d } else { 0x5f };
                if self.avx {
                    self.a.vex_rr(if *f64_ { 3 } else { 2 }, 1, false, opc, xd, xo, xc);
                } else if xd == xc && xd != xo {
                    self.a.movf_rr(true, XS, xo);
                    self.a.sse_rr(pfx, opc, XS, xc, false);
                    self.a.movf_rr(true, xd, XS);
                } else {
                    self.a.movf_rr(true, xd, xo);
                    self.a.sse_rr(pfx, opc, xd, xc, false);
                }
                self.fin_f(*d, xd);
            }
            Inst::FBin(op @ (FOp::Min | FOp::Max), f64_, d, a, b) => {
                // Rust semantics: if one operand is NaN the other is returned; equal operands
                // (`0.0` and `-0.0`) give b, as rustc's code does for two values it knows nothing
                // of (the `MinLt` rewrite of a never-NaN b agrees: codegen opt min_max_non_nan)
                let xa = self.use_f(*a, XS);
                let xb = self.use_f(*b, XS2);
                let pfx = if *f64_ { 0xf2 } else { 0xf3 };
                let opc = if *op == FOp::Min { 0x5d } else { 0x5f };
                if self.avx {
                    // three instructions: tmp = op(a, b) (b if either is NaN); mask = b is NaN;
                    // d = mask ? a : tmp (xmm0/xmm1 clobbered via x64_clobbers)
                    let (tmp, mask, pp) = (1u8, 0u8, if *f64_ { 3 } else { 2 });
                    self.a.vex_rr(pp, 1, false, opc, tmp, xa, xb);
                    self.a.vex_rr(pp, 1, false, 0xc2, mask, xb, xb);
                    self.a.byte(3); // unordered
                    let xd = self.def_f(*d, XS);
                    self.a.vex_rr(1, 3, false, if *f64_ { 0x4b } else { 0x4a }, xd, tmp, xa); // vblendvpd/ps d, tmp, a, mask
                    self.a.byte(mask << 4);
                    self.fin_f(*d, xd);
                    return;
                }
                // XS2 <- b, XS <- a (copies first: d may alias either)
                if xb != XS2 {
                    self.a.movf_rr(true, XS2, xb);
                }
                if xa != XS {
                    self.a.movf_rr(true, XS, xa);
                }
                let xd = self.def_f(*d, XS);
                // tmp = op(a, b) yields b when either is NaN; then pick a when b is NaN
                let tmp = 1u8; // xmm0/xmm1 clobbered via x64_clobbers
                self.a.movf_rr(true, tmp, XS);
                self.a.sse_rr(pfx, opc, tmp, XS2, false); // tmp = op(a, b) (b if any NaN)
                // mask = b unordered with itself (b is NaN)
                self.a.movf_rr(true, 0, XS2);
                self.a.sse_rr(if *f64_ { 0xf2 } else { 0xf3 }, 0xc2, 0, 0, false);
                self.a.byte(3); // cmpunord
                // result = mask ? a : tmp  =  (a & mask) | (tmp & !mask)
                self.a.sse_rr(0x66, 0x54, XS, 0, false); // andpd XS(a), mask
                self.a.sse_rr(0x66, 0x55, 0, tmp, false); // andnpd mask -> !mask & tmp
                self.a.sse_rr(0x66, 0x56, 0, XS, false); // orpd
                self.a.movf_rr(true, xd, 0);
                self.fin_f(*d, xd);
            }
            Inst::FBin(op, f64_, d, a, b) if self.mem_load.is_some() => {
                // the other operand in a register, the loaded one as [base + off] (VEX / EVEX)
                let (t, base, index, off) = self.mem_load.take().unwrap();
                let opc = match op {
                    FOp::Add => 0x58,
                    FOp::Mul => 0x59,
                    FOp::Sub => 0x5c,
                    FOp::Div => 0x5e,
                    _ => unreachable!("x64: memory operand for {:?}", op),
                };
                let other = if *b == t { *a } else { *b };
                let xo = self.use_fx(other, XS);
                let xd = self.def_fx(*d, XS);
                let (rb, disp) = self.folded_load_address(options, base, index, off);
                let pp = if *f64_ { 3 } else { 2 };
                if xd >= 16 || xo >= 16 {
                    self.a.evex_m(pp, 1, *f64_, false, opc, xd, xo, rb, disp);
                } else {
                    self.a.vex_lm(pp, 1, false, false, opc, xd, xo, rb, disp);
                }
                self.fin_f(*d, xd);
            }
            Inst::FBin(op, f64_, d, a, b) if self.mem_const.is_some() => {
                // one operand is a constant folded into a [rip + pool] memory operand
                let (cv, bits) = self.mem_const.take().unwrap();
                let opc = match op {
                    FOp::Add => 0x58,
                    FOp::Mul => 0x59,
                    FOp::Sub => 0x5c,
                    FOp::Div => 0x5e,
                    _ => unreachable!("x64: pool operand for {:?}", op),
                };
                let xo = self.use_fx(if *b == cv { *a } else { *b }, XS);
                let xd = self.def_fx(*d, XS);
                self.vex_pool(if *f64_ { 3 } else { 2 }, opc, xd, xo, bits);
                self.fin_f(*d, xd);
            }
            Inst::FBin(op, f64_, d, a, b) if self.avx && a != b && (self.spill_of(*b).is_some() || (matches!(op, FOp::Add | FOp::Mul) && self.spill_of(*a).is_some())) => {
                // a spilled operand straight from its slot (vop xd, xa, [rbp - k]); a commutative
                // op takes either operand from memory
                let (x, m) = if self.spill_of(*b).is_some() { (*a, *b) } else { (*b, *a) };
                let disp = self.spill_of(m).unwrap();
                let opc = match op {
                    FOp::Add => 0x58,
                    FOp::Mul => 0x59,
                    FOp::Sub => 0x5c,
                    FOp::Div => 0x5e,
                    FOp::Min | FOp::MinLt => 0x5d,
                    FOp::Max | FOp::MaxGt => 0x5f,
                };
                let xa = self.use_fx(x, XS);
                let xd = self.def_fx(*d, XS);
                let pp = if *f64_ { 3 } else { 2 };
                if xd >= 16 || xa >= 16 {
                    self.a.evex_m(pp, 1, *f64_, false, opc, xd, xa, RBP, disp);
                } else {
                    self.a.vex_lm(pp, 1, false, false, opc, xd, xa, RBP, disp);
                }
                self.fin_f(*d, xd);
            }
            Inst::FBin(op, f64_, d, a, b) => {
                // AVX: the VEX / EVEX three-operand form reads and writes xmm16..31 in place
                let (xa, xb, xd) = if self.avx {
                    (self.use_fx(*a, XS), self.use_fx(*b, XS2), self.def_fx(*d, XS))
                } else {
                    (self.use_f(*a, XS), self.use_f(*b, XS2), self.def_f(*d, XS))
                };
                let pfx = if *f64_ { 0xf2 } else { 0xf3 };
                let opc = match op {
                    FOp::Add => 0x58,
                    FOp::Mul => 0x59,
                    FOp::Sub => 0x5c,
                    FOp::Div => 0x5e,
                    FOp::Min | FOp::MinLt => 0x5d,
                    FOp::Max | FOp::MaxGt => 0x5f,
                };
                if self.avx {
                    // three-operand VEX form: no copies
                    self.a.vex_rr(if *f64_ { 3 } else { 2 }, 1, false, opc, xd, xa, xb);
                } else if xd == xb && xd != xa && (*op == FOp::Add || *op == FOp::Mul) {
                    // commutative: d already holds b
                    self.a.sse_rr(pfx, opc, xd, xa, false);
                } else if xd == xb && xd != xa {
                    // compute in scratch to keep b intact
                    self.a.movf_rr(*f64_, XS, xa);
                    self.a.sse_rr(pfx, opc, XS, xb, false);
                    self.a.movf_rr(*f64_, xd, XS);
                } else {
                    self.a.movf_rr(*f64_, xd, xa);
                    self.a.sse_rr(pfx, opc, xd, xb, false);
                }
                self.fin_f(*d, xd);
            }
            Inst::FUnary(op, f64_, d, a) => {
                // the AVX sign masks have EVEX forms: xmm16..31 in place
                let (xa, xd) = if self.avx && matches!(op, FUn::Neg | FUn::Abs) { (self.use_fx(*a, XS), self.def_fx(*d, XS)) } else { (self.use_f(*a, XS), self.def_f(*d, XS)) };
                match op {
                    FUn::Neg | FUn::Abs => {
                        let sign = if *f64_ { 1u64 << 63 } else { 1u64 << 31 };
                        let neg = *op == FUn::Neg;
                        let mask = if neg { sign } else { sign - 1 };
                        let opc = if neg { 0x57 } else { 0x54 };
                        if xa >= 16 || xd >= 16 {
                            // vpxorq / vpandq (AVX-512F)
                            let at = self.a.evex_rip(1, 1, true, if neg { 0xef } else { 0xdb }, xd, xa);
                            self.float_literal(at, mask, 16);
                        } else if self.avx {
                            self.vex_pool(1, opc, xd, xa, mask);
                        } else if self.none_kernel || crate::stats::opt_off(options, "-xsignpool") {
                            self.a.mov_ri(R10, mask as i64);
                            self.a.movq_xr(XS2, R10, true);
                            self.a.movf_rr(*f64_, xd, xa);
                            self.a.sse_rr(0x66, opc, xd, XS2, false);
                        } else {
                            // Legacy xorpd / andpd require a 16-byte aligned m128.
                            self.a.movf_rr(*f64_, xd, xa);
                            let at = self.a.sse_rip(0x66, opc, xd);
                            self.vpool.push((at, u128::from(mask)));
                        }
                    }
                    FUn::Sqrt => {
                        self.a.break_dep(xd, xa);
                        self.a.sse_rr(if *f64_ { 0xf2 } else { 0xf3 }, 0x51, xd, xa, false);
                    }
                    FUn::Floor => self.a.roundf(*f64_, xd, xa, 1),
                    FUn::Ceil => self.a.roundf(*f64_, xd, xa, 2),
                    FUn::Trunc => self.a.roundf(*f64_, xd, xa, 3),
                    FUn::RoundEven => self.a.roundf(*f64_, xd, xa, 0),
                    FUn::RoundAway => self.round_away(*f64_, xd, xa),
                }
                self.fin_f(*d, xd);
            }
            Inst::FCmp(c, f64_, d, a, b) => {
                let (cc, parity) = self.float_flags(*c, *f64_, *a, *b, true);
                let rd = self.def_i(*d, R10);
                self.a.setcc(cc, rd);
                self.a.movzx8(rd, rd);
                if let Some(unordered) = parity {
                    self.a.setcc(if unordered { CC_P } else { CC_NP }, R11);
                    self.a.movzx8(R11, R11);
                    self.a.alu_rr(if unordered { 0x09 } else { 0x21 }, rd, R11);
                }
                self.fin_i(*d, rd);
            }
            Inst::Conv(c, d, s) => self.conv(options, *c, *d, *s),
            Inst::LoadX(m, d, base, idx, sh, off) => {
                // a spilled index loads into r10 (base: r11; the value may land in r10 too: the
                // load reads its address first)
                let (held, p0) = (self.r11_base.take(), self.a.pos());
                let ri = self.use_i(options, *idx, R10);
                let (rb, off, sd) = self.base_disp_held(options, *base, *off, held, p0);
                match m {
                    Mem::Int(n, signed) => {
                        let rd = self.def_i(*d, R10);
                        self.a.sib = Some((ri, *sh));
                        self.a.load_ext(rd, rb, off, *n, *signed);
                        self.fin_i(*d, rd);
                    }
                    Mem::F32 | Mem::F64 => {
                        let xd = self.def_fx(*d, XS);
                        self.a.sib = Some((ri, *sh));
                        self.a.loadf(*m == Mem::F64, xd, rb, off);
                        self.fin_f(*d, xd);
                    }
                }
                self.keep_r11_base(sd, Some(*d));
            }
            Inst::StoreX(m, base, idx, sh, off, src) => {
                // a spilled index loads into r10, the base into r11 (rax stays allocatable)
                let ri = self.use_i(options, *idx, R10);
                let (rb, off) = self.base_disp(options, *base, R11, *off);
                match m {
                    Mem::Int(n, _) => {
                        if let Some(k) = self.store_const(*src) {
                            self.a.sib = Some((ri, *sh));
                            self.a.store_imm(rb, off, k, *n);
                        } else if ri == R10 && !matches!(self.uloc(*src), Loc::Reg(_)) {
                            // index and value both need a scratch: the address goes to r11 first
                            self.a.sib = Some((R10, *sh));
                            self.a.lea(R11, rb, off);
                            let rs = self.use_i(options, *src, R10);
                            self.a.store_n(R11, 0, rs, *n);
                        } else {
                            let rs = self.use_i(options, *src, R10);
                            self.a.sib = Some((ri, *sh));
                            self.a.store_n(rb, off, rs, *n);
                        }
                    }
                    Mem::F32 | Mem::F64 => {
                        let xs = self.use_fx(*src, XS);
                        self.a.sib = Some((ri, *sh));
                        self.a.storef(*m == Mem::F64, rb, off, xs);
                    }
                }
            }
            Inst::Load(m, d, base, off) => {
                let (held, p0) = (self.r11_base.take(), self.a.pos());
                let (rb, off, sd) = self.base_disp_held(options, *base, *off, held, p0);
                match m {
                    Mem::Int(n, signed) => {
                        let rd = self.def_i(*d, R10);
                        self.a.load_ext(rd, rb, off, *n, *signed);
                        self.fin_i(*d, rd);
                    }
                    Mem::F32 | Mem::F64 => {
                        let xd = self.def_fx(*d, XS);
                        self.a.loadf(*m == Mem::F64, xd, rb, off);
                        self.fin_f(*d, xd);
                    }
                }
                self.keep_r11_base(sd, Some(*d));
            }
            Inst::Store(m, base, off, src) => {
                let (rb, off) = self.base_disp(options, *base, R11, *off);
                match m {
                    Mem::Int(n, _) => {
                        if let Some(k) = self.store_const(*src) {
                            self.a.store_imm(rb, off, k, *n);
                        } else {
                            let rs = self.use_i(options, *src, R10);
                            self.a.store_n(rb, off, rs, *n);
                        }
                    }
                    Mem::F32 | Mem::F64 => {
                        let xs = self.use_fx(*src, XS);
                        self.a.storef(*m == Mem::F64, rb, off, xs);
                    }
                }
            }
            Inst::SlotAddr(d, s) => {
                let rd = self.def_i(*d, R10);
                self.slot_addr_into(rd, *s);
                self.fin_i(*d, rd);
            }
            Inst::Addr(d, sym) => {
                let rd = self.def_i(*d, R10);
                if SymClass::of(self.sym_class, sym.id) == SymClass::Domain {
                    self.dom_addr(rd, *sym);
                } else {
                    self.mov_reloc(rd, Reloc::Sym(*sym));
                }
                self.fin_i(*d, rd);
            }
            Inst::FnAddr(d, id) => {
                let rd = self.def_i(*d, R10);
                self.mov_reloc(rd, Reloc::Thunk(*id));
                self.fin_i(*d, rd);
            }
            Inst::Call(c, args, rets) => self.call(options, c, args, rets),
            Inst::Copy(dst, src, size) => {
                // a slot copied onto its own storage (frame::slot_addr_positions): nothing moves
                let p = self.slot_pos[dst.0 as usize];
                if p != i64::MIN && p == self.slot_pos[src.0 as usize] {
                    return;
                }
                // an end that is a slot's address (+ k) is addressed off the frame, no register
                let (rd, od) = self.base_disp(options, *dst, R10, 0);
                let (rs, os) = self.base_disp(options, *src, R11, 0);
                // overlapping bytes of the frame (frame::copy_overlap; a verify build fails on it,
                // compile_freq): memmove order, each piece loaded whole before it is stored.
                // Valid RIR never gets here (a Copy is a memcpy): coalesce_slot_copies joins slots in
                // the RIR and keeps two apart where a copy between them would meet bytes of the
                // joined slot (codegen tests/slot_coalesce.rs
                // a_second_copy_at_another_offset_keeps_joined_slots_apart), and ptr::copy is a
                // memmove call, never a Copy. Kept as the release build's guard against a pass or
                // frame layout fault.
                let delta = crate::frame::copy_overlap(&self.slot_pos, *dst, *src, *size);
                // Interrupt handlers on the soft-float kernel target do not own the SIMD registers.
                let integer_only = options.target == "x86_64-unknown-none";
                if delta != 0 {
                    for (o, w) in crate::frame::copy_pieces(*size, if integer_only { 8 } else { 16 }, delta > 0) {
                        if w == 16 {
                            self.a.sse_rm(0, 0x10, XS, rs, os + o);
                            self.a.sse_rm(0, 0x11, XS, rd, od + o);
                        } else {
                            self.a.load_ext(RAX, rs, os + o, w, false);
                            self.a.store_n(rd, od + o, RAX, w);
                        }
                    }
                    return;
                }
                if *size >= 32 && *size <= 512 && !integer_only {
                    // 16-byte movups through the float scratch (rep movsb's start-up costs
                    // ~30 cycles: Option<T> moves of a few hundred bytes in hot paths)
                    let size = *size as i32;
                    let mut o = 0i32;
                    if self.avx && options.cpu.avx2 {
                        while o + 32 <= size {
                            self.a.vex_lm(0, 1, false, true, 0x10, XS, 0, rs, os + o);
                            self.a.vex_lm(0, 1, false, true, 0x11, XS, 0, rd, od + o);
                            o += 32;
                        }
                        if o + 16 <= size {
                            self.a.vex_lm(0, 1, false, false, 0x10, XS, 0, rs, os + o);
                            self.a.vex_lm(0, 1, false, false, 0x11, XS, 0, rd, od + o);
                            o += 16;
                        }
                    }
                    while o + 16 <= size {
                        self.a.sse_rm(0, 0x10, XS, rs, os + o);
                        self.a.sse_rm(0, 0x11, XS, rd, od + o);
                        o += 16;
                    }
                    // the tail in 8/4/2/1-byte pieces, not one overlapping 16-byte move: a value
                    // moved through several temporaries is copied with the same pieces each
                    // time, so every load reads exactly one earlier store (an overlapping tail
                    // made the next copy's [n-32, n-16) load span two stores: a failed store
                    // forward per chained copy)
                    for w in [8i32, 4, 2, 1] {
                        while o + w <= size {
                            self.a.load_ext(RAX, rs, os + o, w as u8, false);
                            self.a.store_n(rd, od + o, RAX, w as u8);
                            o += w;
                        }
                    }
                    return;
                }
                if *size > 128 {
                    // rep movsb (fast-string copy) with rdi/rsi/rcx preserved
                    self.a.push(RSI);
                    self.a.push(RDI);
                    self.a.push(RCX);
                    // (the source through rax first: either end may sit in rdi or rsi)
                    self.a.lea(RAX, rs, os);
                    self.a.lea(RDI, rd, od);
                    self.a.mov_rr(RSI, RAX);
                    self.a.mov_ri(RCX, *size as i64);
                    self.a.byte(0xf3);
                    self.a.byte(0xa4);
                    self.a.pop(RCX);
                    self.a.pop(RDI);
                    self.a.pop(RSI);
                    return;
                }
                let mut o = 0i32;
                let size = *size as i32;
                while o + 8 <= size {
                    self.a.load64(RAX, rs, os + o);
                    self.a.store64(rd, od + o, RAX);
                    o += 8;
                }
                while o + 4 <= size {
                    self.a.load_ext(RAX, rs, os + o, 4, false);
                    self.a.store_n(rd, od + o, RAX, 4);
                    o += 4;
                }
                while o < size {
                    self.a.load_ext(RAX, rs, os + o, 1, false);
                    self.a.store_n(rd, od + o, RAX, 1);
                    o += 1;
                }
            }
        }
    }

    /// All four lanes = the 32-bit constant `bits` (through r10).
    fn vsplat_const(&mut self, x: u8, bits: u32) {
        // movups x, [rip + 16-byte pool entry]
        self.a.rex(false, x, 0, 0, false);
        self.a.byte(0x0f);
        self.a.byte(0x10);
        self.a.byte(((x & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.vpool.push((at, bits as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001));
    }

    /// `op dst, src` two-address on a vector: d = a op b with aliasing handled.
    fn v2(&mut self, d: VReg, a: VReg, b: VReg, emit: &dyn Fn(&mut Asm, u8, u8)) {
        let xa = self.use_f(a, XS);
        let xb = self.use_f(b, XS2);
        let xd = self.def_f(d, XS);
        if xd == xb && xd != xa {
            self.a.movf_rr(true, 0, xa);
            emit(&mut self.a, 0, xb);
            self.a.movf_rr(true, xd, 0);
        } else {
            self.a.movf_rr(true, xd, xa);
            emit(&mut self.a, xd, xb);
        }
        self.fin_f(d, xd);
    }

    /// d = a op b: the VEX three-operand form with AVX (no copies), else the SSE two-address
    /// form. pp: 0 none / 1 66; map: 1 0F / 2 0F38 / 3 0F3A; imm for compares.
    fn v3(&mut self, d: VReg, a: VReg, b: VReg, pp: u8, map: u8, op: u8, imm: Option<u8>) {
        if self.avx {
            let direct = imm.is_none() && evex_direct(pp, map, op).is_some() && self.f.vregs[d.0 as usize] != Cls::V256;
            let (xa, xb, xd) = if direct {
                (self.use_fx(a, XS), self.use_fx(b, XS2), self.def_fx(d, XS))
            } else {
                (self.use_f(a, XS), self.use_f(b, XS2), self.def_f(d, XS))
            };
            self.a.vex_rr(pp, map, false, op, xd, xa, xb);
            if let Some(k) = imm {
                self.a.byte(k);
            }
            self.fin_f(d, xd);
            return;
        }
        let pfx = if pp == 1 { 0x66 } else { 0 };
        self.v2(d, a, b, &move |m: &mut Asm, x: u8, y: u8| {
            match map {
                1 => m.sse_rr(pfx, op, x, y, false),
                2 => m.sse_ext(pfx, 0x38, op, x, y),
                _ => m.sse_ext(pfx, 0x3a, op, x, y),
            }
            if let Some(k) = imm {
                m.byte(k);
            }
        });
    }


    fn vx3(&mut self, op: VX, d: VReg, a: VReg, b: VReg, c: VReg) {
        assert_eq!(op, VX::X86Sha256Rnds2);
        // xmm0 is the implicit WK input; save it before writing an aliased d.
        // xmm0/xmm1 are never allocated. Use xmm1 when d aliases the source b.
        let xc = self.use_f(c, 0);
        self.a.movf_rr(true, 0, xc);
        let xa = self.use_f(a, XS);
        let xb = self.use_f(b, XS2);
        let xd = self.def_f(d, XS);
        let tmp = if xd == xb && xd != xa { 1 } else { xd };
        self.a.movf_rr(true, tmp, xa);
        self.a.sse_ext(0, 0x38, 0xcb, tmp, xb);
        self.a.movf_rr(true, xd, tmp);
        self.fin_f(d, xd);
    }

    /// Lane-typed vector ops (core::arch intrinsics): SSE2 .. SSE4.1, xmm0/xmm1 as scratch.
    /// The 32-bit-lane float, compare and per-lane shift ops (`VW::S`); false for other ops.
    fn vx_lanes(&mut self, op: VX, d: VReg, a: VReg, b: VReg) -> bool {
        let _ = b;
        match op {
            VX::FAdd(VW::S, _) | VX::FSub(VW::S, _) | VX::FMul(VW::S, _) | VX::FDiv(VW::S, _) | VX::FMinNeon(VW::S) | VX::FMaxNeon(VW::S) | VX::FMinLt(VW::S) | VX::FMaxGt(VW::S) | VX::ShlV(VW::S) | VX::ShrSV(VW::S) | VX::ShrUV(VW::S) | VX::FCmp(_, VW::S) | VX::ICmp(_, VW::S) => {
                match op {
                    VX::FAdd(VW::S, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 0, 1, 0x58, None),
                    VX::FSub(VW::S, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 0, 1, 0x5c, None),
                    VX::FMul(VW::S, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 0, 1, 0x59, None),
                    VX::FDiv(VW::S, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 0, 1, 0x5e, None),
                    VX::FAdd(VW::S, NanBits::Neon) => self.neon_float(d, a, b, 0x58),
                    VX::FSub(VW::S, NanBits::Neon) => self.neon_float(d, a, b, 0x5c),
                    VX::FMul(VW::S, NanBits::Neon) => self.neon_float(d, a, b, 0x59),
                    VX::FDiv(VW::S, NanBits::Neon) => self.neon_float(d, a, b, 0x5e),
                    VX::FMinNeon(VW::S) => self.neon_float(d, a, b, 0x5d),
                    VX::FMaxNeon(VW::S) => self.neon_float(d, a, b, 0x5f),
                    VX::FMinLt(VW::S) => self.v3(d, a, b, 0, 1, 0x5d, None),
                    VX::FMaxGt(VW::S) => self.v3(d, a, b, 0, 1, 0x5f, None),
                    VX::ShlV(VW::S) | VX::ShrSV(VW::S) | VX::ShrUV(VW::S) => {
                        let xa = self.use_f(a, XS);
                        let xb = self.use_f(b, XS2);
                        let xd = self.def_f(d, XS);
                        let opc = match op {
                            VX::ShlV(_) => 0x47,
                            VX::ShrSV(_) => 0x46,
                            _ => 0x45,
                        };
                        self.a.vex_rr(1, 2, false, opc, xd, xa, xb); // vps{ll,ra,rl}vd
                        self.fin_f(d, xd);
                    }
                    VX::FCmp(c, VW::S) => {
                        let (x, y, pred) = match c {
                            Cond::Lt => (a, b, 1),
                            Cond::Le => (a, b, 2),
                            Cond::Gt => (b, a, 1),
                            Cond::Ge => (b, a, 2),
                            Cond::Eq => (a, b, 0),
                            Cond::Ne => (a, b, 4),
                        };
                        self.v3(d, x, y, 0, 1, 0xc2, Some(pred));
                    }
                    VX::ICmp(c, VW::S) => {
                        let (x, y, gt, not) = match c {
                            Cond::Eq => (a, b, false, false),
                            Cond::Ne => (a, b, false, true),
                            Cond::Gt => (a, b, true, false),
                            Cond::Lt => (b, a, true, false),
                            Cond::Le => (a, b, true, true),
                            Cond::Ge => (b, a, true, true),
                        };
                        self.v2(d, x, y, &move |m: &mut Asm, p: u8, q: u8| {
                            m.sse_rr(0x66, if gt { 0x66 } else { 0x76 }, p, q, false);
                            if not {
                                m.sse_rr(0x66, 0x76, 1, 1, false); // xmm1 = all ones
                                m.sse_rr(0x66, 0xef, p, 1, false);
                            }
                        });
                    }
                    _ => unreachable!(),
                }
            }
            VX::FNeg(VW::S) | VX::FAbs(VW::S) | VX::FSqrt(VW::S, _) | VX::FRound(VW::S, _) | VX::FToI(VW::S) | VX::IToF(VW::S) | VX::Neg(VW::S) => {
                let xa = self.use_f(a, XS);
                match op {
                    VX::FSqrt(_, NanBits::Neon) => self.neon_float(d, a, a, 0x51),
                    VX::FNeg(_) | VX::FAbs(_) => {
                        self.vsplat_const(1, if op == VX::FNeg(VW::S) { 0x8000_0000 } else { 0x7fff_ffff });
                        self.a.sse_rr(0, if op == VX::FNeg(VW::S) { 0x57 } else { 0x54 }, 1, xa, false);
                        let xd = self.def_f(d, XS);
                        self.a.movf_rr(true, xd, 1);
                        self.fin_f(d, xd);
                    }
                    VX::FSqrt(..) | VX::IToF(_) => {
                        let xd = self.def_f(d, XS);
                        self.a.sse_rr(0, if matches!(op, VX::FSqrt(..)) { 0x51 } else { 0x5b }, xd, xa, false);
                        self.fin_f(d, xd);
                    }
                    VX::FRound(_, RoundTo::Floor | RoundTo::Ceil | RoundTo::Trunc | RoundTo::Even) => {
                        let xd = self.def_f(d, XS);
                        self.a.sse_ext(0x66, 0x3a, 0x08, xd, xa); // roundps
                        self.a.byte(match op {
                            VX::FRound(_, RoundTo::Floor) => 9,
                            VX::FRound(_, RoundTo::Ceil) => 10,
                            VX::FRound(_, RoundTo::Even) => 8,
                            _ => 11,
                        });
                        self.fin_f(d, xd);
                    }
                    VX::FRound(_, RoundTo::Away) => {
                        // trunc(x + copysign(0.5 - ulp/2, x))
                        self.vsplat_const(1, 0x8000_0000);
                        self.a.sse_rr(0, 0x54, 1, xa, false);
                        self.vsplat_const(0, 0.49999997f32.to_bits());
                        self.a.sse_rr(0, 0x56, 1, 0, false);
                        self.a.movf_rr(true, 0, xa);
                        self.a.sse_rr(0, 0x58, 0, 1, false);
                        let xd = self.def_f(d, XS);
                        self.a.sse_ext(0x66, 0x3a, 0x08, xd, 0);
                        self.a.byte(11);
                        self.fin_f(d, xd);
                    }
                    VX::FToI(_) => {
                        // cvttps2dq gives 0x80000000 for NaN and out of range: NaN -> 0,
                        // x >= 2^31 -> 0x7fffffff (0x80000000 ^ all ones)
                        self.a.sse_rr(0xf3, 0x5b, 0, xa, false);
                        self.a.movf_rr(true, 1, xa);
                        self.a.sse_rr(0, 0xc2, 1, 1, false);
                        self.a.byte(3); // unord
                        self.a.sse_rr(0x66, 0xdf, 1, 0, false); // xmm1 = !nan & r
                        self.vsplat_const(XS2, 0x4f00_0000); // 2^31
                        self.a.sse_rr(0, 0xc2, XS2, xa, false);
                        self.a.byte(2); // 2^31 <= x
                        self.a.sse_rr(0x66, 0xef, 1, XS2, false);
                        let xd = self.def_f(d, XS);
                        self.a.movf_rr(true, xd, 1);
                        self.fin_f(d, xd);
                    }
                    VX::Neg(_) => {
                        self.a.sse_rr(0x66, 0xef, 0, 0, false);
                        self.a.sse_rr(0x66, 0xfa, 0, xa, false);
                        let xd = self.def_f(d, XS);
                        self.a.movf_rr(true, xd, 0);
                        self.fin_f(d, xd);
                    }
                    _ => unreachable!(),
                }
            }
            _ => return false,
        }
        true
    }

    /// xmm `x` = the 128-bit constant `v` (pool entry)
    fn vconst128(&mut self, x: u8, v: u128) {
        // movups x, [rip + 16-byte pool entry]
        self.a.rex(false, x, 0, 0, false);
        self.a.byte(0x0f);
        self.a.byte(0x10);
        self.a.byte(((x & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.vpool.push((at, v));
    }

    /// the sign bit of every lane of width `w`
    fn lane_signs(w: VW) -> u128 {
        let one: u128 = 1 << (w.bits() - 1);
        (0..128 / w.bits()).fold(0, |m, k| m | one << (k * w.bits()))
    }

    /// d byte i = (a ++ b) byte idx[i] (>= 32: 0): pshufb of each source with constant masks
    fn vshuffle(&mut self, d: VReg, a: VReg, b: VReg, idx: [u8; 16]) {
        let (mut ma, mut mb) = (0u128, 0u128);
        for (i, &k) in idx.iter().enumerate() {
            let (ka, kb) = match k {
                0..=15 => (k, 0x80),
                16..=31 => (0x80, k - 16),
                _ => (0x80, 0x80),
            };
            ma |= (ka as u128) << (8 * i);
            mb |= (kb as u128) << (8 * i);
        }
        let from_b = idx.iter().any(|&k| (16..32).contains(&k));
        if from_b {
            let xb = self.use_f(b, XS2);
            self.a.movf_rr(true, 0, xb);
            self.vconst128(XS2, mb);
            self.a.sse_ext(0x66, 0x38, 0x00, 0, XS2); // pshufb
        }
        let xa = self.use_f(a, XS);
        self.a.movf_rr(true, 1, xa);
        self.vconst128(XS2, ma);
        self.a.sse_ext(0x66, 0x38, 0x00, 1, XS2);
        if from_b {
            self.a.sse_rr(0x66, 0xeb, 1, 0, false); // por
        }
        let xd = self.def_f(d, XS);
        self.a.movf_rr(true, xd, 1);
        self.fin_f(d, xd);
    }

    /// Emit the two RIR instructions at the consumer's allocated position.
    fn emit_lane_pair(&mut self, first: &Inst, second: &Inst) {
        match (first, second) {
            (Inst::VX(VX::Extract(w, k), _, v, _), Inst::Conv(_, d, _)) => {
                let xv = self.use_fx(*v, XS);
                let xd = self.def_fx(*d, XS);
                match (*w, *k) {
                    (_, 0) => self.a.movf_rr(*w == VW::D, xd, xv),
                    (VW::D, 1) => self.a.vex_rr_any(1, 1, true, 0x15, xd, xv, xv), // vunpckhpd
                    (VW::S, k) => {
                        self.a.vex_rr_any(1, 1, false, 0x70, xd, 0, xv); // vpshufd: low lane selects k
                        self.a.byte(k);
                    }
                    _ => unreachable!("invalid float lane"),
                }
                self.fin_f(*d, xd);
            }
            (Inst::Conv(_, _, x), Inst::VX(op, d, v, _)) => {
                let xd = self.def_fx(*d, XS);
                let xx = self.use_fx(*x, XS2);
                match op {
                    VX::Splat(VW::D) if self.f.vregs[d.0 as usize] == Cls::V512 => {
                        // vbroadcastsd zmm, xmm: EVEX.512.66.0F38.W1 19 /r (AVX-512F; any of
                        // zmm0..31)
                        self.a.evex_prefix(1, 2, true, 2, 0, false, xd, 0, (xx >> 4) << 3, xx);
                        self.a.byte(0x19);
                        self.a.byte(0xc0 | ((xd & 7) << 3) | (xx & 7));
                        self.ymm_dirty = true;
                    }
                    VX::Splat(VW::D) if self.f.vregs[d.0 as usize] == Cls::V256 => {
                        // vbroadcastsd ymm, xmm: VEX.256.66.0F38.W0 19 /r (AVX2) or
                        // EVEX.256.66.0F38.W1 19 /r (AVX-512F+VL for ymm16..31)
                        if xd >= 16 || xx >= 16 {
                            self.a.evex_rr(1, 2, true, true, 0x19, xd, 0, xx);
                        } else {
                            self.a.vex_l(1, 2, false, true, 0x19, xd, 0, xx);
                        }
                        self.ymm_dirty = true;
                    }
                    VX::Splat(VW::D) => self.a.vex_rr_any(3, 1, true, 0x12, xd, 0, xx), // vmovddup
                    VX::FromLo64 => {
                        assert_eq!(self.f.vregs[d.0 as usize], Cls::V128, "FromLo64 targets 128-bit vector");
                        self.a.vex_rr_any(2, 1, true, 0x7e, xd, 0, xx); // vmovq clears the upper lane
                    }
                    VX::Insert(VW::D, k) => {
                        assert_eq!(self.f.vregs[d.0 as usize], Cls::V128, "Insert targets 128-bit vector");
                        let xv = self.use_fx(*v, XS);
                        if *k == 1 {
                            self.a.vex_rr_any(1, 1, true, 0x14, xd, xv, xx); // vunpcklpd
                        } else {
                            self.a.vex_rr_any(3, 1, true, 0x10, xd, xv, xx); // vmovsd
                        }
                    }
                    _ => unreachable!("invalid vector build"),
                }
                self.fin_f(*d, xd);
            }
            _ => unreachable!("a deferred float lane pair"),
        }
    }

    /// Wider lane arithmetic, number min/max, conversions and lane masks. Legacy and blend
    /// forms reserve xmm0/xmm1 through x64_clobbers; direct forms may use any allocated XMM.
    fn vx_wide(&mut self, options: &relax_session::Options, op: VX, d: VReg, a: VReg, b: VReg) -> bool {
        use VW::*;
        match op {
            VX::FAdd(D, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 1, 1, 0x58, None),
            VX::FSub(D, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 1, 1, 0x5c, None),
            VX::FMul(D, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 1, 1, 0x59, None),
            VX::FDiv(D, NanBits::Host | NanBits::Intel) => self.v3(d, a, b, 1, 1, 0x5e, None),
            VX::FMinLt(D) => self.v3(d, a, b, 1, 1, 0x5d, None),
            VX::FMaxGt(D) => self.v3(d, a, b, 1, 1, 0x5f, None),
            VX::FCmp(c, D) => {
                let (x, y, pred) = match c {
                    Cond::Lt => (a, b, 1),
                    Cond::Le => (a, b, 2),
                    Cond::Gt => (b, a, 1),
                    Cond::Ge => (b, a, 2),
                    Cond::Eq => (a, b, 0),
                    Cond::Ne => (a, b, 4),
                };
                self.v3(d, x, y, 1, 1, 0xc2, Some(pred));
            }
            VX::FNeg(w) | VX::FAbs(w) if matches!(w, S | D) && avx_f64vec(options) => {
                let xa = self.use_fx(a, XS);
                let xd = self.def_fx(d, XS);
                let neg = matches!(op, VX::FNeg(_));
                let signs = Self::lane_signs(w);
                let at = if xa >= 16 || xd >= 16 {
                    // vpandq/vpxorq require only AVX-512F + VL.
                    self.a.evex_rip(1, 1, true, if neg { 0xef } else { 0xdb }, xd, xa)
                } else {
                    self.a.vex_rip((w == D) as u8, 1, false, if neg { 0x57 } else { 0x54 }, xd, xa)
                };
                self.vpool.push((at, if neg { signs } else { !signs }));
                self.fin_f(d, xd);
            }
            VX::FSqrt(w, NanBits::Host | NanBits::Intel) if matches!(w, S | D) && avx_f64vec(options) => {
                let xa = self.use_fx(a, XS);
                let xd = self.def_fx(d, XS);
                self.a.vex_rr_any((w == D) as u8, 1, w == D, 0x51, xd, 0, xa);
                self.fin_f(d, xd);
            }
            VX::FMinNum(w) | VX::FMaxNum(w) => {
                // IEEE minimumNumber: min(a, b) gives b when either is NaN; where b is NaN,
                // take a (both NaN: a, a NaN)
                let pd = if w == D { 0x66 } else { 0 };
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xd = self.def_f(d, XS);
                let minmax = if matches!(op, VX::FMinNum(_)) { 0x5d } else { 0x5f };
                if avx_f64vec(options) {
                    self.a.vex_rr((w == D) as u8, 1, false, minmax, 1, xa, xb);
                    self.a.vex_rr((w == D) as u8, 1, false, 0xc2, 0, xb, xb);
                    self.a.byte(3); // unord: b is NaN
                    self.a.vex_rr(1, 3, false, if w == D { 0x4b } else { 0x4a }, xd, 1, xa);
                    self.a.byte(0); // vblendvp{s,d}, mask xmm0
                } else {
                    self.a.movf_rr(true, 1, xa);
                    self.a.sse_rr(pd, minmax, 1, xb, false);
                    self.a.movf_rr(true, 0, xb);
                    self.a.sse_rr(pd, 0xc2, 0, 0, false);
                    self.a.byte(3);
                    self.a.sse_ext(0x66, 0x38, if w == D { 0x15 } else { 0x14 }, 1, xa);
                    self.a.movf_rr(true, xd, 1);
                }
                self.fin_f(d, xd);
            }
            VX::FNeg(D) | VX::FAbs(D) | VX::FSqrt(D, NanBits::Host | NanBits::Intel) | VX::FRound(D, _) => {
                let xa = self.use_f(a, XS);
                match op {
                    VX::FNeg(_) | VX::FAbs(_) => {
                        let neg = op == VX::FNeg(D);
                        self.vconst128(1, if neg { Self::lane_signs(D) } else { !Self::lane_signs(D) });
                        self.a.sse_rr(0x66, if neg { 0x57 } else { 0x54 }, 1, xa, false);
                    }
                    VX::FSqrt(..) => self.a.sse_rr(0x66, 0x51, 1, xa, false),
                    VX::FRound(_, RoundTo::Away) => {
                        // trunc(x + copysign(0.5 - ulp/2, x))
                        self.vconst128(1, Self::lane_signs(D));
                        self.a.sse_rr(0x66, 0x54, 1, xa, false);
                        let h = 0.49999999999999994f64.to_bits() as u128;
                        self.vconst128(0, h | h << 64);
                        self.a.sse_rr(0x66, 0x56, 1, 0, false);
                        self.a.sse_rr(0x66, 0x58, 1, xa, false);
                        self.a.sse_ext(0x66, 0x3a, 0x09, 1, 1); // roundpd
                        self.a.byte(11);
                    }
                    VX::FRound(_, t) => {
                        self.a.sse_ext(0x66, 0x3a, 0x09, 1, xa);
                        self.a.byte(match t {
                            RoundTo::Floor => 9,
                            RoundTo::Ceil => 10,
                            RoundTo::Even => 8,
                            _ => 11,
                        });
                    }
                    _ => unreachable!(),
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 1);
                self.fin_f(d, xd);
            }
            VX::FCvtLo | VX::FCvtNarrow => {
                let xa = self.use_f(a, XS);
                if op == VX::FCvtLo {
                    self.a.sse_rr(0, 0x5a, 1, xa, false); // cvtps2pd
                } else {
                    let xb = self.use_f(b, XS2);
                    self.a.sse_rr(0x66, 0x5a, 0, xb, false); // cvtpd2ps
                    let xa = self.use_f(a, XS);
                    self.a.sse_rr(0x66, 0x5a, 1, xa, false);
                    self.a.sse_rr(0x66, 0x14, 1, 0, false); // unpcklpd
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 1);
                self.fin_f(d, xd);
            }
            VX::ICmp(c, w) | VX::UCmp(c, w) if w != S || matches!(op, VX::UCmp(..)) => {
                let (x, y, gt, not) = match c {
                    Cond::Eq => (a, b, false, false),
                    Cond::Ne => (a, b, false, true),
                    Cond::Gt => (a, b, true, false),
                    Cond::Lt => (b, a, true, false),
                    Cond::Le => (a, b, true, true),
                    Cond::Ge => (b, a, true, true),
                };
                let xy = self.use_f(y, XS2);
                self.a.movf_rr(true, 1, xy);
                let xx = self.use_f(x, XS);
                self.a.movf_rr(true, 0, xx);
                if gt && matches!(op, VX::UCmp(..)) {
                    // unsigned order = signed order with the sign bits flipped
                    self.vconst128(XS2, Self::lane_signs(w));
                    self.a.sse_rr(0x66, 0xef, 0, XS2, false);
                    self.a.sse_rr(0x66, 0xef, 1, XS2, false);
                }
                match (gt, w) {
                    (true, D) => self.a.sse_ext(0x66, 0x38, 0x37, 0, 1),
                    (false, D) => self.a.sse_ext(0x66, 0x38, 0x29, 0, 1),
                    (true, _) => self.a.sse_rr(0x66, [0x64, 0x65, 0x66][w as usize], 0, 1, false),
                    (false, _) => self.a.sse_rr(0x66, [0x74, 0x75, 0x76][w as usize], 0, 1, false),
                }
                if not {
                    self.a.sse_rr(0x66, 0x76, 1, 1, false); // all ones
                    self.a.sse_rr(0x66, 0xef, 0, 1, false);
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            VX::MinS(D) | VX::MaxS(D) | VX::MinU(D) | VX::MaxU(D) => {
                // mask = a > b (pcmpgtq, sign-flipped for unsigned), blendvpd picks by xmm0
                let xb = self.use_f(b, XS2);
                self.a.movf_rr(true, 1, xb);
                let xa = self.use_f(a, XS);
                self.a.movf_rr(true, 0, xa);
                if matches!(op, VX::MinU(_) | VX::MaxU(_)) {
                    self.vconst128(XS2, Self::lane_signs(D));
                    self.a.sse_rr(0x66, 0xef, 0, XS2, false);
                    self.a.sse_rr(0x66, 0xef, 1, XS2, false);
                }
                self.a.sse_ext(0x66, 0x38, 0x37, 0, 1);
                let min = matches!(op, VX::MinS(_) | VX::MinU(_));
                // min: a > b ? b : a; max: a > b ? a : b
                let (first, then) = if min { (a, b) } else { (b, a) };
                let x1 = self.use_f(first, XS);
                self.a.movf_rr(true, 1, x1);
                let x2 = self.use_f(then, XS2);
                self.a.sse_ext(0x66, 0x38, 0x15, 1, x2);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 1);
                self.fin_f(d, xd);
            }
            VX::MulLo(D) => {
                // lo(a) * lo(b) + ((hi(a) * lo(b) + lo(a) * hi(b)) << 32), pmuludq
                let xa = self.use_f(a, XS);
                self.a.movf_rr(true, 0, xa);
                self.a.sse_grp_imm(0x73, 2, 0, 32); // hi(a)
                let xb = self.use_f(b, XS2);
                self.a.sse_rr(0x66, 0xf4, 0, xb, false);
                self.a.movf_rr(true, 1, xb);
                self.a.sse_grp_imm(0x73, 2, 1, 32); // hi(b)
                let xa = self.use_f(a, XS);
                self.a.sse_rr(0x66, 0xf4, 1, xa, false);
                self.a.sse_rr(0x66, 0xd4, 0, 1, false);
                self.a.sse_grp_imm(0x73, 6, 0, 32);
                self.a.movf_rr(true, 1, xa);
                let xb = self.use_f(b, XS2);
                self.a.sse_rr(0x66, 0xf4, 1, xb, false);
                self.a.sse_rr(0x66, 0xd4, 0, 1, false);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            VX::Abs(D) => {
                // m = 0 > a; (a ^ m) - m
                let xa = self.use_f(a, XS);
                self.a.sse_rr(0x66, 0xef, 0, 0, false);
                self.a.sse_ext(0x66, 0x38, 0x37, 0, xa);
                self.a.movf_rr(true, 1, xa);
                self.a.sse_rr(0x66, 0xef, 1, 0, false);
                self.a.sse_rr(0x66, 0xfb, 1, 0, false);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 1);
                self.fin_f(d, xd);
            }
            VX::Neg(w) if w != S => {
                let xa = self.use_f(a, XS);
                self.a.sse_rr(0x66, 0xef, 0, 0, false);
                self.a.sse_rr(0x66, [0xf8, 0xf9, 0xfa, 0xfb][w as usize], 0, xa, false);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            VX::ShlV(D) | VX::ShrUV(D) => {
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xd = self.def_f(d, XS);
                self.a.vex_rr(1, 2, true, if op == VX::ShlV(D) { 0x47 } else { 0x45 }, xd, xa, xb); // vps{ll,rl}vq
                self.fin_f(d, xd);
            }
            VX::Narrow(w) if w != B => {
                // the low half of every lane, a's lanes then b's: a byte shuffle
                let (n, h) = (w.bits() as usize / 8, w.bits() as usize / 16);
                let lanes = 16 / n;
                let mut idx = [0u8; 16];
                for j in 0..2 * lanes {
                    for k in 0..h {
                        idx[j * h + k] = (j * n + k) as u8; // b's bytes are 16..31
                    }
                }
                self.vshuffle(d, a, b, idx);
            }
            VX::MoveMask(w) => {
                let xa = self.use_f(a, XS);
                let rd = self.def_i(d, R10);
                match w {
                    S => self.a.sse_rr(0, 0x50, rd, xa, false), // movmskps
                    D => self.a.sse_rr(0x66, 0x50, rd, xa, false), // movmskpd
                    B => self.a.sse_w(0, 0xd7, rd, xa, false), // pmovmskb
                    H => {
                        self.a.movf_rr(true, 0, xa);
                        self.a.sse_rr(0x66, 0x63, 0, 0, false); // packsswb: lanes to bytes, sign kept
                        self.a.sse_w(0, 0xd7, rd, 0, false);
                        self.a.extend(rd, 8, false);
                    }
                }
                self.fin_i(d, rd);
            }
            _ => return false,
        }
        let _ = options;
        true
    }

    fn vx(&mut self, options: &relax_session::Options, op: VX, d: VReg, a: VReg, b: VReg) {
        if self.vx_wide(options, op, d, a, b) || self.vx_lanes(op, d, a, b) {
            return;
        }
        if let VX::Clmul(k) = op {
            // pclmulqdq (66 0F 3A 44 /r ib): immediate bit 0 picks a's high qword, bit 4 b's
            let imm = (k & 1) | (k & 2) << 3;
            self.v2(d, a, b, &move |m, x, y| {
                m.sse_ext(0x66, 0x3a, 0x44, x, y);
                m.byte(imm);
            });
            return;
        }
        // SHA-NI has legacy SSE encodings only, with NO mandatory 66 prefix.
        // Do not route these through v3: AVX hosts must still get legacy SHA.
        let sha = match op {
            VX::X86Sha1Rnds4(k) => Some((0x3a, 0xcc, Some(k))),
            VX::X86Sha1NextE => Some((0x38, 0xc8, None)),
            VX::X86Sha1Msg1 => Some((0x38, 0xc9, None)),
            VX::X86Sha1Msg2 => Some((0x38, 0xca, None)),
            VX::X86Sha256Msg1 => Some((0x38, 0xcc, None)),
            VX::X86Sha256Msg2 => Some((0x38, 0xcd, None)),
            _ => None,
        };
        if let Some((map, opcode, imm)) = sha {
            self.v2(d, a, b, &move |m, x, y| {
                m.sse_ext(0, map, opcode, x, y);
                if let Some(k) = imm {
                    m.byte(k);
                }
            });
            return;
        }
        // binary op through the SSE two-address / VEX three-address form: (map, opcode)
        let bin = |op: VX| -> Option<(u8, u8)> {
            Some(match op {
                VX::Add(w) => (1, [0xfc, 0xfd, 0xfe, 0xd4][w as usize]),
                VX::Sub(w) => (1, [0xf8, 0xf9, 0xfa, 0xfb][w as usize]),
                VX::MulLo(VW::H) => (1, 0xd5),
                VX::MulLo(VW::S) => (2, 0x40),
                VX::MinS(VW::B) => (2, 0x38),
                VX::MinS(VW::H) => (1, 0xea),
                VX::MinS(VW::S) => (2, 0x39),
                VX::MaxS(VW::B) => (2, 0x3c),
                VX::MaxS(VW::H) => (1, 0xee),
                VX::MaxS(VW::S) => (2, 0x3d),
                VX::MinU(VW::B) => (1, 0xda),
                VX::MinU(VW::H) => (2, 0x3a),
                VX::MinU(VW::S) => (2, 0x3b),
                VX::MaxU(VW::B) => (1, 0xde),
                VX::MaxU(VW::H) => (2, 0x3e),
                VX::MaxU(VW::S) => (2, 0x3f),
                VX::CmpEq(w) => match w {
                    VW::D => (2, 0x29),
                    _ => (1, [0x74, 0x75, 0x76, 0][w as usize]),
                },
                VX::CmpGtS(w) => match w {
                    VW::D => (2, 0x37),
                    _ => (1, [0x64, 0x65, 0x66, 0][w as usize]),
                },
                VX::AddSatU(VW::B) => (1, 0xdc),
                VX::AddSatU(VW::H) => (1, 0xdd),
                VX::SubSatU(VW::B) => (1, 0xd8),
                VX::SubSatU(VW::H) => (1, 0xd9),
                VX::AddSatS(VW::B) => (1, 0xec),
                VX::AddSatS(VW::H) => (1, 0xed),
                VX::SubSatS(VW::B) => (1, 0xe8),
                VX::SubSatS(VW::H) => (1, 0xe9),
                VX::AvgU(VW::B) => (1, 0xe0),
                VX::AvgU(VW::H) => (1, 0xe3),
                VX::And => (1, 0xdb),
                VX::Or => (1, 0xeb),
                VX::Xor => (1, 0xef),
                VX::ZipLo(w) => (1, [0x60, 0x61, 0x62, 0x6c][w as usize]),
                VX::ZipHi(w) => (1, [0x68, 0x69, 0x6a, 0x6d][w as usize]),
                VX::MaddH => (1, 0xf5),
                VX::MaddUbs => (2, 0x04),
                VX::SadU8 => (1, 0xf6),
                VX::PackUsH => (1, 0x67),
                VX::PackSsH => (1, 0x63),
                VX::PackSsS => (1, 0x6b),
                VX::PackUsS => (2, 0x2b),
                VX::ByteShuffle => (2, 0x00),
                _ => return None,
            })
        };
        if let Some((map, opc)) = bin(op) {
            self.v3(d, a, b, 1, map, opc, None);
            return;
        }
        match op {
            VX::AndNot => {
                // pandn x, y = !x & y: d = !b & a
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                self.a.movf_rr(true, 0, xb);
                self.a.sse_rr(0x66, 0xdf, 0, xa, false);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            VX::Abs(w) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                self.a.sse_ext(0x66, 0x38, [0x1c, 0x1d, 0x1e, 0x1e][w as usize], xd, xa);
                self.fin_f(d, xd);
            }
            VX::ShlI(w, k) | VX::ShrUI(w, k) | VX::ShrSI(w, k) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, xa);
                let opc = [0x71, 0x71, 0x72, 0x73][w as usize];
                let ext = match op {
                    VX::ShlI(..) => 6,
                    VX::ShrUI(..) => 2,
                    _ => 4,
                };
                if w == VW::B {
                    // no byte shifts: shift 16-bit lanes and mask the bits that crossed
                    let k = k.min(if matches!(op, VX::ShrSI(..)) { 7 } else { 8 });
                    self.a.sse_grp_imm(0x71, ext, xd, k);
                    let m: u8 = match op {
                        VX::ShlI(..) => (0xffu32 << k) as u8,
                        _ => (0xffu32 >> k) as u8,
                    };
                    self.splat_byte(1, m);
                    self.a.sse_rr(0x66, 0xdb, xd, 1, false);
                    if let VX::ShrSI(..) = op {
                        // sign: (x ^ s) - s with s = 0x80 >> k
                        let sb = (0x80u32 >> k) as u8;
                        self.splat_byte(1, sb);
                        self.a.sse_rr(0x66, 0xef, xd, 1, false);
                        self.a.sse_rr(0x66, 0xf8, xd, 1, false);
                    }
                } else if matches!(op, VX::ShrSI(VW::D, _)) {
                    // SSE2 qword arithmetic shift: logical shift plus sign fill.
                    // Duplicate each qword's high dword, then broadcast its sign.
                    self.a.sse_rr(0x66, 0x70, 1, xd, false);
                    self.a.byte(0xf5);
                    self.a.sse_grp_imm(0x72, 4, 1, 31);
                    let k = k.min(63);
                    self.a.sse_grp_imm(0x73, 2, xd, k);
                    self.a.sse_grp_imm(0x73, 6, 1, 64 - k);
                    self.a.sse_rr(0x66, 0xeb, xd, 1, false);
                } else {
                    self.a.sse_grp_imm(opc, ext, xd, k);
                }
                self.fin_f(d, xd);
            }
            VX::ShufS(k) => {
                if self.avx {
                    // vpshufd (VEX, or EVEX for xmm16..31: no trip through the scratch register)
                    let xa = self.use_fx(a, XS);
                    let xd = self.def_fx(d, XS);
                    self.a.vex_rr(1, 1, false, 0x70, xd, 0, xa);
                    self.a.byte(k);
                    self.fin_f(d, xd);
                } else {
                    let xa = self.use_f(a, XS);
                    let xd = self.def_f(d, XS);
                    self.a.sse_rr(0x66, 0x70, xd, xa, false);
                    self.a.byte(k);
                    self.fin_f(d, xd);
                }
            }
            VX::BytesShrI(k) | VX::BytesShlI(k) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, xa);
                self.a.sse_grp_imm(0x73, if let VX::BytesShrI(_) = op { 3 } else { 7 }, xd, k);
                self.fin_f(d, xd);
            }
            VX::WidenLoU(w) | VX::WidenHiU(w) | VX::WidenLoS(w) | VX::WidenHiS(w) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                let mut src = xa;
                if matches!(op, VX::WidenHiU(_) | VX::WidenHiS(_)) {
                    self.a.movf_rr(true, 0, xa);
                    self.a.sse_grp_imm(0x73, 3, 0, 8);
                    src = 0;
                }
                let signed = matches!(op, VX::WidenLoS(_) | VX::WidenHiS(_));
                let opc = [0x20u8, 0x23, 0x25, 0x25][w as usize] + if signed { 0 } else { 0x10 };
                self.a.sse_ext(0x66, 0x38, opc, xd, src);
                self.fin_f(d, xd);
            }
            VX::PairAddLongU(w) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                if self.avx {
                    if w == VW::B {
                        // Unsigned bytes times signed ones: a pair sums to at most 510.
                        let at = self.a.vex_rip(1, 2, false, 0x04, xd, xa);
                        self.vpool.push((at, u128::from_le_bytes([1; 16])));
                    } else {
                        let (shift, group, add, mask) = if w == VW::H {
                            (16, 0x72, 0xfe, 0x0000ffff0000ffff_u64)
                        } else {
                            (32, 0x73, 0xd4, 0x00000000ffffffff_u64)
                        };
                        self.a.vex_rr(1, 1, false, group, 2, 0, xa);
                        self.a.byte(shift);
                        let at = self.a.vex_rip(1, 1, false, 0xdb, xd, xa); // vpand low lanes
                        self.vpool.push((at, (u128::from(mask) << 64) | u128::from(mask)));
                        self.a.vex_rr(1, 1, false, add, xd, xd, 0);
                    }
                    self.fin_f(d, xd);
                    return;
                }
                match w {
                    VW::B => {
                        // pmaddubsw(a, splat(1)): u8 pairs summed into u16 (no saturation: <= 510)
                        self.splat_byte(1, 1);
                        self.a.movf_rr(true, 0, xa);
                        self.a.sse_ext(0x66, 0x38, 0x04, 0, 1);
                        self.a.movf_rr(true, xd, 0);
                    }
                    VW::H => {
                        // (a & 0xffff) + (a >> 16) per 32-bit lane
                        self.a.movf_rr(true, 0, xa);
                        self.a.sse_grp_imm(0x72, 2, 0, 16);
                        self.a.movf_rr(true, 1, xa);
                        self.a.sse_grp_imm(0x72, 6, 1, 16);
                        self.a.sse_grp_imm(0x72, 2, 1, 16);
                        self.a.sse_rr(0x66, 0xfe, 0, 1, false);
                        self.a.movf_rr(true, xd, 0);
                    }
                    _ => {
                        // (a & 0xffffffff) + (a >> 32) per 64-bit lane
                        self.a.movf_rr(true, 0, xa);
                        self.a.sse_grp_imm(0x73, 2, 0, 32);
                        self.a.movf_rr(true, 1, xa);
                        self.a.sse_grp_imm(0x73, 6, 1, 32);
                        self.a.sse_grp_imm(0x73, 2, 1, 32);
                        self.a.sse_rr(0x66, 0xd4, 0, 1, false);
                        self.a.movf_rr(true, xd, 0);
                    }
                }
                self.fin_f(d, xd);
            }
            VX::Splat(VW::B) if self.avx && options.cpu.avx2 => {
                let ra = self.use_i(options, a, R10);
                let xd = self.def_f(d, XS);
                self.a.vex_rr(1, 1, false, 0x6e, xd, 0, ra); // vmovd xmm, r32
                self.a.vex_rr(1, 2, false, 0x78, xd, 0, xd); // vpbroadcastb xmm, xmm
                self.fin_f(d, xd);
            }
            VX::Splat(VW::D) if avx_f64vec(options) => {
                let xd = self.def_fx(d, XS);
                match (self.al.loc[a.0 as usize], self.al.remat[a.0 as usize]) {
                    (Loc::None, Remat::Const(0)) if xd >= 16 => self.a.evex_rr(1, 1, false, false, 0xef, xd, xd, xd),
                    (Loc::None, Remat::Const(0)) => self.a.vex_rr(0, 1, false, 0x57, xd, xd, xd),
                    (Loc::None, Remat::Const(k)) => {
                        let at = if xd >= 16 { self.a.evex_rip(3, 1, true, 0x12, xd, 0) } else { self.a.vex_rip(3, 1, false, 0x12, xd, 0) };
                        self.fpool.push((at, k as u64));
                    }
                    _ => {
                        let ra = self.use_i(options, a, R10);
                        self.a.vex_rr_any(1, 1, true, 0x6e, xd, 0, ra);
                        self.a.vex_rr_any(3, 1, true, 0x12, xd, 0, xd);
                    }
                }
                self.fin_f(d, xd);
            }
            VX::Splat(w) => {
                let ra = self.use_i(options, a, R10);
                let xd = self.def_f(d, XS);
                self.a.sse_w(0, 0x6e, xd, ra, w == VW::D); // movd / movq xmm, r
                match w {
                    VW::B => {
                        self.a.sse_rr(0x66, 0x60, xd, xd, false); // punpcklbw
                        self.a.sse_rr(0xf2, 0x70, xd, xd, false); // pshuflw 0
                        self.a.byte(0);
                        self.a.sse_rr(0x66, 0x70, xd, xd, false); // pshufd 0
                        self.a.byte(0);
                    }
                    VW::H => {
                        self.a.sse_rr(0xf2, 0x70, xd, xd, false);
                        self.a.byte(0);
                        self.a.sse_rr(0x66, 0x70, xd, xd, false);
                        self.a.byte(0);
                    }
                    VW::S => {
                        self.a.sse_rr(0x66, 0x70, xd, xd, false);
                        self.a.byte(0);
                    }
                    VW::D => self.a.sse_rr(0x66, 0x6c, xd, xd, false), // punpcklqdq
                }
                self.fin_f(d, xd);
            }
            VX::FromLo64 => {
                let ra = self.use_i(options, a, R10);
                let xd = self.def_f(d, XS);
                self.a.sse_w(0, 0x6e, xd, ra, true);
                self.fin_f(d, xd);
            }
            VX::Extract(w, k) => {
                let xa = self.use_f(a, XS);
                let rd = self.def_i(d, R10);
                match w {
                    VW::S | VW::D if k == 0 => {
                        self.a.sse_w(0, 0x7e, xa, rd, w == VW::D); // movd / movq r, xmm
                    }
                    VW::H => {
                        self.a.sse_w(0, 0xc5, rd, xa, false); // pextrw r32, xmm, k
                        self.a.byte(k);
                    }
                    _ => {
                        // pextrb / pextrd / pextrq r, xmm, k (reg = xmm, rm = r)
                        self.a.sse_w(0x3a, if w == VW::B { 0x14 } else { 0x16 }, xa, rd, w == VW::D);
                        self.a.byte(k);
                    }
                }
                self.fin_i(d, rd);
            }
            VX::Insert(w, k) => {
                let xa = self.use_f(a, XS);
                let rb = self.use_i(options, b, R10);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, xa);
                match w {
                    VW::H => self.a.sse_w(0, 0xc4, xd, rb, false),
                    VW::B => self.a.sse_w(0x3a, 0x20, xd, rb, false),
                    _ => self.a.sse_w(0x3a, 0x22, xd, rb, w == VW::D),
                }
                self.a.byte(k);
                self.fin_f(d, xd);
            }
            VX::MoveMaskB => {
                let xa = self.use_f(a, XS);
                let rd = self.def_i(d, R10);
                self.a.sse_w(0, 0xd7, rd, xa, false);
                self.fin_i(d, rd);
            }
            VX::AddAcross(w) | VX::MaxAcrossU(w) => {
                let xa = self.use_f(a, XS);
                let rd = self.def_i(d, R10);
                self.a.movf_rr(true, 0, xa);
                let max = matches!(op, VX::MaxAcrossU(_));
                // fold halves: 64-bit, 32-bit, 16-bit, 8-bit steps down to the lane width
                let steps: &[(u8, bool)] = match w {
                    VW::D => &[(8, true)],
                    VW::S => &[(8, true), (4, true)],
                    VW::H => &[(8, true), (4, true), (2, true)],
                    VW::B => &[(8, true), (4, true), (2, true), (1, true)],
                };
                for &(sh, _) in steps {
                    self.a.movf_rr(true, 1, 0);
                    self.a.sse_grp_imm(0x73, 3, 1, sh);
                    let opc: (u8, u8) = if max {
                        match w {
                            VW::B => (1, 0xde),
                            VW::H => (2, 0x3e),
                            _ => (2, 0x3f),
                        }
                    } else {
                        (1, [0xfc, 0xfd, 0xfe, 0xd4][w as usize])
                    };
                    if opc.0 == 1 {
                        self.a.sse_rr(0x66, opc.1, 0, 1, false);
                    } else {
                        self.a.sse_ext(0x66, 0x38, opc.1, 0, 1);
                    }
                }
                self.a.sse_w(0, 0x7e, 0, rd, w == VW::D); // movd / movq r, xmm0
                match w {
                    VW::B => self.a.extend(rd, 8, false),
                    VW::H => self.a.extend(rd, 16, false),
                    _ => {}
                }
                self.fin_i(d, rd);
            }
            _ => unreachable!("vx {:?}", op),
        }
    }

    /// xmm `x` = the byte `b` in every lane (via a general register)
    fn splat_byte(&mut self, x: u8, b: u8) {
        self.a.mov_ri(R11, (b as u64 * 0x0101_0101_0101_0101) as i64);
        self.a.sse_w(0, 0x6e, x, R11, true);
        self.a.sse_rr(0x66, 0x6c, x, x, false);
    }

    /// NEON float semantics on SSE. Only the four unallocated scratch XMMs are
    /// written until the final result; spilled inputs can therefore be reloaded.
    fn neon_float(&mut self, d: VReg, a: VReg, b: VReg, opc: u8) {
        let xa = self.use_f(a, XS);
        let xb = self.use_f(b, XS2);
        self.a.movf_rr(true, 1, xa);
        self.a.sse_rr(0, opc, 1, if opc == 0x51 { xa } else { xb }, false);
        if matches!(opc, 0x5d | 0x5f) {
            self.a.movf_rr(true, 0, xa);
            self.a.sse_rr(0, 0xc2, 0, xb, false);
            self.a.byte(0); // equal, including opposite signed zeros
            self.a.movf_rr(true, XS, xa);
            self.a.sse_rr(0, if opc == 0x5d { 0x56 } else { 0x54 }, XS, xb, false);
            self.a.sse_ext(0x66, 0x38, 0x10, 1, XS); // pblendvb, mask xmm0
        }
        self.a.movf_rr(true, 0, 1);
        self.a.sse_rr(0, 0xc2, 0, 0, false);
        self.a.byte(3); // unordered result -> positive default NaN
        self.vsplat_const(XS, 0x7fc00000);
        self.a.sse_ext(0x66, 0x38, 0x10, 1, XS);
        // Last selection wins: first operand NaN, then signaling NaNs in order.
        for (input, signaling) in [(b, false), (a, false), (b, true), (a, true)] {
            let x = self.use_f(input, XS);
            self.a.movf_rr(true, XS, x);
            self.a.movf_rr(true, 0, XS);
            self.a.sse_rr(0, 0xc2, 0, 0, false);
            self.a.byte(3);
            if signaling {
                self.a.movf_rr(true, XS2, XS);
                self.a.sse_grp_imm(0x72, 6, XS2, 9); // quiet bit -> sign bit
                self.a.sse_grp_imm(0x72, 4, XS2, 31);
                self.a.sse_rr(0x66, 0xdf, XS2, 0, false); // !quiet & nan
                self.a.movf_rr(true, 0, XS2);
            }
            self.vsplat_const(XS2, 0x00400000);
            self.a.sse_rr(0, 0x56, XS, XS2, false);
            self.a.sse_ext(0x66, 0x38, 0x10, 1, XS);
        }
        let xd = self.def_f(d, XS);
        self.a.movf_rr(true, xd, 1);
        self.fin_f(d, xd);
    }

    /// 128-bit vector instructions (SSE4.1; AVX2 for per-lane shifts, FMA3 for VFma).
    /// The index and base registers (and displacement) of an indexed access, as LoadX takes them:
    /// a spilled index in rax (r10 is the base's scratch).
    fn index_operands(&mut self, options: &relax_session::Options, base: VReg, idx: VReg, off: i32) -> (u8, u8, i32) {
        let ri = self.use_i(options, idx, RAX);
        let (rb, off) = self.base_disp(options, base, R11, off);
        (ri, rb, off)
    }

    /// The address of a float load folded into the next instruction (`mem_load`): its base
    /// register and displacement, and an index (scratch r10 when spilled, as LoadX: the base's is
    /// r11) set as the SIB of the next memory operand emitted. Called last, right before the
    /// instruction that reads it: an operand reload from the frame after it would take the index.
    fn folded_load_address(&mut self, options: &relax_session::Options, base: VReg, index: Option<(VReg, u8)>, off: i32) -> (u8, i32) {
        let Some((idx, sh)) = index else { return self.base_disp(options, base, R11, off) };
        let ri = self.use_i(options, idx, R10);
        let (rb, off) = self.base_disp(options, base, R11, off);
        self.a.sib = Some((ri, sh));
        (rb, off)
    }

    /// A 256-bit vector instruction (`pair256`): VEX.256 forms, three-operand.
    fn y(&mut self, options: &relax_session::Options, i: &Inst) {
        match *i {
            Inst::Mov(d, s) => {
                if matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) && self.al.loc[d.0 as usize] == self.al.loc[s.0 as usize] {
                    return;
                }
                let xs = self.use_f(s, XS);
                let xd = self.def_f(d, XS);
                if xd != xs {
                    self.a.vex_l(0, 1, false, true, 0x28, xd, 0, xs); // vmovaps ymm
                }
                self.fin_f(d, xd);
            }
            Inst::VLoad(d, base, off) => {
                let rb = self.use_i(options, base, R11);
                let xd = self.def_f(d, XS);
                self.a.vex_lm(0, 1, false, true, 0x10, xd, 0, rb, off); // vmovups ymm, [b + off]
                self.fin_f(d, xd);
            }
            Inst::VStore(base, off, v) => {
                let rb = self.use_i(options, base, R11);
                let xv = self.use_f(v, XS);
                self.a.vex_lm(0, 1, false, true, 0x11, xv, 0, rb, off); // vmovups [b + off], ymm
            }
            Inst::VSplat(d, s) => {
                let xs = if self.f.vregs[s.0 as usize] == Cls::I {
                    let rs = self.use_i(options, s, R10);
                    self.a.sse_rr(0x66, 0x6e, 0, rs, false); // movd xmm0, r32
                    0
                } else {
                    self.use_f(s, XS2)
                };
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 2, false, true, 0x18, xd, 0, xs); // vbroadcastss ymm, xmm
                self.fin_f(d, xd);
            }
            // a constant without a register is made at its uses (Alloc::remat)
            Inst::VConst(d, _) if self.al.loc[d.0 as usize] == Loc::None => {}
            Inst::VConst(d, bits) => {
                let xd = self.def_f(d, XS);
                self.vconst_y(xd, bits);
                self.fin_f(d, xd);
            }
            Inst::VFma(np, na, _, w, d, a, b, c) => {
                // (a negation here is keep_nan's: expand_fma_negations made the others explicit)
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xc = self.use_f(c, 1);
                let xd = self.def_f(d, XS);
                let k = match (np, na) {
                    (false, false) => 0,
                    (false, true) => 2,
                    (true, false) => 4,
                    (true, true) => 6,
                };
                // b stays the first factor, a the second (a NaN lane is b's, a's, then c's first:
                // rir::fma_nan_f32, as the scalar forms)
                if xd != xa && xd != xb {
                    // d = c; d (+-)= b*a: vf..231ps d, b, a
                    if xd != xc {
                        self.a.vex_l(0, 1, false, true, 0x28, xd, 0, xc);
                    }
                    self.a.vex_l(1, 2, w, true, 0xb8 + k, xd, xb, xa);
                } else if xd != xc {
                    if xd == xa {
                        // d is a: vf..213ps d, b, c (d = b*d +- c)
                        self.a.vex_l(1, 2, w, true, 0xa8 + k, xd, xb, xc);
                    } else {
                        // d is b: vf..132ps d, c, a (d = d*a +- c)
                        self.a.vex_l(1, 2, w, true, 0x98 + k, xd, xc, xa);
                    }
                } else {
                    self.a.vex_l(0, 1, false, true, 0x28, 0, 0, xc);
                    self.a.vex_l(1, 2, w, true, 0xb8 + k, 0, xb, xa);
                    self.a.vex_l(0, 1, false, true, 0x28, xd, 0, 0);
                }
                self.fin_f(d, xd);
            }
            Inst::VX(VX::WidenLoU(VW::S), d, a, _) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 2, false, true, 0x35, xd, 0, xa); // vpmovzxdq ymm, xmm
                self.fin_f(d, xd);
            }
            Inst::VX(VX::AddAcross(VW::D), d, a, _) => {
                let xa = self.use_f(a, XS);
                let rd = self.def_i(d, R10);
                self.a.vex_l(1, 3, false, true, 0x19, xa, 0, 0); // vextractf128 xmm0, ya, 1
                self.a.byte(1);
                self.a.vex_rr(1, 1, false, 0xd4, 0, 0, xa); // add the two halves
                self.a.vex_rr(1, 1, false, 0x73, 3, 1, 0); // vpsrldq xmm1, xmm0, 8
                self.a.byte(8);
                self.a.vex_rr(1, 1, false, 0xd4, 0, 0, 1);
                self.a.vex_rr(1, 1, true, 0x7e, 0, 0, rd); // vmovq r64, xmm0
                self.fin_i(d, rd);
            }
            Inst::VX(VX::Half(hi), d, a, _) => {
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS2);
                if hi {
                    self.a.vex_l(1, 3, false, true, 0x19, xa, 0, xd); // vextractf128 xd, ya, 1
                    self.a.byte(1);
                } else if xd != xa {
                    self.a.vex_l(0, 1, false, false, 0x28, xd, 0, xa); // vmovaps xmm
                }
                self.fin_f(d, xd);
            }
            Inst::VX(VX::Join, d, a, b) => {
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 3, false, true, 0x18, xd, xa, xb); // vinsertf128 yd, ya, xb, 1
                self.a.byte(1);
                self.fin_f(d, xd);
            }
            Inst::VSel(d, m, a, b) => {
                if self.byte_masks.get(m.0 as usize).copied().unwrap_or(false) {
                    // vpblendvb yd, yb, ya, ym (AVX2): a where the mask is set
                    let xm = self.use_f(m, 0);
                    let xa = self.use_f(a, XS);
                    let xb = self.use_f(b, XS2);
                    let xd = self.def_f(d, XS);
                    self.a.vex_l(1, 3, false, true, 0x4c, xd, xb, xa);
                    self.a.byte(xm << 4);
                    self.fin_f(d, xd);
                } else {
                    // (m & a) | (!m & b)
                    let xm = self.use_f(m, 1);
                    let xb = self.use_f(b, XS2);
                    self.a.vex_l(0, 1, false, true, 0x55, 0, xm, xb); // vandnps ymm0, m, b
                    let xa = self.use_f(a, XS);
                    self.a.vex_l(0, 1, false, true, 0x54, 1, xm, xa); // vandps ymm1, m, a
                    let xd = self.def_f(d, XS);
                    self.a.vex_l(0, 1, false, true, 0x56, xd, 0, 1); // vorps
                    self.fin_f(d, xd);
                }
            }
            Inst::VAny(d, v) => {
                let xv = self.use_f(v, XS);
                self.a.vex_l(1, 2, false, true, 0x17, xv, 0, xv); // vptest ymm
                let rd = self.def_i(d, R10);
                self.a.setcc(CC_NE, rd);
                self.a.movzx8(rd, rd);
                self.fin_i(d, rd);
            }
            Inst::VX(op, d, a, _) if Self::y_un_op(op) => self.y_un(op, d, a),
            Inst::VX(VX::ShlI(w @ (VW::H | VW::S | VW::D), k) | VX::ShrSI(w @ (VW::H | VW::S), k) | VX::ShrUI(w @ (VW::H | VW::S | VW::D), k), d, a, _) => {
                // vps{ll,ra,rl}{w,d,q} yd, ya, k: VEX.256.66.0F 71 / 72 / 73 /6, /4, /2 ib (vvvv =
                // the result)
                let ext = match op_of(i) {
                    VX::ShlI(..) => 6,
                    VX::ShrSI(..) => 4,
                    _ => 2,
                };
                let opc = match w {
                    VW::H => 0x71,
                    VW::S => 0x72,
                    _ => 0x73,
                };
                let xa = self.use_f(a, XS);
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 1, false, true, opc, ext, xd, xa);
                self.a.byte(k);
                self.fin_f(d, xd);
            }
            Inst::VX(VX::ICmp(c, w), d, a, b) => {
                // vpcmp{eq,gt}{b,w,d,q}, then not (xor all ones) for ne / le / ge
                let (x, y, gt, not) = match c {
                    Cond::Eq => (a, b, false, false),
                    Cond::Ne => (a, b, false, true),
                    Cond::Gt => (a, b, true, false),
                    Cond::Lt => (b, a, true, false),
                    Cond::Le => (a, b, true, true),
                    Cond::Ge => (b, a, true, true),
                };
                let (pp, map, ew, opc, _) = y_form(if gt { VX::CmpGtS(w) } else { VX::CmpEq(w) }).expect("a 256-bit compare");
                let xx = self.use_f(x, XS);
                let xy = self.use_f(y, XS2);
                let xd = self.def_f(d, XS);
                self.a.vex_l(pp, map, ew, true, opc, xd, xx, xy);
                if not {
                    self.a.vex_l(1, 1, false, true, 0x76, 1, 1, 1); // vpcmpeqd ymm1: all ones
                    self.a.vex_l(1, 1, false, true, 0xef, xd, xd, 1);
                }
                self.fin_f(d, xd);
            }
            Inst::VX(VX::Splat(w), d, a, _) => {
                // the scalar into xmm0, then vpbroadcast{b,w,d,q} yd, xmm0
                let ra = self.use_i(options, a, R10);
                self.a.movq_xr(0, ra, w == VW::D);
                let xd = self.def_f(d, XS);
                let opc = match w {
                    VW::B => 0x78,
                    VW::H => 0x79,
                    VW::S => 0x58,
                    VW::D => 0x59,
                };
                self.a.vex_l(1, 2, false, true, opc, xd, 0, 0);
                self.fin_f(d, xd);
            }
            Inst::VX(VX::FCmp(c, w), d, a, b) => {
                let (x, y, pred) = match c {
                    Cond::Lt => (a, b, 1),
                    Cond::Le => (a, b, 2),
                    Cond::Gt => (b, a, 1),
                    Cond::Ge => (b, a, 2),
                    Cond::Eq => (a, b, 0),
                    Cond::Ne => (a, b, 4),
                };
                let xx = self.use_f(x, XS);
                let xy = self.use_f(y, XS2);
                let xd = self.def_f(d, XS);
                self.a.vex_l(pd(w), 1, false, true, 0xc2, xd, xx, xy);
                self.a.byte(pred);
                self.fin_f(d, xd);
            }
            Inst::VX(op, d, a, b) => {
                let (pp, map, w, opc, swap) = y_form(op).unwrap_or_else(|| unreachable!("a 256-bit {op:?}"));
                let (x, y) = if swap { (b, a) } else { (a, b) };
                self.y3(pp, map, w, opc, d, x, y);
            }
            _ => unreachable!("not a 256-bit instruction"),
        }
    }

    /// `d = op(x, y)`, VEX.256 (pp, map, W, opcode): on ymm16..31 the EVEX.256 form (AVX-512VL)
    /// straight on the registers where the op has one (`evex_direct`: the bitwise ones as their
    /// dword forms, whose EVEX encodings need no AVX-512DQ), else through the scratch registers.
    fn y3(&mut self, pp: u8, map: u8, w: bool, opc: u8, d: VReg, x: VReg, y: VReg) {
        let xx = self.use_fx(x, XS);
        let xy = self.use_fx(y, XS2);
        let xd = self.def_fx(d, XS);
        if xx >= 16 || xy >= 16 || xd >= 16 {
            let (pp, opc) = match (pp, map, opc) {
                (0, 1, 0x54) => (1, 0xdb), // vandps -> vpandd
                (0, 1, 0x55) => (1, 0xdf), // vandnps -> vpandnd
                (0, 1, 0x56) => (1, 0xeb), // vorps -> vpord
                (0, 1, 0x57) => (1, 0xef), // vxorps -> vpxord
                _ => (pp, opc),
            };
            if let Some(ew) = evex_direct(pp, map, opc) {
                self.a.evex_rr(pp, map, ew, true, opc, xd, xx, xy);
                self.fin_f(d, xd);
                return;
            }
        }
        let xx = if xx >= 16 { self.mov_cls(x, XS, xx); XS } else { xx };
        let xy = if xy >= 16 { self.mov_cls(y, XS2, xy); XS2 } else { xy };
        let xd = if xd >= 16 { XS } else { xd };
        self.a.vex_l(pp, map, w, true, opc, xd, xx, xy);
        self.fin_f(d, xd);
    }

    /// The 256-bit unary lane forms `y_un` emits (pair256 op256_ints).
    fn y_un_op(op: VX) -> bool {
        use VW::*;
        matches!(op, VX::FNeg(S | D) | VX::FAbs(S | D) | VX::FSqrt(S | D, NanBits::Host | NanBits::Intel) | VX::FRound(S | D, _) | VX::IToF(S) | VX::FToI(S) | VX::Neg(_) | VX::Abs(B | H | S))
    }

    /// ymm `x` = the 32-bit constant `bits` in every lane (vbroadcastss ymm, [rip + entry]).
    fn ybcast(&mut self, x: u8, bits: u32) {
        self.ybcast_rip(x, false, bits as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001);
    }

    /// ymm `x` = the 64-bit constant `bits` in every lane (vbroadcastsd ymm, [rip + entry]).
    fn ybcast64(&mut self, x: u8, bits: u64) {
        self.ybcast_rip(x, true, bits as u128 * ((1u128 << 64) | 1));
    }

    /// vbroadcastss (`wide`: vbroadcastsd) ymm `x`, [rip + a pool entry of `entry`]: AVX
    fn ybcast_rip(&mut self, x: u8, wide: bool, entry: u128) {
        self.a.isa.avx = true;
        self.a.byte(0xc4);
        self.a.byte(((!(x >> 3) & 1) << 7) | (1 << 6) | (1 << 5) | 2);
        self.a.byte((15 << 3) | (1 << 2) | 1);
        self.a.byte(if wide { 0x19 } else { 0x18 });
        self.a.byte(((x & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.vpool.push((at, entry));
    }

    /// The unary 32-bit lane ops on ymm, the same sequences as their xmm forms (`vx_lanes`).
    /// Scratch ymm0/ymm1 and XS2 (a is read through XS).
    fn y_un(&mut self, op: VX, d: VReg, a: VReg) {
        let xa = self.use_f(a, XS);
        // the f64 forms: 66-prefixed (pd), vroundpd
        let wide = matches!(op, VX::FNeg(VW::D) | VX::FAbs(VW::D) | VX::FSqrt(VW::D, _) | VX::FRound(VW::D, _));
        let fp = wide as u8;
        // a sign bit / everything but the sign bit in every lane
        let ysign = |g: &mut Self, x: u8, magnitude: bool| match (wide, magnitude) {
            (true, false) => g.ybcast64(x, 0x8000_0000_0000_0000),
            (true, true) => g.ybcast64(x, 0x7fff_ffff_ffff_ffff),
            (false, false) => g.ybcast(x, 0x8000_0000),
            (false, true) => g.ybcast(x, 0x7fff_ffff),
        };
        match op {
            VX::FNeg(_) | VX::FAbs(_) => {
                let neg = matches!(op, VX::FNeg(_));
                ysign(self, 1, !neg);
                let xd = self.def_f(d, XS);
                self.a.vex_l(fp, 1, false, true, if neg { 0x57 } else { 0x54 }, xd, 1, xa);
                self.fin_f(d, xd);
            }
            VX::FSqrt(..) | VX::IToF(_) => {
                let xd = self.def_f(d, XS);
                self.a.vex_l(fp, 1, false, true, if matches!(op, VX::FSqrt(..)) { 0x51 } else { 0x5b }, xd, 0, xa); // vsqrtps / vsqrtpd / vcvtdq2ps
                self.fin_f(d, xd);
            }
            VX::FRound(_, RoundTo::Away) => {
                // trunc(x + copysign(0.5 - ulp/2, x))
                ysign(self, 1, false);
                self.a.vex_l(fp, 1, false, true, 0x54, 1, 1, xa); // vandps ymm1, sign, x
                if wide {
                    self.ybcast64(0, 0.49999999999999994f64.to_bits());
                } else {
                    self.ybcast(0, 0.49999997f32.to_bits());
                }
                self.a.vex_l(fp, 1, false, true, 0x56, 1, 1, 0); // vorps ymm1, ymm1, ymm0
                self.a.vex_l(fp, 1, false, true, 0x58, 0, xa, 1); // vaddps ymm0, x, ymm1
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 3, false, true, 0x08 + fp, xd, 0, 0); // vroundps yd, ymm0, trunc
                self.a.byte(11);
                self.fin_f(d, xd);
            }
            VX::FRound(_, t) => {
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 3, false, true, 0x08 + fp, xd, 0, xa); // vroundps / vroundpd
                self.a.byte(match t {
                    RoundTo::Floor => 9,
                    RoundTo::Ceil => 10,
                    RoundTo::Even => 8,
                    _ => 11,
                });
                self.fin_f(d, xd);
            }
            VX::FToI(_) => {
                // vcvttps2dq gives 0x80000000 for NaN and out of range: NaN -> 0,
                // x >= 2^31 -> 0x7fffffff (0x80000000 ^ all ones)
                self.a.vex_l(2, 1, false, true, 0x5b, 0, 0, xa); // vcvttps2dq ymm0, x
                self.a.vex_l(0, 1, false, true, 0xc2, 1, xa, xa); // vcmpps ymm1, x, x, unord
                self.a.byte(3);
                self.a.vex_l(1, 1, false, true, 0xdf, 1, 1, 0); // vpandn ymm1, nan, r
                self.ybcast(XS2, 0x4f00_0000); // 2^31
                self.a.vex_l(0, 1, false, true, 0xc2, XS2, XS2, xa); // 2^31 <= x
                self.a.byte(2);
                let xd = self.def_f(d, XS);
                self.a.vex_l(1, 1, false, true, 0xef, xd, 1, XS2); // vpxor
                self.fin_f(d, xd);
            }
            VX::Neg(w) => {
                self.a.vex_l(1, 1, false, true, 0xef, 0, 0, 0); // vpxor ymm0
                let xd = self.def_f(d, XS);
                let (pp, map, ew, opc, _) = y_form(VX::Sub(w)).expect("a 256-bit sub");
                self.a.vex_l(pp, map, ew, true, opc, xd, 0, xa); // vpsub{b,w,d,q} yd, 0, a
                self.fin_f(d, xd);
            }
            VX::Abs(w) => {
                let xd = self.def_f(d, XS);
                // vpabs{b,w,d} yd, a: VEX.256.66.0F38 1C / 1D / 1E
                self.a.vex_l(1, 2, false, true, 0x1c + (w.bits() / 16) as u8, xd, 0, xa);
                self.fin_f(d, xd);
            }
            _ => unreachable!("not a 256-bit unary op: {op:?}"),
        }
    }

    /// A 512-bit instruction (`z_inst`; `v512_native` admitted every one: `z_native`): its
    /// EVEX.512 form on zmm0..31 (AVX-512F; the byte and word lane ops AVX512BW, noted where they
    /// are emitted). `y`'s meaning a size up: each op acts on every 128-bit lane as on a V128.
    /// Compares write opmask k2 (k1 is the masked moves', `k1_mask`), made lane masks again.
    /// Scratch: XS, XS2, zmm0 / zmm1 (x64_clobbers: a 512-bit op's values live elsewhere).
    fn z(&mut self, options: &relax_session::Options, i: &Inst) {
        match *i {
            Inst::Mov(d, s) => {
                if matches!(self.al.loc[d.0 as usize], Loc::Stack(_)) && self.al.loc[d.0 as usize] == self.al.loc[s.0 as usize] {
                    return;
                }
                let xs = self.use_fx(s, XS);
                let xd = self.def_fx(d, XS);
                self.a.zmov_rr(xd, xs);
                self.fin_f(d, xd);
            }
            Inst::VLoad(d, base, off) => {
                let rb = self.use_i(options, base, R11);
                let xd = self.def_fx(d, XS);
                self.a.zmov_m(false, xd, rb, off);
                self.fin_f(d, xd);
            }
            Inst::VStore(base, off, v) => {
                let rb = self.use_i(options, base, R11);
                let xv = self.use_fx(v, XS);
                self.a.zmov_m(true, xv, rb, off);
            }
            Inst::VLoadX(d, base, idx, sh, off) => {
                let (ri, rb, off) = self.index_operands(options, base, idx, off);
                let xd = self.def_fx(d, XS);
                self.a.sib = Some((ri, sh));
                self.a.zmov_m(false, xd, rb, off);
                self.fin_f(d, xd);
            }
            Inst::VStoreX(base, idx, sh, off, v) => {
                let xv = self.use_fx(v, XS);
                let (ri, rb, off) = self.index_operands(options, base, idx, off);
                self.a.sib = Some((ri, sh));
                self.a.zmov_m(true, xv, rb, off);
            }
            // a constant without a register is made at its uses (Alloc::remat)
            Inst::VConst(d, _) if self.al.loc[d.0 as usize] == Loc::None => {}
            Inst::VConst(d, bits) => {
                let xd = self.def_fx(d, XS);
                self.zconst(xd, bits);
                self.fin_f(d, xd);
            }
            Inst::VSplat(d, s) => {
                let xs = if self.f.vregs[s.0 as usize] == Cls::I {
                    let rs = self.use_i(options, s, R10);
                    self.a.movq_xr(0, rs, false); // movd xmm0, r32
                    0
                } else {
                    self.use_fx(s, XS2)
                };
                let xd = self.def_fx(d, XS);
                self.a.evex_rrk(1, 2, false, 2, 0, false, 0x18, xd, 0, xs); // vbroadcastss zmm, xmm
                self.fin_f(d, xd);
            }
            Inst::VX(VX::Splat(w), d, a, _) => {
                // the scalar into xmm0, then vpbroadcast{b,w,d,q} zmm, xmm0 (EVEX.512.66.0F38 78 /
                // 79: AVX512BW; 58; 59.W1)
                let ra = self.use_i(options, a, R10);
                self.a.movq_xr(0, ra, w == VW::D);
                let xd = self.def_fx(d, XS);
                let opc = match w {
                    VW::B => 0x78,
                    VW::H => 0x79,
                    VW::S => 0x58,
                    VW::D => 0x59,
                };
                self.a.isa.avx512bw |= matches!(w, VW::B | VW::H);
                self.a.evex_rrk(1, 2, w == VW::D, 2, 0, false, opc, xd, 0, 0);
                self.fin_f(d, xd);
            }
            Inst::VFma(np, na, _, w, d, a, b, c) => {
                // `y`'s operand order and register cases (vf..231 / 213 / 132ps, EVEX.512.66.0F38)
                let xa = self.use_fx(a, XS);
                let xb = self.use_fx(b, XS2);
                let xc = self.use_fx(c, 1);
                let xd = self.def_fx(d, XS);
                let k = match (np, na) {
                    (false, false) => 0,
                    (false, true) => 2,
                    (true, false) => 4,
                    (true, true) => 6,
                };
                if xd != xa && xd != xb {
                    self.a.zmov_rr(xd, xc);
                    self.a.evex_rrk(1, 2, w, 2, 0, false, 0xb8 + k, xd, xb, xa);
                } else if xd != xc {
                    if xd == xa {
                        self.a.evex_rrk(1, 2, w, 2, 0, false, 0xa8 + k, xd, xb, xc);
                    } else {
                        self.a.evex_rrk(1, 2, w, 2, 0, false, 0x98 + k, xd, xc, xa);
                    }
                } else {
                    self.a.zmov_rr(0, xc);
                    self.a.evex_rrk(1, 2, w, 2, 0, false, 0xb8 + k, 0, xb, xa);
                    self.a.zmov_rr(xd, 0);
                }
                self.fin_f(d, xd);
            }
            Inst::VX(VX::Half(hi), d, a, _) => {
                let xa = self.use_fx(a, XS);
                let xd = self.def_fx(d, XS2);
                if hi {
                    // vextracti64x4 ymm, zmm, 1 (EVEX.512.66.0F3A.W1 3B /r ib: reg = the source)
                    self.a.evex_rrk(1, 3, true, 2, 0, false, 0x3b, xa, 0, xd);
                    self.a.byte(1);
                } else {
                    self.mov_cls(d, xd, xa);
                }
                self.fin_f(d, xd);
            }
            Inst::VX(VX::Join, d, a, b) => {
                // vinserti64x4 zmm, zmm, ymm, 1 (EVEX.512.66.0F3A.W1 3A /r ib)
                let xa = self.use_fx(a, XS);
                let xb = self.use_fx(b, XS2);
                let xd = self.def_fx(d, XS);
                self.a.evex_rrk(1, 3, true, 2, 0, false, 0x3a, xd, xa, xb);
                self.a.byte(1);
                self.fin_f(d, xd);
            }
            Inst::VSel(d, m, a, b) => {
                // vpternlogd t, a, b, 0xca: t = m ? a : b bit by bit, t holding m (EVEX.512.66.0F3A.W0 25)
                let xm = self.use_fx(m, 0);
                let xa = self.use_fx(a, XS2);
                let xb = self.use_fx(b, 1);
                let xd = self.def_fx(d, XS);
                let t = if xd == xm || (xd != xa && xd != xb) { xd } else { XS };
                self.a.zmov_rr(t, xm);
                self.a.evex_rrk(1, 3, false, 2, 0, false, 0x25, t, xa, xb);
                self.a.byte(0xca);
                self.a.zmov_rr(xd, t);
                self.fin_f(d, xd);
            }
            Inst::VX(VX::ICmp(c, w), d, a, b) => self.z_icmp(c, w, d, a, b),
            Inst::VX(VX::CmpEq(w), d, a, b) => self.z_icmp(Cond::Eq, w, d, a, b),
            Inst::VX(VX::CmpGtS(w), d, a, b) => self.z_icmp(Cond::Gt, w, d, a, b),
            Inst::VX(VX::FCmp(c, w), d, a, b) => {
                // vcmpps / vcmppd k2, x, y, pred (EVEX.512.0F C2 /r ib; 66.W1: pd): `y`'s predicates
                let (x, y, pred) = match c {
                    Cond::Lt => (a, b, 1),
                    Cond::Le => (a, b, 2),
                    Cond::Gt => (b, a, 1),
                    Cond::Ge => (b, a, 2),
                    Cond::Eq => (a, b, 0),
                    Cond::Ne => (a, b, 4),
                };
                let xx = self.use_fx(x, XS);
                let xy = self.use_fx(y, XS2);
                self.a.evex_rrk(pd(w), 1, w == VW::D, 2, 0, false, 0xc2, 2, xx, xy);
                self.a.byte(pred);
                self.z_ones_k2(w, d);
            }
            Inst::VX(op @ (VX::ShlI(w, k) | VX::ShrSI(w, k) | VX::ShrUI(w, k)), d, a, _) => {
                // vps{ll,ra,rl}{w,d,q} zd, za, k: EVEX.512.66.0F 71 (AVX512BW) / 72 / 73.W1 /6, /4,
                // /2 ib (vvvv = the result)
                let ext = match op {
                    VX::ShlI(..) => 6,
                    VX::ShrSI(..) => 4,
                    _ => 2,
                };
                let opc = match w {
                    VW::H => 0x71,
                    VW::S => 0x72,
                    _ => 0x73,
                };
                let xa = self.use_fx(a, XS);
                let xd = self.def_fx(d, XS);
                self.a.isa.avx512bw |= w == VW::H;
                self.a.evex_rrk(1, 1, w == VW::D, 2, 0, false, opc, ext, xd, xa);
                self.a.byte(k);
                self.fin_f(d, xd);
            }
            Inst::VX(op, d, a, _) if Self::z_un_op(op) => self.z_un(op, d, a),
            Inst::VX(op, d, a, b) => {
                let (pp, map, w, opc, swap, byte_word) = z_form(op).unwrap_or_else(|| unreachable!("a 512-bit {op:?}"));
                let (x, y) = if swap { (b, a) } else { (a, b) };
                let xx = self.use_fx(x, XS);
                let xy = self.use_fx(y, XS2);
                let xd = self.def_fx(d, XS);
                self.a.isa.avx512bw |= byte_word;
                self.a.evex_rrk(pp, map, w, 2, 0, false, opc, xd, xx, xy);
                self.fin_f(d, xd);
            }
            _ => unreachable!("not a 512-bit instruction"),
        }
    }

    /// `d` = all ones in the lanes of width `w` where `a c b` (signed), else 0: vpcmp{b,w,d,q} k2,
    /// a, b, pred (EVEX.512.66.0F3A 3F (AVX512BW) / 1F ib; W1 for words and qwords), `z_ones_k2`.
    fn z_icmp(&mut self, c: Cond, w: VW, d: VReg, a: VReg, b: VReg) {
        let pred = match c {
            Cond::Eq => 0,
            Cond::Lt => 1,
            Cond::Le => 2,
            Cond::Ne => 4,
            Cond::Ge => 5,
            Cond::Gt => 6,
        };
        let xa = self.use_fx(a, XS);
        let xb = self.use_fx(b, XS2);
        let byte_word = matches!(w, VW::B | VW::H);
        self.a.isa.avx512bw |= byte_word;
        self.a.evex_rrk(1, 3, matches!(w, VW::H | VW::D), 2, 0, false, if byte_word { 0x3f } else { 0x1f }, 2, xa, xb);
        self.a.byte(pred);
        self.z_ones_k2(w, d);
    }

    /// `d` = all ones in the lanes of width `w` opmask k2 selects, 0 in the others: vpternlogd / q
    /// d {k2}{z}, d, d, 0xff (EVEX.512.66.0F3A 25 ib); byte and word lanes all ones, then
    /// vmovdqu8 / 16 d {k2}{z}, d (EVEX.512.F2.0F 6F: AVX512BW).
    fn z_ones_k2(&mut self, w: VW, d: VReg) {
        let xd = self.def_fx(d, XS);
        if matches!(w, VW::S | VW::D) {
            self.a.evex_rrk(1, 3, w == VW::D, 2, 2, true, 0x25, xd, xd, xd);
            self.a.byte(0xff);
        } else {
            self.a.evex_rrk(1, 3, false, 2, 0, false, 0x25, xd, xd, xd);
            self.a.byte(0xff);
            self.a.isa.avx512bw = true;
            self.a.evex_rrk(3, 1, w == VW::H, 2, 2, true, 0x6f, xd, 0, xd);
        }
        self.fin_f(d, xd);
    }

    /// The unary lane forms `z_un` emits.
    fn z_un_op(op: VX) -> bool {
        use VW::*;
        matches!(op, VX::FNeg(S | D) | VX::FAbs(S | D) | VX::FSqrt(S | D, NanBits::Host | NanBits::Intel) | VX::IToF(S) | VX::Neg(_) | VX::Abs(B | H | S))
    }

    /// The unary lane ops on zmm: `y_un`'s sequences (the sign masks' and, or, xor as vpandd /
    /// vpxord: no AVX512DQ). Scratch zmm0 / zmm1 (a is read through XS).
    fn z_un(&mut self, op: VX, d: VReg, a: VReg) {
        let xa = self.use_fx(a, XS);
        match op {
            VX::FNeg(w) | VX::FAbs(w) => {
                // a sign bit / everything but the sign bit in every lane
                let neg = matches!(op, VX::FNeg(_));
                if w == VW::D {
                    self.zconst64(1, if neg { 0x8000_0000_0000_0000 } else { 0x7fff_ffff_ffff_ffff });
                } else {
                    self.zconst(1, if neg { 0x8000_0000 } else { 0x7fff_ffff });
                }
                let xd = self.def_fx(d, XS);
                self.a.evex_rrk(1, 1, false, 2, 0, false, if neg { 0xef } else { 0xdb }, xd, 1, xa); // vpxord / vpandd
                self.fin_f(d, xd);
            }
            VX::FSqrt(w, _) => {
                let xd = self.def_fx(d, XS);
                self.a.evex_rrk(pd(w), 1, w == VW::D, 2, 0, false, 0x51, xd, 0, xa); // vsqrtps / vsqrtpd
                self.fin_f(d, xd);
            }
            VX::IToF(_) => {
                let xd = self.def_fx(d, XS);
                self.a.evex_rrk(0, 1, false, 2, 0, false, 0x5b, xd, 0, xa); // vcvtdq2ps
                self.fin_f(d, xd);
            }
            VX::Neg(w) => {
                self.zconst(0, 0);
                let (pp, map, ew, opc, _, byte_word) = z_form(VX::Sub(w)).expect("a 512-bit sub");
                let xd = self.def_fx(d, XS);
                self.a.isa.avx512bw |= byte_word;
                self.a.evex_rrk(pp, map, ew, 2, 0, false, opc, xd, 0, xa); // vpsub{b,w,d,q} zd, 0, a
                self.fin_f(d, xd);
            }
            VX::Abs(w) => {
                // vpabs{b,w,d} zd, a: EVEX.512.66.0F38 1C / 1D (AVX512BW) / 1E
                let xd = self.def_fx(d, XS);
                self.a.isa.avx512bw |= w != VW::S;
                self.a.evex_rrk(1, 2, false, 2, 0, false, 0x1c + (w.bits() / 16) as u8, xd, 0, xa);
                self.fin_f(d, xd);
            }
            _ => unreachable!("not a 512-bit unary op: {op:?}"),
        }
    }

    /// zmm `x` = the 32-bit constant `bits` in every lane: vpxord for zero, else vbroadcastss zmm,
    /// [rip + entry] (EVEX.512.66.0F38.W0 18 /r)
    fn zconst(&mut self, x: u8, bits: u32) {
        if bits == 0 {
            self.a.evex_rrk(1, 1, false, 2, 0, false, 0xef, x, x, x);
            return;
        }
        let at = self.a.evex_rip_vl(1, 2, false, 2, 0x18, x, 0);
        self.vpool.push((at, bits as u128 * 0x0000_0001_0000_0001_0000_0001_0000_0001));
    }

    /// zmm `x` = the 64-bit constant `bits` in every lane: vbroadcastsd zmm, [rip + entry]
    /// (EVEX.512.66.0F38.W1 19 /r)
    fn zconst64(&mut self, x: u8, bits: u64) {
        let at = self.a.evex_rip_vl(1, 2, true, 2, 0x19, x, 0);
        self.vpool.push((at, bits as u128 * ((1u128 << 64) | 1)));
    }

    fn vinst(&mut self, options: &relax_session::Options, i: &Inst) {
        match *i {
            Inst::VShuffle(d, a, b, idx) => self.vshuffle(d, a, b, idx),
            Inst::VSel(d, m, a, b) => {
                if self.avx && self.byte_masks.get(m.0 as usize).copied().unwrap_or(false) {
                    let xm = self.use_f(m, 0);
                    let xa = self.use_f(a, XS);
                    let xb = self.use_f(b, XS2);
                    let xd = self.def_f(d, XS);
                    self.a.vex_rr(1, 3, false, 0x4c, xd, xb, xa); // vpblendvb d, b, a, mask
                    self.a.byte(xm << 4);
                    self.fin_f(d, xd);
                    return;
                }
                let xm = self.use_f(m, XS);
                self.a.movf_rr(true, 0, xm);
                self.a.movf_rr(true, 1, xm);
                let xa = self.use_f(a, XS);
                self.a.sse_rr(0, 0x54, 1, xa, false); // m & a
                let xb = self.use_f(b, XS2);
                self.a.sse_rr(0, 0x55, 0, xb, false); // !m & b
                self.a.sse_rr(0, 0x56, 0, 1, false);
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            Inst::VFma(np, na, _, w, d, a, b, c) => {
                // (a negation here is keep_nan's: expand_fma_negations made the others explicit)
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xc = self.use_f(c, 1);
                let xd0 = self.def_f(d, XS);
                if xd0 != xa && xd0 != xb && xd0 != XS {
                    // accumulate straight into d
                    self.a.movf_rr(true, xd0, xc);
                    let op = match (np, na) {
                        (false, false) => 0xb8,
                        (false, true) => 0xba,
                        (true, false) => 0xbc,
                        (true, true) => 0xbe,
                    };
                    // vf..231ps d, b, a: b the first factor (a NaN lane: b's, a's, then c's;
                    // rir::fma_nan_f32)
                    self.a.vex_rr(1, 2, w, op, xd0, xb, xa);
                    self.fin_f(d, xd0);
                    return;
                }
                self.a.movf_rr(true, 0, xc);
                let op = match (np, na) {
                    (false, false) => 0xb8,
                    (false, true) => 0xba,
                    (true, false) => 0xbc,
                    (true, true) => 0xbe,
                };
                self.a.vex_rr(1, 2, w, op, 0, xb, xa); // vf[n]m{add,sub}231ps xmm0, b, a
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            Inst::VSplat(d, s) => {
                let xd = self.def_f(d, XS);
                if self.f.vregs[s.0 as usize] == Cls::I {
                    let rs = self.use_i(options, s, R10);
                    self.a.sse_rr(0x66, 0x6e, 0, rs, false); // movd xmm0, r32
                    self.a.sse_rr(0x66, 0x70, xd, 0, false);
                } else {
                    let xs = self.use_f(s, XS2);
                    self.a.sse_rr(0x66, 0x70, xd, xs, false);
                }
                self.a.byte(0);
                self.fin_f(d, xd);
            }
            Inst::VExtract(d, v, lane) => {
                let xv = self.use_f(v, XS);
                if self.f.vregs[d.0 as usize] == Cls::I {
                    let rd = self.def_i(d, R10);
                    self.a.sse_ext(0x66, 0x3a, 0x16, xv, rd); // pextrd r32, xmm, lane
                    self.a.byte(lane);
                    self.a.extend(rd, 32, true);
                    self.fin_i(d, rd);
                } else if lane == 0 {
                    // lane 0 is the f32 already (the upper lanes are don't-care for a scalar)
                    let xd = self.def_f(d, XS2);
                    self.a.movf_rr(false, xd, xv);
                    self.fin_f(d, xd);
                } else {
                    let xd = self.def_f(d, XS2);
                    self.a.sse_rr(0x66, 0x70, xd, xv, false); // pshufd: lane -> lane 0
                    self.a.byte(lane);
                    self.fin_f(d, xd);
                }
            }
            Inst::VInsert(d, v, lane, _) if self.mem_load.is_some() => {
                // the inserted f32 straight from memory (its Load folded here)
                let (_, base, index, off) = self.mem_load.take().unwrap();
                let xv = self.use_fx(v, XS);
                let xd = self.def_fx(d, XS);
                let (rb, disp) = self.folded_load_address(options, base, index, off);
                if xd >= 16 || xv >= 16 {
                    self.a.evex_m(1, 3, false, false, 0x21, xd, xv, rb, disp);
                } else {
                    self.a.vex_lm(1, 3, false, false, 0x21, xd, xv, rb, disp);
                }
                self.a.byte(lane << 4);
                self.fin_f(d, xd);
            }
            Inst::VInsert(d, v, lane, s) if options.cpu.avx && self.f.vregs[s.0 as usize] != Cls::I => {
                // vinsertps xd, xv, xs, lane << 4 (VEX; EVEX for xmm16..31)
                let xv = self.use_fx(v, XS);
                let xs = self.use_fx(s, XS2);
                let xd = self.def_fx(d, XS);
                self.a.vex_rr(1, 3, false, 0x21, xd, xv, xs);
                self.a.byte(lane << 4);
                self.fin_f(d, xd);
            }
            Inst::VInsert(d, v, lane, s) => {
                let xv = self.use_f(v, XS);
                self.a.movf_rr(true, 0, xv);
                if self.f.vregs[s.0 as usize] == Cls::I {
                    let rs = self.use_i(options, s, R10);
                    self.a.sse_ext(0x66, 0x3a, 0x22, 0, rs); // pinsrd xmm0, r32, lane
                    self.a.byte(lane);
                } else {
                    let xs = self.use_f(s, XS2);
                    self.a.sse_ext(0x66, 0x3a, 0x21, 0, xs); // insertps xmm0, xs, lane
                    self.a.byte(lane << 4);
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 0);
                self.fin_f(d, xd);
            }
            Inst::VLoad(d, base, off) => {
                // a slot address without a register is rbp + k (base_disp), as for scalar loads
                let (rb, off) = self.base_disp(options, base, R11, off);
                let xd = self.def_fx(d, XS);
                self.a.sse_rm(0, 0x10, xd, rb, off);
                self.fin_f(d, xd);
            }
            Inst::VStore(base, off, v) => {
                let (rb, off) = self.base_disp(options, base, R11, off);
                let xv = self.use_fx(v, XS);
                self.a.sse_rm(0, 0x11, xv, rb, off);
            }
            // a constant without a register is made at its uses (Alloc::remat)
            Inst::VConst(d, _) if self.al.loc[d.0 as usize] == Loc::None => {}
            Inst::VConst(d, bits) => {
                let xd = self.def_f(d, XS);
                self.vconst_into(xd, bits);
                self.fin_f(d, xd);
            }
            Inst::VTbl(d, base, bidx, n) => {
                // per 16-byte quarter q of the table: t = bidx - 16q (wrapping), then + 0x70 with
                // unsigned saturation (the quarter's bytes 0..15 keep their low nibble with bit 7
                // clear, every other byte gets bit 7), pshufb of the quarter by t (bit 7: zero), or-ed
                let rb = self.use_i(options, base, R11);
                let xi = self.use_f(bidx, XS2);
                self.a.sse_rr(0x66, 0xef, XS, XS, false); // pxor acc, acc
                for q in 0..(n as u32).div_ceil(4) {
                    self.a.movf_rr(true, 1, xi);
                    if q > 0 {
                        self.vconst128(0, (16 * q as u128) * 0x0101_0101_0101_0101_0101_0101_0101_0101);
                        self.a.sse_rr(0x66, 0xf8, 1, 0, false); // psubb xmm1, xmm0
                    }
                    self.vconst128(0, 0x7070_7070_7070_7070_7070_7070_7070_7070);
                    self.a.sse_rr(0x66, 0xdc, 1, 0, false); // paddusb xmm1, xmm0
                    self.a.sse_rm(0, 0x10, 0, rb, 16 * q as i32); // movups xmm0, [rb + 16q]
                    self.a.sse_ext(0x66, 0x38, 0x00, 0, 1); // pshufb xmm0, xmm1
                    self.a.sse_rr(0x66, 0xeb, XS, 0, false); // por acc, xmm0
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, XS);
                self.fin_f(d, xd);
            }
            Inst::VGather(d, base, idx) => {
                // per lane: pextrd + a load into the lane (faster than vpgatherdd for four lanes on
                // the CPUs measured). Lane 0 is a movd load,
                // which writes the whole register: no dependency on xmm1's last (unrelated) value.
                let rb = self.use_i(options, base, R11);
                let xi = self.use_f(idx, XS2);
                for l in 0..4u8 {
                    self.a.sse_ext(0x66, 0x3a, 0x16, xi, RAX); // pextrd eax, xi, l
                    self.a.byte(l);
                    self.a.sib = Some((RAX, 2));
                    if l == 0 {
                        self.a.sse_rm(0x66, 0x6e, 1, rb, 0); // movd xmm1, [rb + rax*4]
                    } else {
                        self.a.sse_ext_m(0x66, 0x3a, 0x22, 1, rb, 0); // pinsrd xmm1, [rb + rax*4], l
                        self.a.byte(l);
                    }
                }
                let xd = self.def_f(d, XS);
                self.a.movf_rr(true, xd, 1);
                self.fin_f(d, xd);
            }
            Inst::VAny(d, v) => {
                let xv = self.use_f(v, XS);
                self.a.sse_ext(0x66, 0x38, 0x17, xv, xv); // ptest
                let rd = self.def_i(d, R10);
                self.a.setcc(CC_NE, rd);
                self.a.movzx8(rd, rd);
                self.fin_i(d, rd);
            }
            _ => {}
        }
    }

    /// After flags are set: d = cc ? a : b (loads do not touch the flags).
    fn cmov_sel(&mut self, options: &relax_session::Options, d: VReg, a: VReg, b: VReg, cc: u8) {
        let ra = self.use_i(options, a, R10);
        let rb = self.use_i(options, b, R11);
        let rd = self.def_i(d, R10);
        // cmovcc dst, src (REX.W 0F 40+cc /r); mov does not touch the flags
        let cmov = |g: &mut Self, cc: u8, dst: u8, src: u8| {
            g.a.rex(true, dst, 0, src, false);
            g.a.byte(0x0f);
            g.a.byte(0x40 | cc);
            g.a.modrm_rr(dst, src);
        };
        if rd == rb {
            // d already holds b
            cmov(self, cc, rd, ra);
        } else if rd == ra {
            // d holds a: take b on the inverse condition
            cmov(self, cc ^ 1, rd, rb);
        } else {
            self.a.mov_rr(rd, rb);
            cmov(self, cc, rd, ra);
        }
        self.fin_i(d, rd);
    }

    /// Select after setting flags. Loads/movaps preserve them; handle destination
    /// aliasing either input before overwriting anything (including spilled inputs).
    fn float_sel(&mut self, d: VReg, a: VReg, b: VReg, cc: u8, parity: Option<bool>) {
        let xa = self.use_f(a, XS);
        let xb = self.use_f(b, XS2);
        let xd = self.def_f(d, XS);
        // Normally initialize b and overwrite with a when true. If d aliases a,
        // initialize a instead and overwrite with b when false.
        let inverse = xd == xa;
        let (initial, other, take) = if inverse { (xa, xb, cc ^ 1) } else { (xb, xa, cc) };
        self.a.movf_rr(true, xd, initial);
        let mut skips = Vec::new();
        let mut unordered_take = None;
        if let Some(true_on_unordered) = parity {
            if true_on_unordered != inverse {
                unordered_take = Some(self.a.jcc32(CC_P));
            } else {
                skips.push(self.a.jcc32(CC_P));
            }
        }
        skips.push(self.a.jcc32(take ^ 1));
        let take_pos = self.a.pos();
        if let Some(p) = unordered_take {
            self.a.patch(p, take_pos);
        }
        self.a.movf_rr(true, xd, other);
        let end = self.a.pos();
        for p in skips {
            self.a.patch(p, end);
        }
        self.fin_f(d, xd);
    }

    /// d = c != 0 ? a : b. Integers use cmov; scalar floats use min/max or a branch.
    fn sel(&mut self, options: &relax_session::Options, d: VReg, c: VReg, a: VReg, b: VReg) {
        if let Some(cmp) = self.sel_cmp.take() {
            return self.sel_on(options, d, cmp, a, b);
        }
        let rc = self.use_i(options, c, R10);
        self.a.test_rr(rc, rc);
        if self.f.vregs[d.0 as usize] == Cls::I {
            self.cmov_sel(options, d, a, b, CC_NE);
        } else {
            self.float_sel(d, a, b, CC_NE, None);
        }
    }

    /// d = cmp ? a : b (x64_sel_ok): the compare's flags, then cmov, a float min / max or a branch.
    /// An integer select right after another on the same compare reads its flags again.
    fn sel_on(&mut self, options: &relax_session::Options, d: VReg, cmp: Cmp, a: VReg, b: VReg) {
        let int_data = self.f.vregs[d.0 as usize] == Cls::I;
        if !int_data {
            if let Some((w, op)) = scalar_minmax(&cmp, a, b) {
                // x86 chooses its second input on both equality and unordered.
                // Keep b second, even if the allocator made d alias b.
                let xa = self.use_f(a, XS);
                let xb = self.use_f(b, XS2);
                let xd = self.def_f(d, XS);
                if self.avx {
                    self.a.vex_rr(if w { 3 } else { 2 }, 1, false, op, xd, xa, xb);
                } else {
                    let tmp = if xd == xb { 0 } else { xd };
                    self.a.movf_rr(true, tmp, xa);
                    self.a.sse_rr(if w { 0xf2 } else { 0xf3 }, op, tmp, xb, false);
                    self.a.movf_rr(true, xd, tmp);
                }
                self.fin_f(d, xd);
                return;
            }
        }
        if let (Some((fc, cc)), true) = (self.sel_flags, int_data) {
            if fc == cmp {
                self.cmov_sel(options, d, a, b, cc);
                if cmp.reads(d) {
                    self.sel_flags = None;
                } else {
                    // (cmov leaves the flags alone)
                    self.keep_flags(cmp, cc);
                }
                return;
            }
        }
        let (cc, parity) = self.cmp_flags(options, cmp);
        if int_data {
            self.cmov_sel(options, d, a, b, cc);
            // (unless d is one of its operands: the flags are then those of the old value)
            if !cmp.reads(d) {
                self.keep_flags(cmp, cc);
            }
        } else {
            self.float_sel(d, a, b, cc, parity);
        }
    }

    /// The flags hold `cmp` here (condition code `cc`): for the instructions after.
    fn keep_flags(&mut self, cmp: Cmp, cc: u8) {
        self.sel_flags = Some((cmp, cc));
        self.sel_gap = false;
        self.a.mark_flags();
    }

    /// `d = x + y` on 64 bits as `add`, never `lea`: the instructions after read its carry flag.
    fn add_setting_carry(&mut self, options: &relax_session::Options, d: VReg, x: VReg, y: VReg) {
        let rx = self.use_i(options, x, R10);
        let ry = self.use_i(options, y, R11);
        let rd = self.def_i(d, R10);
        let other = if rd == ry && rd != rx {
            rx
        } else {
            self.a.mov_rr(rd, rx);
            ry
        };
        // add rd, other
        self.a.rex(true, other, 0, rd, false);
        self.a.byte(0x01);
        self.a.modrm_rr(other, rd);
        self.a.mark_flags();
        self.fin_i(d, rd);
    }

    /// `d = x + c`, c the carry of the compare `cmp` (regalloc::carry_compare): `cmp` unless the
    /// flags still hold it, then `mov d, x; adc d, 0`.
    fn add_carry(&mut self, options: &relax_session::Options, cmp: Cmp, d: VReg, x: VReg, it: IntTy) {
        // `a > b` carries as `b < a` (the flags of `cmp a, b` hold `a < b` in CF, not this)
        let below = match cmp {
            Cmp::R(Cond::Gt, s, a, b) => Cmp::R(Cond::Lt, s, b, a),
            _ => cmp,
        };
        if !(self.sel_flags == Some((below, CC_B)) && self.a.flags_kept()) {
            match below {
                Cmp::R(_, _, a, b) => self.cmp_vregs(options, a, b),
                Cmp::K(_, _, a, k) => {
                    let ra = self.use_i(options, a, R10);
                    self.cmp_imm(ra, k);
                }
                _ => unreachable!("a carry compare is an integer one"),
            }
        }
        // (loads, moves and recomputed values leave the flags alone)
        let rx = self.use_i(options, x, R10);
        let rd = self.def_i(d, R10);
        self.a.mov_rr(rd, rx);
        // adc rd, 0 (the 32-bit form zero-extends)
        self.a.rex(it.bits == 64, 0, 0, rd, false);
        self.a.byte(0x83);
        self.a.modrm_rr(2, rd);
        self.a.byte(0);
        self.fin_i(d, rd);
        self.sel_flags = None;
    }

    /// Sets the flags to a compare: its condition code, and for a float `==` / `!=` the answer when
    /// unordered (the parity flag). Lt / Le compare the operands swapped (`a` / `ae`: false when
    /// unordered).
    fn cmp_flags(&mut self, options: &relax_session::Options, cmp: Cmp) -> (u8, Option<bool>) {
        match cmp {
            Cmp::R(cc, signed, x, y) => {
                self.cmp_vregs(options, x, y);
                (icc(cc, signed), None)
            }
            Cmp::K(cc, signed, x, k) => {
                let rx = self.use_i(options, x, R10);
                self.cmp_imm(rx, k);
                (icc(cc, signed), None)
            }
            Cmp::O(IOp::Sub, it, x, y) => {
                // cmp sets the flags of the subtraction without writing it
                let rx = self.use_i(options, x, R10);
                let ry = self.use_i(options, y, R11);
                if it.bits == 64 {
                    self.a.alu_rr(0x39, rx, ry);
                } else {
                    self.a.alu_rr32(0x39, rx, ry);
                }
                (CC_O, None)
            }
            Cmp::O(op, it, x, y) => {
                // the op again in r11 for its overflow flag (its value is the one the code keeps)
                let rx = self.use_i(options, x, R10);
                self.a.mov_rr(R11, rx);
                let ry = self.use_i(options, y, R10);
                let wide = it.bits == 64;
                match op {
                    IOp::Add if wide => self.a.alu_rr(0x01, R11, ry),
                    IOp::Add => self.a.alu_rr32(0x01, R11, ry),
                    IOp::Sub if wide => self.a.alu_rr(0x29, R11, ry),
                    IOp::Sub => self.a.alu_rr32(0x29, R11, ry),
                    IOp::Mul if wide => self.a.imul_rr(R11, ry),
                    IOp::Mul => {
                        // imul r32, r/m32 (0F AF /r)
                        self.a.rex(false, R11, 0, ry, false);
                        self.a.byte(0x0f);
                        self.a.byte(0xaf);
                        self.a.modrm_rr(R11, ry);
                    }
                    _ => unreachable!("an overflow branch is an add, a sub or a mul"),
                }
                (CC_O, None)
            }
            Cmp::F(cc, w, x, y) => self.float_flags(cc, w, x, y, false),
        }
    }

    fn float_cc(cc: Cond) -> (u8, Option<bool>) {
        match cc {
            Cond::Lt | Cond::Gt => (CC_A, None),
            Cond::Le | Cond::Ge => (CC_AE, None),
            Cond::Eq => (CC_E, Some(false)),
            Cond::Ne => (CC_NE, Some(true)),
        }
    }

    /// ucomi sets carry on unordered. A single cmov needs the swapped comparison for
    /// < and <=, but a branch or setcc can also check parity and keep a literal on the right.
    fn float_flags(&mut self, cc: Cond, w: bool, x: VReg, y: VReg, allow_parity: bool) -> (u8, Option<bool>) {
        let below = matches!(cc, Cond::Lt | Cond::Le);
        let (left, right) = if below { (y, x) } else { (x, y) };
        if self.memconst {
            let pool = self.remat_float(right).map(|bits| (left, bits, false)).or_else(|| {
                if (below && allow_parity) || matches!(cc, Cond::Eq | Cond::Ne) {
                    self.remat_float(left).map(|bits| (right, bits, below))
                } else {
                    None
                }
            });
            if let Some((v, bits, reversed)) = pool {
                let r = self.use_fx(v, XS);
                self.vex_pool(u8::from(w), 0x2e, r, 0, bits);
                if reversed {
                    return (if cc == Cond::Lt { CC_B } else { CC_BE }, Some(false));
                }
                return Self::float_cc(cc);
            }
        }
        let xa = self.use_f(left, XS);
        let xb = self.use_f(right, XS2);
        self.a.sse_rr(if w { 0x66 } else { 0 }, 0x2e, xa, xb, false);
        Self::float_cc(cc)
    }

    /// Fused multiply-add (FMA3, one rounding). Every form keeps b as the first factor, a as the
    /// second and c as the addend: a NaN result is then the first NaN of b, a, c, whatever the
    /// registers (rir::fma_nan_f32; the C library's fmaf, what rustc calls without the fma
    /// feature). 213 = vvvv * d + r/m (d holds a), 231 = vvvv * r/m + d (d holds c), 132 =
    /// d * r/m + vvvv (d holds b); a memory operand is c (213) or a (231, 132), never b.
    #[allow(clippy::too_many_arguments)]
    fn fma(&mut self, options: &relax_session::Options, neg_prod: bool, neg_add: bool, w: bool, d: VReg, a: VReg, b: VReg, c: VReg) {
        let op = match (neg_prod, neg_add) {
            (false, false) => 0xa9, // vfmadd213
            (false, true) => 0xab,  // vfmsub213
            (true, false) => 0xad,  // vfnmadd213
            (true, true) => 0xaf,   // vfnmsub213
        };
        if let Some((t, base, index, off)) = self.mem_load.take() {
            // one operand comes from memory ([base + off], its Load folded here; AVX only), its
            // address resolved after the register operands' reloads and moves
            let xd = self.def_fx(d, XS);
            if t == c {
                // 213: t = a (d's register unless that holds b), vvvv = b, r/m = [c]
                let xa = self.use_fx(a, XS);
                let xb = self.use_fx(b, XS2);
                let r = if xd == xa || xd != xb { xd } else { XS };
                self.a.movf_rr(true, r, xa);
                let (rb, disp) = self.folded_load_address(options, base, index, off);
                self.a.vex_m_fma(w, op, r, xb, rb, disp);
                self.a.movf_rr(true, xd, r);
                self.fin_f(d, xd);
                return;
            }
            // a from memory (b never is: the fold's guard): b * [a] + c
            debug_assert!(t == a && t != b);
            let xf = self.use_fx(b, XS);
            let xc = self.use_fx(c, XS2);
            if xd == xc && xd != xf {
                // 231: d (= c) += b * [a]
                let (rb, disp) = self.folded_load_address(options, base, index, off);
                self.a.vex_m_fma(w, op + 0x10, xd, xf, rb, disp);
            } else {
                // 132: r = b; r = r * [a] + c
                let r = if xd == xf || xd != xc { xd } else { XS };
                self.a.movf_rr(true, r, xf);
                let (rb, disp) = self.folded_load_address(options, base, index, off);
                self.a.vex_m_fma(w, op - 0x10, r, xc, rb, disp);
                self.a.movf_rr(true, xd, r);
            }
            self.fin_f(d, xd);
            return;
        }
        if self.avx {
            // the same operand placement as below (a in the destination, b in vvvv, c in r/m), with
            // the destination register t = d's own (unless that is b's or c's) or XS: no xmm0 /
            // xmm1 (keeps_xmm01). b reads xmm16..31 in place (EVEX), c too or straight from its
            // spill slot.
            let xa = self.use_fx(a, XS);
            let xb = self.use_fx(b, XS2);
            let reg = self.float_reg(c);
            let xc = reg.unwrap_or(0);
            let xd = self.def_fx(d, XS);
            // d in c's register (an accumulation: the allocator hints d to c): vfmadd231 d, b, a
            // (d = b * a + d); d in b's: 132 d, c, a (d = d * a + c). No move either way, and the
            // factors keep their places (b first: the NaN rule above).
            if xd != xa && reg.is_some() && xd == xc && xd != xb {
                self.a.vex_rr_any(1, 2, w, op + 0x10, xd, xb, xa);
                self.fin_f(d, xd);
                return;
            }
            if xd != xa && xd == xb && reg.is_some() && xd != xc {
                self.a.vex_rr_any(1, 2, w, op - 0x10, xd, xc, xa);
                self.fin_f(d, xd);
                return;
            }
            let t = if xd == xa || (xd != xb && (reg.is_none() || xd != xc)) { xd } else { XS };
            // t is written with a first: it must not hold b or c unless it holds a (the same value)
            assert!(t == xa || (t != xb && (reg.is_none() || t != xc)), "x64 fma: destination {} vs a {} b {} c {}", t, xa, xb, xc);
            self.a.movf_rr(true, t, xa);
            if let Some(xc) = reg {
                self.a.vex_rr_any(1, 2, w, op, t, xb, xc);
            } else if let Some(bits) = self.remat_float(c) {
                // Both scratch registers can already be in use by the two factors.
                let at = if t >= 16 || xb >= 16 { self.a.evex_rip(1, 2, w, op, t, xb) } else { self.a.vex_rip(1, 2, w, op, t, xb) };
                self.float_literal(at, bits, if w { 8 } else { 4 });
            } else {
                self.a.vex_m_fma(w, op, t, xb, RBP, self.spill_of(c).unwrap());
            }
            if t != xd {
                self.a.movf_rr(true, xd, t);
            }
            self.fin_f(d, xd);
            return;
        }
        let xa = self.use_f(a, XS);
        let xb = self.use_f(b, XS2);
        let xc = self.use_f(c, 1);
        // the C library's operand placement (glibc fma/fmaf: vfmadd213 with x in the destination,
        // y in vvvv, z in r/m), what rustc's code calls without the fma target feature: a NaN
        // result takes the first NaN of vvvv, the destination, then r/m -- b, a, c
        self.a.movf_rr(true, 0, xa);
        // VEX.LIG.66.0F38.W{0,1} op /r: reg = xmm0 (a), vvvv = xb, rm = xc
        let r = 0u8;
        self.a.isa.avx = true;
        self.a.isa.fma = true;
        self.a.byte(0xc4);
        self.a.byte(((!(r >> 3) & 1) << 7) | (1 << 6) | ((!(xc >> 3) & 1) << 5) | 0b00010);
        self.a.byte(((w as u8) << 7) | ((!xb & 15) << 3) | 0b01);
        self.a.byte(op);
        self.a.modrm_rr(r, xc);
        let xd = self.def_f(d, XS);
        self.a.movf_rr(true, xd, 0);
        self.fin_f(d, xd);
    }

    /// Round half away from zero: trunc(x + copysign(0.5 - ulp/2, x)) -- exact for every
    /// f32 (checked exhaustively) and f64 (sampled), NaN payloads included.
    fn round_away(&mut self, w: bool, xd: u8, xa: u8) {
        let pfx = if w { 0xf2 } else { 0xf3 };
        let (sign, half): (u64, u64) = if w {
            (0x8000_0000_0000_0000, 0.49999999999999994f64.to_bits())
        } else {
            (0x8000_0000, 0.49999997f32.to_bits() as u64)
        };
        if self.avx {
            // xmm0 = (x & sign) | half; xmm0 = x + xmm0; xd = trunc(xmm0)
            self.vex_pool(1, 0x54, 0, xa, sign);
            self.vex_pool(1, 0x56, 0, 0, half);
            self.a.vex_rr(if w { 3 } else { 2 }, 1, false, 0x58, 0, xa, 0);
            // vroundsd/ss xd, xmm0, xmm0, 11
            self.a.vex_rr(1, 3, false, if w { 0x0b } else { 0x0a }, xd, 0, 0);
            self.a.byte(11);
            return;
        }
        self.a.movq_rx(R10, xa, true);
        self.a.mov_ri(R11, sign as i64);
        self.a.alu_rr(0x21, R10, R11);
        self.a.mov_ri(R11, half as i64);
        self.a.alu_rr(0x09, R10, R11);
        self.a.movq_xr(1, R10, true);
        self.a.movf_rr(true, 0, xa);
        self.a.sse_rr(pfx, 0x58, 0, 1, false); // x + copysign(c, x)
        self.a.roundf(w, xd, 0, 3); // trunc
    }

    /// rd = CRC-32C of rb's low `bits` into the crc in ra: SSE4.2 `crc32 eax, r/m8/16/32` (F2
    /// [66] [REX] 0F 38 F0/F1 /r) or `crc32 rax, r/m64` (REX.W), accumulated in rax (rb may be rd);
    /// the result zero-extends
    fn crc32c(&mut self, bits: u8, rd: u8, ra: u8, rb: u8) {
        let rb = if rb == RAX {
            self.a.mov_rr(R11, rb);
            R11
        } else {
            rb
        };
        self.a.mov_rr(RAX, ra);
        if bits == 16 {
            self.a.byte(0x66);
        }
        self.a.byte(0xf2);
        // an 8-bit source in spl..dil needs a REX (without one, 4..7 name ah..bh)
        self.a.rex(bits == 64, RAX, 0, rb, bits == 8 && (4..8).contains(&rb));
        self.a.byte(0x0f);
        self.a.byte(0x38);
        self.a.byte(if bits == 8 { 0xf0 } else { 0xf1 });
        self.a.modrm_rr(RAX, rb);
        self.a.mov_rr(rd, RAX);
    }

    fn ibin(&mut self, options: &relax_session::Options, op: IOp, it: IntTy, d: VReg, a: VReg, b: VReg) {
        assert!(!matches!(op.crc32(), Some((_, false))), "crc32 (IEEE) is lowered for aarch64 targets only");
        // the block's branch reads this op's overflow flag (ovf_op): the op at its type's width (a
        // 32-bit op for i32, then the extension), never lea or neg + add
        let ovf = std::mem::take(&mut self.ovf_form);
        // a spilled first operand of a register result loads straight into it, unless b lives there
        // (uloc covers a spilled b's window; a rematerialised b's window register counts too: b's
        // last read can share d's register, and the load would overwrite b before the operation
        // reads it -- `mov rdx, [a]; and rdx, rdx` for `d = a & 0xffffffff`, x64 HashMap hashes)
        let b_win = self.win_reg(b);
        let ra = match (self.uloc(a), self.al.loc[d.0 as usize], self.uloc(b)) {
            (Loc::Stack(o), Loc::Reg(r), lb) if lb != Loc::Reg(r) && b_win != Some(r) && !matches!(op, IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr | IOp::Rotl | IOp::MulHi) => {
                let disp = self.spill_disp(o);
                self.load_spill(r, disp);
                r
            }
            // the dividend / multiplicand goes to rax anyway: a spilled or recomputed one is read
            // straight into it (was `mov r10, [slot]; mov rax, r10`)
            _ if matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) => self.use_i(options, a, RAX),
            _ => self.use_i(options, a, R10),
        };
        // a spilled second operand is read by the operation itself: op rd, [rbp - o]
        if let (Loc::Stack(o), IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul) = (self.uloc(b), op) {
            let disp = self.spill_disp(o);
            let rd = self.def_i(d, R10);
            self.a.mov_rr(rd, ra);
            // 32-bit forms read the slot's low half and zero-extend: u32 as the register forms (and
            // an i32 whose overflow the branch reads, extended after)
            let w = if ovf { it.bits == 64 } else { it != U32 };
            self.a.rex(w, rd, 0, RBP, false);
            match op {
                IOp::Mul => {
                    self.a.byte(0x0f);
                    self.a.byte(0xaf);
                }
                IOp::Add => self.a.byte(0x03),
                IOp::Sub => self.a.byte(0x2b),
                IOp::And => self.a.byte(0x23),
                IOp::Or => self.a.byte(0x0b),
                _ => self.a.byte(0x33),
            }
            self.a.modrm_mem(rd, RBP, disp);
            if ovf {
                self.a.mark_flags();
                self.ovf_flags = self.ovf_op;
            }
            if (w || ovf) && it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) && !self.low_only[d.0 as usize] {
                self.a.extend(rd, it.bits, it.signed);
            }
            self.fin_i(d, rd);
            return;
        }
        if op == IOp::Rotl || (matches!(op, IOp::Shl | IOp::Shr) && !host_bmi2(options)) {
            // Legacy variable shifts take the count in cl. Preserve the value first, including
            // when it comes from rcx or shares the result's eventual register.
            self.a.mov_rr(R10, ra);
            let rb = self.use_i(options, b, R11);
            self.a.mov_rr(RCX, rb);
            if op == IOp::Rotl {
                self.a.rol(it.bits, R10, None);
            } else if it == U32 {
                self.a.rex(false, 0, 0, R10, false);
                self.a.byte(0xd3);
                self.a.modrm_rr(if op == IOp::Shl { 4 } else { 5 }, R10);
            } else {
                let ext = if op == IOp::Shl { 4 } else if it.signed { 7 } else { 5 };
                self.a.shift_cl(ext, R10);
            }
            if it.bits < 64 && it != U32 {
                self.a.extend(R10, it.bits, it.signed);
            }
            let rd = self.def_i(d, R10);
            self.a.mov_rr(rd, R10);
            self.fin_i(d, rd);
            return;
        }
        let rb = self.use_i(options, b, R11);
        let rd = self.def_i(d, R10);
        if let Some((bits, _)) = op.crc32() {
            self.crc32c(bits, rd, ra, rb);
            self.fin_i(d, rd);
            return;
        }
        match op {
            IOp::MulHi | IOp::Div | IOp::Rem => {
                self.rdx_rax_op(op, it, d, rd, ra, rb);
                return;
            }
            // BMI2 shlx / shrx / sarx: any registers, flags untouched (no rcx)
            IOp::Shl | IOp::Shr if host_bmi2(options) => {
                let w = it != U32;
                let pp = match op {
                    IOp::Shl => 1,
                    _ if it.signed && w => 2,
                    _ => 3,
                };
                self.a.vex_rr(pp, 2, w, 0xf7, rd, rb, ra);
                if w && !self.low_only[d.0 as usize] {
                    self.a.extend(rd, it.bits, it.signed);
                }
                self.fin_i(d, rd);
                return;
            }
            IOp::Bzhi if host_bmi2(options) => {
                // the count mod 64 in r11 (bzhi takes its low byte: 64..255 would keep every bit)
                if rb != R11 {
                    self.a.mov_rr(R11, rb);
                }
                self.a.rex(false, 0, 0, R11, false);
                self.a.byte(0x83);
                self.a.modrm_rr(4, R11);
                self.a.byte(63);
                self.a.vex_rr(0, 2, true, 0xf5, rd, R11, ra);
                self.fin_i(d, rd);
                return;
            }
            IOp::Bzhi => {
                // rax = !(-1 << (b mod 64)) & a. A spilled count already occupies r11.
                self.a.mov_rr(R10, ra);
                self.a.mov_rr(RCX, rb);
                self.a.mov_ri(RAX, -1);
                self.a.shift_cl(4, RAX);
                self.a.grp3(2, RAX);
                self.a.alu_rr(0x21, RAX, R10);
                self.a.mov_rr(rd, RAX);
                self.fin_i(d, rd);
                return;
            }
            _ => {}
        }
        // two-address form; when d aliases b, swap commutative operands or compute in rax
        let commutative = matches!(op, IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor);
        let (ra, rb) = if rd == rb && rd != ra && commutative { (rb, ra) } else { (ra, rb) };
        // a 64-bit sum into a third register: lea rd, [ra + rb] (one instruction for mov + add;
        // flags are not read after a register-register add, see last_alu)
        if op == IOp::Add && it.bits == 64 && rd != ra && rd != rb && rb != RSP && !ovf {
            self.a.sib = Some((rb, 0));
            self.a.lea(rd, ra, 0);
            self.fin_i(d, rd);
            return;
        }
        // d = a - b with d in b's register: neg d; add d, a (no copy through rax and back)
        if op == IOp::Sub && rd == rb && rd != ra && !ovf && !crate::stats::opt_off(options, "-negadd") {
            self.a.rex(it != U32, 0, 0, rd, false);
            self.a.byte(0xf7);
            self.a.modrm_rr(3, rd);
            if it == U32 {
                self.a.alu_rr32(0x01, rd, ra);
            } else {
                self.a.alu_rr(0x01, rd, ra);
                if it.bits < 64 && !self.low_only[d.0 as usize] {
                    self.a.extend(rd, it.bits, it.signed);
                }
            }
            self.fin_i(d, rd);
            return;
        }
        // (r10: rb is never r10 -- its scratch is r11 -- and ra may be r10 already)
        let work = if rd == rb && rd != ra { R10 } else { rd };
        self.a.mov_rr(work, ra);
        if it == U32 || (ovf && it.bits == 32) {
            // 32-bit forms zero-extend for free (an i32 is extended after: its overflow is the
            // 32-bit op's)
            match op {
                IOp::Add => self.a.alu_rr32(0x01, work, rb),
                IOp::Sub => self.a.alu_rr32(0x29, work, rb),
                IOp::And => self.a.alu_rr32(0x21, work, rb),
                IOp::Or => self.a.alu_rr32(0x09, work, rb),
                IOp::Xor => self.a.alu_rr32(0x31, work, rb),
                _ => {
                    // imul r32, r32
                    self.a.rex(false, work, 0, rb, false);
                    self.a.byte(0x0f);
                    self.a.byte(0xaf);
                    self.a.modrm_rr(work, rb);
                }
            }
            if ovf {
                self.a.mark_flags();
                self.ovf_flags = self.ovf_op;
            }
            if it != U32 && !self.low_only[d.0 as usize] {
                self.a.extend(work, it.bits, it.signed);
            }
            self.a.mov_rr(rd, work);
            self.fin_i(d, rd);
            return;
        }
        match op {
            IOp::Add => self.a.alu_rr(0x01, work, rb),
            IOp::Sub => self.a.alu_rr(0x29, work, rb),
            IOp::And => self.a.alu_rr(0x21, work, rb),
            IOp::Or => self.a.alu_rr(0x09, work, rb),
            IOp::Xor => self.a.alu_rr(0x31, work, rb),
            IOp::Mul => self.a.imul_rr(work, rb),
            _ => {}
        }
        if ovf {
            self.a.mark_flags();
            self.ovf_flags = self.ovf_op;
        }
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) && !self.low_only[d.0 as usize] {
            self.a.extend(work, it.bits, it.signed);
        }
        self.a.mov_rr(rd, work);
        self.fin_i(d, rd);
    }

    fn conv(&mut self, options: &relax_session::Options, c: Conv, d: VReg, s: VReg) {
        match c {
            Conv::IntToInt(it) => {
                let rs = self.use_i(options, s, R10);
                let rd = self.def_i(d, R10);
                // zero above fewer bits than the target: the extension is the value itself
                let z = self.zero_above.get(s.0 as usize).copied().unwrap_or(0);
                if !self.low_only[d.0 as usize] && !crate::passes::cast_is_move(z, it) {
                    self.a.extend_from(rd, rs, it.bits, it.signed);
                } else {
                    self.a.mov_rr(rd, rs);
                }
                self.fin_i(d, rd);
            }
            Conv::IntToF(from, to64) => {
                // a spilled value loads straight into rax (the u64 path works there)
                let rs = self.use_i(options, s, RAX);
                let avx = avx_int_to_float(options);
                let xd = if avx { self.def_fx(d, XS) } else { self.def_f(d, XS) };
                let pp = if to64 { 3 } else { 2 };
                // The merge source supplies only unused upper bits. Keep it independent of xd.
                let signed = |a: &mut Asm, r| {
                    if avx {
                        a.vex_rr_any(pp, 1, true, 0x2a, xd, XS2, r);
                    } else {
                        a.break_dep(xd, 0xff);
                        a.sse_rr(if to64 { 0xf2 } else { 0xf3 }, 0x2a, xd, r, true);
                    }
                };
                if from.bits != 64 || from.signed {
                    // Narrow values are already sign- or zero-extended.
                    signed(&mut self.a, rs);
                } else if avx && options.cpu.avx512 {
                    self.a.evex_rr(pp, 1, true, false, 0x7b, xd, XS2, rs); // vcvtusi2sd / ss
                } else {
                    // u64 -> float: if negative as i64, halve with sticky bit, convert, double
                    if rs != RAX {
                        self.a.mov_rr(RAX, rs);
                    }
                    self.a.test_rr(RAX, RAX);
                    let p = self.a.jcc32(0x8); // js
                    signed(&mut self.a, RAX);
                    let q = self.a.jmp32();
                    let neg = self.a.pos();
                    self.a.patch(p, neg);
                    self.a.mov_rr(RCX, RAX);
                    // shr rax,1 ; and ecx,1 ; or rax,rcx
                    self.a.rex(true, 0, 0, RAX, false);
                    self.a.byte(0xd1);
                    self.a.modrm_rr(5, RAX);
                    self.a.mov_ri(RDX, 1);
                    self.a.alu_rr(0x21, RCX, RDX);
                    self.a.alu_rr(0x09, RAX, RCX);
                    signed(&mut self.a, RAX);
                    if avx {
                        self.a.vex_rr(pp, 1, false, 0x58, xd, xd, xd);
                    } else {
                        self.a.sse_rr(if to64 { 0xf2 } else { 0xf3 }, 0x58, xd, xd, false);
                    }
                    let end = self.a.pos();
                    self.a.patch(q, end);
                }
                self.fin_f(d, xd);
            }
            // a target whose bounds the source type holds exactly (f32: up to 16 bits, f64: up to 32;
            // i32 from f64 keeps its cvttsd2si fast path): clamp in the source precision, convert
            // once -- branchless, no f64 detour (sdf's f32 -> u8 was cvtss2sd + three compares)
            // RELAX_OPT=-f2iclamp: the f64 compare path for these too
            Conv::FToInt(from64, it) if it.bits <= if from64 { 32 } else { 16 } && !(it.signed && it.bits == 32) && !crate::stats::opt_off(options, "-f2iclamp") => {
                // a spilled source loads into XS2, the working register (XS holds the bounds)
                let xs = self.use_f(s, XS2);
                let rd = self.def_i(d, R10);
                self.f_to_int_clamped(from64, it, xs, rd);
                self.fin_i(d, rd);
            }
            Conv::FToInt(from64, it) => {
                let xs = self.use_f(s, XS);
                // work in f64 (exact for f32 inputs)
                if from64 {
                    self.a.movf_rr(true, XS2, xs);
                } else {
                    self.a.break_dep(XS2, xs);
                    self.a.sse_rr(0xf3, 0x5a, XS2, xs, false); // cvtss2sd
                }
                let rd = self.def_i(d, R10);
                self.f_to_int(rd, it);
                self.fin_i(d, rd);
            }
            // AVX: vcvtss2sd / vcvtsd2ss xd, xs, xs -- the upper lanes come from the source, so
            // no dependency-breaking xorps first (LLVM's form), and xmm16..31 in place (EVEX)
            Conv::F32ToF64 if self.avx => {
                let xs = self.use_fx(s, XS);
                let xd = self.def_fx(d, XS);
                self.a.vex_rr_any(2, 1, false, 0x5a, xd, xs, xs);
                self.fin_f(d, xd);
            }
            Conv::F64ToF32 if self.avx => {
                let xs = self.use_fx(s, XS);
                let xd = self.def_fx(d, XS);
                self.a.vex_rr_any(3, 1, true, 0x5a, xd, xs, xs);
                self.fin_f(d, xd);
            }
            Conv::F32ToF64 => {
                let xs = self.use_f(s, XS);
                let xd = self.def_f(d, XS);
                self.a.break_dep(xd, xs);
                self.a.sse_rr(0xf3, 0x5a, xd, xs, false);
                self.fin_f(d, xd);
            }
            Conv::F64ToF32 => {
                let xs = self.use_f(s, XS);
                let xd = self.def_f(d, XS);
                self.a.break_dep(xd, xs);
                self.a.sse_rr(0xf2, 0x5a, xd, xs, false);
                self.fin_f(d, xd);
            }
            Conv::BitsToF(f64_) => {
                let rs = self.use_i(options, s, R10);
                let xd = self.def_f(d, XS);
                self.a.movq_xr(xd, rs, f64_);
                self.fin_f(d, xd);
            }
            Conv::FToBits(f64_) => {
                let xs = self.use_f(s, XS);
                let rd = self.def_i(d, R10);
                self.a.movq_rx(rd, xs, f64_);
                self.fin_i(d, rd);
            }
        }
    }

    /// Saturating f64 (in XS2) -> int, Rust `as` semantics: NaN -> 0, clamp to range.
    fn f_to_int(&mut self, rd: u8, it: IntTy) {
        if it.signed && it.bits == 64 {
            // fast path: cvttsd2si gives 0x8000.. only for NaN / out of range; `cmp rax, 1`
            // overflows exactly for that value, then the exact saturating path runs
            self.a.sse_rr(0xf2, 0x2c, RAX, XS2, true);
            self.a.rex(true, 0, 0, RAX, false);
            self.a.byte(0x83);
            self.a.modrm_rr(7, RAX);
            self.a.byte(1);
            let p = self.a.jcc32(CC_O);
            let done = self.a.jmp32();
            let slow = self.a.pos();
            self.a.patch(p, slow);
            self.f_to_int_slow(it);
            let end = self.a.pos();
            self.a.patch(done, end);
            self.a.mov_rr(rd, RAX);
            return;
        }
        if it.signed && it.bits == 32 {
            // cvttsd2si eax gives 0x80000000 only for NaN / out of range (`cmp eax, 1`
            // overflows exactly then): the exact saturating path runs only for those
            self.a.sse_rr(0xf2, 0x2c, RAX, XS2, false);
            self.a.byte(0x83);
            self.a.modrm_rr(7, RAX);
            self.a.byte(1);
            let p = self.a.jcc32(CC_O);
            self.a.extend(RAX, 32, true);
            let done = self.a.jmp32();
            let slow = self.a.pos();
            self.a.patch(p, slow);
            self.f_to_int_slow(it);
            let end = self.a.pos();
            self.a.patch(done, end);
            self.a.mov_rr(rd, RAX);
            return;
        }
        self.f_to_int_slow(it);
        self.a.mov_rr(rd, RAX);
    }

    /// Saturating float (xs) -> int whose bounds the float type holds exactly, Rust `as`
    /// semantics, into rd: unsigned `max(x, 0)` (maxss returns its second operand for NaN: 0),
    /// signed NaN -> +0 by a cmpord mask first, then max with lo; min with hi; one truncating
    /// convert (64-bit: signed results come out sign-extended, as values are kept). The bounds are
    /// pool constants. Works in XS2 / XS only; xs is never XS.
    fn f_to_int_clamped(&mut self, from64: bool, it: IntTy, xs: u8, rd: u8) {
        debug_assert!(xs != XS, "f_to_int_clamped: the source in XS (the bounds register)");
        let bits = it.bits as i32;
        let (lo, hi): (f64, f64) = if it.signed { (-(2f64).powi(bits - 1), (2f64).powi(bits - 1) - 1.0) } else { (0.0, (2f64).powi(bits) - 1.0) };
        let fb = |x: f64| if from64 { x.to_bits() } else { (x as f32).to_bits() as u64 };
        let pfx = if from64 { 0xf2 } else { 0xf3 };
        if self.avx {
            // three-operand forms: no copy of x first
            let pp = if from64 { 3 } else { 2 };
            if it.signed {
                self.a.vex_rr(pp, 1, false, 0xc2, XS, xs, xs); // vcmpordss XS, x, x
                self.a.byte(7);
                self.a.vex_rr(0, 1, false, 0x54, XS2, xs, XS); // vandps XS2, x, XS
                let at = self.a.vex_rip(pp, 1, false, 0x5f, XS2, XS2); // vmaxss XS2, XS2, [rip + lo]
                self.float_literal(at, fb(lo), if from64 { 8 } else { 4 });
            } else {
                self.a.vex_rr(0, 1, false, 0x57, XS, XS, XS); // vxorps XS, XS, XS
                self.a.vex_rr(pp, 1, false, 0x5f, XS2, xs, XS); // vmaxss XS2, x, XS
            }
            let at = self.a.vex_rip(pp, 1, false, 0x5d, XS2, XS2); // vminss XS2, XS2, [rip + hi]
            self.float_literal(at, fb(hi), if from64 { 8 } else { 4 });
            self.a.sse_rr(pfx, 0x2c, rd, XS2, true);
            return;
        }
        self.a.movf_rr(from64, XS2, xs);
        if it.signed {
            // cmpordss / cmpordsd XS, XS (all ones unless NaN); andps XS2, XS
            self.a.movf_rr(from64, XS, xs);
            self.a.sse_rr(pfx, 0xc2, XS, XS, false);
            self.a.byte(7);
            self.a.sse_rr(0, 0x54, XS2, XS, false);
            self.sse_pool(pfx, 0x5f, XS2, fb(lo)); // maxss / maxsd XS2, [rip + lo]
        } else {
            self.a.sse_rr(0, 0x57, XS, XS, false); // xorps XS, XS
            self.a.sse_rr(pfx, 0x5f, XS2, XS, false); // maxss / maxsd XS2, XS
        }
        self.sse_pool(pfx, 0x5d, XS2, fb(hi)); // minss / minsd XS2, [rip + hi]
        self.a.sse_rr(pfx, 0x2c, rd, XS2, true); // cvttss2si / cvttsd2si rd64, XS2
    }

    /// `op xd, [rip + c]` (legacy SSE, scalar: reads the pool entry's low 4 / 8 bytes)
    fn sse_pool(&mut self, pfx: u8, op: u8, xd: u8, bits: u64) {
        let at = self.a.sse_rip(pfx, op, xd);
        self.float_literal(at, bits, if pfx == 0xf3 { 4 } else { 8 });
    }

    /// Saturating f64 (in XS2) -> int in rax, Rust `as` semantics.
    fn f_to_int_slow(&mut self, it: IntTy) {
        let bits = it.bits as i32;
        let (lo_f, hi_f, min_v, max_v): (f64, f64, i64, i64) = if it.signed {
            let hi = (2f64).powi(bits - 1);
            (-hi, hi, if bits == 64 { i64::MIN } else { -(1i64 << (bits - 1)) }, if bits == 64 { i64::MAX } else { (1i64 << (bits - 1)) - 1 })
        } else {
            let hi = (2f64).powi(bits);
            (0.0, hi, 0, if bits == 64 { -1 } else { ((1u64 << bits) - 1) as i64 })
        };
        let mut done = Vec::new();
        // NaN -> 0
        self.a.mov_ri(RAX, 0);
        self.a.sse_rr(0x66, 0x2e, XS2, XS2, false);
        done.push(self.a.jcc32(CC_P));
        // >= hi -> max
        self.a.mov_ri(RAX, max_v);
        self.a.mov_ri(R11, hi_f.to_bits() as i64);
        self.a.movq_xr(XS, R11, true);
        self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
        done.push(self.a.jcc32(CC_AE));
        // < lo (signed) / <= -1 (unsigned) -> min
        self.a.mov_ri(RAX, min_v);
        let lo_cmp = if it.signed { lo_f } else { -1.0 };
        self.a.mov_ri(R11, lo_cmp.to_bits() as i64);
        self.a.movq_xr(XS, R11, true);
        self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
        done.push(self.a.jcc32(if it.signed { CC_B } else { CC_BE }));
        if !it.signed && bits == 64 {
            // >= 2^63: subtract 2^63, convert, set top bit
            self.a.mov_ri(R11, (2f64).powi(63).to_bits() as i64);
            self.a.movq_xr(XS, R11, true);
            self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
            let small = self.a.jcc32(CC_B);
            self.a.sse_rr(0xf2, 0x5c, XS2, XS, false);
            self.a.sse_rr(0xf2, 0x2c, RAX, XS2, true);
            self.a.mov_ri(R11, i64::MIN);
            self.a.alu_rr(0x31, RAX, R11);
            done.push(self.a.jmp32());
            let s = self.a.pos();
            self.a.patch(small, s);
        }
        // in range: cvttsd2si r64
        self.a.sse_rr(0xf2, 0x2c, RAX, XS2, true);
        let end = self.a.pos();
        for p in done {
            self.a.patch(p, end);
        }
    }

    fn call(&mut self, options: &relax_session::Options, c: &Callee, args: &[VReg], rets: &[VReg]) {
        if let Callee::CHost(_, sig) | Callee::CIndirect(_, sig) | Callee::CFn(_, sig) = c {
            return self.c_call(options, c, sig, args, rets);
        }
        if let Callee::Asm(b) = c {
            return self.asm_block(options, b, args, rets);
        }
        // values in caller-saved registers that live across this call
        let saves = self.al.saves.get(&self.cur_pos).cloned().unwrap_or_default();
        for (v, slot) in &saves {
            // Alloc::save_skip: the slot already holds it / nobody reads the register
            if !self.al.save_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, true);
            }
        }
        if let Callee::Indirect(v) = c {
            let r = self.use_i(options, *v, R11);
            self.a.mov_rr(R11, r);
        }
        let mut ni = 0;
        let mut nf = 0;
        let mut moves = Vec::new();
        let mut stack_args: Vec<VReg> = Vec::new();
        for a in args {
            let dst = match self.f.vregs[a.0 as usize] {
                Cls::I if ni < 6 => {
                    ni += 1;
                    MLoc::R(INT_ARGS[ni - 1])
                }
                Cls::F32 | Cls::F64 if nf < 8 => {
                    nf += 1;
                    MLoc::F(nf as u8 - 1)
                }
                _ => {
                    stack_args.push(*a);
                    continue;
                }
            };
            if let Some(src) = self.mloc(*a) {
                moves.push((dst, src));
            }
        }
        // overflow arguments: below the current rsp, 16-byte aligned area
        let stack_bytes = ((stack_args.len() as u32 * 8) + 15) / 16 * 16;
        if stack_bytes > 0 {
            self.a.sub_rsp(stack_bytes);
            for (k, a) in stack_args.iter().enumerate() {
                match self.mloc(*a) {
                    Some(MLoc::R(r)) => self.a.store64(RSP, 8 * k as i32, r),
                    Some(MLoc::F(x)) => self.a.storef(true, RSP, 8 * k as i32, x),
                    Some(MLoc::M(o)) => {
                        self.a.load64(R10, RBP, o);
                        self.a.store64(RSP, 8 * k as i32, R10);
                    }
                    Some(MLoc::K(v)) => {
                        self.remat_into(R10, VReg(v));
                        self.a.store64(RSP, 8 * k as i32, R10);
                    }
                    None => {}
                }
            }
        }
        for (d, s2) in regalloc::seq_moves(&moves, R10, XS) {
            self.mv(d, s2);
        }
        if self.ymm_clear_needed() {
            self.a.vzeroupper();
        }
        // (a 256-bit value restored after the call dirties it again: save_restore)
        self.ymm_dirty = false;
        match c {
            // through the callee's body word (`bypass`; r11 is no argument register)
            Callee::Fn(id) if self.bypass_here => {
                self.mov_reloc(R11, Reloc::Body(*id));
                self.a.call_mem(R11, 0);
            }
            Callee::Fn(id) => dispatch_branch(&mut self.a, &mut self.relocs, &mut self.apool, Reloc::Call(*id), false, self.slot_form),
            Callee::Part(id) => {
                if let Some(id) = id {
                    assert!(ni < INT_ARGS.len());
                    self.a.mov_ri(INT_ARGS[ni], i64::from(*id));
                }
                self.a.byte(0xe8);
                self.part_calls.push(self.a.pos() as u32);
                self.a.u32(0);
            }
            Callee::Indirect(_) => self.a.call_r(R11),
            Callee::Host(sym) => {
                if !self.near {
                    self.mov_reloc(R11, Reloc::Sym(*sym));
                }
                self.a.mov_ri(RAX, nf as i64);
                if self.near {
                    self.call_reloc(Reloc::Sym(*sym));
                } else {
                    self.a.call_r(R11);
                }
            }
            Callee::CHost(..) | Callee::CIndirect(..) | Callee::CFn(..) | Callee::Asm(..) => {}
        }
        self.last_call_ret = self.a.pos();
        self.var_calls.push((self.cur_pos, self.a.pos() as u32));
        if stack_bytes > 0 {
            self.staged.push((self.a.pos() as u32, stack_bytes));
            // add rsp, imm32
            self.a.byte(0x48);
            self.a.byte(0x81);
            self.a.modrm_rr(0, RSP);
            self.a.u32(stack_bytes);
        }
        let mut ri = 0;
        let mut rf = 0;
        let mut ret_moves = Vec::new();
        for r in rets {
            let src = match self.f.vregs[r.0 as usize] {
                Cls::I => {
                    ri += 1;
                    MLoc::R(if ri == 1 { RAX } else { RDX })
                }
                _ => {
                    rf += 1;
                    MLoc::F(rf as u8 - 1)
                }
            };
            if let Some(d) = self.mloc(*r) {
                ret_moves.push((d, src));
            }
        }
        for (d, s2) in regalloc::seq_moves(&ret_moves, R10, XS) {
            self.mv(d, s2);
        }
        for (v, slot) in &saves {
            // Alloc::restore_skip: the slot already holds it / nobody reads the register
            if !self.al.restore_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, false);
            }
        }
    }

    /// An `asm!` block (Callee::Asm): the inputs into the block's registers, its bytes, the
    /// outputs out of them. The allocator keeps every other value out of `b.regs` over the block
    /// (x64_clobbers), so no input's source and no output's home is one of them, and values in
    /// caller-saved registers that live across it are saved as around a call. Inputs bound for a
    /// backend scratch register go last (loading another input may use one).
    fn asm_block(&mut self, options: &relax_session::Options, b: &AsmBlock, args: &[VReg], rets: &[VReg]) {
        let saves = self.al.saves.get(&self.cur_pos).cloned().unwrap_or_default();
        for (v, slot) in &saves {
            if !self.al.save_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, true);
            }
        }
        let scratch = |r: crate::asm::PReg| if r.vec { r.n == XS || r.n == XS2 } else { r.n == R10 || r.n == R11 };
        let mut order: Vec<usize> = (0..args.len()).collect();
        order.sort_by_key(|&k| scratch(b.ins[k]));
        for k in order {
            let (v, r) = (args[k], b.ins[k]);
            if r.vec {
                let x = self.use_f(v, r.n);
                self.vec_copy(v, r.n, x);
            } else {
                let x = self.use_i(options, v, r.n);
                self.a.mov_rr(r.n, x);
            }
        }
        let base = self.a.pos();
        self.a.b.extend_from_slice(&b.code);
        for &(at, kind, s) in &b.fixups {
            let at = base + at as usize;
            match kind {
                // Hosted branches bind directly to a local entry or PLT stub.
                crate::asm::FixKind::X64Branch32 if self.pic.is_some() =>
                    self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::X64Branch32, target: Reloc::Sym(s) }),
                crate::asm::FixKind::X64Branch32 => self.asm_veneers.push((at, s)),
                // the field ends `tail` bytes before the instruction: the symbol's offset absorbs it
                crate::asm::FixKind::X64Rel32 { tail } => self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::X64Rel32, target: Reloc::Sym(s.plus(-(tail as i64))) }),
                crate::asm::FixKind::Abs64 => self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::Pool64, target: Reloc::Sym(s) }),
                crate::asm::FixKind::Abs32 => self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::Imm32, target: Reloc::Sym(s) }),
                other => unreachable!("x64 asm! fixup {:?} (the assembler makes none)", other),
            }
        }
        // (its bytes may leave any upper ymm state)
        self.ymm_dirty = true;
        if b.opts & ASM_NORETURN != 0 {
            return;
        }
        for (k, &v) in rets.iter().enumerate() {
            let r = b.outs[k];
            if r.vec {
                let x = self.def_f(v, r.n);
                self.vec_copy(v, x, r.n);
                self.fin_f(v, x);
            } else {
                let x = self.def_i(v, r.n);
                self.a.mov_rr(x, r.n);
                self.fin_i(v, x);
            }
        }
        for (v, slot) in &saves {
            if !self.al.restore_skip.contains(&(self.cur_pos, v.0)) {
                self.save_restore(*v, *slot, false);
            }
        }
    }

    /// xmm/ymm/zmm dst = src, the whole register of v's class.
    fn vec_copy(&mut self, v: VReg, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        if self.f.vregs[v.0 as usize] == Cls::V512 {
            self.a.zmov_rr(dst, src);
        } else if self.f.vregs[v.0 as usize] == Cls::V256 {
            self.a.vex_l(0, 1, false, true, 0x28, dst, 0, src); // vmovaps ymm
        } else {
            self.a.movf_rr(true, dst, src);
        }
    }

    /// `d = a op b` for the rdx:rax operations: the high half of a 64-bit product (mul / imul
    /// r/m64) and division / remainder (div / idiv r/m64 of the extended operands). x64_clobbers
    /// keeps values out of rax and rdx over the instruction; ra and rb may still be either.
    fn rdx_rax_op(&mut self, op: IOp, it: IntTy, d: VReg, rd: u8, ra: u8, rb: u8) {
        if op == IOp::MulHi {
            // rdx:rax = rax * rb
            let rb2 = if rb == RAX {
                self.a.mov_rr(R11, rb);
                R11
            } else {
                rb
            };
            self.a.mov_rr(RAX, ra);
            self.a.grp3(if it.signed { 5 } else { 4 }, rb2);
            if std::mem::take(&mut self.keep_low) {
                self.a.mov_rr(R11, RAX);
            }
            self.a.mov_rr(rd, RDX);
            self.fin_i(d, rd);
            return;
        }
        self.a.mov_rr(RAX, ra);
        let rb2 = if rb == RAX || rb == RDX {
            self.a.mov_rr(R11, rb);
            R11
        } else {
            rb
        };
        if it.signed {
            self.a.cqo();
            self.a.grp3(7, rb2);
        } else {
            self.a.mov_ri(RDX, 0);
            self.a.grp3(6, rb2);
        }
        // the quotient / remainder narrowed in one move (`mov r9d, eax`, not `mov r9, rax;
        // mov r9d, r9d`)
        self.a.extend_from(rd, if op == IOp::Div { RAX } else { RDX }, it.bits, it.signed);
        self.fin_i(d, rd);
    }

    fn ibin_imm(&mut self, options: &relax_session::Options, op: IOp, it: IntTy, d: VReg, a: VReg, k: i64) {
        if let Some((bits, castagnoli)) = op.crc32() {
            // constant data: in r11
            assert!(castagnoli, "crc32 (IEEE) is lowered for aarch64 targets only");
            let ra = self.use_i(options, a, R10);
            let rd = self.def_i(d, R10);
            self.a.mov_ri(R11, k);
            self.crc32c(bits, rd, ra, R11);
            self.fin_i(d, rd);
            return;
        }
        if op == IOp::Bzhi {
            // a constant count is a constant mask
            let n = (k & 63) as u32;
            let m = if n == 0 { 0 } else { (u64::MAX >> (64 - n)) as i64 };
            if (i32::MIN as i64..=i32::MAX as i64).contains(&m) {
                return self.ibin_imm(options, IOp::And, it, d, a, m);
            }
            let ra = self.use_i(options, a, R10);
            let rd = self.def_i(d, R10);
            self.a.mov_ri(R11, m);
            self.a.mov_rr(rd, ra);
            self.a.alu_rr(0x21, rd, R11);
            self.fin_i(d, rd);
            return;
        }
        if matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) {
            // no immediate form: the register form's operation on the whole 64-bit constant in r11
            // (as `Iconst` + `IBin` computes it), the dividend / multiplicand read into rax
            let ra = self.use_i(options, a, RAX);
            let rd = self.def_i(d, R10);
            self.a.mov_ri(R11, k);
            self.rdx_rax_op(op, it, d, rd, ra, R11);
            return;
        }
        // a spilled operand of a register result loads straight into it (no scratch + copy)
        let ra = match (self.uloc(a), self.al.loc[d.0 as usize]) {
            (Loc::Stack(o), Loc::Reg(r)) => {
                let disp = self.spill_disp(o);
                self.load_spill(r, disp);
                r
            }
            _ => self.use_i(options, a, R10),
        };
        let rd = self.def_i(d, R10);
        let w = it != U32;
        // d = a & 0xff / 0xffff / 0xffffffff into another register: movzx / mov r32 (no copy first;
        // the flags are not set, so no compare reuses them)
        let mask_bits = match k {
            0xff => 8,
            0xffff => 16,
            0xffff_ffff => 32,
            _ => 0,
        };
        if op == IOp::And && mask_bits != 0 && (w || mask_bits < 32) {
            self.a.extend_from(rd, ra, mask_bits, false);
            self.fin_i(d, rd);
            return;
        }
        // x * (3, 5, 9, 12 or 24): `lea d, [x + x * (2, 4, 8)]` and a shift, not a 3-cycle imul
        let lea = if op == IOp::Mul && !crate::stats::opt_off(options, "-mullea") { lea_multiple(k) } else { None };
        if !w {
            // u32: 32-bit forms zero-extend for free
            match op {
                IOp::Mul if lea.is_some() => self.a.mul_lea(false, rd, ra, lea.unwrap()),
                IOp::Mul => {
                    self.a.rex(false, rd, 0, ra, false);
                    self.a.byte(0x69);
                    self.a.modrm_rr(rd, ra);
                    self.a.u32(k as i32 as u32);
                }
                IOp::Shl | IOp::Shr | IOp::Rotl => {
                    self.a.mov_rr(rd, ra);
                    self.a.rex(false, 0, 0, rd, false);
                    self.a.byte(0xc1);
                    self.a.modrm_rr(match op { IOp::Shl => 4, IOp::Rotl => 0, _ => 5 }, rd);
                    self.a.byte((k & 31) as u8);
                }
                _ => {
                    self.a.mov_rr(rd, ra);
                    let ext = alu_imm_ext(op);
                    self.a.rex(false, 0, 0, rd, false);
                    if (-128..128).contains(&k) {
                        self.a.byte(0x83);
                        self.a.modrm_rr(ext, rd);
                        self.a.byte(k as i8 as u8);
                    } else {
                        self.a.byte(0x81);
                        self.a.modrm_rr(ext, rd);
                        self.a.u32(k as i32 as u32);
                    }
                }
            }
            self.fin_i(d, rd);
            return;
        }
        match op {
            IOp::Mul if lea.is_some() => self.a.mul_lea(true, rd, ra, lea.unwrap()),
            IOp::Mul if k as i32 as i64 == k => {
                // imul rd, ra, imm32
                self.a.rex(true, rd, 0, ra, false);
                self.a.byte(0x69);
                self.a.modrm_rr(rd, ra);
                self.a.u32(k as i32 as u32);
            }
            // a 64-bit operation's imm32 is sign-extended: a constant outside i32 (`x & 0xffff_ffff`
            // in place, `x + (1 << 40)`) is applied from the scratch register, never truncated
            IOp::Mul | IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor if k as i32 as i64 != k => {
                self.a.mov_ri(R11, k);
                self.a.mov_rr(rd, ra);
                if op == IOp::Mul {
                    // imul rd, r11
                    self.a.rex(true, rd, 0, R11, false);
                    self.a.byte(0x0f);
                    self.a.byte(0xaf);
                    self.a.modrm_rr(rd, R11);
                } else {
                    let opc = match op {
                        IOp::Add => 0x01,
                        IOp::Or => 0x09,
                        IOp::And => 0x21,
                        IOp::Sub => 0x29,
                        _ => 0x31, // Xor
                    };
                    self.a.alu_rr(opc, rd, R11);
                }
            }
            IOp::Rotl => {
                // rol by k in the type's width (passes::rotl); narrow results are re-extended below
                self.a.mov_rr(rd, ra);
                self.a.rol(it.bits, rd, Some(k));
            }
            IOp::Shl | IOp::Shr => {
                self.a.mov_rr(rd, ra);
                let ext = match op {
                    IOp::Shl => 4,
                    _ => {
                        if it.signed {
                            7
                        } else {
                            5
                        }
                    }
                };
                self.a.rex(true, 0, 0, rd, false);
                self.a.byte(0xc1);
                self.a.modrm_rr(ext, rd);
                self.a.byte((k & 63) as u8);
            }
            // d = a +- k into another register: lea d, [a + k] (no copy first)
            IOp::Add | IOp::Sub if rd != ra && (if op == IOp::Add { k } else { k.wrapping_neg() }) as i32 as i64 == (if op == IOp::Add { k } else { k.wrapping_neg() }) => {
                let disp = if op == IOp::Add { k } else { -k } as i32;
                self.a.lea(rd, ra, disp);
            }
            _ => {
                self.a.mov_rr(rd, ra);
                let ext = alu_imm_ext(op);
                self.a.rex(true, 0, 0, rd, false);
                if (-128..128).contains(&k) {
                    self.a.byte(0x83);
                    self.a.modrm_rr(ext, rd);
                    self.a.byte(k as i8 as u8);
                } else {
                    self.a.byte(0x81);
                    self.a.modrm_rr(ext, rd);
                    self.a.u32(k as i32 as u32);
                }
            }
        }
        let used_lea = matches!(op, IOp::Add | IOp::Sub) && rd != ra && (if op == IOp::Add { k } else { k.wrapping_neg() }) as i32 as i64 == (if op == IOp::Add { k } else { k.wrapping_neg() });
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            if !self.low_only[d.0 as usize] {
                self.a.extend(rd, it.bits, it.signed);
            }
        } else if matches!(op, IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor) && !used_lea && (-(1i64 << 31)..(1i64 << 31)).contains(&k) {
            self.last_alu = Some((rd, self.a.pos()));
        }
        self.fin_i(d, rd);
    }
}


/// The `83 / 81 /ext` group-1 extension of an ALU op with an immediate. The other ops have
/// their own forms in Gen::ibin_imm (an op without one reaching here would be miscompiled).
fn alu_imm_ext(op: IOp) -> u8 {
    match op {
        IOp::Add => 0,
        IOp::Or => 1,
        IOp::And => 4,
        IOp::Sub => 5,
        IOp::Xor => 6,
        _ => unreachable!("{op:?} has no group-1 immediate form"),
    }
}

/// A single-instruction multiplier of 3, 5 or 9 (`lea d, [x + x * (2, 4, 8)]`). Two-instruction
/// `lea + shl` forms (like x * 10, x * 12, x * 24) ran slower than one `imul` in loops.
fn lea_multiple(k: i64) -> Option<(u8, u8)> {
    match k {
        3 => Some((1, 0)),
        5 => Some((2, 0)),
        9 => Some((3, 0)),
        _ => None,
    }
}

/// The vreg a compare defines.
/// Can `load (sz bytes, sx: sign-extended) cmp k` read the memory in the load's width
/// (cmp [m], imm)? k must be a value of that width as the load extends it; a zero-extended
/// narrow value compared signed (or ordered against a constant outside its range) differs.
fn load_cmp_fits(sz: u8, sx: bool, c: Cond, signed: bool, k: i64) -> bool {
    let ordered = !matches!(c, Cond::Eq | Cond::Ne);
    match sz {
        8 => (i32::MIN as i64..=i32::MAX as i64).contains(&k),
        1 | 2 | 4 => {
            let b = sz as u32 * 8;
            if sx {
                (-(1i64 << (b - 1))..(1i64 << (b - 1))).contains(&k)
            } else {
                (0..(1i64 << b)).contains(&k) && !(ordered && signed)
            }
        }
        _ => false,
    }
}

/// Strict ordered selects return b for ties (including signed zero) and NaNs,
/// exactly like x86 MIN/MAX with b as the source. Non-strict comparisons cannot
/// use this: equality picks a but unordered picks b, requiring distinct handling.
fn scalar_minmax(c: &Cmp, a: VReg, b: VReg) -> Option<(bool, u8)> {
    let Cmp::F(cc, w, x, y) = *c else { return None };
    let direct = x == a && y == b;
    let swapped = x == b && y == a;
    match cc {
        Cond::Gt if direct => Some((w, 0x5f)),
        Cond::Lt if swapped => Some((w, 0x5f)),
        Cond::Lt if direct => Some((w, 0x5d)),
        Cond::Gt if swapped => Some((w, 0x5d)),
        _ => None,
    }
}

/// VEX pp of a float op's lane width: none (ps) or 66 (pd)
/// The lane op of a `VX` instruction.
fn op_of(i: &Inst) -> VX {
    match i {
        Inst::VX(op, ..) => *op,
        _ => unreachable!("a VX instruction"),
    }
}

fn pd(w: VW) -> u8 {
    if w == VW::D { 1 } else { 0 }
}

/// The VEX.256 three-operand form of a lane-wise op (`Gen::y`): (pp, map, W, opcode, operands
/// swapped). AVX for the float and bitwise ops, AVX2 for the integer ones; every one in-lane,
/// as a V256's meaning is (the V128 op on each 128-bit half). `pair256::op256` and `op256_ints`
/// name these and the unary, shift, compare and splat forms of `Gen::y`.
fn y_form(op: VX) -> Option<(u8, u8, bool, u8, bool)> {
    use VW::*;
    // the byte / word / dword / qword opcode of 66 0F
    let by = |w: VW, ops: [u8; 4]| ops[match w { B => 0, H => 1, S => 2, D => 3 }];
    Some(match op {
        VX::Add(w) => (1, 1, false, by(w, [0xfc, 0xfd, 0xfe, 0xd4]), false),
        VX::Sub(w) => (1, 1, false, by(w, [0xf8, 0xf9, 0xfa, 0xfb]), false),
        VX::MulLo(H) => (1, 1, false, 0xd5, false),
        VX::MulLo(S) => (1, 2, false, 0x40, false),
        VX::MinS(B) => (1, 2, false, 0x38, false),
        VX::MinS(H) => (1, 1, false, 0xea, false),
        VX::MinS(S) => (1, 2, false, 0x39, false),
        VX::MaxS(B) => (1, 2, false, 0x3c, false),
        VX::MaxS(H) => (1, 1, false, 0xee, false),
        VX::MaxS(S) => (1, 2, false, 0x3d, false),
        VX::MinU(B) => (1, 1, false, 0xda, false),
        VX::MinU(H) => (1, 2, false, 0x3a, false),
        VX::MinU(S) => (1, 2, false, 0x3b, false),
        VX::MaxU(B) => (1, 1, false, 0xde, false),
        VX::MaxU(H) => (1, 2, false, 0x3e, false),
        VX::MaxU(S) => (1, 2, false, 0x3f, false),
        VX::AddSatU(w @ (B | H)) => (1, 1, false, by(w, [0xdc, 0xdd, 0, 0]), false),
        VX::SubSatU(w @ (B | H)) => (1, 1, false, by(w, [0xd8, 0xd9, 0, 0]), false),
        VX::AddSatS(w @ (B | H)) => (1, 1, false, by(w, [0xec, 0xed, 0, 0]), false),
        VX::SubSatS(w @ (B | H)) => (1, 1, false, by(w, [0xe8, 0xe9, 0, 0]), false),
        VX::AvgU(w @ (B | H)) => (1, 1, false, by(w, [0xe0, 0xe3, 0, 0]), false),
        VX::CmpEq(D) => (1, 2, false, 0x29, false),
        VX::CmpEq(w) => (1, 1, false, by(w, [0x74, 0x75, 0x76, 0]), false),
        VX::CmpGtS(D) => (1, 2, false, 0x37, false),
        VX::CmpGtS(w) => (1, 1, false, by(w, [0x64, 0x65, 0x66, 0]), false),
        VX::ZipLo(w) => (1, 1, false, by(w, [0x60, 0x61, 0x62, 0x6c]), false),
        VX::ZipHi(w) => (1, 1, false, by(w, [0x68, 0x69, 0x6a, 0x6d]), false),
        VX::ByteShuffle => (1, 2, false, 0x00, false),
        VX::MaddH => (1, 1, false, 0xf5, false),
        VX::MaddUbs => (1, 2, false, 0x04, false),
        VX::SadU8 => (1, 1, false, 0xf6, false),
        VX::PackUsH => (1, 1, false, 0x67, false),
        VX::PackSsH => (1, 1, false, 0x63, false),
        VX::PackSsS => (1, 1, false, 0x6b, false),
        VX::PackUsS => (1, 2, false, 0x2b, false),
        // vps{ll,rl}v{d,q} (W1: q), vpsravd
        VX::ShlV(w @ (S | D)) => (1, 2, w == D, 0x47, false),
        VX::ShrUV(w @ (S | D)) => (1, 2, w == D, 0x45, false),
        VX::ShrSV(S) => (1, 2, false, 0x46, false),
        VX::FAdd(w @ (S | D), _) => (pd(w), 1, false, 0x58, false),
        VX::FSub(w @ (S | D), _) => (pd(w), 1, false, 0x5c, false),
        VX::FMul(w @ (S | D), _) => (pd(w), 1, false, 0x59, false),
        VX::FDiv(w @ (S | D), _) => (pd(w), 1, false, 0x5e, false),
        VX::FMinLt(w @ (S | D)) => (pd(w), 1, false, 0x5d, false),
        VX::FMaxGt(w @ (S | D)) => (pd(w), 1, false, 0x5f, false),
        VX::And => (0, 1, false, 0x54, false),
        VX::Or => (0, 1, false, 0x56, false),
        VX::Xor => (0, 1, false, 0x57, false),
        // a & !b = andn(b, a)
        VX::AndNot => (0, 1, false, 0x55, true),
        _ => return None,
    })
}

/// Keep four zero-extended dwords in a widening sum until its horizontal reduction.
/// The sum of each adjacent pair of ymm lanes equals the old xmm lane modulo 2^64.
/// Every definition and reader of a connected group of qword additions must preserve
/// this relation. A store, lane extraction, call, or live parameter keeps the group narrow.
fn widen_sum_reductions(f: &mut Func) -> bool {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::VX(VX::PairAddLongU(VW::S), ..)))) {
        return false;
    }
    let n = f.vregs.len();
    let mut edges = vec![Vec::new(); n];
    let mut blocked = vec![false; n];
    let mut horizontal = vec![false; n];
    let mut seeds = Vec::new();
    let mut uses = Vec::new();
    for v in &f.params { blocked[v.0 as usize] = true; }
    for v in f.dbg_vregs() { blocked[v as usize] = true; }
    for b in &f.blocks {
        for i in &b.insts {
            match *i {
                Inst::VConst(_, 0) => {}
                Inst::VX(VX::PairAddLongU(VW::S), d, a, _) => {
                    seeds.push(d);
                    blocked[a.0 as usize] = true;
                }
                Inst::VX(VX::Add(VW::D), d, a, b) => {
                    for src in [a, b] {
                        if d != src {
                            edges[d.0 as usize].push(src);
                            edges[src.0 as usize].push(d);
                        }
                    }
                }
                Inst::VX(VX::AddAcross(VW::D), _, a, _) => horizontal[a.0 as usize] = true,
                _ => {
                    regalloc::for_defs(i, |v| blocked[v.0 as usize] = true);
                    regalloc::for_uses(i, |v| blocked[v.0 as usize] = true);
                }
            }
        }
        regalloc::term_uses(&b.term, &mut uses);
        for v in &uses { blocked[v.0 as usize] = true; }
    }
    let mut seen = vec![false; n];
    let mut group = Vec::new();
    let mut changed = false;
    for seed in seeds {
        if seen[seed.0 as usize] { continue; }
        seen[seed.0 as usize] = true;
        group.clear();
        group.push(seed);
        let mut at = 0;
        let mut safe = true;
        let mut reduced = false;
        while at < group.len() {
            let v = group[at].0 as usize;
            at += 1;
            safe &= !blocked[v] && f.vregs[v] == Cls::V128;
            reduced |= horizontal[v];
            for &next in &edges[v] {
                if !std::mem::replace(&mut seen[next.0 as usize], true) {
                    group.push(next);
                }
            }
        }
        if safe && reduced {
            for v in &group { f.vregs[v.0 as usize] = Cls::V256; }
            changed = true;
        }
    }
    if changed {
        for i in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
            if let Inst::VX(op @ VX::PairAddLongU(VW::S), d, ..) = i {
                if f.vregs[d.0 as usize] == Cls::V256 { *op = VX::WidenLoU(VW::S); }
            }
        }
    }
    changed
}

/// The lanes of a masked access of vector `v` with lane width `w` (as many mask bits as it reads)
fn mask_lanes(f: &Func, v: VReg, w: VW) -> u32 {
    crate::passes::vec_bytes(&f.vregs, v) as u32 * 8 / w.bits()
}

/// EVEX.L'L of a vector class: 0 = xmm, 1 = ymm, 2 = zmm
fn evex_vl(c: Cls) -> u8 {
    match c {
        Cls::V512 => 2,
        Cls::V256 => 1,
        _ => 0,
    }
}

/// Instructions whose emission leaves opmask k1 as it is (`Gen::k1_mask`): the masked moves and
/// the vector, integer and move forms a masked loop tail is made of (no call, no runtime helper)
fn keeps_k1(i: &Inst) -> bool {
    matches!(i, Inst::VMaskLoad(..) | Inst::VMaskStore(..) | Inst::VX(..) | Inst::VX3(..) | Inst::VFma(..) | Inst::VSel(..) | Inst::VSplat(..)
        | Inst::VConst(..) | Inst::VLoad(..) | Inst::VStore(..) | Inst::VLoadX(..) | Inst::VStoreX(..) | Inst::VExtract(..) | Inst::VInsert(..)
        | Inst::VShuffle(..) | Inst::VAny(..) | Inst::Mov(..) | Inst::Iconst(..) | Inst::IBinI(..) | Inst::Load(..) | Inst::Store(..)
        | Inst::LoadX(..) | Inst::StoreX(..) | Inst::SlotAddr(..))
}

/// An instruction on 256-bit vectors (its result or stored value is a V256, or a half of one).
fn y_inst(f: &Func, i: &Inst) -> bool {
    let y = |v: &VReg| f.vregs[v.0 as usize] == Cls::V256;
    match i {
        Inst::VX(VX::Half(_), ..) => true,
        Inst::VX(VX::AddAcross(VW::D), _, a, _) => y(a),
        Inst::VX(_, d, ..) | Inst::VLoad(d, ..) | Inst::VFma(_, _, _, _, d, ..) | Inst::VSplat(d, _) | Inst::VConst(d, _) | Inst::Mov(d, _) | Inst::VSel(d, ..) => y(d),
        Inst::VStore(_, _, v) | Inst::VAny(_, v) => y(v),
        _ => false,
    }
}

/// An instruction on 512-bit vectors (`Gen::z`): its result, stored value or the operand of a
/// `Half` is a V512.
fn z_inst(f: &Func, i: &Inst) -> bool {
    let z = |v: &VReg| f.vregs[v.0 as usize] == Cls::V512;
    match i {
        Inst::VX(VX::Half(_), _, a, _) => z(a),
        Inst::VX(_, d, ..) | Inst::VLoad(d, ..) | Inst::VLoadX(d, ..) | Inst::VFma(_, _, _, _, d, ..) | Inst::VSplat(d, _) | Inst::VConst(d, _) | Inst::Mov(d, _)
        | Inst::VSel(d, ..) => z(d),
        Inst::VStore(_, _, v) | Inst::VStoreX(_, _, _, _, v) => z(v),
        _ => false,
    }
}

/// Whether `Gen::z` (or the masked moves) emits `i`, which reads or writes a V512, for a CPU with
/// `cpu`'s extensions.
fn z_native(cpu: &relax_session::options::CpuFeatures, f: &Func, i: &Inst) -> bool {
    let z = |v: VReg| f.vregs[v.0 as usize] == Cls::V512;
    match *i {
        Inst::VMaskLoad(v, _, _, w, _) | Inst::VMaskStore(_, _, v, w, _) => z(v) && (cpu.avx512bw || matches!(w, VW::S | VW::D)),
        Inst::VX(op @ VX::Half(_), _, a, _) => z(a) && crate::pair256::op512(cpu, op),
        Inst::VX(op, d, ..) => z(d) && crate::pair256::op512(cpu, op),
        _ => z_inst(f, i),
    }
}

/// Whether the 512-bit values of `f` stay whole (zmm, `Gen::z`), else `legal::split_v512` makes
/// them 256-bit halves: AVX-512 (and AVX2, for the halves `Half` / `Join` read and write) off the
/// kernel target, and an EVEX.512 form of every instruction on one (`z_native`).
fn v512_native(options: &relax_session::Options, f: &Func) -> bool {
    let z = |v: VReg| f.vregs[v.0 as usize] == Cls::V512;
    options.cpu.avx512 && options.cpu.avx2 && options.target != "x86_64-unknown-none" && f.blocks.iter().flat_map(|b| &b.insts).all(|i| {
        let mut wide = false;
        regalloc::for_defs(i, |d| wide |= z(d));
        regalloc::for_uses(i, |u| wide |= z(u));
        !wide || z_native(&options.cpu, f, i)
    })
}

/// The EVEX.512 three-operand form of a lane-wise op (`Gen::z`; every binary op
/// `pair256::op512` names): (pp, map, EVEX.W, opcode, operands swapped, AVX512BW: a byte or word
/// lane op). The `y_form` opcodes; EVEX.W1 for the qword and double forms, the bitwise ops as
/// their dword forms (the float ones need AVX512DQ).
fn z_form(op: VX) -> Option<(u8, u8, bool, u8, bool, bool)> {
    use VW::*;
    let small = |w: VW| matches!(w, B | H);
    Some(match op {
        VX::FAdd(_, NanBits::Neon) | VX::FSub(_, NanBits::Neon) | VX::FMul(_, NanBits::Neon) | VX::FDiv(_, NanBits::Neon) => return None,
        VX::Add(w) | VX::Sub(w) | VX::ShlV(w) | VX::ShrUV(w) => {
            let (pp, map, _, opc, swap) = y_form(op)?;
            (pp, map, w == D, opc, swap, small(w))
        }
        VX::MulLo(w @ (H | S)) | VX::MinS(w @ (B | H | S)) | VX::MaxS(w @ (B | H | S)) | VX::MinU(w @ (B | H | S)) | VX::MaxU(w @ (B | H | S)) => {
            let (pp, map, _, opc, swap) = y_form(op)?;
            (pp, map, false, opc, swap, small(w))
        }
        VX::AddSatU(B | H) | VX::SubSatU(B | H) | VX::AddSatS(B | H) | VX::SubSatS(B | H) | VX::AvgU(B | H) | VX::ShrSV(S) => {
            let (pp, map, _, opc, swap) = y_form(op)?;
            (pp, map, false, opc, swap, op != VX::ShrSV(S))
        }
        VX::FAdd(w @ (S | D), _) | VX::FSub(w @ (S | D), _) | VX::FMul(w @ (S | D), _) | VX::FDiv(w @ (S | D), _) | VX::FMinLt(w @ (S | D)) | VX::FMaxGt(w @ (S | D)) => {
            let (pp, map, _, opc, swap) = y_form(op)?;
            (pp, map, w == D, opc, swap, false)
        }
        VX::And => (1, 1, false, 0xdb, false, false),
        VX::Or => (1, 1, false, 0xeb, false, false),
        VX::Xor => (1, 1, false, 0xef, false, false),
        // a & !b = andn(b, a)
        VX::AndNot => (1, 1, false, 0xdf, true, false),
        _ => return None,
    })
}

/// An instruction that may leave the upper ymm state dirty (ymm_flow): a 256- or 512-bit one, an
/// AVX2 block copy (32-byte moves), or any that defines or reads a 256- or 512-bit value (its
/// loads, stores, selects, widenings and spills; ymm16..31 included). Calls and `asm!` blocks are
/// ymm_transfer's.
fn inst_dirties_ymm(f: &Func, i: &Inst, avx2: bool) -> bool {
    if y_inst(f, i) || z_inst(f, i) || (avx2 && matches!(i, Inst::Copy(_, _, 32..=512))) {
        return true;
    }
    let wide = |v: VReg| matches!(f.vregs[v.0 as usize], Cls::V256 | Cls::V512);
    let mut dirty = false;
    regalloc::for_defs(i, |d| dirty |= wide(d));
    regalloc::for_uses(i, |u| dirty |= wide(u));
    dirty
}

/// Whether the emitter encodes `op` (the legaliser expands the lane-wise ops it does not).
pub fn vx_native(options: &relax_session::Options, op: VX) -> bool {
    use VW::*;
    let avx2 = options.cpu.avx2;
    match op {
        VX::Add(_) | VX::Sub(_) | VX::CmpEq(_) | VX::CmpGtS(_) | VX::And | VX::Or | VX::Xor | VX::AndNot => true,
        VX::MulLo(w) => w != B,
        VX::MinS(_) | VX::MaxS(_) | VX::MinU(_) | VX::MaxU(_) | VX::Abs(_) | VX::Neg(_) | VX::ICmp(..) | VX::UCmp(..) => true,
        VX::AddSatU(w) | VX::SubSatU(w) | VX::AddSatS(w) | VX::SubSatS(w) | VX::AvgU(w) => matches!(w, B | H),
        VX::ShlI(..) | VX::ShrUI(..) | VX::ShrSI(..) => true,
        VX::ShlV(w) | VX::ShrUV(w) => matches!(w, S | D) && avx2,
        VX::ShrSV(w) => w == S && avx2,
        VX::FAdd(w, n) | VX::FSub(w, n) | VX::FMul(w, n) | VX::FDiv(w, n) | VX::FSqrt(w, n) => w == S || (w == D && n != NanBits::Neon),
        VX::FMinLt(w) | VX::FMaxGt(w) | VX::FMinNum(w) | VX::FMaxNum(w) | VX::FCmp(_, w) => matches!(w, S | D),
        VX::FMinNeon(w) | VX::FMaxNeon(w) => w == S,
        VX::FNeg(w) | VX::FAbs(w) | VX::FRound(w, _) => matches!(w, S | D),
        VX::FToI(w) | VX::IToF(w) => w == S,
        VX::Narrow(w) => w != B,
        VX::FCvtNarrow | VX::FCvtLo | VX::MoveMask(_) => true,
        // (no AVX-VNNI form here: legal.rs's widen / pmaddwd sequence)
        VX::SDot | VX::UDot => false,
        _ => true,
    }
}

/// Does this CPU (and the environment: RELAX_NO_AVX) allow VEX-encoded AVX instructions?
pub fn host_avx(options: &relax_session::Options) -> bool {
    options.cpu.avx
}

/// popcnt / lzcnt / tzcnt available (x86-64-v3 has all three; older CPUs get the
/// shift/mask expansions).
pub fn host_bits(options: &relax_session::Options) -> (bool, bool, bool) {
    (options.cpu.popcnt, options.cpu.lzcnt, options.cpu.bmi1)
}

pub fn compile(options: &relax_session::Options, f: &Func, env: &Env) -> Result<Compiled, String> {
    compile_freq(options, f, env, None)
}

/// Emit one optimized SysV64 object, including when cross-compiling. Symbolic
/// addresses must be RIR symbols, never process pointers in integer constants
/// or raw assembly. Resolve every rel32 statically. Far calls need an in-range
/// PC-relative stub backed by a GOT cell (the JIT's absolute veneer is invalid).
pub fn compile_hosted_pic(options: &relax_session::Options, f: &Func, pic: PicOptions<'_>, freq: Option<&[f32]>) -> Result<PicObject, String> {
    if options.no_codegen || options.target == "x86_64-unknown-none" {
        return Err(format!("{} requires hosted x64 code generation", f.name));
    }
    f.verify()?;
    // Bypass the baseline streaming JIT and its slot/absolute-pool conventions.
    let env = Env { near: true, ..Env::standalone(true) };
    let (mut code_len, mut code_align) = (0, 1);
    let body = compile_freq_with(options, f, &env, freq, Dispatch::Legacy, Some(pic), |g, mode| {
        g.emit_passes(options, mode);
        code_len = g.a.pos();
        code_align = g.code_align;
    })?;
    if !body.part_calls.is_empty() {
        return Err(format!("{} has an unresolved outlined call", f.name));
    }
    for r in &body.relocs {
        if !matches!(r.kind, RelocKind::X64Branch32 | RelocKind::X64Rel32 | RelocKind::Note) {
            return Err(format!("{}: invalid hosted PIC relocation {r:?}", f.name));
        }
    }
    Ok(PicObject { body, code_len, code_align })
}

/// Normalize host C signatures for cross-compilation and make TLS accessor
/// calls visible to register allocation, frame layout and unwind generation.
fn prepare_hosted_pic<'a>(f: &'a Func, pic: PicOptions<'_>) -> Result<std::borrow::Cow<'a, Func>, String> {
    let mut cur = std::borrow::Cow::Borrowed(f);
    let sysv = |sig: &mut CSig| {
        if !matches!(sig.conv, CConv::Host | CConv::SysV64) {
            return Err(format!("{}: {:?} is not a hosted SysV64 convention", f.name, sig.conv));
        }
        sig.conv = CConv::SysV64;
        Ok(())
    };
    if f.cabi.as_ref().is_some_and(|s| s.conv != CConv::SysV64) {
        sysv(cur.to_mut().cabi.as_mut().unwrap())?;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut rewrite = false;
        for inst in &b.insts {
            match inst {
                Inst::Call(Callee::CHost(_, sig) | Callee::CFn(_, sig) | Callee::CIndirect(_, sig), ..) => rewrite |= sig.conv != CConv::SysV64,
                Inst::TlsAddr(..) | Inst::TlsStatic(..) => rewrite = true,
                Inst::Addr(_, s) => rewrite |= s.off != 0 && pic.got_cell(*s).is_some(),
                Inst::Coverage { .. } => return Err(format!("{}: process-local coverage address in hosted PIC", f.name)),
                Inst::Call(Callee::Asm(asm), ..) => {
                    for &(at, kind, s) in &asm.fixups {
                        // Hand-written memory operands must explicitly name the
                        // cell. Changing their opcode or indirection is unsound.
                        let valid = match kind {
                            crate::asm::FixKind::X64Branch32 => true,
                            crate::asm::FixKind::X64Rel32 { .. } => pic.got_cell(s).is_none(),
                            _ => false,
                        };
                        if !valid || u64::from(at) + 4 > asm.code.len() as u64 {
                            return Err(format!("{}: invalid hosted PIC asm fixup {kind:?} at {at}", f.name));
                        }
                    }
                }
                _ => {}
            }
        }
        if !rewrite { continue; }
        let g = cur.to_mut();
        let mut insts = Vec::with_capacity(b.insts.len());
        let mut pos = Vec::with_capacity(b.pos.len());
        for (k, mut inst) in std::mem::take(&mut g.blocks[bi].insts).into_iter().enumerate() {
            match &mut inst {
                Inst::Call(Callee::CHost(_, sig) | Callee::CFn(_, sig) | Callee::CIndirect(_, sig), ..) => sysv(sig)?,
                Inst::TlsAddr(d, s) | Inst::TlsStatic(d, s) => {
                    let accessor = pic.tls_accessor.ok_or_else(|| format!("{} requires a hosted TLS accessor", f.name))?;
                    g.used_features |= IrFeature::TlsAccess.bit();
                    let desc = g.vreg(Cls::I);
                    insts.push(Inst::Addr(desc, Sym::new(s.id)));
                    let base = if s.off == 0 { *d } else { g.vreg(Cls::I) };
                    let call = Inst::Call(Callee::Host(accessor), vec![desc], vec![base]);
                    if s.off == 0 {
                        inst = call;
                    } else {
                        insts.push(call);
                        inst = Inst::IBinI(IOp::Add, U64, *d, base, s.off);
                    }
                }
                // Addends apply to the imported pointer after the load.
                Inst::Addr(d, s) if s.off != 0 && pic.got_cell(*s).is_some() => {
                    let base = g.vreg(Cls::I);
                    insts.push(Inst::Addr(base, Sym::new(s.id)));
                    inst = Inst::IBinI(IOp::Add, U64, *d, base, s.off);
                }
                _ => {}
            }
            insts.push(inst);
            if let Some(&p) = b.pos.get(k) { pos.resize(insts.len(), p); }
        }
        g.blocks[bi].insts = insts;
        g.blocks[bi].pos = pos;
    }
    Ok(cur)
}

/// `compile` with measured block frequencies of `f` (0..=1 of its hottest block, per block), which
/// the register allocator weighs uses by instead of loop depth.
/// Immediates the x64 emitter encodes: imm32 (sign-extended) for ALU ops, imul and compares,
/// any shift count (masked like the register form).
fn imm_fits(i: &Inst) -> bool {
    let imm32 = |v: i64| (i32::MIN as i64..=i32::MAX as i64).contains(&v);
    match *i {
        Inst::ICmpI(_, _, _, _, v) => imm32(v),
        Inst::IBinI(op, it, _, _, v) => match op {
            IOp::Shl | IOp::Shr | IOp::Rotl => true,
            // u32 takes the 32-bit forms: the immediate is the constant's bit pattern (a mask
            // with bit 31 set, 0x8000_0000, is one instruction, not a constant register)
            IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor if it == U32 => (i32::MIN as i64..=u32::MAX as i64).contains(&v),
            IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor => imm32(v),
            _ => false,
        },
        _ => true,
    }
}

pub fn compile_freq(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>) -> Result<Compiled, String> {
    compile_dispatch(options, f, env, freq, Dispatch::Legacy)
}

/// `compile_freq` for slot code under `dispatch`; `Dispatch::Legacy` is `compile_freq`.
pub fn compile_dispatch(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, dispatch: Dispatch) -> Result<Compiled, String> {
    // a baseline body: the Tier-1.5 streaming emitter (fast_emit_x64.rs) unless it declines
    if f.baseline && !crate::stats::opt_off(options, "-fastbase") {
        if let Some(c) = fast_emit::try_compile(options, f, env, dispatch) {
            return Ok(c);
        }
    }
    compile_freq_with(options, f, env, freq, dispatch, None, |g, mode| g.emit_passes(options, mode))
}

/// Emit an unlinked, optimized body for native Linux. The receiver supplies
/// the fs displacement, slow path and symbol values at link time.
pub fn compile_linux_cache(options: &relax_session::Options, f: &Func, classes: &[u8], freq: Option<&[f32]>) -> Result<Compiled, String> {
    if f.baseline || f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
        Inst::Addr(_, s) if s.id as usize >= classes.len()))
    {
        return Err(format!("{} needs optimized IR and complete address classes", f.name));
    }
    // SymClass::of only indexes Addr symbols. Their IDs were checked above,
    // and classes stays live through register allocation and emission.
    let sym_class = if classes.is_empty() { 0 } else { classes.as_ptr() as u64 };
    let env = Env { near: true, sym_class, ..Env::standalone(true) };
    compile_freq_with(options, f, &env, freq, Dispatch::Legacy, None, |g, mode| {
        g.tls_two_load = false;
        g.emit_passes(options, mode)
    })
}

fn compile_freq_with(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, dispatch: Dispatch, pic: Option<PicOptions<'_>>, emit: impl FnOnce(&mut Gen<'_>, BranchMode)) -> Result<Compiled, String> {
    compile_isa_with(options, f, env, freq, dispatch, pic, emit).map(|(c, _)| c)
}

/// The extensions in `used` (`Asm::isa`) that `allowed` does not have: code that would fault on a
/// CPU with only those.
pub fn isa_excess(allowed: &relax_session::options::CpuFeatures, used: &relax_session::options::CpuFeatures) -> Vec<&'static str> {
    let (u, a) = (used, allowed);
    [(u.avx, a.avx, "avx"), (u.avx2, a.avx2, "avx2"), (u.fma, a.fma, "fma"), (u.avx512, a.avx512, "avx512"), (u.avx512bw, a.avx512bw, "avx512bw"),
        (u.avx512dq, a.avx512dq, "avx512dq"), (u.bmi1, a.bmi1, "bmi1"), (u.bmi2, a.bmi2, "bmi2"), (u.popcnt, a.popcnt, "popcnt"),
        (u.lzcnt, a.lzcnt, "lzcnt"), (u.movbe, a.movbe, "movbe")]
        .into_iter().filter(|x| x.0 && !x.1).map(|x| x.2).collect()
}

/// `compile_freq_with`, and the instruction-set extensions the code uses (`Asm::isa`; inline
/// `asm!` bytes are the program's own). Where passes are verified, a use beyond what
/// `options.cpu` allows fails the build (`isa_excess`); a fused multiply-add is one instruction
/// on any CPU (its producers check that the CPU fuses: `fma_native`, `hardware_fma`).
fn compile_isa_with(options: &relax_session::Options, f: &Func, env: &Env, freq: Option<&[f32]>, dispatch: Dispatch, pic: Option<PicOptions<'_>>, emit: impl FnOnce(&mut Gen<'_>, BranchMode)) -> Result<(Compiled, relax_session::options::CpuFeatures), String> {
    // Single Cow<'_, Func> across all backend pre-RA rewrites: at most one Func clone across the
    // whole pipeline and old copies are dropped immediately rather than held live on the stack.
    let mut cur = if let Some(pic) = pic {
        prepare_hosted_pic(f, pic)?
    } else {
        match crate::passes::lower_coverage(f) {
            Some(g) => std::borrow::Cow::Owned(g),
            None => std::borrow::Cow::Borrowed(f),
        }
    };
    let _warm = crate::probe::backend(&cur.name);
    let _cost_codegen = crate::probe::phase(5);
    crate::probe::size(&cur);
    // the vectoriser's 512-bit values (AVX-512) on a CPU or target without them, or with an op
    // Gen::z has no EVEX.512 form of: their 256-bit halves (before the masked accesses are lowered,
    // which takes 128- and 256-bit ones)
    if cur.vregs.contains(&Cls::V512) && !v512_native(options, &cur) {
        crate::legal::split_v512(cur.to_mut());
    }
    // masked vector accesses without their AVX-512 opmask forms: per-lane code (new blocks, whose
    // frequencies are their blocks')
    let native_vmask = |w| crate::legal::vmask_native(options, w);
    let mut vmask_freq: Option<Vec<f32>> = None;
    if crate::legal::lowers_vmask(&cur, &native_vmask) {
        let origin = crate::legal::lower_vmask(cur.to_mut(), &native_vmask).expect("a masked access to lower");
        vmask_freq = freq.map(|fr| origin.iter().map(|&b| fr.get(b as usize).copied().unwrap_or(0.0)).collect());
    }
    let freq = vmask_freq.as_deref().or(freq);
    // the vectoriser's 256-bit values (AVX2) on a CPU or target without them: their halves (the
    // 512-bit ones' halves too)
    if cur.vregs.contains(&Cls::V256) && !(options.cpu.avx2 && options.target != "x86_64-unknown-none") {
        crate::legal::split_v256(cur.to_mut());
    }
    if cur.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::IBit(..)))) {
        let (pc, lz, tz) = host_bits(options);
        let baseline_none = options.target == "x86_64-unknown-none";
        let before = crate::verify_sem::verify_sem_on().then(|| cur.clone().into_owned());
        crate::bitops::expand_bit_ops(cur.to_mut(), &|o| match o {
            BitOp::Popcnt => pc,
            BitOp::Clz => lz || baseline_none,
            BitOp::Ctz => tz || baseline_none,
            BitOp::Bswap => true,
            BitOp::Rev => false,
        });
        if let Some(b) = before { crate::verify_sem::verify_sem_pass("expand_bit_ops", &b, &cur); }
    }
    // negated fused multiply-add operands as explicit negations, except the x86 forms (NaN signs,
    // see legal.rs)
    if crate::legal::has_fma_negations(&cur, true) {
        crate::legal::expand_fma_negations(cur.to_mut(), true);
    }
    // vector ops without an instruction sequence here: per-lane scalar code
    // (RELAX_OPT=-vxnative: every expandable op, the legaliser's reference meaning)
    let all = crate::stats::opt_off(options, "-vxnative");
    let native = |op| !all && vx_native(options, op);
    if crate::legal::needed(&cur, &native, !all) {
        crate::legal::legalize(cur.to_mut(), &native, !all);
    }
    // 256-bit vectors from pairs of 128-bit halves (AVX, optimised tiers)
    let thorough = env.opt_regs || cur.full;
    if host_avx(options) && thorough && cur.vregs.contains(&Cls::V128) && !crate::stats::opt_off(options, "-pair256") {
        let caps = crate::pair256::Caps { avx2: options.cpu.avx2, fma: options.cpu.fma, ints: options.cpu.avx2 };
        if let std::borrow::Cow::Owned(ref mut g) = cur {
            let before = crate::verify_sem::verify_sem_on().then(|| g.clone());
            let _ = options.cpu.avx2 && widen_sum_reductions(g);
            let _ = crate::pair256::pair256(g, caps);
            if let Some(b) = before { crate::verify_sem::verify_sem_pass("pair256", &b, g); }
        } else {
            let mut g = cur.clone().into_owned();
            let widened = options.cpu.avx2 && widen_sum_reductions(&mut g);
            if crate::pair256::pair256(&mut g, caps) || widened {
                crate::verify_sem::verify_sem_pass("pair256", &cur, &g);
                cur = std::borrow::Cow::Owned(g);
            }
        }
    }
    let none_kernel = options.target == "x86_64-unknown-none";
    // chains of compares of one value against constants: jump tables, bit tests, binary search
    // (on x86_64-unknown-none, disable jump tables so .text holds pure instructions while keeping binary search + bit tests)
    let mut freq_owned: Option<Vec<f32>> = None;
    let min_table = if none_kernel { usize::MAX } else { crate::switch::MIN_TABLE_CLUSTERS };
    if let Some((g, origin)) = crate::switch::lower_switches(options, &cur, min_table) {
        cur = std::borrow::Cow::Owned(g);
        if let Some(fr) = freq {
            freq_owned = Some(origin.iter().map(|b| fr.get(*b as usize).copied().unwrap_or(0.0)).collect());
        }
    }
    let mode = regalloc::allocation_mode(&cur, thorough, dispatch == Dispatch::Immutable);
    let thorough = thorough && mode != regalloc::Mode::Linear;
    // never-run blocks behind the hot ones (the switch lowering's re-layout is by shape)
    let mut was_sunk = false;
    if thorough {
        let cur_freq = freq_owned.as_deref().or(freq);
        if let Some((g, fr)) = regalloc::sink_cold_blocks(options, &cur, cur_freq) {
            cur = std::borrow::Cow::Owned(g);
            freq_owned = fr;
            was_sunk = true;
        } else {
            was_sunk = cold_already_sunk(options, &cur);
        }
    }
    let freq = freq_owned.as_deref().or(freq);
    if thorough {
        // constants used in loops defined once at the entry (the allocator keeps them in registers
        // or recomputes them); constant operands that fit an imm32 become immediates
        // (hot code only: the rewrite copies the function, +15% back-end time at O1)
        regalloc::hoist_loop_consts_cow(&mut cur, &imm_fits, false, false, None);
        // selects on one compare next to each other (the cmovs share its flags)
        regalloc::pair_selects_cow(&mut cur);
        // counter steps after the last read of the old value (no copy per iteration)
        regalloc::sink_increments_cow(options, &mut cur);
        // branches and selects on their compares' flags (cmp + jcc, cmp + cmov)
        regalloc::compares_into_readers_cow(options, &mut cur, x64_sel_ok);
        // overflow checks on the op's own flag (mov; add / sub / imul; jo)
        regalloc::overflows_into_branches_cow(options, &mut cur, true);
        // a carry read only by an add: next to it, for `adc`
        regalloc::sink_carries_cow(options, &mut cur);
        // a slot's address + k read as a base: off the frame, whoever else holds the address
        regalloc::own_slot_bases_cow(options, &mut cur);
        if avx_f64vec(options) {
            regalloc::sink_bit_moves_cow(options, &mut cur);
        }
    }
    // the backend-internal rewrites above run after the last pipeline verify
    cur.verify_after("x64 backend rewrites (legalize/pair256/switch/hoist/sink)")?;
    let cfg = RegConfig { sym_class: env.sym_class, ..reg_config_for_func(options, &cur) };
    let _cost_ra = crate::probe::phase(9);
    let t_ra = crate::stats::pass_clock();
    let (split, mut al, split_freq) = regalloc::allocate_mode(options, &cur, &cfg, mode, freq);
    let memconst = !none_kernel && host_avx(options) && !crate::stats::opt_off(options, "-xpool");
    if memconst {
        // A pool operand needs no register. Don't preload a rematerialized literal
        // into an otherwise unused window before its arithmetic readers.
        al.windows.retain(|&(v, ..)| !matches!(al.remat[v as usize], Remat::FConst(..)));
    }
    let split_happened = split.is_some();
    if let Some(g) = split {
        cur = std::borrow::Cow::Owned(g);
    }
    let f = &*cur;
    // the loop split's made blocks have frequencies too: its loop heads are aligned as any other's
    // (RELAX_OPT=-splitfreq: a split function gets none, its heads no padding; A/B)
    let freq = if !split_happened { freq } else if crate::stats::opt_off(options, "-splitfreq") { None } else { split_freq.as_deref() };
    if split_happened {
        f.verify_after("split_loops")?;
    }
    crate::remark::note_spills(f, &al);
    crate::stats::pass_time(11, t_ra);
    drop(_cost_ra);
    let alloc_sig = regalloc::alloc_sig(&al);
    regalloc::trace_alloc(f, &al);
    // the allocation checker (RELAX_OPT=+checkra; gates, fuzzer): a finding fails the compile
    if regalloc::check_on(options) {
        regalloc::check_or_fail(options, f, &cfg, &al, env.opt_regs || f.full)?;
    }
    let _cost_emit = crate::probe::phase(10);
    let t_emit = crate::stats::pass_clock();
    let (win, win_start) = al.window_maps();
    let has_vec = f.vregs.iter().any(|c| c.is_vec());
    let mut has_switch = false;
    let mut has_cast = false;
    let mut has_fconst = false;
    let mut has_fminmax = false;
    for b in &f.blocks {
        has_switch |= matches!(b.term, Term::Switch(..));
        if !has_cast || !has_fconst || !has_fminmax {
            for i in &b.insts {
                match i {
                    Inst::Conv(Conv::IntToInt(_), ..) => has_cast = true,
                    Inst::Fconst(..) => has_fconst = true,
                    Inst::FBin(FOp::Min | FOp::Max, ..) => has_fminmax = true,
                    _ => {}
                }
                if has_cast && has_fconst && has_fminmax {
                    break;
                }
            }
        }
        if has_switch && has_cast && has_fconst && has_fminmax {
            break;
        }
    }
    let sc = EmitScratch::take();
    let mut g = Gen {
        b_spare: sc.b_spare,
        lane_moves: !none_kernel && avx_f64vec(options) && !crate::stats::opt_off(options, "-lanemov"),
        a: Asm { b: sc.b, used_features: f.used_features, ..Default::default() },
        f,
        al,
        saved: 0,
        slot_off: sc.slot_off,
        slot_cell: sc.slot_cell,
        realign: Vec::new(),
        slot_pos: sc.slot_pos,
        block_pos: sc.block_pos,
        branch_sites: None,
        sites_spare: sc.sites,
        fixups: sc.fixups,
        pc_map: sc.pc_map,
        rir_map: Vec::new(),
        rir_map_on: RIR_MAP.load(std::sync::atomic::Ordering::Relaxed),
        last_alu: None,
        cur_pos: 0,
        fpool: sc.fpool,
        f32_pool: Vec::new(),
        pic,
        code_align: 1,
        next_block: sc.next_block,
        thru: sc.thru,
        frame: 0,
        frameless: false,
        tail: Vec::new(),
        text_len: 0,
        mem_const: None,
        mem_load: None,
        test_fuse: None,
        bt_fuse: None,
        load_fuse: None,
        load_cmp: None,
        fload_cmp: None,
        depth: Vec::new(),
        jt_fix: Vec::new(),
        last_spill: None,
        r11_base: None,
        win,
        win_start,
        low_only: crate::passes::low_bits_only(options, f),
        zero_above: Vec::new(),
        switch_in_range: Vec::new(),
        non_nan_fconst: if !has_fconst || !has_fminmax {
            Vec::new()
        } else {
            let mut states = vec![0u8; f.vregs.len()];
            for p in &f.params {
                states[p.0 as usize] = 3;
            }
            for b in &f.blocks {
                for i in &b.insts {
                    if let Inst::Fconst(d, bits, wide) = *i {
                        let non_nan = if wide { !f64::from_bits(bits).is_nan() } else { !f32::from_bits(bits as u32).is_nan() };
                        let state = &mut states[d.0 as usize];
                        *state = match (*state, non_nan, wide) {
                            (0, true, false) => 1,
                            (0, true, true) => 2,
                            _ => 3,
                        };
                    } else {
                        crate::regalloc::for_defs(i, |d| states[d.0 as usize] = 3);
                    }
                }
            }
            states
        },
        memconst,
        avx: !none_kernel && host_avx(options),
        none_kernel,
        byte_masks: if has_vec { crate::bitops::vector_byte_masks(f) } else { Vec::new() },
        sel_cmp: None,
        sel_flags: None,
        sel_gap: false,
        carry: None,
        sunk: was_sunk,
        movbe: None,
        mul_low: false,
        keep_low: false,
        movbe_shifted: None,
        ovf_op: None,
        ovf_form: false,
        ovf_flags: None,
        vpool: sc.vpool,
        apool: sc.apool,
        asm_veneers: Vec::new(),
        sym_class: env.sym_class,
        near: env.near,
        slot_form: dispatch.slot_site(env.near || none_kernel),
        bypass: env.slots.wrapped() && (f.full || f.blocks.first().is_some_and(|b| b.count > 0.0)) && !crate::stats::opt_off(options, "-bypass"),
        bypass_here: false,
        dom_slot: 0,
        dom_read: Vec::new(),
        dom_reg: None,
        tls_two_load: TLS_TWO_LOAD,
        tls_cold: Vec::new(),
        relocs: sc.relocs,
        part_calls: Vec::new(),
        cplan: None,
        cbuf: Vec::new(),
        cret_buf: 0,
        win_saves: 0,
        cret_ptr: 0,
        stage: 0,
        last_call_ret: 0,
        ymm: !none_kernel && (f.vregs.contains(&Cls::V256) || f.vregs.contains(&Cls::V512) || (host_avx(options) && options.cpu.avx2 && f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Copy(_, _, 32..=512)))))),
        ymm_exact: false,
        ymm_in_dirty: Vec::new(),
        ymm_clear_end: Vec::new(),
        ymm_dirty: false,
        k1_mask: None,
        pads: Vec::new(),
        unwind_tab: Vec::new(),
        var_calls: Vec::new(),
        staged: Vec::new(),
        fwd_at: Vec::new(),
        fwd_hint: None,
        fixups8: Vec::new(),
        short_miss: false,
        align_loops: pic.is_none_or(|p| p.align_loops) && env.opt_regs && !crate::stats::opt_off(options, "-alignloops"),
        freq: freq.filter(|fr| fr.len() == f.blocks.len()),
        fwd_pads: Vec::new(),
        block_pads: Vec::new(),
        pads_n: 0,
        loop_fit: pic.is_none() && env.opt_regs && !crate::stats::opt_off(options, "-loopfit") && !crate::stats::opt_off(options, "-hotalign"),
        fit_len: Vec::new(),
        pad_room: Vec::new(),
    };
    if g.ymm { g.a.used_features |= IrFeature::SimdV256.bit(); }
    if g.sunk { g.a.used_features |= IrFeature::ColdSplit.bit(); }
    // read only at integer casts: a function without one needs no table
    if has_cast {
        g.zero_above = crate::passes::zero_above(options, g.f, &g.low_only);
    }
    if has_switch && !crate::stats::opt_off(options, "-swrange") {
        g.switch_in_range = crate::switch::switch_in_range(g.f);
    }
    let mode = if !env.opt_regs || crate::stats::opt_off(options, "-shortjmp") {
        BranchMode::Plain
    } else if crate::stats::opt_off(options, "-singlepass")
        || std::env::var_os("RELAX_X64_SINGLE_PASS").as_deref() == Some(std::ffi::OsStr::new("0")) {
        BranchMode::TwoPass
    } else {
        BranchMode::Compact
    };
    emit(&mut g, mode);
    // a copy between overlapping frame bytes is a bug of a pass or of the frame layout: a build
    // error where passes are verified (it is emitted in memmove order otherwise)
    if crate::rir::verify_passes_on() {
        if let Some(e) = crate::frame::overlapping_copy_at(g.f, &g.slot_pos) {
            return Err(format!("x64 frame layout: {}", e));
        }
    }
    // unwind info for the runtime's frame walk (rir::unwind_info_words), 4-byte aligned
    while g.a.b.len() % 4 != 0 {
        g.a.byte(0xcc);
    }
    let saved: Vec<u32> = g.al.used_callee_int.iter().map(|r| *r as u32).collect();
    let tab = std::mem::take(&mut g.unwind_tab);
    let staged = std::mem::take(&mut g.staged);
    for w in crate::rir::unwind_info_words(&saved, &tab, &staged, (g.saved + g.frame) as u32) {
        g.a.u32(w);
    }
    let frame = g.frame as u32;
    let text_len = g.text_len;
    crate::stats::pass_time(12, t_emit);
    crate::probe::code(g.a.b.len());
    // where the named locals are at each call (makepad inspect `locals`; side metadata)
    if !g.frameless && !g.f.dbg.is_empty() {
        let (saved, slot_off, slot_cell) = (g.saved, &g.slot_off, &g.slot_cell);
        let spill = |o: i32| -(saved + o);
        // (an over-aligned slot is where its cell points: no fixed home)
        let slot = |s: u32| (slot_cell[s as usize] == 0).then(|| -(saved + slot_off[s as usize]));
        let fr = crate::dbgloc::Frame { callee_int: &cfg.int_callee, callee_flt: &cfg.flt_callee, arg_regs: &[RDI, RSI, RDX, RCX, R8, R9], captured: &[RDI, RSI, RDX, RCX, R8, R9], call_writes: &[RAX, R10, R11], spill_fp: &spill, slot_fp: &slot };
        let vars = crate::dbgloc::build(g.f, &g.al, &fr, &g.var_calls);
        let e = crate::dbgloc::pc_entries(&vars, g.f.file);
        crate::dbgloc::note_stats(&g.pc_map, &e, vars.len());
        g.pc_map.extend(e);
    } else {
        crate::dbgloc::note_stats(&g.pc_map, &[], 0);
    }
    let isa = g.a.isa;
    if crate::rir::verify_passes_on() {
        let fused = g.f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::FMulAdd(..) | Inst::VFma(..)));
        let allowed = relax_session::options::CpuFeatures { avx: options.cpu.avx || fused, fma: options.cpu.fma || fused, ..options.cpu };
        let excess = isa_excess(&allowed, &isa);
        if !excess.is_empty() {
            return Err(format!("x64 code for {} uses {} beyond the CPU features it is built for", g.f.name, excess.join(", ")));
        }
    }
    // exact-sized copies out; the buffers go back to the thread (EmitScratch)
    let (code, pc_map, relocs) = (g.a.b.to_vec(), g.pc_map.to_vec(), g.relocs.to_vec());
    EmitScratch::give(&mut g);
    // (every encoder notes what it needs: the body records them, `Compiled::emitted_isa`)
    let used_features = g.a.used_features | crate::rir::isa_features(&isa);
    Ok((Compiled { used_features, code, pc_map, frame_size: frame, text_len, alloc_sig, relocs, part_calls: g.part_calls, rir_emitted: if g.rir_map_on { g.f.dump() } else { String::new() }, rir_map: g.rir_map }, isa))
}

/// `jmp target` through r11 (caller-saved, never an argument register): every argument
/// register (incl. al for variadic calls) and the stack arrive at `target` unchanged.
pub fn jump_to(target: u64) -> Vec<u8> {
    let mut a = Asm::default();
    a.mov_ri(R11, target as i64);
    a.jmp_r(R11);
    a.b
}

/// `rdi = arg; jmp target` (tail jump: [rsp] stays the JIT caller's return address).
pub fn jump_with_arg0(arg: u64, target: u64) -> Vec<u8> {
    let mut a = Asm::default();
    a.mov_ri(RDI, arg as i64);
    a.mov_ri(R11, target as i64);
    a.jmp_r(R11);
    a.b
}

/// This thread's thread-local block in r11, preserving every other register JIT code may hold:
/// the fast path `tls_addr` inlines (`tls_block_r11`), and when the cell is
/// still null `host() -> block`. `tls_addr` calls it after its own fast path found null; a
/// prologue that needs the domain base calls it directly. Entered with rsp = 8 mod 16.
pub fn tls_slow(host: u64, key: u64) -> Vec<u8> {
    const XMM: u32 = TLS_SLOW_FRAME - 7 * 8;
    let mut a = Asm::default();
    // mov r11, seg:[disp32]: modrm 00/011/100 + SIB 0x25 (no base, no index)
    a.b.extend_from_slice(&[TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25]);
    if TLS_TWO_LOAD {
        // Windows or Linux under Relax: r11 = seg:[signed high half]; null -> host; r11 = [r11 + key as u32]
        a.u32((key >> 32) as u32);
        a.test_rr(R11, R11);
        // jz +7 (past the load)
        a.b.extend_from_slice(&[0x74, 0x07]);
        // mov r11, [r11 + disp32]: modrm 10/011/011
        a.b.extend_from_slice(&[0x4d, 0x8b, 0x9b]);
        a.u32(key as u32);
    } else {
        a.u32(key as i64 as i32 as u32);
    }
    a.test_rr(R11, R11);
    // jz +1 (past the ret)
    a.b.extend_from_slice(&[0x74, 0x01]);
    a.ret();
    a.push(RBP);
    a.mov_rr(RBP, RSP);
    let regs = [RCX, RDX, RSI, RDI, R8, R9, R10];
    for r in regs {
        a.push(r);
    }
    // Full vector arguments survive the first entry mark, including the host allocation.
    a.sub_rsp(XMM);
    for x in 0..16u8 {
        a.sse_rm(0, 0x11, x, RSP, 16 * x as i32);
    }
    a.mov_ri(RAX, host as i64);
    a.call_r(RAX);
    a.mov_rr(R11, RAX);
    for x in 0..16u8 {
        a.sse_rm(0, 0x10, x, RSP, 16 * x as i32);
    }
    a.byte(0x48);
    a.byte(0x81);
    a.modrm_rr(0, RSP);
    a.u32(XMM);
    let mut i = regs.len();
    while i > 0 {
        i -= 1;
        a.pop(regs[i]);
    }
    a.pop(RBP);
    a.ret();
    a.b
}

/// `tls_slow`'s frame below its frame record at its host call (fp - sp there): seven saved
/// argument registers and the xmm0-15 area (frame walks step it from sp alone)
pub const TLS_SLOW_FRAME: u32 = 7 * 8 + 264;

/// Windows hang watchdog glue: the watching thread redirects a looping JIT thread here as if it
/// had called it from the interrupted pc ([rsp] = that pc, any stack alignment, every register
/// live). Saves flags, the 15 general registers and xmm0-15, calls `host(regs)` (Relax's
/// convention; regs = [r15, r14, .., rax, rflags, return pc], ascending) and, when it returns,
/// restores everything and returns to the interrupted pc. The host never returns when it
/// unwinds the call with a hang report.
pub fn hang_tramp(host: u64) -> Vec<u8> {
    let mut a = Asm::default();
    a.byte(0x9c); // pushfq
    let regs = [RAX, RCX, RDX, RBX, RBP, RSI, RDI, R8, R9, R10, R11, R12, R13, R14, R15];
    for r in regs {
        a.push(r);
    }
    a.mov_rr(RBP, RSP);
    // and rsp, -16
    a.b.extend_from_slice(&[0x48, 0x83, 0xe4, 0xf0]);
    a.sub_rsp(256);
    for x in 0..16u8 {
        a.sse_rm(0xf3, 0x7f, x, RSP, 16 * x as i32); // movdqu [rsp + 16x], xmm
    }
    a.mov_rr(RDI, RBP);
    a.mov_ri(RAX, host as i64);
    a.call_r(RAX);
    for x in 0..16u8 {
        a.sse_rm(0xf3, 0x6f, x, RSP, 16 * x as i32); // movdqu xmm, [rsp + 16x]
    }
    a.mov_rr(RSP, RBP);
    let mut i = regs.len();
    while i > 0 {
        i -= 1;
        a.pop(regs[i]);
    }
    a.byte(0x9d); // popfq
    a.ret();
    a.b
}

/// Windows TEB (x64): NT_TIB.Self, the TEB's own address
pub const WIN_TEB_SELF: u32 = 0x30;
/// Windows TEB (x64): TlsSlots[64], the TlsAlloc indexes 0..64
pub const WIN_TLS_SLOTS: u32 = 0x1480;
/// Windows TEB (x64): TlsExpansionSlots, a per-thread array of the 1024 indexes 64..1088
/// (allocated by the thread's first TlsSetValue of such an index; null before)
pub const WIN_TLS_EXPANSION: u32 = 0x1780;
/// TlsAlloc indexes beyond the direct slots (TLS_EXPANSION_SLOTS)
pub const WIN_TLS_EXPANSION_COUNT: u64 = 1024;

/// `Env::tls_key` on Windows for TlsAlloc index `index`: the gs-relative word the fast path
/// loads in the high half (the TEB's self pointer, or TlsExpansionSlots), the offset of the
/// index's word from it in the low half. None past the 1088 indexes Windows has.
pub fn win_tls_key(index: u64) -> Option<u64> {
    if index < 64 {
        Some((WIN_TEB_SELF as u64) << 32 | (WIN_TLS_SLOTS as u64 + 8 * index))
    } else if index < 64 + WIN_TLS_EXPANSION_COUNT {
        Some((WIN_TLS_EXPANSION as u64) << 32 | 8 * (index - 64))
    } else {
        None
    }
}

/// `tls_read(key) -> u64` (Relax's convention: key in rdi): the word the two-load fetch
/// (`TLS_TWO_LOAD`) reads for `key`, 0 when the segment word is null. A runtime checks its key with it.
pub fn tls2_reader() -> Vec<u8> {
    vec![
        0x48, 0x89, 0xf8, // mov rax, rdi
        0x48, 0xc1, 0xf8, 0x20, // sar rax, 32
        TLS_SEG, 0x48, 0x8b, 0x00, // mov rax, seg:[rax]
        0x48, 0x85, 0xc0, // test rax, rax
        0x74, 0x06, // jz ret
        0x89, 0xff, // mov edi, edi
        0x48, 0x8b, 0x04, 0x38, // mov rax, [rax + rdi]
        0xc3, // ret
    ]
}

/// `fs_base() -> u64`: the thread pointer (fs:0 holds it on x86-64 Linux).
pub fn fs_reader() -> Vec<u8> {
    // mov rax, fs:[0] ; ret
    vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc3]
}

/// The lazy-compile entry shared by all stubs: saves argument registers, calls
/// `compile_fn(slot, unit) -> code address`, restores them and jumps to the code.
/// On entry rax holds the slot index; `unit`, when given, is the second argument (the unit
/// whose stubs branch here, so a slot always names that unit's function, whichever unit the
/// calling thread entered).
pub fn lazy_entry(host_compile: u64, unit: Option<u64>) -> Vec<u8> {
    let mut a = Asm::default();
    a.push(RBP);
    a.mov_rr(RBP, RSP);
    // A 128-byte area saves rdi rsi rdx rcx r8 r9 and the low words of xmm0-7, 16-byte aligned.
    // A stub may be entered under Win64 on any x86-64 OS (`extern "win64"`, or Windows C
    // callbacks), for which xmm6-15 are callee-saved;
    // `host_compile` is a sysv64 fn and may clobber them, so they are kept here too (rsi / rdi,
    // also callee-saved for Win64, are among the argument registers saved above).
    let xsave = LAZY_ENTRY_FRAME - 128;
    a.sub_rsp(LAZY_ENTRY_FRAME);
    let regs = [RDI, RSI, RDX, RCX, R8, R9];
    for (i, r) in regs.iter().enumerate() {
        a.store64(RSP, 8 * i as i32, *r);
    }
    for x in 0..8u8 {
        a.storef(true, RSP, 48 + 8 * x as i32, x);
    }
    for k in 0..(xsave / 16) as u8 {
        // movups [rbp - 16 (k + 1)], xmm(6 + k)
        a.sse_rm(0, 0x11, 6 + k, RBP, -16 * (k as i32 + 1));
    }
    a.mov_rr(RDI, RAX);
    if let Some(unit) = unit {
        a.mov_ri(RSI, unit as i64);
    }
    a.mov_ri(R11, host_compile as i64);
    a.call_r(R11);
    a.mov_rr(R11, RAX);
    for (i, r) in regs.iter().enumerate() {
        a.load64(*r, RSP, 8 * i as i32);
    }
    for x in 0..8u8 {
        a.loadf(true, x, RSP, 48 + 8 * x as i32);
    }
    for k in 0..(xsave / 16) as u8 {
        a.sse_rm(0, 0x10, 6 + k, RBP, -16 * (k as i32 + 1));
    }
    a.mov_rr(RSP, RBP);
    a.pop(RBP);
    // jmp r11
    a.rex(false, 0, 0, R11, false);
    a.byte(0xff);
    a.modrm_rr(4, R11);
    a.b
}

/// `lazy_entry`'s frame below its frame record at its host call (fp - sp there): the 128-byte
/// argument area and the 160-byte xmm6-15 save (frame walks step it from sp alone)
pub const LAZY_ENTRY_FRAME: u32 = 128 + 160;

/// Per-slot thunk (the permanent address of a function, `THUNK_SIZE` bytes, 8-aligned;
/// `Dispatch::Legacy`): its head (`thunk_head`) is `jmp rel32` straight to the slot's code, or,
/// when that is out of reach or not known, to `+8`: `mov rax, table_word; jmp [rax]`. Built with
/// the head to `+8`.
pub fn thunk(slot_addr: u64) -> Vec<u8> {
    let mut a = Asm { b: Vec::with_capacity(THUNK_SIZE), ..Default::default() };
    a.u64(THUNK_HEAD_TABLE);
    a.mov_ri(RAX, slot_addr as i64);
    a.jmp_mem(RAX, 0);
    while a.b.len() < THUNK_SIZE {
        a.byte(0xcc);
    }
    a.b
}

/// Loader-only entry mark, followed by a jump through the replaceable body word. Slot ids
/// and TLS addresses belong to this process; none of these bytes are part of a cached body.
pub fn entry_thunk(id: u32, tls: u32, key: u64, slow: u64, body: u64) -> Vec<u8> {
    let mut a = Asm::default();
    a.b.extend_from_slice(&[TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25]); // mov r11, seg:[disp32]
    if TLS_TWO_LOAD {
        a.u32((key >> 32) as u32);
        a.test_rr(R11, R11);
        a.b.extend_from_slice(&[0x74, 0x07]); // null expansion array or outer runtime block: skip its load
        a.b.extend_from_slice(&[0x4d, 0x8b, 0x9b]);
        a.u32(key as u32);
    } else {
        a.u32(key as i64 as i32 as u32);
    }
    a.test_rr(R11, R11);
    let ready = a.jcc32(CC_NE);
    // Preserve rax (including the SysV variadic argument count) and align the slow call.
    a.push(RAX);
    a.mov_ri(RAX, slow as i64);
    a.call_r(RAX);
    a.pop(RAX);
    let at = a.pos();
    a.patch(ready, at);
    a.load64(R11, R11, tls as i32);
    a.load64(R11, R11, ((id >> 16) * 8) as i32);
    a.store_imm(R11, (id & 65535) as i32, 1, 1);
    a.mov_ri(R11, body as i64);
    a.jmp_mem(R11, 0);
    a.b
}

/// The thunk head that goes the table-word way: `jmp +3` (to +8), int3 x3.
const THUNK_HEAD_TABLE: u64 = u64::from_le_bytes([0xe9, 3, 0, 0, 0, 0xcc, 0xcc, 0xcc]);

/// The first 8 bytes of the thunk at `at` (one aligned atomic store patches them) for a slot
/// whose table word holds `target`: a direct `jmp` when in reach, else the table-word path.
pub fn thunk_head(at: u64, target: u64) -> u64 {
    let d = target.wrapping_sub(at + 5) as i64;
    if target == 0 || d < i32::MIN as i64 || d > i32::MAX as i64 {
        return THUNK_HEAD_TABLE;
    }
    let r = (d as i32).to_le_bytes();
    u64::from_le_bytes([0xe9, r[0], r[1], r[2], r[3], 0xcc, 0xcc, 0xcc])
}

/// A veneer: `jmp [rip + 0]; .quad target` (16 bytes; a near branch to a far target).
pub fn veneer(target: u64) -> Vec<u8> {
    let mut b = vec![0xff, 0x25, 0, 0, 0, 0];
    b.extend_from_slice(&target.to_le_bytes());
    b.extend_from_slice(&[0xcc, 0xcc]);
    b
}

/// The dispatch contract a slot's permanent entry and the code that calls it are built for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dispatch {
    /// The runtime rewrites a thunk's head to a direct `jmp` whenever the slot's table word
    /// changes (`thunk`, `thunk_head`). `compile_freq`'s.
    Legacy,
    /// No byte of a thunk, entry wrapper or call site changes once published (`immutable_thunk`,
    /// `immutable_entry_thunk`, `compile_dispatch`): every path to a slot's code jumps through its
    /// 8-aligned table or body word, read with one 8-byte load, and a retarget is one release
    /// store to that word. The publisher finishes the new target's text and the platform's code
    /// publication before that store; the glue carries no serializing instruction.
    Immutable,
}

impl Dispatch {
    /// How a body's call or tail call of a slot reaches the slot's thunk: Rel32 (`call` / `jmp
    /// rel32`, `X64Branch32` to `Reloc::Call`; the embedder links a veneer when out of reach),
    /// except `Immutable` code whose embedder links no veneers (`Env::near` off), which reads the
    /// thunk's address from the body's address pool (Pool: `Pool64` to `Reloc::Call`).
    pub fn slot_site(self, near: bool) -> DispatchForm {
        if self == Dispatch::Immutable && !near { DispatchForm::Pool } else { DispatchForm::Rel32 }
    }
}

/// How a dispatch field reaches its target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DispatchForm {
    /// a 4-byte pc-relative field (`X64Rel32` / `X64Branch32`): within +-2 GiB of the field's end
    Rel32,
    /// an 8-byte word holding the target's address (`Pool64`) after the code, read rip-relative:
    /// any distance, and no field depends on where the code lies
    Pool,
}

impl DispatchForm {
    /// Rel32 when a field ending at `end` reaches `target` (`target - end` in
    /// `i32::MIN..=i32::MAX`, `rir::branch_reaches`), else Pool.
    pub fn of(end: u64, target: u64) -> DispatchForm {
        if branch_reaches(RelocKind::X64Branch32, end, target) { DispatchForm::Rel32 } else { DispatchForm::Pool }
    }
}

/// A call (`tail`: a jump) of `target`: `call` / `jmp rel32` (Rel32: `X64Branch32`) or `call` /
/// `jmp [rip + pool]` with `target`'s address in the code's pool (Pool: `pool` gets the disp32,
/// the code's `Pool64` word). Both emitters' slot calls and the dispatch glue's runtime calls.
fn dispatch_branch(a: &mut Asm, relocs: &mut Vec<RelocAt>, pool: &mut Vec<(usize, Reloc)>, target: Reloc, tail: bool, form: DispatchForm) {
    match form {
        DispatchForm::Rel32 => {
            a.byte(if tail { 0xe9 } else { 0xe8 });
            relocs.push(RelocAt { at: a.pos() as u32, kind: RelocKind::X64Branch32, target });
        }
        DispatchForm::Pool => {
            a.b.extend_from_slice(&[0xff, if tail { 0x25 } else { 0x15 }]);
            pool.push((a.pos(), target));
        }
    }
    a.u32(0);
}

/// `Dispatch::Immutable` glue being built: code, then its pool words; every relocated field is
/// zero and named in `relocs`.
#[derive(Default)]
struct Glue {
    a: Asm,
    relocs: Vec<RelocAt>,
    /// (rip-relative disp32, the target of its pool word)
    pool: Vec<(usize, Reloc)>,
}

impl Glue {
    /// `jmp` through the 8-byte word `word` names: `jmp [rip + word]` (Rel32: `X64Rel32`) or
    /// `mov r11, [rip + pool]; jmp [r11]` (Pool). Changes no register but r11 (Pool).
    fn jump_through(&mut self, word: Reloc, form: DispatchForm) {
        match form {
            DispatchForm::Rel32 => {
                self.a.b.extend_from_slice(&[0xff, 0x25]);
                self.relocs.push(RelocAt { at: self.a.pos() as u32, kind: RelocKind::X64Rel32, target: word });
                self.a.u32(0);
            }
            DispatchForm::Pool => {
                self.a.b.extend_from_slice(&[0x4c, 0x8b, 0x1d]);
                self.pool.push((self.a.pos(), word));
                self.a.u32(0);
                self.a.b.extend_from_slice(&[0x41, 0xff, 0x23]);
            }
        }
    }

    /// The code, then its pool words (8-aligned), padded with int3 to at least `len` bytes.
    fn finish(mut self, len: usize) -> (Vec<u8>, Vec<RelocAt>) {
        for (at, target) in std::mem::take(&mut self.pool) {
            while self.a.pos() % 8 != 0 {
                self.a.byte(0xcc);
            }
            let word = self.a.pos();
            self.a.u64(0);
            self.relocs.push(RelocAt { at: word as u32, kind: RelocKind::Pool64, target });
            self.a.patch(at, word);
        }
        while self.a.pos() < len {
            self.a.byte(0xcc);
        }
        (self.a.b, self.relocs)
    }
}

/// An immutable slot thunk (`Dispatch::Immutable`; `THUNK_SIZE` bytes, 8-aligned), unlinked: a
/// jump through the 8-byte word `word` names (`Reloc::Slot`: the slot's table word;
/// `Reloc::Body`: an unmarked entry's body word). Rel32: `jmp [rip + word]`; Pool: `mov r11,
/// [rip + pool]; jmp [r11]` with the word's address at +16. Every argument register of SysV and
/// Win64 (with al, SysV's variadic count, and xmm0-7), rsp and the callee-saved registers reach
/// the target as the caller left them; Pool changes r11, which carries nothing into a call.
pub fn immutable_thunk(word: Reloc, form: DispatchForm) -> ([u8; THUNK_SIZE], RelocAt) {
    let mut g = Glue::default();
    g.jump_through(word, form);
    let (code, relocs) = g.finish(THUNK_SIZE);
    (code.try_into().expect("an immutable thunk fits THUNK_SIZE"), relocs[0])
}

/// `immutable_thunk` linked into `dst` for a thunk at `at` that jumps through the word at `word`:
/// Rel32 when the word is in reach of the jump, else Pool (returned).
pub fn write_immutable_thunk(at: u64, word: u64, dst: &mut [u8]) -> DispatchForm {
    // the Rel32 jump's disp32 ends its 6 bytes
    let form = DispatchForm::of(at.wrapping_add(6), word);
    // (the word's role does not change the bytes)
    let (code, r) = immutable_thunk(Reloc::Slot(0), form);
    let dst = &mut dst[..THUNK_SIZE];
    dst.copy_from_slice(&code);
    patch_resolved(dst, at, &[(r.at, r.kind, word)]).expect("a rel32 in reach or a pool word");
    form
}

/// An immutable entry wrapper of slot `id` (`Dispatch::Immutable`; a live session's reach mark,
/// as `entry_thunk`), unlinked: marks the slot entered in this thread's block (the mark table at
/// `tls` in it), then jumps through the slot's body word. The block comes from the inline TLS read
/// (`Reloc::TlsKey`: `Imm32` for a fixed fs cell, a pool word for a `TLS_TWO_LOAD` key) or,
/// while still null, from `tls_slow` (`Reloc::TlsSlow`). `form` reaches tls_slow and the body
/// word: Rel32 (`call rel32`, `jmp [rip + word]`) or Pool (no field depends on where the wrapper
/// lies). Changes r11 only: rax is saved around its uses.
pub fn immutable_entry_thunk(id: u32, tls: u32, form: DispatchForm) -> (Vec<u8>, Vec<RelocAt>) {
    entry_glue(id, tls, TLS_TWO_LOAD, form)
}

fn entry_glue(id: u32, tls: u32, two_load: bool, form: DispatchForm) -> (Vec<u8>, Vec<RelocAt>) {
    let mut g = Glue::default();
    if two_load {
        // rax holds the key; saved first, so rsp = 0 mod 16 at tls_slow's call
        g.a.push(RAX);
        // mov rax, [rip + pool]
        g.a.b.extend_from_slice(&[0x48, 0x8b, 0x05]);
        g.pool.push((g.a.pos(), Reloc::TlsKey));
        g.a.u32(0);
        // mov r11, rax; sar r11, 32; mov r11, seg:[r11]
        g.a.b.extend_from_slice(&[0x49, 0x89, 0xc3, 0x49, 0xc1, 0xfb, 0x20, TLS_SEG, 0x4d, 0x8b, 0x1b]);
        g.a.test_rr(R11, R11);
        let none = g.a.jcc32(CC_E);
        // mov eax, eax; mov r11, [r11 + rax]
        g.a.b.extend_from_slice(&[0x89, 0xc0, 0x4d, 0x8b, 0x1c, 0x03]);
        g.a.test_rr(R11, R11);
        let ready = g.a.jcc32(CC_NE);
        let slow = g.a.pos();
        g.a.patch(none, slow);
        dispatch_branch(&mut g.a, &mut g.relocs, &mut g.pool, Reloc::TlsSlow, false, form);
        let at = g.a.pos();
        g.a.patch(ready, at);
        g.a.pop(RAX);
    } else {
        // mov r11, seg:[disp32]
        g.a.b.extend_from_slice(&[TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25]);
        g.relocs.push(RelocAt { at: g.a.pos() as u32, kind: RelocKind::Imm32, target: Reloc::TlsKey });
        g.a.u32(0);
        g.a.test_rr(R11, R11);
        let ready = g.a.jcc32(CC_NE);
        // rax survives tls_slow, called with rsp = 0 mod 16
        g.a.push(RAX);
        dispatch_branch(&mut g.a, &mut g.relocs, &mut g.pool, Reloc::TlsSlow, false, form);
        g.a.pop(RAX);
        let at = g.a.pos();
        g.a.patch(ready, at);
    }
    g.a.load64(R11, R11, tls as i32);
    g.a.load64(R11, R11, ((id >> 16) * 8) as i32);
    g.a.store_imm(R11, (id & 65535) as i32, 1, 1);
    g.jump_through(Reloc::Body(id), form);
    g.finish(0)
}

/// Bytes per count stub (`count_stub`; the stubs of a block are this far apart).
pub const COUNT_STUB_SIZE: usize = 64;

/// Per-slot cost budget (tier-up) at `at` (0: not known yet): while a function runs below O3 its
/// table slot points here. `*budget -= weight` (the call's estimated cost); at or below 0 (signed)
/// jumps to `hot` (lazy_entry-style glue: rax = slot, returns the address to continue at), else to
/// the code: `jmp rel32` when in reach, else through r11. Uses rax and r11 only.
pub fn count_stub(at: u64, counter: u64, slot: u32, code: u64, hot: u64, weight: u32) -> Vec<u8> {
    let mut a = Asm { b: Vec::with_capacity(COUNT_STUB_SIZE), ..Default::default() };
    a.mov_ri(RAX, counter as i64);
    // sub qword [rax], imm32
    for x in [0x48u8, 0x81, 0x28] {
        a.byte(x);
    }
    a.u32(weight.min(i32::MAX as u32));
    // jle hot (rel8, patched below)
    a.byte(0x7e);
    a.byte(0);
    let je = a.b.len();
    let d = code.wrapping_sub(at + je as u64 + 5) as i64;
    if at != 0 && d >= i32::MIN as i64 && d <= i32::MAX as i64 {
        a.byte(0xe9);
        a.u32(d as i32 as u32);
    } else {
        a.mov_ri(R11, code as i64);
        a.rex(false, 0, 0, R11, false);
        a.byte(0xff);
        a.modrm_rr(4, R11);
    }
    let off = a.b.len() - je;
    assert!(off <= 127, "count stub: je rel8 out of range");
    a.b[je - 1] = off as u8;
    a.mov_ri(RAX, slot as i64);
    a.mov_ri(R11, hot as i64);
    a.rex(false, 0, 0, R11, false);
    a.byte(0xff);
    a.modrm_rr(4, R11);
    assert!(a.b.len() <= COUNT_STUB_SIZE);
    a.b
}

/// Per-slot stub: `mov eax, slot; jmp lazy_entry` (absolute via r11).
pub fn stub(slot: u32, lazy: u64) -> Vec<u8> {
    let mut a = Asm { b: Vec::with_capacity(48), ..Default::default() };
    a.mov_ri(RAX, slot as i64);
    a.mov_ri(R11, lazy as i64);
    a.rex(false, 0, 0, R11, false);
    a.byte(0xff);
    a.modrm_rr(4, R11);
    a.b
}

/// One batch shares the lazy entry and all four forms of `mov_ri(RAX, value)`.
/// Only the immediate changes between slots of the same form.
pub struct SlotTemplates {
    stub_zero: Vec<u8>,
    stub_id: Vec<u8>,
    thunk_zero: [u8; THUNK_SIZE],
    thunk_u32: [u8; THUNK_SIZE],
    thunk_i32: [u8; THUNK_SIZE],
    thunk_u64: [u8; THUNK_SIZE],
}

impl SlotTemplates {
    pub fn new(lazy: u64) -> Self {
        let template = |table| -> [u8; THUNK_SIZE] { thunk(table).try_into().unwrap() };
        Self {
            stub_zero: stub(0, lazy),
            stub_id: stub(1, lazy),
            thunk_zero: template(0),
            thunk_u32: template(1),
            thunk_i32: template(u64::MAX),
            thunk_u64: template(1 << 32),
        }
    }

    #[inline]
    pub fn stub_len(&self, id: u32) -> usize {
        if id == 0 { self.stub_zero.len() } else { self.stub_id.len() }
    }

    #[inline]
    pub fn write_stub(&self, id: u32, dst: &mut [u8]) {
        if id == 0 {
            dst[..self.stub_zero.len()].copy_from_slice(&self.stub_zero);
        } else {
            dst[..self.stub_id.len()].copy_from_slice(&self.stub_id);
            dst[1..5].copy_from_slice(&id.to_le_bytes()); // b8 imm32
        }
    }

    #[inline]
    pub fn write_thunk(&self, table: u64, dst: &mut [u8]) {
        // The move follows the eight-byte patchable head.
        let dst = &mut dst[..THUNK_SIZE];
        if table == 0 {
            dst.copy_from_slice(&self.thunk_zero);
        } else if table <= u32::MAX as u64 {
            dst.copy_from_slice(&self.thunk_u32);
            dst[9..13].copy_from_slice(&(table as u32).to_le_bytes()); // b8 imm32
        } else if table >= i32::MIN as u64 {
            dst.copy_from_slice(&self.thunk_i32);
            dst[11..15].copy_from_slice(&(table as u32).to_le_bytes()); // 48 c7 c0 imm32
        } else {
            dst.copy_from_slice(&self.thunk_u64);
            dst[10..18].copy_from_slice(&table.to_le_bytes()); // 48 b8 imm64
        }
    }
}

/// `enter`'s frame below its frame record at its call of fn (fp - sp there): five callee-saved
/// registers and the alignment word (frame walks step it from sp alone)
pub const ENTER_FRAME: u32 = 5 * 8 + 8;

/// enter(fn, arg, ctx): saves callee-saved registers and rsp into *ctx, calls fn(arg).
/// Returns 0 normally. `leave_with(ctx, code)` restores them and returns `code`
/// from enter (used by panics, faults and hangs to get back to the host).
pub fn enter_leave() -> (Vec<u8>, usize) {
    let mut a = Asm::default();
    // enter: rdi = fn, rsi = arg, rdx = ctx
    a.push(RBP);
    a.mov_rr(RBP, RSP);
    a.push(RBX);
    a.push(R12);
    a.push(R13);
    a.push(R14);
    a.push(R15);
    a.sub_rsp(ENTER_FRAME - 5 * 8);
    // ctx[0] = rsp
    a.store64(RDX, 0, RSP);
    a.mov_rr(RAX, RDI);
    a.mov_rr(RDI, RSI);
    a.call_r(RAX);
    a.mov_ri(RAX, 0);
    let tail = a.pos();
    // common exit: add rsp,8; pop...; ret
    a.byte(0x48);
    a.byte(0x83);
    a.modrm_rr(0, RSP);
    a.byte((ENTER_FRAME - 5 * 8) as u8);
    a.pop(R15);
    a.pop(R14);
    a.pop(R13);
    a.pop(R12);
    a.pop(RBX);
    a.pop(RBP);
    a.ret();
    // leave(ctx = rdi, code = rsi)
    let leave = a.pos();
    a.load64(RSP, RDI, 0);
    a.mov_rr(RAX, RSI);
    let j = a.jmp32();
    a.patch(j, tail);
    (a.b, leave)
}

/// land(regs, fp, sp, pc): continues at `pc` (a landing stub) with rbx, r12..r15 from the
/// register block `regs` ([rbp, return address, rbx, r12, r13, r14, r15], the panic
/// trampoline's layout), rbp = fp and rsp = sp. Never returns.
pub fn land() -> Vec<u8> {
    let mut a = Asm::default();
    a.load64(RBX, RDI, 16);
    a.load64(R12, RDI, 24);
    a.load64(R13, RDI, 32);
    a.load64(R14, RDI, 40);
    a.load64(R15, RDI, 48);
    a.mov_rr(RBP, RSI);
    a.mov_rr(RSP, RDX);
    a.jmp_r(RCX);
    a.b
}

/// sink_cold_blocks moved nothing in a counted function with never-run blocks: the profile
/// layout (profile::layout) put them behind the hot code
/// already, so they are sunk as if it had moved them. RELAX_OPT=-coldout: off.
fn cold_already_sunk(options: &relax_session::Options, f: &Func) -> bool {
    !crate::stats::opt_off(options, "-coldout") && f.blocks.first().is_some_and(|b| b.count > 0.0) && f.blocks.iter().any(|b| b.count == 0.0)
}

#[cfg(test)]
mod cross_tests {
    use super::*;

    #[test]
    fn linux_cache_domain_and_thread_locals_leave_offsets_to_the_receiver() {
        let options = relax_session::Options::default();
        let classes = [SymClass::Domain as u8; 2];
        let domain = domain_leaf(1);
        assert!(compile_linux_cache(&options, &domain, &classes[..1], None).is_err());
        let body = compile_linux_cache(&options, &domain, &classes, None).unwrap();
        let key = body.relocs.iter().find(|r| r.target == Reloc::TlsKey).unwrap();
        assert_eq!(key.kind, RelocKind::Imm32);
        let at = key.at as usize;
        assert_eq!(&body.code[at - 5..at + 4], &[0x64, 0x4c, 0x8b, 0x1c, 0x25, 0, 0, 0, 0]);
        assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsSlow && r.kind == RelocKind::X64Branch32));
        for fixed in [false, true] {
            let mut f = Func::new("thread_local".into(), 0);
            let d = f.vreg(Cls::I);
            let sym = Sym::new(73);
            f.rets.push(Cls::I);
            f.block();
            f.blocks[0].insts.push(if fixed { Inst::TlsStatic(d, sym) } else { Inst::TlsAddr(d, sym) });
            f.blocks[0].pos.push(0);
            f.blocks[0].term = Term::Ret(vec![d]);
            let c = compile_linux_cache(&options, &f, &[], None).unwrap();
            assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::TlsKey && r.kind == RelocKind::Imm32), !fixed);
            assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::TlsSlow && r.kind == RelocKind::X64Branch32), !fixed);
            let off = c.relocs.iter().find(|r| r.target == Reloc::Sym(sym)).unwrap();
            assert_eq!(off.kind, if fixed { RelocKind::Imm32 } else { RelocKind::Pool64 });
            let at = off.at as usize;
            let width = if fixed { 4 } else { 8 };
            assert!(c.code[at..at + width].iter().all(|&b| b == 0));
        }
    }
}

/// `Dispatch::Immutable` glue: exact bytes, canonical fixups, rel32 reach and what reaches the target.
#[cfg(all(test, not(target_arch = "aarch64")))]
mod dispatch_tests {
    use super::*;
    use DispatchForm::{Pool, Rel32};

    /// The x64 fields and roles dispatch code may carry (a subset of relax_pool_wire's
    /// RelocField x RelocRole), each field still zero in the unlinked bytes.
    fn canonical(code: &[u8], relocs: &[RelocAt]) {
        for r in relocs {
            assert!(matches!((r.kind, r.target),
                (RelocKind::X64Rel32, Reloc::Slot(_) | Reloc::Body(_))
                | (RelocKind::X64Branch32, Reloc::Call(_) | Reloc::TlsSlow)
                | (RelocKind::Imm32, Reloc::TlsKey)
                | (RelocKind::Pool64, Reloc::Slot(_) | Reloc::Body(_) | Reloc::Call(_) | Reloc::TlsKey | Reloc::TlsSlow)), "{r:?}");
            let width = if r.kind == RelocKind::Pool64 { 8 } else { 4 };
            assert!(code[r.at as usize..r.at as usize + width].iter().all(|&b| b == 0), "{r:?}: an unlinked field is zero");
        }
    }

    #[test]
    fn full_unprofiled_calls_follow_the_replaceable_body_word() {
        let slots = SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, 16, 8);
        let mut f = Func::new("full_call".into(), 0);
        f.full = true;
        let [a, r, s] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(a);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts = vec![Inst::Call(Callee::Fn(2), vec![a], vec![r]), Inst::Call(Callee::Fn(3), vec![r], vec![s])];
        f.blocks[0].pos = vec![0; 2];
        f.blocks[0].term = Term::Ret(vec![s]);
        for dispatch in [Dispatch::Legacy, Dispatch::Immutable] {
            for (wrapped, off) in [(true, false), (true, true), (false, false)] {
                let mut options = relax_session::Options::default();
                if off { options.opt.push("-bypass".into()); }
                let mut env = Env::standalone(true);
                if wrapped { env.slots = SlotsPtr(&slots); }
                let c = compile_dispatch(&options, &f, &env, None, dispatch).unwrap();
                canonical(&c.code, &c.relocs);
                for id in [2, 3] {
                    let bypass = wrapped && !off;
                    assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::Body(id)), bypass);
                    assert_eq!(c.relocs.iter().any(|r| r.target == Reloc::Call(id)), !bypass);
                }
            }
        }
    }

    #[test]
    fn immutable_thunk_exact_bytes() {
        let mut rel32 = [0xccu8; THUNK_SIZE];
        rel32[..6].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
        let mut pool = [0xccu8; THUNK_SIZE];
        pool[..10].copy_from_slice(&[0x4c, 0x8b, 0x1d, 0x09, 0, 0, 0, 0x41, 0xff, 0x23]);
        pool[16..24].fill(0);
        for word in [Reloc::Slot(7), Reloc::Slot(u32::MAX), Reloc::Body(7)] {
            assert_eq!(immutable_thunk(word, Rel32), (rel32, RelocAt { at: 2, kind: RelocKind::X64Rel32, target: word }), "jmp [rip + word]");
            assert_eq!(immutable_thunk(word, Pool), (pool, RelocAt { at: 16, kind: RelocKind::Pool64, target: word }), "mov r11, [rip + 9]; jmp [r11]; the word's address at +16");
            for form in [Rel32, Pool] {
                let (code, r) = immutable_thunk(word, form);
                canonical(&code, &[r]);
            }
        }
        // linked: what the instructions read
        let (at, word) = (0x7f00_0000_1000u64, 0x7f00_0040_0008u64);
        let mut t = [0u8; THUNK_SIZE];
        assert_eq!(write_immutable_thunk(at, word, &mut t), Rel32);
        let ins = crate::asm::dis_x64::decode(&t[..6], at);
        assert_eq!((ins[0].mnem.as_str(), ins[0].pc_ref), ("jmp", Some(word)));
        assert!(ins[0].ops.starts_with("qword ptr [rip"), "{}", ins[0].ops);
        let far = word + (1 << 40);
        assert_eq!(write_immutable_thunk(at, far, &mut t), Pool);
        let ins = crate::asm::dis_x64::decode(&t[..10], at);
        assert_eq!((ins[0].mnem.as_str(), ins[0].pc_ref), ("mov", Some(at + 16)));
        assert_eq!(ins[0].ops, "r11, qword ptr [rip+0x9]");
        assert_eq!((ins[1].mnem.as_str(), ins[1].ops.as_str()), ("jmp", "qword ptr [r11]"));
        assert_eq!(t[16..24], far.to_le_bytes());
    }

    /// The rel32 field reaches `i32::MIN..=i32::MAX` from its end; one byte past either end the
    /// thunk reads the word's address from its pool, and a rel32 there is refused, never truncated.
    #[test]
    fn immutable_thunk_rel32_endpoints_and_pool_fallback() {
        let at = 0x7f00_0000_1000u64;
        let end = at + 6;
        let (max, min) = (end + i32::MAX as u64, end - (1u64 << 31));
        let (rel32, _) = immutable_thunk(Reloc::Slot(0), Rel32);
        let (pool, _) = immutable_thunk(Reloc::Slot(0), Pool);
        for (word, disp) in [(max, Some(i32::MAX)), (max + 1, None), (min, Some(i32::MIN)), (min - 1, None), (end, Some(0)), (end - 6, Some(-6))] {
            let form = if disp.is_some() { Rel32 } else { Pool };
            assert_eq!(DispatchForm::of(end, word), form, "{word:#x}");
            assert_eq!(branch_reaches(RelocKind::X64Branch32, end, word), disp.is_some(), "the same reach as a linked branch");
            let mut t = [0u8; THUNK_SIZE];
            assert_eq!(write_immutable_thunk(at, word, &mut t), form);
            let mut expected = if disp.is_some() { rel32 } else { pool };
            match disp {
                Some(d) => expected[2..6].copy_from_slice(&d.to_le_bytes()),
                None => expected[16..24].copy_from_slice(&word.to_le_bytes()),
            }
            assert_eq!(t, expected, "{word:#x}: only the relocated field depends on the addresses");
            let mut t = rel32;
            assert_eq!(patch_resolved(&mut t, at, &[(2, RelocKind::X64Rel32, word)]).is_ok(), disp.is_some(), "{word:#x}");
        }
    }

    #[test]
    fn immutable_entry_thunk_exact_bytes_both_tls_forms() {
        let (id, tls) = (0x12345u32, 0x40u32);
        // mov r11, [r11 + 0x40]; mov r11, [r11 + 8]; mov byte [r11 + 0x2345], 1
        let mark = [0x4d, 0x8b, 0x5b, 0x40, 0x4d, 0x8b, 0x5b, 0x08, 0x41, 0xc6, 0x83, 0x45, 0x23, 0, 0, 0x01];
        let rel = |at, kind, target| RelocAt { at, kind, target };
        // fixed fs cell: mov r11, seg:[key]; test; jnz ready; push rax; call tls_slow; pop rax
        let mut fixed = vec![TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25, 0, 0, 0, 0, 0x4d, 0x85, 0xdb, 0x0f, 0x85, 7, 0, 0, 0, 0x50, 0xe8, 0, 0, 0, 0, 0x58];
        fixed.extend_from_slice(&mark);
        fixed.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(entry_glue(id, tls, false, Rel32), (fixed, vec![
            rel(5, RelocKind::Imm32, Reloc::TlsKey), rel(20, RelocKind::X64Branch32, Reloc::TlsSlow), rel(43, RelocKind::X64Rel32, Reloc::Body(id))]));
        // call [rip + pool]; mov r11, [rip + pool]; jmp [r11]; int3 x4, the two pool words
        let mut fixed = vec![TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25, 0, 0, 0, 0, 0x4d, 0x85, 0xdb, 0x0f, 0x85, 8, 0, 0, 0, 0x50, 0xff, 0x15, 0x1f, 0, 0, 0, 0x58];
        fixed.extend_from_slice(&mark);
        fixed.extend_from_slice(&[0x4c, 0x8b, 0x1d, 0x0f, 0, 0, 0, 0x41, 0xff, 0x23, 0xcc, 0xcc, 0xcc, 0xcc]);
        fixed.extend_from_slice(&[0; 16]);
        assert_eq!(entry_glue(id, tls, false, Pool), (fixed, vec![
            rel(5, RelocKind::Imm32, Reloc::TlsKey), rel(56, RelocKind::Pool64, Reloc::TlsSlow), rel(64, RelocKind::Pool64, Reloc::Body(id))]));
        // two loads: push rax; mov rax, [rip + key]; mov r11, rax; sar r11, 32; mov r11, seg:[r11];
        // test; jz slow; mov eax, eax; mov r11, [r11 + rax]; test; jnz ready; slow: call; ready: pop rax
        let mut two = vec![0x50, 0x48, 0x8b, 0x05, 0x40, 0, 0, 0, 0x49, 0x89, 0xc3, 0x49, 0xc1, 0xfb, 0x20, TLS_SEG, 0x4d, 0x8b, 0x1b,
            0x4d, 0x85, 0xdb, 0x0f, 0x84, 15, 0, 0, 0, 0x89, 0xc0, 0x4d, 0x8b, 0x1c, 0x03, 0x4d, 0x85, 0xdb, 0x0f, 0x85, 5, 0, 0, 0,
            0xe8, 0, 0, 0, 0, 0x58];
        two.extend_from_slice(&mark);
        two.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0, 0xcc]);
        two.extend_from_slice(&[0; 8]);
        assert_eq!(entry_glue(id, tls, true, Rel32), (two, vec![
            rel(44, RelocKind::X64Branch32, Reloc::TlsSlow), rel(67, RelocKind::X64Rel32, Reloc::Body(id)), rel(72, RelocKind::Pool64, Reloc::TlsKey)]));
        let (_, relocs) = entry_glue(id, tls, true, Pool);
        assert_eq!(relocs.iter().map(|r| (r.kind, r.target)).collect::<Vec<_>>(), [
            (RelocKind::Pool64, Reloc::TlsKey), (RelocKind::Pool64, Reloc::TlsSlow), (RelocKind::Pool64, Reloc::Body(id))]);
        for two_load in [false, true] {
            for form in [Rel32, Pool] {
                let (code, relocs) = entry_glue(id, tls, two_load, form);
                canonical(&code, &relocs);
                let text = relocs.iter().filter(|r| r.kind == RelocKind::Pool64).map(|r| r.at as usize).min().unwrap_or(code.len());
                let ins = crate::asm::dis_x64::decode(&code[..text], 0);
                assert!(ins.iter().all(|i| i.class != crate::asm::dis::Class::Unknown), "{two_load} {form:?}: {ins:?}");
                assert_eq!(ins.iter().filter(|i| i.mnem == "push").count(), ins.iter().filter(|i| i.mnem == "pop").count(), "rax saved around its uses");
                assert!(code.windows(mark.len()).any(|w| w == mark), "the mark");
            }
        }
        // the mark is the legacy wrapper's
        assert!(entry_thunk(id, tls, 0, 0, 0).windows(mark.len()).any(|w| w == mark));
        assert_eq!(immutable_entry_thunk(id, tls, Pool), entry_glue(id, tls, TLS_TWO_LOAD, Pool));
    }

    /// Both forms reach the target with every argument register, al, xmm0-7, r10, r14, r15 (the
    /// domain register) and rsp as the caller left them (Rel32: r11 too); a store to the word
    /// retargets it, no code written.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn immutable_thunk_keeps_the_caller_state() {
        // r10 = rsp at entry; ret
        let seen_sp = crate::exec::Code::new(&[0x49, 0x89, 0xe2, 0xc3]).unwrap();
        let heap_word = Box::new(std::sync::atomic::AtomicU64::new(seen_sp.ptr() as u64));
        for form in [Rel32, Pool] {
            // Rel32: the word right after the thunk in its own mapping; Pool: the heap word
            let (t, r) = immutable_thunk(Reloc::Slot(1), form);
            let mut code = t.to_vec();
            code.extend_from_slice(&(seen_sp.ptr() as u64).to_le_bytes());
            let word = if form == Rel32 { THUNK_SIZE as u64 } else { &*heap_word as *const _ as u64 };
            link(&mut code, 0, &[r], &|_| word).unwrap();
            let thunk = crate::exec::Code::new(&code).unwrap();
            let (mut rdi, mut rsi, mut rdx, mut rcx, mut r8, mut r9, mut rax, mut r11): (u64, u64, u64, u64, u64, u64, u64, u64) = (1, 2, 3, 4, 5, 6, 0x3f, 0x5151);
            let (mut r14, mut r15): (u64, u64) = (0x1414, 0xd0d0);
            let (mut x0, mut x1, mut x2, mut x3, mut x4, mut x5, mut x6, mut x7) = (0.5f64, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5);
            let (sp, r10): (u64, u64);
            unsafe {
                std::arch::asm!("mov r13, rsp", "call r12",
                    in("r12") thunk.ptr(), out("r13") sp, out("r10") r10,
                    inout("rdi") rdi, inout("rsi") rsi, inout("rdx") rdx, inout("rcx") rcx, inout("r8") r8, inout("r9") r9,
                    inout("rax") rax, inout("r11") r11, inout("r14") r14, inout("r15") r15,
                    inout("xmm0") x0, inout("xmm1") x1, inout("xmm2") x2, inout("xmm3") x3,
                    inout("xmm4") x4, inout("xmm5") x5, inout("xmm6") x6, inout("xmm7") x7);
            }
            assert_eq!(r10, sp - 8, "{form:?}: the target sees rsp as a direct call leaves it");
            assert_eq!((rdi, rsi, rdx, rcx, r8, r9, rax), (1, 2, 3, 4, 5, 6, 0x3f), "{form:?}: integer arguments and al");
            assert_eq!((r14, r15), (0x1414, 0xd0d0), "{form:?}: callee-saved and the domain register");
            assert_eq!([x0, x1, x2, x3, x4, x5, x6, x7], [0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5], "{form:?}: xmm0-7");
            assert_eq!(r11, if form == Rel32 { 0x5151 } else { word }, "{form:?}: r11");
        }
        // mov eax, k; ret
        let ret = |k: u8| crate::exec::Code::new(&[0xb8, k, 0, 0, 0, 0xc3]).unwrap();
        let (one, two) = (ret(1), ret(2));
        let (t, r) = immutable_thunk(Reloc::Slot(1), Pool);
        let mut code = t.to_vec();
        link(&mut code, 0, &[r], &|_| &*heap_word as *const _ as u64).unwrap();
        let thunk = crate::exec::Code::new(&code).unwrap();
        let call: extern "sysv64" fn() -> u32 = unsafe { std::mem::transmute(thunk.ptr()) };
        for (target, k) in [(&one, 1), (&two, 2), (&one, 1)] {
            heap_word.store(target.ptr() as u64, std::sync::atomic::Ordering::Release);
            assert_eq!(call(), k);
        }
        assert_eq!(thunk.bytes(), &code[..], "the thunk as built");
    }
}

#[cfg(all(test, not(target_arch = "aarch64")))]
mod tests {
    use super::*;
    use crate::rir::domain_and_u32_tests as slice;

    /// EmitScratch: a function's code, relocations and source map are the same whatever the
    /// thread's kept buffers held before (on a fresh thread, first, and after a big function), at
    /// O3 (compact, two-pass and plain branches) and baseline; the buffers are kept between
    /// functions.
    #[test]
    fn x64_emit_scratch_reuse_bit_identical() {
        let env = Env::standalone(true);
        let (a, big) = crate::regalloc::scratch_test_funcs();
        let (mut a_base, mut big_base) = (a.clone(), big.clone());
        a_base.baseline = true;
        big_base.baseline = true;
        let options = |flag: &str| relax_session::Options { opt: if flag.is_empty() { Vec::new() } else { vec![flag.to_string()] }, ..Default::default() };
        for (name, small, large, flag) in [("O3", &a, &big, ""), ("O3 two-pass", &a, &big, "-singlepass"), ("O3 plain", &a, &big, "-shortjmp"), ("baseline", &a_base, &big_base, "")] {
            let options = options(flag);
            let fresh = std::thread::scope(|sc| sc.spawn(|| compile(&options, small, &env).unwrap()).join().unwrap());
            let first = compile(&options, small, &env).unwrap();
            let large_code = compile(&options, large, &env).unwrap();
            assert!(large_code.code.len() > 4 * first.code.len(), "{name}: the big function's buffers outgrow the small one's");
            let again = compile(&options, small, &env).unwrap();
            for (what, c) in [("first", &first), ("after the big function", &again)] {
                assert_eq!(c.code, fresh.code, "{name}: machine code {what} (a fresh thread's is the reference)");
                assert_eq!(c.relocs, fresh.relocs, "{name}: relocations {what}");
                assert_eq!(c.pc_map, fresh.pc_map, "{name}: source map {what}");
                assert_eq!((c.frame_size, c.text_len, c.part_calls.clone()), (fresh.frame_size, fresh.text_len, fresh.part_calls.clone()), "{name}: frame and text {what}");
            }
        }
        let kept = EMIT_SCRATCH.with(|c| {
            let s = c.take();
            let caps = (s.b.capacity(), s.block_pos.capacity(), s.fixups.capacity());
            c.set(s);
            caps
        });
        assert!(kept.0 > 0 && kept.1 > 0 && kept.2 > 0, "the thread keeps its buffers between functions: {kept:?}");
    }

    #[test]
    fn x64_tls_block_uses_fs_disp32() {
        let classes = [SymClass::Domain as u8; 2];
        let env = Env { sym_class: classes.as_ptr() as u64, tls_key: -64i64 as u64, ..Env::standalone(true) };
        let mut body = compile(&Default::default(), &crate::rir::domain_leaf(1), &env).unwrap();
        let keys: Vec<_> = body.relocs.iter().filter(|r| r.target == Reloc::TlsKey).copied().collect();
        assert_eq!(keys.len(), 1);
        if TLS_TWO_LOAD {
            assert_eq!(keys[0].kind, RelocKind::Pool64);
            assert_eq!(env.reloc_value(Reloc::TlsKey), env.tls_key);
            return;
        }
        assert_eq!(keys[0].kind, RelocKind::Imm32);
        let at = keys[0].at as usize;
        crate::rir::link(&mut body.code, 0, &keys, &|r| env.reloc_value(r)).unwrap();
        assert_eq!(&body.code[at - 5..at + 4], &[TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25, 0xc0, 0xff, 0xff, 0xff]);
    }

    fn check_casts(cases: &[(IOp, Option<i64>, u32)]) {
        for &(op, imm, expected) in cases {
            let (f, _) = slice::cast_after_alu(op, imm);
            let mut options = relax_session::Options::default();
            options.opt.push("+checkra".into());
            let body = compile(&options, &f, &Env::standalone(true)).unwrap();
            let ins = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
            assert!(!ins.iter().any(|i| i.mnem == "mov" && i.ops.split_once(", ").is_some_and(|(d, s)| d == s && (d.starts_with('e') || d.ends_with('d')))),
                "redundant u32 extension: {op:?} {imm:?}, expected {expected:#x}");
            #[cfg(all(target_arch = "x86_64", unix))]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "sysv64" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                assert_eq!(run(0xffff_ffff_0000_0001, 0xabcd_0000_0000_0002), u64::from(expected), "{op:?} {imm:?}");
            }
        }
    }

    #[test]
    fn zero_above_elides_u32_to_u64_cast_after_u32_alu() { check_casts(slice::XOR_CASES); }

    #[test]
    fn zero_above_u32_dirty_upper_bits_all_arm64_imm_forms() { check_casts(slice::IMM_CASES); }

    fn domain_loop() -> Compiled {
        let classes = [SymClass::Domain as u8, SymClass::Domain as u8, SymClass::Far as u8];
        let env = Env { sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        let mut options = relax_session::Options::default();
        options.opt.push("+checkra".into());
        compile(&options, &slice::domain_call_loop(), &env).unwrap()
    }

    #[test]
    fn dom_reg_uses_callee_saved_across_calls() {
        let body = domain_loop();
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        let offsets: Vec<_> = body.relocs.iter().filter(|r| r.kind == RelocKind::Imm32 && matches!(r.target, Reloc::Sym(_))).collect();
        assert_eq!(offsets.len(), 2);
        for r in offsets {
            let at = r.at as usize;
            assert_eq!(body.code[at - 3] & 0x49, 0x49);
            assert_eq!(body.code[at - 2], 0x8d);
            assert_eq!(body.code[at - 1] & 0xc7, 0x87, "each domain lea reads r15 directly");
        }
        assert!(info.saved.contains(&u32::from(R15)), "the domain register must survive a call");
    }

    #[test]
    fn dom_reg_callee_saved_frame_slot_and_unwind() {
        let body = domain_loop();
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        assert_eq!(info.sp_off % 16, 0, "stack alignment at the call");
        assert!(info.sp_off as usize >= 8 * info.saved.len() + 16, "local fits below the saved registers");
        #[cfg(all(target_arch = "x86_64", unix))]
        {
            let canary = 0xa55a_5aa5_1234_5678u64;
            let (after, caught): (u64, usize);
            unsafe {
                std::arch::asm!("call {catch}", catch = sym slice::catch_domain_frame,
                    inout("r15") canary => after, lateout("rax") caught, clobber_abi("C"));
            }
            assert_eq!(caught, 1, "the callee saw the aligned, intact local before unwinding");
            assert_eq!(after, canary, "r15 restored through the catch");
        }
    }

    #[test]
    fn two_pass_shared_prepare_byte_identical() {
        // Original ordering: clone the untouched generator and prepare each pass independently,
        // after installing its branch hints. Compute the block layout after emitting its prologue.
        fn independent_pass(g: &mut Gen<'_>, options: &relax_session::Options) {
            let reach = regalloc::reachable(g.f);
            g.depth = regalloc::loop_depths(g.f, &reach);
            if !g.f.naked {
                g.prepare_frame(options, &reach);
                g.emit_prologue(options);
            }
            g.ymm_flow(options, &reach);
            let align = g.prepare_blocks(&reach);
            g.blocks_and_pool(options, &reach, &align);
        }

        fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
            let b = f.block() as usize;
            f.blocks[b].pos = (1..=insts.len() as u64).collect();
            f.blocks[b].insts = insts;
            f.blocks[b].term = term;
        }

        let options = relax_session::Options::default();
        let env = Env::standalone(true);
        let check = |f: &Func, freq: Option<&[f32]>| {
            f.verify().unwrap();
            let shared = compile_freq_with(&options, f, &env, freq, Dispatch::Legacy, None, |g, _| g.emit_passes_two_pass(&options, true)).unwrap();
            let reference = compile_freq_with(&options, f, &env, freq, Dispatch::Legacy, None, |g, two_pass| {
                assert!(two_pass != BranchMode::Plain);
                let mut second = g.clone();
                independent_pass(g, &options);
                if !g.fwd_at.is_empty() {
                    second.fwd_hint = Some(std::rc::Rc::new((g.fwd_at.clone(), g.block_pos.clone(), g.fwd_pads.clone(), g.block_pads.clone())));
                    independent_pass(&mut second, &options);
                    if !second.short_miss {
                        *g = second;
                    }
                }
            }).unwrap();
            assert_eq!(shared.text_len, reference.text_len, "{} text length", f.name);
            assert_eq!(shared.frame_size, reference.frame_size, "{} frame", f.name);
            assert_eq!(shared.code, reference.code, "{} machine code, pools and unwind trailer", f.name);
            assert_eq!(shared.relocs, reference.relocs, "{} relocations", f.name);
            assert_eq!(shared.pc_map, reference.pc_map, "{} source positions", f.name);
            shared
        };

        let mut leaf = Func::new("leaf".into(), 0);
        let arg = leaf.vreg(Cls::I);
        leaf.params.push(arg);
        leaf.rets.push(Cls::I);
        block(&mut leaf, vec![], Term::Branch(arg, 1, 2));
        block(&mut leaf, vec![], Term::Ret(vec![arg]));
        block(&mut leaf, vec![], Term::Ret(vec![arg]));
        assert_eq!(check(&leaf, None).frame_size, 0);

        let mut aligned = Func::new("aligned".into(), 0);
        let slot = aligned.slot(64, 64);
        let ptr = aligned.vreg(Cls::I);
        block(&mut aligned, vec![Inst::SlotAddr(ptr, slot), Inst::Call(Callee::Fn(7), vec![ptr], vec![])], Term::Ret(vec![]));
        let code = check(&aligned, None);
        assert!(code.frame_size >= 64 && !code.relocs.is_empty());

        for conv in [CConv::SysV64, CConv::Win64] {
            let mut f = Func::new(format!("aggregate_{conv:?}"), 0);
            let pair = CAgg { size: 16, align: 8, fields: vec![(0, Mem::Int(8, false)), (8, Mem::F64)] };
            let sig = CSig { conv, args: vec![CArg::Agg(pair.clone())], ret: Some(pair), n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false };
            f.cabi = Some(Box::new(sig.clone()));
            let dst = f.vreg(Cls::I);
            let src = f.vreg(Cls::I);
            f.params = vec![dst, src];
            let call = Inst::Call(Callee::CFn(2, Box::new(sig)), vec![dst, src], vec![]);
            block(&mut f, vec![call], Term::Ret(vec![]));
            check(&f, None);
        }

        let mut vector = Func::new("vector".into(), 0);
        let ptr = vector.vreg(Cls::I);
        let v = vector.vreg(Cls::V128);
        let mask = vector.vreg(Cls::V128);
        vector.params.push(ptr);
        block(&mut vector, vec![Inst::VLoad(v, ptr, 0), Inst::VX(VX::CmpEq(VW::S), mask, v, v), Inst::VStore(ptr, 16, mask)], Term::Ret(vec![]));
        check(&vector, None);

        let mut switch = Func::new("switch_loop".into(), 0);
        let key = switch.vreg(Cls::I);
        switch.params.push(key);
        let table = SwitchTable::new(0, vec![1, 2, 1, 2], 3);
        block(&mut switch, vec![], Term::Switch(key, std::sync::Arc::new(table)));
        block(&mut switch, vec![Inst::Store(Mem::Int(8, false), key, 0, key)], Term::Branch(key, 1, 3));
        block(&mut switch, vec![], Term::Jump(1));
        block(&mut switch, vec![], Term::Ret(vec![]));
        check(&switch, Some(&[0.1, 1.0, 0.01, 0.01]));

        let mut naked = Func::new("naked".into(), 0);
        naked.naked = true;
        let asm = AsmBlock { code: vec![0xc3], ..AsmBlock::opaque(vec![]) };
        block(&mut naked, vec![Inst::Call(Callee::Asm(Box::new(asm)), vec![], vec![])], Term::Unreachable);
        assert_eq!(check(&naked, None).code[0], 0xc3);
    }

    #[test]
    fn branch_relaxation_propagates_overlapping_overflows_and_aligns_backward_edges() {
        let jump = |raw, target| BranchSite { raw, pos: 0, len: 2, fragment: BranchFragment::Jump { op: 0x75, target } };
        // In the all-short layout the jumps start at 0, 100, 200, 300. Only
        // the last overflows. Each widening pushes the preceding target out of reach.
        let mut sites = [jump(0, 0), jump(104, 1), jump(208, 2), jump(312, 3)];
        let raw = [137, 241, 345, 446];
        let mut blocks = raw;
        relax_branches(&mut sites, &raw, &mut blocks, &[]);
        assert!(sites.iter().all(|s| s.len == 6));
        assert_eq!(blocks, raw);

        let mut sites = [
            BranchSite { raw: 123, pos: 0, len: 0, fragment: BranchFragment::Align { block: 1 } },
            jump(124, 0),
        ];
        for (start, width) in [(1, 6), (2, 2)] {
            sites[1].len = 2;
            let mut blocks = [0; 2];
            relax_branches(&mut sites, &[start, 124], &mut blocks, &[0, 8]);
            assert_eq!(sites[1].len, width, "back edge from 128 to {start}");
            let mut offsets = OffsetCursor { sites: &sites, passed: 0 };
            assert_eq!((offsets.at(124), offsets.at(123)), (128, 123), "block start and preceding return PC");
        }
    }

    #[test]
    fn x64_single_pass_branch_relax_matches_or_beats_two_pass_size_and_unwind() {
        let mut options = relax_session::Options::default();
        options.opt.push("+checkra".into());
        let env = Env::standalone(true);
        // Vary the jump table across the rel8 boundary. A call with a stack
        // argument, its unwind landing pad and a RIP-relative float pool all
        // follow an inter-block branch whose encoding can move those offsets.
        for n in 14..=35 {
            let mut f = Func::new(format!("switch_invoke_{n}"), 0);
            let [key, fp, out] = std::array::from_fn(|_| f.vreg(Cls::I));
            let float = f.vreg(Cls::F64);
            f.params = vec![key, fp];
            f.rets.push(Cls::I);
            for _ in 0..6 { f.block(); }
            let bits = (n as f64 + 0.375).to_bits();
            f.blocks[0].term = Term::Branch(key, 1, 2);
            let targets = (0..n).map(|k| if k % 2 == 0 { 2 } else { 3 }).collect();
            f.blocks[1].term = Term::Switch(key, std::sync::Arc::new(SwitchTable::new(0, targets, 2)));
            f.blocks[2].insts = vec![Inst::Fconst(float, bits, true), Inst::Conv(Conv::FToBits(true), out, float)];
            f.blocks[2].term = Term::Ret(vec![out]);
            let sig = CSig { conv: CConv::SysV64, args: vec![CArg::Scalar(Mem::Int(8, false)); 7],
                ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: true, math: false };
            f.blocks[3].insts.push(Inst::Call(Callee::CIndirect(fp, Box::new(sig)), vec![key; 7], vec![out]));
            f.blocks[3].term = Term::Invoke(4, 5);
            f.blocks[4].term = Term::Ret(vec![out]);
            f.blocks[5].insts.push(Inst::Iconst(out, -1));
            f.blocks[5].term = Term::Ret(vec![out]);
            for (bi, b) in f.blocks.iter_mut().enumerate() {
                b.pos = (0..b.insts.len()).map(|i| (bi * 8 + i + 1) as u64).collect();
                b.term_pos = (bi * 8 + 7) as u64;
            }
            f.verify().unwrap();
            let compile = |mode| compile_freq_with(&options, &f, &env, None, Dispatch::Legacy, None, |g, _| {
                g.rir_map_on = true;
                g.emit_passes(&options, mode);
            }).unwrap();
            let compact = compile(BranchMode::Compact);
            let legacy = compile(BranchMode::TwoPass);
            assert!(compact.code.len() <= legacy.code.len(), "table of {n} entries");
            for body in [&compact, &legacy] {
                let features = IrFeature::SwitchJumpTbl.bit() | IrFeature::FloatScalar.bit() | IrFeature::UnwindEh.bit();
                assert_eq!(body.used_features & features, features);
                let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
                let [(ret, pad)] = *info.pads else { panic!("missing invoke for table of {n}") };
                assert_eq!(&info.staged[..], &[(ret, 16)]);
                assert_eq!(&body.code[ret as usize - 3..ret as usize], &[0x41, 0xff, 0xd3]);
                assert!(body.rir_map.contains(&(pad, 5, 0)), "landing PC names the cleanup block");
                assert!(body.pc_map.contains(&(pad, f.blocks[5].pos[0])), "cleanup source PC");
                #[cfg(all(target_arch = "x86_64", unix))]
                {
                    extern "sysv64" fn sum(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64) -> u64 { a + b + c + d + e + f + g }
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    let run: extern "sysv64" fn(u64, usize) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for k in 0..=n {
                        let expect = if k < n && k % 2 == 1 { k as u64 * 7 } else { bits };
                        assert_eq!(run(k as u64, sum as *const () as usize), expect, "table of {n}, key {k}");
                    }
                }
            }
        }

        // The aligned loop loads its constant from the vector pool and exits
        // via a sibling call. The other entry edge has an out-of-line TLS stub.
        let mut f = Func::new("aligned_vector_loop_and_tls".into(), 0);
        let [n, dst, fp, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        let v = f.vreg(Cls::V256);
        f.params = vec![n, dst, fp];
        f.rets.push(Cls::I);
        for _ in 0..4 { f.block(); }
        f.blocks[0].term = Term::Branch(n, 1, 3);
        f.blocks[1].insts = vec![Inst::VConst(v, 0x12345678), Inst::VStore(dst, 0, v), Inst::IBinI(IOp::Sub, U64, n, n, 1)];
        f.blocks[1].term = Term::Branch(n, 1, 2);
        f.blocks[2].insts.push(Inst::Call(Callee::Indirect(fp), vec![dst], vec![out]));
        f.blocks[2].term = Term::Ret(vec![out]);
        f.blocks[3].insts.push(Inst::TlsAddr(out, Sym::new(0)));
        f.blocks[3].term = Term::Ret(vec![out]);
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        options.cpu.avx = true;
        options.cpu.avx2 = true;
        let compile = |mode| compile_freq_with(&options, &f, &env, Some(&[1., 100., 1., 0.]), Dispatch::Legacy, None, |g, _| {
            g.emit_passes(&options, mode);
            assert!(g.tail.iter().any(Option::is_some));
        }).unwrap();
        let compact = compile(BranchMode::Compact);
        let legacy = compile(BranchMode::TwoPass);
        assert!(compact.code.len() <= legacy.code.len());
        for body in [&compact, &legacy] {
            let features = IrFeature::TailCall.bit() | IrFeature::SimdV256.bit() | IrFeature::TlsAccess.bit();
            assert_eq!(body.used_features & features, features);
            let code = &body.code[..body.text_len as usize];
            // The final stub jumps back to the instruction immediately after
            // the TLS zero check. That check must target the start of the stub.
            let dest = |at: usize| (at as i64 + 4 + i64::from(i32::from_le_bytes(code[at..at + 4].try_into().unwrap()))) as usize;
            assert_eq!(code[code.len() - 5], 0xe9);
            let back = dest(code.len() - 4);
            assert_eq!(&code[back - 6..back - 4], &[0x0f, 0x84]);
            let stub = dest(back - 4);
            assert!(stub >= back && stub < code.len() - 5);
            assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsSlow));
            #[cfg(all(target_arch = "x86_64", unix))]
            if std::is_x86_feature_detected!("avx2") {
                extern "sysv64" fn first(p: *const u32) -> u64 { unsafe { u64::from(*p) } }
                let code = crate::exec::Code::new(&body.code).unwrap();
                let run: extern "sysv64" fn(usize, *mut u32, usize) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let mut lanes = [0; 8];
                assert_eq!(run(3, lanes.as_mut_ptr(), first as *const () as usize), 0x12345678);
                assert_eq!(lanes, [0x12345678; 8]);
            }
        }
    }

    fn vector_body(f: &Func, flags: &[&str], high: bool) -> Compiled {
        f.verify().unwrap();
        let mut options = relax_session::Options::default();
        options.cpu.avx = true;
        options.cpu.avx512 = high;
        options.opt.push("+checkra".into());
        options.opt.extend(flags.iter().map(|s| s.to_string()));
        compile(&options, f, &Env::standalone(true)).unwrap()
    }

    #[test]
    fn multi_use_fconst_folds_across_a_call_and_compares_ordered() {
        let mut f = Func::new("float_pool".into(), 0);
        let [callback, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [k, x, a, b, c, d] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.params.push(callback);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts = vec![
            Inst::Fconst(k, 2.0f64.to_bits(), true), Inst::Call(Callee::Indirect(callback), vec![k], vec![x]),
            Inst::FBin(FOp::Add, true, a, k, x), Inst::FBin(FOp::Sub, true, b, a, k),
            Inst::FBin(FOp::Mul, true, c, k, b), Inst::FBin(FOp::Div, true, d, c, k),
            Inst::FCmp(Cond::Lt, true, result, d, k),
        ];
        f.blocks[0].pos = vec![0; 7];
        f.blocks[0].term = Term::Ret(vec![result]);
        for flags in [&[][..], &["-xfwin"][..]] {
            let body = vector_body(&f, flags, false);
            let text = &body.code[..body.text_len as usize];
            assert_eq!(text.windows(9).filter(|w| w[0] == 0xc4 && w[3] == 0x10 && w[4] & 0xc7 == 5).count(), 1, "only the callback argument needs a load");
            for op in [0x58, 0x5c, 0x59, 0x5e, 0x2e] {
                let at = text.windows(9).position(|w| w[0] == 0xc4 && w[3] == op && w[4] & 0xc7 == 5).expect("RIP operand");
                let pool = at + 9 + u32::from_le_bytes(text[at + 5..at + 9].try_into().unwrap()) as usize;
                assert_eq!(&body.code[pool..pool + 8], &2.0f64.to_le_bytes());
            }
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx") {
                extern "sysv64" fn half(x: f64) -> f64 { x / 2.0 }
                extern "sysv64" fn nan(_: f64) -> f64 { f64::NAN }
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the live mapping takes a SysV callback and returns an integer.
                let run: extern "sysv64" fn(extern "sysv64" fn(f64) -> f64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                assert_eq!((run(half), run(nan)), (1, 0));
            }
        }
    }

    #[test]
    fn int_to_float_unsigned_evex_and_sticky_fallback() {
        for wide in [false, true] {
            let mut f = Func::new("convert".into(), 0);
            let [x, bits] = std::array::from_fn(|_| f.vreg(Cls::I));
            let y = f.vreg(if wide { Cls::F64 } else { Cls::F32 });
            f.params.push(x);
            f.rets.push(Cls::I);
            f.block();
            f.blocks[0].insts = vec![Inst::Conv(Conv::IntToF(U64, wide), y, x), Inst::Conv(Conv::FToBits(wide), bits, y)];
            f.blocks[0].pos = vec![0; 2];
            f.blocks[0].term = Term::Ret(vec![bits]);
            for (avx, high) in [(false, false), (true, false), (true, true)] {
                let mut options = relax_session::Options::default();
                options.cpu.avx = avx;
                options.cpu.avx512 = high;
                options.opt.push("+checkra".into());
                let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                let text = &body.code[..body.text_len as usize];
                let pp = if wide { 3 } else { 2 };
                assert_eq!(x64_int_clobbers(&options, &f.blocks[0].insts[0]) == 0, high);
                assert_eq!(text.windows(6).filter(|w| w[0] == 0x62 && w[2] & 0x83 == 0x80 | pp && w[4] == 0x7b).count(), usize::from(high));
                assert_eq!(text.windows(5).any(|w| w[0] == 0xc4 && w[2] & 0x83 == 0x80 | pp && w[3] == 0x2a), avx && !high);
                #[cfg(target_arch = "x86_64")]
                if (!avx || std::is_x86_feature_detected!("avx")) && (!high || std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512vl")) {
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: the mapping stays live and implements this unary SysV signature.
                    let run: extern "sysv64" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for n in [0, 1, (1 << 63) - 1, 1 << 63, (1 << 63) + 1025, (1 << 63) + (1 << 39) + 1, u64::MAX] {
                        assert_eq!(run(n), if wide { (n as f64).to_bits() } else { u64::from((n as f32).to_bits()) });
                    }
                }
            }
        }
    }

    #[test]
    fn sse_sign_masks_are_aligned_m128_operands() {
        for wide in [false, true] {
            let mut f = Func::new("sign".into(), 0);
            let cls = if wide { Cls::F64 } else { Cls::F32 };
            let [x, a, b] = std::array::from_fn(|_| f.vreg(cls));
            f.params.push(x);
            f.rets.push(cls);
            f.block();
            f.blocks[0].insts = vec![Inst::FUnary(FUn::Abs, wide, a, x), Inst::FUnary(FUn::Neg, wide, b, a)];
            f.blocks[0].pos = vec![0; 2];
            f.blocks[0].term = Term::Ret(vec![b]);
            let body = compile(&Default::default(), &f, &Env::standalone(true)).unwrap();
            let ins = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
            let sign = 1u128 << if wide { 63 } else { 31 };
            for (mnem, mask) in [("andpd", sign - 1), ("xorpd", sign)] {
                let pos = ins.iter().find(|i| i.mnem == mnem).unwrap().pc_ref.unwrap() as usize;
                assert_eq!(pos % 16, 0);
                assert_eq!(body.code[pos..pos + 16], mask.to_le_bytes());
            }
        }
    }

    /// Keep a wave of vectors live between successive lane operations. Save each result so the
    /// native check observes the untouched half of an insert, both splat lanes and NaN payloads.
    #[test]
    fn x64_avx_lane_pair_and_const_splat_avoid_gpr_roundtrip() {
        for high in [false, true] {
            let n = if high { 20 } else { 2 };
            let mut f = Func::new("pack_double_trees".into(), 0);
            let src = f.vreg(Cls::I);
            let dst = f.vreg(Cls::I);
            let callback = f.vreg(Cls::I);
            f.params = vec![src, dst, callback];
            let k = f.vreg(Cls::I);
            let four = f.vreg(Cls::V128);
            // Cheap constants live across a call are rematerialized at the reader.
            let mut insts = vec![Inst::Iconst(k, 4.0f64.to_bits() as i64), Inst::Call(Callee::Indirect(callback), vec![], vec![]), Inst::VX(VX::Splat(VW::D), four, k, k), Inst::VStore(dst, 0, four)];
            let xs: Vec<_> = (0..n).map(|i| {
                let x = f.vreg(Cls::F64);
                insts.push(Inst::Load(Mem::F64, x, src, (i * 8) as i32));
                x
            }).collect();
            let mut previous = vec![four; n];
            for stage in 0usize..8 {
                let mut next = Vec::new();
                for i in 0..n {
                    let d = f.vreg(Cls::V128);
                    let v = previous[i];
                    let op = match stage {
                        0 => VX::Splat(VW::D),
                        1 => VX::FromLo64,
                        2 => VX::Insert(VW::D, 1),
                        3 => VX::Insert(VW::D, 0),
                        4 => VX::FNeg(VW::D),
                        5 => VX::FAbs(VW::D),
                        6 => VX::FSqrt(VW::D, NanBits::Host),
                        _ => VX::FMinNum(VW::D),
                    };
                    if stage < 4 {
                        let t = f.vreg(Cls::I);
                        let x = xs[(i + stage.saturating_sub(1)) % n];
                        insts.push(Inst::Conv(Conv::FToBits(true), t, x));
                        if stage == 0 {
                            // The sinking pass closes this gap before lane fusion.
                            insts.push(Inst::VStore(dst, 0, four));
                        }
                        insts.push(if stage < 2 { Inst::VX(op, d, t, t) } else { Inst::VX(op, d, v, t) });
                    } else {
                        insts.push(Inst::VX(op, d, v, if stage == 7 { four } else { v }));
                    }
                    next.push(d);
                }
                // Every result is live here, including splats only observed by these stores.
                for (i, &v) in next.iter().enumerate() {
                    insts.push(Inst::VStore(dst, (16 * (1 + stage * n + i)) as i32, v));
                }
                previous = next;
            }
            // Read the high and low 64-bit lanes, and all four 32-bit lanes as floats.
            for (j, (w, lane)) in [(VW::D, 0), (VW::D, 1), (VW::S, 0), (VW::S, 1), (VW::S, 2), (VW::S, 3)].into_iter().enumerate() {
                for (i, &v) in previous.iter().enumerate() {
                    let wide = w == VW::D;
                    let t = f.vreg(Cls::I);
                    let d = f.vreg(if wide { Cls::F64 } else { Cls::F32 });
                    insts.extend([Inst::VX(VX::Extract(w, lane), t, v, v), Inst::Conv(Conv::BitsToF(wide), d, t),
                        Inst::Store(if wide { Mem::F64 } else { Mem::F32 }, dst, (16 * (1 + (8 + j) * n + i)) as i32, d)]);
                }
            }
            f.block();
            f.blocks[0].pos = vec![0; insts.len()];
            f.blocks[0].insts = insts;
            f.blocks[0].term = Term::Ret(vec![]);
            let body = vector_body(&f, &[], high);
            assert_eq!(body.used_features & IrFeature::SimdAvx512.bit() != 0, high);
            let code = &body.code[..body.text_len as usize];
            let decoded = crate::asm::dis_x64::decode(code, 0);
            let has = |name: &str| decoded.iter().any(|i| i.mnem == name);
            assert!(!has("pinsrq") && !has("pextrq"), "integer roundtrip");
            for name in ["vmovddup", "vunpcklpd", "vunpckhpd", "vsqrtpd", "vblendvpd"] {
                assert!(has(name), "missing {name} (high={high})");
            }
            assert!(has("vandpd") || has("vpandq"));
            assert!(decoded.iter().any(|i| i.mnem == "vmovddup" && i.pc_ref.is_some()), "constant splat is a pool load");
            if high {
                // Check the EVEX prefix and opcode at instruction boundaries. Several of the
                // EVEX forms use a different mandatory W bit than their VEX counterparts.
                let high_ops: std::collections::BTreeSet<_> = decoded.iter().filter_map(|i| {
                    let bytes = &code[i.off as usize..];
                    (bytes.len() >= 5 && bytes[0] == 0x62).then(|| (bytes[2] & 0x83, bytes[4]))
                }).collect();
                for (pp, op) in [(3, 0x12), (2, 0x7e), (1, 0x14), (1, 0x15), (1, 0x51), (1, 0xdb), (1, 0xef)] {
                    assert!(high_ops.contains(&(0x80 | pp, op)), "missing EVEX {pp}:{op:02x} in {high_ops:x?}");
                }
            }
            for flag in ["-lanemov", "-x64f64vec"] {
                let old = vector_body(&f, &[flag], high);
                let old = crate::asm::dis_x64::decode(&old.code[..old.text_len as usize], 0);
                assert!(old.iter().any(|i| i.mnem == "pextrq"), "{flag} restores integer extraction");
            }
            #[cfg(all(target_arch = "x86_64", unix))]
            if std::is_x86_feature_detected!("avx") && (!high || std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512vl")) {
                let mut input: Vec<_> = (0..n).map(|i| (i as f64 + 0.25).to_bits()).collect();
                for (dst, bits) in input.iter_mut().zip([f64::NEG_INFINITY.to_bits(), 0x7ff0_0000_0000_0123, (-0.0f64).to_bits(), 0, f64::INFINITY.to_bits(), f64::NAN.to_bits()]) {
                    *dst = bits;
                }
                let mut out = vec![[0u64; 2]; 1 + 14 * n];
                let executable = crate::exec::Code::new(&body.code).unwrap();
                extern "sysv64" fn noop() {}
                let run: extern "sysv64" fn(*const u64, *mut [u64; 2], extern "sysv64" fn()) = unsafe { std::mem::transmute(executable.ptr()) };
                run(input.as_ptr(), out.as_mut_ptr(), noop);
                assert_eq!(out[0], [4.0f64.to_bits(); 2]);
                for i in 0..n {
                    let (x, y, z) = (input[i], input[(i+1)%n], input[(i+2)%n]);
                    let neg = [z, y].map(|v| v ^ (1 << 63));
                    let abs = neg.map(|v| v & !(1 << 63));
                    let root = abs.map(|v| f64::from_bits(v).sqrt().to_bits());
                    let min = root.map(|v| if f64::from_bits(v) < 4.0 { v } else { 4.0f64.to_bits() });
                    for (stage, want) in [[x,x], [x,0], [x,y], [z,y], neg, abs, root, min].into_iter().enumerate() {
                        assert_eq!(out[1 + stage*n+i], want, "stage {stage}, lane pair {i}");
                    }
                    let [a,b] = min;
                    for (j, want) in [a,b,a & 0xffff_ffff,a >> 32,b & 0xffff_ffff,b >> 32].into_iter().enumerate() {
                        assert_eq!(out[1 + (8+j)*n+i][0], want, "extract {j} from pair {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn x64_avx_fminnum_fmaxnum_exact_nan_and_zero_semantics() {
        for w in [VW::S, VW::D] {
            for op in [VX::FMinNum(w), VX::FMaxNum(w)] {
                for alias in 0..3 {
                    let mut f = Func::new("minmax".into(), 0);
                    let [ap, bp, dp] = std::array::from_fn(|_| f.vreg(Cls::I));
                    f.params = vec![ap, bp, dp];
                    let a = f.vreg(Cls::V128);
                    let b = f.vreg(Cls::V128);
                    let d = match alias { 0 => a, 1 => b, _ => f.vreg(Cls::V128) };
                    let mut insts = vec![Inst::VLoad(a, ap, 0), Inst::VLoad(b, bp, 0), Inst::VX(op, d, a, b), Inst::VStore(dp, 0, d)];
                    // Keep both inputs live past the distinct result.
                    if alias == 2 { insts.extend([Inst::VStore(dp, 16, a), Inst::VStore(dp, 32, b)]); }
                    f.block();
                    f.blocks[0].pos = vec![0; insts.len()];
                    f.blocks[0].insts = insts;
                    f.blocks[0].term = Term::Ret(vec![]);
                    for off in [false, true] {
                        let body = vector_body(&f, if off { &["-x64f64vec"] } else { &[] }, false);
                        let code = &body.code[..body.text_len as usize];
                        let blend = if w == VW::D { "vblendvpd" } else { "vblendvps" };
                        assert_eq!(crate::asm::dis_x64::decode(code, 0).iter().filter(|i| i.mnem == blend).count(), usize::from(!off));
                        #[cfg(all(target_arch = "x86_64", unix))]
                        if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("sse4.1") {
                            let executable = crate::exec::Code::new(&body.code).unwrap();
                            let run: extern "sysv64" fn(*const u64, *const u64, *mut u64) = unsafe { std::mem::transmute(executable.ptr()) };
                            let values = if w == VW::D {
                                [0, 1 << 63, 0x7ff0_0000_0000_0001, 0x7ff8_0000_0000_1234, f64::INFINITY.to_bits(), (-2.0f64).to_bits()]
                            } else {
                                [0, 1 << 31, 0x7f80_0001, 0x7fc0_1234, f32::INFINITY.to_bits() as u64, (-2.0f32).to_bits() as u64]
                            };
                            let splat = |x| if w == VW::D { x } else { x | x << 32 };
                            let value = |x| if w == VW::D { f64::from_bits(x) } else { f32::from_bits(x as u32) as f64 };
                            for x in values {
                                for y in values {
                                    let (a, b) = ([splat(x), splat(y)], [splat(y), splat(x)]);
                                    let mut out = [0; 6];
                                    run(a.as_ptr(), b.as_ptr(), out.as_mut_ptr());
                                    let want = |x, y| {
                                        let (a,b) = (value(x),value(y));
                                        splat(if b.is_nan() || if op == VX::FMinNum(w) { a < b } else { a > b } { x } else { y })
                                    };
                                    assert_eq!(out[..2], [want(x,y), want(y,x)], "{op:?} alias={alias} off={off}");
                                    if alias == 2 { assert_eq!(out[2..], [a[0],a[1],b[0],b[1]]); }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn x64_fminmax_multi_def_and_param_fconst_keeps_nan_semantics() {
        let mut base = Func::new("fminmax".into(), 0);
        let flag = base.vreg(Cls::I);
        let [a, x, v, d] = std::array::from_fn(|_| base.vreg(Cls::F64));
        base.rets = vec![Cls::F64];
        for op in [FOp::Min, FOp::Max] {
            let one = Inst::Fconst(v, 1.0_f64.to_bits(), true);
            let minmax = Inst::FBin(op, true, d, a, v);
            let ret = Term::Ret(vec![d]);
            let cases = [
                ("move_or_const", vec![flag, a, x], vec![
                    (vec![], Term::Branch(flag, 1, 2)),
                    (vec![Inst::Mov(v, x)], Term::Jump(3)),
                    (vec![one.clone()], Term::Jump(3)),
                    (vec![minmax.clone()], ret.clone()),
                ], Some(1u64)),
                ("param_or_const", vec![flag, a, v], vec![
                    (vec![], Term::Branch(flag, 1, 2)),
                    (vec![one.clone()], Term::Jump(2)),
                    (vec![minmax.clone()], ret.clone()),
                ], Some(0u64)),
                ("single_const", vec![a], vec![(vec![one, minmax], ret)], None),
            ];
            for (name, params, blocks, nan_flag) in cases {
                let mut f = Func { name: name.into(), params, ..base.clone() };
                for (insts, term) in blocks {
                    let b = f.block() as usize;
                    f.blocks[b].pos = vec![0; insts.len()];
                    f.blocks[b].insts = insts;
                    f.blocks[b].term = term;
                }
                f.verify().unwrap();
                for avx in [false, true] {
                    let mut options = relax_session::Options::default();
                    options.opt.push("+checkra".into());
                    options.cpu.avx = avx;
                    let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                    let ins = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
                    let guard = if avx { "vblendvpd" } else { "andnpd" };
                    assert_eq!(ins.iter().filter(|i| i.mnem == guard).count(), usize::from(nan_flag.is_some()), "{name} {op:?} {guard}");
                    #[cfg(all(target_arch = "x86_64", unix))]
                    if let Some(flag) = nan_flag {
                        if !avx || std::is_x86_feature_detected!("avx") {
                            let code = crate::exec::Code::new(&body.code).unwrap();
                            let run: extern "sysv64" fn(u64, f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
                            assert_eq!(run(flag, 3.0, f64::NAN), 3.0, "{name} {op:?} avx={avx}");
                        }
                    }
                }
            }
        }
    }

    /// A counted loop whose never-run block (a jump back to the loop head) is last already:
    /// sink_cold_blocks has nothing to move, and the block still counts as sunk, so its jump
    /// closes no loop for loop_heads / fit_lens. Uncounted code and RELAX_OPT=-coldout: not sunk.
    #[test]
    fn cold_blocks_already_at_the_tail_count_as_sunk() {
        let build = |counted: bool| {
            let mut f = Func::new("cold_tail".into(), 0);
            let n = f.vreg(Cls::I);
            f.params = vec![n];
            f.rets = vec![Cls::I];
            let (i, more, rare, j) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let cnt = |c: f32| if counted { c } else { -1.0 };
            let mut block = |count: f32, insts: Vec<Inst>, term: Term| {
                let b = f.block() as usize;
                f.blocks[b].pos = vec![0; insts.len()];
                f.blocks[b].insts = insts;
                f.blocks[b].term = term;
                f.blocks[b].count = cnt(count);
            };
            // 0 entry, 1 head, 2 body, 3 exit, 4 the never-run re-entry of the head
            block(1.0, vec![Inst::Iconst(i, 0)], Term::Jump(1));
            block(100.0, vec![Inst::ICmp(Cond::Lt, false, more, i, n)], Term::Branch(more, 2, 3));
            block(100.0, vec![Inst::IBinI(IOp::Add, U64, j, i, 1), Inst::Mov(i, j), Inst::ICmpI(Cond::Eq, false, rare, i, -7)], Term::Branch(rare, 4, 1));
            block(1.0, vec![], Term::Ret(vec![i]));
            block(0.0, vec![], Term::Jump(1));
            f.verify().unwrap();
            f
        };
        let o = relax_session::Options::default();
        let f = build(true);
        assert!(crate::regalloc::sink_cold_blocks(&o, &f, None).is_none(), "the never-run block is last already");
        assert!(cold_already_sunk(&o, &f), "a counted function's never-run blocks at the tail are sunk");
        let mut off = relax_session::Options::default();
        off.opt.push("-coldout".into());
        assert!(!cold_already_sunk(&off, &f), "RELAX_OPT=-coldout: not sunk");
        assert!(!cold_already_sunk(&o, &build(false)), "uncounted code: not sunk");
        let mut options = relax_session::Options::default();
        options.cpu = detect_cpu(&options);
        options.opt.push("+checkra".into());
        assert!(compile(&options, &f, &Env::standalone(true)).is_ok(), "the counted loop compiles");
    }

    /// A domain-static leaf has no frame and keeps the base in a register: each address is one
    /// `lea` with the offset as its disp32 (an address before its symbol: the pool word), and
    /// `tls_slow` is called from a stub after the body, which makes the frame record that call
    /// needs. RELAX_OPT=-frameless keeps the frame.
    #[test]
    fn domain_leaf_is_frameless_with_its_tls_call_out_of_line() {
        let classes = [SymClass::Domain as u8; 2];
        let values = [16u64, 40];
        for frameless in [true, false] {
            let mut options = relax_session::Options::default();
            if !frameless {
                options.opt.push("-frameless".into());
            }
            let env = Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
            let body = compile(&options, &crate::rir::domain_leaf(2), &env).unwrap();
            let code = &body.code[..body.text_len as usize];
            // push rbp; mov rbp, rsp
            assert_eq!(code.starts_with(&[0x55, 0x48, 0x89, 0xe5]), !frameless, "prologue (frameless {frameless}): {:02x?}", &code[..8]);
            assert_eq!(body.frame_size, 0, "the domain base takes no frame word (frameless {frameless})");
            let of = |kind: RelocKind| body.relocs.iter().filter(|r| r.kind == kind).map(|r| r.target).collect::<Vec<_>>();
            let offsets: Vec<_> = of(RelocKind::Imm32).into_iter().filter(|r| matches!(r, Reloc::Sym(_))).collect();
            assert_eq!(offsets, [Reloc::Sym(Sym::new(0)), Reloc::Sym(Sym::new(1))], "offsets in lea");
            assert!(of(RelocKind::Pool64).contains(&Reloc::Sym(Sym::new(1).plus(-8))), "an address before its symbol keeps the pool word");
            // the body returns before the stub: `.. ret; [push rbp; mov rbp, rsp;] mov rax,
            // [rip + pool]; call rax; [pop rbp;] jmp back`
            let enter: &[u8] = if frameless { &[0xc3, 0x55, 0x48, 0x89, 0xe5, 0x48, 0x8b, 0x05] } else { &[0xc3, 0x48, 0x8b, 0x05] };
            let leave: &[u8] = if frameless { &[0xff, 0xd0, 0x5d, 0xe9] } else { &[0xff, 0xd0, 0xe9] };
            let at = code.windows(enter.len()).position(|w| w == enter).expect("the stub after the body's ret");
            assert_eq!(&code[at + enter.len() + 4..][..leave.len()], leave, "the stub's call and return (frameless {frameless})");
            assert_eq!(at + enter.len() + 4 + leave.len() + 4, code.len(), "the stub ends the text");
        }
    }

    /// A body of three integer arguments, compiled for this CPU with `opt`: its mnemonics, and
    /// on an x86-64 host its results for each of `inputs`.
    fn idiom(opt: &[&str], insts: impl FnOnce(&mut Func, [VReg; 3]) -> (Vec<Inst>, VReg), inputs: &[(u64, u64, u64)]) -> (Vec<String>, Vec<u64>) {
        let mut f = Func::new("idiom".into(), 0);
        let p = [f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I)];
        f.params = p.to_vec();
        f.rets.push(Cls::I);
        let (insts, result) = insts(&mut f, p);
        f.block();
        f.blocks[0].pos = vec![0; insts.len()];
        f.blocks[0].insts = insts;
        f.blocks[0].term = Term::Ret(vec![result]);
        f.verify().unwrap();
        let mut options = relax_session::Options::default();
        options.cpu = detect_cpu(&options);
        options.opt.push("+checkra".into());
        options.opt.extend(opt.iter().map(|s| s.to_string()));
        let body = compile(&options, &f, &Env::standalone(true)).unwrap();
        let mnemonics = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0).into_iter().map(|i| i.mnem).collect();
        #[cfg(all(target_arch = "x86_64", unix))]
        let results = {
            let code = crate::exec::Code::new(&body.code).unwrap();
            // SAFETY: the body takes three integers (addresses its caller owns) and returns one.
            let run: extern "sysv64" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            inputs.iter().map(|&(a, b, c)| run(a, b, c)).collect()
        };
        #[cfg(not(all(target_arch = "x86_64", unix)))]
        let results = {
            let _ = inputs;
            Vec::new()
        };
        (mnemonics, results)
    }

    fn count(m: &[String], what: &str) -> usize {
        m.iter().filter(|x| *x == what).count()
    }

    const W64: IntTy = IntTy { bits: 64, signed: false };
    const EDGES: [(u64, u64); 7] = [(0, 0), (1, 0), (0, 1), (u64::MAX, u64::MAX), (u64::MAX, 0), (0, u64::MAX), (1 << 63, (1 << 63) - 1)];

    /// A select takes the flags of its compare past an address step (`lea`) and a move; an
    /// instruction that sets flags, or writes an operand of the compare, makes the select
    /// compare again.
    #[test]
    fn select_flags_last_across_flag_neutral_instructions_only() {
        // r = ((a < b ? a : b) + (s from the instructions between)) ^ (a < b), plus c
        for (case, between, compares) in [("lea", 0usize, 1usize), ("xor", 1, 2), ("operand written", 2, 2)] {
            for opt in [&[][..], &["-selgap"][..]] {
                let inputs: Vec<(u64, u64, u64)> = EDGES.iter().map(|&(a, b)| (a, b, 100)).collect();
                let (m, got) = idiom(opt, |f, [a, b, c]| {
                    let (less, s, pick, t, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                    let step = match between {
                        0 => Inst::IBinI(IOp::Sub, W64, s, c, 8),
                        1 => Inst::IBin(IOp::Xor, W64, s, c, c),
                        _ => Inst::Mov(a, c),
                    };
                    let mut insts = vec![Inst::ICmp(Cond::Lt, false, less, a, b), step];
                    if between == 2 {
                        insts.push(Inst::Mov(s, c));
                    }
                    let sum = f.vreg(Cls::I);
                    // (c is read at the end: the step cannot write its register, so a subtraction
                    // is a lea)
                    insts.extend([Inst::SelCmp(pick, Cmp::R(Cond::Lt, false, a, b), a, b), Inst::IBin(IOp::Add, W64, t, pick, s), Inst::IBin(IOp::Xor, W64, sum, t, less), Inst::IBin(IOp::Add, W64, r, sum, c)]);
                    (insts, r)
                }, &inputs);
                let want_compares = if opt.is_empty() { compares } else { 2 };
                assert_eq!(count(&m, "cmp"), want_compares, "{case} {opt:?}: {m:?}");
                for (&(a, b, c), &r) in inputs.iter().zip(&got) {
                    let less = (a < b) as u64;
                    let (a2, s) = match between {
                        0 => (a, c - 8),
                        1 => (a, 0),
                        _ => (c, c),
                    };
                    let pick = if a2 < b { a2 } else { b };
                    assert_eq!(r, (pick.wrapping_add(s) ^ less).wrapping_add(c), "{case} {opt:?} of ({a}, {b})");
                }
            }
        }
    }

    /// `n + (a < b)` is `cmp; adc n, 0`, with no `setcc`: next to the compare, or moved down to
    /// it past a select on the same compare, whose flags it then takes. Every ordering of the
    /// operands, `>`, a constant bound and the u32 form add the same carry.
    #[test]
    fn a_carry_is_added_with_adc() {
        let x = [0u64, 7, u32::MAX as u64, u64::MAX];
        let inputs: Vec<(u64, u64, u64)> = EDGES.iter().flat_map(|&(a, b)| x.map(|c| (a, b, c))).collect();
        for (case, cond, bound, bits, apart) in [("lt", Cond::Lt, None, 64u8, false), ("gt", Cond::Gt, None, 64, false), ("lt 5", Cond::Lt, Some(5i64), 64, false), ("lt 0", Cond::Lt, Some(0), 64, false), ("u32", Cond::Lt, None, 32, false), ("past a select", Cond::Lt, None, 64, true)] {
            for opt in [&[][..], &["-adc"][..]] {
                let (m, got) = idiom(opt, |f, [a, b, c]| {
                    let (carry, r) = (f.vreg(Cls::I), f.vreg(Cls::I));
                    let compare = match bound {
                        Some(k) => Inst::ICmpI(cond, false, carry, a, k),
                        None => Inst::ICmp(cond, false, carry, a, b),
                    };
                    let it = IntTy { bits, signed: false };
                    let mut insts = vec![compare];
                    if apart {
                        let (pick, t) = (f.vreg(Cls::I), f.vreg(Cls::I));
                        insts.push(Inst::SelCmp(pick, Cmp::R(Cond::Lt, false, a, b), a, b));
                        insts.push(Inst::Mov(t, pick));
                        insts.push(Inst::IBin(IOp::Add, it, r, c, carry));
                        let sum = f.vreg(Cls::I);
                        insts.push(Inst::IBin(IOp::Add, W64, sum, r, t));
                        return (insts, sum);
                    }
                    insts.push(Inst::IBin(IOp::Add, it, r, c, carry));
                    (insts, r)
                }, &inputs);
                if opt.is_empty() {
                    assert_eq!((count(&m, "adc"), count(&m, "setb") + count(&m, "seta")), (1, 0), "{case}: {m:?}");
                    assert_eq!(count(&m, "cmp") + count(&m, "test"), 1, "{case}: one compare: {m:?}");
                } else {
                    assert_eq!(count(&m, "adc"), 0, "{case} -adc: {m:?}");
                }
                for (&(a, b, c), &r) in inputs.iter().zip(&got) {
                    let carry = match (bound, cond) {
                        (Some(k), _) => a < k as u64,
                        (None, Cond::Gt) => a > b,
                        (None, _) => a < b,
                    } as u64;
                    let sum = if bits == 32 { (c as u32).wrapping_add(carry as u32) as u64 } else { c.wrapping_add(carry) };
                    let want = if apart { sum.wrapping_add(a.min(b)) } else { sum };
                    assert_eq!(r, want, "{case} {opt:?} of ({a}, {b}, {c})");
                }
            }
        }
    }

    /// A multiply by 3, 5 or 9 is single-instruction `lea` in 64 and 32 bits, signed and
    /// unsigned; two-instruction multiples (12, 24) and other constants stay `imul`.
    #[test]
    fn small_multiplies_are_lea_and_shift() {
        let values = [0u64, 1, 5, 0x7fff_ffff, 0x8000_0000, u32::MAX as u64, 0x1234_5678_9abc_def0, u64::MAX];
        let inputs: Vec<(u64, u64, u64)> = values.iter().map(|&a| (a, 0, 0)).collect();
        for k in [3i64, 5, 9, 12, 24, 6, 10, 40, 72, 3 << 20, 7, 11, 25] {
            let lea = lea_multiple(k).is_some();
            assert_eq!(lea, [3, 5, 9].contains(&k), "{k}");
            for it in [W64, IntTy { bits: 32, signed: false }, IntTy { bits: 32, signed: true }] {
                let (m, got) = idiom(&[], |f, [a, _, _]| {
                    let r = f.vreg(Cls::I);
                    (vec![Inst::IBinI(IOp::Mul, it, r, a, k)], r)
                }, &inputs);
                assert_eq!(count(&m, "imul") == 0, lea, "x * {k} on {it:?}: {m:?}");
                for (&(a, _, _), &r) in inputs.iter().zip(&got) {
                    let want = match (it.bits, it.signed) {
                        (64, _) => a.wrapping_mul(k as u64),
                        (_, false) => (a as u32).wrapping_mul(k as u32) as u64,
                        (_, true) => (a as i32).wrapping_mul(k as i32) as i64 as u64,
                    };
                    // (a u32 operand's register is its zero-extension, an i32's its sign-extension)
                    if it.bits == 64 || a == if it.signed { a as i32 as i64 as u64 } else { a as u32 as u64 } {
                        assert_eq!(r, want, "{a:#x} * {k} on {it:?}");
                    }
                }
            }
        }
    }

    /// `IBinI(Div | Rem | MulHi)` has no immediate form: the constant goes to a register and the
    /// rdx:rax operation runs (never the group-1 fallback, which made `x / 89` into `x ^ 89`).
    /// The third argument arrives in rdx and is read after the operation, so the operation's
    /// own rax / rdx stay out of live values.
    #[test]
    fn ibin_imm_div_rem_mulhi_use_the_rdx_rax_forms() {
        const MIN_TOP: i64 = 0x8000_0000_0000_0003u64 as i64;
        let values = [0u64, 1, 100, 0x7fff_ffff, 0x8000_0000, u32::MAX as u64, 0x1234_5678_9abc_def0, (-12_345i64) as u64, 1 << 63, u64::MAX];
        let inputs: Vec<(u64, u64, u64)> = values.iter().map(|&a| (a, 0x55, 0xdead_beef_0000_0001)).collect();
        let cases: [(IOp, IntTy, &[i64]); 10] = [
            (IOp::Div, I32, &[10, -6, 89, -0x7fff_ffff]),
            (IOp::Rem, I32, &[10, -6, 89, 0x7fff_ffff]),
            (IOp::Div, U32, &[3, 89, 0xffff_fffb]),
            (IOp::Rem, U32, &[3, 89, 0xffff_fffb]),
            (IOp::Div, I64, &[-3, 89, 1 << 40, -(1 << 40), i64::MAX]),
            (IOp::Rem, I64, &[-3, 10, 1 << 40, i64::MIN]),
            (IOp::Div, U64, &[7, 89, MIN_TOP, -1, 1 << 40]),
            (IOp::Rem, U64, &[7, 100, MIN_TOP, -1]),
            (IOp::MulHi, I64, &[-5, 3, i64::MAX, i64::MIN, MIN_TOP]),
            (IOp::MulHi, U64, &[3, 1 << 40, MIN_TOP, -1]),
        ];
        for (op, it, ks) in cases {
            let ext = |v: u64| match (it.bits, it.signed) {
                (64, _) => v,
                (_, false) => v as u32 as u64,
                (_, true) => v as i32 as i64 as u64,
            };
            for &k in ks {
                let (m, got) = idiom(&[], |f, [a, b, c]| {
                    let [x, q, s, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                    let narrow = if it.bits < 64 { vec![Inst::Conv(Conv::IntToInt(it), x, a)] } else { vec![Inst::Mov(x, a)] };
                    let tail = [Inst::IBinI(op, it, q, x, k), Inst::IBin(IOp::Add, U64, s, q, b), Inst::IBin(IOp::Xor, U64, r, s, c)];
                    (narrow.into_iter().chain(tail).collect(), r)
                }, &inputs);
                let mnem = match (op, it.signed) {
                    (IOp::MulHi, false) => "mul",
                    (IOp::MulHi, true) => "imul",
                    (_, false) => "div",
                    (_, true) => "idiv",
                };
                assert_eq!(count(&m, mnem), 1, "{op:?} {it:?} {k}: {m:?}");
                for (&(a, b, c), &r) in inputs.iter().zip(&got) {
                    // (no signed MIN / -1: undefined)
                    let (x, y) = (ext(a), k as u64);
                    let q = match (op, it.signed) {
                        (IOp::MulHi, false) => ((x as u128 * y as u128) >> 64) as u64,
                        (IOp::MulHi, true) => ((x as i64 as i128 * k as i128) >> 64) as u64,
                        (IOp::Div, false) => x / y,
                        (IOp::Rem, false) => x % y,
                        (IOp::Div, true) => ext((x as i64).wrapping_div(k) as u64),
                        _ => ext((x as i64).wrapping_rem(k) as u64),
                    };
                    assert_eq!(r, ext(q).wrapping_add(b) ^ c, "{a:#x} {op:?} {k} on {it:?}");
                }
            }
        }
    }

    /// Dot products (VX3 SDot / UDot) have no x64 form here: legal.rs expands them (widening
    /// multiplies, or lane code with RELAX_OPT=-vxnative), which compute what rir_eval does.
    #[test]
    fn sdot_udot_legalize_to_what_rir_eval_computes() {
        use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
        let acc: Vec<u8> = [7i32, -9, i32::MAX, i32::MIN].iter().flat_map(|v| v.to_le_bytes()).collect();
        let bytes: Vec<u8> = (0..32u8).map(|k| k.wrapping_mul(37) ^ 0x5a).collect();
        let data = [&acc[..], &bytes[..]].concat();
        for op in [VX::SDot, VX::UDot] {
            let build = |f: &mut Func, [p, out, _]: [VReg; 3]| {
                let [c, a, b, d] = std::array::from_fn(|_| f.vreg(Cls::V128));
                let z = f.vreg(Cls::I);
                (vec![Inst::VLoad(c, p, 0), Inst::VLoad(a, p, 16), Inst::VLoad(b, p, 32), Inst::VX3(op, d, c, a, b), Inst::VStore(out, 0, d), Inst::Iconst(z, 0)], z)
            };
            let mut f = Func::new("dot".into(), 0);
            let params = [f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I)];
            f.params = params.to_vec();
            f.rets.push(Cls::I);
            let (insts, z) = build(&mut f, params);
            f.block();
            f.blocks[0].pos = vec![0; insts.len()];
            f.blocks[0].insts = insts;
            f.blocks[0].term = Term::Ret(vec![z]);
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(0)], bufs: vec![data.clone(), vec![0; 16]], ro: vec![] };
            let EvalOutcome::Return(_, mem) = eval(&f, &input) else { panic!("{op:?}: rir_eval did not return") };
            let lane = |k: usize| if op == VX::SDot { bytes[k] as i8 as i32 } else { bytes[k] as i32 };
            let want: Vec<u8> = (0..4)
                .flat_map(|i| (0..4).fold(i32::from_le_bytes(acc[4 * i..4 * i + 4].try_into().unwrap()), |s, j| s.wrapping_add(lane(4 * i + j).wrapping_mul(lane(16 + 4 * i + j)))).to_le_bytes())
                .collect();
            assert_eq!(mem.bufs[1], want, "rir_eval {op:?}");
            for flags in [&[][..], &["-vxnative"][..]] {
                let mut got = vec![0u8; 16];
                let (_, ret) = idiom(flags, build, &[(data.as_ptr() as u64, got.as_mut_ptr() as u64, 0)]);
                if cfg!(all(target_arch = "x86_64", unix)) {
                    assert_eq!(ret, [0]);
                    assert_eq!(got, want, "{op:?} {flags:?}");
                }
            }
        }
    }

    /// A byte splat is `vpbroadcastb` on an AVX2 CPU.
    #[test]
    fn a_byte_splat_broadcasts() {
        let mut out = [0u8; 16];
        let at = out.as_mut_ptr() as u64;
        let (m, got) = idiom(&[], |f, [a, dst, _]| {
            let v = f.vreg(Cls::V128);
            (vec![Inst::VX(VX::Splat(VW::B), v, a, a), Inst::VStore(dst, 0, v)], a)
        }, &[(0x1fe, at, 0)]);
        let options = relax_session::Options::default();
        let avx2 = detect_cpu(&options).avx2;
        assert_eq!((count(&m, "vpbroadcastb"), count(&m, "punpcklbw")), if avx2 { (1, 0) } else { (0, 1) }, "{m:?}");
        if !got.is_empty() {
            assert_eq!(out, [0xfe; 16], "every byte is the value's low byte");
        }
    }

    /// A load whose value is only byte-swapped is one `movbe` on a CPU that has it (a 16-bit one
    /// zero-extended), a load and a `bswap` otherwise; the value is the big-endian one either way.
    #[test]
    fn a_big_endian_load_is_movbe() {
        let bytes: [u8; 24] = std::array::from_fn(|i| (0x80 + 37 * i) as u8);
        let at = bytes.as_ptr() as u64;
        let has = detect_cpu(&relax_session::Options::default()).movbe;
        for n in [2u8, 4, 8] {
            for signed in [false, true] {
                for indexed in [false, true] {
                    for opt in [&[][..], &["-movbe"][..]] {
                        let inputs: Vec<(u64, u64, u64)> = (0..4).map(|i| if indexed { (at, i, 0) } else { (at + i, 0, 0) }).collect();
                        let (m, got) = idiom(opt, |f, [a, b, _]| {
                            let (t, s, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                            let load = if indexed { Inst::LoadX(Mem::Int(n, signed), t, a, b, 0, 3) } else { Inst::Load(Mem::Int(n, signed), t, a, 3) };
                            let mut insts = vec![load, Inst::IBit(BitOp::Bswap, s, t)];
                            if n < 8 {
                                insts.push(Inst::IBinI(IOp::Shr, W64, r, s, 64 - 8 * n as i64));
                            }
                            (insts, if n < 8 { r } else { s })
                        }, &inputs);
                        let fused = has && opt.is_empty();
                        // (asm::dis_x64 has no 66-prefixed `movbe`: it prints the 16-bit one as
                        // `.byte`, and the zero-extension follows it)
                        let name = if n == 2 { ".byte" } else { "movbe" };
                        assert_eq!((count(&m, name), count(&m, "bswap")), if fused { (1, 0) } else { (0, 1) }, "{n} bytes {opt:?}: {m:?}");
                        if fused && n == 2 {
                            assert_eq!(m.iter().position(|x| x == "movzx"), m.iter().position(|x| x == name).map(|at| at + 1), "{m:?}");
                        }
                        for (i, &r) in got.iter().enumerate() {
                            let want = bytes[i + 3..i + 3 + n as usize].iter().fold(0u64, |v, &b| v << 8 | b as u64);
                            assert_eq!(r, want, "{n} bytes at {} signed {signed} indexed {indexed} {opt:?}", i + 3);
                        }
                    }
                }
            }
        }
        // a swapped value read again keeps its load and swap
        let (m, got) = idiom(&[], |f, [a, _, _]| {
            let (t, s, r, sum) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            (vec![Inst::Load(Mem::Int(4, false), t, a, 0), Inst::IBit(BitOp::Bswap, s, t), Inst::IBinI(IOp::Shr, W64, r, s, 32), Inst::IBin(IOp::Add, W64, sum, r, s)], sum)
        }, &[(at, 0, 0)]);
        assert_eq!(count(&m, "movbe"), 0, "{m:?}");
        for &r in &got {
            let v = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64;
            assert_eq!(r, v + (v << 32));
        }
    }

    /// A float LoadX read once by the next FBin or FMA is that instruction's memory operand,
    /// `[base + index * 8]` (`vmulsd xd, xa, [rbx + r12 * 8]`), also when the other operand comes
    /// back from the frame (kept across a call; `-xfwin`: reloaded inside the operation itself):
    /// the reload is emitted before the index is set, so it never takes the index.
    #[test]
    fn indexed_float_load_is_the_next_operations_memory_operand() {
        for fma in [false, true] {
            for spill in [false, true] {
                for opt in [&[][..], &["-xfwin"][..]] {
                    // x = half(); [y = half();] d = x * xs[i] (fma: + y), [+ y]
                    let mut f = Func::new("loadx_fbin".into(), 0);
                    let [base, idx, cb, bits] = std::array::from_fn(|_| f.vreg(Cls::I));
                    let [x, y, t, d, r] = std::array::from_fn(|_| f.vreg(Cls::F64));
                    f.params = vec![base, idx, cb];
                    f.rets.push(Cls::I);
                    f.block();
                    let mut insts = vec![Inst::Call(Callee::Indirect(cb), vec![], vec![x])];
                    if spill || fma {
                        insts.push(Inst::Call(Callee::Indirect(cb), vec![], vec![y]));
                    }
                    insts.push(Inst::LoadX(Mem::F64, t, base, idx, 3, 0));
                    insts.push(if fma { Inst::FMulAdd(false, false, true, d, t, x, y) } else { Inst::FBin(FOp::Mul, true, d, x, t) });
                    let out = if spill && !fma {
                        insts.push(Inst::FBin(FOp::Add, true, r, d, y));
                        r
                    } else {
                        d
                    };
                    insts.push(Inst::Conv(Conv::FToBits(true), bits, out));
                    f.blocks[0].pos = vec![0; insts.len()];
                    f.blocks[0].insts = insts;
                    f.blocks[0].term = Term::Ret(vec![bits]);
                    let body = vector_body(&f, opt, false);
                    let ins = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
                    let what = format!("fma {fma} spill {spill} {opt:?}: {:?}", ins.iter().map(|i| format!("{} {}", i.mnem, i.ops)).collect::<Vec<_>>());
                    let indexed: Vec<&crate::asm::dis::Insn> = ins.iter().filter(|i| i.ops.contains("*8")).collect();
                    assert_eq!(indexed.len(), 1, "one indexed access: {what}");
                    assert!(if fma { indexed[0].mnem.starts_with("vfmadd") } else { indexed[0].mnem == "vmulsd" }, "the operation reads the element: {what}");
                    #[cfg(all(target_arch = "x86_64", unix))]
                    if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("fma") {
                        extern "sysv64" fn half() -> f64 {
                            0.5
                        }
                        let xs: [f64; 4] = [1.5, -2.0, 3.25, 8.0];
                        let code = crate::exec::Code::new(&body.code).unwrap();
                        // SAFETY: the live mapping takes an f64 array, an index into it and a SysV
                        // callback, and returns the result's bits.
                        let run: extern "sysv64" fn(u64, u64, extern "sysv64" fn() -> f64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        for (i, &v) in xs.iter().enumerate() {
                            let want = if spill || fma { 0.5 * v + 0.5 } else { 0.5 * v };
                            assert_eq!(f64::from_bits(run(xs.as_ptr() as u64, i as u64, half)), want, "{what}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn widening_sum_preserves_observable_pairs() {
        let mut f = Func::new("pair_sum".into(), 0);
        let (src, dst, sum) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (input, pairs) = (f.vreg(Cls::V128), f.vreg(Cls::V128));
        f.params.extend([src, dst]);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts = vec![Inst::VLoad(input, src, 0),
            Inst::VX(VX::PairAddLongU(VW::S), pairs, input, input),
            Inst::VX(VX::AddAcross(VW::D), sum, pairs, pairs)];
        f.blocks[0].term = Term::Ret(vec![sum]);
        assert!(widen_sum_reductions(&mut f.clone()), "only the total is observed");
        f.blocks[0].insts.push(Inst::VStore(dst, 0, pairs));
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        assert!(!widen_sum_reductions(&mut f), "the store observes both adjacent pairs");
        #[cfg(all(target_arch = "x86_64", unix))]
        {
            let input = [u32::MAX, 3, 0x8000_0000, 7];
            let mut output = [0u64; 2];
            let mut options = relax_session::Options::default();
            options.cpu = detect_cpu(&options);
            let body = compile(&options, &f, &Env::standalone(true)).unwrap();
            let code = crate::exec::Code::new(&body.code).unwrap();
            let run: extern "sysv64" fn(*const u32, *mut u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(input.as_ptr(), output.as_mut_ptr()), 0x1_8000_0009);
            assert_eq!(output, [0x1_0000_0002, 0x8000_0007]);
        }
    }

    /// A block entered both by falling through from an ALU op and by a jump must test its
    /// `x == 0` branch itself: the ALU op's ZF holds only on the fall-through edge (the jump
    /// arrives with its own compare's flags). shader_ir::ty crashed this way under O3 (a
    /// None read as Some, then a null dereference).
    #[test]
    fn merge_block_branch_tests_its_value() {
        let options = &relax_session::Options::default();
        let mut f = Func::new("merge".to_string(), 0);
        let (p, q) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p);
        f.params.push(q);
        f.rets.push(Cls::I);
        // b0: q != 0 ? b1 (x = [p], jumps to b3) : b2 (x = p + 12, falls through into b3)
        let (b0, b1, b2, b3, b4, b5) = (f.block(), f.block(), f.block(), f.block(), f.block(), f.block());
        let (c, x, z, one) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let u64t = IntTy { bits: 64, signed: false };
        let push = |f: &mut Func, b: u32, i: Inst| {
            f.blocks[b as usize].insts.push(i);
            f.blocks[b as usize].pos.push(0);
        };
        push(&mut f, b0, Inst::ICmpI(Cond::Ne, false, c, q, 0));
        f.blocks[b0 as usize].term = Term::Branch(c, b1, b2);
        push(&mut f, b1, Inst::Load(Mem::Int(8, false), x, p, 0));
        f.blocks[b1 as usize].term = Term::Jump(b3);
        push(&mut f, b2, Inst::IBinI(IOp::Add, u64t, x, p, 12));
        f.blocks[b2 as usize].term = Term::Jump(b3);
        push(&mut f, b3, Inst::ICmpI(Cond::Eq, false, z, x, 0));
        f.blocks[b3 as usize].term = Term::Branch(z, b4, b5);
        push(&mut f, b4, Inst::Iconst(one, 1));
        f.blocks[b4 as usize].term = Term::Ret(vec![one]);
        f.blocks[b5 as usize].term = Term::Ret(vec![x]);
        let env = Env::standalone(true);
        let r = compile(options, &f, &env).expect("compiles");
        let code = &r.code[..r.text_len as usize];
        // add r64, 12: REX.W(+B) 83 /0 ib
        let k = (0..code.len().saturating_sub(4)).find(|&k| (code[k] & 0xfa) == 0x48 && code[k + 1] == 0x83 && code[k + 2] & 0xf8 == 0xc0 && code[k + 3] == 12).expect("add r, 12");
        let next = &code[k + 4..];
        let jcc = next[0] & 0xf0 == 0x70 || (next[0] == 0x0f && next[1] & 0xf0 == 0x80);
        assert!(!jcc, "the merge block branches on the add's flags: {:02x?}", &code[k..(k + 12).min(code.len())]);
    }

    /// A 64-bit ALU op whose constant does not fit a sign-extended imm32 applies the whole
    /// constant. `x & 0xffff_ffff` in place was encoded `and r64, -1` (a no-op): a
    /// sign-extended i32 niche read back as `0xffff_ffff_ffff_ffff` never matched its None
    /// value, so csg_brep's `Option<PointClassLoc>` None was taken as Some under the JIT.
    #[test]
    fn wide_immediates_are_not_truncated() {
        let options = &relax_session::Options::default();
        let u64t = IntTy { bits: 64, signed: false };
        let cases: [(IOp, i64, fn(u64, u64) -> u64); 6] = [
            (IOp::And, 0xffff_ffff, |x, k| x & k),
            (IOp::And, 0x1_0000_00ff, |x, k| x & k),
            (IOp::Add, 1 << 40, |x, k| x.wrapping_add(k)),
            (IOp::Sub, 0x8000_0000, |x, k| x.wrapping_sub(k)),
            (IOp::Xor, 0xffff_ffff, |x, k| x ^ k),
            (IOp::Mul, 0x1_0000_0001, |x, k| x.wrapping_mul(k)),
        ];
        for (op, k, _want) in cases {
            // p = p op k in place (the result register is the operand's), returned
            let mut f = Func::new("wide".to_string(), 0);
            let p = f.vreg(Cls::I);
            f.params.push(p);
            f.rets.push(Cls::I);
            let b0 = f.block();
            f.blocks[b0 as usize].insts.push(Inst::IBinI(op, u64t, p, p, k));
            f.blocks[b0 as usize].pos.push(0);
            f.blocks[b0 as usize].term = Term::Ret(vec![p]);
            let env = Env::standalone(true);
            let r = compile(options, &f, &env).expect("compiles");
            let code = &r.code[..r.text_len as usize];
            // no REX.W 81 /n with an imm32 that is not k (the truncated constant)
            for i in 0..code.len().saturating_sub(6) {
                if code[i] & 0xf8 == 0x48 && code[i + 1] == 0x81 && code[i + 2] & 0xc0 == 0xc0 {
                    let imm = i32::from_le_bytes([code[i + 3], code[i + 4], code[i + 5], code[i + 6]]) as i64;
                    assert_eq!(imm, k, "{op:?} {k:#x}: imm32 {imm:#x} sign-extends to another constant: {code:02x?}");
                }
            }
            #[cfg(all(target_arch = "x86_64", unix))]
            {
                let c = crate::exec::Code::new(code).expect("executable memory");
                let run: extern "sysv64" fn(u64) -> u64 = unsafe { std::mem::transmute(c.ptr()) };
                for x in [0u64, 1, 0xffff_ffff, u64::MAX, 0x1234_5678_9abc_def0] {
                    assert_eq!(run(x), _want(x, k as u64), "{op:?} {x:#x} {k:#x}");
                }
            }
        }
    }

    /// A function of a pointer `p` and a count `n` (and a 256-bit value `v`), its blocks from
    /// `blocks`, compiled for an AVX2 CPU with `opt`: its instructions, per block its
    /// `ymm_clear_end`, and whether `v` is in a vector register.
    fn ymm_code(opt: &[&str], blocks: impl FnOnce(VReg, VReg, VReg) -> Vec<(Vec<Inst>, Term)>) -> (Vec<crate::asm::dis::Insn>, Vec<bool>, bool) {
        let mut f = Func::new("ymm".into(), 0);
        let (p, n, v) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V256));
        f.params = vec![p, n];
        for (insts, term) in blocks(p, n, v) {
            let b = f.block() as usize;
            f.blocks[b].pos = (1..=insts.len() as u64).collect();
            f.blocks[b].insts = insts;
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        let mut options = relax_session::Options::default();
        options.cpu.avx = true;
        options.cpu.avx2 = true;
        options.opt.push("+checkra".into());
        options.opt.extend(opt.iter().map(|s| s.to_string()));
        let mut seen = (Vec::new(), false);
        let body = compile_freq_with(&options, &f, &Env::standalone(true), None, Dispatch::Legacy, None, |g, mode| {
            g.emit_passes(&options, mode);
            seen = (g.ymm_clear_end.clone(), matches!(g.al.loc[v.0 as usize], Loc::Flt(_)));
        })
        .unwrap();
        (crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0), seen.0, seen.1)
    }

    /// The offsets of `what` in `code`.
    fn at(code: &[crate::asm::dis::Insn], what: &str) -> Vec<u32> {
        code.iter().filter(|i| i.mnem == what).map(|i| i.off).collect()
    }

    /// The loop of `code`: from the target of its one backward branch to that branch.
    fn loop_span(code: &[crate::asm::dis::Insn]) -> std::ops::RangeInclusive<u32> {
        let back: Vec<_> = code.iter().filter(|i| i.mnem != "call" && i.target.is_some_and(|t| t <= i.off as u64)).collect();
        assert_eq!(back.len(), 1, "one back edge: {:?}", code.iter().map(|i| i.text()).collect::<Vec<_>>());
        back[0].target.unwrap() as u32..=back[0].off
    }

    /// Why: one 256-bit block copy before a loop made the whole function `ymm`, and vec_extend's
    /// hot loop ran a vzeroupper before every memcpy call of every iteration. The upper state is
    /// cleared once before the loop, which does no ymm work, and nowhere in it.
    #[test]
    fn x64_vzeroupper_hoisted_before_non_ymm_loop() {
        let blocks = |p: VReg, n: VReg, v: VReg| vec![
            (vec![Inst::VLoad(v, p, 0), Inst::VStore(p, 32, v)], Term::Jump(1)),
            (vec![Inst::Call(Callee::Fn(7), vec![p], vec![]), Inst::IBinI(IOp::Sub, W64, n, n, 1)], Term::Branch(n, 1, 2)),
            (vec![], Term::Ret(vec![])),
        ];
        let (code, clear, _) = ymm_code(&[], blocks);
        let (vz, lp) = (at(&code, "vzeroupper"), loop_span(&code));
        assert!(clear[0], "the block entering the loop clears the upper state");
        assert_eq!(vz.len(), 1, "one vzeroupper, none at the call in the loop nor at the return: {vz:?}");
        assert!(vz[0] < *lp.start(), "before the loop ({vz:?}, loop {lp:?})");
        assert!(at(&code, "vmovups").iter().all(|&m| m < vz[0]), "after the 256-bit work");
        // RELAX_OPT=-ymmdirty: before the call in the loop and the return, as before
        let (code, clear, _) = ymm_code(&["-ymmdirty"], blocks);
        let (vz, lp) = (at(&code, "vzeroupper"), loop_span(&code));
        assert!(!clear.contains(&true), "-ymmdirty: no clearing ends");
        assert_eq!(vz.len(), 2, "-ymmdirty: at the call and the return");
        assert!(lp.contains(&vz[0]), "-ymmdirty: the call's in the loop");
    }

    /// The loop's own 256-bit work dirties the upper state on every iteration: its call keeps its
    /// vzeroupper, and none goes before the loop.
    #[test]
    fn x64_vzeroupper_retained_inside_ymm_loop_with_call() {
        let (code, clear, _) = ymm_code(&[], |p, n, v| vec![
            (vec![], Term::Jump(1)),
            (vec![Inst::VLoad(v, p, 0), Inst::VStore(p, 32, v), Inst::Call(Callee::Fn(7), vec![p], vec![]), Inst::IBinI(IOp::Sub, W64, n, n, 1)], Term::Branch(n, 1, 2)),
            (vec![], Term::Ret(vec![])),
        ]);
        let (vz, calls, lp) = (at(&code, "vzeroupper"), at(&code, "call"), loop_span(&code));
        assert!(!clear.contains(&true), "no clearing end: the loop does ymm work");
        assert_eq!(vz.len(), 1, "the call's, none at the return (the call left it clean): {vz:?}");
        assert!(lp.contains(&vz[0]) && vz[0] < calls[0], "in the loop, before its call ({vz:?}, call {calls:?}, loop {lp:?})");
    }

    /// A vzeroupper cuts the upper half of every ymm register: a block whose 256-bit value is
    /// live in one into the loop (read after it) does not clear the state before the loop.
    #[test]
    fn x64_vzeroupper_not_hoisted_when_v256_live_across_loop() {
        for call in [true, false] {
            let (code, clear, in_reg) = ymm_code(&[], |p, n, v| {
                let mut body = vec![Inst::IBinI(IOp::Sub, W64, n, n, 1)];
                if call {
                    body.insert(0, Inst::Call(Callee::Fn(7), vec![p], vec![]));
                }
                vec![
                    (vec![Inst::VLoad(v, p, 0)], Term::Jump(1)),
                    (body, Term::Branch(n, 1, 2)),
                    (vec![Inst::VStore(p, 32, v)], Term::Ret(vec![])),
                ]
            });
            if !call {
                assert!(in_reg, "the value stays in its register over the loop (the case this test is for)");
            }
            if in_reg {
                assert!(!clear[0], "call {call}: no vzeroupper ends the block that keeps v live");
                let (vz, lp) = (at(&code, "vzeroupper"), loop_span(&code));
                assert!(vz.iter().all(|&z| z > *lp.start() || code.iter().any(|i| i.mnem == "call" && i.off > z && i.off < *lp.start())), "call {call}: none between v's load and the loop ({vz:?}, loop {lp:?})");
            }
        }
    }

    /// A call clears the upper state, and what the next call sees is what ran since: a 256-bit
    /// value restored after the first call (its register live across both) dirties it again, and
    /// so does an `asm!` block.
    #[test]
    fn x64_vzeroupper_emitted_after_post_call_v256_restore_and_asm() {
        // (-saveskip: every save restored after its call, the restore this test is about)
        let (code, _, in_reg) = ymm_code(&["-saveskip"], |p, n, v| {
            let asm = Inst::Call(Callee::Asm(Box::new(AsmBlock::opaque(vec![]))), vec![], vec![]);
            vec![(vec![
                Inst::VLoad(v, p, 0),
                Inst::Call(Callee::Fn(7), vec![p], vec![]),
                Inst::Call(Callee::Fn(8), vec![p], vec![]),
                Inst::VStore(p, 32, v),
                Inst::Call(Callee::Fn(9), vec![p], vec![]),
                asm,
                Inst::Call(Callee::Fn(10), vec![p], vec![]),
                // (no sibling call: the last call returns here)
                Inst::Store(Mem::Int(8, false), p, 0, n),
            ], Term::Ret(vec![]))]
        });
        let (vz, calls) = (at(&code, "vzeroupper"), at(&code, "call"));
        assert_eq!(calls.len(), 4);
        let before = |k: usize| vz.iter().any(|&z| z < calls[k] && (k == 0 || z > calls[k - 1]));
        assert!(before(0), "the first call: after the 256-bit load");
        assert_eq!(before(1), in_reg, "the second call: after the first's 256-bit restore (v in a register: {in_reg})");
        assert!(before(2), "the third call: after the 256-bit store");
        assert!(before(3), "the last call: after the asm! block");
        assert!(vz.iter().all(|&z| z < calls[3]), "none at the return: the last call left the state clean");
    }

    /// Why: a pool record's ABI flags are the extensions its code uses, within those of the CPU it
    /// is built for. Scalar code uses none on a CPU that has them all; a 256-bit body uses AVX2
    /// only where the CPU has it and is its 128-bit halves elsewhere; an encoding beyond the CPU
    /// shows (`isa_excess`).
    #[test]
    fn x64_isa_is_what_the_code_uses() {
        use relax_session::options::CpuFeatures;
        let all = CpuFeatures { avx: true, bmi2: true, popcnt: true, lzcnt: true, bmi1: true, fma: true, avx2: true, avx512: true, movbe: true, ..Default::default() };
        let avx = CpuFeatures { avx: true, ..Default::default() };
        let isa = |cpu: CpuFeatures, vector: bool| {
            let mut f = Func::new("isa".into(), 0);
            let p = f.vreg(Cls::I);
            f.params = vec![p];
            let b = f.block() as usize;
            f.blocks[b].insts = if vector {
                let [x, y] = [f.vreg(Cls::V256), f.vreg(Cls::V256)];
                vec![Inst::VLoad(x, p, 0), Inst::VX(VX::Add(VW::S), y, x, x), Inst::VStore(p, 32, y)]
            } else {
                let [x, y] = [f.vreg(Cls::I), f.vreg(Cls::I)];
                vec![Inst::Load(Mem::Int(8, false), x, p, 0), Inst::IBin(IOp::Add, W64, y, x, x), Inst::Store(Mem::Int(8, false), p, 8, y)]
            };
            f.blocks[b].pos = vec![1; f.blocks[b].insts.len()];
            f.blocks[b].term = Term::Ret(vec![]);
            f.verify().unwrap();
            let mut options = relax_session::Options::default();
            options.cpu = cpu;
            let used = compile_isa_with(&options, &f, &Env::standalone(true), None, Dispatch::Legacy, None, |g, mode| g.emit_passes(&options, mode)).unwrap().1;
            assert!(isa_excess(&options.cpu, &used).is_empty(), "{used:?}");
            used
        };
        assert_eq!(isa(all, false), CpuFeatures::default());
        let wide = isa(all, true);
        assert!(wide.avx && wide.avx2 && !wide.fma && !wide.bmi1 && !wide.bmi2 && !wide.popcnt && !wide.lzcnt && !wide.movbe, "{wide:?}");
        assert!(!isa(avx, true).avx2);
        assert_eq!(isa(CpuFeatures::default(), true), CpuFeatures::default());
        // a synthetic leak: vpaddd ymm (AVX2) in code for an AVX CPU; vxorps ymm is AVX's
        let mut a = Asm::default();
        a.vex_l(1, 1, false, true, 0xfe, 0, 1, 2);
        assert_eq!(isa_excess(&avx, &a.isa), ["avx2"]);
        let mut a = Asm::default();
        a.vex_l(0, 1, false, true, 0x57, 0, 1, 2);
        assert!(isa_excess(&avx, &a.isa).is_empty());
    }
}

/// Detect the effective JIT capabilities before the driver freezes Options.
/// rustc: compiler/rustc_session/src/session.rs:91-93 (target and options).
pub fn detect_cpu(options: &relax_session::Options) -> relax_session::options::CpuFeatures {
    #[cfg(target_arch = "x86_64")]
    {
        let mut cpu = relax_session::options::CpuFeatures::default();
        cpu.avx = !options.no_avx && std::is_x86_feature_detected!("avx");
        cpu.movbe = !options.no_bitops && std::is_x86_feature_detected!("movbe");
        cpu.bmi2 = !options.no_bmi2 && std::is_x86_feature_detected!("bmi2");
        cpu.popcnt = !options.no_bitops && std::is_x86_feature_detected!("popcnt");
        cpu.lzcnt = !options.no_bitops && std::is_x86_feature_detected!("lzcnt");
        cpu.bmi1 = !options.no_bitops && std::is_x86_feature_detected!("bmi1");
        cpu.fma = cpu.avx && std::is_x86_feature_detected!("fma");
        cpu.avx2 = cpu.avx && std::is_x86_feature_detected!("avx2");
        cpu.avx512 = cpu.avx && !options.no_avx512 && std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512vl");
        cpu.avx512bw = cpu.avx512 && std::is_x86_feature_detected!("avx512bw");
        cpu.avx512dq = cpu.avx512 && std::is_x86_feature_detected!("avx512dq");
        cpu
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = options;
        relax_session::options::CpuFeatures::default()
    }
}
