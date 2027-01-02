//! Relax's assembler for `asm!`, `global_asm!` and `naked_asm!` (blocked by `--no-asm`).
//!
//! rustc hands the template to LLVM's integrated assembler after substituting each operand
//! (rustc_codegen_llvm/src/asm.rs: `${N:mod}` placeholders the AsmPrinter prints as register
//! names, symbols or integers). Relax never substitutes text: the template is lexed into tokens
//! and a placeholder becomes one token that already holds what it stands for -- a physical
//! register with its template modifier ([`Tok::Reg`]), a symbol ([`Tok::Sym`]) or an integer
//! ([`Tok::Int`]). The target-independent part here runs what LLVM's AsmParser does around the
//! instructions: statements, comments, labels (named and numeric `1:` / `1b` / `1f`), the
//! directives programs use (`.text` / `.data` / `.bss` / `.section`, `.p2align` / `.balign` /
//! `.align`, `.globl` / `.hidden`, `.set` / `.equ`, `.rept` / `.endr`, `.macro` / `.endm`, data
//! directives, `.cfi_*` and `.seh_*`), expressions, and fixups. The instructions themselves are
//! encoded by [`x64`] (Intel syntax, the default; `att_syntax`) and [`arm64`].
//!
//! Output: bytes per section plus the fixups that refer to what the bytes cannot hold (symbols,
//! labels of other sections). Fixups between labels of one section are resolved here; what is
//! left is linked by the caller (an inline block's symbol fixups become the function's
//! relocations, a global block is linked where it is placed).

// Disassembly is for the host. A cross-backends build can assemble both targets.
#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
pub mod arm64;
pub mod cfi;
pub use cfi::{CfiOp, CfiPointer, CfiProc, CfiSections};
pub mod dis;
#[cfg(target_arch = "aarch64")]
pub mod dis_arm64;
#[cfg(not(target_arch = "aarch64"))]
pub mod dis_x64;
pub mod policy;
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
pub mod x64;

use std::collections::HashMap;

/// The host's architecture: the one this build assembles, disassembles and reads native binaries for.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Arch {
    #[cfg(not(target_arch = "aarch64"))]
    X64,
    #[cfg(target_arch = "aarch64")]
    Arm64,
}

impl Arch {
    pub fn host() -> Arch {
        #[cfg(target_arch = "aarch64")]
        return Arch::Arm64;
        #[cfg(not(target_arch = "aarch64"))]
        return Arch::X64;
    }
}

/// Instruction set named by an assembly request or a cache record. A native-only
/// build can validate either record format but only assemble for the host.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum TargetArch {
    X64,
    Arm64,
}

impl TargetArch {
    pub fn is_arm64(self) -> bool {
        self == Self::Arm64
    }

    fn encoder(self) -> Result<Box<dyn Encoder>, AsmError> {
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        if self == Self::X64 { return Ok(Box::new(x64::X64::default())); }
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        if self == Self::Arm64 { return Ok(Box::new(arm64::Arm64::default())); }
        Err(err(0, format!("no assembler for {self:?} in this build")))
    }
}

impl From<Arch> for TargetArch {
    fn from(arch: Arch) -> Self {
        match arch {
            #[cfg(target_arch = "aarch64")]
            Arch::Arm64 => Self::Arm64,
            #[cfg(not(target_arch = "aarch64"))]
            Arch::X64 => Self::X64,
        }
    }
}

/// The object format the template is written for (Mach-O's `@PAGE` / `L` locals, ELF's
/// `:lo12:` / `.L` locals, COFF), and which comment characters the target's assembler takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Format {
    MachO,
    Elf,
    Coff,
}

impl Format {
    pub fn host() -> Format {
        if cfg!(target_vendor = "apple") {
            Format::MachO
        } else if cfg!(windows) {
            Format::Coff
        } else {
            Format::Elf
        }
    }
}

/// A physical register: the integer file (`n` = hardware number: x64 rax = 0 .. r15 = 15,
/// arm64 x0 .. x30) or the vector/float file (x64 xmm0 .. xmm31, arm64 v0 .. v31). Packed as
/// the backends' clobber masks pack them: `bit()` = n for integers, 32 + n for vectors.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub struct PReg {
    pub vec: bool,
    pub n: u8,
}

impl PReg {
    pub const fn int(n: u8) -> PReg {
        PReg { vec: false, n }
    }
    pub const fn vec(n: u8) -> PReg {
        PReg { vec: true, n }
    }
    pub fn bit(self) -> u32 {
        self.n as u32 + if self.vec { 32 } else { 0 }
    }
}

/// A symbol an operand or a template names: a Relax symbol (`rir::Sym`: id + offset), or a name
/// the block does not define (global asm calling a `#[no_mangle]` fn or a C function by name).
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum SymRef {
    Sym(crate::rir::Sym),
    Name(String),
}

/// One template operand as the template sees it (`{N}` / `{name}`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Arg {
    /// a register operand: the register the value is in during the block
    Reg(PReg),
    /// `sym path`
    Sym(SymRef),
    /// `const expr`: rustc prints the value as a decimal integer
    Const(i128),
}

/// A template piece (rustc_builtin_macros/src/asm.rs: InlineAsmTemplatePiece).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Piece {
    Text(String),
    /// operand index and template modifier (`{0:e}` -> Some('e'))
    Op(u32, Option<char>),
}

/// Splits rustc's template strings (joined with newlines, as rustc joins them) into pieces:
/// `{}` (the next positional operand), `{N}`, `{name}`, `{:m}`, `{N:m}`, `{name:m}`; `{{` and
/// `}}` are literal braces. `names` maps a named operand to its index; `positional` is how many
/// leading operands are positional. With `raw` the template is text only.
pub fn parse_template(templates: &[&str], names: &[(String, u32)], positional: u32, n_ops: u32, raw: bool) -> Result<Vec<Piece>, String> {
    let mut out: Vec<Piece> = Vec::new();
    let mut text = String::new();
    let mut next = 0u32;
    for (ti, t) in templates.iter().enumerate() {
        if ti > 0 {
            text.push('\n');
        }
        if raw {
            text.push_str(t);
            continue;
        }
        let b = t.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if c == b'{' && b.get(i + 1) == Some(&b'{') {
                text.push('{');
                i += 2;
                continue;
            }
            if c == b'}' && b.get(i + 1) == Some(&b'}') {
                text.push('}');
                i += 2;
                continue;
            }
            if c == b'}' {
                return Err("invalid asm template string: unmatched `}` found".to_string());
            }
            if c != b'{' {
                // whole UTF-8 characters
                let ch = t[i..].chars().next().unwrap();
                text.push(ch);
                i += ch.len_utf8();
                continue;
            }
            let close = t[i..].find('}').ok_or_else(|| "invalid asm template string: expected `}`, found end of string".to_string())? + i;
            let inner = &t[i + 1..close];
            let (arg, modifier) = match inner.split_once(':') {
                Some((a, m)) => (a, Some(m)),
                None => (inner, None),
            };
            let modifier = match modifier {
                None => None,
                Some(m) => {
                    let mut cs = m.chars();
                    match (cs.next(), cs.next()) {
                        (Some(c), None) => Some(c),
                        _ => return Err(format!("invalid asm template string: invalid modifier `{}`", m)),
                    }
                }
            };
            let idx = if arg.is_empty() {
                let k = next;
                next += 1;
                k
            } else if let Ok(k) = arg.parse::<u32>() {
                k
            } else if let Some((_, k)) = names.iter().find(|(n, _)| n == arg) {
                *k
            } else {
                return Err(format!("there is no argument named `{}`", arg));
            };
            if idx >= n_ops {
                return Err(if n_ops == 0 { "invalid reference to argument at index 0".to_string() } else { format!("invalid reference to argument at index {}", idx) });
            }
            let _ = positional;
            if !text.is_empty() {
                out.push(Piece::Text(std::mem::take(&mut text)));
            }
            out.push(Piece::Op(idx, modifier));
            i = close + 1;
        }
    }
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    Ok(out)
}

// ---------------------------------------------------------------- tokens

#[derive(Clone, PartialEq, Debug)]
pub enum Tok {
    /// a name: mnemonics, registers written in the text, labels, directives (`.globl`),
    /// relocation specifiers (`@PAGE` lexes as Punct('@') Ident("PAGE")); `.` is part of a name
    /// (`b.ge`, `.L1`, `v0.4s` is Ident("v0.4s")), so is `$` (x64 AT&T `$1` is Punct('$')
    /// followed by Int). A word of a macro body with `\name`, `\()` or `\@` in it is one Ident,
    /// escapes and all, until [`expand_word`] replaces them
    Ident(String),
    Int(i128),
    /// a punctuation byte: `, [ ] ( ) + - * / % & | ^ ~ ! # : = < > { }` (and `<<` / `>>` as
    /// Punct(b'<') twice: [`shift_at`] reads them)
    Punct(u8),
    Str(Vec<u8>),
    /// a register operand with its template modifier
    Reg(PReg, Option<char>),
    /// a `sym` operand
    Sym(SymRef),
    /// a numeric label reference `1b` / `1f`: (number, forward)
    LocalRef(u32, bool),
}

impl Tok {
    pub fn ident(&self) -> Option<&str> {
        match self {
            Tok::Ident(s) => Some(s),
            _ => None,
        }
    }
    pub fn is(&self, c: u8) -> bool {
        matches!(self, Tok::Punct(p) if *p == c)
    }
}

/// `<<` / `>>` at toks[i..]: Some(true) for left.
pub fn shift_at(t: &[Tok], i: usize) -> Option<bool> {
    match (t.get(i), t.get(i + 1)) {
        (Some(Tok::Punct(b'<')), Some(Tok::Punct(b'<'))) => Some(true),
        (Some(Tok::Punct(b'>')), Some(Tok::Punct(b'>'))) => Some(false),
        _ => None,
    }
}

/// Where a statement came from, for errors: the template line (1-based) and its text.
#[derive(Clone, Debug, Default)]
pub struct Line {
    pub n: u32,
    pub text: String,
}

struct Lexer<'a> {
    arch: TargetArch,
    format: Format,
    args: &'a [Arg],
}

/// A statement: tokens up to a newline or separator.
#[derive(Clone, Debug)]
struct Stmt {
    toks: Vec<Tok>,
    line: u32,
}

impl Lexer<'_> {
    /// The line comment starts of the target's assembler (LLVM MCAsmInfo CommentString, plus the
    /// `//` / `/* */` comments AsmLexer takes everywhere) and its statement separator.
    fn line_comment(&self) -> &'static [u8] {
        match (self.arch, self.format) {
            (TargetArch::X64, _) => b"#",
            (TargetArch::Arm64, Format::MachO) => b";",
            (TargetArch::Arm64, _) => b"//",
        }
    }
    fn separator(&self) -> &'static [u8] {
        match (self.arch, self.format) {
            (TargetArch::Arm64, Format::MachO) => b"%%",
            _ => b";",
        }
    }

    /// Lexes pieces into statements.
    fn lex(&self, pieces: &[Piece]) -> Result<Vec<Stmt>, String> {
        let mut stmts = Vec::new();
        let mut cur: Vec<Tok> = Vec::new();
        let mut line = 1u32;
        let mut in_block_comment = false;
        // a line comment runs to the newline across operand pieces: zeroize's
        // `asm!("# {}", in(reg) ptr)` substitutes the operand inside the comment (LLVM sees the
        // template after substitution, so the operand is commented out too)
        let mut in_line_comment = false;
        let comment = self.line_comment();
        let sep = self.separator();
        let flush = |cur: &mut Vec<Tok>, stmts: &mut Vec<Stmt>, line: u32| {
            if !cur.is_empty() {
                stmts.push(Stmt { toks: std::mem::take(cur), line });
            }
        };
        for p in pieces {
            let text = match p {
                Piece::Op(k, m) => {
                    if in_block_comment || in_line_comment {
                        continue;
                    }
                    match &self.args[*k as usize] {
                        Arg::Reg(r) => cur.push(Tok::Reg(*r, *m)),
                        Arg::Sym(s) => cur.push(Tok::Sym(s.clone())),
                        Arg::Const(v) => cur.push(Tok::Int(*v)),
                    }
                    continue;
                }
                Piece::Text(t) => t.as_bytes(),
            };
            let mut i = 0;
            while i < text.len() {
                let c = text[i];
                if in_line_comment {
                    if c != b'\n' { i += 1; continue; }
                    in_line_comment = false;
                }
                if in_block_comment {
                    if text[i..].starts_with(b"*/") {
                        in_block_comment = false;
                        i += 2;
                    } else {
                        if c == b'\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                    continue;
                }
                if c == b'\n' {
                    flush(&mut cur, &mut stmts, line);
                    line += 1;
                    i += 1;
                    continue;
                }
                if text[i..].starts_with(sep) {
                    flush(&mut cur, &mut stmts, line);
                    i += sep.len();
                    continue;
                }
                if text[i..].starts_with(b"/*") {
                    in_block_comment = true;
                    i += 2;
                    continue;
                }
                // LLVM AsmLexer::LexToken: on every target a `#` that starts a statement starts a line
                // comment (or a `# 1 "file"` line marker, which emits nothing either); zeroize's
                // `asm!("# {}", in(reg) ptr)` is written that way for aarch64 too
                if text[i..].starts_with(comment) || text[i..].starts_with(b"//") || (c == b'#' && cur.is_empty()) {
                    in_line_comment = true;
                    continue;
                }
                if c == b' ' || c == b'\t' || c == b'\r' {
                    i += 1;
                    continue;
                }
                if c == b'"' {
                    let mut s = Vec::new();
                    i += 1;
                    while i < text.len() && text[i] != b'"' {
                        if text[i] == b'\\' && i + 1 < text.len() {
                            i += 1;
                            let e = text[i];
                            match e {
                                b'n' => s.push(b'\n'),
                                b't' => s.push(b'\t'),
                                b'r' => s.push(b'\r'),
                                b'0'..=b'7' => {
                                    let mut v = 0u32;
                                    let mut k = 0;
                                    while k < 3 && i < text.len() && (b'0'..=b'7').contains(&text[i]) {
                                        v = v * 8 + (text[i] - b'0') as u32;
                                        i += 1;
                                        k += 1;
                                    }
                                    s.push(v as u8);
                                    continue;
                                }
                                _ => s.push(e),
                            }
                            i += 1;
                            continue;
                        }
                        s.push(text[i]);
                        i += 1;
                    }
                    if i >= text.len() {
                        return Err("unterminated string constant".to_string());
                    }
                    i += 1;
                    cur.push(Tok::Str(s));
                    continue;
                }
                let word = i + word_len(&text[i..]);
                if text[i..word].contains(&b'\\') {
                    cur.push(Tok::Ident(String::from_utf8_lossy(&text[i..word]).into_owned()));
                    i = word;
                    continue;
                }
                if c.is_ascii_digit() {
                    let (v, end, radix) = lex_int(text, i)?;
                    i = end;
                    // numeric label reference: 1b / 1f (a hex literal 0x1f was taken whole)
                    if radix == 10 && i < text.len() && (text[i] == b'b' || text[i] == b'f') && !(i + 1 < text.len() && is_ident_char(text[i + 1])) {
                        cur.push(Tok::LocalRef(v as u32, text[i] == b'f'));
                        i += 1;
                        continue;
                    }
                    cur.push(Tok::Int(v));
                    continue;
                }
                if c == b'\'' && i + 2 < text.len() && text[i + 2] == b'\'' {
                    cur.push(Tok::Int(text[i + 1] as i128));
                    i += 3;
                    continue;
                }
                if is_ident_start(c) {
                    let start = i;
                    i += 1;
                    while i < text.len() && is_ident_char(text[i]) {
                        i += 1;
                    }
                    cur.push(Tok::Ident(String::from_utf8_lossy(&text[start..i]).into_owned()));
                    continue;
                }
                cur.push(Tok::Punct(c));
                i += 1;
            }
        }
        if in_block_comment {
            return Err("unterminated comment".to_string());
        }
        flush(&mut cur, &mut stmts, line);
        Ok(stmts)
    }
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'.' || c == b'$'
}
fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'$'
}

/// The macro escape at the start of `t`: `\()`, `\@`, or `\` and a parameter name (which takes
/// every name character that follows, as LLVM reads it). 0 if there is none.
fn escape_len(t: &[u8]) -> usize {
    match t {
        [b'\\', b'(', b')', ..] => 3,
        [b'\\', b'@', ..] => 2,
        [b'\\', c, ..] if is_ident_start(*c) => 1 + t[1..].iter().take_while(|c| is_ident_char(**c)).count(),
        _ => 0,
    }
}

/// The name characters and macro escapes at the start of `t`, up to anything else.
fn word_len(t: &[u8]) -> usize {
    let mut i = 0;
    while i < t.len() {
        i += match escape_len(&t[i..]) {
            0 if is_ident_char(t[i]) => 1,
            0 => break,
            n => n,
        };
    }
    i
}

/// An integer literal at text[i..]: decimal, 0x / 0b / 0o (and C-style leading-0 octal, as
/// LLVM's AsmLexer). Returns the value, the end and the radix.
fn lex_int(text: &[u8], mut i: usize) -> Result<(i128, usize, u32), String> {
    let (radix, skip) = if text[i..].starts_with(b"0x") || text[i..].starts_with(b"0X") {
        (16, 2)
    } else if (text[i..].starts_with(b"0b") || text[i..].starts_with(b"0B")) && text.get(i + 2).is_some_and(|c| *c == b'0' || *c == b'1') {
        (2, 2)
    } else if text[i..].starts_with(b"0o") {
        (8, 2)
    } else if text[i] == b'0' && text.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
        (8, 1)
    } else {
        (10, 0)
    };
    i += skip;
    let start = i;
    let mut v: i128 = 0;
    while i < text.len() {
        let d = match text[i] {
            c @ b'0'..=b'9' => (c - b'0') as u32,
            c @ b'a'..=b'f' if radix == 16 => (c - b'a' + 10) as u32,
            c @ b'A'..=b'F' if radix == 16 => (c - b'A' + 10) as u32,
            b'_' => {
                i += 1;
                continue;
            }
            _ => break,
        };
        if d >= radix {
            // `1b` (binary radix never reached here); a decimal digit past the radix ends it
            break;
        }
        v = v.checked_mul(radix as i128).and_then(|v| v.checked_add(d as i128)).ok_or("integer literal out of range")?;
        i += 1;
    }
    if i == start {
        return Err("invalid integer literal".to_string());
    }
    Ok((v, i, radix))
}

// ---------------------------------------------------------------- values, fixups

/// A label: a named one (by name) or an anonymous numbered instance of a numeric label.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum LabelId {
    Named(String),
    /// numeric label `n`, its k-th definition
    Local(u32, u32),
    /// `.`: a fixed position (section, offset)
    At(u32, u32),
}

/// What an expression evaluates to.
#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Const(i128),
    /// a label of this block (perhaps not defined yet) + addend
    Label(LabelId, i64),
    /// a symbol from outside the block + addend
    Sym(SymRef, i64),
}

impl Value {
    pub fn konst(&self) -> Option<i128> {
        match self {
            Value::Const(k) => Some(*k),
            _ => None,
        }
    }
}

/// How a fixup's field is encoded. `at` is the field's first byte; pc-relative kinds measure
/// from the address given per kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FixKind {
    /// x64 disp32 at `at`; `tail` more bytes of the instruction follow it (an immediate): value
    /// - (address of at + 4 + tail)
    X64Rel32 { tail: u8 },
    /// x64 jmp / call / jcc rel32 at `at` (ends the instruction): value - (address of at + 4)
    X64Branch32,
    /// x64 rel8 at `at` (jcc / jmp short): value - (address of at + 1)
    X64Rel8,
    /// 8 bytes = value
    Abs64,
    /// 4 bytes = value (must fit)
    Abs32,
    /// arm64 b / bl imm26 at `at`: (value - pc) / 4
    A64Branch26,
    /// arm64 b.cond / cbz / cbnz / ldr literal imm19 (bits 5..24): (value - pc) / 4
    A64Branch19,
    /// arm64 tbz / tbnz imm14 (bits 5..19)
    A64Branch14,
    /// arm64 adr imm21: value - pc
    A64Adr21,
    /// arm64 adrp: page(value) - page(pc)
    A64Page21,
    /// arm64 add/ldr/str unsigned imm12 (bits 10..22) = (value & 0xfff) >> scale
    A64Lo12 { scale: u8 },
}

/// A field to fill: in `section` at `at`, of `kind`, with `target`.
#[derive(Clone, PartialEq, Debug)]
pub struct Fixup {
    pub section: u32,
    pub at: u32,
    pub kind: FixKind,
    pub target: Value,
}

/// A section of a block: `.text`, `.data`, `.bss`, `.rodata`, or one `.section` names.
#[derive(Clone, Debug)]
pub struct Section {
    pub name: String,
    pub bytes: Vec<u8>,
    /// executable (`.text`)
    pub exec: bool,
    /// zero-initialised (`.bss`: `bytes` are all zero)
    pub bss: bool,
    pub align: u32,
}

/// A label the block defines that others may name: (name, section, offset, global).
#[derive(Clone, Debug)]
pub struct Def {
    pub name: String,
    pub section: u32,
    pub offset: u32,
    pub global: bool,
}

/// The assembled block.
#[derive(Clone, Debug)]
pub struct Output {
    pub sections: Vec<Section>,
    /// fixups left after resolving pc-relative ones between labels of one section: symbol
    /// targets, and labels of other sections / absolute label addresses (global blocks)
    pub fixups: Vec<Fixup>,
    pub defs: Vec<Def>,
    /// the Windows x64 unwind descriptions of its functions (`.seh_proc` .. `.seh_endproc`)
    pub seh: Vec<SehProc>,
}

/// Full assembly result for linkers that emit DWARF unwind information. Keep `Output`
/// constructible by existing callers that build synthetic objects with struct literals.
#[derive(Clone, Debug)]
pub struct Assembled {
    pub output: Output,
    pub cfi_sections: CfiSections,
    pub cfi: Vec<CfiProc>,
    /// Inline blocks run inside a caller-owned procedure. Apply these (byte
    /// offset, delta) pairs to the enclosing function's CFA at block placement.
    pub inline_cfa_adjustments: Vec<(u32, i64)>,
}

/// A function's Windows x64 unwind description, from its `.seh_*` directives: what its
/// RUNTIME_FUNCTION and UNWIND_INFO say (the placer writes them, `unwind_info`).
#[derive(Clone, Debug, PartialEq)]
pub struct SehProc {
    pub section: u32,
    /// its first byte (`.seh_proc`) and the byte past its last (`.seh_endproc`), in `section`
    pub start: u32,
    pub end: u32,
    /// the prologue's length (`.seh_endprologue`)
    pub prologue: u8,
    /// `.seh_setframe`: the frame register and its offset from rsp, in 16-byte units
    pub frame: Option<(u8, u8)>,
    /// what the prologue does, in its order: each with the offset past the instruction it
    /// describes
    pub ops: Vec<(u8, SehOp)>,
    /// `.seh_handler`: the handler's symbol, and UNW_FLAG_EHANDLER (1) / UNW_FLAG_UHANDLER (2)
    pub handler: Option<(String, u8)>,
}

/// One step of a prologue an unwind code describes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SehOp {
    /// UWOP_PUSH_NONVOL: the register
    PushReg(u8),
    /// UWOP_ALLOC_SMALL / UWOP_ALLOC_LARGE: the bytes
    Alloc(u32),
    /// UWOP_SET_FPREG
    SetFrame,
    /// UWOP_SAVE_NONVOL(_FAR): the register, its offset from rsp
    SaveReg(u8, u32),
    /// UWOP_SAVE_XMM128(_FAR): the register, its offset from rsp
    SaveXmm(u8, u32),
    /// UWOP_PUSH_MACHFRAME: with an error code
    PushFrame(bool),
}

impl SehProc {
    /// Its unwind codes (UNWIND_CODE slots), the prologue's last step first.
    fn codes(&self) -> Vec<u16> {
        let mut c = Vec::new();
        for &(at, op) in self.ops.iter().rev() {
            let code = |op: u16, info: u8| at as u16 | op << 8 | (info as u16) << 12;
            match op {
                SehOp::PushReg(r) => c.push(code(0, r)),
                SehOp::Alloc(n) if n <= 128 => c.push(code(2, (n / 8 - 1) as u8)),
                SehOp::Alloc(n) if n / 8 <= 0xffff => c.extend([code(1, 0), (n / 8) as u16]),
                SehOp::Alloc(n) => c.extend([code(1, 1), n as u16, (n >> 16) as u16]),
                SehOp::SetFrame => c.push(code(3, 0)),
                SehOp::SaveReg(r, o) if o / 8 <= 0xffff => c.extend([code(4, r), (o / 8) as u16]),
                SehOp::SaveReg(r, o) => c.extend([code(5, r), o as u16, (o >> 16) as u16]),
                SehOp::SaveXmm(r, o) if o / 16 <= 0xffff => c.extend([code(8, r), (o / 16) as u16]),
                SehOp::SaveXmm(r, o) => c.extend([code(9, r), o as u16, (o >> 16) as u16]),
                SehOp::PushFrame(e) => c.push(code(10, e as u8)),
            }
        }
        c
    }

    /// Its UNWIND_INFO (version 1): the header, the unwind codes (padded to an even count), and
    /// with a handler its address relative to the image base, `handler_rva`.
    pub fn unwind_info(&self, handler_rva: u32) -> Vec<u8> {
        let codes = self.codes();
        let flags = self.handler.as_ref().map_or(0, |h| h.1);
        let (reg, off) = self.frame.unwrap_or((0, 0));
        let mut b = vec![1 | flags << 3, self.prologue, codes.len() as u8, reg | off << 4];
        for c in &codes {
            b.extend_from_slice(&c.to_le_bytes());
        }
        if codes.len() % 2 == 1 {
            b.extend_from_slice(&[0, 0]);
        }
        if flags != 0 {
            b.extend_from_slice(&handler_rva.to_le_bytes());
        }
        b
    }
}

/// Where an error is: the template line and what is wrong.
#[derive(Clone, Debug)]
pub struct AsmError {
    pub line: u32,
    pub msg: String,
}

impl std::fmt::Display for AsmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line > 0 {
            write!(f, "{} (asm template line {})", self.msg, self.line)
        } else {
            f.write_str(&self.msg)
        }
    }
}

/// The interface the instruction encoders get: the current section, labels, expressions,
/// fixups.
pub struct Ctx {
    pub arch: TargetArch,
    pub format: Format,
    /// AT&T syntax (x64 `options(att_syntax)` / `.att_syntax`)
    pub att: bool,
    sections: Vec<Section>,
    cur: u32,
    fixups: Vec<Fixup>,
    /// label -> (section, offset)
    labels: HashMap<LabelId, (u32, u32)>,
    /// the labels of the previous pass, for a difference of labels defined later
    /// (`cmp x0, #(.Lend - .Lbegin)`); `forward`: this pass took one from there (the first: 0)
    layout: Option<HashMap<LabelId, (u32, u32)>>,
    forward: std::cell::Cell<bool>,
    /// numeric label n -> how many definitions so far
    local_count: HashMap<u32, u32>,
    /// `.set` symbols
    sets: HashMap<String, Value>,
    /// macro calls so far: what `\@` stands for in the body of the next one
    macro_calls: u32,
    globals: Vec<String>,
    defs_order: Vec<String>,
    /// inline asm: one text section, no section switching
    inline: bool,
    object: bool,
    previous: u32,
    pushed_sections: Vec<u32>,
    /// Unplaced literal loads, grouped by the section whose pool they address.
    literals: HashMap<u32, Vec<(u32, u8, Value)>>,
    cfi: cfi::Builder,
    /// the functions' unwind descriptions; the one `.seh_proc` opened, and whether its prologue
    /// ended
    seh: Vec<SehProc>,
    seh_open: Option<SehProc>,
    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
    seh_prologue_done: bool,
}

impl Ctx {
    fn new(arch: TargetArch, format: Format, att: bool, inline: bool) -> Ctx {
        Ctx { arch, format, att, sections: vec![Section { name: ".text".to_string(), bytes: Vec::new(), exec: true, bss: false, align: 4 }], cur: 0, fixups: Vec::new(), labels: HashMap::new(), layout: None, forward: std::cell::Cell::new(false), local_count: HashMap::new(), sets: HashMap::new(), macro_calls: 0, globals: Vec::new(), defs_order: Vec::new(), inline,
            object: false, previous: 0, pushed_sections: Vec::new(), literals: HashMap::new(),
            cfi: cfi::Builder::default(),
            seh: Vec::new(),
            seh_open: None,
            #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
            seh_prologue_done: false,
        }
    }

    /// Offset in the current section.
    pub fn pos(&self) -> u32 {
        self.sections[self.cur as usize].bytes.len() as u32
    }
    pub fn emit(&mut self, b: &[u8]) {
        self.sections[self.cur as usize].bytes.extend_from_slice(b);
    }
    pub fn emit_u8(&mut self, b: u8) {
        self.sections[self.cur as usize].bytes.push(b);
    }
    pub fn emit_u32(&mut self, w: u32) {
        self.emit(&w.to_le_bytes());
    }
    /// The bytes of the current section (an encoder patching a field it just emitted).
    pub fn bytes_mut(&mut self) -> &mut Vec<u8> {
        &mut self.sections[self.cur as usize].bytes
    }
    /// A field at `at` of the current section to fill with `target`. A constant target is an
    /// error for pc-relative kinds (the encoders take constants directly).
    pub fn fixup(&mut self, at: u32, kind: FixKind, target: Value) {
        self.fixups.push(Fixup { section: self.cur, at, kind, target });
    }

    /// The value of a label right now: Some((section, offset)) when defined (backward
    /// reference) -- encoders choose short forms from it.
    pub fn label_now(&self, v: &Value) -> Option<(u32, i64)> {
        match v {
            Value::Label(l, k) => self.label_pos(l).map(|(s, o)| (s, o as i64 + k)),
            _ => None,
        }
    }
    pub fn section(&self) -> u32 {
        self.cur
    }

    /// Parses an expression at toks[*i..] (LLVM AsmParser::parseExpression precedence: `||`
    /// < `&&` < `== != <> < <= > >=` < `|` < `^` < `&` < `<< >>` < `+ -` < `* / %` < unary).
    /// Stops before a token it does not take (`,` `]` `)`, a relocation specifier `@`, end).
    pub fn expr(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        self.expr_lor(t, i)
    }
    fn expr_lor(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_land(t, i)?;
        while t.get(*i).is_some_and(|x| x.is(b'|')) && t.get(*i + 1).is_some_and(|x| x.is(b'|')) {
            *i += 2;
            let b = self.expr_land(t, i)?;
            a = Self::bin(a, b, |x, y| ((x != 0) || (y != 0)) as i128)?;
        }
        Ok(a)
    }
    fn expr_land(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_cmp(t, i)?;
        while t.get(*i).is_some_and(|x| x.is(b'&')) && t.get(*i + 1).is_some_and(|x| x.is(b'&')) {
            *i += 2;
            let b = self.expr_cmp(t, i)?;
            a = Self::bin(a, b, |x, y| ((x != 0) && (y != 0)) as i128)?;
        }
        Ok(a)
    }
    fn expr_cmp(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_or(t, i)?;
        loop {
            let (len, cmp): (usize, fn(i128, i128) -> bool) = match (t.get(*i), t.get(*i + 1)) {
                (Some(Tok::Punct(b'=')), Some(Tok::Punct(b'='))) => (2, |x, y| x == y),
                (Some(Tok::Punct(b'!')), Some(Tok::Punct(b'='))) => (2, |x, y| x != y),
                (Some(Tok::Punct(b'<')), Some(Tok::Punct(b'>'))) => (2, |x, y| x != y),
                (Some(Tok::Punct(b'<')), Some(Tok::Punct(b'='))) => (2, |x, y| x <= y),
                (Some(Tok::Punct(b'>')), Some(Tok::Punct(b'='))) => (2, |x, y| x >= y),
                (Some(Tok::Punct(b'<')), next) if !next.is_some_and(|x| x.is(b'<')) => (1, |x, y| x < y),
                (Some(Tok::Punct(b'>')), next) if !next.is_some_and(|x| x.is(b'>')) => (1, |x, y| x > y),
                _ => break,
            };
            *i += len;
            let b = self.expr_or(t, i)?;
            // GNU as / LLVM MCExpr: comparison evaluates to -1 (all-ones) for true, 0 for false.
            a = Self::bin(a, b, |x, y| if cmp(x, y) { -1 } else { 0 })?;
        }
        Ok(a)
    }
    fn expr_or(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_xor(t, i)?;
        while t.get(*i).is_some_and(|x| x.is(b'|')) && !t.get(*i + 1).is_some_and(|x| x.is(b'|')) {
            *i += 1;
            let b = self.expr_xor(t, i)?;
            a = Self::bin(a, b, |x, y| x | y)?;
        }
        Ok(a)
    }
    fn expr_xor(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_and(t, i)?;
        while t.get(*i).is_some_and(|x| x.is(b'^')) {
            *i += 1;
            let b = self.expr_and(t, i)?;
            a = Self::bin(a, b, |x, y| x ^ y)?;
        }
        Ok(a)
    }
    fn expr_and(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_shift(t, i)?;
        while t.get(*i).is_some_and(|x| x.is(b'&')) && !t.get(*i + 1).is_some_and(|x| x.is(b'&')) {
            *i += 1;
            let b = self.expr_shift(t, i)?;
            a = Self::bin(a, b, |x, y| x & y)?;
        }
        Ok(a)
    }
    fn expr_shift(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_add(t, i)?;
        while let Some(left) = shift_at(t, *i) {
            *i += 2;
            let b = self.expr_add(t, i)?;
            a = Self::bin(a, b, |x, y| if left { x.wrapping_shl(y as u32) } else { x.wrapping_shr(y as u32) })?;
        }
        Ok(a)
    }
    fn expr_add(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_mul(t, i)?;
        loop {
            let plus = match t.get(*i) {
                Some(Tok::Punct(b'+')) => true,
                Some(Tok::Punct(b'-')) => false,
                _ => break,
            };
            *i += 1;
            let b = self.expr_mul(t, i)?;
            a = match (a, b) {
                (Value::Const(x), Value::Const(y)) => Value::Const(if plus { x.wrapping_add(y) } else { x.wrapping_sub(y) }),
                (Value::Label(l, k), Value::Const(y)) => Value::Label(l, if plus { k + y as i64 } else { k - y as i64 }),
                (Value::Sym(s, k), Value::Const(y)) => Value::Sym(s, if plus { k + y as i64 } else { k - y as i64 }),
                (Value::Const(x), Value::Label(l, k)) if plus => Value::Label(l, k + x as i64),
                (Value::Const(x), Value::Sym(s, k)) if plus => Value::Sym(s, k + x as i64),
                // label - label of one section: a constant (a label defined later at its place in
                // the previous pass; the first pass takes 0 and the block is assembled again)
                (Value::Label(l1, k1), Value::Label(l2, k2)) if !plus => {
                    let (mut p1, mut p2) = (self.label_pos(&l1), self.label_pos(&l2));
                    if p1.is_none() || p2.is_none() {
                        self.forward.set(true);
                        match &self.layout {
                            Some(prev) => (p1, p2) = (p1.or_else(|| prev.get(&l1).copied()), p2.or_else(|| prev.get(&l2).copied())),
                            None => (p1, p2) = (Some((0, 0)), Some((0, 0))),
                        }
                    }
                    match (p1, p2) {
                        (Some((s1, o1)), Some((s2, o2))) if s1 == s2 => Value::Const((o1 as i64 + k1 - o2 as i64 - k2) as i128),
                        _ => return Err("expression: a difference of labels must be of labels of one section".to_string()),
                    }
                }
                _ => return Err("expression: unsupported combination of symbols".to_string()),
            };
        }
        Ok(a)
    }
    fn expr_mul(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        let mut a = self.expr_unary(t, i)?;
        loop {
            let op = match t.get(*i) {
                Some(Tok::Punct(c @ (b'*' | b'/' | b'%'))) => *c,
                _ => break,
            };
            *i += 1;
            let b = self.expr_unary(t, i)?;
            a = match (a, b) {
                (Value::Const(x), Value::Const(y)) => Value::Const(match op {
                    b'*' => x.wrapping_mul(y),
                    _ if y == 0 => return Err("expression: division by zero".to_string()),
                    b'/' => x / y,
                    _ => x % y,
                }),
                _ => return Err("expression: `*` `/` `%` need constants".to_string()),
            };
        }
        Ok(a)
    }
    fn expr_unary(&self, t: &[Tok], i: &mut usize) -> Result<Value, String> {
        match t.get(*i) {
            Some(Tok::Punct(b'-')) => {
                *i += 1;
                match self.expr_unary(t, i)? {
                    Value::Const(x) => Ok(Value::Const(x.wrapping_neg())),
                    _ => Err("expression: cannot negate a symbol".to_string()),
                }
            }
            Some(Tok::Punct(b'+')) => {
                *i += 1;
                self.expr_unary(t, i)
            }
            Some(Tok::Punct(b'~')) => {
                *i += 1;
                match self.expr_unary(t, i)? {
                    Value::Const(x) => Ok(Value::Const(!x)),
                    _ => Err("expression: cannot complement a symbol".to_string()),
                }
            }
            Some(Tok::Punct(b'!')) => {
                *i += 1;
                match self.expr_unary(t, i)? {
                    Value::Const(x) => Ok(Value::Const((x == 0) as i128)),
                    _ => Err("expression: `!` needs a constant".to_string()),
                }
            }
            Some(Tok::Punct(b'(')) => {
                *i += 1;
                let v = self.expr(t, i)?;
                if !t.get(*i).is_some_and(|x| x.is(b')')) {
                    return Err("expression: expected `)`".to_string());
                }
                *i += 1;
                Ok(v)
            }
            Some(Tok::Int(k)) => {
                *i += 1;
                Ok(Value::Const(*k))
            }
            Some(Tok::Sym(s)) => {
                *i += 1;
                Ok(Value::Sym(s.clone(), 0))
            }
            Some(Tok::LocalRef(n, fwd)) => {
                *i += 1;
                let k = self.local_count.get(n).copied().unwrap_or(0);
                if *fwd {
                    Ok(Value::Label(LabelId::Local(*n, k), 0))
                } else if k == 0 {
                    Err(format!("directional label `{}b` has no definition before it", n))
                } else {
                    Ok(Value::Label(LabelId::Local(*n, k - 1), 0))
                }
            }
            Some(Tok::Ident(name)) => {
                *i += 1;
                if name == "." {
                    return Ok(Value::Label(LabelId::At(self.cur, self.pos()), 0));
                }
                if let Some(v) = self.sets.get(name) {
                    return Ok(v.clone());
                }
                Ok(Value::Label(LabelId::Named(name.clone()), 0))
            }
            Some(t) => Err(format!("expression: unexpected {:?}", t)),
            None => Err("expression: expected a value".to_string()),
        }
    }
    /// Where a label is, if defined.
    fn label_pos(&self, l: &LabelId) -> Option<(u32, u32)> {
        match l {
            LabelId::At(s, o) => Some((*s, *o)),
            _ => self.labels.get(l).copied(),
        }
    }
    fn bin(a: Value, b: Value, f: impl Fn(i128, i128) -> i128) -> Result<Value, String> {
        match (a, b) {
            (Value::Const(x), Value::Const(y)) => Ok(Value::Const(f(x, y))),
            _ => Err("expression: bitwise operators need constants".to_string()),
        }
    }
    /// A constant expression (directive arguments, immediates).
    pub fn const_expr(&self, t: &[Tok], i: &mut usize) -> Result<i128, String> {
        match self.expr(t, i)? {
            Value::Const(k) => Ok(k),
            _ => Err("expected a constant expression".to_string()),
        }
    }

    fn define_label(&mut self, l: LabelId) -> Result<(), String> {
        let at = (self.cur, self.pos());
        if self.labels.insert(l.clone(), at).is_some() {
            if let LabelId::Named(n) = &l {
                return Err(format!("symbol `{}` is already defined", n));
            }
        }
        if let LabelId::Named(n) = l {
            self.defs_order.push(n);
        }
        Ok(())
    }
}

/// An instruction encoder: one statement whose first token is a mnemonic.
pub(crate) trait Encoder {
    /// Encodes the instruction (`mnemonic` lowercase, prefixes such as x64 `lock` / `rep` are
    /// mnemonics of their own followed by the instruction). `ops` are the tokens after it.
    fn instruction(&mut self, ctx: &mut Ctx, mnemonic: &str, ops: &[Tok]) -> Result<(), String>;
    /// Directives of the target (x64 `.intel_syntax` / `.att_syntax` / `.code64`, arm64 `.inst`):
    /// Ok(false) when not one.
    fn directive(&mut self, ctx: &mut Ctx, name: &str, args: &[Tok]) -> Result<bool, String>;
    /// The alignment padding byte pattern of an executable section (x64 nops, arm64 nop words)
    /// for `n` bytes.
    fn code_fill(&self, n: usize) -> Vec<u8>;
}

/// What a block is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `asm!`: one instruction stream inside a function
    Inline,
    /// `global_asm!` / `naked_asm!`: sections, global symbols
    Global,
    /// A linkable block retaining its input section names and section-switch stack.
    Object,
}

/// Assembles a template. `args` are the operands by index. For DWARF metadata use
/// [`assemble_with_cfi`]. Both entry points validate the same directives.
pub fn assemble(arch: impl Into<TargetArch>, format: Format, kind: Kind, pieces: &[Piece], args: &[Arg], att: bool) -> Result<Output, AsmError> {
    Ok(assemble_with_cfi(arch, format, kind, pieces, args, att)?.output)
}

/// Assembles the block and preserves each procedure's DWARF rules alongside its code.
pub fn assemble_with_cfi(arch: impl Into<TargetArch>, format: Format, kind: Kind, pieces: &[Piece], args: &[Arg], att: bool) -> Result<Assembled, AsmError> {
    let arch = arch.into();
    let lexer = Lexer { arch, format, args };
    let stmts = lexer.lex(pieces).map_err(|msg| AsmError { line: 0, msg })?;
    // A difference of labels defined later takes their places in the previous pass: the block is
    // assembled again until those places stand.
    let mut layout = None;
    for _ in 0..16 {
        let mut ctx = Ctx::new(arch, format, att, kind == Kind::Inline);
        ctx.object = kind == Kind::Object;
        ctx.layout = layout;
        let mut enc = arch.encoder()?;
        let mut macros: HashMap<String, Macro> = HashMap::new();
        run(&mut ctx, &mut *enc, &stmts, &mut macros, 0)?;
        if !ctx.literals.is_empty() {
            for section in 0..ctx.sections.len() as u32 {
                ctx.cur = section;
                flush_literals(&mut ctx, &*enc).map_err(|why| err(0, why))?;
            }
        }
        if !ctx.forward.get() || ctx.layout.as_ref() == Some(&ctx.labels) {
            return finish(ctx, &*enc);
        }
        layout = Some(std::mem::take(&mut ctx.labels));
    }
    Err(err(0, "label differences that depend on their own size never settle"))
}

#[derive(Clone)]
struct Macro {
    params: Vec<Param>,
    body: Vec<Stmt>,
}

#[derive(Clone)]
struct Param {
    name: String,
    default: Vec<Tok>,
    /// `name:req`: a call must give it
    required: bool,
    /// `name:vararg`, the last one: takes the rest of the call's arguments, commas and all
    vararg: bool,
}

fn err(line: u32, msg: impl Into<String>) -> AsmError {
    AsmError { line, msg: msg.into() }
}

/// Splits directive arguments at top-level commas.
fn split_commas(t: &[Tok]) -> Vec<&[Tok]> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, x) in t.iter().enumerate() {
        match x {
            Tok::Punct(b'(') | Tok::Punct(b'[') | Tok::Punct(b'{') => depth += 1,
            Tok::Punct(b')') | Tok::Punct(b']') | Tok::Punct(b'}') => depth -= 1,
            Tok::Punct(b',') if depth == 0 => {
                out.push(&t[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < t.len() || !out.is_empty() {
        out.push(&t[start..]);
    }
    out
}

fn run(ctx: &mut Ctx, enc: &mut dyn Encoder, stmts: &[Stmt], macros: &mut HashMap<String, Macro>, depth: u32) -> Result<(), AsmError> {
    if depth > 64 {
        return Err(err(0, "macro or .rept nesting too deep"));
    }
    let mut si = 0;
    while si < stmts.len() {
        let st = &stmts[si];
        si += 1;
        let line = st.line;
        let mut t: &[Tok] = &st.toks;
        if let Some(word) = t.iter().filter_map(Tok::ident).find(|n| n.contains('\\')) {
            return Err(err(line, format!("`{}` outside a macro body", word)));
        }
        // labels: `name:` / `1:` (several may lead one statement)
        loop {
            match (t.first(), t.get(1)) {
                (Some(Tok::Ident(n)), Some(Tok::Punct(b':'))) if !(t.get(2).is_some_and(|x| x.is(b':'))) => {
                    ctx.define_label(LabelId::Named(n.clone())).map_err(|m| err(line, m))?;
                    t = &t[2..];
                }
                (Some(Tok::Int(n)), Some(Tok::Punct(b':'))) => {
                    let n = *n as u32;
                    let k = ctx.local_count.get(&n).copied().unwrap_or(0);
                    ctx.define_label(LabelId::Local(n, k)).map_err(|m| err(line, m))?;
                    ctx.local_count.insert(n, k + 1);
                    t = &t[2..];
                }
                (Some(Tok::Sym(SymRef::Name(n))), Some(Tok::Punct(b':'))) => {
                    ctx.define_label(LabelId::Named(n.clone())).map_err(|m| err(line, m))?;
                    t = &t[2..];
                }
                _ => break,
            }
        }
        let Some(first) = t.first() else { continue };
        let name = match first {
            Tok::Ident(n) => n.clone(),
            other => return Err(err(line, format!("expected an instruction or directive, found {:?}", other))),
        };
        let args = &t[1..];
        // `name = expr` / `name == expr`: .set
        if args.first().is_some_and(|x| x.is(b'=')) {
            let mut i = 1;
            if args.get(1).is_some_and(|x| x.is(b'=')) {
                i = 2;
            }
            let v = ctx.expr(args, &mut i).map_err(|m| err(line, m))?;
            ctx.sets.insert(name, v);
            continue;
        }
        if let Some(m) = macros.get(&name).cloned() {
            let body = bind_macro_args(&m, args).and_then(|bind| expand_macro(ctx, &m.body, &bind)).map_err(|m| err(line, m))?;
            ctx.macro_calls += 1;
            run(ctx, enc, &body, macros, depth + 1)?;
            continue;
        }
        if !name.starts_with('.') || name.len() == 1 {
            let mn = name.to_ascii_lowercase();
            #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
            if ctx.object && ctx.arch.is_arm64() && mn == "ldr" && args.get(2).is_some_and(|t| t.is(b'=')) {
                let [Tok::Ident(reg), Tok::Punct(b','), Tok::Punct(b'='), expr @ ..] = args else {
                    return Err(err(line, "expected a register and a literal-pool expression"));
                };
                let (_, width) = arm64::parse_reg(reg).filter(|(r, _)| !r.vec)
                    .ok_or_else(|| err(line, "literal-pool load requires a W or X register"))?;
                let mut i = 0;
                let value = ctx.expr(expr, &mut i).map_err(|why| err(line, why))?;
                if i != expr.len() { return Err(err(line, "unexpected tokens in literal-pool expression")); }
                let at = ctx.pos();
                // Encode the regular PC-relative load; the section's next pool supplies its displacement.
                enc.instruction(ctx, &mn, &[args[0].clone(), Tok::Punct(b','), Tok::Int(0)]).map_err(|why| err(line, why))?;
                ctx.literals.entry(ctx.cur).or_default().push((at, width / 8, value));
                continue;
            }
            enc.instruction(ctx, &mn, args).map_err(|m| err(line, m))?;
            continue;
        }
        let d = name.to_ascii_lowercase();
        match d.as_str() {
            ".ltorg" | ".pool" if ctx.object && ctx.arch.is_arm64() => {
                if !args.is_empty() { return Err(err(line, "literal-pool directive takes no operands")); }
                flush_literals(ctx, enc).map_err(|why| err(line, why))?;
            }
            ".rept" => {
                let mut i = 0;
                let n = ctx.const_expr(args, &mut i).map_err(|m| err(line, m))?;
                let (body, end) = block_until(stmts, si, ".rept", ".endr").map_err(|m| err(line, m))?;
                si = end;
                for _ in 0..n.max(0) {
                    run(ctx, enc, &body, macros, depth + 1)?;
                }
            }
            ".irp" => {
                // .irp sym, a, b, c ... .endr
                let parts = split_commas(args);
                let Some((sym, vals)) = parts.split_first() else { return Err(err(line, ".irp needs a symbol")) };
                let Some(Tok::Ident(sym)) = sym.first() else { return Err(err(line, ".irp needs a symbol")) };
                let (body, end) = block_until(stmts, si, ".irp", ".endr").map_err(|m| err(line, m))?;
                si = end;
                let key = format!("\\{}", sym);
                for v in vals {
                    let b = expand_macro(ctx, &body, &HashMap::from([(key.clone(), v.to_vec())])).map_err(|m| err(line, m))?;
                    run(ctx, enc, &b, macros, depth + 1)?;
                }
            }
            ".macro" => {
                let mut it = args.iter();
                let Some(Tok::Ident(mname)) = it.next() else { return Err(err(line, ".macro needs a name")) };
                let params = macro_params(it.as_slice()).map_err(|m| err(line, m))?;
                let (body, end) = block_until(stmts, si, ".macro", ".endm").map_err(|m| err(line, m))?;
                si = end;
                macros.insert(mname.clone(), Macro { params, body });
            }
            ".if" | ".ifeq" | ".ifne" | ".iflt" | ".ifle" | ".ifgt" | ".ifge" | ".ifdef" | ".ifndef" => {
                let (arms, end) = split_conditional(stmts, line, &d, args, si)?;
                si = end;
                for arm in arms {
                    let take = match arm.kind {
                        CondKind::Expr(ref expr_toks, cmp) => {
                            let mut i = 0;
                            let v = ctx.const_expr(expr_toks, &mut i).map_err(|m| err(arm.line, m))?;
                            if i != expr_toks.len() {
                                return Err(err(arm.line, "unexpected tokens in conditional expression"));
                            }
                            cmp(v)
                        }
                        CondKind::Defined(ref sym_toks, want_defined) => {
                            let sym = match sym_toks.first() {
                                Some(Tok::Ident(n)) if sym_toks.len() == 1 => n.as_str(),
                                _ => return Err(err(arm.line, ".ifdef/.ifndef needs a symbol name")),
                            };
                            let is_def = ctx.sets.contains_key(sym)
                                || ctx.labels.contains_key(&LabelId::Named(sym.to_string()));
                            is_def == want_defined
                        }
                        CondKind::Else => true,
                    };
                    if take {
                        run(ctx, enc, &arm.body, macros, depth + 1)?;
                        break;
                    }
                }
            }
            ".elseif" | ".else" | ".endif" => return Err(err(line, format!("unmatched {}", d))),
            ".endr" | ".endm" => return Err(err(line, format!("unmatched {}", d))),
            ".set" | ".equ" => {
                let parts = split_commas(args);
                let (Some(n), Some(e)) = (parts.first(), parts.get(1)) else { return Err(err(line, format!("{} needs a name and a value", d))) };
                let Some(Tok::Ident(n)) = n.first() else { return Err(err(line, format!("{} needs a name", d))) };
                let mut i = 0;
                let v = ctx.expr(e, &mut i).map_err(|m| err(line, m))?;
                ctx.sets.insert(n.clone(), v);
            }
            ".text" => switch_section(ctx, ".text").map_err(|m| err(line, m))?,
            ".data" => switch_section(ctx, ".data").map_err(|m| err(line, m))?,
            ".bss" => switch_section(ctx, ".bss").map_err(|m| err(line, m))?,
            ".rodata" | ".const" => switch_section(ctx, ".rodata").map_err(|m| err(line, m))?,
            ".section" | ".pushsection" => {
                let n = match args.first() {
                    Some(Tok::Ident(n)) => n.clone(),
                    Some(Tok::Str(s)) => String::from_utf8_lossy(s).into_owned(),
                    _ => return Err(err(line, ".section needs a name")),
                };
                let class = canonical_section(&n, args);
                if ctx.object && d == ".pushsection" {
                    ctx.pushed_sections.push(ctx.cur);
                }
                let name = if ctx.object { &n } else { &class };
                switch_section(ctx, name).map_err(|m| err(line, m))?;
                let section = &mut ctx.sections[ctx.cur as usize];
                section.exec |= class == ".text";
                section.bss |= class == ".bss";
            }
            ".popsection" if ctx.object => {
                let restored = ctx.pushed_sections.pop().ok_or_else(|| err(line, ".popsection without .pushsection"))?;
                ctx.previous = std::mem::replace(&mut ctx.cur, restored);
            }
            ".previous" if ctx.object => std::mem::swap(&mut ctx.cur, &mut ctx.previous),
            ".popsection" | ".previous" => switch_section(ctx, ".text").map_err(|m| err(line, m))?,
            ".globl" | ".global" => {
                for p in split_commas(args) {
                    match p.first() {
                        Some(Tok::Ident(n)) | Some(Tok::Sym(SymRef::Name(n))) => ctx.globals.push(n.clone()),
                        _ => return Err(err(line, format!("{} needs a symbol name", d))),
                    }
                }
            }
            // visibility and symbol type/size: nothing to do for code Relax places itself
            ".hidden" | ".private_extern" | ".protected" | ".internal" | ".weak" | ".weak_definition" | ".weak_reference" | ".type" | ".size" | ".local" | ".file" | ".ident" | ".loc" | ".no_dead_strip" | ".alt_entry" | ".subsections_via_symbols" | ".build_version" | ".end" => {}
            d if d.starts_with(".cfi_") => ctx.cfi_directive(d, args, line).map_err(|m| err(line, format!("{d}: {m}")))?,
            #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
            d if !ctx.arch.is_arm64() && d.starts_with(".seh_") => seh_directive(ctx, d, args).map_err(|m| err(line, m))?,
            ".p2align" | ".balign" | ".align" | ".p2alignw" | ".p2alignl" | ".balignw" | ".balignl" => {
                let parts = split_commas(args);
                let mut i = 0;
                let a = parts.first().map(|p| ctx.const_expr(p, &mut i)).transpose().map_err(|m| err(line, m))?.unwrap_or(0);
                // .align is a power of two on arm64 / Mach-O, bytes on x64 ELF (GNU as / LLVM)
                let pow = d.starts_with(".p2") || (d == ".align" && (ctx.arch.is_arm64() || ctx.format == Format::MachO));
                let bytes: u64 = if pow {
                    if !(0..=16).contains(&a) {
                        return Err(err(line, "alignment too large"));
                    }
                    1u64 << a
                } else {
                    a as u64
                };
                if bytes == 0 || !bytes.is_power_of_two() {
                    return Err(err(line, "alignment must be a power of 2"));
                }
                let fill = match parts.get(1) {
                    Some(p) if !p.is_empty() => {
                        let mut i = 0;
                        Some(ctx.const_expr(p, &mut i).map_err(|m| err(line, m))? as u8)
                    }
                    _ => None,
                };
                let bytes = u32::try_from(bytes).map_err(|_| err(line, "alignment exceeds the section offset range"))?;
                align(ctx, enc, bytes, fill);
            }
            ".byte" | ".short" | ".hword" | ".2byte" | ".value" | ".word" | ".long" | ".int" | ".4byte" | ".quad" | ".xword" | ".8byte" | ".dword" => {
                let size = match d.as_str() {
                    ".byte" => 1,
                    ".short" | ".hword" | ".2byte" | ".value" => 2,
                    // .word is 4 bytes on arm64 and 2 on x86 (GNU as / LLVM)
                    ".word" if !ctx.arch.is_arm64() => 2,
                    ".word" | ".long" | ".int" | ".4byte" => 4,
                    _ => 8,
                };
                for p in split_commas(args) {
                    let mut i = 0;
                    let v = ctx.expr(p, &mut i).map_err(|m| err(line, m))?;
                    data_value(ctx, size, v).map_err(|m| err(line, m))?;
                }
            }
            ".zero" | ".space" | ".skip" | ".fill" => {
                let parts = split_commas(args);
                let mut i = 0;
                let n = parts.first().map(|p| ctx.const_expr(p, &mut i)).transpose().map_err(|m| err(line, m))?.unwrap_or(0);
                let (unit, fillv) = if d == ".fill" {
                    let size = match parts.get(1) {
                        Some(p) => {
                            let mut i = 0;
                            ctx.const_expr(p, &mut i).map_err(|m| err(line, m))?
                        }
                        None => 1,
                    };
                    let v = match parts.get(2) {
                        Some(p) => {
                            let mut i = 0;
                            ctx.const_expr(p, &mut i).map_err(|m| err(line, m))?
                        }
                        None => 0,
                    };
                    (size.clamp(0, 8) as usize, v)
                } else {
                    let v = match parts.get(1) {
                        Some(p) => {
                            let mut i = 0;
                            ctx.const_expr(p, &mut i).map_err(|m| err(line, m))?
                        }
                        None => 0,
                    };
                    (1, v)
                };
                if n < 0 || n > (1 << 28) {
                    return Err(err(line, format!("{} size out of range", d)));
                }
                for _ in 0..n {
                    let b = (fillv as u64).to_le_bytes();
                    ctx.emit(&b[..unit]);
                }
            }
            ".ascii" | ".asciz" | ".string" => {
                for p in split_commas(args) {
                    match p.first() {
                        Some(Tok::Str(s)) => {
                            ctx.emit(&s.clone());
                            if d != ".ascii" {
                                ctx.emit_u8(0);
                            }
                        }
                        _ => return Err(err(line, format!("{} needs a string", d))),
                    }
                }
            }
            _ => {
                if !enc.directive(ctx, &d, args).map_err(|m| err(line, m))? {
                    return Err(err(line, format!("unknown directive `{}`", name)));
                }
            }
        }
    }
    Ok(())
}

/// `.section __TEXT,__text,...` / `.section .text.foo,"ax",@progbits` -> one of Relax's kinds
/// by what it holds: code, read-only data, data, zero-filled.
fn canonical_section(n: &str, args: &[Tok]) -> String {
    let flags: String = args.iter().filter_map(|t| match t {
        Tok::Str(s) => Some(String::from_utf8_lossy(s).into_owned()),
        _ => None,
    }).collect();
    let n_l = n.to_ascii_lowercase();
    if n_l.starts_with(".text") || n_l.starts_with("__text") || flags.contains('x') {
        return ".text".to_string();
    }
    if n_l.starts_with(".bss") || n_l.starts_with("__bss") || n_l.contains("zerofill") {
        return ".bss".to_string();
    }
    if n_l.starts_with(".rodata") || n_l.starts_with("__const") || n_l.starts_with("__cstring") {
        return ".rodata".to_string();
    }
    if n_l.starts_with(".data") || n_l.starts_with("__data") || flags.contains('w') {
        return ".data".to_string();
    }
    n.to_string()
}

/// A `.seh_*` directive (Windows x64 unwind info, LLVM's names): what the function it is in
/// does in its prologue, at the offset past the instruction before the directive.
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
fn seh_directive(ctx: &mut Ctx, d: &str, args: &[Tok]) -> Result<(), String> {
    if ctx.inline {
        return Err(format!("{} in inline assembly: the function holding it has its own unwind info", d));
    }
    if ctx.format != Format::Coff {
        return Err(format!("{}: Windows unwind info, for COFF only", d));
    }
    let pos = ctx.pos();
    if d == ".seh_proc" {
        if ctx.seh_open.is_some() {
            return Err(".seh_proc inside another function's: no .seh_endproc before it".to_string());
        }
        ctx.seh_open = Some(SehProc { section: ctx.cur, start: pos, end: pos, prologue: 0, frame: None, ops: Vec::new(), handler: None });
        ctx.seh_prologue_done = false;
        return Ok(());
    }
    let Some(mut p) = ctx.seh_open.take() else { return Err(format!("{} outside a function: no .seh_proc before it", d)) };
    let r = seh_step(ctx, &mut p, d, args, pos);
    if d != ".seh_endproc" || r.is_err() {
        ctx.seh_open = Some(p);
    }
    r
}

/// `seh_directive` in the function `p` (taken out of `ctx` meanwhile; `.seh_endproc` ends it).
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
fn seh_step(ctx: &mut Ctx, p: &mut SehProc, d: &str, args: &[Tok], pos: u32) -> Result<(), String> {
    if p.section != ctx.cur {
        return Err(format!("{} in another section than its function's .seh_proc", d));
    }
    let done = ctx.seh_prologue_done;
    let at = u8::try_from(pos - p.start).map_err(|_| format!("{}: more than 255 bytes into its function", d));
    let parts = split_commas(args);
    let reg = |i: usize, vec: bool| -> Result<u8, String> {
        let t: &[Tok] = parts.get(i).copied().unwrap_or(&[]);
        let t = if t.first().is_some_and(|x| x.is(b'%')) { &t[1..] } else { t };
        let r = match t {
            [Tok::Reg(r, _)] => Some(*r),
            [Tok::Ident(n)] => x64::parse_reg(n.trim_start_matches('%')).filter(|r| r.1 == if vec { 128 } else { 64 }).map(|r| r.0),
            _ => None,
        };
        r.filter(|r| r.vec == vec && r.n < 16).map(|r| r.n).ok_or_else(|| format!("{} needs {} register", d, if vec { "an xmm" } else { "a 64-bit integer" }))
    };
    let konst = |i: usize| -> Result<u32, String> {
        let mut k = 0;
        let v = ctx.const_expr(parts.get(i).copied().unwrap_or(&[]), &mut k).map_err(|m| format!("{}: {}", d, m))?;
        u32::try_from(v).map_err(|_| format!("{}: {} is out of range", d, v))
    };
    let step = |op: SehOp| -> Result<(u8, SehOp), String> {
        if done {
            return Err(format!("{} after .seh_endprologue", d));
        }
        Ok((at.clone()?, op))
    };
    match d {
        ".seh_endproc" => {
            if !p.ops.is_empty() && !done {
                return Err(".seh_endproc of a function whose prologue has no .seh_endprologue".to_string());
            }
            if p.codes().len() > 255 {
                return Err("a prologue of more than 255 unwind code slots".to_string());
            }
            p.end = pos;
            ctx.seh.push(p.clone());
        }
        // the epilogue marks of unwind info version 2 tell version 1 nothing
        ".seh_startepilogue" | ".seh_endepilogue" => {}
        ".seh_handler" => {
            let name = match parts.first().and_then(|t| t.first()) {
                Some(Tok::Ident(n)) | Some(Tok::Sym(SymRef::Name(n))) => n.clone(),
                _ => return Err(".seh_handler needs the handler's symbol".to_string()),
            };
            let mut flags = 0;
            for t in parts.iter().skip(1) {
                match t.iter().find_map(|x| x.ident()) {
                    Some("except") => flags |= 1,
                    Some("unwind") => flags |= 2,
                    _ => return Err(".seh_handler takes @except and @unwind".to_string()),
                }
            }
            if flags == 0 {
                return Err(".seh_handler names neither @except nor @unwind".to_string());
            }
            p.handler = Some((name, flags));
        }
        ".seh_endprologue" => {
            if done {
                return Err(".seh_endprologue twice in one function".to_string());
            }
            p.prologue = at.clone()?;
            ctx.seh_prologue_done = true;
        }
        ".seh_pushreg" => p.ops.push(step(SehOp::PushReg(reg(0, false)?))?),
        ".seh_stackalloc" => {
            let n = konst(0)?;
            if n == 0 || n % 8 != 0 {
                return Err(format!(".seh_stackalloc {}: the size is a nonzero multiple of 8", n));
            }
            p.ops.push(step(SehOp::Alloc(n))?);
        }
        ".seh_setframe" => {
            let (r, off) = (reg(0, false)?, konst(1)?);
            if off % 16 != 0 || off > 240 {
                return Err(format!(".seh_setframe: offset {} is not a multiple of 16 up to 240", off));
            }
            if p.frame.is_some() {
                return Err(".seh_setframe twice in one function".to_string());
            }
            p.ops.push(step(SehOp::SetFrame)?);
            p.frame = Some((r, (off / 16) as u8));
        }
        ".seh_savereg" => {
            let (r, off) = (reg(0, false)?, konst(1)?);
            if off % 8 != 0 {
                return Err(format!(".seh_savereg: offset {} is not a multiple of 8", off));
            }
            p.ops.push(step(SehOp::SaveReg(r, off))?);
        }
        ".seh_savexmm" => {
            let (r, off) = (reg(0, true)?, konst(1)?);
            if off % 16 != 0 {
                return Err(format!(".seh_savexmm: offset {} is not a multiple of 16", off));
            }
            p.ops.push(step(SehOp::SaveXmm(r, off))?);
        }
        ".seh_pushframe" => p.ops.push(step(SehOp::PushFrame(args.iter().any(|x| x.ident() == Some("code"))))?),
        _ => return Err(format!("unknown directive `{}`", d)),
    }
    Ok(())
}

fn switch_section(ctx: &mut Ctx, n: &str) -> Result<(), String> {
    if ctx.inline && n != ".text" {
        return Err(format!("section `{}` in inline assembly: Relax places an asm! block inside its function only", n));
    }
    ctx.previous = ctx.cur;
    if let Some(i) = ctx.sections.iter().position(|s| s.name == n) {
        ctx.cur = i as u32;
        return Ok(());
    }
    ctx.sections.push(Section { name: n.to_string(), bytes: Vec::new(), exec: n == ".text", bss: n == ".bss", align: 1 });
    ctx.cur = ctx.sections.len() as u32 - 1;
    Ok(())
}

fn align(ctx: &mut Ctx, enc: &dyn Encoder, bytes: u32, fill: Option<u8>) {
    let s = &mut ctx.sections[ctx.cur as usize];
    s.align = s.align.max(bytes);
    let pad = (bytes - s.bytes.len() as u32 % bytes) % bytes;
    if pad == 0 {
        return;
    }
    let b = match fill {
        Some(f) => vec![f; pad as usize],
        None if s.exec => enc.code_fill(pad as usize),
        None => vec![0; pad as usize],
    };
    s.bytes.extend_from_slice(&b);
}

fn data_value(ctx: &mut Ctx, size: usize, v: Value) -> Result<(), String> {
    match v {
        Value::Const(k) => {
            let b = (k as u64).to_le_bytes();
            ctx.emit(&b[..size]);
        }
        other => {
            let at = ctx.pos();
            let kind = match size {
                8 => FixKind::Abs64,
                4 => FixKind::Abs32,
                _ => return Err("a symbol in a data directive needs 4 or 8 bytes".to_string()),
            };
            ctx.emit(&vec![0; size]);
            ctx.fixup(at, kind, other);
        }
    }
    Ok(())
}

fn flush_literals(ctx: &mut Ctx, enc: &dyn Encoder) -> Result<(), String> {
    if let Some(loads) = ctx.literals.remove(&ctx.cur) {
        for (at, size, value) in loads {
            align(ctx, enc, size.into(), Some(0));
            let offset = ctx.pos();
            patch(ctx.bytes_mut(), at as usize, FixKind::A64Branch19, offset.into(), at.into())?;
            data_value(ctx, size.into(), value)?;
        }
    }
    Ok(())
}

#[cfg(all(test, any(target_arch = "aarch64", feature = "cross-backends")))]
#[test]
fn object_literal_pools_follow_their_section() {
    let text = ".section .head.text,\"ax\"\nldr x1, =entry+8\n.pushsection .text.vectors,\"ax\"\n\
                .balign 2048\nldr w2, =0x11223344\nret\n.popsection\nret\n.ltorg\n";
    let obj = assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &[Piece::Text(text.into())], &[], false).unwrap();
    let section = |name| obj.sections.iter().position(|s| s.name == name).unwrap();
    let head = section(".head.text");
    let vectors = &obj.sections[section(".text.vectors")];
    assert_eq!(vectors.align, 2048);
    assert_eq!(vectors.bytes.as_slice(), &[0x42, 0, 0, 0x18, 0xc0, 3, 0x5f, 0xd6, 0x44, 0x33, 0x22, 0x11]);
    assert_eq!(&obj.sections[head].bytes[..4], &[0x41, 0, 0, 0x58]);
    assert_eq!(obj.fixups, vec![Fixup { section: head as u32, at: 8, kind: FixKind::Abs64,
        target: Value::Sym(SymRef::Name("entry".into()), 8) }]);
}

#[cfg(all(test, any(target_arch = "aarch64", feature = "cross-backends")))]
#[test]
fn isr_el1_is_a_read_only_system_register() {
    let asm = |src: &str| assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &[Piece::Text(src.into())], &[], false);
    assert_eq!(asm("mrs x0, isr_el1").unwrap().sections[0].bytes, 0xd538_c100u32.to_le_bytes());
    assert_eq!(asm("mrs x9, ISR_EL1").unwrap().sections[0].bytes, 0xd538_c109u32.to_le_bytes());
    assert!(asm("msr isr_el1, x0").unwrap_err().msg.contains("read-only"));
}

/// The user copies of the arm64 kernel (os/kernel/src/arch/arm64/vectors.rs, `MKP_COPY`): each
/// expands to what the same code written out does.
#[cfg(all(test, any(target_arch = "aarch64", feature = "cross-backends")))]
#[test]
fn macros_paste_names_count_calls_and_pass_instructions() {
    let asm = |src: &str| assemble(TargetArch::Arm64, Format::Elf, Kind::Object, &[Piece::Text(src.into())], &[], false)
        .unwrap_or_else(|e| panic!("{e}\n{src}"));
    let macros = r#"
    .macro MKP_USER name, insn:vararg
.Lmkp_user_\@:
    \insn
    .pushsection .rodata.\name, "a"
    .word .Lmkp_user_\@ - \name
    .popsection
    .endm
    .macro MKP_KERNEL name, insn:vararg
    \insn
    .endm
    .macro MKP_COPY name, load, store, user
    .pushsection .rodata.\name, "a"
    .balign 4
    .global \name\()_pcs
\name\()_pcs:
    .popsection
    .balign 16
    .global \name
\name:
    neg x3, \user
2:  \load \name, ldrb w4, [x1], #1
    \store \name, strb w4, [x0], #1
    subs x3, x3, #1
    b.ne 2b
4:  \load \name, ldp x4, x5, [x1], #16
    \store \name, stp x4, x5, [x0], #16
    ret
    .global \name\()_fixup_pc
\name\()_fixup_pc:
    mov w0, #14
    ret
    .pushsection .rodata.\name, "a"
    .global \name\()_pcs_end
\name\()_pcs_end:
    .popsection
    .endm
    MKP_COPY copy_from, MKP_USER, MKP_KERNEL, x1
    MKP_COPY copy_to, MKP_KERNEL, MKP_USER, x0
"#;
    // (name, user register, which instruction of each pair is on the user side)
    let copy = |name: &str, user: &str, at: [usize; 2]| {
        let mut out = format!(".section .rodata.{name}, \"a\"\n.global {name}_pcs\n{name}_pcs:\n");
        for at in at {
            out += &format!(".word {at}\n");
        }
        out + &format!(".global {name}_pcs_end\n{name}_pcs_end:\n.text\n.balign 16\n.global {name}\n{name}:\nneg x3, {user}\n\
            2: ldrb w4, [x1], #1\nstrb w4, [x0], #1\nsubs x3, x3, #1\nb.ne 2b\nldp x4, x5, [x1], #16\nstp x4, x5, [x0], #16\nret\n\
            .global {name}_fixup_pc\n{name}_fixup_pc:\nmov w0, #14\nret\n")
    };
    let got = asm(macros);
    let want = asm(&(copy("copy_from", "x1", [4, 20]) + &copy("copy_to", "x0", [8, 24])));
    for want in &want.sections {
        let got = got.sections.iter().find(|s| s.name == want.name).unwrap_or_else(|| panic!("no {}", want.name));
        assert_eq!(got.bytes, want.bytes, "{}", want.name);
    }
    assert_eq!(got.sections.len(), want.sections.len());
    assert!(got.fixups.is_empty() && want.fixups.is_empty());
    let globals = |o: &Output| {
        let mut defs: Vec<_> = o.defs.iter().filter(|d| d.global)
            .map(|d| (d.name.clone(), o.sections[d.section as usize].name.clone(), d.offset)).collect();
        defs.sort();
        defs
    };
    assert_eq!(globals(&got), globals(&want));
    assert_eq!(globals(&got).len(), 8);
}

#[cfg(test)]
#[test]
fn macro_words_join_as_text() {
    for &arch in TEST_ARCHES {
        let asm = |src: &str, args: &[Arg]| {
            let mut pieces = Vec::new();
            for (i, part) in src.split("{0}").enumerate() {
                if i > 0 {
                    pieces.push(Piece::Op(0, None));
                }
                pieces.push(Piece::Text(part.into()));
            }
            assemble(arch, Format::Elf, Kind::Global, &pieces, args, false).map(|o| o.sections[1].bytes.clone())
        };
        for (src, want) in [
            // names and numbers next to a parameter, on either side
            (".set v12, 7\n.macro m a, b\n.byte \\a\\b, \\a\\()2, 0x\\b, 1\\b\\()3\n.endm\nm v1, 2", &[7u8, 7, 2, 123][..]),
            // `\@`: one number per call, nested calls counted in the order they are made
            (".macro in\n.byte \\@\n.endm\n.macro out\n.byte \\@\nin\n.byte 1\\@\n.endm\nout\nout", &[0, 1, 10, 2, 3, 12]),
            // a numeric label reference keeps its direction
            (".macro m to, n\n.byte \\to - ., \\n\\()b - .\n.endm\n1: .byte 9\nm 1b, 1", &[9, 0xff, 0xfe]),
            // a vararg takes the commas, its default, or nothing
            (".macro m n, rest:vararg\n.byte \\n, \\rest\n.endm\nm 1, 2, (3 + 1), 5\nm 6, rest=7, 8", &[1, 2, 4, 5, 6, 7, 8]),
            (".macro m rest:vararg=3\n.byte \\rest\n.endm\nm\nm 5, 6", &[3, 5, 6]),
            (".macro m rest:vararg\n.byte 1\n\\rest\n.endm\nm\nm .byte 2, 3", &[1, 1, 2, 3]),
            (".macro m a:req b=2\n.byte \\a, \\b\n.endm\nm 1\nm 3, 4", &[1, 2, 3, 4]),
            (".irp n, 1, 2\n.byte \\n\\()0\n.endr", &[10, 20]),
            (".macro m a\n.byte \\a, 1\\a\n.endm\nm {0}", &[5, 15]),
        ] {
            assert_eq!(asm(&format!(".data\n{src}"), &[Arg::Const(5)]).unwrap_or_else(|e| panic!("{e}\n{src}")), want, "{src}");
        }
        for (src, why) in [
            (".macro m a:vararg, b\n.endm", "after the vararg"),
            (".macro m a:opt\n.endm", "`req` or `vararg`"),
            (".macro m a:req\n.endm\nm", "required macro parameter `a`"),
            (".macro m a\n.byte \\ab\n.endm\nm 1", "unknown macro parameter `\\ab`"),
            (".macro m a\n.endm\nm 1, 2", "too many macro arguments"),
            ("x\\@: .byte 1", "outside a macro"),
        ] {
            let e = asm(&format!(".data\n{src}"), &[]).unwrap_err();
            assert!(e.msg.contains(why), "{src}: {e}");
        }
    }
}

#[derive(Clone)]
enum CondKind {
    Expr(Vec<Tok>, fn(i128) -> bool),
    Defined(Vec<Tok>, bool),
    Else,
}

#[derive(Clone)]
struct CondArm {
    line: u32,
    kind: CondKind,
    body: Vec<Stmt>,
}

fn cond_kind(dir: &str, args: &[Tok]) -> CondKind {
    match dir {
        ".if" | ".ifne" | ".elseif" => CondKind::Expr(args.to_vec(), |v| v != 0),
        ".ifeq" => CondKind::Expr(args.to_vec(), |v| v == 0),
        ".iflt" => CondKind::Expr(args.to_vec(), |v| v < 0),
        ".ifle" => CondKind::Expr(args.to_vec(), |v| v <= 0),
        ".ifgt" => CondKind::Expr(args.to_vec(), |v| v > 0),
        ".ifge" => CondKind::Expr(args.to_vec(), |v| v >= 0),
        ".ifdef" => CondKind::Defined(args.to_vec(), true),
        ".ifndef" => CondKind::Defined(args.to_vec(), false),
        _ => CondKind::Else,
    }
}

fn is_cond_open(d: &str) -> bool {
    matches!(d, ".if" | ".ifeq" | ".ifne" | ".iflt" | ".ifle" | ".ifgt" | ".ifge" | ".ifdef" | ".ifndef")
}

/// Splits a `.if` / `.ifdef` / `.ifndef` ... `.elseif` ... `.else` ... `.endif` block into
/// arms without evaluating or parsing skipped branches. Returns the arms and the index past `.endif`.
fn split_conditional(stmts: &[Stmt], open_line: u32, open_dir: &str, open_args: &[Tok], from: usize) -> Result<(Vec<CondArm>, usize), AsmError> {
    let mut arms = Vec::new();
    let mut cur_line = open_line;
    let mut cur_kind = cond_kind(open_dir, open_args);
    let mut arm_start = from;
    let mut seen_else = false;
    let mut depth = 0usize;
    let mut i = from;
    while i < stmts.len() {
        if let Some(Tok::Ident(n)) = stmts[i].toks.first() {
            let d = n.to_ascii_lowercase();
            if is_cond_open(&d) {
                depth += 1;
            } else if d == ".endif" {
                if depth == 0 {
                    arms.push(CondArm { line: cur_line, kind: cur_kind, body: stmts[arm_start..i].to_vec() });
                    return Ok((arms, i + 1));
                }
                depth -= 1;
            } else if depth == 0 && (d == ".elseif" || d == ".else") {
                if seen_else {
                    return Err(err(stmts[i].line, format!("{} after .else", d)));
                }
                arms.push(CondArm { line: cur_line, kind: cur_kind, body: stmts[arm_start..i].to_vec() });
                cur_line = stmts[i].line;
                if d == ".else" {
                    seen_else = true;
                    cur_kind = CondKind::Else;
                } else {
                    cur_kind = cond_kind(".elseif", &stmts[i].toks[1..]);
                }
                arm_start = i + 1;
            }
        }
        i += 1;
    }
    Err(err(open_line, format!("no .endif for {}", open_dir)))
}

/// The statements between stmts[from..] and the matching end directive; returns them and the
/// index after the end.
fn block_until(stmts: &[Stmt], from: usize, open: &str, close: &str) -> Result<(Vec<Stmt>, usize), String> {
    let mut depth = 1;
    let mut i = from;
    let opens: &[&str] = if close == ".endr" { &[".rept", ".irp", ".irpc"] } else { &[open] };
    while i < stmts.len() {
        if let Some(Tok::Ident(n)) = stmts[i].toks.first() {
            let n = n.to_ascii_lowercase();
            if opens.contains(&n.as_str()) {
                depth += 1;
            } else if n == close {
                depth -= 1;
                if depth == 0 {
                    return Ok((stmts[from..i].to_vec(), i + 1));
                }
            }
        }
        i += 1;
    }
    Err(format!("no {} for {}", close, open))
}

/// The parameters of a `.macro`, separated by commas or spaces: `name`, `name=default`,
/// `name:req`, `name:vararg` (the qualifier before the default).
fn macro_params(t: &[Tok]) -> Result<Vec<Param>, String> {
    let mut params: Vec<Param> = Vec::new();
    for mut p in split_commas(t) {
        while let [first, rest @ ..] = p {
            p = rest;
            let Tok::Ident(name) = first else { continue };
            if let Some(last) = params.last().filter(|l| l.vararg) {
                return Err(format!("macro parameter `{}` after the vararg `{}`", name, last.name));
            }
            let mut param = Param { name: name.clone(), default: Vec::new(), required: false, vararg: false };
            if let [Tok::Punct(b':'), rest @ ..] = p {
                match rest.first().and_then(Tok::ident) {
                    Some("req") => param.required = true,
                    Some("vararg") => param.vararg = true,
                    _ => return Err(format!("macro parameter `{}` needs `req` or `vararg` after the `:`", name)),
                }
                p = &rest[1..];
            }
            if let [Tok::Punct(b'='), default @ ..] = p {
                param.default = default.to_vec();
                p = &[];
            }
            params.push(param);
        }
    }
    Ok(params)
}

/// Binds a macro call's comma-separated arguments to `\param` keys (GNU as / LLVM macro
/// semantics): positional arguments first, in order, then `name=value` keyword arguments in any
/// order; an empty argument or an unbound parameter takes the default. The argument of a vararg
/// parameter runs to the end of the call.
fn bind_macro_args(m: &Macro, args: &[Tok]) -> Result<HashMap<String, Vec<Tok>>, String> {
    let mut vals: Vec<Option<&[Tok]>> = vec![None; m.params.len()];
    let mut positional = 0;
    let mut keyword = false;
    let mut next = 0;
    for arg in split_commas(args) {
        let rest = &args[next..];
        next += arg.len() + 1;
        // `name=value`; `name == value` is a comparison
        if let [Tok::Ident(name), Tok::Punct(b'='), value @ ..] = arg {
            if !value.first().is_some_and(|t| t.is(b'=')) {
                let k = m.params.iter().position(|p| p.name == *name)
                    .ok_or_else(|| format!("the macro has no parameter `{}`", name))?;
                let vararg = m.params[k].vararg;
                if vals[k].replace(if vararg { &rest[2..] } else { value }).is_some() {
                    return Err(format!("macro parameter `{}` given twice", name));
                }
                if vararg {
                    break;
                }
                keyword = true;
                continue;
            }
        }
        if keyword {
            return Err("a positional macro argument after a keyword argument".into());
        }
        match vals.get_mut(positional) {
            Some(v) if m.params[positional].vararg => {
                *v = Some(rest);
                break;
            }
            Some(v) => *v = Some(arg).filter(|a| !a.is_empty()),
            None if arg.is_empty() => {}
            None => return Err(format!("too many macro arguments (the macro takes {})", m.params.len())),
        }
        positional += 1;
    }
    m.params.iter().zip(vals).map(|(p, v)| {
        let v = match v {
            Some(v) if !v.is_empty() => v,
            _ if p.required && p.default.is_empty() => return Err(format!("no value for the required macro parameter `{}`", p.name)),
            _ => &p.default,
        };
        Ok((format!("\\{}", p.name), v.to_vec()))
    }).collect()
}

/// A macro or `.irp` body with its escapes replaced: `\param` by the bound tokens, `\@` by the
/// number of macro calls before this one, `\()` by nothing.
fn expand_macro(ctx: &Ctx, body: &[Stmt], bind: &HashMap<String, Vec<Tok>>) -> Result<Vec<Stmt>, String> {
    let mut out = Vec::new();
    for st in body {
        let mut toks = Vec::new();
        for t in &st.toks {
            match t {
                Tok::Ident(n) if n.contains('\\') => expand_word(ctx, n, bind, &mut toks)?,
                other => toks.push(other.clone()),
            }
        }
        out.push(Stmt { toks, line: st.line });
    }
    Ok(out)
}

/// Replaces the escapes of one word. What they stand for joins the text next to it, as in LLVM,
/// where the replacement is textual: `.L\name\()_end` with `copy` is the one name `.Lcopy_end`.
/// Names and numbers join (a number in decimal, however the argument wrote it); any other token,
/// such as a register operand, stays its own, as `{0}.4s` does outside a macro.
fn expand_word(ctx: &Ctx, word: &str, bind: &HashMap<String, Vec<Tok>>, out: &mut Vec<Tok>) -> Result<(), String> {
    // the text since the last token boundary, and the token it is when nothing joined that one
    let mut text = String::new();
    let mut whole: Option<Tok> = None;
    let flush = |text: &mut String, whole: &mut Option<Tok>, out: &mut Vec<Tok>| -> Result<(), String> {
        let text = std::mem::take(text);
        if let Some(t) = whole.take() {
            out.push(t);
        } else if !text.is_empty() {
            let lexer = Lexer { arch: ctx.arch, format: ctx.format, args: &[] };
            out.extend(lexer.lex(&[Piece::Text(text)])?.into_iter().flat_map(|st| st.toks));
        }
        Ok(())
    };
    let mut rest = word;
    while !rest.is_empty() {
        let n = escape_len(rest.as_bytes());
        if n == 0 {
            let (plain, tail) = rest.split_at(rest.find('\\').unwrap_or(rest.len()));
            text.push_str(plain);
            whole = None;
            rest = tail;
            continue;
        }
        let (escape, tail) = rest.split_at(n);
        rest = tail;
        match escape {
            "\\()" => {}
            "\\@" => {
                text.push_str(&ctx.macro_calls.to_string());
                whole = None;
            }
            _ => {
                let value = bind.get(escape).ok_or_else(|| format!("unknown macro parameter `{}`", escape))?;
                for (i, t) in value.iter().enumerate() {
                    if i > 0 {
                        flush(&mut text, &mut whole, out)?;
                    }
                    let spelled = match t {
                        Tok::Ident(s) => s.clone(),
                        Tok::Int(v) => v.to_string(),
                        Tok::LocalRef(n, forward) => format!("{}{}", n, if *forward { 'f' } else { 'b' }),
                        other => {
                            flush(&mut text, &mut whole, out)?;
                            out.push(other.clone());
                            continue;
                        }
                    };
                    whole = text.is_empty().then(|| t.clone());
                    text.push_str(&spelled);
                }
            }
        }
    }
    flush(&mut text, &mut whole, out)
}

/// Resolves label fixups within a section and returns what is left.
fn finish(mut ctx: Ctx, _enc: &dyn Encoder) -> Result<Assembled, AsmError> {
    let mut sections = std::mem::take(&mut ctx.sections);
    let mut left = Vec::new();
    for f in std::mem::take(&mut ctx.fixups) {
        let target = match &f.target {
            Value::Label(l, k) => match ctx.label_pos(l) {
                Some((s, o)) => Some((s, o as i64 + k)),
                None => {
                    // a named label the block does not define: a symbol from outside
                    match l {
                        LabelId::Named(n) if ctx.sets.contains_key(n) => None,
                        LabelId::Named(n) => {
                            left.push(Fixup { target: Value::Sym(SymRef::Name(n.clone()), *k), ..f });
                            continue;
                        }
                        LabelId::Local(n, _) => return Err(err(0, format!("directional label `{}f` has no definition after it", n))),
                        LabelId::At(..) => unreachable!(),
                    }
                }
            },
            _ => None,
        };
        match target {
            Some((s, off)) if s == f.section && is_pc_relative(f.kind) => {
                let pc = f.at as i64;
                let b = &mut sections[s as usize].bytes;
                patch(b, f.at as usize, f.kind, off, pc).map_err(|m| err(0, m))?;
            }
            Some((section, _)) if ctx.object => {
                let Value::Label(label, addend) = &f.target else { unreachable!() };
                let (_, offset) = ctx.label_pos(label).unwrap();
                left.push(Fixup { target: Value::Label(LabelId::At(section, offset), *addend), ..f });
            }
            _ => left.push(f),
        }
    }
    let globals = ctx.globals;
    let mut defs = Vec::new();
    for n in &ctx.defs_order {
        let &(s, o) = &ctx.labels[&LabelId::Named(n.clone())];
        defs.push(Def { name: n.clone(), section: s, offset: o, global: globals.contains(n) });
    }
    for g in &globals {
        if !ctx.labels.contains_key(&LabelId::Named(g.clone())) {
            return Err(err(0, format!("`.globl {}` names no label of the block", g)));
        }
    }
    if ctx.seh_open.is_some() {
        return Err(err(0, ".seh_proc without its .seh_endproc"));
    }
    let output = Output { sections, fixups: left, defs, seh: ctx.seh };
    ctx.cfi.finish(output)
}

pub fn is_pc_relative(k: FixKind) -> bool {
    matches!(k, FixKind::X64Rel32 { .. } | FixKind::X64Branch32 | FixKind::X64Rel8 | FixKind::A64Branch26 | FixKind::A64Branch19 | FixKind::A64Branch14 | FixKind::A64Adr21)
}

/// Writes the field of a pc-relative fixup whose target is `target` and whose instruction is at
/// `pc` (x64: the field's own position; the kind adds its size), both offsets of one section or
/// both absolute addresses; and absolute kinds with `target` the value.
pub fn patch(b: &mut [u8], at: usize, kind: FixKind, target: i64, pc: i64) -> Result<(), String> {
    let rd = |b: &[u8]| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    if at + kind_len(kind) > b.len() {
        return Err("fixup past the end of its section".to_string());
    }
    match kind {
        FixKind::X64Rel32 { .. } | FixKind::X64Branch32 => {
            let tail = if let FixKind::X64Rel32 { tail } = kind { tail } else { 0 };
            let d = target.wrapping_sub(pc).wrapping_sub(4 + tail as i64);
            if d < i32::MIN as i64 || d > i32::MAX as i64 {
                return Err("rel32 out of range".to_string());
            }
            b[at..at + 4].copy_from_slice(&(d as i32).to_le_bytes());
        }
        FixKind::X64Rel8 => {
            let d = target.wrapping_sub(pc).wrapping_sub(1);
            if !(-128..128).contains(&d) {
                return Err("short jump out of range".to_string());
            }
            b[at] = d as i8 as u8;
        }
        FixKind::Abs64 => b[at..at + 8].copy_from_slice(&(target as u64).to_le_bytes()),
        FixKind::Abs32 => {
            if target < i32::MIN as i64 || target > u32::MAX as i64 {
                return Err("value does not fit 32 bits".to_string());
            }
            b[at..at + 4].copy_from_slice(&(target as u32).to_le_bytes());
        }
        FixKind::A64Branch26 | FixKind::A64Branch19 | FixKind::A64Branch14 => {
            let d = target.wrapping_sub(pc);
            if d & 3 != 0 {
                return Err("branch target not 4-byte aligned".to_string());
            }
            let (bits, shift) = match kind {
                FixKind::A64Branch26 => (26, 0),
                FixKind::A64Branch19 => (19, 5),
                _ => (14, 5),
            };
            let w = d >> 2;
            if w < -(1 << (bits - 1)) || w >= 1 << (bits - 1) {
                return Err("branch target out of range".to_string());
            }
            let mask = ((1u32 << bits) - 1) << shift;
            let v = (rd(b) & !mask) | (((w as u32) << shift) & mask);
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        FixKind::A64Adr21 => {
            let d = target.wrapping_sub(pc);
            if !(-(1 << 20)..(1 << 20)).contains(&d) {
                return Err("adr target out of range".to_string());
            }
            let d = d as u32;
            let v = (rd(b) & !((3 << 29) | (0x7ffff << 5))) | ((d & 3) << 29) | (((d >> 2) & 0x7ffff) << 5);
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        FixKind::A64Page21 => {
            let d = (target & !0xfff).wrapping_sub(pc & !0xfff) >> 12;
            if !(-(1 << 20)..(1 << 20)).contains(&d) {
                return Err("adrp target out of range".to_string());
            }
            let d = d as u32;
            let v = (rd(b) & !((3 << 29) | (0x7ffff << 5))) | ((d & 3) << 29) | (((d >> 2) & 0x7ffff) << 5);
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        FixKind::A64Lo12 { scale } => {
            let lo = (target & 0xfff) as u32;
            if lo & ((1 << scale) - 1) != 0 {
                return Err("low 12 bits not aligned for the access size".to_string());
            }
            let v = (rd(b) & !(0xfff << 10)) | ((lo >> scale) << 10);
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    Ok(())
}

fn kind_len(k: FixKind) -> usize {
    match k {
        FixKind::X64Rel8 => 1,
        FixKind::Abs64 => 8,
        _ => 4,
    }
}

#[cfg(test)]
const TEST_ARCHES: &[TargetArch] = &[
    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
    TargetArch::X64,
    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    TargetArch::Arm64,
];

#[cfg(test)]
mod tests;
#[cfg(all(test, any(not(target_arch = "aarch64"), feature = "cross-backends")))]
mod tests_x64;
#[cfg(all(test, target_arch = "aarch64"))]
mod tests_arm64;
#[cfg(all(test, not(target_arch = "aarch64")))]
mod tests_dis_x64;
#[cfg(all(test, target_arch = "aarch64"))]
mod tests_dis_arm64;
