// ported from N:rustc_const_eval/src/interpret/operator.rs @8d1a764 (round-30 restricted scalar folding)
//! Constant-folding fast path. Expressions beyond folding are evaluated through
//! the const_eval_resolve provider by compiling and running their initializer.

use crate::ast::{BinOp, ExprId, ExprKind, LitKind, UnOp};
use crate::program::{DefKind, Program};
use crate::tcx::Tcx;

/// An integer literal's value: its digits (underscores aside) after a `0x`/`0o`/`0b` prefix,
/// up to its suffix. None: no digits, a digit outside its radix, or more than 128 bits.
pub fn parse_int_lit(text: &str) -> Option<u128> {
    let mut chars = text.bytes().filter(|&c| c != b'_').peekable();
    let (mut radix, mut any) = (10, false);
    if chars.next_if_eq(&b'0').is_some() {
        match chars.peek() {
            Some(b'x') => radix = 16,
            Some(b'o') => radix = 8,
            Some(b'b') => radix = 2,
            _ => any = true,
        }
        if !any { chars.next(); }
    }
    let mut value: u128 = 0;
    for c in chars {
        if !(if radix == 16 { c.is_ascii_hexdigit() } else { c.is_ascii_digit() }) { break; }
        value = value.checked_mul(radix as u128)?.checked_add((c as char).to_digit(radix)? as u128)?;
        any = true;
    }
    any.then_some(value)
}

/// Integer suffix of a literal (`u8`, `usize`...), if any.
pub fn int_suffix(text: &str) -> Option<&str> {
    let hex = text.starts_with("0x");
    for suf in ["u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64"] {
        if text.ends_with(suf) {
            // hex digits can end in `f32`-like text only if that is a real suffix: rare, accept
            if hex && suf.starts_with('f') {
                continue;
            }
            return Some(suf);
        }
    }
    None
}

/// Round-30 design, N:rustc_const_eval/src/interpret/operator.rs:114-240:
/// fold only operations whose operand types are known: from the declared scalar
/// type, or, for a cast's operand and a type-relative constant path, from the
/// constant's typeck. Calls use the typed executable provider; named and
/// associated constants recurse through const_eval_resolve.
pub(crate) fn eval_query_expr(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx,
    file: u32, module: u32, e: ExprId, ty: crate::types::TyId,
) -> Option<i128> {
    use crate::types::TyKind;
    let f = &prog.files[file as usize];
    let ex = f.ast.expr(e);
    let (bytes, signed) = match tcx.tys.kind(ty) {
        TyKind::Int(p) => tcx.tys.int_info(*p),
        TyKind::Bool => (1, false),
        TyKind::Char => (4, false),
        _ => return None,
    };
    let boolean = matches!(tcx.tys.kind(ty), TyKind::Bool);
    let integral = matches!(tcx.tys.kind(ty), TyKind::Int(_));
    let bits = bytes * 8;
    let mask = u128::MAX >> (128 - bits);
    let fits = |v: i128| wrap_int(v, bytes, signed) == v;
    match &ex.kind() {
        ExprKind::Paren(x) => eval_query_expr(cx, prog, tcx, file, module, *x, ty),
        ExprKind::Block(block, _) | ExprKind::ConstBlock(block) => match f.ast.stmts(*block) {
            [crate::ast::Stmt::Expr(false, x)] => eval_query_expr(cx, prog, tcx, file, module, *x, ty),
            _ => None,
        },
        ExprKind::Lit(LitKind::Int) if integral => {
            let text = std::str::from_utf8(f.bytes(ex.lo, f.ast.expr_hi(e))).ok()?;
            if let Some(suffix) = int_suffix(text) {
                if prim_int(&tcx.tys, suffix) != Some((bytes, signed)) { return None; }
            }
            let value = parse_int_lit(text)?;
            let max = if signed { mask >> 1 } else { mask };
            if value > max { return None; }
            Some(value as i128)
        }
        ExprKind::Lit(LitKind::Bool(value)) if boolean => Some(*value as i128),
        ExprKind::Lit(LitKind::Char) if matches!(tcx.tys.kind(ty), TyKind::Char) => {
            let text = std::str::from_utf8(f.bytes(ex.lo, f.ast.expr_hi(e))).ok()?;
            Some(crate::lit::unescape_str(text).chars().next()? as i128)
        }
        ExprKind::Unary(UnOp::Neg, x) if integral && signed => {
            // Negative literals include MIN; THIR folds their sign into the literal.
            let mut literal = *x;
            while let ExprKind::Paren(inner) = f.ast.expr(literal).kind() { literal = inner; }
            let operand = f.ast.expr(literal);
            if matches!(operand.kind(), ExprKind::Lit(LitKind::Int)) {
                let text = std::str::from_utf8(f.bytes(operand.lo, f.ast.expr_hi(literal))).ok()?;
                if let Some(suffix) = int_suffix(text) {
                    if prim_int(&tcx.tys, suffix) != Some((bytes, signed)) { return None; }
                }
                let value = parse_int_lit(text)?;
                if value > (1u128 << (bits - 1)) { return None; }
                return Some(wrap_int((value as i128).wrapping_neg(), bytes, true));
            }
            let value = eval_query_expr(cx, prog, tcx, file, module, *x, ty)?.checked_neg()?;
            if fits(value) { Some(value) } else { None }
        }
        ExprKind::Unary(UnOp::Not, x) if boolean || integral => {
            let value = eval_query_expr(cx, prog, tcx, file, module, *x, ty)?;
            Some(if boolean { value ^ 1 } else { wrap_int(!value, bytes, signed) })
        }
        ExprKind::Binary(op, a, b) if integral || boolean => {
            let a = eval_query_expr(cx, prog, tcx, file, module, *a, ty)?;
            let b = eval_query_expr(cx, prog, tcx, file, module, *b, ty)?;
            if boolean {
                return match op {
                    BinOp::BitAnd | BinOp::And => Some(a & b),
                    BinOp::BitOr | BinOp::Or => Some(a | b),
                    BinOp::BitXor => Some(a ^ b),
                    _ => None,
                };
            }
            let value = match op {
                BinOp::BitAnd => a & b,
                BinOp::BitOr => a | b,
                BinOp::BitXor => a ^ b,
                BinOp::Shl | BinOp::Shr => {
                    if b < 0 || b >= bits as i128 { return None; }
                    return Some(wrap_int(if *op == BinOp::Shl { a << b }
                        else if signed { a >> b } else { ((a as u128) >> b) as i128 }, bytes, signed));
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                    if signed {
                        if matches!(op, BinOp::Div | BinOp::Rem) && b == -1 && a == wrap_int(1i128 << (bits - 1), bytes, true) { return None; }
                        match op {
                            BinOp::Add => a.checked_add(b)?, BinOp::Sub => a.checked_sub(b)?,
                            BinOp::Mul => a.checked_mul(b)?, BinOp::Div => a.checked_div(b)?,
                            BinOp::Rem => a.checked_rem(b)?, _ => unreachable!(),
                        }
                    } else {
                        let (a, b) = (a as u128, b as u128);
                        let result = match op {
                            BinOp::Add => a.checked_add(b)?, BinOp::Sub => a.checked_sub(b)?,
                            BinOp::Mul => a.checked_mul(b)?, BinOp::Div => a.checked_div(b)?,
                            BinOp::Rem => a.checked_rem(b)?, _ => unreachable!(),
                        };
                        if result > mask { return None; }
                        result as i128
                    }
                }
                _ => return None,
            };
            if fits(value) { Some(value) } else { None }
        }
        // `Enum::Variant as int` of a fieldless variant is its discriminant (rustc's cast of an
        // enum value reads the discriminant): the value of that variant alone, so an enum may
        // name the discriminants of its own variants (`Y = Foo::X as isize - 3`). Any other
        // integer, `bool` or `char` operand folds at the type its owner's typeck gave it, then
        // truncates or extends as `as` does (`(Self::BITS / 8) as usize`).
        ExprKind::Cast(x, _) if integral => {
            let mut inner = *x;
            while let ExprKind::Paren(i) = f.ast.expr(inner).kind() { inner = i; }
            if let Some(discr) = variant_discriminant(prog, tcx, file, module, inner) {
                return Some(wrap_int(discr, bytes, signed));
            }
            let from = typed(cx, prog, tcx, file, |body, _| body.has_expr(inner).then(|| body.ty(inner)))?;
            if !matches!(tcx.tys.kind(from), TyKind::Int(_) | TyKind::Bool | TyKind::Char) { return None; }
            Some(wrap_int(eval_query_expr(cx, prog, tcx, file, module, inner, from)?, bytes, signed))
        }
        ExprKind::Path(path) if path.no_qself() => {
            let segments = crate::program::path_segs(prog, file, path);
            if segments.is_empty() { return None; }
            if !path.global() && segments.len() == 1 {
                let frame = cx.state.const_generic_frame.borrow();
                if let Some((_, env, args)) = frame.as_ref() {
                    if let Some(index) = env.names.iter().position(|n| *n == segments[0].1) {
                        if let Some(arg) = args.get(index) {
                            if let TyKind::Const(ct) = tcx.tys.kind(*arg) {
                                if let Some(value) = ct.try_to_value(&tcx.tys) {
                                    if value.ty != ty { return None; }
                                    let leaf = value.valtree.try_to_leaf(&tcx.tys)?;
                                    return Some(wrap_int(leaf.to_bits(leaf.size()) as i128, bytes, signed));
                                }
                                if matches!(tcx.tys.const_kind(*ct), crate::consts::ConstKind::Error) { return None; }
                                // an argument still unevaluated (an impl header's `{ u64::BYTE_LEN }`)
                                // folds as that constant
                                if let crate::consts::ConstKind::Alias(_, alias) = tcx.tys.const_kind(*ct) {
                                    let generic = crate::types::TypeFlags::HAS_TY_PARAM | crate::types::TypeFlags::HAS_NON_REGION_INFER;
                                    let def = alias.kind.def_id();
                                    if !tcx.tys.flags(*arg).intersects(generic) && tcx.type_of(prog, def).ok() == Some(ty) {
                                        if let Some(value) = const_value(cx, prog, tcx, def, tcx.tys.list(alias.args), bytes, signed) {
                                            return Some(value);
                                        }
                                    }
                                }
                            }
                        }
                        cx.state.const_too_generic.set(true);
                        return None;
                    }
                }
            }
            let def = if segments.len() == 1 {
                prog.lookup_in_scope(module, segments[0].1, false)
            } else {
                prog.resolve_mod_path(module, path.global(), &segments[..segments.len() - 1], false, false)
                    .and_then(|container| prog.lookup_in_container(container, segments[segments.len() - 1].1, false))
            };
            let Some(def) = def else { return typed_path(cx, prog, tcx, file, e, ty, bytes, signed) };
            if prog.def(def).kind != DefKind::Const || tcx.type_of(prog, def).ok()? != ty { return None; }
            const_value(cx, prog, tcx, def, &[], bytes, signed)
        }
        ExprKind::Path(_) => typed_path(cx, prog, tcx, file, e, ty, bytes, signed),
        _ => None,
    }
}

/// The discriminant of the fieldless enum variant that `e`, a path, names.
fn variant_discriminant(prog: &Program, tcx: &Tcx, file: u32, module: u32, e: ExprId) -> Option<i128> {
    let ExprKind::Path(path) = &prog.files[file as usize].ast.expr(e).kind() else { return None };
    if !path.no_qself() { return None; }
    let segments = crate::program::path_segs(prog, file, path);
    if segments.len() < 2 { return None; }
    let container = prog.resolve_mod_path(module, path.global(), &segments[..segments.len() - 1], false, false)?;
    let variant = prog.lookup_in_container(container, segments[segments.len() - 1].1, false)?;
    let vd = prog.def(variant);
    if vd.kind != DefKind::Variant { return None; }
    let adt = tcx.adts.get(&vd.parent)?;
    if !adt.is_enum() || adt.variants.get(vd.sub as usize)?.shape != 0 { return None; }
    Some(adt.discriminant_for_variant(tcx, prog, vd.sub)?.signed_value())
}

/// A type-relative path (`Self::BITS`, `u64::BYTE_LEN`, `<T as Tr>::C`): the constant the
/// typeck of the constant being folded resolved it to, under the arguments that typeck inferred.
fn typed_path(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, file: u32, e: ExprId, ty: crate::types::TyId,
    bytes: u32, signed: bool) -> Option<i128> {
    let (def, args) = typed(cx, prog, tcx, file, |body, frame| {
        let Some(&crate::typeck::Res::Def(def)) = body.res.get(&e.0) else { return None };
        if !matches!(prog.def(def).kind, DefKind::Const | DefKind::AssocConst) || !body.has_expr(e)
            || tcx.tys.subst(body.ty(e), frame) != ty { return None; }
        let args = body.res_args.get(&e.0).map_or(&[][..], |l| tcx.tys.list(*l));
        Some((def, args.iter().map(|&t| tcx.tys.subst(t, frame)).collect::<Vec<_>>()))
    })?;
    let indices = tcx.generic_indices_of(prog, def);
    if args.len() != indices.types_consts.len() || args.iter().any(|&t| tcx.tys.has_infer(t)) { return None; }
    let regions = tcx.tys.intern_region_args(&vec![crate::types::RegionId::ERASED; indices.lifetimes.len()]);
    const_value(cx, prog, tcx, def, &tcx.complete_args(prog, def, &args, regions), bytes, signed)
}

/// `read` of the typeck of the constant being folded, with the frame's arguments for its
/// parameters. Its execution needs that typeck as well. None: no frame, an inline constant (its
/// enclosing body's typeck may be the one asking), an expression of another file, or a body
/// with errors (its evaluation is refused as tainted).
fn typed<T>(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, file: u32,
    read: impl FnOnce(&crate::typeck::Body, &[crate::types::TyId]) -> Option<T>) -> Option<T> {
    let (owner, args) = cx.state.const_generic_frame.borrow().as_ref().map(|(owner, _, args)| (*owner, args.clone()))?;
    if crate::type_queries::typeck_root_def_id(prog, owner) != owner { return None; }
    let body = tcx.typeck(prog, owner);
    if body.file != file || !body.errors.is_empty() { return None; }
    read(&body, &args)
}

/// The integer value of constant `def` under `args`. Fold-only evaluation reads no query value
/// (one may have come from running code), so it folds argument-free constants alone. An
/// associated constant selects its impl's item post-analysis, as rustc's try_evaluate_const
/// evaluates (a solver's erased mode cannot select).
fn const_value(cx: &crate::tcx::EvalCx<'_>, prog: &Program, tcx: &Tcx, def: crate::program::DefId,
    args: &[crate::consts::GenericArg], bytes: u32, signed: bool) -> Option<i128> {
    let typing_env = match prog.def(def).kind {
        DefKind::AssocConst => crate::tcx::TypingEnv { mode: crate::tcx::TypingMode::PostAnalysis, ..cx.typing_env },
        _ => cx.typing_env,
    };
    let value = if cx.state.fold_only.get() {
        if !args.is_empty() { return None; }
        crate::const_eval::fold_without_execution(tcx, prog, typing_env, def)?.ok()?
    } else { tcx.const_eval_resolve(prog, typing_env, def, args).ok()? };
    let leaf = value.try_to_leaf(&tcx.tys)?;
    Some(wrap_int(leaf.to_bits(leaf.size()) as i128, bytes, signed))
}

fn wrap_int(v: i128, bytes: u32, signed: bool) -> i128 {
    if bytes >= 16 {
        return v;
    }
    let bits = bytes * 8;
    let m = (1i128 << bits) - 1;
    let u = v & m;
    if signed && u >> (bits - 1) & 1 == 1 {
        u - (1i128 << bits)
    } else {
        u
    }
}

fn prim_int(tys: &crate::types::Types, text: &str) -> Option<(u32, bool)> {
    let p = crate::program::PRIMS.iter().find(|(n, _)| *n == text)?.1;
    match tys.int_info(p) {
        (0, _) => None,
        x => Some(x),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn integer_literals_parse_by_prefix_up_to_their_suffix() {
        use super::parse_int_lit as p;
        let cases: [(&str, Option<u128>); 16] = [
            ("0", Some(0)), ("00", Some(0)), ("1_000", Some(1000)), ("10u8", Some(10)), ("1e5", Some(1)), ("0e5", Some(0)),
            ("0x_ff_u8", Some(255)), ("0xFFi32", Some(255)), ("0X10", Some(0)), ("0o17", Some(15)), ("0b1010", Some(10)),
            ("0x", None), ("0b102", None), ("0o78", None), ("-5", None), ("340282366920938463463374607431768211456", None),
        ];
        for (text, value) in cases { assert_eq!(p(text), value, "{text}"); }
        assert_eq!(p("340282366920938463463374607431768211455"), Some(u128::MAX));
    }
}
