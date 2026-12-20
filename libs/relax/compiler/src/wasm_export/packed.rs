//! Packed, symbolic Wasm RIR. No native layouts, pointers or padding on disk.
//! The compiler stamp covers the enum tags as well as pass semantics.
use relax_backend::{rir::*, wasm::{Builtin, HostBind}};

pub(super) trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(input: &mut &[u8]) -> Option<Self>;
}

impl Wire for u8 {
    fn put(&self, out: &mut Vec<u8>) { out.push(*self); }
    fn get(p: &mut &[u8]) -> Option<Self> { Some(*p.split_off_first()?) }
}

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) { out.push(*self as u8); }
    fn get(p: &mut &[u8]) -> Option<Self> { match u8::get(p)? { 0 => Some(false), 1 => Some(true), _ => None } }
}

impl Wire for u32 {
    fn put(&self, out: &mut Vec<u8>) {
        let mut v = *self;
        while v >= 128 { out.push(v as u8 | 128); v >>= 7; }
        out.push(v as u8);
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        let mut v = 0;
        for shift in (0..32).step_by(7) {
            let b = u8::get(p)?;
            if shift == 28 && b > 15 { return None; }
            v |= ((b & 127) as u32) << shift;
            if b < 128 { return Some(v); }
        }
        None
    }
}

impl Wire for i32 {
    fn put(&self, out: &mut Vec<u8>) { (((*self << 1) ^ (*self >> 31)) as u32).put(out); }
    fn get(p: &mut &[u8]) -> Option<Self> {
        let n = u32::get(p)?;
        Some((n >> 1) as i32 ^ -(n as i32 & 1))
    }
}

macro_rules! fixed {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
            fn get(p: &mut &[u8]) -> Option<Self> {
                Some(Self::from_le_bytes(p.split_off(..std::mem::size_of::<Self>())?.try_into().ok()?))
            }
        }
    )*}
}
fixed!(i64, u64, u128);

impl Wire for [u8; 16] {
    fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(self); }
    fn get(p: &mut &[u8]) -> Option<Self> { p.split_off(..16)?.try_into().ok() }
}

impl Wire for VReg {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); }
    fn get(p: &mut &[u8]) -> Option<Self> { Some(Self(u32::get(p)?)) }
}

impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(v) = self { v.put(out); }
    }
    fn get(p: &mut &[u8]) -> Option<Self> { Some(if bool::get(p)? { Some(T::get(p)?) } else { None }) }
}

impl<T: Wire> Wire for Box<T> {
    fn put(&self, out: &mut Vec<u8>) { (**self).put(out); }
    fn get(p: &mut &[u8]) -> Option<Self> { Some(Box::new(T::get(p)?)) }
}

impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        (self.len() as u32).put(out);
        for x in self { x.put(out); }
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        let n = u32::get(p)? as usize;
        if n > p.len() { return None; }
        let mut v = Vec::new();
        v.try_reserve_exact(n).ok()?;
        for _ in 0..n { v.push(T::get(p)?); }
        Some(v)
    }
}

pub(super) fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    (bytes.len() as u64).put(out);
    out.extend_from_slice(bytes);
}

pub(super) fn read_bytes<'a>(p: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = usize::try_from(u64::get(p)?).ok()?;
    p.split_off(..len)
}

impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) { write_bytes(out, self.as_bytes()); }
    fn get(p: &mut &[u8]) -> Option<Self> { Some(std::str::from_utf8(read_bytes(p)?).ok()?.to_owned()) }
}

macro_rules! tuple {
    ($($ty:ident $ix:tt),*) => {
        impl<$($ty: Wire),*> Wire for ($($ty,)*) {
            fn put(&self, out: &mut Vec<u8>) { $(self.$ix.put(out);)* }
            fn get(p: &mut &[u8]) -> Option<Self> { Some(($($ty::get(p)?,)*)) }
        }
    }
}
tuple!(A 0, B 1);
tuple!(A 0, B 1, C 2);
tuple!(A 0, B 1, C 2, D 3);

macro_rules! fields {
    ($t:ty, $($field:ident),*) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) { $(self.$field.put(out);)* }
            fn get(p: &mut &[u8]) -> Option<Self> { Some(Self { $($field: Wire::get(p)?,)* }) }
        }
    }
}

macro_rules! variants {
    ($t:ident $({$reject:ident})?, $($variant:ident $(($($arg:ident),+))?),+ $(,)?) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) {
                #[repr(u8)]
                enum Tag { $($variant),+ }
                match self {
                    $(Self::$reject { .. } => unreachable!("process-local instrumentation"),)?
                    $(Self::$variant $(($($arg),+))? => {
                        out.push(Tag::$variant as u8);
                        $($($arg.put(out);)+)?
                    })+
                }
            }
            fn get(p: &mut &[u8]) -> Option<Self> {
                #[repr(u8)]
                enum Tag { $($variant),+ }
                match u8::get(p)? {
                    $(n if n == Tag::$variant as u8 => Some(Self::$variant $(($(variants!(@read $arg p)),+))?),)+
                    _ => None,
                }
            }
        }
    };
    (@read $name:ident $p:ident) => { Wire::get($p)? };
}

fields!(IntTy, bits, signed);
fields!(Sym, id, off);
fields!(Slot, size, align, arg, born, ret);
fields!(GuardSize, insts, cost, blocks);
fields!(CAgg, size, align, fields);
fields!(CSig, conv, args, ret, n_fixed, ret_narrow, unwinds, math);
fields!(Access, read, write);

fields!(relax_backend::asm::PReg, vec, n);
fields!(AsmMemContract, present, reads_mask, writes_mask, nocapture_mask, bounded);

// black_box lowers to an empty asm barrier, including on Wasm.
impl Wire for AsmBlock {
    fn put(&self, out: &mut Vec<u8>) {
        assert!(self.is_empty());
        self.ins.put(out);
        self.regs.put(out);
        self.writes.put(out);
        self.opts.put(out);
        self.mem.put(out);
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        Some(AsmBlock { code: Vec::new(), fixups: Vec::new(), outs: Vec::new(),
            ins: Wire::get(p)?, regs: Wire::get(p)?, writes: Wire::get(p)?,
            opts: Wire::get(p)?, mem: Wire::get(p)? })
    }
}

impl Wire for std::sync::Arc<SwitchTable> {
    fn put(&self, out: &mut Vec<u8>) {
        self.min.put(out);
        self.targets.put(out);
        self.default.put(out);
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        Some(Self::new(SwitchTable::new(i64::get(p)?, Vec::get(p)?, u32::get(p)?)))
    }
}
variants!(Builtin, MemorySize, MemoryGrow, AtomicWait32, AtomicWait64, AtomicNotify, Memcpy, Memmove, Memset,
    CatchPanic, Nop, One, KeyCreate, KeyGet, KeySet);
variants!(HostBind, Import(a, b), Builtin(a), Trap);
variants!(Cls, I, F32, F64, V128, V256, V512);
variants!(VW, B, H, S, D);
variants!(NanBits, Host, Intel, Neon);
variants!(RoundTo, Floor, Ceil, Trunc, Away, Even);
variants!(VX, FAdd(a, b), FSub(a, b), FMul(a, b), FDiv(a, b), FMinLt(a), FMaxGt(a), FMinNeon(a), FMaxNeon(a),
    FCmp(a, b), ICmp(a, b), ShlV(a), ShrSV(a), ShrUV(a), UCmp(a, b), FMinNum(a), FMaxNum(a), Narrow(a),
    FCvtNarrow, Add(a), Sub(a), MulLo(a), MinS(a), MaxS(a), MinU(a), MaxU(a), CmpEq(a), CmpGtS(a), AddSatU(a),
    SubSatU(a), AddSatS(a), SubSatS(a), AvgU(a), And, Or, Xor, AndNot, ZipLo(a), ZipHi(a), MaddH, MaddUbs,
    SadU8, PackUsH, PackSsH, PackSsS, PackUsS, ByteShuffle, Clmul(a), X86Sha1Rnds4(a), X86Sha1NextE,
    X86Sha1Msg1, X86Sha1Msg2, X86Sha256Msg1, X86Sha256Msg2, ArmSha1Su1, ArmSha256Su0, ArmSha1H,
    X86Sha256Rnds2, ArmSha1C, ArmSha1P, ArmSha1M, ArmSha1Su0, ArmSha256H, ArmSha256H2, ArmSha256Su1, SDot,
    UDot, ArmUShl(a), ArmSShl(a), FNeg(a), FAbs(a), FSqrt(a, b), FRound(a, b), FToI(a), IToF(a), Neg(a),
    FCvtLo, Abs(a), ShlI(a, b), ShrUI(a, b), ShrSI(a, b), ShufS(a), BytesShrI(a), BytesShlI(a), WidenLoU(a),
    WidenHiU(a), WidenLoS(a), WidenHiS(a), PairAddLongU(a), Splat(a), Extract(a, b), Insert(a, b), MoveMaskB,
    MoveMask(a), AddAcross(a), MaxAcrossU(a), FromLo64, Join, Half(a));
variants!(BitOp, Popcnt, Clz, Ctz, Bswap, Rev);
variants!(IOp, Add, Sub, Mul, And, Or, Xor, Shl, Shr, Div, Rem, MulHi, Rotl, Bzhi, Crc32B, Crc32H, Crc32W,
    Crc32X, Crc32CB, Crc32CH, Crc32CW, Crc32CX);
variants!(Cond, Eq, Ne, Lt, Le, Gt, Ge);
variants!(Cmp, R(a, b, c, d), K(a, b, c, d), F(a, b, c, d), O(a, b, c, d));
variants!(FOp, Add, Sub, Mul, Div, Min, Max, MinLt, MaxGt);
variants!(FUn, Neg, Abs, Sqrt, Floor, Ceil, Trunc, RoundEven, RoundAway);
variants!(Conv, IntToInt(a), IntToF(a, b), FToInt(a, b), F32ToF64, F64ToF32, BitsToF(a), FToBits(a));
variants!(Mem, Int(a, b), F32, F64);
variants!(Callee, Fn(a), Indirect(a), Host(a), CHost(a, b), CIndirect(a, b), CFn(a, b), Asm(a), Part(a));
variants!(CArg, Scalar(a), Agg(a));
variants!(CConv, Host, SysV64, Win64, Aapcs64, Darwin64);
variants!(AtomOrd, Relaxed, Acquire, Release, AcqRel, SeqCst, Volatile);
variants!(RmwOp, Xchg, Add, Sub, And, Nand, Or, Xor, Max, Min, UMax, UMin);
variants!(Inst {Coverage}, Iconst(a, b), Fconst(a, b, c), Mov(a, b), IBin(a, b, c, d, e),
    IBinI(a, b, c, d, e), INeg(a, b, c), INot(a, b, c), IBit(a, b, c), ICmp(a, b, c, d, e),
    ICmpI(a, b, c, d, e), FBin(a, b, c, d, e), FUnary(a, b, c, d), FCmp(a, b, c, d, e), Conv(a, b, c),
    Load(a, b, c, d), Store(a, b, c, d), LoadX(a, b, c, d, e, f), StoreX(a, b, c, d, e, f), SlotAddr(a, b),
    Addr(a, b), FnAddr(a, b), Call(a, b, c), Copy(a, b, c), Sel(a, b, c, d), SelCmp(a, b, c, d),
    FMulAdd(a, b, c, d, e, f, g), AtomicLoad(a, b, c, d), AtomicStore(a, b, c, d),
    AtomicRmw(a, b, c, d, e, f), AtomicCas(a, b, c, d, e, f, g), Fence(a, b), StorageDead(a), FpEnv(a, b),
    Cpuid(a, b, c), Xgetbv(a, b), TlsAddr(a, b), TlsStatic(a, b), VSel(a, b, c, d),
    VFma(a, b, c, d, e, f, g, h), VSplat(a, b), VConst(a, b), VExtract(a, b, c), VInsert(a, b, c, d),
    VLoad(a, b, c), VStore(a, b, c), VLoadX(a, b, c, d, e), VStoreX(a, b, c, d, e), VMaskLoad(a, b, c, d, e),
    VMaskStore(a, b, c, d, e), VAny(a, b), VGather(a, b, c), VTbl(a, b, c, d), VShuffle(a, b, c, d),
    VX(a, b, c, d), VX3(a, b, c, d, e));
variants!(Term, Jump(a), Branch(a, b, c), BranchCmp(a, b, c), Ret(a), Unreachable, Invoke(a, b), Resume,
    Switch(a, b));

impl Wire for [VReg; 4] {
    fn put(&self, out: &mut Vec<u8>) { for x in self { x.put(out); } }
    fn get(p: &mut &[u8]) -> Option<Self> {
        Some([VReg::get(p)?, VReg::get(p)?, VReg::get(p)?, VReg::get(p)?])
    }
}

// Keep the inline contexts used by the optimizer and the Wasm profiler.
// The target has no native debug locations, patch guards or stack maps.
impl Wire for Block {
    fn put(&self, out: &mut Vec<u8>) {
        self.insts.put(out);
        self.term.put(out);
        self.count.to_bits().put(out);
        for &pos in &self.pos { (pos_ctx(pos) as u32).put(out); }
        (pos_ctx(self.term_pos) as u32).put(out);
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        let insts = Vec::get(p)?;
        let term = Term::get(p)?;
        let count = f32::from_bits(u32::get(p)?);
        let mut pos = Vec::with_capacity(insts.len());
        for _ in 0..insts.len() { pos.push(pos_with_ctx(0, u32::get(p)? as u64)); }
        let term_pos = pos_with_ctx(0, u32::get(p)? as u64);
        Some(Block { insts, term, count, pos, term_pos })
    }
}

impl Wire for Func {
    fn put(&self, out: &mut Vec<u8>) {
        self.name.put(out);
        self.file.put(out);
        self.used_features.put(out);
        self.vregs.put(out);
        self.params.put(out);
        self.rets.put(out);
        self.slots.put(out);
        self.blocks.put(out);
        self.noalias.put(out);
        self.deref.put(out);
        self.cabi.put(out);
        self.sret.put(out);
        self.sret_callees.put(out);
        self.nocapture.put(out);
        self.owned.put(out);
        self.nonnull.put(out);
        self.param_ints.put(out);
        self.ranged.put(out);
        self.naked.put(out);
        self.keep_frames.put(out);
        self.guard_size.put(out);
        self.halves.put(out);
        self.inl.put(out);
        self.inl_slots.put(out);
        self.hints.to_string().put(out);
    }
    fn get(p: &mut &[u8]) -> Option<Self> {
        let mut f = Func::new(String::get(p)?, u32::get(p)?);
        f.full = true;
        f.used_features = Wire::get(p)?;
        f.vregs = Wire::get(p)?;
        f.params = Wire::get(p)?;
        f.rets = Wire::get(p)?;
        f.slots = Wire::get(p)?;
        f.blocks = Wire::get(p)?;
        f.noalias = Wire::get(p)?;
        f.deref = Wire::get(p)?;
        f.cabi = Wire::get(p)?;
        f.sret = Wire::get(p)?;
        f.sret_callees = Wire::get(p)?;
        f.nocapture = Wire::get(p)?;
        f.owned = Wire::get(p)?;
        f.nonnull = Wire::get(p)?;
        f.param_ints = Wire::get(p)?;
        f.ranged = Wire::get(p)?;
        f.naked = Wire::get(p)?;
        f.keep_frames = Wire::get(p)?;
        f.guard_size = Wire::get(p)?;
        f.halves = Wire::get(p)?;
        f.inl = Wire::get(p)?;
        f.inl_slots = Wire::get(p)?;
        let hints = String::get(p)?;
        if !hints.is_empty() {
            f.hints = relax_base::hints::parse_relax_hint_attr(&["relax_hint"], &hints).ok()?;
        }
        Some(f)
    }
}
