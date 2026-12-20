//! Script values: `invoke` arguments, `assert_return` result patterns and their matching.

use super::lexer::Sexpr;
use super::num;
use crate::{types::{Heap, Type}, Val, WasmStore};

/// A float result pattern: exact bits, or one of the two NaN classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FPat { Bits(u64), CanonicalNan, ArithmeticNan }

/// The reference kind a `ref.null` result names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NullKind { Func, Extern, Any, Other(String) }

/// One expected result of `assert_return`.
#[derive(Clone, Debug, PartialEq)]
pub enum Expect {
    I32(u32), I64(u64), F32(FPat), F64(FPat),
    V128([u8; 16]),
    F32x4([FPat; 4]),
    F64x2([FPat; 2]),
    RefNull(NullKind),
    /// `(ref.extern n)`; `None` matches any non-null externref.
    RefExtern(Option<u32>),
    /// `(ref.func)`: any non-null funcref.
    RefFunc,
    /// An internalized host reference, distinct from an external reference.
    RefHost(u32),
    /// An abstract reference pattern such as `ref.struct` or `ref.eq`.
    RefOther(String),
    Either(Vec<Expect>),
}

fn atoms(list: &[Sexpr]) -> Result<Vec<&str>, String> {
    list.iter().map(|s| s.word().ok_or_else(|| format!("unexpected token {}", s.describe()))).collect()
}

fn one<'s>(args: &[&'s str], what: &str) -> Result<&'s str, String> {
    match args { [a] => Ok(a), _ => Err(format!("{what} takes one literal")) }
}

fn float_pat(text: &str, f32: bool) -> Result<FPat, String> {
    match text {
        "nan:canonical" => Ok(FPat::CanonicalNan),
        "nan:arithmetic" => Ok(FPat::ArithmeticNan),
        _ => {
            let bits = if f32 { num::parse_f32(text).map(u64::from) } else { num::parse_f64(text) };
            bits.map(FPat::Bits).ok_or_else(|| format!("malformed float literal {text}"))
        }
    }
}

/// Parses an `invoke` argument.
pub fn parse_arg(s: &Sexpr) -> Result<Val, String> {
    argument(parse_value(s, false)?)
}

pub(super) fn typed_arg(s: &Sexpr, store: &mut WasmStore, func: usize, index: usize) -> Result<Val, String> {
    let arg = parse_value(s, false)?;
    let hierarchy = match &arg {
        Expect::RefNull(NullKind::Other(name)) => match name.as_str() {
            "any" | "eq" | "i31" | "struct" | "array" | "none" => Heap::Any,
            "exn" | "noexn" => Heap::Exn,
            _ => return Err(format!("unknown heap type {name}")),
        },
        Expect::RefHost(_) => Heap::Any,
        Expect::RefExtern(_) | Expect::RefNull(NullKind::Extern) => Heap::Extern,
        _ => return argument(arg),
    };
    let expected = store.wasm_body(func).and_then(|(owner, i, _)| {
        let m = &store.instances[owner].module;
        let Type::Ref { heap, .. } = *m.defined_signature(i).params.get(index)? else { return None };
        Some(heap.top(&m.types))
    }).unwrap_or(Heap::Extern);
    if hierarchy != expected { return Err("reference hierarchy mismatch".into()); }
    if let Expect::RefHost(n) = arg {
        return store.gc.internalize(n, store.limits).map_err(|e| e.to_string());
    }
    argument(arg)
}

fn argument(arg: Expect) -> Result<Val, String> {
    match arg {
        Expect::I32(v) => Ok(Val::I32(v as i32)),
        Expect::I64(v) => Ok(Val::I64(v as i64)),
        Expect::F32(FPat::Bits(b)) => Ok(Val::F32(f32::from_bits(b as u32))),
        Expect::F64(FPat::Bits(b)) => Ok(Val::F64(f64::from_bits(b))),
        Expect::V128(b) => Ok(Val::V128(b)),
        Expect::RefNull(NullKind::Func) => Ok(Val::FuncRef(None)),
        Expect::RefNull(NullKind::Extern | NullKind::Other(_)) => Ok(Val::ExternRef(None)),
        Expect::RefExtern(Some(n)) => Ok(Val::ExternRef(Some(n))),
        other => Err(format!("unsupported argument {other:?}")),
    }
}

/// Parses an `assert_return` result pattern.
pub fn parse_expect(s: &Sexpr) -> Result<Expect, String> { parse_value(s, true) }

fn parse_value(s: &Sexpr, pattern: bool) -> Result<Expect, String> {
    let Some(list) = s.list() else { return Err(format!("unexpected token {}", s.describe())) };
    let Some(head) = s.head() else { return Err("empty value".into()) };
    if head == "either" && pattern {
        return list[1..].iter().map(|x| parse_value(x, true)).collect::<Result<_, _>>().map(Expect::Either);
    }
    let args = atoms(&list[1..])?;
    let bad = |what: &str| format!("malformed {what} literal {}", args.join(" "));
    Ok(match head {
        "i32.const" => Expect::I32(num::parse_int(one(&args, head)?, 32).ok_or_else(|| bad(head))? as u32),
        "i64.const" => Expect::I64(num::parse_int(one(&args, head)?, 64).ok_or_else(|| bad(head))?),
        "f32.const" | "f64.const" => {
            let text = one(&args, head)?;
            let pat = float_pat(text, head == "f32.const")?;
            if !pattern && !matches!(pat, FPat::Bits(_)) {
                return Err(format!("NaN pattern {text} is not an argument"));
            }
            if head == "f32.const" { Expect::F32(pat) } else { Expect::F64(pat) }
        }
        "v128.const" => {
            let (&shape, lanes) = args.split_first().ok_or_else(|| bad(head))?;
            let (width, count, float) = num::shape(shape).ok_or_else(|| format!("unknown v128 shape {shape}"))?;
            if lanes.len() != count { return Err(format!("v128.const {shape} needs {count} lanes")); }
            let pats: Vec<FPat> = if float {
                lanes.iter().map(|l| float_pat(l, width == 4)).collect::<Result<_, _>>()?
            } else {
                lanes.iter().map(|l| num::parse_int(l, width as u32 * 8).map(FPat::Bits).ok_or_else(|| bad(head)))
                    .collect::<Result<_, _>>()?
            };
            let nan = pats.iter().any(|p| !matches!(p, FPat::Bits(_)));
            if nan && !pattern { return Err("NaN pattern is not an argument".into()); }
            match (nan, width) {
                (false, _) => {
                    let mut bytes = [0u8; 16];
                    for (i, p) in pats.iter().enumerate() {
                        if let FPat::Bits(b) = p { num::put_lane(&mut bytes, i, width, *b); }
                    }
                    Expect::V128(bytes)
                }
                (true, 4) => Expect::F32x4([pats[0], pats[1], pats[2], pats[3]]),
                (true, _) => Expect::F64x2([pats[0], pats[1]]),
            }
        }
        "ref.null" => Expect::RefNull(match args.as_slice() {
            [] => NullKind::Any,
            ["func" | "nofunc"] => NullKind::Func,
            ["extern" | "noextern"] => NullKind::Extern,
            [other] => NullKind::Other(other.to_string()),
            _ => return Err(bad(head)),
        }),
        "ref.host" => Expect::RefHost(num::parse_u32(one(&args, head)?).ok_or_else(|| bad(head))?),
        "ref.extern" => match args.as_slice() {
            [] if pattern => Expect::RefExtern(None),
            [n] => Expect::RefExtern(Some(num::parse_u32(n).ok_or_else(|| bad(head))?)),
            _ => return Err(bad(head)),
        },
        "ref.func" if pattern && args.is_empty() => Expect::RefFunc,
        "ref.struct" | "ref.array" | "ref.i31" | "ref.eq" | "ref.any" | "ref.exn" if pattern && args.is_empty() => {
            Expect::RefOther(head.to_string())
        }
        other => return Err(format!("unsupported value form ({other} ...)")),
    })
}

fn f32_matches(p: FPat, bits: u32) -> bool {
    match p {
        FPat::Bits(b) => u64::from(bits) == b,
        FPat::CanonicalNan => bits & 0x7fff_ffff == 0x7fc0_0000,
        FPat::ArithmeticNan => bits & 0x7fc0_0000 == 0x7fc0_0000,
    }
}

fn f64_matches(p: FPat, bits: u64) -> bool {
    match p {
        FPat::Bits(b) => bits == b,
        FPat::CanonicalNan => bits & 0x7fff_ffff_ffff_ffff == 0x7ff8_0000_0000_0000,
        FPat::ArithmeticNan => bits & 0x7ff8_0000_0000_0000 == 0x7ff8_0000_0000_0000,
    }
}

/// True when `actual` satisfies the pattern. Float results compare by bit pattern.
pub fn matches(expect: &Expect, actual: &Val) -> bool {
    matches_typed(expect, actual, None, None)
}

// Null has no payload. Its hierarchy is determined by the declared result type.
pub(super) fn matches_typed(expect: &Expect, actual: &Val, ty: Option<Type>, store: Option<&WasmStore>) -> bool {
    match (expect, actual) {
        (Expect::Either(options), v) => options.iter().any(|o| matches_typed(o, v, ty, store)),
        (Expect::I32(e), Val::I32(v)) => *v as u32 == *e,
        (Expect::I64(e), Val::I64(v)) => *v as u64 == *e,
        (Expect::F32(p), Val::F32(v)) => f32_matches(*p, v.to_bits()),
        (Expect::F64(p), Val::F64(v)) => f64_matches(*p, v.to_bits()),
        (Expect::V128(e), Val::V128(v)) => e == v,
        (Expect::F32x4(pats), Val::V128(v)) => pats.iter().enumerate()
            .all(|(i, p)| f32_matches(*p, u32::from_le_bytes(v[i * 4..i * 4 + 4].try_into().unwrap()))),
        (Expect::F64x2(pats), Val::V128(v)) => pats.iter().enumerate()
            .all(|(i, p)| f64_matches(*p, u64::from_le_bytes(v[i * 8..i * 8 + 8].try_into().unwrap()))),
        (Expect::RefNull(NullKind::Func), Val::FuncRef(None)) => true,
        (Expect::RefNull(NullKind::Extern), Val::ExternRef(None)) =>
            matches!(ty, None | Some(Type::Ref { heap: Heap::Extern | Heap::NoExtern, .. })),
        (Expect::RefNull(NullKind::Other(name)), Val::ExternRef(None)) => match ty {
            Some(Type::Ref { heap: Heap::Exn | Heap::NoExn, .. }) => matches!(name.as_str(), "exn" | "noexn"),
            Some(Type::Ref { heap: Heap::Any | Heap::Eq | Heap::I31 | Heap::Struct | Heap::Array | Heap::None | Heap::Index(_), .. }) =>
                matches!(name.as_str(), "any" | "eq" | "i31" | "struct" | "array" | "none"),
            _ => false,
        },
        (Expect::RefNull(NullKind::Any), Val::FuncRef(None) | Val::ExternRef(None)) => true,
        (Expect::RefExtern(n), Val::ExternRef(Some(v))) =>
            matches!(ty, None | Some(Type::Ref { heap: Heap::Extern, .. })) && n.is_none_or(|n| n == *v),
        (Expect::RefHost(n), Val::ExternRef(Some(id))) => store.and_then(|s| s.gc.host(*id)) == Some(*n),
        (Expect::RefOther(name), Val::ExternRef(Some(id))) => {
            if matches!(ty, Some(Type::Ref { heap: Heap::Extern, .. })) { return false; }
            let heap = match name.as_str() {
                "ref.any" => Heap::Any, "ref.eq" => Heap::Eq, "ref.i31" => Heap::I31,
                "ref.array" => Heap::Array, "ref.struct" => Heap::Struct, "ref.exn" => Heap::Exn,
                _ => return false,
            };
            store.is_some_and(|s| s.gc.matches(*id, &[], Type::Ref { nullable: false, heap }))
        }
        (Expect::RefFunc, Val::FuncRef(Some(_))) => true,
        _ => false,
    }
}

/// A compact rendering of an engine value for diagnostics.
pub fn show_val(v: &Val) -> String {
    match v {
        Val::I32(x) => format!("i32:{x}"),
        Val::I64(x) => format!("i64:{x}"),
        Val::F32(x) => format!("f32:{x}(0x{:08x})", x.to_bits()),
        Val::F64(x) => format!("f64:{x}(0x{:016x})", x.to_bits()),
        Val::V128(b) => {
            let lanes: Vec<String> = b.chunks(4).map(|c| format!("{:08x}", u32::from_le_bytes(c.try_into().unwrap()))).collect();
            format!("v128:i32x4[{}]", lanes.join(" "))
        }
        Val::FuncRef(r) => format!("funcref:{r:?}"),
        Val::ExternRef(r) => format!("externref:{r:?}"),
    }
}

pub fn show_expect(e: &Expect) -> String {
    match e {
        Expect::I32(x) => format!("i32:{}", *x as i32),
        Expect::I64(x) => format!("i64:{}", *x as i64),
        Expect::F32(FPat::Bits(b)) => format!("f32:{}(0x{b:08x})", f32::from_bits(*b as u32)),
        Expect::F64(FPat::Bits(b)) => format!("f64:{}(0x{b:016x})", f64::from_bits(*b)),
        Expect::V128(b) => show_val(&Val::V128(*b)),
        other => format!("{other:?}"),
    }
}
