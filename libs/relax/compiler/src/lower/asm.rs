//! `asm!` (blocked by `--no-asm`; typeck reports it): the block is assembled here, with
//! its operands in registers chosen for it, into one `Callee::Asm` call whose arguments are the
//! inputs and whose results are the outputs (rir AsmBlock). Semantics follow the Reference
//! (inline-assembly.md) and rustc_builtin_macros/src/asm.rs + rustc_target/src/asm/{x86,aarch64}.rs:
//! register classes and the registers they hold, the registers no operand may name, template
//! modifiers and their defaults, `clobber_abi` sets, `noreturn`.
//!
//! Register choice: every register operand gets its own register (an `inout` one register for
//! both directions), explicit ones first; class operands take the first free register of the
//! class, caller-saved before callee-saved, the backend's scratch registers last. The register
//! allocator keeps all other values out of the block's registers (AsmBlock::regs), so the
//! backend only moves inputs in and outputs out. An opmask operand (`kreg`, AVX-512 k1..k7) takes
//! its value through a general register of its own: the block starts with `kmov k, r` for its
//! input and ends with `kmov r, k` for its output, so k registers stay out of the allocator.

use super::*;
use relax_backend::asm::{self as rasm, TargetArch as Arch, Arg, PReg, Piece};
use relax_backend::rir::{AsmBlock, AsmMemContract, ASM_NORETURN as R_NORETURN, ASM_NOMEM as R_NOMEM, ASM_NOSTACK as R_NOSTACK, ASM_PRESERVES_FLAGS as R_PF, ASM_PURE as R_PURE, ASM_READONLY as R_READONLY, ASM_REGISTER_ONLY as R_REGISTER_ONLY};

/// A register class of the host's architecture (rustc_target asm/{x86,aarch64}.rs `def_reg_class!`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    X86Reg,
    X86RegAbcd,
    X86RegByte,
    X86Xmm,
    X86Ymm,
    X86Zmm,
    /// k1..k7; the value passes through a general register (module doc)
    X86Kreg,
    A64Reg,
    A64Vreg,
    A64VregLow16,
}

impl Class {
    fn parse(arch: Arch, name: &str) -> Result<Class, String> {
        Ok(match (arch, name) {
            (Arch::X64, "reg") => Class::X86Reg,
            (Arch::X64, "reg_abcd") => Class::X86RegAbcd,
            (Arch::X64, "reg_byte") => Class::X86RegByte,
            (Arch::X64, "xmm_reg") => Class::X86Xmm,
            (Arch::X64, "ymm_reg") => Class::X86Ymm,
            (Arch::X64, "zmm_reg") => Class::X86Zmm,
            (Arch::X64, "kreg") => Class::X86Kreg,
            (Arch::X64, "kreg0") => return Err("register class `kreg0` can only be used as a clobber, not as an input or output".to_string()),
            (Arch::X64, "mmx_reg" | "x87_reg" | "tmm_reg") => return Err(format!("register class `{}` is not supported by Relax's assembler yet", name)),
            (Arch::Arm64, "reg") => Class::A64Reg,
            (Arch::Arm64, "vreg") => Class::A64Vreg,
            (Arch::Arm64, "vreg_low16") => Class::A64VregLow16,
            (Arch::Arm64, "preg") => return Err("register class `preg` can only be used as a clobber, not as an input or output".to_string()),
            _ => return Err(format!("invalid register class `{}`: unknown register class", name)),
        })
    }
    /// The template modifier a placeholder of this class prints with when it names none
    /// (rustc_target asm `default_modifier` / the AsmPrinter's default): x86-64 `reg` the 64-bit
    /// name, `reg_byte` the low byte, `xmm_reg` / `ymm_reg` their own width; arm64 `reg` the x
    /// name, `vreg` the v name. (A `kreg` placeholder names its opmask register.)
    fn default_modifier(self) -> char {
        match self {
            Class::X86Reg | Class::X86RegAbcd | Class::X86Kreg => 'r',
            Class::X86RegByte => 'l',
            Class::X86Xmm => 'x',
            Class::X86Ymm => 'y',
            Class::X86Zmm => 'z',
            Class::A64Reg => 'x',
            Class::A64Vreg | Class::A64VregLow16 => 'v',
        }
    }
    /// The modifiers the class takes (rustc_target asm `valid_modifiers`).
    fn modifiers(self) -> &'static [char] {
        match self {
            Class::X86Reg => &['l', 'x', 'e', 'r'],
            Class::X86RegAbcd => &['l', 'h', 'x', 'e', 'r'],
            Class::X86RegByte | Class::X86Kreg => &[],
            Class::X86Xmm | Class::X86Ymm | Class::X86Zmm => &['x', 'y', 'z'],
            Class::A64Reg => &['w', 'x'],
            Class::A64Vreg | Class::A64VregLow16 => &['b', 'h', 's', 'd', 'q', 'v'],
        }
    }
    /// The registers the class allocates from, in the order they are taken (see the module doc;
    /// `kreg`: the general register its value passes through).
    fn candidates(self) -> Vec<PReg> {
        let ints = |v: &[u8]| v.iter().map(|&n| PReg::int(n)).collect::<Vec<_>>();
        let vecs = |v: &[u8]| v.iter().map(|&n| PReg::vec(n)).collect::<Vec<_>>();
        match self {
            // rax rcx rdx rsi rdi r8 r9, r10 r11 (backend scratch), r12..r15 (callee-saved);
            // rbx, rbp, rsp are not operands
            Class::X86Reg | Class::X86RegByte | Class::X86Kreg => ints(&[0, 1, 2, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
            Class::X86RegAbcd => ints(&[0, 1, 2]),
            Class::X86Xmm | Class::X86Ymm => vecs(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
            // zmm16..31 (EVEX-only, as their moves are) after the 16 every vector code has
            Class::X86Zmm => vecs(&(0..32).collect::<Vec<u8>>()),
            // x0..x13 x15 (caller-saved; x14 / x15 / x16 / x17 are backend scratch, last), x20..x28
            // (callee-saved); x18 (platform), x19 (LLVM), x29 (fp), x30 (lr) are not taken
            Class::A64Reg => ints(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 20, 21, 22, 23, 24, 25, 26, 27, 28]),
            Class::A64Vreg => vecs(&[0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 8, 9, 10, 11, 12, 13, 14, 15]),
            Class::A64VregLow16 => vecs(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
        }
    }
}

/// An explicit register operand (`in("rdi")`): the register, or rustc's error for the names no
/// operand may use.
fn explicit_reg(arch: Arch, name: &str, _reserved_x18: bool) -> Result<PReg, String> {
    let l = name.to_ascii_lowercase();
    match arch {
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        Arch::X64 => {
            match l.as_str() {
                "bp" | "bpl" | "ebp" | "rbp" => return Err("invalid register `rbp`: the frame pointer cannot be used as an operand for inline asm".to_string()),
                "sp" | "spl" | "esp" | "rsp" => return Err("invalid register `rsp`: the stack pointer cannot be used as an operand for inline asm".to_string()),
                "ip" | "eip" | "rip" => return Err("invalid register `rip`: the instruction pointer cannot be used as an operand for inline asm".to_string()),
                "bx" | "bl" | "bh" | "ebx" | "rbx" => return Err(format!("invalid register `{}`: rbx is used internally by LLVM and cannot be used as an operand for inline asm", name)),
                _ => {}
            }
            match rasm::x64::parse_reg(&l) {
                Some((r, _, _)) => Ok(r),
                None => Err(format!("invalid register `{}`: unknown register", name)),
            }
        }
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        Arch::Arm64 => {
            match l.as_str() {
                "x19" | "w19" => return Err(format!("invalid register `{}`: x19 is used internally by LLVM and cannot be used as an operand for inline asm", name)),
                "x29" | "w29" | "fp" | "wfp" => return Err(format!("invalid register `{}`: the frame pointer cannot be used as an operand for inline asm", name)),
                "sp" | "wsp" => return Err(format!("invalid register `{}`: the stack pointer cannot be used as an operand for inline asm", name)),
                "xzr" | "wzr" => return Err(format!("invalid register `{}`: the zero register cannot be used as an operand for inline asm", name)),
                "x18" | "w18" if _reserved_x18 => return Err(format!("invalid register `{}`: x18 is a reserved register on this target", name)),
                _ => {}
            }
            match rasm::arm64::parse_reg(&l) {
                Some((r, _)) => Ok(r),
                None => Err(format!("invalid register `{}`: unknown register", name)),
            }
        }
        #[cfg(not(feature = "cross-backends"))]
        _ => Err(format!("no assembler for {arch:?} in this build")),
    }
}

/// An x86-64 opmask register's number (`k0`..`k7`).
fn opmask_reg(arch: Arch, name: &str) -> Option<u8> {
    let n = name.to_ascii_lowercase().strip_prefix('k')?.parse::<u8>().ok()?;
    (arch == Arch::X64 && n < 8 && name.len() == 2).then_some(n)
}

/// The registers `clobber_abi(abi)` clobbers (rustc_target asm/mod.rs InlineAsmClobberAbi
/// clobbered_regs) as a mask (PReg::bit).
fn clobber_abi_mask(arch: Arch, bits: u32, format: rasm::Format, reserved_x18: bool, no_vec: bool) -> u64 {
    let mut m = 0u64;
    let int = |l: &[u8]| l.iter().fold(0u64, |a, &n| a | 1 << n);
    let all_vec = if no_vec { 0 } else { 0xffff_ffffu64 << 32 };
    match arch {
        Arch::X64 => {
            let sysv = int(&[0, 1, 2, 6, 7, 8, 9, 10, 11]) | all_vec;
            let win = int(&[0, 1, 2, 8, 9, 10, 11]) | all_vec;
            if bits & ASM_CLOBBER_C != 0 {
                m |= if format == rasm::Format::Coff { win } else { sysv };
            }
            if bits & ASM_CLOBBER_SYSV64 != 0 {
                m |= sysv;
            }
            if bits & ASM_CLOBBER_WIN64 != 0 {
                m |= win;
            }
        }
        Arch::Arm64 => {
            if bits & (ASM_CLOBBER_C | ASM_CLOBBER_SYSV64 | ASM_CLOBBER_WIN64) != 0 {
                m |= int(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 30]) | all_vec;
                if !reserved_x18 {
                    m |= 1 << 18;
                }
            }
        }
    }
    m
}

/// How an operand's value sits in its register.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rep {
    /// an integer / pointer of `bits` (signed?): an I vreg
    Int(u8, bool),
    /// f32 / f64: an F32 / F64 vreg
    Float(bool),
    /// a 16-byte vector in memory: a V128 vreg
    V128,
    /// an 8-byte vector in memory: the low half of a vector register (an F64 vreg)
    V64,
}

impl<'a> Lcx<'a> {
    /// The register form of a value of type `t`, or rustc's error for a type the asm block takes
    /// in no register.
    fn asm_rep(&mut self, t: TyId) -> Result<Rep, String> {
        let k = self.kind(t);
        Ok(match k {
            TyKind::Int(p) => {
                let (bits, signed) = match p {
                    Prim::I8 => (8, true),
                    Prim::I16 => (16, true),
                    Prim::I32 => (32, true),
                    Prim::I64 | Prim::Isize => (64, true),
                    Prim::U8 => (8, false),
                    Prim::U16 => (16, false),
                    Prim::U32 => (32, false),
                    Prim::U64 | Prim::Usize => (64, false),
                    _ => return Err("cannot use value of type `i128`/`u128` for inline assembly".to_string()),
                };
                Rep::Int(bits, signed)
            }
            TyKind::Float(p) => match p {
                Prim::F32 => Rep::Float(false),
                Prim::F64 => Rep::Float(true),
                _ => return Err("this float type is not supported in inline assembly by Relax".to_string()),
            },
            TyKind::Ptr(..) | TyKind::Ref(..) | TyKind::FnPtr(..) if !self.unsized_ty(t) || false => {
                if let TyKind::Ptr(_, inner) | TyKind::Ref(_, inner, _) = k {
                    if self.unsized_ty(inner) {
                        return Err("cannot use value of a wide pointer type for inline assembly".to_string());
                    }
                }
                Rep::Int(64, false)
            }
            _ => {
                let l = self.layout(t);
                let size = l.size;
                match (self.simd_lanes(t), size) {
                    (true, 16) => Rep::V128,
                    (true, 8) => Rep::V64,
                    (true, 32 | 64) => {
                        let s = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                        return Err(format!("cannot use value of type `{}` for inline assembly: Relax passes vectors of at most 16 bytes in registers", s));
                    }
                    _ => {
                        let s = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                        return Err(format!("cannot use value of type `{}` for inline assembly: only integers, floats, SIMD vectors, pointers and function pointers can be used as arguments for inline assembly", s));
                    }
                }
            }
        })
    }

    /// Whether `t` is a `#[repr(simd)]` vector.
    fn simd_lanes(&mut self, t: TyId) -> bool {
        self.simd_shape(t).is_some()
    }

    /// rustc_target `supported_types` per class, as far as the representation tells.
    fn asm_type_ok(&self, c: Class, r: Rep) -> bool {
        match (c, r) {
            (Class::X86RegByte, Rep::Int(8, _)) => true,
            (Class::X86RegByte, _) => false,
            (Class::X86Reg | Class::X86RegAbcd, Rep::Int(b, _)) => b >= 16,
            (Class::X86Reg | Class::X86RegAbcd, Rep::Float(_)) => true,
            (Class::X86Reg | Class::X86RegAbcd, _) => false,
            (Class::X86Xmm, Rep::Int(b, _)) => b >= 32,
            (Class::X86Xmm, Rep::Float(_) | Rep::V128) => true,
            (Class::X86Xmm, Rep::V64) => false,
            (Class::X86Ymm | Class::X86Zmm, Rep::Int(b, _)) => b >= 32,
            (Class::X86Ymm | Class::X86Zmm, Rep::Float(_) | Rep::V128) => true,
            (Class::X86Ymm | Class::X86Zmm, _) => false,
            (Class::X86Kreg, Rep::Int(..)) => true,
            (Class::X86Kreg, _) => false,
            (Class::A64Reg, Rep::Int(..) | Rep::Float(_)) => true,
            (Class::A64Reg, _) => false,
            (Class::A64Vreg | Class::A64VregLow16, _) => true,
        }
    }

    /// The input vreg for `v` of representation `r` in a register of the vector file (`vec`) or
    /// the integer file.
    fn asm_in(&mut self, v: Val, t: TyId, r: Rep, vec: bool) -> VReg {
        match r {
            Rep::V128 => {
                let p = self.val_to_place(v);
                let a = self.place_addr(&p, t);
                let d = self.f.vreg(Cls::V128);
                self.emit(Inst::VLoad(d, a, 0));
                d
            }
            Rep::V64 => {
                let p = self.val_to_place(v);
                let a = self.place_addr(&p, t);
                let d = self.f.vreg(Cls::F64);
                self.emit(Inst::Load(Mem::F64, d, a, 0));
                d
            }
            Rep::Int(..) => {
                let x = self.to_leaves(v, t)[0];
                if vec {
                    let d = self.f.vreg(Cls::F64);
                    self.emit(Inst::Conv(Conv::BitsToF(true), d, x));
                    d
                } else {
                    x
                }
            }
            Rep::Float(f64_) => {
                let x = self.to_leaves(v, t)[0];
                if vec {
                    x
                } else {
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::Conv(Conv::FToBits(f64_), d, x));
                    d
                }
            }
        }
    }

    /// The result vreg class an output of representation `r` comes back in.
    fn asm_out_cls(r: Rep, vec: bool) -> Cls {
        match r {
            Rep::V128 => Cls::V128,
            Rep::V64 => Cls::F64,
            Rep::Int(..) if vec => Cls::F64,
            Rep::Int(..) => Cls::I,
            Rep::Float(f64_) if vec => if f64_ { Cls::F64 } else { Cls::F32 },
            Rep::Float(_) => Cls::I,
        }
    }

    /// Writes an output's register value `x` to its place.
    fn asm_out(&mut self, place: &(Place, TyId), x: VReg, r: Rep, vec: bool) {
        let (p, t) = place;
        match r {
            Rep::V128 => {
                let a = self.place_addr(p, *t);
                self.emit(Inst::VStore(a, 0, x));
            }
            Rep::V64 => {
                let a = self.place_addr(p, *t);
                self.emit(Inst::Store(Mem::F64, a, 0, x));
            }
            Rep::Int(bits, signed) => {
                let mut v = x;
                if vec {
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::Conv(Conv::FToBits(true), d, v));
                    v = d;
                }
                // the register's bits above the type are undefined after the block: re-extend
                if bits < 64 {
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::Conv(Conv::IntToInt(IntTy { bits, signed }), d, v));
                    v = d;
                }
                self.write_place(p, *t, Val::L(SmallVRegs::single(v)));
            }
            Rep::Float(f64_) => {
                let mut v = x;
                if !vec {
                    let d = self.f.vreg(if f64_ { Cls::F64 } else { Cls::F32 });
                    self.emit(Inst::Conv(Conv::BitsToF(f64_), d, v));
                    v = d;
                }
                self.write_place(p, *t, Val::L(SmallVRegs::single(v)));
            }
        }
    }

    /// `sym path`: a function's callable address (a foreign fn: the loader's symbol), or a
    /// foreign static's address.
    fn asm_sym(&mut self, x: ExprId) -> Result<relax_backend::rir::Sym, String> {
        let t = self.body_ty(x);
        if let TyKind::FnDef(d, args, _) = self.kind(t) {
            if self.u.prog.def(d).kind == DefKind::ForeignFn {
                return self.asm_foreign_sym(d);
            }
            let args = self.u.tcx.tys.list(args).to_vec();
            let instance = Instance::resolve_for_fn_ptr(&self.u.tcx, &self.u.prog, d, &args).map_err(|_| "sym operand: the function has no instance".to_string())?;
            let id = self.u.instance_fn_id(instance);
            return Ok(self.u.syms.intern(crate::syms::SymKind::Thunk(id), self.u.entry(id)));
        }
        if let Some(Res::Def(d)) = self.b.res.get(&x.0).copied() {
            if self.u.prog.def(d).kind == DefKind::ForeignStatic && (self.asm_target.is_some() || !self.u.is_section_bound(d)) {
                return self.asm_foreign_sym(d);
            }
            // a static, or a section bound (the end of the program's laid-out section)
            if matches!(self.u.prog.def(d).kind, DefKind::Static | DefKind::ForeignStatic) {
                // the compile domain's copy (assembly cannot add a thread's domain base)
                let a = self.static_addr(d);
                return Ok(self.u.syms.intern(crate::syms::SymKind::StaticAddr(d), a));
            }
        }
        Err("invalid `sym` operand: the path must refer to a function or a static".to_string())
    }

    fn asm_foreign_sym(&self, d: DefId) -> Result<relax_backend::rir::Sym, String> {
        if self.asm_target.is_some() {
            let name = crate::global_asm::foreign_link_name(&self.u.prog, d);
            return Ok(self.u.syms.intern(crate::syms::SymKind::Foreign(name), 0));
        }
        self.u.foreign_sym(d).ok_or_else(|| format!("sym operand: `{}` has no address on this host", self.u.prog.name(d)))
    }

    /// `const expr`: the integer the expression is (target CTFE first, else an `Iconst` lowering made).
    fn asm_const(&mut self, x: ExprId) -> Result<i128, String> {
        let t = self.body_ty(x);
        let TyKind::Int(p) = self.kind(t) else {
            return Err("invalid type for `const` operand: integers only".to_string());
        };
        if self.u.aot_target {
            if let Some(bytes) = self.u.ctfe_eval_promoted_shared(self.b, x, t) {
                let (size, signed) = self.u.tcx.tys.int_info(p);
                let mut raw = [0u8; 16];
                let n = (size as usize).min(bytes.len());
                raw[..n].copy_from_slice(&bytes[..n]);
                let bits = u128::from_le_bytes(raw) as i128;
                return Ok(if signed && size < 16 { let shift = 128 - size * 8; (bits << shift) >> shift } else { bits });
            }
        }
        let v = self.lower_expr(x);
        let r = self.to_leaves(v, t);
        let blk = self.f.blocks.at(self.cur as usize);
        for i in blk.insts.iter().rev() {
            if let Inst::Iconst(d, k) = i {
                if *d == r[0] {
                    return Ok(*k as i128);
                }
            }
        }
        Err("`const` operand: the expression must be a constant integer".to_string())
    }

    /// Whether the fn item carries `#[naked]` / `#[unsafe(naked)]`.
    pub(super) fn is_naked(&self, item: ItemId) -> bool {
        let f = &self.u.prog.files[self.b.file as usize];
        f.ast.list(f.ast.item(item).attrs).iter().any(|a| (a.toks.lo..a.toks.hi).take(3).any(|t| f.tok_text(t) == "naked"))
    }

    /// A naked fn's body: one `naked_asm!` (Reference [attributes.codegen.naked]), assembled as
    /// the whole function (Func::naked).
    pub(super) fn lower_naked(&mut self, body: Option<BlockId>) {
        let pos = self.pos;
        let r = (|| -> Result<(), String> {
            let ast = self.ast();
            let b = body.ok_or("a naked fn needs a body")?;
            let stmts = ast.list(ast.block(b).stmts());
            let [Stmt::Expr(_, e)] = stmts else { return Err("the body of a naked function must be a single `naked_asm!` invocation".to_string()) };
            let ExprKind::Mac(m) = &ast.expr(*e).kind() else { return Err("the body of a naked function must be a single `naked_asm!` invocation".to_string()) };
            let m = ast.row(*m);
            let name = ast.segs(m.path.segs).last().map(|s| self.ident_text(ast.seg_name(*s))).unwrap_or("");
            if name != "naked_asm" || m.args == NO_MAC_ARGS {
                return Err("the body of a naked function must be a single `naked_asm!` invocation".to_string());
            }
            let margs = ast.mac_arg(m.args);
            self.pos = ast.expr(*e).lo;
            self.lower_asm_inner(&margs, true).map(|_| ())
        })();
        if let Err(m) = r {
            self.err(pos, m);
            self.term(Term::Unreachable);
        }
    }

    pub(super) fn lower_asm(&mut self, margs: &MacArgs) -> Val {
        let pos = self.pos;
        match self.lower_asm_inner(margs, false) {
            Ok(v) => v,
            Err(m) => {
                self.err(pos, m);
                self.unit()
            }
        }
    }

    fn lower_asm_inner(&mut self, margs: &MacArgs, naked: bool) -> Result<Val, String> {
        let ast = self.ast();
        if self.u.prog.session.options.no_asm {
            return Err(relax_session::options::asm_blocked(&self.u.prog.file_crate_name(self.b.file)));
        }
        let spec = margs.asm.get().ok_or("asm! without operands")?;
        let (arch, format) = self.asm_target.unwrap_or_else(|| (rasm::Arch::host().into(), rasm::Format::host()));
        // Android reserves x18 even though it also uses ELF.
        let reserved_x18 = self.asm_target.is_none() && cfg!(any(target_vendor = "apple", target_os = "android", windows));
        let mexprs = ast.list(margs.exprs);
        let templates: Vec<String> = mexprs[..spec.templates as usize]
            .iter()
            .map(|&e| {
                let (lo, hi) = ast.expr_span(e);
                crate::lit::unescape_str(&self.src_text(lo, hi))
            })
            .collect();
        if spec.options & ASM_CLOBBER_UNKNOWN != 0 {
            return Err(format!("invalid ABI for `clobber_abi`: valid ABIs are {}", if arch == Arch::X64 { "`C`, `system`, `efiapi`, `win64`, `sysv64`" } else { "`C`, `system`, `efiapi`" }));
        }
        if spec.options & ASM_MAY_UNWIND != 0 {
            return Err("asm! with `options(may_unwind)` is not supported by Relax".to_string());
        }
        if spec.options & ASM_ATT_SYNTAX != 0 && arch == Arch::Arm64 {
            return Err("the `att_syntax` option is only supported on x86".to_string());
        }
        let ops: Vec<AsmOp> = ast.list(spec.ops).to_vec();
        // registers: explicit ones first, then classes in operand order
        let mut used: u64 = 0;
        let mut regs: Vec<Option<(PReg, Option<Class>)>> = vec![None; ops.len()];
        // the opmask register of each `kreg` operand (its value: through `regs`, a general one)
        let mut kregs: Vec<Option<u8>> = vec![None; ops.len()];
        let mut kused: u8 = 0;
        for (k, op) in ops.iter().enumerate() {
            if !op.explicit || matches!(op.dir, AsmDir::Const | AsmDir::Sym | AsmDir::Label) {
                continue;
            }
            let name = crate::lit::unescape_str(&self.src_text(op.reg.lo, op.reg.hi));
            if let Some(n) = opmask_reg(arch, &name) {
                if n == 0 && (op.input.get().is_some() || op.output.get().is_some()) {
                    return Err("invalid register `k0`: the k0 AVX mask register cannot be used as an operand for inline asm".to_string());
                }
                if kused & (1 << n) != 0 {
                    return Err(format!("register `{}` conflicts with another operand's register", name));
                }
                kused |= 1 << n;
                kregs[k] = Some(n);
                continue;
            }
            let r = explicit_reg(arch, &name, reserved_x18)?;
            if used & (1 << r.bit()) != 0 {
                return Err(format!("register `{}` conflicts with another operand's register", name));
            }
            used |= 1 << r.bit();
            regs[k] = Some((r, None));
        }
        for (k, op) in ops.iter().enumerate() {
            if (op.explicit && kregs[k].is_none()) || matches!(op.dir, AsmDir::Const | AsmDir::Sym | AsmDir::Label) {
                continue;
            }
            let c = if op.explicit { Class::X86Kreg } else { Class::parse(arch, &self.src_text(op.reg.lo, op.reg.hi))? };
            if c == Class::X86Kreg {
                if kregs[k].is_none() {
                    let n = (1..8).find(|n| kused & (1 << n) == 0).ok_or("inline assembly requires more registers than available")?;
                    kused |= 1 << n;
                    kregs[k] = Some(n);
                }
                // a clobber passes no value
                if op.input.get().is_none() && op.output.get().is_none() {
                    continue;
                }
            }
            let r = c.candidates().into_iter().find(|r| used & (1 << r.bit()) == 0).ok_or("inline assembly requires more registers than available")?;
            used |= 1 << r.bit();
            regs[k] = Some((r, Some(c)));
        }
        // operand values: inputs before the block, output places
        let mut ins: Vec<VReg> = Vec::new();
        let mut in_ops: Vec<usize> = Vec::new();
        let mut in_regs: Vec<PReg> = Vec::new();
        let mut outs: Vec<(VReg, (Place, TyId), Rep, bool)> = Vec::new();
        let no_vec = arch == Arch::X64 && self.u.prog.session.options.target == "x86_64-unknown-none";
        let mut writes: u64 = clobber_abi_mask(arch, spec.options, format, reserved_x18, no_vec);
        let mut args: Vec<Arg> = Vec::with_capacity(ops.len());
        let mut labels: Vec<(String, ExprId)> = Vec::new();
        // `kmov`s around the block: (opmask register, the operand, the value's bits) of each
        // `kreg` input and output
        let mut kmov_in: Vec<(u8, u32, u8)> = Vec::new();
        let mut kmov_out: Vec<(u8, u32, u8)> = Vec::new();
        for (k, op) in ops.iter().enumerate() {
            match op.dir {
                AsmDir::Label => {
                    if naked {
                        return Err("the `label` operand is not allowed in `naked_asm!`".to_string());
                    }
                    let name = format!(".Lrelax_asm_goto_{k}");
                    // (its place in the template is the label's name, a label of the block's own stubs)
                    args.push(Arg::Const(0));
                    labels.push((name, op.input.get().ok_or("label operand without a block")?));
                    continue;
                }
                AsmDir::Sym => {
                    let s = self.asm_sym(op.input.get().ok_or("sym operand without a path")?)?;
                    args.push(Arg::Sym(rasm::SymRef::Sym(s)));
                    continue;
                }
                AsmDir::Const => {
                    let v = self.asm_const(op.input.get().ok_or("const operand without a value")?)?;
                    args.push(Arg::Const(v));
                    continue;
                }
                _ => {}
            }
            if naked {
                return Err("naked_asm! takes only `const` and `sym` operands".to_string());
            }
            let Some((r, class)) = regs[k] else {
                // an opmask clobber: the template names the register itself, and no code keeps a
                // value in one
                args.push(Arg::Const(0));
                continue;
            };
            args.push(Arg::Reg(r));
            let vec = r.vec;
            let reads = matches!(op.dir, AsmDir::In | AsmDir::InOut | AsmDir::InLateOut);
            let writes_it = !matches!(op.dir, AsmDir::In);
            let mut in_ty = None;
            if reads {
                let x = op.input.get().ok_or("input operand without a value")?;
                let t = self.body_ty(x);
                let rep = self.asm_rep(t)?;
                if let Some(c) = class {
                    if !self.asm_type_ok(c, rep) {
                        let s = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                        return Err(format!("type `{}` cannot be used with this register class", s));
                    }
                }
                let v = self.lower_expr(x);
                let mut vr = self.asm_in(v, t, rep, vec);
                if let (Some(n), Rep::Int(bits, signed)) = (kregs[k], rep) {
                    // kmovw reads 16 bits: a signed byte (kept sign-extended) goes in zero-extended
                    if bits == 8 && signed {
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), d, vr));
                        vr = d;
                    }
                    kmov_in.push((n, k as u32, bits));
                }
                ins.push(vr);
                in_ops.push(k);
                in_regs.push(r);
                in_ty = Some(rep);
            }
            if writes_it {
                writes |= 1 << r.bit();
                if let Some(y) = op.output.get() {
                    let t = self.body_ty(y);
                    let rep = self.asm_rep(t)?;
                    if let Some(c) = class {
                        if !self.asm_type_ok(c, rep) {
                            let s = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                            return Err(format!("type `{}` cannot be used with this register class", s));
                        }
                    }
                    let _ = in_ty;
                    let place = self.lower_place(y);
                    let d = self.f.vreg(Self::asm_out_cls(rep, vec));
                    outs.push((d, place, rep, vec));
                    if let (Some(n), Rep::Int(bits, _)) = (kregs[k], rep) {
                        kmov_out.push((n, k as u32, bits));
                    }
                }
            }
        }
        // the template: placeholders take their class's default modifier; explicit registers
        // cannot be named (rustc: "explicit register arguments cannot be used in the asm template")
        let names: Vec<(String, u32)> = ops.iter().enumerate().filter_map(|(k, op)| op.name.map(|n| (self.ident_text(n).to_string(), k as u32))).collect();
        let positional = ops.iter().take_while(|op| op.name.is_none() && !op.explicit).count() as u32;
        let tpl: Vec<&str> = templates.iter().map(String::as_str).collect();
        let mut pieces = rasm::parse_template(&tpl, &names, positional, ops.len() as u32, spec.options & ASM_RAW != 0)?;
        let att = spec.options & ASM_ATT_SYNTAX != 0;
        let kname = |n: u8| if att { format!("%k{n}") } else { format!("k{n}") };
        // a `kreg` placeholder is its opmask register (the class takes no modifier)
        for p in &mut pieces {
            if let Piece::Op(k, m) = p {
                let Some(n) = kregs[*k as usize] else { continue };
                if ops[*k as usize].explicit {
                    return Err("invalid asm template string: explicit register arguments cannot be used in the asm template".to_string());
                }
                if let Some(x) = m {
                    return Err(format!("invalid asm template modifier `{}` for this register class", x));
                }
                *p = Piece::Text(kname(n));
            }
        }
        for p in &mut pieces {
            if let Piece::Op(k, m) = p {
                let op = &ops[*k as usize];
                match regs[*k as usize] {
                    Some((_, None)) => return Err("invalid asm template string: explicit register arguments cannot be used in the asm template".to_string()),
                    Some((_, Some(c))) => match m {
                        None => *m = Some(c.default_modifier()),
                        Some(x) if !c.modifiers().contains(x) => return Err(format!("invalid asm template modifier `{}` for this register class", x)),
                        Some(_) => {}
                    },
                    None if m.is_some() && matches!(op.dir, AsmDir::Const | AsmDir::Sym | AsmDir::Label) => return Err("asm template modifiers are not allowed for `const` or `sym` arguments".to_string()),
                    None => {}
                }
            }
        }
        for p in &mut pieces {
            if let Piece::Op(k, _) = p {
                if ops[*k as usize].dir == AsmDir::Label { *p = Piece::Text(format!(".Lrelax_asm_goto_{k}")); }
            }
        }
        // the opmask values in from their general registers before the template, out after it
        // (kmovw for 8 and 16 bits, AVX-512F; kmovd / kmovq, AVX-512BW)
        let kmov = |n: u8, k: u32, bits: u8, into_k: bool| {
            let (w, m) = match bits { 8 | 16 => ('w', 'e'), 32 => ('d', 'e'), _ => ('q', 'r') };
            let (kr, gr) = (Piece::Text(kname(n)), Piece::Op(k, Some(m)));
            let (dst, src) = if into_k { (kr, gr) } else { (gr, kr) };
            let (first, second) = if att { (src, dst) } else { (dst, src) };
            [Piece::Text(format!("\nkmov{w} ")), first, Piece::Text(", ".to_string()), second, Piece::Text("\n".to_string())]
        };
        if !kmov_in.is_empty() {
            pieces = kmov_in.iter().flat_map(|&(n, k, bits)| kmov(n, k, bits, true)).chain(pieces).collect();
        }
        pieces.extend(kmov_out.iter().flat_map(|&(n, k, bits)| kmov(n, k, bits, false)));
        // `label` operands: RIR has no multi-successor asm, so the block ends in a stub that says how it
        // was left. Falling through sets a free register to 0, the stub of label k sets it to k + 1, and
        // a plain branch on that output reaches the label's block.
        let selector = if labels.is_empty() { None } else {
            let c = Class::parse(arch, "reg")?;
            let r = c.candidates().into_iter().find(|r| used & (1 << r.bit()) == 0).ok_or("inline assembly requires more registers than available")?;
            used |= 1 << r.bit();
            writes |= 1 << r.bit();
            let at = args.len() as u32;
            args.push(Arg::Reg(r));
            let set = |pieces: &mut Vec<Piece>, value: usize| {
                match arch {
                    Arch::X64 if att => { pieces.push(Piece::Text(format!("\nmov ${value}, "))); pieces.push(Piece::Op(at, Some(c.default_modifier()))); }
                    Arch::X64 => { pieces.push(Piece::Text("\nmov ".to_string())); pieces.push(Piece::Op(at, Some(c.default_modifier()))); pieces.push(Piece::Text(format!(", {value}"))); }
                    Arch::Arm64 => { pieces.push(Piece::Text("\nmov ".to_string())); pieces.push(Piece::Op(at, Some(c.default_modifier()))); pieces.push(Piece::Text(format!(", #{value}"))); }
                }
                let jump = if arch == Arch::X64 { "jmp" } else { "b" };
                pieces.push(Piece::Text(format!("\n{jump} .Lrelax_asm_goto_end\n")));
            };
            set(&mut pieces, 0);
            for (i, (name, _)) in labels.iter().enumerate() {
                pieces.push(Piece::Text(format!("{name}:")));
                set(&mut pieces, i + 1);
            }
            pieces.push(Piece::Text(".Lrelax_asm_goto_end:\n".to_string()));
            Some((r, self.f.vreg(Cls::I)))
        };
        let out = rasm::assemble(arch, format, rasm::Kind::Inline, &pieces, &args, att).map_err(|e| format!("asm!: {}", e))?;
        if out.sections.len() != 1 {
            return Err("asm!: an inline block has one section".to_string());
        }
        let code = out.sections[0].bytes.clone();
        if arch == Arch::Arm64 && code.len() % 4 != 0 {
            return Err("asm!: the block's size is not a multiple of 4 bytes".to_string());
        }
        let mut fixups = Vec::new();
        for f in &out.fixups {
            let s = match &f.target {
                rasm::Value::Sym(rasm::SymRef::Sym(s), off) => s.plus(*off),
                rasm::Value::Sym(rasm::SymRef::Name(n), _) => return Err(format!("asm!: `{}` is no label of this block (name a function or static with a `sym` operand)", n)),
                _ => return Err("asm!: a label of this block used as an address".to_string()),
            };
            let ok = match arch {
                Arch::X64 => matches!(f.kind, rasm::FixKind::X64Branch32 | rasm::FixKind::X64Rel32 { .. } | rasm::FixKind::Abs64 | rasm::FixKind::Abs32),
                Arch::Arm64 => matches!(f.kind, rasm::FixKind::A64Branch26 | rasm::FixKind::A64Page21 | rasm::FixKind::A64Lo12 { scale: 0 | 3 } | rasm::FixKind::Abs64 | rasm::FixKind::Abs32),
            };
            if !ok {
                return Err(format!("asm!: a symbol in this instruction form ({:?}) cannot be linked by Relax", f.kind));
            }
            fixups.push((f.at, f.kind, s));
        }
        let mut opts = 0;
        use crate::ast as x;
        for (a, b) in [(x::ASM_NORETURN, R_NORETURN), (x::ASM_NOSTACK, R_NOSTACK), (x::ASM_NOMEM, R_NOMEM), (x::ASM_READONLY, R_READONLY), (x::ASM_PURE, R_PURE), (x::ASM_PRESERVES_FLAGS, R_PF)] {
            if spec.options & a != 0 {
                opts |= b;
            }
        }
        if naked {
            opts |= R_NORETURN;
        }
        if opts & R_NORETURN != 0 && !outs.is_empty() && labels.is_empty() {
            return Err("asm outputs are not allowed with the `noreturn` option".to_string());
        }
        // (the stubs return through the selector: the block as RIR sees it falls through)
        let noreturn = opts & R_NORETURN != 0;
        if selector.is_some() { opts &= !R_NORETURN; }
        let mut out_regs: Vec<PReg> = outs.iter().map(|o| regs_of(&ops, &regs, o.0, &outs)).collect();
        let mut rets: Vec<VReg> = outs.iter().map(|o| o.0).collect();
        if let Some((r, d)) = selector {
            out_regs.push(r);
            rets.push(d);
        }
        // the disassembler reads only the host's instruction set
        let host = arch == Arch::from(rasm::Arch::host());
        if host && opts & R_PURE != 0 && opts & R_NOMEM != 0 && fixups.is_empty() && rasm::policy::is_speculatable(rasm::Arch::host(), &code) {
            opts |= R_REGISTER_ONLY;
        }
        let mem = if host && !naked && self.closure_of.is_none() { self.asm_contract(&ops, &in_ops, &code, &fixups)? } else { AsmMemContract::default() };
        let block = AsmBlock { code, fixups, ins: in_regs, outs: out_regs, regs: used | writes, writes, opts, mem };
        let block = self.f.ops.new_asm(block);
        let call = self.f.ops.call(Callee::Asm(block), ins, rets);
        self.emit(call);
        if naked {
            self.f.set_naked(true);
        }
        if noreturn && selector.is_none() {
            self.term(Term::Unreachable);
            self.dead();
            return Ok(self.unit());
        }
        for (d, place, rep, vec) in outs {
            self.asm_out(&place, d, rep, vec);
        }
        if let Some((_, selector)) = selector {
            let join = self.f.block();
            for (i, (_, block)) in labels.iter().enumerate() {
                let value = self.iconst(i as i64 + 1);
                let taken = self.icmp(Cond::Eq, false, selector, value);
                let (yes, next) = (self.f.block(), self.f.block());
                self.term(Term::Branch(taken, yes, next));
                self.switch(yes);
                let mark = self.scratch.stmt_temps.len();
                self.lower_expr(*block);
                self.drop_stmt_temps_from(mark);
                self.goto(join);
                self.switch(next);
            }
            if noreturn {
                self.term(Term::Unreachable);
                self.dead();
            } else {
                self.goto(join);
            }
            self.switch(join);
        }
        Ok(self.unit())
    }

    /// The operand-region contract of a block in a fn that audits `allow_effect(inline_asm, ..)`:
    /// its `reads`/`writes`/`nocapture` names become masks over the block's inputs, and the
    /// block must keep to them.
    fn asm_contract(&self, ops: &[AsmOp], in_ops: &[usize], code: &[u8], fixups: &[(u32, rasm::FixKind, relax_backend::rir::Sym)]) -> Result<AsmMemContract, String> {
        use relax_types::effects::EffectBits;
        let c = relax_types::effects::contract(&self.u.prog, self.b.def);
        if !c.allow.contains(EffectBits::INLINE_ASM) {
            return Ok(AsmMemContract::default());
        }
        let claim = c.asm.unwrap_or_default();
        if in_ops.len() > 32 {
            return Err("asm!: an audited `inline_asm` block takes at most 32 inputs".to_string());
        }
        let mask = |names: &[Box<str>]| -> Result<u32, String> {
            let mut m = 0;
            for n in names {
                let mut known = self.b.locals.iter().any(|l| self.u.prog.syms.str(l.name) == &**n);
                for (j, &k) in in_ops.iter().enumerate() {
                    let named = ops[k].name.get().is_some_and(|id| self.ident_text(id) == &**n);
                    let root = ops[k].input.get().and_then(|x| self.asm_root_local(x)).is_some_and(|li| self.u.prog.syms.str(self.b.locals[li as usize].name) == &**n);
                    if named || root {
                        m |= 1 << j;
                        known = true;
                    }
                }
                if !known {
                    return Err(format!("asm!: `allow_effect(inline_asm, ..)` names `{n}`, which is neither an operand nor a local"));
                }
            }
            Ok(m)
        };
        let mem = AsmMemContract {
            present: true,
            reads_mask: mask(&claim.reads)?,
            writes_mask: mask(&claim.writes)?,
            nocapture_mask: mask(&claim.nocapture)?,
            bounded: !c.allow.contains(EffectBits::UNBOUNDED_LOOP),
        };
        let fixups: Vec<rasm::policy::Fixup> = fixups.iter().map(|&(at, kind, _)| rasm::policy::Fixup { at, kind, addend: 0, call: false }).collect();
        rasm::policy::check_contract(rasm::Arch::host(), code, &fixups, &mem).map_err(|e| format!("asm!: this block breaks its audited `inline_asm` contract: {e}"))?;
        Ok(mem)
    }

    /// The local an operand's value is taken from (`p`, `p.as_ptr()`, `&self.x`, `*q as usize`).
    fn asm_root_local(&self, x: ExprId) -> Option<u32> {
        match &self.ast().expr(x).kind() {
            ExprKind::Path(_) => match self.b.res.get(&x.0) {
                Some(Res::Local(li)) => Some(*li),
                _ => None,
            },
            ExprKind::Paren(y) | ExprKind::Field(y, _) | ExprKind::TupleField(y, _) | ExprKind::Cast(y, _) | ExprKind::AddrOf(_, _, y)
            | ExprKind::Unary(_, y) | ExprKind::Index(y, _) | ExprKind::MethodCall(y, _) => self.asm_root_local(*y),
            _ => None,
        }
    }
}

/// The register of output `d` (outputs are pushed in operand order with their register).
fn regs_of(ops: &[AsmOp], regs: &[Option<(PReg, Option<Class>)>], d: VReg, outs: &[(VReg, (Place, TyId), Rep, bool)]) -> PReg {
    let n = outs.iter().position(|o| o.0 == d).unwrap();
    let mut k = 0;
    for (i, op) in ops.iter().enumerate() {
        if matches!(op.dir, AsmDir::Out | AsmDir::LateOut | AsmDir::InOut | AsmDir::InLateOut) && op.output.is_some() {
            if k == n {
                return regs[i].unwrap().0;
            }
            k += 1;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use relax_backend::rir::{AsmBlock, AsmMemContract, Callee, ASM_REGISTER_ONLY};

    /// The RIR of `name` in `source` (one unit each, so one fn's error stays its own).
    fn rir(source: &str, name: &str) -> Result<relax_backend::rir::Func, String> {
        let (mut u, ids) = crate::jit::tests::unit_of("asm_contract", source, &[name], false);
        let raw = crate::owner::call(crate::owner::Class::Program, || {
            // SAFETY: the owner exclusively holds the uninstalled test unit.
            unsafe { crate::jit::source_rir(&mut *u, ids[0]) }
        });
        std::mem::forget(u);
        raw
    }

    /// The `asm!` blocks of `name` in `source`.
    fn blocks(source: &str, name: &str) -> Result<Vec<AsmBlock>, String> {
        let f = rir(source, name)?;
        Ok(f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| match f.ops.as_call(i)?.callee {
            Callee::Asm(a) => Some(f.ops.asm(a).clone()),
            _ => None,
        }).collect())
    }

    #[test]
    fn audited_blocks_carry_their_checked_contract() {
        isolated_test!(audited_blocks_carry_their_checked_contract);
        #[cfg(not(target_arch = "aarch64"))]
        let (copy, store, twice, spin) = (
            r#""mov {t}, qword ptr [{s}]", "mov qword ptr [{d}], {t}""#,
            r#""mov qword ptr [{d}], {v}""#,
            r#""mov {y}, {x}", "add {y}, {y}""#,
            r#""2:", "dec {n}", "jnz 2b""#,
        );
        #[cfg(target_arch = "aarch64")]
        let (copy, store, twice, spin) = (
            r#""ldr {t}, [{s}]", "str {t}, [{d}]""#,
            r#""str {v}, [{d}]""#,
            r#""add {y}, {x}, {x}""#,
            r#""2:", "subs {n}, {n}, #1", "b.ne 2b""#,
        );
        let source = format!(r#"#![no_std]
            #[makepad::allow_effect(inline_asm, reads(src), writes(dst), reason = "copies a word")]
            pub unsafe fn copy(src: *const u64, dst: *mut u64) {{
                asm!({copy}, s = in(reg) src, d = in(reg) dst, t = out(reg) _, options(nostack));
            }}
            #[makepad::allow_effect(inline_asm, reads(dst), reason = "claims no write")]
            pub unsafe fn sneaky(dst: *mut u64, v: u64) {{
                asm!({store}, d = in(reg) dst, v = in(reg) v, options(nostack));
            }}
            #[makepad::allow_effect(inline_asm, writes(nothing), reason = "names no operand")]
            pub unsafe fn typo(dst: *mut u64, v: u64) {{
                asm!({store}, d = in(reg) dst, v = in(reg) v, options(nostack));
            }}
            pub unsafe fn plain(dst: *mut u64, v: u64) {{
                asm!({store}, d = in(reg) dst, v = in(reg) v, options(nostack));
            }}
            pub fn twice(x: u64) -> u64 {{
                let y: u64;
                unsafe {{ asm!({twice}, x = in(reg) x, y = lateout(reg) y, options(pure, nomem, nostack)); }}
                y
            }}
            #[makepad::allow_effect(inline_asm, reason = "counts down")]
            pub unsafe fn spin(n: u64) {{
                asm!({spin}, n = inout(reg) n => _, options(nomem, nostack));
            }}
            #[makepad::allow_effect(inline_asm, unbounded_loop, reason = "counts down")]
            pub unsafe fn spin_audited(n: u64) {{
                asm!({spin}, n = inout(reg) n => _, options(nomem, nostack));
            }}
        "#);
        let one = |name| blocks(&source, name).map(|b| { assert_eq!(b.len(), 1, "{name}"); b[0].clone() });
        assert_eq!(one("copy").unwrap().mem, AsmMemContract { present: true, reads_mask: 0b01, writes_mask: 0b10, nocapture_mask: 0, bounded: true });
        let refused = |name, why: &str| {
            let e = one(name).unwrap_err();
            assert!(e.contains(why), "{name}: {e}");
        };
        refused("sneaky", "contract names no `writes(..)` operand");
        refused("typo", "`nothing`");
        refused("spin", "branches backwards");
        assert_eq!(one("plain").unwrap().mem, AsmMemContract::default(), "unaudited asm knows nothing");
        let twice = one("twice").unwrap();
        assert!(twice.opts & ASM_REGISTER_ONLY != 0 && !twice.mem.present);
        let looped = one("spin_audited").unwrap().mem;
        assert!(looped.present && !looped.bounded);
    }

    /// Why: AVX-512 kernels name zmm registers and pass masks in k registers. A `zmm_reg` operand
    /// prints as its zmm register; a `kreg` operand as its opmask register, its value moved in
    /// from its own general register before the template (kmov) and out to it after, so the
    /// allocator never sees a k register. k0 is no operand; `kreg0` only clobbers.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn zmm_and_kreg_operands() {
        isolated_test!(zmm_and_kreg_operands);
        use relax_backend::asm::{dis, Arch};
        use relax_backend::rir::{Conv, Inst, IntTy};
        let source = r#"#![no_std]
            pub fn not_mask(m: u16) -> u16 {
                let r: u16;
                unsafe { asm!("knotw {o}, {i}", i = in(kreg) m, o = out(kreg) r, options(pure, nomem, nostack)); }
                r
            }
            pub fn wide_mask(m: u64) -> u64 {
                let r: u64;
                unsafe { asm!("kaddq {m}, {m}, {m}", m = inout(kreg) m => r, out("k7") _, options(pure, nomem, nostack)); }
                r
            }
            pub fn explicit_mask(m: u32) {
                unsafe { asm!("kortestd k3, k3", in("k3") m, options(nomem, nostack)); }
            }
            pub fn twice(x: u64) -> u64 {
                let y: u64;
                unsafe { asm!("vmovq {t:x}, {x}", "vpaddq {t}, {t}, {t}", "vmovq {y}, {t:x}", x = in(reg) x, y = out(reg) y, t = out(zmm_reg) _, options(pure, nomem, nostack)); }
                y
            }
            pub fn half(v: f64) -> f64 {
                let r: f64;
                unsafe { asm!("vaddpd {r}, {v}, {v}", v = in(zmm_reg) v, r = lateout(zmm_reg) r, options(pure, nomem, nostack)); }
                r
            }
            pub fn att_mask(m: u16) -> u16 {
                let r: u16;
                unsafe { asm!("knotw {i}, {o}", i = in(kreg) m, o = out(kreg) r, options(att_syntax, pure, nomem, nostack)); }
                r
            }
            pub fn byte_mask(m: i8) -> i8 {
                let r: i8;
                unsafe { asm!("knotw {o}, {i}", i = in(kreg) m, o = out(kreg) r, options(pure, nomem, nostack)); }
                r
            }
            pub fn k0(m: u16) { unsafe { asm!("", in("k0") m); } }
            pub fn k0_class(m: u16) { unsafe { asm!("", in(kreg0) m); } }
            pub fn modifier(m: u16) { unsafe { asm!("knotw {m:e}, {m}", m = in(kreg) m); } }
            pub fn float_mask(m: f32) { unsafe { asm!("", in(kreg) m); } }
        "#;
        let text = |name| {
            let b = blocks(source, name).unwrap();
            assert_eq!(b.len(), 1, "{name}");
            let lines: Vec<String> = dis::decode(Arch::X64, &b[0].code, 0).iter().map(|i| format!("{} {}", i.mnem, i.ops)).collect();
            (b[0].clone(), lines)
        };
        let gpr = |r: relax_backend::asm::PReg, bits| {
            let n = r.n as usize;
            assert!(!r.vec && n < 16);
            if bits == 32 { ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d", "r12d", "r13d", "r14d", "r15d"][n] } else { ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"][n] }
        };
        let (b, lines) = text("not_mask");
        assert_eq!(lines, [format!("kmovw k1, {}", gpr(b.ins[0], 32)), "knotw k2, k1".to_string(), format!("kmovw {}, k2", gpr(b.outs[0], 32))]);
        assert_ne!(b.ins[0], b.outs[0]);
        // 64 bits: kmovq; one general register for both directions; an explicit clobber of k7
        let (b, lines) = text("wide_mask");
        assert_eq!(b.ins, b.outs);
        let r = gpr(b.ins[0], 64);
        assert_eq!(lines, [format!("kmovq k1, {r}"), "kaddq k1, k1, k1".to_string(), format!("kmovq {r}, k1")]);
        let (b, lines) = text("explicit_mask");
        assert_eq!(lines, [format!("kmovd k3, {}", gpr(b.ins[0], 32)), "kortestd k3, k3".to_string()]);
        // zmm_reg: the zmm name by default, `x` its xmm
        let (_, lines) = text("twice");
        assert!(lines[1].starts_with("vpaddq zmm0, zmm0, zmm0"), "{lines:?}");
        let (b, lines) = text("half");
        assert!(b.ins[0].vec && b.outs[0].vec && b.ins[0] != b.outs[0]);
        assert_eq!(lines, [format!("vaddpd zmm{}, zmm{}, zmm{}", b.outs[0].n, b.ins[0].n, b.ins[0].n)]);
        let (b, lines) = text("att_mask");
        assert_eq!(lines, [format!("kmovw k1, {}", gpr(b.ins[0], 32)), "knotw k2, k1".to_string(), format!("kmovw {}, k2", gpr(b.outs[0], 32))]);
        // kmovw reads 16 bits: a signed byte goes in zero-extended (-1i8 is k = 0x00ff, not 0xffff)
        let f = rir(source, "byte_mask").unwrap();
        let insts: Vec<_> = f.blocks.iter().flat_map(|b| b.insts).collect();
        let Some(relax_backend::rir::CallRef { callee: Callee::Asm(_), args: ins, .. }) = insts.iter().filter_map(|i| f.ops.as_call(i)).find(|c| matches!(c.callee, Callee::Asm(_))) else { panic!("{insts:?}") };
        assert!(insts.iter().any(|i| matches!(i, Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), d, _) if *d == ins[0])), "{insts:?}");
        for (name, why) in [("k0", "the k0 AVX mask register cannot be used as an operand"), ("k0_class", "`kreg0` can only be used as a clobber"),
            ("modifier", "invalid asm template modifier `e`"), ("float_mask", "cannot be used with this register class")] {
            let e = blocks(source, name).unwrap_err();
            assert!(e.contains(why), "{name}: {e}");
        }
    }
}
