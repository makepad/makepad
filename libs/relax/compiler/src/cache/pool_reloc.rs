//! Relocations of unlinked pool records. Capture and link share the site checks.
//! Addresses are final receiver addresses, never addresses of the writable view.
#![forbid(unsafe_code)]

use relax_backend::asm::TargetArch::{self, Arm64, X64};
use relax_backend::rir::{x64_lea_disp32_start, Reloc, RelocAt, RelocKind};
use relax_pool_wire::slab::{self, FixupKind, IatImport, IatKind, SlabFixup, SlabKind, SlabTls};
use relax_pool_wire::{RelocField as Field, RelocRole as Role, WireReloc};
use std::collections::BTreeSet;
use std::ops::Range;
use Field::*;
use Role::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelocError {
    Coverage,
    AbsoluteValue,
    Illegal { arch: TargetArch, field: Field, role: Role },
    Local(u32),
    Addend(u32),
    Bounds(u32),
    Alignment(u32),
    Opcode(u32),
    Placeholder(u32),
    Overlap(u32),
    Pair(u32),
    /// The receiver has no value of the role and field `reloc` asks for: what it binds the
    /// local to, and the thread-local key and slow path it offers.
    Binding { reloc: WireReloc, local: Option<Local>, tls_key: Option<Key>, tls_slow: bool },
    Overflow(u32),
    Range(u32),
    IslandRequired { off: u32, pc: u64, target: u64 },
}

/// Check the vocabulary independently of a particular placement or symbol table.
pub fn legal(arch: TargetArch, field: Field, role: Role) -> bool {
    matches!((arch, field, role),
        (_, Pool64, Sym | Slot | Thunk | Call | Body | TlsKey | TlsSlow | Resume)
        | (_, Note | Imm32, Sym)
        | (X64, Imm32, TlsKey)
        | (X64, X64Rel32, Sym | Slot | Thunk | Body | Call | TlsSlow | Resume)
        | (X64, X64Branch32, Sym | Call | TlsSlow | Resume)
        | (Arm64, A64Branch26, Sym | Call | TlsSlow | Resume)
        | (Arm64, A64Adrp | A64AddLo12, Sym | Slot | Body | Thunk | Call)
        | (Arm64, A64LdrLo12X, Sym | Slot | Body)
        | (Arm64, A64LdrUImm12X, TlsKey)
        | (Arm64, A64MovzMovk, Sym)
    )
}

fn check_record(arch: TargetArch, r: WireReloc, code_len: u64, locals: u64) -> Result<(), RelocError> {
    if !legal(arch, r.field, r.role) {
        return Err(RelocError::Illegal { arch, field: r.field, role: r.role });
    }
    let singleton = matches!(r.role, TlsKey | TlsSlow | Resume);
    if singleton != (r.local == WireReloc::NO_LOCAL) || (!singleton && r.local as u64 >= locals) {
        return Err(RelocError::Local(r.off));
    }
    if r.addend != 0 && (r.role != Sym || r.field == Note) {
        return Err(RelocError::Addend(r.off));
    }
    if r.field == Note && r.off != 0 {
        return Err(RelocError::Bounds(r.off));
    }
    r.check(code_len, locals).map_err(|_| RelocError::Bounds(r.off))?;
    if arch == Arm64 && !matches!(r.field, Pool64 | Imm32 | Note) && r.off & 3 != 0 {
        return Err(RelocError::Alignment(r.off));
    }
    Ok(())
}

/// Capture one fixup with the caller's record-local ordinal (NO_LOCAL for
/// singletons). Never persist a runtime symbol or slot id. Finish the record
/// with `validate_relocs` to check instructions, pairs and disjointness.
pub fn rir_fixup_to_wire(
    arch: TargetArch, fixup: RelocAt, local: u32, code_len: u64, locals: u64,
) -> Result<WireReloc, RelocError> {
    let field = match fixup.kind {
        RelocKind::Pool64 => Pool64,
        RelocKind::X64Rel32 => X64Rel32,
        RelocKind::X64Branch32 => X64Branch32,
        RelocKind::A64Adrp => A64Adrp,
        RelocKind::A64AddLo12 => A64AddLo12,
        RelocKind::A64LdrLo12X => A64LdrLo12X,
        RelocKind::A64LdrUImm12X => A64LdrUImm12X,
        RelocKind::Imm32 => Imm32,
        RelocKind::A64MovzMovk => A64MovzMovk,
        RelocKind::A64Branch26 => A64Branch26,
        RelocKind::Note => Note,
        RelocKind::A64CoverageBit { .. } => return Err(RelocError::Coverage),
    };
    let (role, addend) = match fixup.target {
        Reloc::Sym(s) => (Sym, s.off),
        Reloc::Slot(_) => (Slot, 0),
        Reloc::Thunk(_) => (Thunk, 0),
        Reloc::Call(_) => (Call, 0),
        Reloc::Body(_) => (Body, 0),
        Reloc::TlsKey => (TlsKey, 0),
        Reloc::TlsSlow => (TlsSlow, 0),
        Reloc::Resume => (Resume, 0),
        Reloc::Value(_) => return Err(RelocError::AbsoluteValue),
    };
    let r = WireReloc { off: fixup.at, field, role, local, addend };
    check_record(arch, r, code_len, locals)?;
    Ok(r)
}

// Only read after check_record has bounded the full field, including both MOVs.
fn word(code: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(code[at..at + 4].try_into().unwrap())
}

// Return the start of the bytes needed for validation, so an earlier write
// cannot change an opcode or ModRM byte underneath a checked displacement.
fn check_site(arch: TargetArch, code: &[u8], r: WireReloc) -> Result<usize, RelocError> {
    let at = r.off as usize;
    let bad = RelocError::Opcode(r.off);
    let prefix = &code[..at];
    match r.field {
        X64Branch32 => {
            if !matches!(prefix.last(), Some(0xe8 | 0xe9)) { return Err(bad); }
            return Ok(at - 1);
        }
        X64Rel32 => {
            let [.., op, m] = *prefix else { return Err(bad) };
            // mod=00, r/m=101. Accept the pool's RIP-relative loads, address
            // materialization and indirect calls/jumps, and inline asm stores.
            if m & 0xc7 != 5 || !matches!((op, m & 0x38),
                (0x8b | 0x8d | 0x89, _) | (0xff, 0x10 | 0x20) | (0xc7, 0) | (0x80, 0x38))
            {
                return Err(bad);
            }
            let tail = match op { 0xc7 => 4, 0x80 => 1, _ => 0 };
            if code.len() - at < 4 + tail { return Err(RelocError::Bounds(r.off)); }
            return Ok(if matches!(prefix, [.., 0x40..=0x4f, _, _]) { at - 3 } else { at - 2 });
        }
        Imm32 | Pool64 => {
            if code[at..at + r.field.width() as usize].iter().any(|&b| b != 0) {
                return Err(RelocError::Placeholder(r.off));
            }
            if r.role == TlsKey && r.field == Imm32 {
                if !matches!(prefix, [.., 0x64 | 0x65, 0x4c, 0x8b, 0x1c, 0x25]) { return Err(bad); }
                return Ok(at - 5);
            }
            // An asm Abs32 is a raw word. For a recognized LEA protect its
            // opcode too, even before the receiver knows the symbol class.
            if arch == X64 && r.field == Imm32 {
                return Ok(x64_lea_disp32_start(code, at).unwrap_or(at));
            }
        }
        Note => {}
        field => {
            let w = word(code, at);
            let valid = match field {
                A64Adrp => w & 0x9f00_0000 == 0x9000_0000 && w & 31 != 31,
                A64AddLo12 => w & 0xffc0_0000 == 0x9100_0000,
                A64LdrLo12X | A64LdrUImm12X => w & 0xffc0_0000 == 0xf940_0000,
                A64Branch26 => w & 0x7c00_0000 == 0x1400_0000,
                A64MovzMovk => {
                    let hi = word(code, at + 4);
                    w & 0xffe0_0000 == 0xd280_0000 && hi & 0xffe0_0000 == 0xf2a0_0000
                        && w & 31 != 31 && w & 31 == hi & 31
                }
                _ => unreachable!(),
            };
            if !valid { return Err(bad); }
        }
    }
    Ok(at)
}

/// Check an unlinked record, in any relocation order. Notes have no extent.
/// A page producer and its consumer must be adjacent in code, use the same
/// symbol expression and pass the page through the same register.
pub fn validate_relocs(
    arch: TargetArch, code: &[u8], relocs: &[WireReloc], locals: u64,
) -> Result<(), RelocError> {
    let (mut ordered, mut last) = (true, 0);
    for r in relocs {
        check_record(arch, *r, code.len() as u64, locals)?;
        if r.field != Note {
            ordered &= last <= r.off;
            last = r.off;
        }
    }
    let sites = relocs.iter().filter(|r| r.field != Note);
    if ordered { return check_sites(arch, code, sites); }
    let mut sorted: Vec<&WireReloc> = Vec::with_capacity(relocs.len());
    sorted.extend(sites);
    sorted.sort_unstable_by_key(|r| r.off);
    check_sites(arch, code, sorted)
}

fn check_sites<'a>(arch: TargetArch, code: &[u8], sites: impl IntoIterator<Item = &'a WireReloc>) -> Result<(), RelocError> {
    let mut end = 0;
    let mut page: Option<&WireReloc> = None;
    for r in sites {
        let start = check_site(arch, code, *r)?;
        if start < end { return Err(RelocError::Overlap(r.off)); }
        let at = r.off as usize;
        let low = matches!(r.field, A64AddLo12 | A64LdrLo12X);
        if let Some(p) = page.take() {
            if !low || at != end || (p.role, p.local, p.addend) != (r.role, r.local, r.addend)
                || word(code, p.off as usize) & 31 != (word(code, at) >> 5) & 31
            {
                return Err(RelocError::Pair(p.off));
            }
        } else if low {
            return Err(RelocError::Pair(r.off));
        }
        if r.field == A64Adrp { page = Some(r); }
        end = at + r.field.width() as usize;
    }
    if let Some(p) = page { return Err(RelocError::Pair(p.off)); }
    Ok(())
}

/// A receiver resolves each local once, including any callable hook. Keep
/// domain offsets distinct from arbitrary 32-bit literals and reach notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    Symbol(u64),
    Domain(u32),
    TlsBase,
    ReachNote,
    Function { table: u64, body: u64, callable: u64, thunk: u64 },
}

/// The receiver chooses the key shape. A pooled key retains both halves of
/// a two-load key or the sign-extended byte offset used on ARM64 Linux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Pooled(u64),
    X64Disp(i32),
    Arm64ByteOffset(u64),
}

#[derive(Default)]
pub struct Receiver<'a> {
    pub locals: &'a [Local],
    pub tls_key: Option<Key>,
    pub tls_slow: Option<u64>,
    pub resume: Option<u64>,
}

impl Receiver<'_> {
    fn resolve(&self, arch: TargetArch, r: WireReloc, code: &[u8]) -> Result<u64, RelocError> {
        let local = self.locals.get(r.local as usize);
        let bad = || RelocError::Binding {
            reloc: r, local: local.copied(), tls_key: self.tls_key, tls_slow: self.tls_slow.is_some(),
        };
        let value = match (r.role, local) {
            (Sym, Some(Local::ReachNote)) if r.field == Note => 0,
            (Sym, Some(Local::TlsBase)) if r.field == Pool64 && r.addend == 0
                && self.tls_key.is_some() && self.tls_slow.is_some_and(|p| p != 0) => 0,
            (Sym, Some(Local::Symbol(v))) if r.field != Note => *v,
            (Sym, Some(Local::Domain(v))) => {
                match r.field {
                    Imm32 if arch == X64 => {
                        x64_lea_disp32_start(code, r.off as usize).ok_or(RelocError::Opcode(r.off))?;
                    }
                    Pool64 | A64MovzMovk => {}
                    _ => return Err(bad()),
                }
                u64::from(*v)
            }
            (Slot, Some(Local::Function { table, .. })) => *table,
            (Body, Some(Local::Function { body, .. })) => *body,
            (Thunk, Some(Local::Function { callable, .. })) => *callable,
            (Call, Some(Local::Function { thunk, .. })) => *thunk,
            (TlsKey, _) => match (r.field, self.tls_key) {
                (Pool64, Some(Key::Pooled(key))) => key,
                (Imm32, Some(Key::X64Disp(d))) => d as u32 as u64,
                (A64LdrUImm12X, Some(Key::Arm64ByteOffset(d))) => d,
                _ => return Err(bad()),
            },
            (TlsSlow, _) => self.tls_slow.ok_or_else(bad)?,
            (Resume, _) => self.resume.ok_or_else(bad)?,
            _ => return Err(bad()),
        };
        let sum = i128::from(value) + i128::from(r.addend);
        if r.field == Imm32 && matches!(local, Some(Local::Domain(_)))
            && sum > i128::from(i32::MAX)
        {
            return Err(RelocError::Range(r.off));
        }
        u64::try_from(sum).map_err(|_| RelocError::Overflow(r.off))
    }
}

// Build the complete little-endian replacement in a register. The writing
// pass below only copies bytes and never consults a resolver.
fn encode(code: &[u8], base: u64, r: WireReloc, target: u64) -> Result<u64, RelocError> {
    let at = r.off as usize;
    let range = RelocError::Range(r.off);
    let pc = base + u64::from(r.off);
    let insn = || word(code, at);
    let w = match r.field {
        Pool64 => return Ok(target),
        Note => return Ok(0),
        Imm32 => u32::try_from(target).map_err(|_| range)?,
        X64Branch32 | X64Rel32 => {
            let pc = pc + 4;
            i32::try_from(i128::from(target) - i128::from(pc)).map_err(|_| {
                if r.field == X64Branch32 { RelocError::IslandRequired { off: r.off, pc, target } }
                else { range }
            })? as u32
        }
        A64Adrp => {
            let pages = i128::from(target >> 12) - i128::from(pc >> 12);
            if !(-(1 << 20)..1 << 20).contains(&pages) { return Err(range); }
            let d = pages as u32;
            (insn() & 0x9f00_001f) | ((d & 3) << 29) | (((d >> 2) & 0x7ffff) << 5)
        }
        A64AddLo12 | A64LdrLo12X | A64LdrUImm12X => {
            let imm = if r.field == A64AddLo12 {
                target & 0xfff
            } else {
                if target & 7 != 0 { return Err(RelocError::Alignment(r.off)); }
                if r.field == A64LdrLo12X { (target & 0xfff) >> 3 } else { target >> 3 }
            };
            if imm > 0xfff { return Err(range); }
            (insn() & !(0xfff << 10)) | ((imm as u32) << 10)
        }
        A64MovzMovk => {
            // The wire field spans two X instructions, with 16 value bits each.
            let v = u32::try_from(target).map_err(|_| range)?;
            let lo = (insn() & !(0xffff << 5)) | ((v & 0xffff) << 5);
            let hi = (word(code, at + 4) & !(0xffff << 5)) | ((v >> 16) << 5);
            return Ok(u64::from(lo) | (u64::from(hi) << 32));
        }
        A64Branch26 => {
            if target & 3 != 0 { return Err(RelocError::Alignment(r.off)); }
            let bytes = i128::from(target) - i128::from(pc);
            if !(-(1 << 27)..1 << 27).contains(&bytes) {
                return Err(RelocError::IslandRequired { off: r.off, pc, target });
            }
            (insn() & 0xfc00_0000) | (((bytes >> 2) as u32) & 0x03ff_ffff)
        }
    };
    Ok(u64::from(w))
}

/// Patch an entire unpublished body. On any error, including a branch that
/// needs an island at this placement, every byte retains its original value.
pub fn patch_reloc(
    arch: TargetArch, code: &mut [u8], base: u64, relocs: &[WireReloc], receiver: &Receiver<'_>,
) -> Result<(), RelocError> {
    patch_reloc_with_scratch(arch, code, base, relocs, receiver, &mut Vec::new())
}

/// Reuse staging space across a range while committing each piece only
/// after its last target and encoding have passed validation.
pub(crate) fn patch_reloc_with_scratch(
    arch: TargetArch, code: &mut [u8], base: u64, relocs: &[WireReloc], receiver: &Receiver<'_>, patches: &mut Vec<u64>,
) -> Result<(), RelocError> {
    patches.clear();
    base.checked_add(code.len() as u64).ok_or(RelocError::Overflow(0))?;
    validate_relocs(arch, code, relocs, receiver.locals.len() as u64)?;
    patches.reserve(relocs.len());
    for &r in relocs {
        if arch == Arm64 && base & 3 != 0 && !matches!(r.field, Note | Pool64 | Imm32) {
            return Err(RelocError::Alignment(r.off));
        }
        let target = receiver.resolve(arch, r, code)?;
        patches.push(encode(code, base, r, target)?);
    }
    for (r, value) in relocs.iter().zip(patches.iter()) {
        let at = r.off as usize;
        let size = r.field.width() as usize;
        code[at..at + size].copy_from_slice(&value.to_le_bytes()[..size]);
    }
    Ok(())
}

// ------------------------------------------------------------ prelinked slabs

/// What a record's local is to the slab being built (`relax_pool_wire::slab`). Ordinals index the
/// builder's own lists of the slab's functions, data objects and imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabLocal {
    Function(u32),
    /// A constant or vtable in RODATA.
    Data(u32),
    /// A Base function or constant an App body names, by its offset from the Base slab.
    BaseFunction(u32),
    BaseData(u32),
    HostFn(u32),
    HostData(u32),
    /// A static: its offset in the domain block.
    Domain(u32),
    /// A thread-local: its offset in the thread's block, or (`fixed`) its signed offset from the
    /// thread pointer.
    Tls { fixed: bool, off: u32 },
    TlsBase,
    /// A number the builder assigns for good, as a call site's.
    Const(u32),
    ReachNote,
}

/// Why a record cannot go into a slab. `off` is the relocation's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabRelocError {
    Reloc(RelocError),
    /// The local has no meaning for the relocation's role and field.
    Binding { off: u32, local: Option<SlabLocal> },
    /// A Base slab names another slab.
    BaseEdge(u32),
    /// Read-only data holds the address of a static, which every domain has its own copy of.
    DomainPointer(u32),
    /// The address of a host variable in a word of a read-only page: only a write at launch could
    /// supply it.
    LaunchLiteral { off: u32, import: u32 },
    /// An instruction reads data of another slab directly: no field of it can go through the IAT.
    FarData(u32),
    /// A thread-local outside the windows the slab reserves.
    TlsWindow(u32),
    /// An ordinal, a table entry `SlabRefs` never saw, or an import without a name to find it by.
    Unknown(u32),
}

impl From<RelocError> for SlabRelocError {
    fn from(e: RelocError) -> Self { Self::Reloc(e) }
}

/// What every record of one slab is linked for. No part of it is a domain's: the thread-local
/// contract is constants (`relax_pool_wire::slab`), equal for all of them.
#[derive(Clone, Debug)]
pub struct SlabEnv {
    pub arch: TargetArch,
    pub kind: SlabKind,
    pub tls_key: Key,
    /// The windows of every thread's block, and from its thread pointer, that are the slab's.
    pub tls_block: Range<u32>,
    pub tls_fixed: Range<i32>,
    /// The runtime entries, as imports.
    pub tls_slow: u32,
    pub resume: u32,
}

impl SlabEnv {
    /// The contract as the slab's header and key hold it.
    pub fn wire_tls(&self) -> SlabTls {
        SlabTls {
            key: match self.tls_key { Key::Pooled(k) | Key::Arm64ByteOffset(k) => k, Key::X64Disp(d) => d as i64 as u64 },
            block_off: self.tls_block.start, block_len: self.tls_block.len() as u32,
            fixed_off: self.tls_fixed.start, fixed_len: self.tls_fixed.len() as u32,
        }
    }
}

/// A stub at the start of CODE that reaches code outside the slab through the IAT. Base stubs
/// share the word that holds the Base slab's address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Veneer { Base(u32), Host(u32) }

/// An IAT word: the Base slab's address plus an offset, an import, or the entry of a function of
/// this slab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IatWord { Base(u32), Host(u32), Function(u32) }

/// A place in the slab itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spot {
    Function(u32),
    Data(u32),
    Veneer(Veneer),
    Word(IatWord),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlabRef {
    /// The same bits in every process and domain that can load the slab.
    Constant,
    /// `Spot` plus the relocation's addend.
    Here(Spot),
    /// An instruction that made the address loads it from the IAT instead.
    Load(IatWord),
    /// The Base slab's address plus this, in an 8-byte word.
    Base(u32),
    /// Writable data: the domain block's address plus this, and a copy of a host variable's IAT word.
    Domain(u32),
    Import(u32),
}

/// Where a record's bytes go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabPart { Code, Rodata, RwData }

fn slab_ref(env: &SlabEnv, part: SlabPart, code: &[u8], r: WireReloc, local: Option<SlabLocal>) -> Result<SlabRef, SlabRelocError> {
    use SlabLocal as L;
    let off = r.off;
    let bad = SlabRelocError::Binding { off, local };
    let word = r.field == Pool64;
    if part != SlabPart::Code && (!word || r.role == TlsKey
        || matches!(local, Some(L::Tls { .. } | L::TlsBase | L::Const(_) | L::ReachNote)))
    {
        return Err(bad);
    }
    // The number itself, whole: an addend could leave the slab's window of thread-locals.
    if matches!(local, Some(L::Tls { .. } | L::Const(_))) && (r.addend != 0 || !matches!(r.field, Pool64 | Imm32 | A64MovzMovk)) {
        return Err(bad);
    }
    let shifted = |v: u32| i64::from(v).checked_add(r.addend).and_then(|v| u32::try_from(v).ok()).ok_or(RelocError::Overflow(off));
    let host = |i| SlabRef::Here(Spot::Veneer(Veneer::Host(i)));
    match (r.role, local) {
        (TlsKey, _) => return Ok(SlabRef::Constant),
        (TlsSlow, _) => return Ok(host(env.tls_slow)),
        (Resume, _) => return Ok(host(env.resume)),
        (Sym, Some(L::ReachNote | L::TlsBase | L::Const(_))) => return Ok(SlabRef::Constant),
        (Sym, Some(L::Tls { fixed, off: at })) => {
            let inside = if fixed { env.tls_fixed.contains(&(at as i32)) } else { env.tls_block.contains(&at) };
            return if inside { Ok(SlabRef::Constant) } else { Err(SlabRelocError::TlsWindow(off)) };
        }
        (Sym, Some(L::Domain(at))) => return match part {
            SlabPart::Code => Ok(SlabRef::Constant),
            SlabPart::Rodata => Err(SlabRelocError::DomainPointer(off)),
            SlabPart::RwData => Ok(SlabRef::Domain(shifted(at)?)),
        },
        _ => {}
    }
    // The rest are addresses, which only a whole word or a pc-relative field holds.
    if matches!(r.field, Note | Imm32 | A64MovzMovk | A64LdrUImm12X) { return Err(bad); }
    let branch = matches!(r.field, X64Branch32 | A64Branch26);
    let foreign = matches!(local, Some(L::BaseFunction(_) | L::BaseData(_)));
    if foreign && env.kind == SlabKind::Base { return Err(SlabRelocError::BaseEdge(off)); }
    // `lea` and the `add` of an ADRP pair have a load of the same size that writes the same register.
    let load = |w| match r.field {
        A64Adrp => Ok(SlabRef::Load(w)),
        // (register 31 is sp to `add`, and no register to `ldr`)
        A64AddLo12 if self::word(code, off as usize) & 31 != 31 => Ok(SlabRef::Load(w)),
        // (REX.W: a 32-bit `lea` would load half of the word)
        X64Rel32 if matches!(code.get(..off as usize), Some([.., 0x48..=0x4f, 0x8d, _])) => Ok(SlabRef::Load(w)),
        _ => Err(SlabRelocError::FarData(off)),
    };
    if r.role == Sym && r.addend != 0 && !matches!(local, Some(L::Data(_) | L::BaseData(_))) { return Err(bad); }
    match (r.role, local) {
        // A table or body word names the slot's current code. The IAT word does, for this slab.
        (Slot | Body, Some(L::Function(i))) => Ok(SlabRef::Here(Spot::Word(IatWord::Function(i)))),
        (Slot | Body, Some(L::BaseFunction(at))) => Ok(SlabRef::Here(Spot::Word(IatWord::Base(at)))),
        (Sym | Call | Thunk, Some(L::Function(i))) => Ok(SlabRef::Here(Spot::Function(i))),
        (Sym | Call | Thunk, Some(L::BaseFunction(at))) if branch => Ok(SlabRef::Here(Spot::Veneer(Veneer::Base(at)))),
        (Sym | Call | Thunk, Some(L::BaseFunction(at))) => if word { Ok(SlabRef::Base(at)) } else { load(IatWord::Base(at)) },
        (Sym, Some(L::Data(i))) if !branch => Ok(SlabRef::Here(Spot::Data(i))),
        (Sym, Some(L::BaseData(at))) if !branch => {
            let at = shifted(at)?;
            if word { Ok(SlabRef::Base(at)) } else { load(IatWord::Base(at)) }
        }
        // A host function's address is its stub's everywhere, so that equal pointers compare equal.
        (Sym, Some(L::HostData(i))) if part == SlabPart::RwData => Ok(SlabRef::Import(i)),
        (Sym, Some(L::HostFn(i))) => Ok(host(i)),
        (Sym, Some(L::HostData(i))) if word => Err(SlabRelocError::LaunchLiteral { off, import: i }),
        (Sym, Some(L::HostData(i))) if !branch => load(IatWord::Host(i)),
        _ => Err(bad),
    }
}

/// The stubs and IAT words a slab's records need, collected before anything is placed. Sets, so
/// neither the order of the records nor the split over workers (`merge`) reaches the slab's bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlabRefs {
    veneers: BTreeSet<Veneer>,
    words: BTreeSet<IatWord>,
}

impl SlabRefs {
    /// Checks one record and adds what it needs, or nothing on an error.
    pub fn note(&mut self, env: &SlabEnv, part: SlabPart, code: &[u8], relocs: &[WireReloc], locals: &[SlabLocal]) -> Result<(), SlabRelocError> {
        validate_relocs(env.arch, code, relocs, locals.len() as u64)?;
        let refs = relocs.iter().map(|&r| slab_ref(env, part, code, r, locals.get(r.local as usize).copied()))
            .collect::<Result<Vec<_>, _>>()?;
        for r in refs {
            match r {
                SlabRef::Here(Spot::Veneer(v)) => {
                    self.words.insert(match v { Veneer::Base(_) => IatWord::Base(0), Veneer::Host(i) => IatWord::Host(i) });
                    self.veneers.insert(v);
                }
                SlabRef::Here(Spot::Word(w)) | SlabRef::Load(w) => { self.words.insert(w); }
                SlabRef::Import(i) => { self.words.insert(IatWord::Host(i)); }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn merge(&mut self, other: Self) {
        self.veneers.extend(other.veneers);
        self.words.extend(other.words);
    }

    pub fn seal(self) -> SlabTables {
        SlabTables { veneers: self.veneers.into_iter().collect(), words: self.words.into_iter().collect() }
    }
}

/// The slab's stubs and IAT words, in the order the slab holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlabTables {
    veneers: Vec<Veneer>,
    words: Vec<IatWord>,
}

/// A function's body, and the pad its calls enter through when an edit may replace it, from CODE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlabFn { pub body: u32, pub pad: Option<u32> }

/// Where everything of a slab lies: segments from its address, functions from CODE, data from
/// RODATA, and the preferred addresses of the slab and of its Base slab.
#[derive(Clone, Copy, Debug)]
pub struct SlabPlace<'a> {
    pub va: u64,
    pub base_va: u64,
    pub code: u32,
    pub rodata: u32,
    pub iat: u32,
    pub functions: &'a [SlabFn],
    pub data: &'a [u32],
}

impl SlabTables {
    const BASE_VENEER: usize = 24;

    fn host_veneer(arch: TargetArch) -> usize { if arch == X64 { 8 } else { 16 } }

    fn base_veneers(&self) -> usize { self.veneers.partition_point(|v| matches!(v, Veneer::Base(_))) }

    /// The bytes at the start of CODE that the stubs take, the Base stubs first.
    pub fn veneers_len(&self, arch: TargetArch) -> usize {
        let base = self.base_veneers();
        base * Self::BASE_VENEER + (self.veneers.len() - base) * Self::host_veneer(arch)
    }

    pub fn iat_len(&self) -> usize { self.words.len() * 8 }

    /// Where `v` is in CODE.
    pub fn veneer(&self, arch: TargetArch, v: Veneer) -> Option<usize> {
        let i = self.veneers.binary_search(&v).ok()?;
        let base = self.base_veneers().min(i);
        Some(base * Self::BASE_VENEER + (i - base) * Self::host_veneer(arch))
    }

    /// The index of `w` in the IAT.
    pub fn word(&self, w: IatWord) -> Option<usize> { self.words.binary_search(&w).ok() }
}

/// `base + off`, for the relocation (or stub, or IAT word) `at`.
fn address(base: u64, off: u64, at: u32) -> Result<u64, SlabRelocError> {
    Ok(base.checked_add(off).ok_or(RelocError::Overflow(at))?)
}

/// Links the records of one slab at their final offsets, on any number of workers.
#[derive(Clone, Copy)]
pub struct SlabLinker<'a> {
    pub env: &'a SlabEnv,
    pub tables: &'a SlabTables,
    pub place: SlabPlace<'a>,
}

impl SlabLinker<'_> {
    /// A function's entry from the slab's address. A Base slab has no pads: nothing edits it.
    fn entry(&self, i: u32) -> Option<u64> {
        let f = self.place.functions.get(i as usize)?;
        if self.env.kind == SlabKind::Base && f.pad.is_some() { return None; }
        Some(u64::from(self.place.code) + u64::from(f.pad.unwrap_or(f.body)))
    }

    fn spot(&self, s: Spot) -> Option<u64> {
        let p = &self.place;
        match s {
            Spot::Function(i) => self.entry(i),
            Spot::Data(i) => Some(u64::from(p.rodata) + u64::from(*p.data.get(i as usize)?)),
            Spot::Veneer(v) => Some(u64::from(p.code) + self.tables.veneer(self.env.arch, v)? as u64),
            Spot::Word(w) => Some(u64::from(p.iat) + self.tables.word(w)? as u64 * 8),
        }
    }

    /// Links a record's bytes `at` bytes into its segment and lists the words that hold an address,
    /// in the order of `relocs`. On an error neither `code` nor `fixups` changes. A branch past its reach is
    /// `RelocError::IslandRequired`, as for any other placement.
    pub fn link(&self, part: SlabPart, code: &mut [u8], at: u32, relocs: &[WireReloc], locals: &[SlabLocal], fixups: &mut Vec<SlabFixup>) -> Result<(), SlabRelocError> {
        let (arch, p) = (self.env.arch, &self.place);
        validate_relocs(arch, code, relocs, locals.len() as u64)?;
        // Data has no pc-relative field, so only CODE needs its own address.
        let base = address(p.va, u64::from(p.code) + u64::from(at), 0)?;
        let len = u32::try_from(code.len()).map_err(|_| RelocError::Overflow(0))?;
        address(base, len.into(), 0)?;
        if part == SlabPart::Code && arch == Arm64 && base & 3 != 0 { return Err(RelocError::Alignment(0).into()); }
        at.checked_add(len).ok_or(RelocError::Overflow(0))?;
        let mut patches = Vec::with_capacity(relocs.len());
        let mut words = Vec::new();
        for &r in relocs {
            let local = locals.get(r.local as usize).copied();
            let unknown = SlabRelocError::Unknown(r.off);
            let mut fix = |kind, target: u64| -> Result<(), SlabRelocError> {
                let target_off = u32::try_from(target).map_err(|_| RelocError::Overflow(r.off))?;
                words.push(SlabFixup { off: at + r.off, kind, target_off });
                Ok(())
            };
            let value = match slab_ref(self.env, part, code, r, local)? {
                SlabRef::Constant => {
                    let l = match local {
                        Some(SlabLocal::Domain(v)) => Local::Domain(v),
                        Some(SlabLocal::TlsBase) => Local::TlsBase,
                        Some(SlabLocal::Const(v) | SlabLocal::Tls { off: v, .. }) => Local::Symbol(v.into()),
                        _ => Local::ReachNote,
                    };
                    // (`TlsBase` asks only whether there is a slow path)
                    let receiver = Receiver { locals: &[l], tls_key: Some(self.env.tls_key), tls_slow: Some(1), resume: None };
                    let r = WireReloc { local: 0, ..r };
                    encode(code, base, r, receiver.resolve(arch, r, code)?)?
                }
                SlabRef::Here(s) => {
                    let to = self.spot(s).ok_or(unknown)?.checked_add_signed(r.addend).ok_or(RelocError::Overflow(r.off))?;
                    if r.field == Pool64 { fix(FixupKind::SelfAddr, to)?; }
                    encode(code, base, r, address(p.va, to, r.off)?)?
                }
                SlabRef::Load(w) => {
                    let to = address(p.va, self.spot(Spot::Word(w)).ok_or(unknown)?, r.off)?;
                    if r.field == A64AddLo12 {
                        if to & 7 != 0 { return Err(RelocError::Alignment(r.off).into()); }
                        // add xd, xn, #lo becomes ldr xd, [xn, #lo]
                        let regs = word(code, r.off as usize) & 0x3ff;
                        u64::from(0xf940_0000 | ((to & 0xfff) as u32 >> 3) << 10 | regs)
                    } else {
                        if r.field == X64Rel32 { patches.push((r.off as usize - 2, 1, 0x8b)); }
                        encode(code, base, r, to)?
                    }
                }
                SlabRef::Base(to) => { fix(FixupKind::BaseAddr, to.into())?; address(p.base_va, to.into(), r.off)? }
                // The template holds no address: the domain's copy and the import get theirs.
                SlabRef::Domain(to) => { fix(FixupKind::Domain, to.into())?; 0 }
                SlabRef::Import(i) => { fix(FixupKind::Import, self.tables.word(IatWord::Host(i)).ok_or(unknown)? as u64)?; 0 }
            };
            patches.push((r.off as usize, r.field.width() as usize, value));
        }
        for (at, len, value) in patches { code[at..at + len].copy_from_slice(&value.to_le_bytes()[..len]); }
        fixups.append(&mut words);
        Ok(())
    }

    /// The stubs, for the start of CODE. They change only registers a slot's thunk may change.
    pub fn veneer_code(&self) -> Result<Vec<u8>, SlabRelocError> {
        let (arch, p) = (self.env.arch, &self.place);
        let mut out = Vec::with_capacity(self.tables.veneers_len(arch));
        for &v in &self.tables.veneers {
            let at = out.len();
            let (iat, base) = match v { Veneer::Base(off) => (IatWord::Base(0), Some(off)), Veneer::Host(i) => (IatWord::Host(i), None) };
            let to = address(p.va, self.spot(Spot::Word(iat)).ok_or(SlabRelocError::Unknown(at as u32))?, at as u32)?;
            let reloc = |off, field| WireReloc { off, field, role: Sym, local: 0, addend: 0 };
            let relocs = match (arch, base) {
                (X64, None) => {
                    // jmp [rip + word]
                    out.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0, 0xcc, 0xcc]);
                    vec![reloc(2, X64Rel32)]
                }
                (X64, Some(off)) => {
                    let off = i32::try_from(off).map_err(|_| RelocError::Range(at as u32))?;
                    // mov r11, [rip + word]; lea r11, [r11 + off]; jmp r11
                    out.extend_from_slice(&[0x4c, 0x8b, 0x1d, 0, 0, 0, 0, 0x4d, 0x8d, 0x9b]);
                    out.extend_from_slice(&off.to_le_bytes());
                    out.extend_from_slice(&[0x41, 0xff, 0xe3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc]);
                    vec![reloc(3, X64Rel32)]
                }
                (Arm64, base) => {
                    // adrp x16, word; ldr x16, [x16, word]; then for a Base stub:
                    // movz x17, off; movk x17, off, lsl 16; add x16, x16, x17
                    let mut code = vec![0x9000_0010, 0xf940_0210u32];
                    if let Some(off) = base { code.extend([0xd280_0011 | (off & 0xffff) << 5, 0xf2a0_0011 | (off >> 16) << 5, 0x8b11_0210]); }
                    code.push(0xd61f_0200); // br x16
                    if base.is_none() { code.push(0); } // udf
                    out.extend(code.iter().flat_map(|w| w.to_le_bytes()));
                    vec![reloc(0, A64Adrp), reloc(4, A64LdrLo12X)]
                }
            };
            let locals = [Local::Symbol(to)];
            patch_reloc(arch, &mut out[at..], address(p.va, u64::from(p.code) + at as u64, at as u32)?, &relocs, &Receiver { locals: &locals, ..Receiver::default() })?;
        }
        Ok(out)
    }

    /// The IAT as the file holds it: zeros for imports, and the addresses that hold where both
    /// slabs are at their preferred ones. Then its rows, and the names `import` gives.
    pub fn iat<'n>(&self, import: impl Fn(u32) -> Option<(IatKind, &'n str)>) -> Result<(Vec<u8>, Vec<IatImport>, String), SlabRelocError> {
        let (mut bytes, mut rows, mut names) = (Vec::with_capacity(self.tables.iat_len()), Vec::new(), String::new());
        for (&w, iat_idx) in self.tables.words.iter().zip(0..) {
            let unknown = SlabRelocError::Unknown(iat_idx);
            let mut row = IatImport { iat_idx, kind: IatKind::SelfAddr, sym_hash: 0, name_off: 0, name_len: 0 };
            let value = match w {
                IatWord::Base(off) => {
                    (row.kind, row.sym_hash) = (IatKind::BaseAddr, off.into());
                    address(self.place.base_va, row.sym_hash, iat_idx)?
                }
                IatWord::Function(i) => {
                    row.sym_hash = self.entry(i).ok_or(unknown)?;
                    address(self.place.va, row.sym_hash, iat_idx)?
                }
                IatWord::Host(i) => {
                    let (kind, name) = import(i).filter(|(kind, name)| kind.named() && !name.is_empty()).ok_or(unknown)?;
                    let narrow = |n: usize| u32::try_from(n).map_err(|_| RelocError::Overflow(iat_idx));
                    (row.kind, row.sym_hash) = (kind, slab::sym_hash(name));
                    (row.name_off, row.name_len) = (narrow(names.len())?, narrow(name.len())?);
                    names.push_str(name);
                    0
                }
            };
            bytes.extend_from_slice(&value.to_le_bytes());
            rows.push(row);
        }
        Ok((bytes, rows, names))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::rir::{self, RelocKind as K, Sym as Symbol};

    const BASE: u64 = 0x4_0000_0000;
    const S: Reloc = Reloc::Sym(Symbol { id: 0, off: 0 });

    fn fix(at: u32, kind: K, target: Reloc) -> RelocAt {
        RelocAt { at, kind, target }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn capture(arch: TargetArch, code: &[u8], fixes: &[RelocAt], locals: usize) -> Vec<WireReloc> {
        fixes.iter().map(|&f| {
            let local = match f.target {
                Reloc::Sym(s) => s.id,
                Reloc::Body(i) | Reloc::Slot(i) | Reloc::Call(i) | Reloc::Thunk(i) => i,
                _ => WireReloc::NO_LOCAL,
            };
            rir_fixup_to_wire(arch, f, local, code.len() as u64, locals as u64).unwrap()
        }).collect()
    }

    // Use link (including its branch reach gate), never patch_resolved alone.
    // The oracle can write part of a failed batch. Our output must stay pristine.
    fn differential(
        arch: TargetArch, code: &[u8], fixes: &[RelocAt], receiver: &Receiver<'_>,
        value: impl Fn(Reloc) -> u64,
    ) -> Result<Vec<u8>, RelocError> {
        let wire = capture(arch, code, fixes, receiver.locals.len());
        let mut expected = code.to_vec();
        let oracle = rir::link(&mut expected, BASE, fixes, &value);
        let mut out = code.to_vec();
        let result = patch_reloc(arch, &mut out, BASE, &wire, receiver);
        assert_eq!(oracle.is_ok(), result.is_ok(), "{fixes:?}: {oracle:?} vs {result:?}");
        if result.is_ok() { assert_eq!(out, expected); } else { assert_eq!(out, code); }
        result.map(|_| out)
    }

    fn symbol(arch: TargetArch, code: &[u8], fixes: &[RelocAt], v: u64) -> Result<Vec<u8>, RelocError> {
        let receiver = Receiver { locals: &[Local::Symbol(v)], ..Receiver::default() };
        differential(arch, code, fixes, &receiver, |t| {
            let Reloc::Sym(s) = t else { panic!() };
            v.wrapping_add(s.off as u64)
        })
    }

    #[test]
    fn branch_and_data_displacement_endpoints() {
        for (opcode, kind) in [(0xe8, K::X64Branch32), (0xe9, K::X64Branch32), (0x8d, K::X64Rel32)] {
            let mut code = [0x48, 0x8d, 0x05, 0, 0, 0, 0];
            if opcode != 0x8d { code[..3].copy_from_slice(&[0x90, 0x90, opcode]); }
            let pc = BASE + 7;
            for d in [i32::MIN as i64 - 1, i32::MIN as i64, -1, 0, i32::MAX as i64, i32::MAX as i64 + 1] {
                let v = pc.checked_add_signed(d).unwrap();
                let result = symbol(X64, &code, &[fix(3, kind, S)], v);
                if let Ok(delta) = i32::try_from(d) {
                    assert_eq!(&result.unwrap()[3..], &delta.to_le_bytes());
                } else if kind == K::X64Branch32 {
                    assert_eq!(result, Err(RelocError::IslandRequired { off: 3, pc, target: v }));
                } else {
                    assert_eq!(result, Err(RelocError::Range(3)));
                }
            }
        }
        let limit = 1 << 27;
        for op in [0x1400_0000, 0x9400_0000] {
            for d in [-limit - 4, -limit, -4, 0, 4, limit - 4, limit] {
                let pc = BASE + 4;
                let v = pc.checked_add_signed(d).unwrap();
                let result = symbol(Arm64, &words(&[0, op]), &[fix(4, K::A64Branch26, S)], v);
                if (-limit..limit).contains(&d) {
                    assert_eq!(word(&result.unwrap(), 4), op | ((d >> 2) as u32 & 0x03ff_ffff));
                } else {
                    assert_eq!(result, Err(RelocError::IslandRequired { off: 4, pc, target: v }));
                }
            }
        }
        assert_eq!(symbol(Arm64, &words(&[0x1400_0000]), &[fix(0, K::A64Branch26, S)], BASE + 2),
            Err(RelocError::Alignment(0)));
    }

    #[test]
    fn page_endpoints_and_scaled_loads() {
        let limit = 1 << 20;
        for (lo, op, low_bits) in [
            (K::A64AddLo12, 0x9100_0061, 0xfff), (K::A64LdrLo12X, 0xf940_0061, 0xff8),
        ] {
            let code = words(&[0x9000_0003, op]);
            let fixes = [fix(4, lo, S), fix(0, K::A64Adrp, S)];
            for pages in [-limit - 1, -limit, -1, 0, 1, limit - 1, limit] {
                for low in [0, low_bits] {
                    let v = BASE.checked_add_signed(pages << 12).unwrap() + low;
                    let result = symbol(Arm64, &code, &fixes, v);
                    assert_eq!(result.is_ok(), (-limit..limit).contains(&pages));
                }
            }
            if lo == K::A64LdrLo12X {
                assert_eq!(symbol(Arm64, &code, &fixes, BASE + 7), Err(RelocError::Alignment(4)));
            }
        }
        for v in [0, 1, 7, 8, 32760, 32761, 32768, u64::MAX] {
            let receiver = Receiver { tls_key: Some(Key::Arm64ByteOffset(v)), ..Receiver::default() };
            let result = differential(Arm64, &words(&[0xf940_0210]),
                &[fix(0, K::A64LdrUImm12X, Reloc::TlsKey)], &receiver, |_| v);
            assert_eq!(result.is_ok(), v % 8 == 0 && v <= 32760);
        }
    }

    #[test]
    fn immediate_and_pool_words_keep_every_bit() {
        for v in [0, 1, 0x8000_ffff, u32::MAX as u64, 1 << 32, 0xffff_ffff_0123_4567, u64::MAX] {
            for arch in [X64, Arm64] {
                assert_eq!(symbol(arch, &[0; 8], &[fix(0, K::Pool64, S)], v).unwrap(), v.to_le_bytes());
                assert_eq!(symbol(arch, &[0; 4], &[fix(0, K::Imm32, S)], v).is_ok(), v <= u32::MAX as u64);
            }
            let code = words(&[0xd280_000f, 0xf2a0_000f, 0x1234_5678]);
            let mov = symbol(Arm64, &code, &[fix(0, K::A64MovzMovk, S)], v);
            if v <= u32::MAX as u64 {
                let bytes = mov.unwrap();
                assert_eq!(word(&bytes, 0), 0xd280_000f | (v as u32 & 0xffff) << 5);
                assert_eq!(word(&bytes, 4), 0xf2a0_000f | (v as u32 >> 16) << 5);
                assert_eq!(word(&bytes, 8), 0x1234_5678);
            } else {
                assert_eq!(mov, Err(RelocError::Range(0)));
            }
        }
    }

    #[test]
    fn signed_addends_and_address_overflow() {
        for addend in [i64::MIN, i64::MIN / 2, -(5 << 30), 5 << 30, i64::MAX] {
            let f = fix(0, K::Pool64, Reloc::Sym(Symbol::new(0).plus(addend)));
            assert_eq!(rir_fixup_to_wire(X64, f, 7, 8, 8).unwrap().addend, addend);
            let expected = (1u64 << 63).checked_add_signed(addend).unwrap();
            assert_eq!(symbol(X64, &[0; 8], &[f], 1 << 63).unwrap(), expected.to_le_bytes());
        }
        for (v, addend) in [(0, -1), (u64::MAX, 1)] {
            let mut code = [0; 8];
            let f = fix(0, K::Pool64, Reloc::Sym(Symbol::new(0).plus(addend)));
            let r = capture(X64, &code, &[f], 1);
            let receiver = Receiver { locals: &[Local::Symbol(v)], ..Receiver::default() };
            assert_eq!(patch_reloc(X64, &mut code, 0, &r, &receiver), Err(RelocError::Overflow(0)));
            assert_eq!(code, [0; 8]);
        }
    }

    #[test]
    fn a_failed_final_fixup_preserves_the_piece_and_can_reuse_scratch() {
        let mut code = [0; 16];
        let fixes = [fix(0, K::Pool64, S), fix(8, K::Pool64, Reloc::Sym(Symbol::new(1).plus(1)))];
        let relocs = capture(X64, &code, &fixes, 2);
        let mut scratch = Vec::new();
        let bad = Receiver { locals: &[Local::Symbol(17), Local::Symbol(u64::MAX)], ..Receiver::default() };
        assert_eq!(patch_reloc_with_scratch(X64, &mut code, BASE, &relocs, &bad, &mut scratch), Err(RelocError::Overflow(8)));
        assert_eq!(code, [0; 16]);
        let valid = Receiver { locals: &[Local::Symbol(23), Local::Symbol(30)], ..Receiver::default() };
        patch_reloc_with_scratch(X64, &mut code, BASE, &relocs, &valid, &mut scratch).unwrap();
        assert_eq!(&code[..8], &23u64.to_le_bytes());
        assert_eq!(&code[8..], &31u64.to_le_bytes());
    }

    #[test]
    fn actual_domain_bodies_and_receiver_tls() {
        use crate::jit::cache_target::MakepadOsTarget::{Arm64Llsc, X86_64};
        use rir::{Cls, Func, Inst, SymClass, Term};
        let mut f = Func::new("domain".into(), 1);
        let x = f.vreg(Cls::I);
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).push(Inst::Addr(x, Symbol::new(0).plus(8)), 11);
        f.blocks[0].term = Term::Ret1(x);
        f.blocks.set_term_pos(0, 12);
        f.aux_mut().notes.push(Symbol::new(1));
        for (t, arch, key, bits) in [
            (X86_64, X64, Key::X64Disp(-64), 0xffff_ffc0),
            (Arm64Llsc, Arm64, Key::Pooled((-64i64) as u64), (-64i64) as u64),
        ] {
            let mut opts = relax_session::Options::default();
            t.configure(&mut opts);
            let c = t.emit_with_symbols(&opts, &f, |_| Some(SymClass::Domain)).unwrap();
            for target in [Reloc::TlsKey, Reloc::TlsSlow, Reloc::Sym(Symbol::new(0).plus(8))] {
                assert!(c.relocs.iter().any(|r| r.target == target));
            }
            assert!(c.relocs.iter().any(|r| r.kind == K::Note));
            let receiver = Receiver { locals: &[Local::Domain(0x1010), Local::ReachNote],
                tls_key: Some(key), tls_slow: Some(BASE + 4096), resume: None };
            differential(arch, &c.code, &c.relocs, &receiver, |target| match target {
                Reloc::TlsKey => bits,
                Reloc::TlsSlow => BASE + 4096,
                Reloc::Sym(s) if s.id == 0 => 0x1018,
                _ => panic!("{target:?}"),
            }).unwrap();
        }
    }

    #[test]
    fn live_words_callable_hook_and_singletons() {
        let table = rir::SlotTable::new(32, 16, 16, 8);
        table.install(0, BASE + 0x1000, 0, BASE + 0x2000, 0);
        table.set_callable_hook(|ctx, _, thunk| thunk + ctx as u64, 0x800);
        #[cfg(target_arch = "aarch64")]
        use relax_backend::arm64::Env;
        #[cfg(not(target_arch = "aarch64"))]
        use relax_backend::x64::Env;
        let mut env = Env::standalone(false);
        env.slots = rir::SlotsPtr(&table);
        env.resume = BASE + 0x4000;
        env.tls_slow = BASE + 0x5000;
        let key = 0xff00_ff00_1234_5678;
        let receiver = Receiver {
            locals: &[Local::Function { table: table.table(0), body: table.body(0),
                callable: table.callable(0), thunk: table.thunk(0) }, Local::ReachNote],
            tls_key: Some(Key::Pooled(key)), tls_slow: Some(env.tls_slow), resume: Some(env.resume),
        };
        let mut fixes: Vec<_> = [Reloc::Slot(0), Reloc::Body(0), Reloc::Thunk(0), Reloc::Call(0),
            Reloc::TlsKey, Reloc::TlsSlow, Reloc::Resume].into_iter().enumerate()
            .map(|(i, r)| fix(i as u32 * 8, K::Pool64, r)).collect();
        fixes.push(fix(0, K::Note, Reloc::Sym(Symbol::new(1))));
        for arch in [Arm64, X64] {
            let bytes = differential(arch, &[0; 56], &fixes, &receiver, |r| {
                if r == Reloc::TlsKey { key } else { env.reloc_value(r) }
            }).unwrap();
            let values: Vec<_> = bytes.chunks_exact(8).map(|w| u64::from_le_bytes(w.try_into().unwrap())).collect();
            assert_eq!(values, [BASE + 0x2000, BASE + 0x2008, BASE + 0x1800, BASE + 0x1000,
                key, BASE + 0x5000, BASE + 0x4000]);
        }
    }

    #[test]
    fn repeated_branches_are_checked_at_each_pc() {
        let edge = BASE - (1 << 27);
        let code = words(&[0x9400_0000, 0x1400_0000, 0x9400_0000, 0x1400_0000]);
        let fixes = [fix(0, K::A64Branch26, Reloc::Call(0)), fix(4, K::A64Branch26, Reloc::TlsSlow),
            fix(8, K::A64Branch26, Reloc::Call(0)), fix(12, K::A64Branch26, Reloc::Call(0))];
        for thunk in [edge, edge + 8, edge + 12, BASE + (1 << 27)] {
            let receiver = Receiver {
                locals: &[Local::Function { table: 0, body: 0, callable: 0, thunk }],
                tls_slow: Some(BASE + 512), ..Receiver::default()
            };
            let result = differential(Arm64, &code, &fixes, &receiver, |t| {
                if t == Reloc::TlsSlow { BASE + 512 } else { thunk }
            });
            if thunk == edge + 12 {
                result.unwrap();
            } else {
                let off = if thunk == edge { 8 } else if thunk == edge + 8 { 12 } else { 0 };
                assert_eq!(result, Err(RelocError::IslandRequired { off, pc: BASE + off as u64, target: thunk }));
            }
        }
    }

    #[test]
    fn capture_and_link_reject_nonportable_or_invalid_records() {
        for (f, e) in [
            (fix(0, K::A64CoverageBit { bit: 3, words: 1 }, Reloc::Value(1)), RelocError::Coverage),
            (fix(0, K::Pool64, Reloc::Value(0)), RelocError::AbsoluteValue),
            (fix(2, K::A64Branch26, S), RelocError::Alignment(2)),
            (fix(u32::MAX, K::Pool64, S), RelocError::Bounds(u32::MAX)),
            (fix(1, K::Note, S), RelocError::Bounds(1)),
            (fix(0, K::Note, Reloc::Sym(Symbol::new(0).plus(1))), RelocError::Addend(0)),
            (fix(0, K::Pool64, Reloc::TlsSlow), RelocError::Local(0)),
        ] {
            assert_eq!(rir_fixup_to_wire(Arm64, f, 0, 8, 1), Err(e));
        }
        let r = rir_fixup_to_wire(Arm64, fix(0, K::Pool64, S), 0, 8, 1).unwrap();
        for bad in [
            WireReloc { local: WireReloc::NO_LOCAL, ..r }, WireReloc { local: 1, ..r },
            WireReloc { role: Resume, ..r }, WireReloc { role: Body, addend: 1, ..r },
            WireReloc { off: 1, ..r }, WireReloc { field: X64Rel32, ..r },
            WireReloc { field: A64Branch26, role: Slot, ..r },
            WireReloc { field: A64Adrp, off: 2, ..r }, WireReloc { field: Note, off: 1, ..r },
        ] {
            assert!(validate_relocs(Arm64, &[0; 8], &[bad], 1).is_err(), "{bad:?}");
        }
        assert_eq!(validate_relocs(X64, &[1; 8], &[r], 1), Err(RelocError::Placeholder(0)));
        assert_eq!(validate_relocs(X64, &[0; 12], &[WireReloc { off: 4, ..r }, r], 1), Err(RelocError::Overlap(4)));
        let note = WireReloc { field: Note, ..r };
        validate_relocs(Arm64, &[], &[note, note], 1).unwrap();
        validate_relocs(Arm64, &[0; 8], &[note, r, note], 1).unwrap();
        assert!(Field::from_u8(11).is_err());
        assert!(Role::from_u8(8).is_err());
    }

    #[test]
    fn link_and_capture_share_the_field_role_matrix() {
        let fields = [K::Pool64, K::X64Rel32, K::X64Branch32, K::A64Adrp, K::A64AddLo12,
            K::A64LdrLo12X, K::A64LdrUImm12X, K::Imm32, K::A64MovzMovk, K::A64Branch26, K::Note];
        let targets = [S, Reloc::Slot(7), Reloc::Thunk(7), Reloc::Call(7), Reloc::Body(7),
            Reloc::TlsKey, Reloc::TlsSlow, Reloc::Resume];
        for arch in [Arm64, X64] {
            for (i, &kind) in fields.iter().enumerate() {
                let field = Field::from_u8(i as u8).unwrap();
                for (j, &target) in targets.iter().enumerate() {
                    let role = Role::from_u8(j as u8).unwrap();
                    let local = if j >= 5 { WireReloc::NO_LOCAL } else { 0 };
                    let r = WireReloc { off: 0, field, role, local, addend: 0 };
                    let captured = rir_fixup_to_wire(arch, fix(0, kind, target), local, 8, 1);
                    if legal(arch, field, role) {
                        assert_eq!(captured, Ok(r));
                        assert_eq!(check_record(arch, r, field.width(), 1), Ok(()));
                        if field != Note {
                            assert_eq!(check_record(arch, r, field.width() - 1, 1), Err(RelocError::Bounds(0)));
                        }
                    } else {
                        let err = RelocError::Illegal { arch, field, role };
                        assert_eq!(captured, Err(err));
                        assert_eq!(validate_relocs(arch, &[0; 8], &[r], 1), Err(err));
                    }
                }
            }
        }
    }

    #[test]
    fn tls_base_is_only_a_zero_offset_in_code_with_tls_support() {
        let base = WireReloc { off: 0, field: Pool64, role: Sym, local: 0, addend: 0 };
        for arch in [X64, Arm64] {
            let mut rx = Receiver { locals: &[Local::TlsBase], ..Receiver::default() };
            assert_eq!(patch_reloc(arch, &mut [0; 8], BASE, &[base], &rx),
                Err(RelocError::Binding { reloc: base, local: Some(Local::TlsBase), tls_key: None, tls_slow: false }));
            rx.tls_key = Some(Key::Pooled(12));
            rx.tls_slow = Some(BASE);
            let moved = WireReloc { addend: 1, ..base };
            assert_eq!(patch_reloc(arch, &mut [0; 8], BASE, &[moved], &rx),
                Err(RelocError::Binding { reloc: moved, local: Some(Local::TlsBase), tls_key: rx.tls_key, tls_slow: true }));
            let fixes = [fix(0, K::Pool64, S), fix(8, K::Pool64, Reloc::TlsKey), fix(16, K::Pool64, Reloc::TlsSlow)];
            differential(arch, &[0; 24], &fixes, &rx, |r| match r {
                Reloc::TlsKey => 12, Reloc::TlsSlow => BASE, _ => 0,
            }).unwrap();
        }
    }

    #[test]
    fn x64_disp32_protects_the_opcode_and_checks_the_binding() {
        let mut code = [0x90, 0x90, 0x90, 0xe8, 0, 0, 0, 0x49, 0x8d, 0x84, 0x24, 0, 0, 0, 0];
        let fixes = [fix(4, K::X64Branch32, S), fix(11, K::Imm32, Reloc::Sym(Symbol::new(1)))];
        let rs = capture(X64, &code, &fixes, 2);
        assert_eq!(validate_relocs(X64, &code, &rs, 2), Err(RelocError::Overlap(11)));
        let domain = Receiver { locals: &[Local::Symbol(0), Local::Domain(32)], ..Receiver::default() };
        differential(X64, &code, &fixes[1..], &domain, |_| 32).unwrap();
        code[7] = 0x4b; // REX.X changes the no-index SIB to an indexed load.
        assert_eq!(patch_reloc(X64, &mut code, BASE, &rs[1..], &domain), Err(RelocError::Opcode(11)));
        let tls = capture(X64, &code, &[fix(0, K::Pool64, Reloc::TlsKey)], 0);
        let wrong_key = Receiver { tls_key: Some(Key::X64Disp(-1)), ..Receiver::default() };
        assert_eq!(patch_reloc(X64, &mut [0; 8], BASE, &tls, &wrong_key),
            Err(RelocError::Binding { reloc: tls[0], local: None, tls_key: wrong_key.tls_key, tls_slow: false }));
    }

    #[test]
    fn ordered_and_shuffled_sites_validate_the_same_pairs_and_extents() {
        let code = words(&[0x9000_0000, 0x9100_0000, 0, 0, 0]);
        let fixes = [fix(0, K::A64Adrp, S), fix(4, K::A64AddLo12, S), fix(0, K::Note, S), fix(8, K::Pool64, S)];
        let mut sites = capture(Arm64, &code, &fixes, 1);
        let check = |sites: &mut [WireReloc], expected| {
            assert_eq!(validate_relocs(Arm64, &code, sites, 1), expected);
            sites.reverse();
            assert_eq!(validate_relocs(Arm64, &code, sites, 1), expected);
            sites.reverse();
        };
        check(&mut sites, Ok(()));
        sites[1].addend = 1;
        check(&mut sites, Err(RelocError::Pair(0)));
        sites[1].addend = 0;
        sites.push(WireReloc { off: 12, ..sites[3] });
        check(&mut sites, Err(RelocError::Overlap(12)));
        sites[4].off = 16;
        check(&mut sites, Err(RelocError::Bounds(16)));
    }

    #[test]
    fn opcode_and_pair_failures_do_not_write() {
        let page = fix(0, K::A64Adrp, S);
        let add = fix(4, K::A64AddLo12, S);
        let ldr = fix(4, K::A64LdrLo12X, S);
        let mov = fix(0, K::A64MovzMovk, S);
        for (ops, fixes) in [
            ([0x1000_0000, 0x9100_0000], vec![page, add]),
            ([0x9000_0000, 0x9140_0000], vec![page, add]),
            ([0x9000_0000, 0x1100_0000], vec![page, add]),
            ([0x9000_0000, 0xf900_0000], vec![page, ldr]),
            ([0x9000_0000, 0xf840_0000], vec![page, ldr]),
            ([0x9000_0000, 0xf940_0020], vec![page, ldr]),
            ([0x9000_0000, 0x9100_0000], vec![page]),
            ([0x9000_0000, 0x9100_0000], vec![add]),
            ([0x9000_0000, 0x9100_0000], vec![page, fix(4, K::A64AddLo12, Reloc::Sym(Symbol::new(0).plus(1)))]),
            ([0xd280_0000, 0xf2a0_0001], vec![mov]),
            ([0xd280_0000, 0xf2c0_0000], vec![mov]),
            ([0xd280_0000, 0x72a0_0000], vec![mov]),
            ([0x5280_0000, 0xf2a0_0000], vec![mov]),
            ([0xd503_201f, 0], vec![fix(0, K::A64Branch26, S)]),
        ] {
            let code = words(&ops);
            let rs = capture(Arm64, &code, &fixes, 1);
            assert!(matches!(validate_relocs(Arm64, &code, &rs, 1),
                Err(RelocError::Opcode(_) | RelocError::Pair(_))), "{ops:x?}");
        }
        for (kind, prefix) in [(K::X64Branch32, [0x90, 0x90]), (K::X64Rel32, [0x8d, 0x04]),
            (K::X64Rel32, [0x90, 0x05])]
        {
            let mut code = [0; 6];
            code[..2].copy_from_slice(&prefix);
            let rs = capture(X64, &code, &[fix(2, kind, S)], 1);
            assert_eq!(validate_relocs(X64, &code, &rs, 1), Err(RelocError::Opcode(2)));
        }
        let mut code = words(&[0, 0, 0xd503_201f]);
        let before = code.clone();
        let receiver = Receiver { locals: &[Local::Symbol(BASE + 8)], ..Receiver::default() };
        let fixes = [fix(0, K::Pool64, S), fix(8, K::A64Branch26, S)];
        let relocs = capture(Arm64, &code, &fixes, 1);
        assert_eq!(patch_reloc(Arm64, &mut code, BASE, &relocs, &receiver), Err(RelocError::Opcode(8)));
        assert_eq!(code, before);
    }

    // ---- slabs

    const FNS: [SlabFn; 2] = [SlabFn { body: 0x208, pad: Some(0x200) }, SlabFn { body: 0x300, pad: None }];
    const BARE: [SlabFn; 2] = [SlabFn { body: 0x208, pad: None }, FNS[1]];

    fn slab_env(arch: TargetArch, kind: SlabKind) -> SlabEnv {
        let tls_key = if arch == X64 { Key::X64Disp(-64) } else { Key::Pooled((-64i64) as u64) };
        SlabEnv { arch, kind, tls_key, tls_block: 40..0x400, tls_fixed: -64..0, tls_slow: 7, resume: 8 }
    }

    fn place(va: u64, base_va: u64, kind: SlabKind) -> SlabPlace<'static> {
        let functions = if kind == SlabKind::App { &FNS } else { &BARE };
        SlabPlace { va, base_va, code: 0x4000, rodata: 0x8000, iat: 0xc000, functions, data: &[0x10, 0x40] }
    }

    fn reloc(off: u32, field: Field, role: Role, local: u32, addend: i64) -> WireReloc {
        WireReloc { off, field, role, local, addend }
    }

    fn link_at(env: &SlabEnv, va: u64, base_va: u64, code: &[u8], rs: &[WireReloc], locals: &[SlabLocal])
        -> Result<(Vec<u8>, Vec<SlabFixup>, SlabTables), SlabRelocError>
    {
        let mut refs = SlabRefs::default();
        refs.note(env, SlabPart::Code, code, rs, locals)?;
        let tables = refs.seal();
        let (mut code, mut fixups) = (code.to_vec(), Vec::new());
        SlabLinker { env, tables: &tables, place: place(va, base_va, env.kind) }.link(SlabPart::Code, &mut code, 0x400, rs, locals, &mut fixups)?;
        Ok((code, fixups, tables))
    }

    /// The address the pc-relative field (pair) of `r` gives in `code` linked into the slab at `va`.
    fn target_of(code: &[u8], va: u64, r: WireReloc) -> u64 {
        let (at, pc) = (r.off as usize, va + 0x4400 + u64::from(r.off));
        let w = word(code, at);
        match r.field {
            X64Rel32 | X64Branch32 => (pc + 4).wrapping_add_signed(i64::from(w as i32)),
            A64Branch26 => pc.wrapping_add_signed(i64::from((w << 6) as i32 >> 4)),
            _ => {
                let pages = i64::from((((w >> 5 & 0x7ffff) << 2 | w >> 29 & 3) << 11) as i32 >> 11);
                let low = word(code, at + 4);
                let scale = if low >> 24 == 0xf9 { 3 } else { 0 };
                (pc & !0xfff).wrapping_add_signed(pages << 12) + u64::from((low >> 10 & 0xfff) << scale)
            }
        }
    }

    /// Every reference of an App body reaches what it names, and the body's bytes are the same
    /// wherever the two slabs lie but for the address words its fixups list.
    #[test]
    fn app_code_is_the_same_at_any_address_but_for_its_listed_words() {
        use SlabLocal::*;
        let locals = [Function(0), Function(1), BaseFunction(0x12_3458), Data(1), BaseData(0x5000), HostFn(3), HostData(4)];
        let (va, base_va) = (0x10_0000_0000, 0x5000_0000_0000);
        let (code_at, iat) = (va + 0x4000, |t: &SlabTables, w| va + 0xc000 + 8 * t.word(w).unwrap() as u64);
        for arch in [X64, Arm64] {
            let env = slab_env(arch, SlabKind::App);
            let mut code = Vec::new();
            let mut rs = Vec::new();
            let calls = [(Call, 0), (Call, 1), (Call, 2), (Sym, 5), (TlsSlow, WireReloc::NO_LOCAL), (Resume, WireReloc::NO_LOCAL)];
            let addresses = [(Thunk, 0, 0), (Thunk, 2, 0), (Sym, 3, 8), (Sym, 4, 8), (Sym, 6, 0), (Sym, 5, 0)];
            for (role, local) in calls {
                if arch == X64 { code.push(0xe8); }
                rs.push(reloc(code.len() as u32, if arch == X64 { X64Branch32 } else { A64Branch26 }, role, local, 0));
                code.extend(if arch == X64 { [0; 4] } else { 0x9400_0000u32.to_le_bytes() });
            }
            let made = rs.len();
            for (role, local, addend) in addresses {
                if arch == X64 { code.extend([0x48, 0x8d, 0x05]); }
                let at = code.len() as u32;
                if arch == X64 {
                    rs.push(reloc(at, X64Rel32, role, local, addend));
                    code.extend([0; 4]);
                } else {
                    rs.extend([reloc(at, A64Adrp, role, local, addend), reloc(at + 4, A64AddLo12, role, local, addend)]);
                    code.extend(words(&[0x9000_0003, 0x9100_0065]));
                }
            }
            while code.len() % 8 != 0 { code.push(0x90); }
            let literals = code.len() as u32;
            for (i, (role, local)) in [(Body, 0), (Body, 2), (Thunk, 2), (Sym, 3), (Sym, 5), (Sym, 4)].into_iter().enumerate() {
                rs.push(reloc(literals + 8 * i as u32, Pool64, role, local, 0));
                code.extend([0; 8]);
            }
            let (out, fixups, t) = link_at(&env, va, base_va, &code, &rs, &locals).unwrap();
            let stub = |v| code_at + t.veneer(arch, v).unwrap() as u64;
            let want = [code_at + 0x200, code_at + 0x300, stub(Veneer::Base(0x12_3458)), stub(Veneer::Host(3)), stub(Veneer::Host(7)), stub(Veneer::Host(8))];
            for (r, want) in rs.iter().zip(want) { assert_eq!(target_of(&out, va, *r), want, "{arch:?} {r:?}"); }
            let want = [(false, code_at + 0x200), (true, iat(&t, IatWord::Base(0x12_3458))), (false, va + 0x8048), (true, iat(&t, IatWord::Base(0x5008))),
                (true, iat(&t, IatWord::Host(4))), (false, stub(Veneer::Host(3)))];
            let sites = rs[made..].iter().filter(|r| matches!(r.field, X64Rel32 | A64Adrp));
            for (r, (load, want)) in sites.zip(want) {
                assert_eq!(target_of(&out, va, *r), want, "{arch:?} {r:?}");
                let at = r.off as usize;
                if arch == X64 {
                    assert_eq!(out[at - 3..at], [0x48, if load { 0x8b } else { 0x8d }, 0x05]);
                } else {
                    assert_eq!(word(&out, at + 4) & 0xffc0_03ff, if load { 0xf940_0065 } else { 0x9100_0065 });
                }
            }
            let want = [(FixupKind::SelfAddr, iat(&t, IatWord::Function(0)) - va), (FixupKind::SelfAddr, iat(&t, IatWord::Base(0x12_3458)) - va),
                (FixupKind::BaseAddr, 0x12_3458), (FixupKind::SelfAddr, 0x8040), (FixupKind::SelfAddr, stub(Veneer::Host(3)) - va), (FixupKind::BaseAddr, 0x5000)];
            assert_eq!(fixups.len(), want.len());
            for (i, (f, (kind, to))) in fixups.iter().zip(want).enumerate() {
                assert_eq!(*f, SlabFixup { off: 0x400 + literals + 8 * i as u32, kind, target_off: to as u32 });
                let at = (f.off - 0x400) as usize;
                let from = if kind == FixupKind::BaseAddr { base_va } else { va };
                assert_eq!(out[at..at + 8], (from + to).to_le_bytes());
            }
            for (va, base_va) in [(va + (1 << 46), base_va), (0x7000_0000_0000, 0x4000)] {
                let (moved, same, _) = link_at(&env, va, base_va, &code, &rs, &locals).unwrap();
                assert_eq!((&moved[..literals as usize], same), (&out[..literals as usize], fixups.clone()));
            }
        }
    }

    /// Bodies as the back ends emit them for a sandboxed domain, in a Base slab: their statics and
    /// thread-local block come out as constants, equal to the pool linker's, and nothing they or
    /// the slab's IAT hold is a domain's.
    #[test]
    fn a_base_slab_holds_nothing_of_a_domain() {
        use crate::jit::cache_target::MakepadOsTarget::{Arm64Llsc, X86_64};
        use rir::{Cls, Func, Inst, SymClass, Term};
        let mut f = Func::new("statics".into(), 1);
        let (x, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_rets([Cls::I, Cls::I]);
        f.block();
        f.blocks.at_mut(0).extend([Inst::Addr(x, Symbol::new(0).plus(8)), Inst::Addr(y, Symbol::new(0).plus(-8))], 11);
        f.blocks[0].term = Term::Ret2([x, y]);
        f.blocks.set_term_pos(0, 12);
        for (t, arch) in [(X86_64, X64), (Arm64Llsc, Arm64)] {
            let mut opts = relax_session::Options::default();
            t.configure(&mut opts);
            let c = t.emit_with_symbols(&opts, &f, |_| Some(SymClass::Domain)).unwrap();
            let rs = capture(arch, &c.code, &c.relocs, 1);
            let env = slab_env(arch, SlabKind::Base);
            let va = 0x10_0000_0000;
            let (out, fixups, tables) = link_at(&env, va, 0, &c.code, &rs, &[SlabLocal::Domain(0x1010)]).unwrap();
            let slow = va + 0x4000 + tables.veneer(arch, Veneer::Host(7)).unwrap() as u64;
            let mut pool = c.code.clone();
            let receiver = Receiver { locals: &[Local::Domain(0x1010)], tls_key: Some(env.tls_key), tls_slow: Some(slow), resume: None };
            patch_reloc(arch, &mut pool, va + 0x4400, &rs, &receiver).unwrap();
            assert_eq!(out, pool);
            assert!(fixups.iter().all(|f| f.kind == FixupKind::SelfAddr));
            let linker = SlabLinker { env: &env, tables: &tables, place: place(va, 0, SlabKind::Base) };
            let (_, rows, _) = linker.iat(|i| (i == 7).then_some((IatKind::Runtime, "tls_slow"))).unwrap();
            assert!(rows.iter().all(|r| r.kind == IatKind::Runtime));
        }
        // A static in a pc-relative field would bind the page to one domain's block.
        let lea = [0x48, 0x8d, 0x05, 0, 0, 0, 0];
        let r = reloc(3, X64Rel32, Sym, 0, 0);
        let env = slab_env(X64, SlabKind::Base);
        assert!(matches!(link_at(&env, 0, 0, &lea, &[r], &[SlabLocal::Domain(64)]), Err(SlabRelocError::Reloc(RelocError::Binding { .. }))));
        for local in [SlabLocal::BaseFunction(0), SlabLocal::BaseData(0)] {
            assert_eq!(link_at(&env, 0, 0, &lea, &[r], &[local]).unwrap_err(), SlabRelocError::BaseEdge(3));
        }
        let padded = SlabLinker { env: &env, tables: &SlabRefs::default().seal(), place: place(0, 0, SlabKind::App) };
        assert_eq!(padded.link(SlabPart::Code, &mut lea.clone(), 0, &[r], &[SlabLocal::Function(0)], &mut Vec::new()), Err(SlabRelocError::Unknown(3)));
    }

    #[test]
    fn thread_locals_are_constants_inside_the_slabs_windows() {
        let r = [reloc(0, Pool64, Sym, 0, 0)];
        for (fixed, off, ok) in [(false, 40, true), (false, 0x3ff, true), (false, 39, false), (false, 0x400, false),
            (true, -64i32 as u32, true), (true, -1i32 as u32, true), (true, 0, false), (true, -65i32 as u32, false)]
        {
            for kind in [SlabKind::Base, SlabKind::App] {
                let got = link_at(&slab_env(Arm64, kind), 1 << 32, 1 << 40, &[0; 8], &r, &[SlabLocal::Tls { fixed, off }]);
                if ok {
                    let (code, fixups, tables) = got.unwrap();
                    assert_eq!((&code[..], fixups.len(), tables.iat_len()), (&u64::from(off).to_le_bytes()[..], 0, 0));
                } else {
                    assert_eq!(got.unwrap_err(), SlabRelocError::TlsWindow(0));
                }
            }
        }
        let tls = slab_env(X64, SlabKind::Base).wire_tls();
        assert_eq!(tls, SlabTls { key: -64i64 as u64, block_off: 40, block_len: 0x3d8, fixed_off: -64, fixed_len: 64 });
    }

    #[test]
    fn data_words_name_slabs_domains_and_imports_or_are_refused() {
        use SlabLocal::*;
        let env = slab_env(X64, SlabKind::App);
        let locals = [Function(0), Data(0), BaseFunction(32), Domain(0x80), HostFn(3), HostData(4)];
        let link = |part, local: usize, addend| {
            let rs = [reloc(8, Pool64, Sym, local as u32, addend)];
            let mut refs = SlabRefs::default();
            let (mut bytes, mut fixups) = ([0; 24], Vec::new());
            refs.note(&env, part, &bytes, &rs, &locals)?;
            let tables = refs.seal();
            SlabLinker { env: &env, tables: &tables, place: place(1 << 32, 1 << 40, SlabKind::App) }.link(part, &mut bytes, 64, &rs, &locals, &mut fixups)?;
            assert_eq!((fixups.len(), fixups[0].off), (1, 72));
            Ok((u64::from_le_bytes(bytes[8..16].try_into().unwrap()), fixups[0].kind, fixups[0].target_off))
        };
        for part in [SlabPart::Rodata, SlabPart::RwData] {
            assert_eq!(link(part, 0, 0), Ok(((1 << 32) + 0x4200, FixupKind::SelfAddr, 0x4200)));
            assert_eq!(link(part, 1, 4), Ok(((1 << 32) + 0x8014, FixupKind::SelfAddr, 0x8014)));
            assert_eq!(link(part, 2, 0), Ok(((1 << 40) + 32, FixupKind::BaseAddr, 32)));
        }
        assert_eq!(link(SlabPart::RwData, 3, 8), Ok((0, FixupKind::Domain, 0x88)));
        assert_eq!(link(SlabPart::RwData, 5, 0), Ok((0, FixupKind::Import, 0)));
        // One address for a host function, whoever names it.
        for part in [SlabPart::Code, SlabPart::Rodata, SlabPart::RwData] {
            assert_eq!(link(part, 4, 0), Ok(((1 << 32) + 0x4000, FixupKind::SelfAddr, 0x4000)));
        }
        assert_eq!(link(SlabPart::Rodata, 3, 0), Err(SlabRelocError::DomainPointer(8)));
        for part in [SlabPart::Code, SlabPart::Rodata] {
            assert_eq!(link(part, 5, 0), Err(SlabRelocError::LaunchLiteral { off: 8, import: 4 }));
        }
        assert!(matches!(link(SlabPart::RwData, 5, 8), Err(SlabRelocError::Binding { off: 8, .. })));
        // An instruction that reads the other slab's bytes itself has no address to load.
        let load = [0x48, 0x8b, 0x05, 0, 0, 0, 0];
        for local in [BaseData(0), HostData(4)] {
            assert_eq!(link_at(&env, 0, 0, &load, &[reloc(3, X64Rel32, Sym, 0, 0)], &[local]).unwrap_err(), SlabRelocError::FarData(3));
        }
        // A failed record leaves its bytes and the list alone.
        let rs = [reloc(0, Pool64, Sym, 0, 0), reloc(8, Pool64, Sym, 5, 0)];
        let (mut bytes, mut fixups) = ([0; 16], Vec::new());
        let tables = SlabRefs::default().seal();
        SlabLinker { env: &env, tables: &tables, place: place(0, 0, SlabKind::App) }.link(SlabPart::RwData, &mut bytes, 0, &rs, &locals, &mut fixups).unwrap_err();
        assert_eq!((bytes, fixups.len()), ([0; 16], 0));
    }

    #[test]
    fn a_refused_record_leaves_no_stub_or_word() {
        use SlabLocal::*;
        let env = slab_env(X64, SlabKind::App);
        let mut refs = SlabRefs::default();
        refs.note(&env, SlabPart::Code, &[0; 8], &[reloc(0, Pool64, Sym, 0, 0)], &[HostFn(1)]).unwrap();
        let before = refs.clone();
        let rs = [reloc(0, Pool64, Sym, 0, 0), reloc(8, Pool64, Body, 1, 0), reloc(16, Pool64, Sym, 2, 0)];
        let bad = [(HostData(4), SlabRelocError::LaunchLiteral { off: 16, import: 4 }), (Tls { fixed: false, off: 0 }, SlabRelocError::TlsWindow(16))];
        for (last, err) in bad {
            assert_eq!(refs.note(&env, SlabPart::Code, &[0; 24], &rs, &[HostFn(3), Function(0), last]), Err(err));
            assert_eq!(refs, before);
        }
    }

    /// The IAT word replaces an address only in a 64-bit register, and on ARM64 only at a multiple of 8.
    #[test]
    fn an_address_becomes_a_load_of_the_whole_word_or_is_refused() {
        let env = slab_env(X64, SlabKind::App);
        for (rex, ok) in [(0x48, true), (0x4c, true), (0x90, false), (0x44, false)] {
            let got = link_at(&env, 0, 0, &[rex, 0x8d, 0x05, 0, 0, 0, 0], &[reloc(3, X64Rel32, Sym, 0, 0)], &[SlabLocal::HostData(4)]);
            if ok { assert_eq!(got.unwrap().0[..3], [rex, 0x8b, 0x05]); } else { assert_eq!(got.unwrap_err(), SlabRelocError::FarData(3)); }
        }
        let env = slab_env(Arm64, SlabKind::App);
        let (code, locals) = (words(&[0x9000_0003, 0x9100_0065]), [SlabLocal::HostData(4)]);
        let rs = [reloc(0, A64Adrp, Sym, 0, 0), reloc(4, A64AddLo12, Sym, 0, 0)];
        let mut refs = SlabRefs::default();
        refs.note(&env, SlabPart::Code, &code, &rs, &locals).unwrap();
        let (tables, mut out) = (refs.seal(), code.clone());
        let place = SlabPlace { iat: 0xc004, ..place(1 << 32, 0, SlabKind::App) };
        assert_eq!(SlabLinker { env: &env, tables: &tables, place }.link(SlabPart::Code, &mut out, 0, &rs, &locals, &mut Vec::new()),
            Err(RelocError::Alignment(4).into()));
        assert_eq!(out, code);
    }

    #[test]
    fn numbers_are_whole_and_in_code_only() {
        use SlabLocal::*;
        let bad = |arch, part, code: &[u8], r: WireReloc, local: SlabLocal| {
            let got = SlabRefs::default().note(&slab_env(arch, SlabKind::App), part, code, &[r], &[local]);
            assert_eq!(got, Err(SlabRelocError::Binding { off: r.off, local: (r.role == Sym).then_some(local) }), "{part:?} {r:?}");
        };
        let word = reloc(0, Pool64, Sym, 0, 0);
        let tls = Tls { fixed: false, off: 40 };
        for part in [SlabPart::Rodata, SlabPart::RwData] {
            for local in [tls, TlsBase, Const(1), ReachNote] { bad(X64, part, &[0; 8], word, local); }
            bad(X64, part, &[0; 8], reloc(0, Pool64, TlsKey, WireReloc::NO_LOCAL, 0), tls);
        }
        for local in [tls, Const(1)] {
            bad(X64, SlabPart::Code, &[0; 8], WireReloc { addend: 0x1000, ..word }, local);
            bad(X64, SlabPart::Code, &[0x48, 0x8d, 0x05, 0, 0, 0, 0], reloc(3, X64Rel32, Sym, 0, 0), local);
        }
    }

    #[test]
    fn addresses_past_the_end_and_imports_without_a_name_are_refused() {
        use SlabLocal::*;
        let env = slab_env(X64, SlabKind::App);
        let word = [reloc(0, Pool64, Sym, 0, 0)];
        let end = !0xfff;
        let overflow = |off| SlabRelocError::Reloc(RelocError::Overflow(off));
        // The record itself, and what it names: this slab's data past CODE, and the Base slab's.
        assert_eq!(link_at(&env, end, 0, &[0; 8], &word, &[Const(1)]).unwrap_err(), overflow(0));
        assert_eq!(link_at(&env, u64::MAX - 0x4403, 0, &[0; 8], &word, &[Const(1)]).unwrap_err(), overflow(0));
        let later = [reloc(8, Pool64, Sym, 0, 0)];
        assert_eq!(link_at(&env, u64::MAX - 0x7fff, 0, &[0; 16], &later, &[Data(0)]).unwrap_err(), overflow(8));
        assert_eq!(link_at(&env, 0, end, &[0; 16], &later, &[BaseData(0x1000)]).unwrap_err(), overflow(8));
        let lea = [0x90, 0x48, 0x8d, 0x05, 0, 0, 0, 0];
        assert_eq!(link_at(&env, u64::MAX - 0xc000, 0, &lea, &[reloc(4, X64Rel32, Sym, 0, 0)], &[HostData(4)]).map(|_| ()), Ok(()));
        assert_eq!(link_at(&env, u64::MAX - 0xbfff, 0, &lea, &[reloc(4, X64Rel32, Sym, 0, 0)], &[HostData(4)]).unwrap_err(), overflow(4));
        let tables = |local, role| {
            let mut refs = SlabRefs::default();
            refs.note(&env, SlabPart::Code, &[0; 8], &[reloc(0, Pool64, role, 0, 0)], &[local]).unwrap();
            refs.seal()
        };
        let (host, own, base) = (tables(HostFn(1), Sym), tables(Function(0), Body), tables(BaseFunction(0x1000), Body));
        let linker = |tables, va, base_va| SlabLinker { env: &env, tables, place: place(va, base_va, SlabKind::App) };
        assert_eq!(linker(&host, end, 0).veneer_code(), Err(overflow(0)));
        let named = |_| Some((IatKind::HostFn, "read"));
        assert_eq!(linker(&own, end, 0).iat(named), Err(overflow(0)));
        assert_eq!(linker(&base, 0, end).iat(named), Err(overflow(0)));
        for import in [None, Some((IatKind::HostFn, "")), Some((IatKind::SelfAddr, "read")), Some((IatKind::BaseAddr, "read"))] {
            assert_eq!(linker(&host, 0, 0).iat(|_| import), Err(SlabRelocError::Unknown(0)));
        }
    }

    /// The stubs and IAT come out the same for any split of the records, and with them a whole
    /// App slab encodes and reads back.
    #[test]
    fn tables_do_not_depend_on_record_order_and_fill_a_slab() {
        use relax_pool_wire::{slab::{SlabArch, SlabRows, SlabView}, Digest32};
        use SlabLocal::*;
        let records = [BaseFunction(0x20), HostFn(1), BaseFunction(0x1_0008), HostFn(0)];
        for (arch, wire, call, field, at) in [(X64, SlabArch::X64, &[0xe8, 0, 0, 0, 0][..], X64Branch32, 1), (Arm64, SlabArch::Arm64, &[0, 0, 0, 0x94], A64Branch26, 0)] {
            let env = slab_env(arch, SlabKind::App);
            let rs = [reloc(at, field, Sym, 0, 0)];
            let note = |locals: &[SlabLocal]| {
                let mut refs = SlabRefs::default();
                for &l in locals { refs.note(&env, SlabPart::Code, call, &rs, &[l]).unwrap(); }
                refs
            };
            let (mut a, b) = (note(&records[2..]), note(&records[..2]));
            a.merge(b);
            assert_eq!(a, note(&records));
            let tables = a.seal();
            assert_eq!(tables.veneers, [Veneer::Base(0x20), Veneer::Base(0x1_0008), Veneer::Host(0), Veneer::Host(1)]);
            assert_eq!(tables.words, [IatWord::Base(0), IatWord::Host(0), IatWord::Host(1)]);
            let linker = SlabLinker { env: &env, tables: &tables, place: place(1 << 32, 1 << 40, SlabKind::App) };
            let mut code = linker.veneer_code().unwrap();
            assert_eq!(code.len(), tables.veneers_len(arch));
            assert_eq!(tables.veneer(arch, Veneer::Host(0)), Some(48));
            // The first Base stub: its load finds word 0, and its constant is the function's offset.
            if arch == X64 {
                assert_eq!(code[..3], [0x4c, 0x8b, 0x1d]);
                assert_eq!(word(&code, 3), 0xc000 - 0x4007);
                assert_eq!((word(&code, 10), &code[14..17]), (0x20, &[0x41, 0xff, 0xe3][..]));
            } else {
                assert_eq!([0, 4, 8, 12, 16, 20].map(|i| word(&code, i)),
                    [0x9000_0050, 0xf940_0210, 0xd280_0411, 0xf2a0_0011, 0x8b11_0210, 0xd61f_0200]);
            }
            let (iat, rows, names) = linker.iat(|i| Some((IatKind::HostFn, ["read", "write"][i as usize]))).unwrap();
            assert_eq!(iat[..8], (1u64 << 40).to_le_bytes());
            code.resize(0x400, 0);
            let mut fixups = Vec::new();
            let mut body = call.to_vec();
            linker.link(SlabPart::Code, &mut body, 0x400, &rs, &records[..1], &mut fixups).unwrap();
            code.extend(body);
            let slab = SlabView {
                slab_key: Digest32([1; 32]), base_slab_key: Digest32([2; 32]), preferred_va: 1 << 32, base_preferred_va: 1 << 40,
                tls: env.wire_tls(), code: &code, iat_got: &iat, iat: SlabRows::Items(&rows), iat_names: names.as_bytes(),
                base_relocs: SlabRows::Items(&fixups), ..SlabView::new(wire, SlabKind::App, 16384)
            };
            let mut file = Vec::new();
            slab.encode(&mut file).unwrap();
            let read = SlabView::parse(&file).unwrap();
            assert_eq!(read, slab);
            assert_eq!(read.iat.iter().map(|i| read.import_name(&i)).collect::<Vec<_>>(), [None, Some("read"), Some("write")]);
        }
    }
}
