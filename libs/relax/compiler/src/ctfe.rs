// ported from N:rustc_mir_build/src/builder/expr/as_rvalue.rs @8d1a764 (division/remainder checks)
//! Constant initializers as data. A const/static whose initializer is built from literals,
//! tuples, arrays, struct and enum constructors, references (promoted into data), other
//! constants, layout queries and calls of simple `const fn`s is evaluated here, on its type-checked body,
//! straight into the bytes of its layout -- no lowering, optimisation or code generation of
//! an initializer function that runs once. Lookup tables (unicode properties, OpenType
//! language tags) are the common case. Anything outside this subset returns None and the
//! initializer is compiled and run as before (jit.rs run_init), so the subset only decides
//! speed, never semantics. Pointers in the result address the unit's stable data, static
//! storage, or permanent function entries. Const fn locals may be updated, but references
//! to their storage and writes through references still require the JIT.

use crate::ast::{BinOp, ExprId, ExprKind, ItemKind, LitKind, Stmt, UnOp};
use crate::jit::Unit;
use crate::program::DefKind;
use crate::typeck::{Body, Coerce, Res};
use crate::types::{TyId, TyKind};

/// Steps (expressions evaluated) per initializer before giving up: tables are large but
/// straight-line; a runaway (deep recursion through const fns) falls back to the JIT.
const STEP_BUDGET: u32 = 4_000_000;
const CALL_DEPTH: u32 = 32;

thread_local! {
    /// the constants whose data this thread's nested evaluations are reading (const_data)
    static CONSTS_READING: std::cell::RefCell<Vec<(crate::program::DefId, Vec<TyId>)>> = Default::default();
    /// Most recent CTFE failure reason on this thread (for target-only AOT diagnostics).
    static LAST_REASON: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn last_failure() -> Option<String> {
    LAST_REASON.with(|r| r.borrow().clone())
}

enum Flow {
    Return(Vec<u8>),
    Break(Option<Vec<u8>>),
    Continue,
}

struct Ctx<'a> {
    u: &'a mut Unit,
    steps: u32,
    depth: u32,
    trace: bool,
    reason: Option<String>,
    flow: Option<Flow>,
}

pub(crate) fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_CTFE_TRACE").is_some())
}

/// Evaluates const/static `d` (instance `args`) into `buf` (its layout's size). Returns false
/// (nothing reliable written) when the initializer is outside the subset.
pub fn eval_into(u: &mut Unit, d: crate::program::DefId, args: &[TyId], buf: u64) -> bool {
    let Some(v) = eval_bytes(u, d, args) else {
        return false;
    };
    unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), buf as *mut u8, v.len()) };
    true
}

fn eval_bytes(u: &mut Unit, d: crate::program::DefId, args: &[TyId]) -> Option<Vec<u8>> {
    let options = &u.prog.session.clone().options;
    let _mem = crate::memstat::tag(crate::memstat::Tag::Ctfe);
    if off(options) || u.ptr_bytes() != 8 {
        return None;
    }
    let init = relax_types::const_eval::const_body(&u.prog, d)?;
    let t = u.tcx.tys.subst_erasing_regions(u.tcx.const_ty(&u.prog, d)?, args);
    let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
    let body = check_quiet(u, d, args)?;
    let epoch = Some(epoch);
    if let Some(f) = u.prog.exec_profile_file(body.file) { f.note(crate::exec_profile::CTFE); }
    let trace = trace_on() || u.aot_target;
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    let mut cx = Ctx { u, steps: 0, depth: 0, trace, reason: None, flow: None };
    let mut env: Vec<Option<Vec<u8>>> = Vec::new();
    let v = match cx.eval(&body, &mut env, init) {
        Some(v) => v,
        None => {
            if let Some(reason) = &cx.reason {
                LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
            }
            if trace_on() {
                eprintln!("ctfe: fallback {}: {}", cx.u.prog.def_path(d), cx.reason.as_deref().unwrap_or("unsupported initializer"));
            }
            if !cx.u.aot_target {
                crate::jit::ctfe_fallback_body(cx.u, epoch, body);
            }
            return None;
        }
    };
    let size = cx.size(t) as usize;
    if v.len() != size {
        let msg = format!("value size {}, layout size {}", v.len(), size);
        LAST_REASON.with(|r| *r.borrow_mut() = Some(msg.clone()));
        if trace_on() { eprintln!("ctfe: fallback {}: {msg}", cx.u.prog.def_path(d)); }
        if !cx.u.aot_target {
            crate::jit::ctfe_fallback_body(cx.u, epoch, body);
        }
        return None;
    }
    Some(v)
}

/// Evaluates the inline const block `bl` of the (instantiated) body `body` to the bytes of its
/// value of type `t`; None outside the subset (lowering then runs the block).
pub fn eval_const_block(u: &mut Unit, body: &Body, bl: crate::ast::BlockId, t: TyId) -> Option<Vec<u8>> {
    if off(&u.prog.session.clone().options) || u.ptr_bytes() != 8 {
        return None;
    }
    let trace = trace_on() || u.aot_target;
    let mut cx = Ctx { u, steps: 0, depth: 0, trace, reason: None, flow: None };
    let pos = cx.u.prog.files[body.file as usize].ast.block(bl).lo;
    if let Some(v) = cx.offset_of(body, pos, bl) {
        return (v.len() == cx.size(t) as usize).then_some(v);
    }
    let mut env: Vec<Option<Vec<u8>>> = Vec::new();
    let v = cx.block(body, &mut env, bl).or_else(|| {
        if let Some(reason) = &cx.reason {
            LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
        }
        None
    })?;
    (v.len() == cx.size(t) as usize).then_some(v)
}

/// Evaluates a `const fn` call directly via pure CTFE (used for `global_asm!` `const` operands).
pub(crate) fn eval_const_fn_call(
    u: &mut Unit,
    d: crate::program::DefId,
    gargs: Vec<TyId>,
    args: Vec<Vec<u8>>,
    ret: TyId,
) -> Option<Vec<u8>> {
    let trace = trace_on() || u.aot_target;
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    let mut cx = Ctx { u, steps: 0, depth: 0, trace, reason: None, flow: None };
    let r = cx.call_const_fn(d, gargs, args, ret);
    if r.is_none() {
        if let Some(reason) = &cx.reason {
            LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
        }
    }
    r
}

/// Builds the byte representation of a fieldless struct or enum variant (for `global_asm!` operands).
pub(crate) fn eval_unit_adt(u: &mut Unit, ty: TyId, vi: u32) -> Option<Vec<u8>> {
    let mut cx = Ctx { u, steps: 0, depth: 0, trace: false, reason: None, flow: None };
    cx.build_adt(ty, vi, Vec::new())
}

/// Is `pos` of file `file` in an `offset_of!` expansion? Its inline const is answered from the
/// layout (Ctx::offset_of), in a const and in a fn body alike.
pub(crate) fn in_offset_of(prog: &crate::program::Program, file: u32, pos: u32) -> bool {
    let file = &prog.files[file as usize];
    let expansions = file.part_at(pos).map_or(&file.exp_map, |p| &p.exp_map);
    let Some((_, (_, end, call))) = crate::origin_table::OSegRef::from(expansions).floor(pos) else { return false };
    if pos >= end { return false; }
    let invocation = file.bytes(call, u32::MAX);
    let Some(bang) = invocation.iter().position(|c| *c == b'!') else { return false };
    std::str::from_utf8(&invocation[..bang]).ok().and_then(|s| s.rsplit("::").next()).is_some_and(|s| s.trim() == "offset_of")
}

/// An already validated promoted rvalue. Reification uses fn_pointer's permanent JIT entries.
pub fn eval_promoted(u: &mut Unit, body: &Body, e: ExprId, t: TyId) -> Option<Vec<u8>> {
    if off(&u.prog.session.clone().options) || u.ptr_bytes() != 8 { return None; }
    let trace = trace_on() || u.aot_target;
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    let mut cx = Ctx { u, steps: 0, depth: 0, trace, reason: None, flow: None };
    let v = match cx.eval(body, &mut Vec::new(), e) {
        Some(v) => v,
        None => {
            if let Some(reason) = &cx.reason {
                LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
            }
            return None;
        }
    };
    (v.len() == cx.size(t) as usize).then_some(v)
}

/// A successful N01 body is complete: constant queries resolve synchronously or unwind.
fn check_quiet(u: &mut Unit, d: crate::program::DefId, args: &[TyId]) -> Option<std::sync::Arc<Body>> {
    let _o = crate::clock::origin("ctfe");
    let b = std::sync::Arc::new(crate::typeck::instantiate_body(
        &crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()),
        &u.prog, &u.tcx, d, args));
    if !b.errors.is_empty() || !b.deferred_misses.is_empty() { return None; }
    Some(b)
}

/// RELAX_CTFE=check: evaluate here AND compile and run the initializer, compare the two values
/// by type (pointers by what they point to, padding ignored); a difference is reported.
pub fn check_mode(options: &crate::options::Options) -> bool {
    options.ctfe == crate::options::Ctfe::Check
}

/// Do the values at `a` and `b` of type `t` mean the same? (for check_mode)
pub fn same_value(u: &mut Unit, t: TyId, a: u64, b: u64, depth: u32) -> bool {
    if depth > 16 {
        return true;
    }
    // N:rustc_ty_utils/src/layout.rs:63-75: the inspected type is the
    // normalized layout type, not the unevaluated array-length alias.
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    let bytes = |p: u64, n: usize| unsafe { std::slice::from_raw_parts(p as *const u8, n) };
    let rd = |p: u64| unsafe { (p as *const u64).read_unaligned() };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Ptr(..) => {
            let size = l.size as usize;
            bytes(a, size) == bytes(b, size)
                || (matches!(size, 8 | 16)
                    && (size == 8 || rd(a + 8) == rd(b + 8))
                    && same_target(u, rd(a), rd(b), depth))
        }
        TyKind::Ref(_, inner, _) => {
            let (pa, pb) = (rd(a), rd(b));
            match u.tcx.tys.kind(inner).clone() {
                TyKind::Str => {
                    let (na, nb) = (rd(a + 8), rd(b + 8));
                    na == nb && (na == 0 || bytes(pa, na as usize) == bytes(pb, nb as usize))
                }
                TyKind::Slice(et) => {
                    let (na, nb) = (rd(a + 8), rd(b + 8));
                    if na != nb {
                        return false;
                    }
                    let es = u.layout_of(et).size as u64;
                    (0..na).all(|i| same_value(u, et, pa + i * es, pb + i * es, depth + 1))
                }
                TyKind::Dyn(..) => pa == pb && rd(a + 8) == rd(b + 8),
                _ => {
                    if pa == 0 || pb == 0 || u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &mut u.tcx, inner) {
                        return pa == pb;
                    }
                    pa == pb || same_value(u, inner, pa, pb, depth + 1)
                }
            }
        }
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let es = u.layout_of(et).size as u64;
            (0..n.min(1 << 24)).all(|i| same_value(u, et, a + i * es, b + i * es, depth + 1))
        }
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).to_vec().into_iter().enumerate().all(|(i, ft)| {
            let off = l.fields.get(i).copied().unwrap_or(0) as u64;
            same_value(u, ft, a + off, b + off, depth + 1)
        }),
        TyKind::Adt(d, args, _) => {
            let adt = match u.tcx.adts.get(&d).cloned() {
                Some(x) => x,
                None => return bytes(a, l.size as usize) == bytes(b, l.size as usize),
            };
            if adt.is_union {
                return bytes(a, l.size as usize) == bytes(b, l.size as usize);
            }
            let vi = if adt.is_enum {
                // same tag bytes, then that variant's fields
                if let Some((toff, relax_backend::rir::Mem::Int(n, _))) = l.tag {
                    if bytes(a + toff as u64, n as usize) != bytes(b + toff as u64, n as usize) {
                        return false;
                    }
                    let mut raw = [0u8; 16];
                    raw[..n as usize].copy_from_slice(bytes(a + toff as u64, n as usize));
                    let Some(disc) = crate::lower::decode_tag_const(u, i128::from_le_bytes(raw), &l, &adt) else { return false; };
                    match adt.discriminants(&u.tcx, &u.prog).iter().position(|(_, v)| v.signed_value() == disc) {
                        Some(v) => v,
                        None => return true,
                    }
                } else {
                    0
                }
            } else {
                0
            };
            let fields = match adt.variants.get(vi) {
                Some(v) => v.fields.clone(),
                None => return true,
            };
            for fi in 0..fields.len() {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
                let off = if adt.is_enum { l.variant_fields.get(vi).and_then(|v| v.get(fi)).copied() } else { l.fields.get(fi).copied() };
                let off = match off {
                    Some(o) => o as u64,
                    None => continue,
                };
                if !same_value(u, ft, a + off, b + off, depth + 1) {
                    return false;
                }
            }
            true
        }
        _ => bytes(a, l.size as usize) == bytes(b, l.size as usize),
    }
}

/// Two raw pointers to the same value in different data objects (check_mode): CTFE and the code
/// give io::Error's bit-packed Repr separate copies of the same SimpleMessage. The same offset in
/// objects of one length keeps the pointer's tag bits; the objects' contents then compare as values.
/// A raw pointer can dangle (MAP_FAILED, null, a function address): only data objects are read.
fn same_target(u: &mut Unit, pa: u64, pb: u64, depth: u32) -> bool {
    use crate::syms::DataKind::Typed;
    let Some((sa, la, _, _)) = u.syms.object_of(pa) else { return false };
    let Some((sb, lb, _, _)) = u.syms.object_of(pb) else { return false };
    if pa - sa != pb - sb || la != lb {
        return false;
    }
    if depth > 16 {
        return true;
    }
    if let (Typed(ta), Typed(tb)) = (u.syms.kind_at(sa), u.syms.kind_at(sb)) {
        if ta == tb {
            return u.layout_of(ta).size as u64 <= la && same_value(u, ta, sa, sb, depth + 1);
        }
    }
    let bytes = |start: u64| unsafe { std::slice::from_raw_parts(start as *const u8, la as usize) };
    let (a, b) = (bytes(sa), bytes(sb));
    if sa % 8 != sb % 8 {
        return a == b;
    }
    let prefix = a.as_ptr().align_offset(8).min(a.len());
    let (words_a, tail_a) = a[prefix..].as_chunks::<8>();
    let (words_b, tail_b) = b[prefix..].as_chunks::<8>();
    a[..prefix] == b[..prefix] && tail_a == tail_b && words_a.iter().zip(words_b).all(|(wa, wb)| {
        wa == wb || same_target(u, u64::from_ne_bytes(*wa), u64::from_ne_bytes(*wb), depth + 1)
    })
}

const MASK_ARRAY_CAP: usize = 1 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_undefined_array_beyond_cutoff_preserves_tail_element() {
        isolated_test!(zero_undefined_array_beyond_cutoff_preserves_tail_element);
        const TAIL: usize = 1 << 20;
        let (mut u, _) = crate::jit::tests::unit_of("array_mask", r#"
            #![no_std]
            #[repr(C)] pub struct Pair { a: u8, b: u32 }
            #[repr(u8)] pub enum OptU8 { None, Some(u8) }
            pub type ArrU8 = [u8; 1048577];
            pub type ArrPair = [Pair; 1048577];
            pub type ArrOptU8Over = [OptU8; 1048577];
            pub type ArrOptU8Small = [OptU8; 2];
        "#, &[], false);
        let mut zero = |name: &str, bytes: &mut [u8]| {
            let d = crate::program::DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
            let t = u.tcx.type_of(&u.prog, d).unwrap();
            assert_eq!(u.layout_of(t).size as usize, bytes.len(), "{name} layout");
            zero_undefined(&mut u, t, bytes.as_mut_ptr() as u64);
        };
        let mut bytes = vec![0; TAIL + 1];
        bytes[TAIL] = 0x5a;
        zero("ArrU8", &mut bytes);
        assert_eq!(bytes[TAIL], 0x5a, "scalar tail");

        let mut pairs = vec![0xaa; (TAIL + 1) * 8];
        for i in [0, TAIL * 8] {
            pairs[i] = 7;
            pairs[i + 4..i + 8].copy_from_slice(&42u32.to_ne_bytes());
        }
        zero("ArrPair", &mut pairs);
        for i in [0, TAIL * 8] {
            assert_eq!(&pairs[i..i + 4], &[7, 0, 0, 0], "field a and padding at {i}");
            assert_eq!(&pairs[i + 4..i + 8], &42u32.to_ne_bytes(), "field b at {i}");
        }
        let mut enums = vec![0; (TAIL + 1) * 2];
        enums[TAIL * 2..].copy_from_slice(&[1, 0x7b]);
        zero("ArrOptU8Over", &mut enums);
        assert_eq!(&enums[TAIL * 2..], &[1, 0x7b], "active tail payload");
        let mut small = [0, 0xaa, 1, 0x7b];
        zero("ArrOptU8Small", &mut small);
        assert_eq!(small, [0, 0, 1, 0x7b], "mask follows each active variant");
    }
}

fn is_std_once_lock_def(u: &Unit, d: crate::program::DefId) -> bool {
    use crate::lang_items::LangItem;
    let def = u.prog.def(d);
    let krate = &u.prog.crates[def.krate as usize];
    if u.prog.syms.str(def.name) != "OnceLock" || u.prog.syms.str(krate.name) != "std" {
        return false;
    }
    if u.prog.def_path(d) != "std::sync::once::OnceLock" {
        return false;
    }
    let Some(adt) = u.tcx.adts.get(&d) else { return false };
    if adt.is_enum || adt.is_union { return false; }
    let [v] = adt.variants.as_ref() else { return false };
    let [f0, f1, f2] = v.fields.as_ref() else { return false };
    let f0_ok = matches!(u.tcx.tys.kind(f0.ty), TyKind::Adt(o, o_args, _)
        if o_args.is_empty() && u.prog.def(*o).krate == def.krate && u.prog.def_path(*o) == "std::sync::once::Once");
    let f1_ok = matches!(u.tcx.tys.kind(f1.ty), TyKind::Adt(uc, uc_args, _)
        if u.tcx.lang_items.get(LangItem::UnsafeCell) == Some(*uc)
            && matches!(u.tcx.tys.list(*uc_args), [mu_ty]
                if matches!(u.tcx.tys.kind(*mu_ty), TyKind::Adt(mu, mu_args, _)
                    if u.tcx.lang_items.get(LangItem::MaybeUninit) == Some(*mu)
                        && u.tcx.tys.list(*mu_args).len() == 1)));
    let f2_ok = matches!(u.tcx.tys.kind(f2.ty), TyKind::Adt(pd, _, _)
        if u.tcx.lang_items.get(LangItem::PhantomData) == Some(*pd));
    if !(f0_ok && f1_ok && f2_ok) { return false; }
    let std_dir = format!("{}/", crate::vfs::canonical(&crate::std_dir()).trim_end_matches('/'));
    crate::vfs::canonical(krate.root_path()).starts_with(&std_dir)
}

/// An incomplete OnceLock has never published a value.
fn is_incomplete_once_lock(u: &Unit, d: crate::program::DefId, l: &crate::layout::Layout, a: u64) -> bool {
    if !is_std_once_lock_def(u, d) { return false; }
    let Some(&once_off) = l.fields.first() else { return false };
    let once_size = if u.web_target { 1usize } else { 4usize };
    if once_off as usize + once_size > l.size as usize { return false; }
    let p = (a + once_off as u64) as *const u8;
    let state = unsafe { if once_size == 1 { *p as u32 } else { (p as *const u32).read_unaligned() } };
    state == 3 // INCOMPLETE in std/std/sync/once.rs
}

/// Whether the mask reads a tag or OnceLock state from this particular element.
fn mask_is_value_dependent(u: &Unit, t: TyId, depth: u32) -> bool {
    if depth > 16 { return true; }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let Ok(t) = u.tcx.try_normalize_erasing_regions(&u.prog, env, t) else { return true };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).iter().any(|&x| mask_is_value_dependent(u, x, depth + 1)),
        TyKind::Array(e, _) => mask_is_value_dependent(u, e, depth + 1),
        TyKind::Adt(d, args, _) => match u.tcx.adts.get(&d) {
            Some(a) if a.is_union => false,
            Some(a) if a.is_enum => true,
            Some(_) if is_std_once_lock_def(u, d) => true,
            Some(a) => a.variants.first().is_some_and(|v| {
                (0..v.fields.len()).any(|fi| {
                    let ft = u.tcx.field_ty(&u.prog, env, d, 0, fi as u32, u.tcx.tys.list(args));
                    mask_is_value_dependent(u, ft, depth + 1)
                })
            }),
            None => false,
        },
        _ => false,
    }
}

/// Marks the bytes a value of type `t` at `a` defines (mask[off..] = 1): scalars and pointers
/// whole, struct/tuple/array fields, an enum's tag and its ACTIVE variant's fields; padding and
/// inactive-variant bytes stay 0. Unions and unknown types count as fully defined.
pub fn defined_mask(u: &mut Unit, t: TyId, a: u64, mask: &mut [u8], off: usize, depth: u32) {
    // N:rustc_ty_utils/src/layout.rs:63-75, as in same_value above.
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    let size = l.size as usize;
    let all = |mask: &mut [u8]| {
        for b in mask.iter_mut().skip(off).take(size) {
            *b = 1;
        }
    };
    if depth > 32 {
        return all(mask);
    }
    let bytes = |p: u64, n: usize| unsafe { std::slice::from_raw_parts(p as *const u8, n) };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let es = u.layout_of(et).size as usize;
            let avail = mask.len().saturating_sub(off);
            if n == 0 || es == 0 || avail == 0 { return; }
            let Some((n, raw_total)) = usize::try_from(n).ok().and_then(|n| Some((n, n.checked_mul(es)?))) else {
                return all(mask);
            };
            let total = raw_total.min(avail);
            if !mask_is_value_dependent(u, et, 0) {
                defined_mask(u, et, a, mask, off, depth + 1);
                if total <= es { return; }
                if mask[off..off + es].iter().all(|&b| b == 1) {
                    mask[off..off + total].fill(1);
                    return;
                }
                let mut filled = es;
                while filled < total {
                    let take = filled.min(total - filled);
                    mask.copy_within(off..off + take, off + filled);
                    filled += take;
                }
                return;
            }
            if n > MASK_ARRAY_CAP {
                mask[off..off + total].fill(1);
                return;
            }
            for i in 0..n {
                let Some(elem_off) = off.checked_add(i * es) else { break };
                if elem_off >= mask.len() { break; }
                defined_mask(u, et, a + (i * es) as u64, mask, elem_off, depth + 1);
            }
        }
        TyKind::Tuple(ts) => {
            for (i, ft) in u.tcx.tys.list(ts).to_vec().into_iter().enumerate() {
                let fo = l.fields.get(i).copied().unwrap_or(0) as usize;
                defined_mask(u, ft, a + fo as u64, mask, off + fo, depth + 1);
            }
        }
        TyKind::Adt(d, args, _) => {
            let adt = match u.tcx.adts.get(&d).cloned() {
                Some(x) if !x.is_union => x,
                _ => return all(mask),
            };
            let vi = if adt.is_enum {
                match l.tag {
                    Some((toff, relax_backend::rir::Mem::Int(n, _))) => {
                        for b in mask.iter_mut().skip(off + toff as usize).take(n as usize) {
                            *b = 1;
                        }
                        let mut raw = [0u8; 16];
                        raw[..n as usize].copy_from_slice(bytes(a + toff as u64, n as usize));
                        let Some(disc) = crate::lower::decode_tag_const(u, i128::from_le_bytes(raw), &l, &adt) else { return all(mask); };
                        match adt.discriminants(&u.tcx, &u.prog).iter().position(|(_, v)| v.signed_value() == disc) {
                            Some(v) => v,
                            None => return all(mask),
                        }
                    }
                    None => 0,
                    _ => return all(mask),
                }
            } else {
                0
            };
            let fields = match adt.variants.get(vi) {
                Some(v) => v.fields.clone(),
                None => return all(mask),
            };
            let count = if !adt.is_enum && is_incomplete_once_lock(u, d, &l, a) { 1 } else { fields.len() };
            for fi in 0..count {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
                let fo = if adt.is_enum { l.variant_fields.get(vi).and_then(|v| v.get(fi)).copied() } else { l.fields.get(fi).copied() };
                if let Some(fo) = fo {
                    defined_mask(u, ft, a + fo as u64, mask, off + fo as usize, depth + 1);
                }
            }
        }
        _ => all(mask),
    }
}

/// rustc_const_eval interpret/validity.rs, the scalar part: a constant's final value holds only
/// valid bools and chars (arrays, tuples and structs are walked). The message on the first invalid one.
pub fn invalid_scalar(u: &mut Unit, t: TyId, a: u64, depth: u32) -> Option<String> {
    if depth > 16 { return None; }
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    match u.tcx.tys.kind(t).clone() {
        TyKind::Bool => {
            let v = unsafe { *(a as *const u8) };
            (v > 1).then(|| format!("constructing invalid value of type bool: encountered {:#04x}, but expected a boolean", v))
        }
        TyKind::Char => {
            let v = unsafe { (a as *const u32).read_unaligned() };
            (char::from_u32(v).is_none()).then(|| format!("constructing invalid value of type char: encountered {:#x}, but expected a valid unicode scalar value (in `0..=0x10FFFF` but not in `0xD800..=0xDFFF`)", v))
        }
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys)?;
            let es = u.layout_of(et).size as u64;
            for i in 0..n.min(1 << 16) {
                if let Some(m) = invalid_scalar(u, et, a + i * es, depth + 1) { return Some(m); }
            }
            None
        }
        TyKind::Tuple(ts) => {
            for (i, ft) in u.tcx.tys.list(ts).to_vec().into_iter().enumerate() {
                let fo = l.fields.get(i).copied().unwrap_or(0) as u64;
                if let Some(m) = invalid_scalar(u, ft, a + fo, depth + 1) { return Some(m); }
            }
            None
        }
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d).cloned()?;
            if adt.is_enum || adt.is_union { return None; }
            for fi in 0..adt.variants[0].fields.len() {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, 0, fi as u32, u.tcx.tys.list(args));
                let fo = l.fields.get(fi).copied()? as u64;
                if let Some(m) = invalid_scalar(u, ft, a + fo, depth + 1) { return Some(m); }
            }
            None
        }
        _ => None,
    }
}

/// Zeroes the bytes of the value of type `t` at `a` that the value does not define (padding,
/// inactive enum payloads), as rustc's constant allocations are emitted: a constant's bytes are
/// then the same whichever way its initializer ran (evaluated here or compiled and run, whose
/// copies carry whatever the stack held) -- the disk cache keys data objects by their bytes.
pub fn zero_undefined(u: &mut Unit, t: TyId, a: u64) {
    let size = u.layout_of(t).size as usize;
    if size == 0 {
        return;
    }
    let mut mask = vec![0u8; size];
    defined_mask(u, t, a, &mut mask, 0, 0);
    let p = a as *mut u8;
    for (i, m) in mask.iter().enumerate() {
        if *m == 0 {
            unsafe { *p.add(i) = 0 };
        }
    }
}

/// RELAX_CTFE=0: every initializer is compiled and run (the reference behaviour).
/// (The evaluator models 8-byte pointer and usize words: a wasm32 program's initializers run as
/// code, web32.rs, whatever the option says.)
fn off(options: &crate::options::Options) -> bool {
    options.ctfe == crate::options::Ctfe::Off
}

fn put(v: &mut [u8], off: usize, src: &[u8]) -> Option<()> {
    v.get_mut(off..off + src.len())?.copy_from_slice(src);
    Some(())
}

fn rd_u64(v: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(v.get(off..off + 8)?.try_into().ok()?))
}

impl<'a> Ctx<'a> {
    fn kind(&self, t: TyId) -> TyKind {
        self.u.tcx.tys.kind(t).clone()
    }
    fn layout(&mut self, t: TyId) -> &'static crate::layout::Layout {
        let u = &mut *self.u;
        u.layout_of(t)
    }
    fn size(&mut self, t: TyId) -> u32 {
        self.layout(t).size
    }
    /// Integer width and signedness of a primitive (bool 1 unsigned, char 4 unsigned)
    fn int_of(&self, t: TyId) -> Option<(usize, bool)> {
        match self.u.tcx.tys.kind(t) {
            TyKind::Int(p) => {
                let (b, s) = self.u.tcx.tys.int_info(*p);
                Some((b as usize, s))
            }
            TyKind::Bool => Some((1, false)),
            TyKind::Char => Some((4, false)),
            _ => None,
        }
    }

    /// The value of `e` after the coercion recorded on it.
    fn eval(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, e: ExprId) -> Option<Vec<u8>> {
        let result = self.eval_coerced(b, env, e);
        if result.is_none() && self.flow.is_none() && self.trace && self.reason.is_none() {
            let file = &self.u.prog.files[b.file as usize];
            let ex = file.ast.expr(e);
            let source: String = String::from_utf8_lossy(file.bytes(ex.lo, file.ast.expr_hi(e))).chars().take(200).collect();
            let call = match ex.kind() {
                ExprKind::Call(f, _) => match self.kind(b.ty(f)) {
                    TyKind::FnDef(d, _, _) => Some(d),
                    _ => None,
                },
                ExprKind::MethodCall { .. } => b.methods.get(&e.0).map(|m| m.def),
                _ => None,
            };
            self.reason = Some(format!("{}: {:?}, call {:?}, coercion {:?}, source {:?}", self.u.prog.def_path(b.def), ex.kind(), call.map(|d| self.u.prog.def_path(d)), b.coerce(e.0), source));
        }
        result
    }

    fn eval_coerced(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, e: ExprId) -> Option<Vec<u8>> {
        self.steps += 1;
        if self.steps > STEP_BUDGET {
            if self.trace { self.reason = Some("expression step budget exhausted".into()); }
            return None;
        }
        let v = self.eval_raw(b, env, e)?;
        match b.coerce(e.0) {
            None | Some(Coerce::MutToConst | Coerce::UnsafeFn | Coerce::RefToRaw(_)) => Some(v),
            Some(Coerce::ReifyFn) => self.fn_pointer(b.ty(e)),
            Some(Coerce::ClosureFn) => {
                // the closure's FnOnce instance, as lowering reifies it (lower.rs Coerce::ClosureFn,
                // rustc_codegen_ssa/src/mir/rvalue.rs:536-550): its body takes the environment first
                let instance = crate::instance::Instance::resolve_closure(&self.u.tcx, &self.u.prog, b.ty(e), relax_types::upvar::ClosureKind::FnOnce);
                let id = self.u.instance_fn_id(instance);
                Some(self.u.entry(id).to_le_bytes().to_vec())
            }
            Some(Coerce::Unsize) => {
                // &[T; N] -> &[T]: the thin pointer gets N
                let n = match self.kind(b.ty(e)) {
                    TyKind::Ref(_, a, _) | TyKind::Ptr(_, a) => match self.kind(a) {
                        TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => n.try_to_target_usize(&self.u.tcx.tys).unwrap(),
                        _ => return None,
                    },
                    _ => return None,
                };
                if v.len() != 8 {
                    return None;
                }
                let mut f = v;
                f.extend_from_slice(&n.to_le_bytes());
                Some(f)
            }
            Some(_) => None,
        }
    }

    fn eval_raw(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, e: ExprId) -> Option<Vec<u8>> {
        let t = b.ty(e);
        let file = b.file as usize;
        let kind = self.u.prog.files[file].ast.expr(e).kind();
        match kind {
            ExprKind::Closure(_) => match self.kind(t) {
                TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: captures, .. }) if matches!(self.kind(captures), TyKind::Tuple(ref ts) if ts.is_empty()) => Some(Vec::new()),
                _ => None,
            },
            ExprKind::Paren(x) => self.eval(b, env, x),
            ExprKind::Lit(k) => self.lit(b, e, k, t),
            ExprKind::Unary(op, x) => {
                if b.binops.contains_key(&e.0) || b.methods.contains_key(&e.0) {
                    return None;
                }
                // Rust permits the minimum signed value as a negated literal, although
                // its positive magnitude does not fit the signed type.
                if op == UnOp::Neg {
                    if let Some((n, true)) = self.int_of(t) {
                        let literal = crate::lit::strip_paren(&self.u.prog.files[file].ast, x);
                        if matches!(self.u.prog.files[file].ast.expr(literal).kind(), ExprKind::Lit(LitKind::Int)) {
                            let (lo, hi) = self.u.prog.files[file].ast.expr_span(literal);
                            let text = std::str::from_utf8(self.u.prog.files[file].bytes(lo, hi)).ok()?;
                            let magnitude = crate::const_fold::parse_int_lit(text)?;
                            if magnitude > 1u128 << (n * 8 - 1) { return None; }
                            return Some(store_int(magnitude.wrapping_neg() as i128, n));
                        }
                    }
                }
                let v = self.eval(b, env, x)?;
                match op {
                    UnOp::Neg => match self.kind(t) {
                        TyKind::Int(_) => {
                            let (n, s) = self.int_of(t)?;
                            let x = load_int(&v, n, s);
                            let r = if s { (x as i128).checked_neg()? } else { return None };
                            if !fits(r, n, s) {
                                return None;
                            }
                            Some(store_int(r, n))
                        }
                        TyKind::Float(p) => {
                            if p == crate::program::Prim::F32 {
                                let x = f32::from_bits(u32::from_le_bytes(v.get(..4)?.try_into().ok()?));
                                Some((-x).to_bits().to_le_bytes().to_vec())
                            } else {
                                let x = f64::from_bits(u64::from_le_bytes(v.get(..8)?.try_into().ok()?));
                                Some((-x).to_bits().to_le_bytes().to_vec())
                            }
                        }
                        _ => None,
                    },
                    UnOp::Not => match self.kind(t) {
                        TyKind::Bool => Some(vec![(v.first()? ^ 1) & 1]),
                        TyKind::Int(_) => Some(v.iter().map(|x| !x).collect()),
                        _ => None,
                    },
                    UnOp::Deref => {
                        if !matches!(self.kind(b.ty(x)), TyKind::Ref(..)) { return None; }
                        // `*r` of a reference into data: the pointee's bytes
                        let n = self.size(t) as usize;
                        let p = rd_u64(&v, 0)?;
                        if p == 0 {
                            return None;
                        }
                        let mut out = vec![0u8; n];
                        unsafe { std::ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), n) };
                        Some(out)
                    }
                }
            }
            ExprKind::Binary(op, x, y) => {
                if b.binops.contains_key(&e.0) {
                    return None;
                }
                self.binary(b, env, op, x, y)
            }
            ExprKind::Assign(x, y) | ExprKind::AssignOp(_, x, y) => {
                // Assignment (and primitive compound assignment) evaluates the RHS first.
                // Only local places: no writes through references or into statics.
                let mut v = self.eval(b, env, y)?;
                let (li, off) = self.local_place(b, env, x)?;
                let xt = b.ty(x);
                let size = self.size(xt) as usize;
                if self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt) { return None; }
                if let ExprKind::AssignOp(op, _, _) = kind {
                    if b.binops.contains_key(&e.0) { return None; }
                    // A generic body's overloaded compound assignment retains its
                    // evaluation order after monomorphization. Leave it to lowering.
                    if !b.args.is_empty() { return None; }
                    let lhs = env.get(li)?.as_ref()?.get(off..off + size)?.to_vec();
                    v = self.binary_values(op, &lhs, xt, &v, b.ty(y))?;
                }
                if v.len() != size { return None; }
                if env.len() <= li { env.resize(li + 1, None); }
                if off == 0 && size == self.size(b.locals.get(li)?.ty) as usize {
                    env[li] = Some(v);
                } else {
                    put(env[li].as_mut()?, off, &v)?;
                }
                Some(Vec::new())
            }
            ExprKind::Cast(x, _) => {
                if let Some(v) = self.variant_cast(b, x, t) {
                    return v;
                }
                let v = self.eval(b, env, x)?;
                self.cast(&v, b.ty(x), t)
            }
            ExprKind::Tuple(xs) => {
                let l = self.layout(t);
                let mut out = vec![0u8; l.size as usize];
                for (i, x) in self.u.prog.files[file].ast.list(xs).to_vec().iter().enumerate() {
                    let v = self.eval(b, env, *x)?;
                    put(&mut out, *l.fields.get(i)? as usize, &v)?;
                }
                Some(out)
            }
            ExprKind::Array(xs) => {
                let (et, n) = match self.kind(t) {
                    TyKind::Array(et, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => (et, n.try_to_target_usize(&self.u.tcx.tys).unwrap()),
                    _ => return None,
                };
                if n as usize != xs.len() {
                    return None;
                }
                let es = self.size(et) as usize;
                let mut out = Vec::with_capacity(es * xs.len());
                for x in &self.u.prog.files[file].ast.list(xs).to_vec() {
                    let v = self.eval(b, env, *x)?;
                    if v.len() != es {
                        return None;
                    }
                    out.extend_from_slice(&v);
                }
                Some(out)
            }
            ExprKind::Repeat(x, _) => {
                let n = match self.kind(t) {
                    TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => n.try_to_target_usize(&self.u.tcx.tys).unwrap() as usize,
                    _ => return None,
                };
                let v = self.eval(b, env, x)?;
                if v.len().checked_mul(n)? > 1 << 28 {
                    return None;
                }
                Some(v.repeat(n))
            }
            ExprKind::Struct(row) if !self.u.prog.files[file].ast.row(row).rest() => {
                let row = *self.u.prog.files[file].ast.row(row);
                let (fields, base) = (row.fields(), row.base);
                let d = match b.res.get(&e.0) {
                    Some(Res::Def(d)) => *d,
                    _ => return None,
                };
                let vi = if self.u.prog.def(d).kind == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                let mut vals = Vec::new();
                for fe in &self.u.prog.files[file].ast.list(fields).to_vec() {
                    let txt = self.u.prog.files[file].text(fe.name).to_string();
                    let name = if txt.as_bytes().first()?.is_ascii_digit() {
                        txt.parse::<u32>().ok()? | 0x8000_0000
                    } else {
                        self.u.prog.syms.get(&txt)?
                    };
                    let fi = self.field_index(t, vi, name)?;
                    let v = self.eval(b, env, fe.expr)?;
                    vals.push((fi, v));
                }
                if let Some(base) = base.get() {
                    // Explicit fields are evaluated before the update base (Reference
                    // expressions/struct-expr); only omitted fields are copied from it.
                    if b.ty(base) != t { return None; }
                    let v = self.eval(b, env, base)?;
                    let (adt, args) = match self.kind(t) {
                        TyKind::Adt(d, args, _) => (d, args),
                        _ => return None,
                    };
                    let a = self.u.tcx.adts.get(&adt)?;
                    if a.is_enum || a.is_union { return None; }
                    let nf = a.variants.first()?.fields.len();
                    for fi in 0..nf as u32 {
                        if vals.iter().any(|(i, _)| *i == fi) { continue; }
                        let ft = self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), adt, 0, fi, self.u.tcx.tys.list(args));
                        let off = self.struct_field_off(t, fi)? as usize;
                        let size = self.size(ft) as usize;
                        vals.push((fi, v.get(off..off + size)?.to_vec()));
                    }
                }
                self.build_adt(t, vi, vals)
            }
            ExprKind::Path(_) => match b.res.get(&e.0).copied() {
                Some(Res::Local(li)) => env.get(li as usize)?.clone(),
                Some(Res::ConstParam(i)) => self.const_param_bytes(b, i),
                Some(Res::Def(d)) => {
                    let k = self.u.prog.def(d).kind;
                    match k {
                        DefKind::Const | DefKind::AssocConst => {
                            let args = b.res_args.get(&e.0).map_or_else(Vec::new, |&l| self.u.tcx.tys.list(l).to_vec());
                            let a = self.const_data(d, args)?;
                            let n = self.size(t) as usize;
                            let mut out = vec![0u8; n];
                            unsafe { std::ptr::copy_nonoverlapping(a as *const u8, out.as_mut_ptr(), n) };
                            Some(out)
                        }
                        DefKind::Static => {
                            // Mutable/interior-mutable static reads need a full interpreter.
                            let def = self.u.prog.def(d);
                            if !matches!(self.u.prog.files[def.file as usize].ast.item(def.item).kind, ItemKind::Static(false, _, e) if e.is_some())
                                || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t) { return None; }
                            let a = self.u.ctfe_static_addr(d)?;
                            // Only completed static initializers have a captured value.
                            // An address may already exist during a cyclic initialization.
                            let sym = self.u.static_sym_at(a)?;
                            let n = self.size(t) as usize;
                            self.u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).get(&sym.id)?.get(..n).map(<[u8]>::to_vec)
                        }
                        DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn if matches!(self.kind(t), TyKind::FnDef(..)) => Some(Vec::new()),
                        // a unit struct / fieldless variant
                        DefKind::Variant | DefKind::Struct if matches!(self.kind(t), TyKind::Adt(..)) => {
                            let vi = if k == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                            self.build_adt(t, vi, Vec::new())
                        }
                        _ => None,
                    }
                }
                _ => None,
            },
            ExprKind::MethodCall(recv, row) => {
                let args = self.u.prog.files[file].ast.row(row).args;
                let m = b.methods.get(&e.0)?;
                let (mut rv, rt) = match (m.derefs, m.autoref) {
                    (0, 0) => (self.eval(b, env, recv)?, b.ty(recv)),
                    (0, 1) => {
                        let rt = b.ty(recv);
                        let p = match self.borrow(b, env, recv) {
                            Some(p) => p,
                            None if self.owned_local_place(b, recv)
                                && !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, rt)
                                && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), rt) =>
                            {
                                // Shared `&self` borrow of a Freeze local during a const method call:
                                // snapshot its current bytes into unit data (cannot mutate while borrowed).
                                let v = self.eval(b, env, recv)?;
                                let l = self.layout(rt);
                                if l.uninhabited || v.len() != l.size as usize { return None; }
                                let a = if l.size == 0 {
                                    l.align.max(1) as u64
                                } else {
                                    self.u.data(&v, l.align.max(8) as u64, crate::syms::DataKind::Typed(rt))
                                };
                                a.to_le_bytes().to_vec()
                            }
                            None => return None,
                        };
                        (p, rt)
                    }
                    (1, 1) if !b.ov_deref(recv.0, 0).is_some() => {
                        let TyKind::Ref(_, inner, _) = self.kind(b.ty(recv)) else { return None };
                        (self.eval(b, env, recv)?, inner)
                    }
                    _ => return None,
                };
                // Array receivers use slice methods through a shared unsizing borrow.
                if m.autoref == 1 {
                    if let TyKind::Array(_, n) = self.kind(rt) {
                        let sig = self.u.tcx.fn_sig(&self.u.prog, m.def)?;
                        let st = self.u.tcx.tys.subst_erasing_regions(*sig.params(&self.u.tcx.tys).first()?, self.u.tcx.tys.list(m.args));
                        if matches!(self.kind(st), TyKind::Ref(_, p, _) if matches!(self.kind(p), TyKind::Slice(_))) {
                            let n = n.try_to_target_usize(&self.u.tcx.tys)?;
                            if rv.len() != 8 { return None; }
                            rv.extend_from_slice(&n.to_le_bytes());
                        }
                    }
                }
                let mut vals = vec![rv];
                for a in self.u.prog.files[file].ast.list(args).to_vec() {
                    vals.push(self.eval(b, env, a)?);
                }
                self.call_const_fn(m.def, self.u.tcx.tys.list(m.args).to_vec(), vals, t)
            }
            ExprKind::Call(f, args) => {
                if b.legacy_args.contains_key(&e.0) || b.call_derefs(e.0).is_some() {
                    return None;
                }
                let fx = crate::lit::strip_paren(&self.u.prog.files[file].ast, f);
                if let Some(Res::Def(d)) = b.res.get(&fx.0).copied() {
                    let k = self.u.prog.def(d).kind;
                    if matches!(k, DefKind::Variant | DefKind::Struct) {
                        // tuple struct / tuple variant constructor
                        let vi = if k == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                        let mut vals = Vec::new();
                        for (i, a) in self.u.prog.files[file].ast.list(args).to_vec().iter().enumerate() {
                            vals.push((i as u32, self.eval(b, env, *a)?));
                        }
                        return self.build_adt(t, vi, vals);
                    }
                }
                match self.kind(b.ty(f)) {
                    TyKind::FnDef(d0, gargs0, _) => {
                        let mut vals = Vec::new();
                        for a in &self.u.prog.files[file].ast.list(args).to_vec() {
                            vals.push(self.eval(b, env, *a)?);
                        }
                        let instance = self.u.tcx.resolve_instance_raw(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d0, self.u.tcx.tys.list(gargs0)).expect("established instance dispatch");
                        // (an intrinsic resolves to its own instance kind: call_const_fn answers
                        // the ones it knows, size_of and align_of among them)
                        let (relax_types::instance::InstanceKind::Item(d) | relax_types::instance::InstanceKind::Intrinsic(d)) = instance.def else { return None };
                        if self.u.prog.def(d).kind == DefKind::Closure { return None; }
                        self.call_const_fn(d, instance.compact_args(&self.u.tcx), vals, t)
                    }
                    _ => None,
                }
            }
            ExprKind::AddrOf(raw, mutbl, x) => {
                let x = crate::lit::strip_paren(&self.u.prog.files[file].ast, x);
                if let Some(Res::Def(d)) = b.res.get(&x.0).copied() {
                    match self.u.prog.def(d).kind {
                        DefKind::Static => {
                            let a = self.u.ctfe_static_addr(d)?;
                            return Some(a.to_le_bytes().to_vec());
                        }
                        DefKind::ForeignStatic if self.u.aot_target => {
                            let a = self.u.aot_foreign_addr(d);
                            return Some(a.to_le_bytes().to_vec());
                        }
                        _ => {}
                    }
                }
                if self.owned_local_place(b, x) { return None; }
                let xt = b.ty(x);
                let is_freeze = self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt);
                if !mutbl && is_freeze {
                    return self.borrow(b, env, x);
                }
                if raw && !mutbl {
                    return self.borrow(b, env, x);
                }
                // a promoted rvalue (or a constant's place): its bytes in data, by address
                let l = self.layout(xt);
                let v = self.eval(b, env, x)?;
                if v.len() != l.size as usize || l.uninhabited {
                    return None;
                }
                if l.size == 0 {
                    return Some((l.align.max(1) as u64).to_le_bytes().to_vec());
                }
                // Interior-mutable or mutable promoted values need writable memory, as in lowering.
                let a = self.u.rw_data_obj(l.size as u64, l.align.max(8) as u64, crate::syms::DataKind::Typed(xt));
                unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), a as *mut u8, v.len()) };
                Some(a.to_le_bytes().to_vec())
            }
            ExprKind::ConstBlock(bl) => {
                let pos = self.u.prog.files[b.file as usize].ast.expr(e).lo;
                self.offset_of(b, pos, bl).or_else(|| self.block(b, env, bl))
            }
            ExprKind::Block(bl, l) if l.is_none() => self.block(b, env, bl),
            ExprKind::Unsafe(bl) => self.block(b, env, bl),
            ExprKind::Return(val) => {
                let v = match val.get() {
                    Some(x) => self.eval(b, env, x)?,
                    None => Vec::new(),
                };
                self.flow = Some(Flow::Return(v));
                None
            }
            ExprKind::Break(label, val) => {
                if label.is_some() { return None; }
                let v = match val.get() {
                    Some(x) => Some(self.eval(b, env, x)?),
                    None => None,
                };
                self.flow = Some(Flow::Break(v));
                None
            }
            ExprKind::Continue(label) => {
                if label.is_some() { return None; }
                self.flow = Some(Flow::Continue);
                None
            }
            ExprKind::Loop(body, label) => {
                if label.is_some() { return None; }
                loop {
                    self.steps += 1;
                    if self.steps > STEP_BUDGET {
                        if self.trace { self.reason = Some("expression step budget exhausted".into()); }
                        return None;
                    }
                    if self.block(b, env, body).is_none() {
                        match self.flow.take() {
                            Some(Flow::Continue) => continue,
                            Some(Flow::Break(v)) => return Some(v.unwrap_or_default()),
                            Some(Flow::Return(v)) => {
                                self.flow = Some(Flow::Return(v));
                                return None;
                            }
                            None => return None,
                        }
                    }
                }
            }
            ExprKind::While(row) => {
                let crate::ast::WhileRow { cond, body, label } = *self.u.prog.files[file].ast.row(row);
                if label.is_some() {
                    return None;
                }
                loop {
                    self.steps += 1;
                    if self.steps > STEP_BUDGET {
                        if self.trace { self.reason = Some("expression step budget exhausted".into()); }
                        return None;
                    }
                    let cond_kind = self.u.prog.files[file].ast.expr(cond).kind();
                    let matched = match cond_kind {
                        ExprKind::Let(pat, scrut) => {
                            let sv = self.eval(b, env, scrut)?;
                            self.match_pat(b, env, pat, &sv, b.ty(scrut))?
                        }
                        _ => *self.eval(b, env, cond)?.first()? & 1 == 1,
                    };
                    if !matched {
                        break;
                    }
                    if self.block(b, env, body).is_none() {
                        match self.flow.take() {
                            Some(Flow::Continue) => continue,
                            Some(Flow::Break(None)) => break,
                            Some(Flow::Break(Some(_))) => return None,
                            Some(Flow::Return(v)) => {
                                self.flow = Some(Flow::Return(v));
                                return None;
                            }
                            None => return None,
                        }
                    }
                }
                Some(Vec::new())
            }
            ExprKind::If(c, then, els) => {
                let cond_kind = self.u.prog.files[file].ast.expr(c).kind();
                let take_then = match cond_kind {
                    ExprKind::Let(pat, scrut) => {
                        let sv = self.eval(b, env, scrut)?;
                        self.match_pat(b, env, pat, &sv, b.ty(scrut))?
                    }
                    _ => *self.eval(b, env, c)?.first()? & 1 == 1,
                };
                if take_then {
                    self.block(b, env, then)
                } else {
                    match els.get() {
                        Some(x) => self.eval(b, env, x),
                        None => Some(Vec::new()),
                    }
                }
            }
            ExprKind::Match(scrut, arms) => {
                let sv = self.eval(b, env, scrut)?;
                let st = b.ty(scrut);
                let arms = self.u.prog.files[file].ast.list(arms).to_vec();
                for arm in arms {
                    let saved = env.clone();
                    if self.match_pat(b, env, arm.pat, &sv, st)? {
                        if let Some(guard) = arm.guard.get() {
                            let g = self.eval(b, env, guard)?;
                            if *g.first()? & 1 == 0 {
                                *env = saved;
                                continue;
                            }
                        }
                        return self.eval(b, env, arm.body);
                    }
                    *env = saved;
                }
                None
            }
            ExprKind::TupleField(x, i) => {
                if b.field_idx.get(&e.0).map_or(false, |f| f.0 != 0) {
                    return None;
                }
                let xt = b.ty(x);
                let v = self.eval(b, env, x)?;
                let off = match self.kind(xt) {
                    TyKind::Tuple(_) => *self.layout(xt).fields.get(i as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(xt, i)?,
                    _ => return None,
                } as usize;
                let n = self.size(t) as usize;
                Some(v.get(off..off + n)?.to_vec())
            }
            ExprKind::Field(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                if derefs != 0 {
                    return None;
                }
                let xt = b.ty(x);
                let v = self.eval(b, env, x)?;
                let off = self.struct_field_off(xt, fi)? as usize;
                let n = self.size(t) as usize;
                Some(v.get(off..off + n)?.to_vec())
            }
            ExprKind::Index(a, i) => {
                if b.ov_index.contains_key(&e.0) {
                    return None;
                }
                let derefs = b.index_derefs(e.0);
                let av = self.eval(b, env, a)?;
                let iv = self.eval(b, env, i)?;
                let idx = rd_u64(&iv, 0)? as usize;
                let es = self.size(t) as usize;
                let at = b.ty(a);
                match (derefs, self.kind(at)) {
                    (0, TyKind::Array(_, n)) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => {
                        let n = n.try_to_target_usize(&self.u.tcx.tys).unwrap();
                        if idx >= n as usize {
                            return None;
                        }
                        Some(av.get(idx * es..(idx + 1) * es)?.to_vec())
                    }
                    (1, TyKind::Ref(_, inner, _)) => {
                        let (p, n) = match self.kind(inner) {
                            TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => (rd_u64(&av, 0)?, n.try_to_target_usize(&self.u.tcx.tys).unwrap()),
                            TyKind::Slice(_) => (rd_u64(&av, 0)?, rd_u64(&av, 8)?),
                            _ => return None,
                        };
                        if idx as u64 >= n || p == 0 {
                            return None;
                        }
                        let mut out = vec![0u8; es];
                        unsafe { std::ptr::copy_nonoverlapping((p as usize + idx * es) as *const u8, out.as_mut_ptr(), es) };
                        Some(out)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn block(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, bl: crate::ast::BlockId) -> Option<Vec<u8>> {
        let file = b.file as usize;
        let stmts = self.u.prog.files[file].ast.stmts(bl).to_vec();
        let n = stmts.len();
        for (k, s) in stmts.iter().enumerate() {
            match s {
                Stmt::Let(r) if self.u.prog.files[file].ast.row(*r).init.is_some() => {
                    let crate::ast::LetStmt { pat, init, else_, .. } = self.u.prog.files[file].ast.row(*r).clone();
                    let x = init.get().unwrap();
                    let v = self.eval(b, env, x)?;
                    if !self.match_pat(b, env, pat, &v, b.ty(x))? {
                        let else_bl = else_.get()?;
                        self.block(b, env, else_bl)?;
                        return None;
                    }
                }
                Stmt::Expr(false, x) if k + 1 == n => return self.eval(b, env, *x),
                Stmt::Expr(_, x) => { self.eval(b, env, *x)?; }
                Stmt::Item(_) | Stmt::Empty => {}
                _ => return None,
            }
        }
        // no tail: unit
        Some(Vec::new())
    }

    fn const_param_bytes(&mut self, b: &Body, i: u32) -> Option<Vec<u8>> {
        let TyKind::Const(v) = b.args.get(i as usize).map(|a| self.kind(*a))? else { return None };
        let value = v.try_to_value(&self.u.tcx.tys)?;
        let scalar = value.valtree.try_to_leaf()?;
        let n = self.size(value.ty) as usize;
        let bits = scalar.to_bits(scalar.size());
        Some(bits.to_le_bytes().get(..n)?.to_vec())
    }

    fn enum_variant_index(&mut self, val: &[u8], ty: TyId) -> Option<u32> {
        let TyKind::Adt(d, _, _) = self.kind(ty) else { return None };
        let adt = self.u.tcx.adts.get(&d)?.clone();
        if !adt.is_enum { return Some(0); }
        let l = self.layout(ty);
        if l.uninhabited { return None; }
        match l.tag {
            Some((toff, relax_backend::rir::Mem::Int(tn, ts))) => {
                let raw = load_int(val.get(toff as usize..(toff + tn as u32) as usize)?, tn as usize, ts);
                let disc = crate::lower::decode_tag_const(self.u, raw, l, &adt)?;
                adt.discriminants(&self.u.tcx, &self.u.prog)
                    .iter()
                    .position(|(_, v)| v.signed_value() == disc)
                    .map(|i| i as u32)
            }
            None => match l.enc {
                crate::layout::TagEnc::Single(vi) => Some(vi),
                _ => None,
            },
            _ => None,
        }
    }

    fn value_eq(&self, a: &[u8], b_bytes: &[u8], ty: TyId) -> Option<bool> {
        match self.kind(ty) {
            TyKind::Ref(_, inner, _) if matches!(self.kind(inner), TyKind::Str) => {
                let (pa, la) = (rd_u64(a, 0)?, rd_u64(a, 8)? as usize);
                let (pb, lb) = (rd_u64(b_bytes, 0)?, rd_u64(b_bytes, 8)? as usize);
                if la != lb { return Some(false); }
                if la == 0 { return Some(true); }
                let sa = unsafe { std::slice::from_raw_parts(pa as *const u8, la) };
                let sb = unsafe { std::slice::from_raw_parts(pb as *const u8, lb) };
                Some(sa == sb)
            }
            _ => Some(a == b_bytes),
        }
    }

    fn match_pat(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, pat: crate::ast::PatId, val: &[u8], ty: TyId) -> Option<bool> {
        let mut binds = Vec::new();
        let matched = self.match_pat_inner(b, env, pat, val, ty, &mut binds)?;
        if matched {
            for (li, v) in binds {
                if env.len() <= li { env.resize(li + 1, None); }
                env[li] = Some(v);
            }
        }
        Some(matched)
    }

    fn match_pat_inner(
        &mut self,
        b: &Body,
        env: &mut Vec<Option<Vec<u8>>>,
        pat: crate::ast::PatId,
        val: &[u8],
        ty: TyId,
        binds: &mut Vec<(usize, Vec<u8>)>,
    ) -> Option<bool> {
        // Apply match-ergonomics auto-derefs recorded on this pattern.
        let derefs = b.pat_derefs.get(&pat.0).copied().unwrap_or(0);
        let mut owned_val: Vec<u8>;
        let (mut cur_val, mut cur_ty) = (val, ty);
        for _ in 0..derefs {
            let TyKind::Ref(_, inner, _) = self.kind(cur_ty) else { return None };
            let p = rd_u64(cur_val, 0)?;
            if p == 0 { return None; }
            let n = self.size(inner) as usize;
            owned_val = vec![0u8; n];
            unsafe { std::ptr::copy_nonoverlapping(p as *const u8, owned_val.as_mut_ptr(), n) };
            cur_val = owned_val.as_slice();
            cur_ty = inner;
            // Re-borrow trick isn't needed if we recurse after peeling derefs, so handle single/multi step below:
            if derefs > 1 {
                // Keepowned_val alive by looping with owned buffer:
                let mut buf = owned_val;
                for _ in 1..derefs {
                    let TyKind::Ref(_, inner2, _) = self.kind(cur_ty) else { return None };
                    let p2 = rd_u64(&buf, 0)?;
                    if p2 == 0 { return None; }
                    let n2 = self.size(inner2) as usize;
                    let mut next = vec![0u8; n2];
                    unsafe { std::ptr::copy_nonoverlapping(p2 as *const u8, next.as_mut_ptr(), n2) };
                    buf = next;
                    cur_ty = inner2;
                }
                return self.match_pat_body(b, env, pat, &buf, cur_ty, binds);
            }
            return self.match_pat_body(b, env, pat, cur_val, cur_ty, binds);
        }
        self.match_pat_body(b, env, pat, cur_val, cur_ty, binds)
    }

    fn match_pat_body(
        &mut self,
        b: &Body,
        env: &mut Vec<Option<Vec<u8>>>,
        pat: crate::ast::PatId,
        val: &[u8],
        ty: TyId,
        binds: &mut Vec<(usize, Vec<u8>)>,
    ) -> Option<bool> {
        use crate::ast::Pat;
        let file = b.file as usize;
        let p = *self.u.prog.files[file].ast.pat(pat);
        match p {
            Pat::Wild | Pat::Rest => Some(true),
            Pat::Paren(inner) => self.match_pat_inner(b, env, inner, val, ty, binds),
            Pat::Or(list) => {
                for sub in self.u.prog.files[file].ast.list(list).to_vec() {
                    let mut sub_binds = Vec::new();
                    if self.match_pat_inner(b, env, sub, val, ty, &mut sub_binds)? {
                        binds.extend(sub_binds);
                        return Some(true);
                    }
                }
                Some(false)
            }
            Pat::Ident { by_ref, sub, .. } => {
                if let Some(&li) = b.pat_local.get(&pat.0) {
                    // Explicit `ref` and match-ergonomics implicit by-ref bindings store a
                    // reference to the scrutinee place rather than copying its value bytes.
                    if by_ref || b.pat_bind_ref.contains_key(&pat.0) { return None; }
                    if let Some(sp) = sub.get() {
                        if !self.match_pat_inner(b, env, sp, val, ty, binds)? {
                            return Some(false);
                        }
                    }
                    binds.push((li as usize, val.to_vec()));
                    return Some(true);
                }
                self.match_pat_res(b, pat, val, ty)
            }
            Pat::Path(_) => self.match_pat_res(b, pat, val, ty),
            Pat::Lit(expr) => {
                let lv = self.eval(b, env, expr)?;
                self.value_eq(val, &lv, ty)
            }
            Pat::Range(lo, hi, inclusive) => {
                let (n, s) = self.int_of(ty)?;
                let x = load_int(val, n, s);
                if let Some(le) = lo.get() {
                    let lv = load_int(&self.eval(b, env, le)?, n, s);
                    if if s { x < lv } else { (x as u128) < (lv as u128) } { return Some(false); }
                }
                if let Some(he) = hi.get() {
                    let hv = load_int(&self.eval(b, env, he)?, n, s);
                    let ok = match (s, inclusive) {
                        (true, true) => x <= hv,
                        (true, false) => x < hv,
                        (false, true) => (x as u128) <= (hv as u128),
                        (false, false) => (x as u128) < (hv as u128),
                    };
                    if !ok { return Some(false); }
                }
                Some(true)
            }
            Pat::Ref(_, inner) => {
                let TyKind::Ref(_, inner_ty, _) = self.kind(ty) else { return None };
                let p = rd_u64(val, 0)?;
                if p == 0 { return None; }
                let n = self.size(inner_ty) as usize;
                let mut out = vec![0u8; n];
                unsafe { std::ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), n) };
                self.match_pat_inner(b, env, inner, &out, inner_ty, binds)
            }
            Pat::Tuple(ps) => {
                let TyKind::Tuple(ts) = self.kind(ty) else { return None };
                let ts = self.u.tcx.tys.list(ts).to_vec();
                let pats = self.u.prog.files[file].ast.list(ps).to_vec();
                let l = self.layout(ty);
                let rest_pos = pats.iter().position(|p| matches!(self.u.prog.files[file].ast.pat(*p), Pat::Rest));
                let (before, after) = match rest_pos {
                    Some(rp) => (&pats[..rp], &pats[rp + 1..]),
                    None => (pats.as_slice(), &[][..]),
                };
                if rest_pos.is_none() && pats.len() != ts.len() { return None; }
                if before.len() + after.len() > ts.len() { return None; }
                for (i, &sp) in before.iter().enumerate() {
                    let off = *l.fields.get(i)? as usize;
                    let ft = ts[i];
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, val.get(off..off + fsz)?, ft, binds)? { return Some(false); }
                }
                let start = ts.len() - after.len();
                for (j, &sp) in after.iter().enumerate() {
                    let i = start + j;
                    let off = *l.fields.get(i)? as usize;
                    let ft = ts[i];
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, val.get(off..off + fsz)?, ft, binds)? { return Some(false); }
                }
                Some(true)
            }
            Pat::TupleStruct(row) => {
                let pats = self.u.prog.files[file].ast.list(self.u.prog.files[file].ast.row(row).fields).to_vec();
                let TyKind::Adt(adt_def, args, _) = self.kind(ty) else { return None };
                let adt = self.u.tcx.adts.get(&adt_def)?.clone();
                if adt.is_union { return None; }
                let vi = match b.pat_res.get(&pat.0).copied() {
                    Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::Variant => self.u.prog.def(d).sub,
                    _ => 0,
                };
                if adt.is_enum && self.enum_variant_index(val, ty)? != vi {
                    return Some(false);
                }
                let nf = adt.variants.get(vi as usize)?.fields.len();
                let rest_pos = pats.iter().position(|p| matches!(self.u.prog.files[file].ast.pat(*p), Pat::Rest));
                let (before, after) = match rest_pos {
                    Some(rp) => (&pats[..rp], &pats[rp + 1..]),
                    None => (pats.as_slice(), &[][..]),
                };
                if rest_pos.is_none() && pats.len() != nf { return None; }
                if before.len() + after.len() > nf { return None; }
                let l = self.layout(ty);
                let field_off = |fi: usize| -> Option<usize> {
                    if adt.is_enum { l.variant_fields.get(vi as usize)?.get(fi).map(|&o| o as usize) }
                    else { l.fields.get(fi).map(|&o| o as usize) }
                };
                let tenv = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                for (i, &sp) in before.iter().enumerate() {
                    let off = field_off(i)?;
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, i as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, val.get(off..off + fsz)?, ft, binds)? { return Some(false); }
                }
                let start = nf - after.len();
                for (j, &sp) in after.iter().enumerate() {
                    let i = start + j;
                    let off = field_off(i)?;
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, i as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, val.get(off..off + fsz)?, ft, binds)? { return Some(false); }
                }
                Some(true)
            }
            Pat::Struct(row) => {
                let fields = self.u.prog.files[file].ast.list(self.u.prog.files[file].ast.row(row).fields()).to_vec();
                let TyKind::Adt(adt_def, args, _) = self.kind(ty) else { return None };
                let adt = self.u.tcx.adts.get(&adt_def)?.clone();
                if adt.is_union { return None; }
                let vi = match b.pat_res.get(&pat.0).copied() {
                    Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::Variant => self.u.prog.def(d).sub,
                    _ => 0,
                };
                if adt.is_enum && self.enum_variant_index(val, ty)? != vi {
                    return Some(false);
                }
                let l = self.layout(ty);
                let tenv = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                for fp in fields {
                    let txt = self.u.prog.files[file].text(fp.name).to_string();
                    let name = if txt.as_bytes().first()?.is_ascii_digit() {
                        txt.parse::<u32>().ok()? | 0x8000_0000
                    } else {
                        self.u.prog.syms.get(&txt)?
                    };
                    let fi = self.field_index(ty, vi, name)? as usize;
                    let off = if adt.is_enum { *l.variant_fields.get(vi as usize)?.get(fi)? as usize } else { *l.fields.get(fi)? as usize };
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, fi as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, fp.pat, val.get(off..off + fsz)?, ft, binds)? { return Some(false); }
                }
                Some(true)
            }
            _ => None,
        }
    }

    fn match_pat_res(&mut self, b: &Body, pat: crate::ast::PatId, val: &[u8], ty: TyId) -> Option<bool> {
        match b.pat_res.get(&pat.0).copied()? {
            Res::Def(d) => match self.u.prog.def(d).kind {
                DefKind::Variant => Some(self.enum_variant_index(val, ty)? == self.u.prog.def(d).sub),
                DefKind::Struct => Some(true),
                DefKind::Const | DefKind::AssocConst => {
                    let args = b.res_args.get(&(pat.0 | crate::typeck::PAT_KEY)).map_or_else(Vec::new, |&l| self.u.tcx.tys.list(l).to_vec());
                    let a = self.const_data(d, args)?;
                    let n = self.size(ty) as usize;
                    let cv = unsafe { std::slice::from_raw_parts(a as *const u8, n) };
                    self.value_eq(val, cv, ty)
                }
                _ => None,
            },
            Res::ConstParam(i) => {
                let cv = self.const_param_bytes(b, i)?;
                self.value_eq(val, &cv, ty)
            }
            _ => None,
        }
    }

    fn owned_local_place(&self, b: &Body, e: ExprId) -> bool {
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Path(_) => matches!(b.res.get(&e.0), Some(Res::Local(_))),
            ExprKind::Paren(x) => self.owned_local_place(b, x),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => b.field_idx.get(&e.0).is_none_or(|f| f.0 == 0) && self.owned_local_place(b, x),
            ExprKind::Index(x, _) => b.index_derefs(e.0) == 0 && self.owned_local_place(b, x),
            _ => false,
        }
    }

    /// A shared receiver's address, retaining slice metadata through field projections.
    /// Owned locals (whose pointers could escape), overloaded derefs and raw-pointer
    /// derefs stay outside the subset.
    fn borrow(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, e: ExprId) -> Option<Vec<u8>> {
        if self.owned_local_place(b, e) { return None; }
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Paren(x) => return self.borrow(b, env, x),
            ExprKind::Unary(UnOp::Deref, x) if matches!(self.kind(b.ty(x)), TyKind::Ref(..)) => return self.eval(b, env, x),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                let (mut ptr, t) = match (derefs, self.kind(b.ty(x))) {
                    (0, _) => (self.borrow(b, env, x)?, b.ty(x)),
                    (1, TyKind::Ref(_, inner, _)) if !b.ov_deref(x.0, 0).is_some() => (self.eval(b, env, x)?, inner),
                    _ => return None,
                };
                let off = match self.kind(t) {
                    TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(t, fi)?,
                    _ => return None,
                };
                let a = rd_u64(&ptr, 0)?.checked_add(off as u64)?;
                ptr.get_mut(..8)?.copy_from_slice(&a.to_le_bytes());
                let et = b.ty(e);
                if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, et) {
                    if !matches!(self.kind(et), TyKind::Slice(_) | TyKind::Str) || ptr.len() != 16 { return None; }
                } else {
                    ptr.truncate(8);
                }
                return Some(ptr);
            }
            ExprKind::Path(_) => {
                if let Some(Res::Def(d)) = b.res.get(&e.0).copied() {
                    if self.u.prog.def(d).kind == DefKind::Static {
                        let a = self.u.ctfe_static_addr(d)?;
                        return Some(a.to_le_bytes().to_vec());
                    }
                }
            }
            ExprKind::Index(x, index) => {
                if b.ov_index.contains_key(&e.0) { return None; }
                let derefs = b.index_derefs(e.0);
                let (ptr, t) = match (derefs, self.kind(b.ty(x))) {
                    (0, _) => (self.borrow(b, env, x)?, b.ty(x)),
                    (1, TyKind::Ref(_, inner, _)) => (self.eval(b, env, x)?, inner),
                    _ => return None,
                };
                let (et, n) = match self.kind(t) {
                    TyKind::Array(et, n) => (et, n.try_to_target_usize(&self.u.tcx.tys)?),
                    TyKind::Slice(et) => (et, rd_u64(&ptr, 8)?),
                    _ => return None,
                };
                let i = rd_u64(&self.eval(b, env, index)?, 0)?;
                if i >= n { return None; }
                let offset = i.checked_mul(self.size(et) as u64)?;
                let a = rd_u64(&ptr, 0)?.checked_add(offset)?;
                return Some(a.to_le_bytes().to_vec());
            }
            _ => {}
        }
        let t = b.ty(e);
        if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, t)
            || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t) { return None; }
        let v = self.eval(b, env, e)?;
        let l = self.layout(t);
        if l.uninhabited || v.len() != l.size as usize { return None; }
        let a = if l.size == 0 { l.align.max(1) as u64 }
            else { self.u.data(&v, l.align.max(8) as u64, crate::syms::DataKind::Typed(t)) };
        Some(a.to_le_bytes().to_vec())
    }

    fn local_place(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, e: ExprId) -> Option<(usize, usize)> {
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Paren(x) => self.local_place(b, env, x),
            ExprKind::Path(_) => match b.res.get(&e.0) {
                Some(Res::Local(li)) => Some((*li as usize, 0)),
                _ => None,
            },
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                if derefs != 0 { return None; }
                let t = b.ty(x);
                let off = match self.kind(t) {
                    TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(t, fi)?,
                    _ => return None,
                };
                let (li, base) = self.local_place(b, env, x)?;
                Some((li, base.checked_add(off as usize)?))
            }
            ExprKind::Index(x, index) => {
                if b.ov_index.contains_key(&e.0) || b.index_derefs(e.0) != 0 { return None; }
                let TyKind::Array(et, n) = self.kind(b.ty(x)) else { return None };
                let n = n.try_to_target_usize(&self.u.tcx.tys)?;
                let (li, base) = self.local_place(b, env, x)?;
                let i = rd_u64(&self.eval(b, env, index)?, 0)?;
                if i >= n { return None; }
                Some((li, base.checked_add((i as usize).checked_mul(self.size(et) as usize)?)?))
            }
            _ => None,
        }
    }

    /// Relax's offset_of! expands to an inline const taking a raw field address of a
    /// MaybeUninit<T>, then subtracting its base address. Recognize that entire typed
    /// computation and answer from the layout. Do not materialize uninitialized bytes or
    /// make general pointer-to-integer casts legal in CTFE (rustc's offset_of is a builtin).
    fn offset_of(&mut self, b: &Body, pos: u32, bl: crate::ast::BlockId) -> Option<Vec<u8>> {
        // Only the macro expansion, never a user-written pointer-to-integer const.
        if !in_offset_of(&self.u.prog, b.file, pos) { return None; }
        let ast = &self.u.prog.files[b.file as usize].ast;
        let [Stmt::Let(r1), Stmt::Let(r2), Stmt::Let(r3), Stmt::Expr(false, tail)] = ast.stmts(bl) else { return None };
        let (crate::ast::LetStmt { pat: up, init: ui, else_: ue, .. },
             crate::ast::LetStmt { pat: bp, init: bi, else_: be, .. },
             crate::ast::LetStmt { pat: fp, init: fi, else_: fe, .. }) = (ast.row(*r1), ast.row(*r2), ast.row(*r3));
        let (Some(ui), Some(bi), Some(fi), None, None, None) = (&ui.get(), &bi.get(), &fi.get(), ue.get(), be.get(), fe.get()) else { return None };
        for pat in [up, bp, fp] {
            if !matches!(ast.pat(*pat), crate::ast::Pat::Ident { by_ref: false, mutbl: false, sub, .. } if sub.is_none()) || b.pat_bind_ref.contains_key(&pat.0) { return None; }
        }
        let (ul, base, field) = (*b.pat_local.get(&up.0)?, *b.pat_local.get(&bp.0)?, *b.pat_local.get(&fp.0)?);
        let TyKind::Adt(mu, _, _) = self.kind(b.ty(*ui)) else { return None };
        if self.u.tcx.lang_items.get(crate::lang_items::LangItem::MaybeUninit) != Some(mu) { return None; }
        let ExprKind::Call(f, args) = ast.expr(*ui).kind() else { return None };
        let TyKind::FnDef(d, _, _) = self.kind(b.ty(f)) else { return None };
        if !args.is_empty() || self.u.prog.def(d).krate != self.u.core_crate || self.u.prog.name(d) != "uninit" { return None; }
        let ExprKind::MethodCall(recv, mrow) = ast.expr(*bi).kind() else { return None };
        let args = ast.row(mrow).args;
        let m = b.methods.get(&bi.0)?;
        if !args.is_empty() || b.res.get(&recv.0) != Some(&Res::Local(ul)) || m.derefs != 0 || m.autoref != 1
            || self.u.prog.def(m.def).krate != self.u.core_crate || self.u.prog.name(m.def) != "as_ptr" { return None; }
        let ExprKind::Unsafe(fb) = ast.expr(*fi).kind() else { return None };
        let [Stmt::Expr(false, addr)] = ast.stmts(fb) else { return None };
        let ExprKind::AddrOf(true, false, place) = ast.expr(*addr).kind() else { return None };
        // The tail is exactly `unsafe { <*const _>::cast::<u8>(field).offset_from_unsigned(base as *const u8) }`.
        let ExprKind::Unsafe(tb) = ast.expr(*tail).kind() else { return None };
        let [Stmt::Expr(false, dist)] = ast.stmts(tb) else { return None };
        let ExprKind::MethodCall(recv, mrow) = ast.expr(*dist).kind() else { return None };
        let m = b.methods.get(&dist.0)?;
        if self.u.prog.def(m.def).krate != self.u.core_crate || self.u.prog.name(m.def) != "offset_from_unsigned" { return None; }
        let [origin] = ast.list(ast.row(mrow).args) else { return None };
        let ExprKind::Call(cast, cargs) = ast.expr(recv).kind() else { return None };
        let TyKind::FnDef(cd, _, _) = self.kind(b.ty(cast)) else { return None };
        if self.u.prog.def(cd).krate != self.u.core_crate || self.u.prog.name(cd) != "cast" { return None; }
        let [fv] = ast.list(cargs) else { return None };
        if b.res.get(&fv.0) != Some(&Res::Local(field)) { return None; }
        let ExprKind::Cast(value, _) = ast.expr(*origin).kind() else { return None };
        if b.res.get(&value.0) != Some(&Res::Local(base)) { return None; }
        for e in [recv, *origin] {
            if !matches!(self.kind(b.ty(e)), TyKind::Ptr(false, p) if matches!(self.kind(p), TyKind::Int(crate::program::Prim::U8))) { return None; }
        }
        let offset = self.place_offset(b, place, base)? as u64;
        Some(offset.to_le_bytes().to_vec())
    }

    fn place_offset(&mut self, b: &Body, e: ExprId, base: u32) -> Option<u32> {
        let kind = self.u.prog.files[b.file as usize].ast.expr(e).kind();
        let (x, fi) = match kind {
            ExprKind::Paren(x) => return self.place_offset(b, x, base),
            ExprKind::Unary(UnOp::Deref, x) if b.res.get(&x.0) == Some(&Res::Local(base)) => return Some(0),
            ExprKind::Field(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                if derefs != 0 { return None; }
                (x, fi)
            }
            ExprKind::TupleField(x, fi) => {
                if b.field_idx.get(&e.0).is_some_and(|f| f.0 != 0) { return None; }
                (x, fi)
            }
            _ => return None,
        };
        let t = b.ty(x);
        if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, t) { return None; }
        let offset = match self.kind(t) {
            TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
            TyKind::Adt(..) => self.struct_field_off(t, fi)?,
            _ => return None,
        };
        self.place_offset(b, x, base)?.checked_add(offset)
    }

    fn fn_pointer(&mut self, t: TyId) -> Option<Vec<u8>> {
        // rustc_const_eval/src/interpret/cast.rs: InterpCx::cast reifies FnDef constants.
        // Unit::entry is a permanent callable address, including before the body is compiled.
        let TyKind::FnDef(d, args, _) = self.kind(t) else { return None };
        let instance = self.u.tcx.resolve_instance_raw(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, self.u.tcx.tys.list(args)).ok()?;
        let crate::instance::InstanceKind::Item(d) = instance.def else { return None; };
        let args = instance.compact_args(&self.u.tcx);
        // Foreign symbols and track_caller shims have different entry conventions.
        if self.u.prog.def(d).kind == DefKind::ForeignFn {
            if self.u.aot_target {
                return Some(self.u.aot_foreign_addr(d).to_le_bytes().to_vec());
            }
            return None;
        }
        if self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.track_caller()) { return None; }
        let id = self.u.fn_id(crate::jit::FnKey::Inst(d, args));
        Some(self.u.entry(id).to_le_bytes().to_vec())
    }

    fn lit(&mut self, b: &Body, e: ExprId, k: LitKind, t: TyId) -> Option<Vec<u8>> {
        let file = b.file as usize;
        let (lo, hi) = self.u.prog.files[file].ast.expr_span(e);
        let text = std::str::from_utf8(self.u.prog.files[file].bytes(lo, hi)).ok()?.to_string();
        match k {
            LitKind::Int | LitKind::Float => match self.kind(t) {
                TyKind::Float(p) => {
                    let num: String = text.chars().filter(|c| *c != '_').collect();
                    let num = num.trim_end_matches("f32").trim_end_matches("f64");
                    if num.starts_with("0x") || num.starts_with("0o") || num.starts_with("0b") {
                        return None;
                    }
                    if p == crate::program::Prim::F32 {
                        Some(num.parse::<f32>().ok()?.to_bits().to_le_bytes().to_vec())
                    } else {
                        Some(num.parse::<f64>().ok()?.to_bits().to_le_bytes().to_vec())
                    }
                }
                TyKind::Int(_) => {
                    let (n, s) = self.int_of(t)?;
                    let v = crate::const_fold::parse_int_lit(&text)?;
                    // A positive literal must fit. Negated signed minimum literals are
                    // handled at the unary expression, before evaluating the operand.
                    let max = if s { u128::MAX >> (129 - n * 8) } else { u128::MAX >> (128 - n * 8) };
                    if v > max {
                        return None;
                    }
                    Some(v.to_le_bytes()[..n].to_vec())
                }
                _ => None,
            },
            LitKind::Bool(x) => Some(vec![x as u8]),
            LitKind::Char => {
                let s = crate::lit::unescape_str(&text);
                let mut it = s.chars();
                let c = it.next()?;
                if it.next().is_some() {
                    return None;
                }
                Some((c as u32).to_le_bytes().to_vec())
            }
            LitKind::Byte => {
                let v = crate::lit::unescape_bytes(&text);
                if v.len() != 1 {
                    return None;
                }
                Some(v)
            }
            LitKind::Str | LitKind::RawStr => {
                if !matches!(self.kind(t), TyKind::Ref(_, s, _) if matches!(self.kind(s), TyKind::Str)) {
                    return None;
                }
                let s = crate::lit::unescape_str(&text);
                let a = self.u.lit_data(s.as_bytes());
                let mut out = a.to_le_bytes().to_vec();
                out.extend_from_slice(&(s.len() as u64).to_le_bytes());
                Some(out)
            }
            LitKind::ByteStr => {
                let v = crate::lit::unescape_bytes(&text);
                match self.kind(t) {
                    TyKind::Ref(_, a, _) if matches!(self.kind(a), TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys) == Some(v.len() as u64)) => {}
                    _ => return None,
                }
                let a = self.u.lit_data(&v);
                Some(a.to_le_bytes().to_vec())
            }
            LitKind::CStr => {
                let mut v = crate::lit::unescape_bytes(&text);
                if v.contains(&0) { return None; }
                v.push(0);
                let mut out = self.u.lit_data(&v).to_le_bytes().to_vec();
                out.extend_from_slice(&(v.len() as u64).to_le_bytes());
                Some(out)
            }
        }
    }

    fn binary(&mut self, b: &Body, env: &mut Vec<Option<Vec<u8>>>, op: BinOp, x: ExprId, y: ExprId) -> Option<Vec<u8>> {
        // short-circuit logic
        if matches!(op, BinOp::And | BinOp::Or) {
            let a = *self.eval(b, env, x)?.first()? & 1;
            if (op == BinOp::And && a == 0) || (op == BinOp::Or && a == 1) {
                return Some(vec![a]);
            }
            let c = *self.eval(b, env, y)?.first()? & 1;
            return Some(vec![c]);
        }
        let xt = b.ty(x);
        let av = self.eval(b, env, x)?;
        let bv = self.eval(b, env, y)?;
        self.binary_values(op, &av, xt, &bv, b.ty(y))
    }

    fn binary_values(&mut self, op: BinOp, av: &[u8], xt: TyId, bv: &[u8], yt: TyId) -> Option<Vec<u8>> {
        if let TyKind::Float(_) = self.kind(xt) {
            return None;
        }
        let (n, s) = self.int_of(xt)?;
        let (nq, sq) = self.int_of(yt)?;
        if av.len() != n || bv.len() != nq { return None; }
        let cmp = |r: bool| Some(vec![r as u8]);
        if n == 16 {
            let pu = u128::from_le_bytes(av.try_into().ok()?);
            let pi = pu as i128;
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                let qi = load_int(bv, nq, sq);
                if qi < 0 || qi >= 128 { return None; }
                let sh = qi as u32;
                let r = match (op, s) {
                    (BinOp::Shl, _) => (pu << sh).to_le_bytes(),
                    (BinOp::Shr, true) => (pi >> sh).to_le_bytes(),
                    (BinOp::Shr, false) => (pu >> sh).to_le_bytes(),
                    _ => unreachable!(),
                };
                return Some(r.to_vec());
            }
            if nq != 16 { return None; }
            let qu = u128::from_le_bytes(bv.try_into().ok()?);
            let qi = qu as i128;
            let bytes = match (op, s) {
                (BinOp::Eq, _) => return cmp(pu == qu),
                (BinOp::Ne, _) => return cmp(pu != qu),
                (BinOp::Lt, true) => return cmp(pi < qi),
                (BinOp::Lt, false) => return cmp(pu < qu),
                (BinOp::Le, true) => return cmp(pi <= qi),
                (BinOp::Le, false) => return cmp(pu <= qu),
                (BinOp::Gt, true) => return cmp(pi > qi),
                (BinOp::Gt, false) => return cmp(pu > qu),
                (BinOp::Ge, true) => return cmp(pi >= qi),
                (BinOp::Ge, false) => return cmp(pu >= qu),
                (BinOp::Add, true) => pi.checked_add(qi)?.to_le_bytes(),
                (BinOp::Add, false) => pu.checked_add(qu)?.to_le_bytes(),
                (BinOp::Sub, true) => pi.checked_sub(qi)?.to_le_bytes(),
                (BinOp::Sub, false) => pu.checked_sub(qu)?.to_le_bytes(),
                (BinOp::Mul, true) => pi.checked_mul(qi)?.to_le_bytes(),
                (BinOp::Mul, false) => pu.checked_mul(qu)?.to_le_bytes(),
                (BinOp::Div, true) => pi.checked_div(qi)?.to_le_bytes(),
                (BinOp::Div, false) => pu.checked_div(qu)?.to_le_bytes(),
                (BinOp::Rem, true) => pi.checked_rem(qi)?.to_le_bytes(),
                (BinOp::Rem, false) => pu.checked_rem(qu)?.to_le_bytes(),
                (BinOp::BitAnd, _) => (pu & qu).to_le_bytes(),
                (BinOp::BitOr, _) => (pu | qu).to_le_bytes(),
                (BinOp::BitXor, _) => (pu ^ qu).to_le_bytes(),
                (BinOp::And | BinOp::Or | BinOp::Shl | BinOp::Shr, _) => unreachable!(),
            };
            return Some(bytes.to_vec());
        }
        if n > 16 {
            return None;
        }
        let p = load_int(av, n, s);
        let q = load_int(bv, nq, sq);
        let (pi, qi) = (p as i128, q as i128);
        // N:rustc_mir_build/src/builder/expr/as_rvalue.rs:533-589: both / and %
        // reject MIN/-1 regardless of the body's overflow policy.
        if s && matches!(op, BinOp::Div | BinOp::Rem) && qi == -1 && pi == -(1i128 << (n * 8 - 1)) { return None; }
        let r: i128 = match op {
            BinOp::Eq => return cmp(p == q),
            BinOp::Ne => return cmp(p != q),
            BinOp::Lt => return cmp(if s { pi < qi } else { p < q }),
            BinOp::Le => return cmp(if s { pi <= qi } else { p <= q }),
            BinOp::Gt => return cmp(if s { pi > qi } else { p > q }),
            BinOp::Ge => return cmp(if s { pi >= qi } else { p >= q }),
            BinOp::Add => pi.checked_add(qi)?,
            BinOp::Sub => pi.checked_sub(qi)?,
            BinOp::Mul => pi.checked_mul(qi)?,
            BinOp::Div => {
                if qi == 0 {
                    return None;
                }
                pi.checked_div(qi)?
            }
            BinOp::Rem => {
                if qi == 0 || (s && pi == -(1i128 << (n * 8 - 1)) && qi == -1) {
                    return None;
                }
                pi.checked_rem(qi)?
            }
            BinOp::BitAnd => pi & qi,
            BinOp::BitOr => pi | qi,
            BinOp::BitXor => pi ^ qi,
            BinOp::Shl | BinOp::Shr => {
                if qi < 0 || qi >= (n * 8) as i128 {
                    return None;
                }
                if op == BinOp::Shl {
                    // bits shifted out are dropped (only the shift amount can overflow)
                    let m = if n >= 16 { u128::MAX } else { (1u128 << (n * 8)) - 1 };
                    (((p as u128) << qi) & m) as i128
                } else if s {
                    pi >> qi
                } else {
                    ((p as u128) >> qi) as i128
                }
            }
            BinOp::And | BinOp::Or => unreachable!(),
        };
        let r = if matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr) { wrap(r, n, s) } else { r };
        if !fits(r, n, s) {
            return None;
        }
        Some(store_int(r, n))
    }

    /// A fieldless variant's path cast to an integer: its discriminant (lower::variant_cast_discr),
    /// the explicit discriminant constant read as any constant is, plus the variant's offset. No
    /// enum value is built, so no layout is asked for. None: not such a cast.
    fn variant_cast(&mut self, b: &Body, x: ExprId, t: TyId) -> Option<Option<Vec<u8>>> {
        if !matches!(self.kind(t), TyKind::Int(_)) {
            return None;
        }
        let ast = &self.u.prog.files[b.file as usize].ast;
        let x = crate::lit::strip_paren(ast, x);
        if !matches!(ast.expr(x).kind(), ExprKind::Path(_)) {
            return None;
        }
        let Some(&Res::Def(d)) = b.res.get(&x.0) else { return None };
        let (explicit, offset, rt) = crate::lower::variant_cast_discr(self.u, d, b.ty(x))?;
        let (n, signed) = self.int_of(rt)?;
        let base = match explicit {
            Some(c) => match self.const_data(c, Vec::new()) {
                Some(a) => load_int(unsafe { std::slice::from_raw_parts(a as *const u8, n) }, n, signed),
                None => return Some(None),
            },
            None => 0,
        };
        let repr = store_int(base.wrapping_add(offset as i128), n);
        Some(self.cast(&repr, rt, t))
    }

    fn cast(&mut self, v: &[u8], from: TyId, to: TyId) -> Option<Vec<u8>> {
        let (fk, tk) = (self.kind(from), self.kind(to));
        match (&fk, &tk) {
            (TyKind::FnDef(..), TyKind::FnPtr(..) | TyKind::Ptr(..)) => self.fn_pointer(from),
            (TyKind::Int(_), TyKind::Ptr(_, inner)) if !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, *inner) => {
                let (n, s) = self.int_of(from)?;
                Some(store_int(load_int(v, n, s), 8))
            }
            (TyKind::Ptr(..) | TyKind::Ref(..) | TyKind::FnPtr(..), TyKind::Ptr(..)) if self.size(from) == self.size(to) => Some(v.to_vec()),
            (TyKind::Ptr(..), TyKind::Ptr(_, inner)) if v.len() == 16 && !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, *inner) => Some(v.get(..8)?.to_vec()),
            (TyKind::Int(_) | TyKind::Bool | TyKind::Char, TyKind::Int(_)) => {
                let (n, s) = self.int_of(from)?;
                let x = load_int(v, n, s);
                let (m, _) = self.int_of(to)?;
                Some(store_int(x as i128, m))
            }
            (TyKind::Int(_), TyKind::Char) => {
                // only `u8 as char` is a valid cast
                let (n, s) = self.int_of(from)?;
                if n != 1 || s {
                    return None;
                }
                Some((v[0] as u32).to_le_bytes().to_vec())
            }
            (TyKind::Adt(d, _, _), TyKind::Int(_)) => {
                // a fieldless enum's discriminant
                let adt = self.u.tcx.adts.get(d).cloned()?;
                if !adt.is_enum || adt.variants.iter().any(|x| !x.fields.is_empty()) {
                    return None;
                }
                let l = self.layout(from);
                if l.uninhabited { return None; }
                let disc = match l.tag {
                    Some((toff, relax_backend::rir::Mem::Int(tn, ts))) => {
                        let raw = load_int(v.get(toff as usize..(toff + tn as u32) as usize)?, tn as usize, ts);
                        crate::lower::decode_tag_const(self.u, raw, &l, &adt)?
                    }
                    None => match l.enc {
                        crate::layout::TagEnc::Single(vi) => adt.discriminant_for_variant(&self.u.tcx, &self.u.prog, vi)?.signed_value(),
                        _ => return None,
                    },
                    _ => return None,
                };
                let (m, _) = self.int_of(to)?;
                Some(store_int(disc, m))
            }
            _ if fk == tk => Some(v.to_vec()),
            _ => None,
        }
    }

    /// The address of constant `d`'s value: already evaluated, or evaluated here. Never
    /// compiles anything: a constant outside the subset fails the evaluation that uses it,
    /// which then runs as code, the way it did before (its own const uses resolved there).
    fn const_data(&mut self, d: crate::program::DefId, args: Vec<TyId>) -> Option<u64> {
        let u = &mut *self.u;
        let (d, args) = if u.prog.def(d).kind == DefKind::AssocConst && u.prog.def(u.prog.def(d).parent).kind == DefKind::Trait {
            let instance = u.tcx.resolve_instance_raw(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, &args).expect("established instance dispatch");
            let relax_types::instance::InstanceKind::Item(d) = instance.def else { panic!("non-item associated const") };
            (d, instance.compact_args(&u.tcx))
        } else {
            (d, args)
        };
        if let Some(&a) = u.consts.get(&(d, args.clone())) {
            crate::jit::cert_note_value(u, d, &args);
            return Some(a);
        }
        if crate::jit::refuses_tainted(u, d) { return None; }
        if u.const_failed.contains(&(d, args.clone())) || self.depth >= CALL_DEPTH {
            return None;
        }
        // Nested CTFE used to bypass the persistent value cache even when the
        // outer initializer came from a warm program.
        if let Some(a) = unsafe { crate::cache::const_value(u as *mut Unit, d, &args) } {
            u.put_const(d, args, a);
            return Some(a);
        }
        let t = u.tcx.tys.subst_erasing_regions(u.tcx.const_ty(&u.prog, d)?, &args);
        // a constant that reads itself, directly or through others, is outside the subset (the
        // code path reports the cycle); each nested evaluation has a Ctx of its own, so
        // `depth` alone does not bound this recursion
        // (and nesting is bounded: each nested evaluation has a Ctx of its own, so `depth` alone does not
        // stop `C<T>` reading `C<Option<T>>` reading ...)
        let limit = u.prog.crates[u.prog.def(d).krate as usize].recursion_limit as usize;
        if CONSTS_READING.try_with(|c| c.borrow().len() >= limit || c.borrow().iter().any(|(cd, ca)| *cd == d && *ca == args)).unwrap_or(false) {
            return None;
        }
        struct Pop;
        impl Drop for Pop { fn drop(&mut self) { let _ = CONSTS_READING.try_with(|c| { c.borrow_mut().pop(); }); } }
        let _ = CONSTS_READING.try_with(|c| c.borrow_mut().push((d, args.clone())));
        self.depth += 1;
        let cert = crate::jit::CertGuard::begin(crate::jit::FnKey::Inst(d, args.clone()));
        let bytes = { let _pop = Pop; eval_bytes(self.u, d, &args) };
        self.depth -= 1;
        let bytes = bytes?;
        // Allocate into the unit's data arena only once CTFE succeeds so fallbacks do not
        // permanently consume bump-allocated data memory or register phantom symbols.
        let l = self.u.layout_of(t);
        let buf = if bytes.is_empty() {
            self.u.data(&[0u8], l.align.max(8) as u64, crate::syms::DataKind::Typed(t))
        } else {
            self.u.data(&bytes, l.align.max(8) as u64, crate::syms::DataKind::Typed(t))
        };
        self.u.syms.set_data_name(buf, crate::jit::const_name(self.u, d, &args));
        let cert = cert.finish();
        zero_undefined(self.u, t, buf);
        self.u.syms.set_data_kind(buf, crate::syms::DataKind::Typed(t));
        if let Some(mut cache) = self.u.cache.take() {
            cache.record_const(self.u, d, &args, buf, &cert);
            self.u.cache = Some(cache);
        }
        let u = &mut *self.u;
        crate::zone_alloc::kept_with(|| u.const_certs.insert((d, args.clone()), cert));
        self.u.put_const(d, args, buf);
        Some(buf)
    }

    fn field_index(&self, t: TyId, vi: u32, name: u32) -> Option<u32> {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            let a = self.u.tcx.adts.get(d)?;
            let v = a.variants.get(vi as usize)?;
            for (i, f) in v.fields.iter().enumerate() {
                if f.name == name {
                    return Some(i as u32);
                }
            }
        }
        None
    }

    fn struct_field_off(&mut self, t: TyId, fi: u32) -> Option<u32> {
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).cloned()?,
            _ => return None,
        };
        if adt.is_enum {
            return None;
        }
        if adt.is_union {
            return Some(0);
        }
        self.layout(t).fields.get(fi as usize).copied()
    }

    /// A struct / enum value of variant `vi` with the given field values (unset bytes zero).
    fn build_adt(&mut self, t: TyId, vi: u32, vals: Vec<(u32, Vec<u8>)>) -> Option<Vec<u8>> {
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).cloned()?,
            _ => return None,
        };
        let l = self.layout(t);
        if l.uninhabited {
            return None;
        }
        let mut out = vec![0u8; l.size as usize];
        if adt.is_union {
            if vals.len() != 1 {
                return None;
            }
            put(&mut out, 0, &vals[0].1)?;
            return Some(out);
        }
        let nf = adt.variants.get(vi as usize)?.fields.len();
        if vals.len() != nf {
            // every field must be given (no `..base`, no partial values)
            return None;
        }
        for (fi, v) in vals {
            let off = if adt.is_enum { *l.variant_fields.get(vi as usize)?.get(fi as usize)? } else { *l.fields.get(fi as usize)? };
            put(&mut out, off as usize, &v)?;
        }
        if adt.is_enum {
            // the tag (lower::emit_store_disc)
            if let Some((toff, relax_backend::rir::Mem::Int(tn, _))) = l.tag {
                let tv = match l.enc {
                    crate::layout::TagEnc::Direct => Some(adt.tag_for_variant(&self.u.tcx, &self.u.prog, vi)?.val),
                    crate::layout::TagEnc::Single(_) => None,
                    crate::layout::TagEnc::Niche { untagged, lo, start, .. } => {
                        if vi == untagged {
                            None
                        } else {
                            Some(start.wrapping_add((vi - lo) as u128))
                        }
                    }
                };
                if let Some(tv) = tv {
                    put(&mut out, toff as usize, &tv.to_le_bytes()[..tn as usize])?;
                }
            } else if l.tag.is_some() {
                return None;
            }
        }
        Some(out)
    }

    /// A call of a `const fn` over the subset, including by-value and shared receivers.
    fn call_const_fn(&mut self, d: crate::program::DefId, mut gargs: Vec<TyId>, args: Vec<Vec<u8>>, t: TyId) -> Option<Vec<u8>> {
        if self.depth >= CALL_DEPTH {
            if self.trace { self.reason = Some(format!("const call depth exhausted in {}", self.u.prog.def_path(d))); }
            return None;
        }
        let def = self.u.prog.def(d);
        if def.kind == DefKind::ForeignFn && self.u.is_intrinsic(d) {
            let name = self.u.prog.name(d).to_string();
            match name.as_str() {
                "slice_len" if args.len() == 1 => return Some(args[0].get(8..16)?.to_vec()),
                "slice_ptr" if args.len() == 1 => return Some(args[0].get(..8)?.to_vec()),
                "str_as_bytes" if args.len() == 1 && args[0].len() == 16 => return Some(args[0].clone()),
                "slice_from_raw" | "slice_from_raw_mut" | "str_from_raw" if args.len() == 2 && args[0].len() == 8 && args[1].len() == 8 => {
                    let mut out = Vec::with_capacity(16);
                    out.extend_from_slice(&args[0]);
                    out.extend_from_slice(&args[1]);
                    return Some(out);
                }
                "zeroed" if args.is_empty() => {
                    let sz = self.size(t) as usize;
                    return Some(vec![0u8; sz]);
                }
                "null_mut" if args.is_empty() => return Some(0u64.to_le_bytes().to_vec()),
                "forget" if args.len() == 1 => return Some(Vec::new()),
                "black_box" if args.len() == 1 => return Some(args[0].clone()),
                "transmute" if args.len() == 1 && args[0].len() == self.size(t) as usize => return Some(args[0].clone()),
                "overflow_checks" if args.is_empty() => return Some(vec![1u8]),
                "needs_drop" if args.is_empty() => {
                    let ty = *gargs.first()?;
                    let nd = self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), ty);
                    return Some(vec![nd as u8]);
                }
                "is_copy" if args.is_empty() => {
                    let ty = *gargs.first()?;
                    let c = self.u.is_copy(ty);
                    return Some(vec![c as u8]);
                }
                "is_freeze" if args.is_empty() => {
                    let ty = *gargs.first()?;
                    let f = self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), ty);
                    return Some(vec![f as u8]);
                }
                "is_primitive_scalar" if args.is_empty() => {
                    let ty = *gargs.first()?;
                    let p = matches!(self.kind(ty), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char);
                    return Some(vec![p as u8]);
                }
                "ptr_is_null" if args.len() == 1 && args[0].len() >= 8 => {
                    return Some(vec![(rd_u64(&args[0], 0)? == 0) as u8]);
                }
                "ptr_add" | "ptr_add_mut" | "ptr_sub" | "arith_offset" if args.len() == 2 => {
                    let elem = *gargs.first()?;
                    let es = self.size(elem) as u64;
                    let base = rd_u64(&args[0], 0)?;
                    let count = rd_u64(&args[1], 0)?;
                    let addr = match name.as_str() {
                        "ptr_sub" => base.wrapping_sub(count.wrapping_mul(es)),
                        "arith_offset" => base.wrapping_add_signed((count as i64).wrapping_mul(es as i64)),
                        _ => base.wrapping_add(count.wrapping_mul(es)),
                    };
                    return Some(addr.to_le_bytes().to_vec());
                }
                "ptr_offset_from" if args.len() == 2 => {
                    let elem = *gargs.first()?;
                    let es = self.size(elem) as i64;
                    if es == 0 { return None; }
                    let p = rd_u64(&args[0], 0)? as i64;
                    let origin = rd_u64(&args[1], 0)? as i64;
                    return Some(((p.wrapping_sub(origin)) / es).to_le_bytes().to_vec());
                }
                "ptr_read" if args.len() == 1 => {
                    let p = rd_u64(&args[0], 0)?;
                    if p == 0 { return None; }
                    let n = self.size(t) as usize;
                    let mut out = vec![0u8; n];
                    unsafe { std::ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), n) };
                    return Some(out);
                }
                "discriminant_value" if args.len() == 1 => {
                    let elem = *gargs.first()?;
                    let p = rd_u64(&args[0], 0)?;
                    if p == 0 { return None; }
                    let n = self.size(elem) as usize;
                    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n) };
                    let disc = match self.kind(elem) {
                        TyKind::Adt(ad, _, _) => {
                            let adt = self.u.tcx.adts.get(&ad)?.clone();
                            if !adt.is_enum {
                                0i64
                            } else {
                                let vi = self.enum_variant_index(bytes, elem)?;
                                adt.discriminant_for_variant(&self.u.tcx, &self.u.prog, vi)?.signed_value() as i64
                            }
                        }
                        _ => 0i64,
                    };
                    return Some(disc.to_le_bytes().to_vec());
                }
                "ctpop" | "ctlz" | "cttz" | "bswap" | "bitreverse" if args.len() == 1 => {
                    let ty = *gargs.first()?;
                    let (n, _) = self.int_of(ty)?;
                    if args[0].len() != n { return None; }
                    let mut raw = [0u8; 16];
                    raw[..n].copy_from_slice(&args[0]);
                    let v = u128::from_le_bytes(raw);
                    let bits = (n * 8) as u32;
                    return match name.as_str() {
                        "ctpop" => Some(v.count_ones().to_le_bytes().to_vec()),
                        "ctlz" => Some((v.leading_zeros() - (128 - bits)).to_le_bytes().to_vec()),
                        "cttz" => Some(v.trailing_zeros().min(bits).to_le_bytes().to_vec()),
                        "bswap" => {
                            let mut out = args[0].clone();
                            out.reverse();
                            Some(out)
                        }
                        "bitreverse" => {
                            let rev = v.reverse_bits() >> (128 - bits);
                            Some(rev.to_le_bytes()[..n].to_vec())
                        }
                        _ => unreachable!(),
                    };
                }
                "mul_hi" if args.len() == 2 => {
                    let ty = *gargs.first()?;
                    let (n, signed) = self.int_of(ty)?;
                    if n != 8 || args[0].len() != 8 || args[1].len() != 8 { return None; }
                    let a = u64::from_le_bytes(args[0].as_slice().try_into().ok()?);
                    let b = u64::from_le_bytes(args[1].as_slice().try_into().ok()?);
                    let hi = if signed {
                        (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64
                    } else {
                        (((a as u128) * (b as u128)) >> 64) as u64
                    };
                    return Some(hi.to_le_bytes().to_vec());
                }
                "size_of_val" | "align_of_val" if args.len() == 1 => {
                    let ty = *gargs.first()?;
                    let v: u64 = match self.kind(ty) {
                        TyKind::Slice(et) => {
                            let l = self.layout(et);
                            if name == "align_of_val" { l.align as u64 }
                            else { rd_u64(&args[0], 8)?.checked_mul(crate::layout::round_up(l.size, l.align) as u64)? }
                        }
                        TyKind::Str => {
                            if name == "align_of_val" { 1 } else { rd_u64(&args[0], 8)? }
                        }
                        _ if !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, ty) => {
                            let l = self.layout(ty);
                            if name == "align_of_val" { l.align as u64 } else { crate::layout::round_up(l.size, l.align) as u64 }
                        }
                        _ => return None,
                    };
                    return Some(v.to_le_bytes().to_vec());
                }
                _ => {}
            }
            if matches!(name.as_str(), "from_bits_f32" | "from_bits_f64" | "to_bits_f32" | "to_bits_f64") && args.len() == 1 && args[0].len() == self.size(t) as usize {
                return Some(args[0].clone());
            }
            let value = match name.as_str() {
                // (a type of 4 GiB or more: its exact size; a SizeOverflow is the JIT path's error)
                "size_of" if args.is_empty() && self.u.is_too_big(*gargs.first()?) => self.u.saturated_size(*gargs.first()?)?,
                "size_of" if args.is_empty() => {
                    let l = self.layout(*gargs.first()?);
                    crate::layout::round_up(l.size, l.align) as u64
                }
                "align_of" if args.is_empty() => self.layout(*gargs.first()?).align as u64,
                _ => return None,
            };
            return Some(value.to_le_bytes().to_vec());
        }
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
            return None;
        }
        let ast = &self.u.prog.files[def.file as usize].ast;
        match &ast.item(def.item).kind {
            ItemKind::Fn(sig, _, _) if ast.fn_sig(*sig).konst && !ast.fn_sig(*sig).variadic => {}
            _ => return None,
        }
        // const fn bodies are checked once per unit (each constant's evaluation used to check
        // them again: AtomicU32::new 1,187 times in uizoo); a check that failed or waited for a
        // constant is not kept
        gargs.iter_mut().for_each(|t| *t = self.u.tcx.tys.erase_regions(*t));
        let key = (d, gargs.clone());
        let epoch = self.u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let cached = self.u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|x| x.0 == epoch).map(|x| x.1.clone());
        let body = match cached {
            Some(b) => b,
            None => {
                let b = check_quiet(self.u, d, &gargs)?;
                self.u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (epoch, b.clone()));
                b
            }
        };
        let bl = body.body?;
        // (the value is made of this body too: the certificate of the evaluation names it)
        crate::jit::cert_note_body(|| crate::jit::FnKey::Inst(d, gargs.clone()));
        let has_self = body.locals.first().is_some_and(|l| l.pat == u32::MAX && self.u.prog.syms.str(l.name) == "self");
        if body.param_pats.len() + usize::from(has_self) != args.len() {
            return None;
        }
        let mut env: Vec<Option<Vec<u8>>> = vec![None; body.locals.len()];
        let mut args = args.into_iter();
        if has_self {
            let v = args.next()?;
            if v.len() != self.size(body.locals[0].ty) as usize { return None; }
            env[0] = Some(v);
        }
        let sig = self.u.tcx.fn_sig(&self.u.prog, d)?;
        let param_tys: Vec<TyId> = sig.params(&self.u.tcx.tys).iter().map(|&pt| self.u.tcx.tys.subst_erasing_regions(pt, &gargs)).collect();
        let param_offset = usize::from(has_self);
        for (idx, (p, v)) in body.param_pats.iter().zip(args).enumerate() {
            let pty = *param_tys.get(idx + param_offset)?;
            if v.len() != self.size(pty) as usize { return None; }
            if !self.match_pat(&body, &mut env, *p, &v, pty)? {
                return None;
            }
        }
        if let Some(f) = self.u.prog.exec_profile_file(body.file) { f.note(crate::exec_profile::CTFE); }
        let saved_flow = self.flow.take();
        self.depth += 1;
        let r = self.block(&body, &mut env, bl);
        self.depth -= 1;
        let ret = match (r, self.flow.take()) {
            (Some(v), None) => Some(v),
            (None, Some(Flow::Return(v))) => Some(v),
            _ => None,
        };
        self.flow = saved_flow;
        let r = ret?;
        if r.len() != self.size(t) as usize {
            return None;
        }
        Some(r)
    }
}

fn load_int(v: &[u8], n: usize, signed: bool) -> i128 {
    let mut b = [0u8; 16];
    b[..n.min(v.len())].copy_from_slice(&v[..n.min(v.len())]);
    let raw = u128::from_le_bytes(b);
    if signed && n < 16 && (raw >> (n * 8 - 1)) & 1 == 1 {
        (raw | (u128::MAX << (n * 8))) as i128
    } else {
        raw as i128
    }
}

fn store_int(x: i128, n: usize) -> Vec<u8> {
    x.to_le_bytes()[..n].to_vec()
}

/// x reduced to n bytes, read back with the signedness (bit operations never overflow)
fn wrap(x: i128, n: usize, signed: bool) -> i128 {
    let b = store_int(x, n);
    load_int(&b, n, signed)
}

fn fits(x: i128, n: usize, signed: bool) -> bool {
    if n >= 16 {
        return signed || x >= 0;
    }
    let bits = (n * 8) as u32;
    if signed {
        x >= -(1i128 << (bits - 1)) && x < (1i128 << (bits - 1))
    } else {
        x >= 0 && x < (1i128 << bits)
    }
}
