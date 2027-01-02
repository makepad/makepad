//! Compiled numeric kernels: a real expression over arrays of points.
//!
//! [`Compiler::compile`] turns expressions into one kernel program (AIR, `makepad-script-compute`): variables come from input
//! arrays, parameters and the expression's own numbers from a small table read once per run. So neither moving a slider nor
//! scrubbing a number compiles anything: kernels are kept by the shape of the expression alone.
//!
//! ```
//! use makepad_maths_core::{exec::{eval_batch_f64, Compiler}, Runtime, SymId};
//! let wave = Runtime::new().run("sin(k*x)").unwrap().expr;
//! let compiler = Compiler::default();
//! let kernel = compiler.compile(&[wave], &[SymId::new("x")], &[SymId::new("k")]).unwrap();
//! let (xs, mut ys) = ([0.0, 0.5, 1.0], [0.0; 3]);
//! eval_batch_f64(&kernel, &[&xs], &[2.0], &mut [&mut ys]).unwrap();
//! assert!((ys[1] - 1f64.sin()).abs() < 1e-15);
//! ```
//!
//! The crate runs kernels in the interpreter. A host with machine code or linked wasm passes its own [`KernelRunner`]; every
//! backend gives the same bits, NaN included, because the functions are polynomials of exactly specified operations.
//! The sine, cosine and tangent lose digits for arguments past about 10^5, where the platform's do not.
//! Expressions the kernels have no operations for (functions of `stdlib`, complex intermediates) are evaluated point by point
//! with the platform's math library instead: [`CompiledExpr::is_kernel`] tells.

mod lower;

use crate::error::{MathsError, Result};
use crate::expr::numeric::{NumOp, NumProg};
use crate::expr::{Expr, SymId};
use crate::num::Cx;
use makepad_script_compute::boundary::{compile_air, AirBufferView, KernelRef};
use makepad_script_compute::ir::{self, Elem, Io, Mem, RawBuf, Shared};
use makepad_script_compute::kernel::{wasm_module, MathMode, K_BASE, K_COUNT};
use makepad_script_compute::{wasm, Backend};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// What runs a kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    /// Machine code for this processor.
    Native,
    /// Generated wasm linked into a browser's instance.
    Wasm,
    Interpreter,
}

/// One buffer of a run. Buffer 0 is the control word (nonzero stops the run), buffer 1 the parameters, then the inputs, then
/// the outputs. A number takes two words, the low one first.
#[derive(Clone, Debug, Default)]
pub struct Buffer {
    pub words: Vec<u32>,
    pub writable: bool,
}

/// Runs kernels on one backend: the seam for hosts that own threads, executable memory or wasm linking.
pub trait KernelRunner: Send + Sync {
    fn kind(&self) -> BackendKind;
    /// Runs elements `0..n`. `ctx` has [`makepad_script_compute::kernel::Kernel::ctx_words`] words, ready to use.
    fn run(&self, kernel: &KernelRef, ctx: &mut [u32], buffers: &mut [Buffer], n: usize) -> Result<()>;
}

/// The reference interpreter.
pub struct Interpreter;

impl KernelRunner for Interpreter {
    fn kind(&self) -> BackendKind {
        BackendKind::Interpreter
    }

    fn run(&self, kernel: &KernelRef, ctx: &mut [u32], buffers: &mut [Buffer], n: usize) -> Result<()> {
        let program = kernel.program();
        let bufs: Vec<RawBuf> =
            buffers.iter_mut().map(|b| RawBuf { ptr: b.words.as_mut_ptr(), len: b.words.len(), writable: b.writable, elem: Elem::Word }).collect();
        let mut mem = Mem { ctx, state: &mut [0], shared: Shared::Read(kernel.shared_table()), bufs: &bufs };
        ir::run(program, &mut vec![0; program.scratch_words()], &mut mem, &mut Io::default(), n as u32);
        Ok(())
    }
}

/// Compiles expressions and keeps each kernel by its shape, so an expression that differs from an earlier one only in its
/// numbers or in the names of its variables costs no compilation.
pub struct Compiler {
    runner: Arc<dyn KernelRunner>,
    kernels: Mutex<HashMap<Shape, KernelRef>>,
    compiled: AtomicU64,
}

/// The operations without their numbers, and how many variables, parameters and results they connect.
#[derive(PartialEq, Eq, Hash)]
struct Shape {
    ops: Vec<u64>,
    outputs: Vec<u32>,
    variables: usize,
    params: usize,
}

impl Default for Compiler {
    fn default() -> Self {
        Compiler::new(Arc::new(Interpreter))
    }
}

impl Compiler {
    pub fn new(runner: Arc<dyn KernelRunner>) -> Self {
        Compiler { runner, kernels: Mutex::default(), compiled: AtomicU64::new(0) }
    }

    pub fn backend(&self) -> BackendKind {
        self.runner.kind()
    }

    /// How many kernels were compiled so far.
    pub fn compile_count(&self) -> u64 {
        self.compiled.load(Ordering::Relaxed)
    }

    /// Forgets the kernels; expressions compiled earlier keep theirs.
    pub fn clear(&self) {
        self.kernels.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// `exprs` as functions of `variables` (an array each) and `params` (one value per run).
    pub fn compile(&self, exprs: &[Expr], variables: &[SymId], params: &[SymId]) -> Result<CompiledExpr> {
        let inputs: Vec<SymId> = variables.iter().chain(params).copied().collect();
        let program = NumProg::compile(exprs, &inputs)?;
        let constants = program.ops.iter().filter_map(|op| if let NumOp::Const { value, .. } = op { Some(*value) } else { None }).collect();
        let kernel = if lower::has_kernel(&program, variables.len()) {
            let shape = Shape { ops: lower::shape(&program), outputs: program.outputs.clone(), variables: variables.len(), params: params.len() };
            let kernels = || self.kernels.lock().unwrap_or_else(|e| e.into_inner());
            let known = kernels().get(&shape).cloned();
            Some(match known {
                Some(kernel) => kernel,
                None => {
                    // Nobody waits for the lock while this compiles; of two threads with one shape, one kernel stays.
                    let kernel = self.kernel(&program, variables.len(), params.len())?;
                    kernels().entry(shape).or_insert(kernel).clone()
                }
            })
        } else {
            None
        };
        Ok(CompiledExpr { program, kernel, runner: self.runner.clone(), constants, variables: variables.len(), params: params.len() })
    }

    fn kernel(&self, program: &NumProg, variables: usize, params: usize) -> Result<KernelRef> {
        let air = lower::lower(program, variables, params);
        let buffer = |name, write| AirBufferView { name, write, stride: if write { 2 } else { 1 } };
        let names: Vec<String> = (0..variables).map(|i| format!("in{i}")).chain((0..program.outputs.len()).map(|i| format!("out{i}"))).collect();
        let mut buffers = vec![buffer("#control", false), buffer("params", false)];
        buffers.extend(names.iter().enumerate().map(|(i, name)| buffer(name, i >= variables)));
        let backend = if self.runner.kind() == BackendKind::Native { Backend::Native } else { Backend::Interp };
        // Portable: no fused operations, so every backend rounds alike.
        let mut compilation = compile_air(&ir::to_words(&air), &[], &buffers, MathMode::Portable, backend);
        self.compiled.fetch_add(1, Ordering::Relaxed);
        compilation.take_kernel().ok_or_else(|| MathsError::NoAnswer(format!("the kernel did not compile: {}", compilation.messages())))
    }
}

/// Expressions ready to run over arrays.
#[derive(Clone)]
pub struct CompiledExpr {
    program: NumProg,
    kernel: Option<KernelRef>,
    runner: Arc<dyn KernelRunner>,
    /// The expressions' own numbers, in the order of the program's constants.
    constants: Vec<f64>,
    variables: usize,
    params: usize,
}

impl CompiledExpr {
    pub fn variables(&self) -> usize {
        self.variables
    }

    pub fn params(&self) -> usize {
        self.params
    }

    pub fn outputs(&self) -> usize {
        self.program.outputs.len()
    }

    /// The operations, for evaluation at single points, over enclosures or with derivatives.
    pub fn program(&self) -> &NumProg {
        &self.program
    }

    /// Whether a kernel runs this, rather than evaluation point by point.
    pub fn is_kernel(&self) -> bool {
        self.kernel.is_some()
    }

    pub fn backend(&self) -> BackendKind {
        match &self.kernel {
            Some(_) => self.runner.kind(),
            None => BackendKind::Interpreter,
        }
    }

    pub fn kernel(&self) -> Option<&KernelRef> {
        self.kernel.as_ref()
    }

    /// The kernel as a wasm module, for a host that links generated code.
    pub fn wasm_module(&self) -> Option<Vec<u8>> {
        wasm_module(&[self.kernel.as_deref()?], wasm::Target::default()).map(|(module, _)| module)
    }
}

/// Buffers kept between runs, so a run of the same size allocates little.
#[derive(Default)]
pub struct Scratch {
    buffers: Vec<Buffer>,
    ctx: Vec<u32>,
}

/// Runs `f` at every point: `inputs` holds an array per variable, `outputs` one per expression, all of one length. A point
/// outside a function's domain gives NaN.
pub fn eval_batch_f64(f: &CompiledExpr, inputs: &[&[f64]], params: &[f64], outputs: &mut [&mut [f64]]) -> Result<()> {
    eval_batch_f64_with(&mut Scratch::default(), f, inputs, params, outputs)
}

/// [`eval_batch_f64`] with the caller's buffers.
pub fn eval_batch_f64_with(scratch: &mut Scratch, f: &CompiledExpr, inputs: &[&[f64]], params: &[f64], outputs: &mut [&mut [f64]]) -> Result<()> {
    if inputs.len() != f.variables || params.len() != f.params || outputs.len() != f.outputs() {
        return Err(MathsError::Argument(format!(
            "{} inputs, {} parameters and {} outputs for a function with {}, {} and {}",
            inputs.len(), params.len(), outputs.len(), f.variables, f.params, f.outputs()
        )));
    }
    let n = outputs.first().map_or(0, |o| o.len());
    if inputs.iter().any(|i| i.len() != n) || outputs.iter().any(|o| o.len() != n) {
        return Err(MathsError::Argument("the arrays differ in length".into()));
    }
    let Some(kernel) = &f.kernel else {
        evaluate(&f.program, inputs, params, outputs);
        return Ok(());
    };
    let count = 2 + inputs.len() + outputs.len();
    scratch.buffers.resize_with(count, Buffer::default);
    // The kernel counts elements in an i32 and addresses words by it.
    for from in (0..n).step_by(CHUNK) {
        let to = (from + CHUNK).min(n);
        for (i, b) in scratch.buffers.iter_mut().enumerate() {
            b.words.clear();
            b.writable = i >= 2 + inputs.len();
            match i {
                0 => b.words.push(0),
                1 => {
                    // Never empty: a load is clamped to the buffer.
                    b.words.extend([0, 0]);
                    b.words.extend(params.iter().chain(&f.constants).flat_map(|x| words(*x)));
                }
                _ if b.writable => b.words.resize(2 * (to - from), 0),
                _ => b.words.extend(inputs[i - 2][from..to].iter().flat_map(|x| words(*x))),
            }
        }
        scratch.ctx.clear();
        scratch.ctx.resize(kernel.ctx_words(), 0);
        scratch.ctx[K_BASE as usize] = 0;
        scratch.ctx[K_COUNT as usize] = (to - from) as u32;
        f.runner.run(kernel, &mut scratch.ctx, &mut scratch.buffers, to - from)?;
        for (out, b) in outputs.iter_mut().zip(&scratch.buffers[2 + inputs.len()..]) {
            for (y, w) in out[from..to].iter_mut().zip(b.words.chunks_exact(2)) {
                *y = f64::from_bits(u64::from(w[1]) << 32 | u64::from(w[0]));
            }
        }
    }
    Ok(())
}

/// Elements of one run: the buffers stay in the cache's reach.
const CHUNK: usize = 1 << 16;

fn words(x: f64) -> [u32; 2] {
    let bits = x.to_bits();
    [bits as u32, (bits >> 32) as u32]
}

fn evaluate(program: &NumProg, inputs: &[&[f64]], params: &[f64], outputs: &mut [&mut [f64]]) {
    let complex = program.uses_imaginary();
    let mut at = vec![0.0; inputs.len()];
    at.extend(params);
    let mut out = vec![0.0; outputs.len()];
    let mut out_complex = vec![Cx::default(); outputs.len()];
    let (mut reals, mut complexes) = (Vec::new(), Vec::new());
    for k in 0..outputs.first().map_or(0, |o| o.len()) {
        for (a, i) in at.iter_mut().zip(inputs) {
            *a = i[k];
        }
        if complex {
            program.run(&at.iter().map(|x| Cx::real(*x)).collect::<Vec<_>>(), &mut complexes, &mut out_complex);
            for (o, z) in out.iter_mut().zip(&out_complex) {
                // Rounding leaves a trace of an imaginary part that cancels.
                *o = if z.im.abs() <= 1e-12 * z.re.abs().max(1.0) { z.re } else { f64::NAN };
            }
        } else {
            program.run(&at, &mut reals, &mut out);
        }
        for (o, y) in outputs.iter_mut().zip(&out) {
            o[k] = *y;
        }
    }
}
