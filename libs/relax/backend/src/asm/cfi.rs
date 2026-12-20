//! DWARF call-frame directives. Positions are measured as the assembler emits code,
//! before the linker chooses addresses for the code and unwind sections.

#![forbid(unsafe_code)]

use super::{err, split_commas, AsmError, Assembled, Ctx, Output, PReg, SymRef, TargetArch, Tok};
use crate::leb128::{sleb, uleb};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CfiSections {
    #[default]
    EhFrame,
    DebugFrame,
    Both,
}

/// A DW_EH_PE encoding and the symbol whose address is to be encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CfiPointer {
    pub encoding: u8,
    pub symbol: SymRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CfiProc {
    pub arch: TargetArch,
    pub section: u32,
    /// Half-open range in the input section, in bytes.
    pub start: u32,
    pub end: u32,
    pub simple: bool,
    pub signal_frame: bool,
    pub return_column: u32,
    pub personality: Option<CfiPointer>,
    pub lsda: Option<CfiPointer>,
    /// Byte offset from the procedure start and rule, in source order.
    pub ops: Vec<(u32, CfiOp)>,
}

/// Register numbers are DWARF columns. Offsets are in bytes, before factoring.
/// Adjustments and register-relative saves are normalized to their CFA rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CfiOp {
    DefCfa(u32, i64),
    DefCfaRegister(u32),
    DefCfaOffset(i64),
    Offset(u32, i64),
    ValOffset(u32, i64),
    Register(u32, u32),
    Restore(u32),
    SameValue(u32),
    Undefined(u32),
    RememberState,
    RestoreState,
    Escape(Vec<u8>),
    NegateRaState,
}

const DATA_ALIGN: i64 = -8;

fn factored(offset: i64) -> Result<i64, String> {
    if offset % DATA_ALIGN != 0 {
        return Err(format!("offset {offset} is not a multiple of 8"));
    }
    Ok(offset / DATA_ALIGN)
}

#[derive(Default)]
pub(super) struct Builder {
    sections: CfiSections,
    procs: Vec<CfiProc>,
    open: Option<OpenProc>,
    inline_cfa_adjustments: Vec<(u32, i64)>,
}

struct OpenProc {
    proc: CfiProc,
    line: u32,
    // Only the offset is needed to interpret later directives. The unwinder
    // saves and restores the entire row when it executes the state operators.
    cfa_offset: i64,
    saved: Vec<i64>,
}

impl Builder {
    pub(super) fn finish(self, output: Output) -> Result<Assembled, AsmError> {
        if let Some(open) = self.open {
            return Err(err(open.line, ".cfi_startproc without its .cfi_endproc"));
        }
        Ok(Assembled {
            output, cfi_sections: self.sections, cfi: self.procs,
            inline_cfa_adjustments: self.inline_cfa_adjustments,
        })
    }
}

fn column(arch: TargetArch, reg: PReg) -> Option<u32> {
    let n = u32::from(reg.n);
    match (arch.is_arm64(), reg.vec, n) {
        (true, false, 0..=31) => Some(n),
        (true, true, 0..=31) => Some(64 + n),
        // x86 encoding order differs from DWARF for the low GPRs.
        (false, false, 0..=7) => Some([0, 2, 1, 3, 7, 6, 4, 5][n as usize]),
        (false, false, 8..=15) => Some(n),
        (false, true, 0..=15) => Some(17 + n),
        (false, true, 16..=31) => Some(67 + n - 16),
        _ => None,
    }
}

fn register(arch: TargetArch, t: &[Tok]) -> Result<u32, String> {
    let t = t.strip_prefix(&[Tok::Punct(b'%')]).unwrap_or(t);
    let r = match t {
        [Tok::Int(n)] => u32::try_from(*n).ok(),
        [Tok::Reg(p, _)] => column(arch, *p),
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        [Tok::Ident(s)] if arch == TargetArch::Arm64 => {
            if s.eq_ignore_ascii_case("sp") { Some(31) }
            else { super::arm64::parse_reg(s).and_then(|(p, _)| column(arch, p)) }
        }
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        [Tok::Ident(s)] if arch == TargetArch::X64 => {
            if s.eq_ignore_ascii_case("rip") { Some(16) }
            else { super::x64::parse_reg(s).and_then(|(p, _, _)| column(arch, p)) }
        }
        _ => None,
    };
    r.ok_or_else(|| format!("unknown DWARF register {t:?}"))
}

impl Ctx {
    fn cfi_constant(&self, t: &[Tok]) -> Result<i64, String> {
        let mut i = 0;
        let v = self.const_expr(t, &mut i)?;
        if i != t.len() {
            return Err("unexpected tokens after constant".into());
        }
        i64::try_from(v).map_err(|_| "constant out of range".into())
    }

    fn cfi_byte(&self, t: &[Tok]) -> Result<u8, String> {
        u8::try_from(self.cfi_constant(t)?).map_err(|_| "expected a byte (0..255)".into())
    }

    fn cfi_pointer(&self, parts: &[&[Tok]]) -> Result<Option<CfiPointer>, String> {
        let Some((enc, rest)) = parts.split_first() else { return Err("missing pointer encoding".into()) };
        let encoding = self.cfi_byte(enc)?;
        if encoding == 0xff && rest.is_empty() {
            return Ok(None);
        }
        pointer_size(encoding)?;
        let symbol = match rest {
            [[Tok::Ident(s)]] => SymRef::Name(s.clone()),
            [[Tok::Sym(s)]] => s.clone(),
            _ => return Err("expected a pointer encoding and a symbol".into()),
        };
        Ok(Some(CfiPointer { encoding, symbol }))
    }

    pub(super) fn cfi_directive(&mut self, d: &str, args: &[Tok], line: u32) -> Result<(), String> {
        let parts = split_commas(args);
        let parts = parts.as_slice();
        if d == ".cfi_sections" {
            let mut eh = false;
            let mut debug = false;
            for part in parts {
                match part {
                    [Tok::Ident(s)] if s == ".eh_frame" => eh = true,
                    [Tok::Ident(s)] if s == ".debug_frame" => debug = true,
                    _ => return Err("expected .eh_frame or .debug_frame".into()),
                }
            }
            let sections = match (eh, debug) {
                (true, false) => CfiSections::EhFrame,
                (false, true) => CfiSections::DebugFrame,
                (true, true) => CfiSections::Both,
                _ => return Err("missing section name".into()),
            };
            if sections != self.cfi.sections && (self.cfi.open.is_some() || !self.cfi.procs.is_empty()) {
                return Err("cannot change sections after .cfi_startproc".into());
            }
            self.cfi.sections = sections;
            return Ok(());
        }
        let pos = self.pos();
        if d == ".cfi_startproc" {
            if self.cfi.open.is_some() {
                return Err("nested .cfi_startproc without .cfi_endproc".into());
            }
            let simple = match args {
                [] => false,
                [Tok::Ident(s)] if s.eq_ignore_ascii_case("simple") => true,
                _ => return Err("expected only the optional 'simple'".into()),
            };
            let proc = CfiProc {
                arch: self.arch, section: self.cur, start: pos, end: pos, simple, signal_frame: false,
                return_column: if self.arch.is_arm64() { 30 } else { 16 },
                personality: None, lsda: None, ops: Vec::new(),
            };
            let cfa_offset = proc.initial_cfa().map_or(0, |(_, offset)| offset);
            self.cfi.open = Some(OpenProc { proc, line, cfa_offset, saved: Vec::new() });
            return Ok(());
        }
        let Some(mut open) = self.cfi.open.take() else {
            // An asm! block can adjust its enclosing function's CFA. Its initial
            // offset is known only after the compiler lays out that function.
            if self.inline && d == ".cfi_adjust_cfa_offset" {
                let [delta] = parts else { return Err("expected one delta".into()) };
                let delta = self.cfi_constant(delta)?;
                self.cfi.inline_cfa_adjustments.push((pos, delta));
                return Ok(());
            }
            return Err("outside a procedure (missing .cfi_startproc)".into());
        };
        let p = &mut open.proc;
        if self.cur != p.section {
            return Err("in a different section from .cfi_startproc".into());
        }
        let at = pos - p.start;
        if at % p.code_align() != 0 {
            return Err("unaligned instruction offset".into());
        }
        let reg = |arg: &[Tok]| register(self.arch, arg);
        let op = match (d, parts) {
            (".cfi_endproc", []) => {
                open.proc.end = pos;
                self.cfi.procs.push(open.proc);
                return Ok(());
            }
            (".cfi_signal_frame", []) => { p.signal_frame = true; None }
            (".cfi_return_column", [r]) => { p.return_column = reg(r)?; None }
            (".cfi_personality", _) => { p.personality = self.cfi_pointer(parts)?; None }
            (".cfi_lsda", _) => { p.lsda = self.cfi_pointer(parts)?; None }
            (".cfi_def_cfa", [r, off]) => {
                open.cfa_offset = self.cfi_constant(off)?;
                Some(CfiOp::DefCfa(reg(r)?, open.cfa_offset))
            }
            (".cfi_def_cfa_register", [r]) => Some(CfiOp::DefCfaRegister(reg(r)?)),
            (".cfi_def_cfa_offset" | ".cfi_adjust_cfa_offset", [off]) => {
                let v = self.cfi_constant(off)?;
                open.cfa_offset = if d == ".cfi_adjust_cfa_offset" {
                    open.cfa_offset.checked_add(v).ok_or("CFA offset overflow")?
                } else {
                    v
                };
                Some(CfiOp::DefCfaOffset(open.cfa_offset))
            }
            (".cfi_offset" | ".cfi_rel_offset" | ".cfi_val_offset", [r, off]) => {
                let mut v = self.cfi_constant(off)?;
                if d == ".cfi_rel_offset" {
                    v = v.checked_sub(open.cfa_offset).ok_or("relative offset overflow")?;
                }
                factored(v)?;
                let r = reg(r)?;
                Some(if d == ".cfi_val_offset" { CfiOp::ValOffset(r, v) } else { CfiOp::Offset(r, v) })
            }
            (".cfi_register", [a, b]) => Some(CfiOp::Register(reg(a)?, reg(b)?)),
            (".cfi_restore", [r]) => Some(CfiOp::Restore(reg(r)?)),
            (".cfi_same_value", [r]) => Some(CfiOp::SameValue(reg(r)?)),
            (".cfi_undefined", [r]) => Some(CfiOp::Undefined(reg(r)?)),
            (".cfi_remember_state", []) => {
                open.saved.push(open.cfa_offset);
                Some(CfiOp::RememberState)
            }
            (".cfi_restore_state", []) => {
                open.cfa_offset = open.saved.pop().ok_or("no matching .cfi_remember_state")?;
                Some(CfiOp::RestoreState)
            }
            (".cfi_escape", [_, ..]) => {
                let bytes = parts.iter().map(|t| self.cfi_byte(t)).collect::<Result<_, _>>()?;
                Some(CfiOp::Escape(bytes))
            }
            (".cfi_negate_ra_state", []) if self.arch.is_arm64() => Some(CfiOp::NegateRaState),
            _ => return Err("unsupported directive or invalid operands".into()),
        };
        if let Some(op) = op {
            if open.cfa_offset < 0 {
                factored(open.cfa_offset)?;
            }
            p.ops.push((at, op));
        }
        self.cfi.open = Some(open);
        Ok(())
    }
}

fn advance(out: &mut Vec<u8>, units: u32) {
    match units {
        0 => {}
        1..=63 => out.push(0x40 | units as u8),
        64..=255 => out.extend([0x02, units as u8]),
        256..=65535 => {
            out.push(0x03);
            out.extend((units as u16).to_le_bytes());
        }
        _ => {
            out.push(0x04);
            out.extend(units.to_le_bytes());
        }
    }
}

impl CfiOp {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), String> {
        use CfiOp::*;
        let reg_op = |out: &mut Vec<u8>, opcode, r: u32| {
            out.push(opcode);
            uleb(out, r.into());
        };
        match *self {
            DefCfa(r, off) if off >= 0 => {
                reg_op(out, 0x0c, r);
                uleb(out, off as u64);
            }
            DefCfa(r, off) => {
                reg_op(out, 0x12, r);
                sleb(out, factored(off)?);
            }
            DefCfaRegister(r) => reg_op(out, 0x0d, r),
            DefCfaOffset(off) if off >= 0 => {
                out.push(0x0e);
                uleb(out, off as u64);
            }
            DefCfaOffset(off) => {
                out.push(0x13);
                sleb(out, factored(off)?);
            }
            Offset(r, off) if off <= 0 => {
                if r < 64 {
                    out.push(0x80 | r as u8);
                } else {
                    reg_op(out, 0x05, r);
                }
                uleb(out, factored(off)? as u64);
            }
            Offset(r, off) => {
                reg_op(out, 0x11, r);
                sleb(out, factored(off)?);
            }
            ValOffset(r, off) if off <= 0 => {
                reg_op(out, 0x14, r);
                uleb(out, factored(off)? as u64);
            }
            ValOffset(r, off) => {
                reg_op(out, 0x15, r);
                sleb(out, factored(off)?);
            }
            Register(r, other) => {
                reg_op(out, 0x09, r);
                uleb(out, other.into());
            }
            Restore(r) if r < 64 => out.push(0xc0 | r as u8),
            Restore(r) => reg_op(out, 0x06, r),
            Undefined(r) => reg_op(out, 0x07, r),
            SameValue(r) => reg_op(out, 0x08, r),
            RememberState => out.push(0x0a),
            RestoreState => out.push(0x0b),
            Escape(ref bytes) => out.extend_from_slice(bytes),
            NegateRaState => out.push(0x2d),
        }
        Ok(())
    }
}

// Fixed-width absolute or PC-relative pointers, optionally indirect. Variable-width
// LEB pointers cannot be relocated in place, and other bases need linker context.
fn pointer_size(encoding: u8) -> Result<usize, String> {
    if matches!(encoding & 0x70, 0 | 0x10) {
        match encoding & 0x0f {
            0x02 | 0x0a => return Ok(2),
            0x03 | 0x0b => return Ok(4),
            0x00 | 0x04 | 0x0c => return Ok(8),
            _ => {}
        }
    }
    Err(format!("unsupported DW_EH_PE encoding {encoding:#x}"))
}

fn pointer(out: &mut Vec<u8>, base: u64, encoding: u8, target: u64) -> Result<(), String> {
    let size = pointer_size(encoding)?;
    let mut value = i128::from(target);
    if encoding & 0x10 != 0 {
        let pc = base.checked_add(out.len() as u64).ok_or("CFI address overflow")?;
        value -= i128::from(pc);
    }
    let signed = encoding & 8 != 0;
    let limit = 1i128 << (size * 8 - signed as usize);
    let min = if signed { -limit } else { 0 };
    if !(min..limit).contains(&value) {
        return Err(format!("pointer {value} out of range for DW_EH_PE encoding {encoding:#x}"));
    }
    out.extend_from_slice(&value.to_le_bytes()[..size]);
    Ok(())
}

/// Pad inside the record with DW_CFA_nop. A zero length *between* records
/// would terminate the unwinder's section scan.
fn finish_record(out: &mut Vec<u8>, start: usize) -> Result<(), String> {
    out.resize(out.len().next_multiple_of(8), 0);
    let len = u32::try_from(out.len() - start - 4).map_err(|_| "CFI record too large")?;
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    Ok(())
}

impl CfiProc {
    fn initial_cfa(&self) -> Option<(u32, i64)> {
        if self.simple { None } else if self.arch.is_arm64() { Some((31, 0)) } else { Some((7, 8)) }
    }

    fn code_align(&self) -> u32 {
        if self.arch.is_arm64() { 4 } else { 1 }
    }

    /// Encode a concatenable .eh_frame CIE and FDE (no section terminator).
    /// `section_addr` is the address of byte zero of the input code section,
    /// `cie_addr` the address of this pair. Resolve indirect symbols to the
    /// address of the pointer cell. No addresses from the compiler are used.
    pub fn encode_cie_fde(&self, section_addr: u64, cie_addr: u64, mut resolve: impl FnMut(&SymRef) -> Result<u64, String>) -> Result<Vec<u8>, String> {
        let start = section_addr.checked_add(self.start.into()).ok_or("procedure address overflow")?;
        let size = self.end.checked_sub(self.start).ok_or("invalid CFI procedure range")?;
        let code_align = self.code_align();
        let mut out = vec![0; 8]; // length and .eh_frame CIE id
        let version = if self.return_column <= 255 { 1 } else { 3 };
        out.extend([version, b'z']);
        let mut aug_len = 1; // R
        if let Some(p) = &self.personality {
            out.push(b'P');
            aug_len += 1 + pointer_size(p.encoding)?;
        }
        if self.lsda.is_some() {
            out.push(b'L');
            aug_len += 1;
        }
        out.push(b'R');
        if self.signal_frame {
            out.push(b'S');
        }
        out.push(0);
        uleb(&mut out, code_align.into());
        sleb(&mut out, DATA_ALIGN);
        if version == 1 {
            out.push(self.return_column as u8);
        } else {
            uleb(&mut out, self.return_column.into());
        }
        uleb(&mut out, aug_len as u64);
        if let Some(p) = &self.personality {
            out.push(p.encoding);
            pointer(&mut out, cie_addr, p.encoding, resolve(&p.symbol)?)?;
        }
        if let Some(p) = &self.lsda {
            out.push(p.encoding);
        }
        let r = out.len();
        out.push(0x1b); // DW_EH_PE_pcrel | DW_EH_PE_sdata4
        if let Some((reg, offset)) = self.initial_cfa() {
            CfiOp::DefCfa(reg, offset).encode(&mut out)?;
            if !self.arch.is_arm64() {
                CfiOp::Offset(16, -8).encode(&mut out)?;
            }
        }
        finish_record(&mut out, 0)?;

        let fde = out.len();
        out.extend(0u32.to_le_bytes());
        out.extend(((fde + 4) as u32).to_le_bytes()); // distance back to CIE from this field
        let pc = cie_addr.checked_add(out.len() as u64).ok_or("FDE address overflow")?;
        if i32::try_from(i128::from(start) - i128::from(pc)).is_err() || size > i32::MAX as u32 {
            out[r] = 0x1c; // DW_EH_PE_pcrel | DW_EH_PE_sdata8
        }
        let encoding = out[r];
        pointer(&mut out, cie_addr, encoding, start)?;
        pointer(&mut out, 0, encoding & 0x0f, size.into())?;
        if let Some(p) = &self.lsda {
            uleb(&mut out, pointer_size(p.encoding)? as u64);
            pointer(&mut out, cie_addr, p.encoding, resolve(&p.symbol)?)?;
        } else {
            out.push(0);
        }
        let mut last = 0;
        for (at, op) in &self.ops {
            if *at < last || *at > size || at % code_align != 0 {
                return Err(format!("invalid CFI instruction offset {at}"));
            }
            advance(&mut out, (at - last) / code_align);
            op.encode(&mut out)?;
            last = *at;
        }
        finish_record(&mut out, fde)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{assemble, assemble_with_cfi, parse_template, Arch, Arg, FixKind, Format, Kind, Piece, Value, TEST_ARCHES};
    use CfiOp::*;

    fn object(arch: TargetArch, src: &str) -> Assembled {
        assemble_with_cfi(arch, Format::Elf, Kind::Object, &[Piece::Text(src.into())], &[], false).unwrap()
    }

    fn encode(p: &CfiProc) -> Vec<u8> {
        p.encode_cie_fde(0x1000, 0x2000, |_| panic!("unexpected symbol")).unwrap()
    }

    // Use the two actual native raise templates, including their symbol operand.
    #[test]
    fn native_raise_bridge() {
        let src = include_str!("../../../compiler/src/jit/unwind.rs");
        for &arch in TEST_ARCHES {
            let arm = arch.is_arm64();
            let block = src.split("std::arch::global_asm!(").nth(if arm { 2 } else { 1 }).unwrap();
            let (block, _) = block.split_once("raise = sym native_raise,").unwrap();
            for format in [Format::Elf, Format::MachO] {
                let name = if format == Format::MachO { "_relax_native_raise_stub" } else { "relax_native_raise_stub" };
                let templates: Vec<_> = block.lines().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with("//"))
                    .map(|s| match s {
                        "concat!(\".globl \", native_raise_sym!())," => format!(".globl {name}"),
                        "concat!(native_raise_sym!(), \":\")," => format!("{name}:"),
                        _ => s.strip_prefix('"').unwrap().strip_suffix("\",").unwrap().to_string(),
                    }).collect();
                let lines: Vec<_> = templates.iter().map(String::as_str).collect();
                let pieces = parse_template(&lines, &[("raise".into(), 0)], 0, 1, false).unwrap();
                let raise = SymRef::Name("native_raise".into());
                let a = assemble_with_cfi(arch, format, Kind::Global, &pieces, &[Arg::Sym(raise.clone())], false).unwrap();
                assert_eq!(a.output.defs[0].name, name);
                assert!(a.output.defs[0].global);
                assert_eq!(a.output.fixups.len(), 1);
                let call = &a.output.fixups[0];
                assert_eq!(call.at, 4);
                assert_eq!(call.kind, if arm { FixKind::A64Branch26 } else { FixKind::X64Branch32 });
                assert_eq!(call.target, Value::Sym(raise, 0));
                let (sp, fp, ra, end) = if arm { (31, 29, 30, 12) } else { (7, 6, 16, 10) };
                if arm {
                    assert_eq!(a.output.sections[0].bytes, [0xfd,3,0,0x91, 0,0,0,0x94, 0x20,0,0x20,0xd4]);
                } else {
                    assert_eq!(a.output.sections[0].bytes, [0x48,0x89,0xe5, 0xe8,0,0,0,0, 0x0f,0x0b]);
                }
                assert_eq!(a.cfi, [CfiProc {
                    arch, section: 0, start: 0, end, simple: false, signal_frame: false,
                    return_column: ra, personality: None, lsda: None,
                    ops: vec![(0, DefCfa(sp, 16)), (0, Offset(fp, -16)), (0, Offset(ra, -8)),
                        if arm { (4, DefCfa(29, 16)) } else { (3, DefCfaRegister(6)) }],
                }]);
                let bytes = encode(&a.cfi[0]);
                if arm {
                    assert_eq!(bytes, [
                        20,0,0,0, 0,0,0,0, 1,b'z',b'R',0, 4,0x78,30,1, 0x1b,0x0c,31,0, 0,0,0,0,
                        28,0,0,0, 28,0,0,0, 0xe0,0xef,0xff,0xff, 12,0,0,0,
                        0, 0x0c,31,16, 0x9d,2, 0x9e,1, 0x41, 0x0c,29,16, 0,0,0,0,
                    ]);
                } else {
                    assert_eq!(bytes, [
                        20,0,0,0, 0,0,0,0, 1,b'z',b'R',0, 1,0x78,16,1, 0x1b,0x0c,7,8, 0x90,1,0,0,
                        28,0,0,0, 28,0,0,0, 0xe0,0xef,0xff,0xff, 10,0,0,0,
                        0, 0x0c,7,16, 0x86,2, 0x90,1, 0x43, 0x0d,6, 0,0,0,0,0,
                    ]);
                }
            }
        }
    }

    #[test]
    fn simple_signal_frame_with_personality_and_lsda() {
        let arch = Arch::host().into();
        let src = ".cfi_sections .eh_frame, .debug_frame
            .section .text.frames, \"ax\"
            .zero 4
            .cfi_startproc simple
            .cfi_signal_frame
            .cfi_return_column 42
            .cfi_personality 0x9b, {pers}
            .cfi_lsda 0x1b, .LLSDA
            .cfi_def_cfa 3, 128
            .cfi_escape 0x07, 0x2a
            .zero 8
            .cfi_endproc
            .cfi_startproc
            .zero 4
            .cfi_endproc";
        let sym = SymRef::Name("personality_cell".into());
        let pieces = parse_template(&[src], &[("pers".into(), 0)], 0, 1, false).unwrap();
        let a = assemble_with_cfi(arch, Format::Elf, Kind::Object, &pieces, &[Arg::Sym(sym.clone())], false).unwrap();
        assert_eq!(a.cfi_sections, CfiSections::Both);
        assert_eq!(a.cfi.len(), 2);
        let p = &a.cfi[0];
        let lsda = SymRef::Name(".LLSDA".into());
        assert_eq!(*p, CfiProc {
            arch, section: 1, start: 4, end: 12, simple: true, signal_frame: true, return_column: 42,
            personality: Some(CfiPointer { encoding: 0x9b, symbol: sym.clone() }),
            lsda: Some(CfiPointer { encoding: 0x1b, symbol: lsda.clone() }),
            ops: vec![(0, DefCfa(3, 128)), (0, Escape(vec![7, 42]))],
        });
        let bytes = p.encode_cie_fde(0x1100, 0x1000, |s| {
            if s == &sym { Ok(0x1100) } else { assert_eq!(s, &lsda); Ok(0x1040) }
        }).unwrap();
        assert_eq!(bytes, [
            28,0,0,0, 0,0,0,0, 1,b'z',b'P',b'L',b'R',b'S',0,
            p.code_align() as u8,0x78,42,7,0x9b, 0xec,0,0,0, 0x1b,0x1b,0,0,0,0,0,0,
            28,0,0,0, 36,0,0,0, 0xdc,0,0,0, 8,0,0,0, 4,15,0,0,0,
            0x0c,3,0x80,1, 7,42, 0,0,0,0,0,
        ]);
        assert!(p.encode_cie_fde(0, 0, |_| Ok(u64::MAX)).is_err());
        assert!(p.encode_cie_fde(0, 0, |_| Err("undefined".into())).is_err());
        let next = &a.cfi[1];
        assert_eq!((next.start, next.end), (12, 16));
        assert!(!next.simple && !next.signal_frame && next.ops.is_empty());
        assert!(next.personality.is_none() && next.lsda.is_none());
    }

    #[test]
    fn saved_state_relative_saves_and_signed_rules() {
        let a = object(Arch::host().into(), ".cfi_startproc
            .cfi_def_cfa 7, 16
            .cfi_remember_state
            .cfi_adjust_cfa_offset 8
            .cfi_rel_offset 3, 8
            .cfi_remember_state
            .cfi_def_cfa_offset -8
            .cfi_restore_state
            .cfi_adjust_cfa_offset -8
            .cfi_restore_state
            .cfi_rel_offset 3, 8
            .cfi_register 4, 5
            .cfi_same_value 6
            .cfi_undefined 7
            .cfi_offset 8, 16
            .cfi_restore 8
            .cfi_val_offset 9, -1024
            .cfi_def_cfa 7, -16
            .zero 4
            .cfi_endproc");
        let p = &a.cfi[0];
        assert_eq!(p.ops, [
            DefCfa(7, 16), RememberState, DefCfaOffset(24), Offset(3, -16),
            RememberState, DefCfaOffset(-8), RestoreState, DefCfaOffset(16),
            RestoreState, Offset(3, -8), Register(4, 5), SameValue(6), Undefined(7),
            Offset(8, 16), Restore(8), ValOffset(9, -1024), DefCfa(7, -16),
        ].map(|op| (0, op)));
        assert_eq!(&encode(p)[41..], &[
            0x0c,7,16, 0x0a, 0x0e,24, 0x83,2, 0x0a, 0x13,1, 0x0b, 0x0e,16,
            0x0b, 0x83,1, 9,4,5, 8,6, 7,7, 0x11,8,0x7e, 0xc8, 0x14,9,0x80,1, 0x12,7,2,
            0,0,0,0,
        ]);
    }

    #[test]
    fn register_names_numbers_and_template_operands() {
        for &arch in TEST_ARCHES {
            let mut columns = Vec::new();
            if arch.is_arm64() {
                for i in 0..=30 {
                    columns.push((format!("x{i}"), i));
                }
                columns.extend([("sp".into(), 31), ("fp".into(), 29), ("lr".into(), 30)]);
                for i in 0..=31 {
                    for prefix in ["v", "d", "q"] {
                        columns.push((format!("{prefix}{i}"), 64 + i));
                    }
                }
            } else {
                for (i, name) in ["rax", "rdx", "rcx", "rbx", "rsi", "rdi", "rbp", "rsp",
                    "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15", "rip"].iter().enumerate() {
                    columns.push((name.to_string(), i as u32));
                }
                for i in 0..=15 {
                    columns.push((format!("xmm{i}"), 17 + i));
                }
            }
            let mut src = String::from(".cfi_startproc\n");
            let mut expected = Vec::new();
            for (name, id) in columns {
                src.push_str(&format!(".cfi_offset %{name}, -16\n.cfi_register {name}, {id}\n.cfi_restore {name}\n"));
                expected.extend([(0, Offset(id, -16)), (0, Register(id, id)), (0, Restore(id))]);
            }
            src.push_str(".cfi_offset {0}, -8\n.zero 4\n.cfi_endproc");
            let pieces = parse_template(&[&src], &[], 1, 1, false).unwrap();
            let a = assemble_with_cfi(arch, Format::Elf, Kind::Global, &pieces, &[Arg::Reg(PReg::vec(8))], false).unwrap();
            expected.push((0, Offset(if arch.is_arm64() { 72 } else { 25 }, -8)));
            assert_eq!(a.cfi[0].ops, expected);
            let bytes = encode(&a.cfi[0]);
            if arch.is_arm64() {
                for id in 72..=79 {
                    assert!(bytes.windows(8).any(|w| w == [5,id,2, 9,id,id, 6,id]));
                }
            } else {
                for id in 23..=32 {
                    assert!(bytes.windows(6).any(|w| w == [0x80 | id,2, 9,id,id, 0xc0 | id]));
                }
            }
        }
    }

    #[test]
    fn advance_widths_and_distant_code() {
        let mut bytes = Vec::new();
        for n in [0, 1, 63, 64, 255, 256, 65535, 65536] {
            advance(&mut bytes, n);
        }
        assert_eq!(bytes, [0x41, 0x7f, 2,64, 2,255, 3,0,1, 3,255,255, 4,0,0,1,0]);
        let a = object(Arch::host().into(), ".cfi_startproc\n.zero 4\n.cfi_endproc");
        let bytes = a.cfi[0].encode_cie_fde(1 << 33, 0, |_| unreachable!()).unwrap();
        assert_eq!(bytes[16], 0x1c);
        assert_eq!(bytes[32..40], ((1u64 << 33) - 32).to_le_bytes());
        assert_eq!(bytes[40..48], 4u64.to_le_bytes());
    }

    #[test]
    fn malformed_directives_have_source_lines() {
        for (src, line, why) in [
            ("\n.cfi_startproc\nnop", 2, ".cfi_endproc"),
            (".cfi_endproc", 1, "outside"),
            ("nop\n.cfi_def_cfa 1, 0", 2, "outside"),
            (".cfi_adjust_cfa_offset 8", 1, "outside"),
            (".cfi_startproc\n.cfi_startproc", 2, "nested"),
            (".cfi_startproc\n.cfi_def_cfa invalid, 16", 2, "unknown DWARF register"),
            (".cfi_startproc\n.cfi_restore_state", 2, ".cfi_remember_state"),
            (".cfi_startproc\n.data\n.cfi_endproc", 3, "different section"),
            (".cfi_startproc\n.cfi_offset 1, -3", 2, "multiple of 8"),
            (".cfi_startproc\n.cfi_escape 1, 256", 2, "byte"),
            (".cfi_startproc\n.cfi_lsda 0x77, table", 2, "encoding"),
            (".cfi_startproc\n.cfi_personality 0x9b", 2, "symbol"),
            (".cfi_startproc\n.cfi_def_cfa_offset 8 junk", 2, "unexpected tokens"),
            (".cfi_startproc\n.cfi_def_cfa_offset 0x7fffffffffffffff\n.cfi_adjust_cfa_offset 1", 3, "overflow"),
            (".cfi_startproc\n.cfi_unknown", 2, "unsupported"),
            (".cfi_startproc\n.cfi_endproc 1", 2, "operands"),
            (".cfi_sections .typo", 1, ".eh_frame"),
        ] {
            let e = assemble(Arch::host(), Format::Elf, Kind::Global, &[Piece::Text(src.into())], &[], false).unwrap_err();
            assert_eq!(e.line, line, "{src}: {e}");
            assert!(e.msg.contains(why), "{src}: {e}");
        }
    }
}
