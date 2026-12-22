//! Relocations of unlinked pool records. Capture and link share the site checks.
//! Addresses are final receiver addresses, never addresses of the writable view.
#![forbid(unsafe_code)]

use relax_backend::asm::TargetArch::{self, Arm64, X64};
use relax_backend::rir::{x64_lea_disp32_start, Reloc, RelocAt, RelocKind};
use relax_pool_wire::{RelocField as Field, RelocRole as Role, WireReloc};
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
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts.push(Inst::Addr(x, Symbol::new(0).plus(8)));
        f.blocks[0].pos.push(11);
        f.blocks[0].term = Term::Ret(vec![x]);
        f.blocks[0].term_pos = 12;
        f.notes.push(Symbol::new(1));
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
}
