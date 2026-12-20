#![forbid(unsafe_code)]

//! Program link rules beyond interface type matching: uniform precision
//! agreement between stages, invariance pairing of built-ins, and the
//! GLSL ES 1.00 Appendix A.7 packing of uniforms and varyings into vectors.

use std::collections::HashMap;

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_check::{CheckedStruct, GlslType};

/// `MAX_VERTEX_UNIFORM_VECTORS` and `MAX_FRAGMENT_UNIFORM_VECTORS` of a WebGL context.
pub const WEBGL_MAX_UNIFORM_VECTORS: usize = 1024;
/// `MAX_VARYING_VECTORS` of a WebGL context.
pub const WEBGL_MAX_VARYING_VECTORS: usize = 30;

fn err(msg: String) -> GpuError {
    GpuError::ShaderCompile(msg)
}

/// The type whose default precision applies to `base`; `None` for types without precision.
fn precision_class(base: &GlslBaseType) -> Option<GlslBaseType> {
    match base {
        GlslBaseType::Float | GlslBaseType::Vec(_) | GlslBaseType::Mat(..) => Some(GlslBaseType::Float),
        GlslBaseType::Int | GlslBaseType::IVec(_) | GlslBaseType::Uint | GlslBaseType::UVec(_) => Some(GlslBaseType::Int),
        GlslBaseType::Void | GlslBaseType::Bool | GlslBaseType::BVec(_) | GlslBaseType::Struct(_) => None,
        sampler => Some(sampler.clone()),
    }
}

/// Effective precision of every scalar leaf of each uniform, in declaration order.
fn uniform_precisions(unit: &GlslUnit, is_vertex: bool) -> HashMap<&str, Vec<Option<GlslPrec>>> {
    let mut defaults: HashMap<GlslBaseType, GlslPrec> = HashMap::from([
        (GlslBaseType::Int, if is_vertex { GlslPrec::Highp } else { GlslPrec::Mediump }),
        (GlslBaseType::Sampler2d, GlslPrec::Lowp),
        (GlslBaseType::SamplerCube, GlslPrec::Lowp),
    ]);
    if is_vertex {
        defaults.insert(GlslBaseType::Float, GlslPrec::Highp);
    }
    let mut structs: HashMap<&str, Vec<Option<GlslPrec>>> = HashMap::new();
    let mut uniforms = HashMap::new();
    let leaves = |base: &GlslBaseType, explicit: Option<GlslPrec>, defaults: &HashMap<GlslBaseType, GlslPrec>, structs: &HashMap<&str, Vec<Option<GlslPrec>>>| match base {
        GlslBaseType::Struct(name) => structs.get(name.as_str()).cloned().unwrap_or_default(),
        _ => vec![precision_class(base).and_then(|class| explicit.or_else(|| defaults.get(&class).copied()))],
    };
    for decl in &unit.decls {
        match decl {
            GlslDecl::Precision(prec, base) => {
                if let Some(class) = precision_class(base) {
                    defaults.insert(class, *prec);
                }
            }
            GlslDecl::StructDef(sd) => {
                let sig = sd.fields.iter().flat_map(|f| leaves(&f.ty.base, f.prec, &defaults, &structs)).collect();
                structs.insert(&sd.name, sig);
            }
            GlslDecl::GlobalVar(v) if v.qualifiers.storage == GlslStorage::Uniform => {
                uniforms.insert(v.name.as_str(), leaves(&v.ty.base, v.qualifiers.prec, &defaults, &structs));
            }
            _ => {}
        }
    }
    uniforms
}

/// A uniform declared in both stages must have the same precision in both.
pub(crate) fn check_uniform_precisions(vertex: &GlslUnit, fragment: &GlslUnit) -> Result<(), GpuError> {
    let vs = uniform_precisions(vertex, true);
    let fs = uniform_precisions(fragment, false);
    match vs.iter().find(|(name, sig)| fs.get(*name).is_some_and(|other| other != *sig)) {
        Some((name, _)) => Err(err(format!("uniform '{name}' has mismatched precision between vertex and fragment stages"))),
        None => Ok(()),
    }
}

/// A fragment built-in may only be invariant when the vertex output it derives from is.
pub(crate) fn check_builtin_invariance(
    vs_invariant: &dyn Fn(&str) -> bool,
    fs_invariant: &dyn Fn(&str) -> bool,
) -> Result<(), GpuError> {
    for (fs_name, vs_name) in [("gl_FragCoord", "gl_Position"), ("gl_PointCoord", "gl_PointSize")] {
        if fs_invariant(fs_name) && !vs_invariant(vs_name) {
            return Err(err(format!("'{fs_name}' is invariant but '{vs_name}' is not")));
        }
    }
    Ok(())
}

/// Appends the `(components per row, rows)` blocks that `ty` occupies when packed.
fn packing_blocks(ty: &GlslType, count: usize, structs: &[CheckedStruct], out: &mut Vec<(u8, usize)>) {
    match ty {
        GlslType::Array(elem, n) => packing_blocks(elem, count * (*n).max(1) as usize, structs, out),
        GlslType::Struct(idx) => structs[*idx].fields.iter().for_each(|(_, ft)| packing_blocks(ft, count, structs, out)),
        GlslType::Vec(n) | GlslType::IVec(n) | GlslType::UVec(n) | GlslType::BVec(n) => out.push((*n, count)),
        // A mat2 takes two whole rows; other matrices take one row per column.
        GlslType::Mat(2, 2) => out.push((4, 2 * count)),
        GlslType::Mat(cols, rows) => out.push((*rows, *cols as usize * count)),
        GlslType::Void | GlslType::Sampler(_) => {}
        GlslType::Bool | GlslType::Int | GlslType::Uint | GlslType::Float => out.push((1, count)),
    }
}

/// Appendix A.7: whether `blocks` fit in `max_rows` four-component vectors.
fn fits(mut blocks: Vec<(u8, usize)>, max_rows: usize) -> bool {
    blocks.sort_by(|a, b| b.cmp(a));
    let rows_of = |cols: u8| blocks.iter().filter(move |b| b.0 == cols).map(|b| b.1);
    // Four- and three-component blocks own their rows; a three leaves one column free.
    let full: usize = rows_of(4).sum();
    let threes: usize = rows_of(3).sum();
    if full + threes > max_rows {
        return false;
    }
    let pair_rows = max_rows - full - threes;
    let mut free_pairs = [pair_rows, pair_rows];
    for rows in rows_of(2) {
        let Some(side) = free_pairs.iter_mut().find(|free| **free >= rows) else { return false };
        *side -= rows;
    }
    // Free single-column runs: beside the threes, and what the pairs left in each half-row.
    // The column beside the threes continues into the pair rows while no pair sits there.
    let mut runs = if free_pairs[1] == pair_rows {
        vec![free_pairs[0], free_pairs[0], pair_rows, threes + pair_rows]
    } else {
        vec![threes, free_pairs[0], free_pairs[0], free_pairs[1], free_pairs[1]]
    };
    for rows in rows_of(1) {
        let Some(run) = runs.iter_mut().filter(|run| **run >= rows).min() else { return false };
        *run -= rows;
    }
    true
}

/// Checks that the uniforms a stage uses, or the varyings a program uses, fit the vector limit.
pub(crate) fn check_packing(
    what: &str,
    vars: &[(&str, &GlslType)],
    structs: &[CheckedStruct],
    max_rows: usize,
) -> Result<(), GpuError> {
    let mut blocks = Vec::new();
    for (_, ty) in vars {
        packing_blocks(ty, 1, structs, &mut blocks);
    }
    if fits(blocks, max_rows) {
        Ok(())
    } else {
        Err(err(format!("{what} do not fit in {max_rows} vectors")))
    }
}
