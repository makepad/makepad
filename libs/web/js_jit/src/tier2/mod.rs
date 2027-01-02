//! The optimizing tier shares the baseline ABI, window setup, numeric
//! primitives and slow operations. No image contains heap addresses.
use super::*;
use numeric_loop::Value;
use std::sync::Arc;

mod ir;
mod build;
mod spec;
mod inline;
mod escape;
mod opt;
mod emit_rir;

use ir::*;
use opt::*;
pub(crate) use spec::Spec;
use spec::{Property, Intrinsic};

pub(crate) fn compile(code: &FunctionBytecode, layout: Layout, flow: Flow, spec: Spec,
    bodies: inline::Bodies, stress: bool, vm: &makepad_js::vm::Vm) -> Option<crate::cache::Image> {
    let opts = crate::options();
    if opts.no_codegen { return None; }
    let mut ir = Tier2Ir::build(code, &layout, &flow, &spec, bodies)?;
    ir.optimize(code, &spec, vm);
    ir.low_words(code, &flow);
    if !spec.calls.is_empty() { ir.scalar_methods(&spec, &flow); }
    if !stress && !ir.can_specialize() { return None; }
    let mut f = emit_rir::lower(&ir, code, &layout, &flow, &spec, vm)?;
    f.verify().ok()?;
    // SSA already shares guards and field values. Fold once before
    // loop motion and layout, including loops in an inlined callee.
    let loops = flow.loops() || ir.contains_loop();
    passes::merge_blocks(&mut f);
    passes::simplify_fold_dce(&mut f, None, true);
    passes::gvn_pure(&mut f);
    if loops { passes::licm(opts, &mut f); }
    passes::thread_known(&mut f);
    if loops { passes::rotate_loops(&mut f); }
    passes::relayout(&mut f);
    passes::addr_modes(&mut f);
    f.verify().ok()?;
    // Block counts travel with the blocks through rotation and relayout.
    let freq: Vec<f32> = f.blocks.iter().map(|bb| if bb.count() < 0.0 { 1.0 } else { bb.count() }).collect();
    let emitted = target::compile_freq(opts, &f, &target::Env::standalone(true), Some(&freq)).ok()?;
    let (bytes, frame_bytes) = finish_code(emitted)?;
    Some(crate::cache::Image { layout: Arc::new(layout), bytes, frame_bytes, spec: Some(spec) })
}
