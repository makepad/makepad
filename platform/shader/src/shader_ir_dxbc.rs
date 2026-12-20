//! Direct Shader Model 5 bytecode. Resource slots come from the target layout.
//! Draw entries use the same geometry semantics and uniform packing as HLSL.
#![forbid(unsafe_code)]

relax_api::option_layouts! {
    Vector,
}

use crate::shader_ir::*;
use crate::shader_output::TextureType;
use std::collections::{BTreeMap, HashMap};
use tokens::{instruction, op, Operand};

mod container;
mod interface;
mod tokens;
mod switch;
mod alu;
mod bindings;
mod memory;
#[cfg(test)]
mod tests;

pub use bindings::{dxbc_draw, dxbc_draw_entries, Derivatives, DxbcBinding, DxbcLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DxbcError {
    Unsupported(&'static str),
    Intrinsic(Builtin),
}
impl std::fmt::Display for DxbcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(reason) => f.write_str(reason),
            Self::Intrinsic(op) => write!(f, "unsupported intrinsic {op:?}"),
        }
    }
}
impl std::error::Error for DxbcError {}
type Result<T> = std::result::Result<T, DxbcError>;

fn shape(m: &IrModule, ty: TyId) -> Result<(u8, IrScalar)> {
    let (width, scalar) = match m.get(ty) {
        IrTy::AbstractFloat => (1, IrScalar::F32),
        IrTy::AbstractInt => (1, IrScalar::I32),
        IrTy::Scalar(s) => (1, *s),
        IrTy::Vec(n @ 2..=4, s) => (*n, *s),
        _ => return Err(DxbcError::Unsupported("expected a scalar or vector")),
    };
    if !matches!(scalar, IrScalar::F32 | IrScalar::I32 | IrScalar::U32 | IrScalar::Bool) {
        return Err(DxbcError::Unsupported("scalar width"));
    }
    Ok((width, scalar))
}

/// Emit a typed entry point using explicit D3D11 register assignments.
/// Makepad draw pipelines can obtain both linked stages with [dxbc_draw].
pub fn ir_to_dxbc(m: &IrModule, entry: FuncId, layout: &DxbcLayout) -> Result<Vec<u8>> {
    let f = m.functions.get(entry as usize).ok_or(DxbcError::Unsupported("missing entry"))?;
    if m.precise { return Err(DxbcError::Unsupported("precise math requires FXC")); }
    if f.exprs.iter().any(|e| matches!(e.kind, ExprKind::Call(..))) {
        let mut inline = m.clone();
        crate::shader_ir_inline::inline_entry(&mut inline, entry, u32::MAX as usize)
            .map_err(|_| DxbcError::Unsupported("could not inline shader calls"))?;
        emit(&inline, &inline.functions[entry as usize], layout)
    } else { emit(m, f, layout) }
}

#[derive(Clone, Copy)]
struct Vector { reg: Operand, width: u8, lanes: [u8; 4] }

impl Vector {
    fn new(reg: Operand, width: u8) -> Self {
        Self { reg, width, lanes: std::array::from_fn(|i| (i as u8).min(width - 1)) }
    }
    fn src(self) -> Operand {
        if self.width == 1 { self.reg.select(self.lanes[0]) } else { self.reg.swizzle(self.lanes) }
    }
    fn dst(self) -> Operand {
        self.reg.mask(self.lanes[..self.width as usize].iter().fold(0, |mask, c| mask | 1 << c))
    }
    fn lane(self, i: u8) -> Self {
        Self { width: 1, lanes: [self.lanes[i as usize]; 4], ..self }
    }
}

struct Emitter<'a> {
    m: &'a IrModule,
    f: &'a IrFunction,
    layout: &'a DxbcLayout,
    entry: &'a IrEntry,
    decl: Vec<u32>,
    code: Vec<u32>,
    inputs: interface::Interface,
    outputs: interface::Interface,
    out_values: Vec<Vector>,
    locals: Vec<memory::Storage>,
    globals: HashMap<GlobalId, memory::Storage>,
    arrays: Vec<(u32, u32)>,
    resources: BTreeMap<(u32, u32), memory::Declaration>,
    next: u32,
    peak: u32,
    loops: Vec<Option<Vector>>,
    values: HashMap<ExprId, Vec<Vector>>,
}

fn emit(m: &IrModule, f: &IrFunction, layout: &DxbcLayout) -> Result<Vec<u8>> {
    let entry = f.entry.as_ref().ok_or(DxbcError::Unsupported("function is not a shader entry"))?;
    let mut decl = Vec::new();
    let inputs = interface::Interface::new(m, entry, false, &layout.vertex_semantics, &mut decl)?;
    let outputs = interface::Interface::new(m, entry, true, &[], &mut decl)?;
    let mut e = Emitter { m, f, layout, entry, decl, code: Vec::new(), inputs, outputs, out_values: Vec::new(),
        locals: Vec::new(), globals: HashMap::new(), arrays: Vec::new(), resources: BTreeMap::new(),
        next: 0, peak: 0, loops: Vec::new(), values: HashMap::new() };
    for local in &f.locals { let place = e.storage(local.ty)?; e.locals.push(place); }
    for io in &entry.outputs { let v = e.temp(shape(m, io.ty)?.0)?; e.zero(v); e.out_values.push(v); }
    // Static HLSL invocation variables start at zero, including the loop budget.
    for expr in &f.exprs {
        let g = match expr.kind {
            ExprKind::Global(g) => g,
            ExprKind::InstanceIndex => m.globals.iter().position(|g| g.kind == IrGlobalKind::InstanceIndex)
                .ok_or(DxbcError::Unsupported("missing instance index"))? as u32,
            _ => continue,
        };
        let global = &m.globals[g as usize];
        if matches!(global.kind, IrGlobalKind::VertexPosition | IrGlobalKind::InstanceIndex | IrGlobalKind::IterCounter |
            IrGlobalKind::Io(IrIo::Geometry | IrIo::DynInstance | IrIo::RustInstance | IrIo::Varying |
            IrIo::FragmentOutput(_) | IrIo::FragmentPosition | IrIo::FragmentDepth)) && !e.globals.contains_key(&g) {
            let place = e.storage(global.ty)?;
            for v in place.rows(m, global.ty)? { e.zero(v); }
            e.globals.insert(g, place);
        }
    }
    e.stmts(&f.body)?;
    if !matches!(f.body.last(), Some(Stmt::Return(_))) { e.finish(); }
    let stage = match entry.stage { IrStage::Vertex => 1, IrStage::Fragment => 0, IrStage::Compute => 5 };
    let mut words = vec![stage << 16 | 0x50, 0];
    let raw = e.resources.values().any(|d| d.needs_raw_flag());
    instruction(&mut words, op::DCL_GLOBAL_FLAGS | (1 << 11) | if raw { 1 << 14 } else { 0 }, &[], &[]);
    for (&(kind, slot), decl) in &e.resources { decl.emit(&mut words, kind, slot); }
    words.extend(e.decl);
    if e.peak != 0 { instruction(&mut words, op::DCL_TEMPS, &[], &[e.peak]); }
    let mut regs = e.peak;
    for (i, &(len, width)) in e.arrays.iter().enumerate() {
        regs = regs.checked_add(len).ok_or(DxbcError::Unsupported("indexable register count"))?;
        instruction(&mut words, op::DCL_INDEXABLE_TEMP, &[], &[i as u32, len, width]);
    }
    if regs > 4096 { return Err(DxbcError::Unsupported("SM5 temporary register limit")); }
    if entry.stage == IrStage::Compute {
        let [x,y,z] = m.workgroup;
        if x == 0 || y == 0 || z == 0 || z > 64 || x.saturating_mul(y).saturating_mul(z) > 1024 {
            return Err(DxbcError::Unsupported("SM5 workgroup dimensions"));
        }
        instruction(&mut words, op::DCL_THREAD_GROUP, &[], &m.workgroup);
    }
    words.extend(e.code);
    words[1] = u32::try_from(words.len()).map_err(|_| DxbcError::Unsupported("SM5 program length"))?;
    container::assemble(&e.inputs.params, &e.outputs.params, &words)
}

impl Emitter<'_> {
    fn temp(&mut self, width: u8) -> Result<Vector> {
        if self.next >= 4096 { return Err(DxbcError::Unsupported("SM5 temporary register limit")); }
        let reg = Operand::reg(0, self.next);
        self.next += 1;
        self.peak = self.peak.max(self.next);
        Ok(Vector::new(reg, width))
    }
    fn op(&mut self, op: u32, args: &[Operand]) { instruction(&mut self.code, op, args, &[]); }
    fn calc(&mut self, op: u32, width: u8, args: &[Operand]) -> Result<Vector> {
        let dst = self.temp(width)?;
        let mut operands = [dst.dst(); 6];
        operands[1..=args.len()].copy_from_slice(args);
        self.op(op, &operands[..1 + args.len()]);
        Ok(dst)
    }
    fn zero(&mut self, v: Vector) { self.op(op::MOV, &[v.dst(), Operand::literal(0)]); }
    fn scalar(&mut self, id: ExprId) -> Result<Vector> {
        let rows = self.value(id)?;
        match rows.as_slice() { [v] => Ok(*v), _ => Err(DxbcError::Unsupported("expected a vector operand")) }
    }
    fn store(&mut self, dst: Vector, src: Vector) -> Result<()> {
        if dst.width != src.width && src.width != 1 { return Err(DxbcError::Unsupported("assignment width")); }
        let mut swizzle = [src.lanes[0]; 4];
        for i in 0..dst.width as usize { swizzle[dst.lanes[i] as usize] = src.lanes[i.min(src.width as usize-1)]; }
        self.op(op::MOV, &[dst.dst(), src.reg.swizzle(swizzle)]);
        Ok(())
    }
    fn literal(&mut self, bits: u32) -> Result<Vector> { self.calc(op::MOV, 1, &[Operand::literal(bits)]) }
    fn finish(&mut self) {
        for i in 0..self.out_values.len() {
            self.op(op::MOV, &[self.outputs.regs[i], self.out_values[i].src()]);
        }
        self.op(op::RET, &[]);
    }
    fn stmts(&mut self, body: &[Stmt]) -> Result<()> {
        for stmt in body {
            let mark = self.next;
            self.values.clear();
            match stmt {
                Stmt::Local(l, e) => {
                    let dst = self.locals[*l as usize].rows(self.m, self.f.locals[*l as usize].ty)?;
                    if *e == NO_EXPR { for v in dst { self.zero(v); } }
                    else { let src = self.value(*e)?; self.copy(&dst, &src)?; }
                }
                Stmt::Assign(place, rhs) | Stmt::CompoundAssign(place, _, rhs) => {
                    if !self.write_memory(*place, stmt, *rhs)? {
                        let dst = self.place(*place, true)?;
                        let mut src = self.value(*rhs)?;
                        if let Stmt::CompoundAssign(_, op, _) = stmt {
                            src = self.binary(*op, *place, *rhs, self.f.ty_of(*place), &dst, &src)?;
                        }
                        self.copy(&dst, &src)?;
                    }
                }
                Stmt::Expr(e) => { self.value(*e)?; }
                Stmt::If(c, yes, no) => {
                    if self.emit_switch(stmt)? { self.next = mark; continue; }
                    let (c, test) = if let ExprKind::Unary(UnOp::Not, inner) = self.f.exprs[*c as usize].kind {
                        (self.scalar(inner)?, 0)
                    } else { (self.scalar(*c)?, 1 << 18) };
                    let short = if no.is_empty() {
                        match yes.as_slice() {
                            [Stmt::Discard] if self.entry.stage == IrStage::Fragment => Some(op::DISCARD),
                            [Stmt::Break] if !self.loops.is_empty() => Some(op::BREAKC),
                            [Stmt::Continue] if matches!(self.loops.last(), Some(None)) => Some(op::CONTINUEC),
                            _ => None,
                        }
                    } else { None };
                    if let Some(op) = short { self.op(op | test, &[c.src()]); self.next = mark; continue; }
                    self.op(op::IF | test, &[c.src()]);
                    self.stmts(yes)?;
                    if !no.is_empty() { self.op(op::ELSE, &[]); self.stmts(no)?; }
                    self.op(op::ENDIF, &[]);
                }
                Stmt::For(l, a, b, body) => {
                    let var = self.locals[*l as usize].rows(self.m, self.f.locals[*l as usize].ty)?[0];
                    let a = self.scalar(*a)?;
                    let b = self.scalar(*b)?;
                    let end = self.calc(op::MOV, 1, &[b.src()])?;
                    self.store(var, a)?;
                    self.op(op::LOOP, &[]);
                    let cmp = if self.f.locals[*l as usize].ty == TY_I32 { op::IGE } else { op::UGE };
                    let done = self.calc(cmp, 1, &[var.src(), end.src()])?;
                    self.op(op::BREAKC | 1 << 18, &[done.src()]);
                    self.loops.push(Some(var));
                    self.stmts(body)?;
                    self.loops.pop();
                    self.op(op::IADD, &[var.dst(), var.src(), Operand::literal(1)]);
                    self.op(op::ENDLOOP, &[]);
                }
                Stmt::Loop(body) => {
                    self.op(op::LOOP, &[]);
                    self.loops.push(None);
                    self.stmts(body)?;
                    self.loops.pop();
                    self.op(op::ENDLOOP, &[]);
                }
                Stmt::Break | Stmt::Continue => {
                    let increment = *self.loops.last().ok_or(DxbcError::Unsupported("loop control outside loop"))?;
                    if matches!(stmt, Stmt::Break) { self.op(op::BREAK, &[]); } else {
                        if let Some(v) = increment { self.op(op::IADD, &[v.dst(), v.src(), Operand::literal(1)]); }
                        self.op(op::CONTINUE, &[]);
                    }
                }
                Stmt::Discard if self.entry.stage == IrStage::Fragment => self.op(op::DISCARD | 1 << 18, &[Operand::literal(1)]),
                Stmt::Return(NO_EXPR) => self.finish(),
                _ => return Err(DxbcError::Unsupported("unsupported stage statement")),
            }
            self.next = mark;
        }
        Ok(())
    }
    fn copy(&mut self, dst: &[Vector], src: &[Vector]) -> Result<()> {
        if dst.len() != src.len() { return Err(DxbcError::Unsupported("aggregate assignment shape")); }
        if dst.len() == 1 { return self.store(dst[0], src[0]); }
        // Capture every RHS row before overwriting an aliased matrix or struct.
        let saved = src.iter().map(|s| self.calc(op::MOV, s.width, &[s.src()])).collect::<Result<Vec<_>>>()?;
        for (&d, s) in dst.iter().zip(saved) { self.store(d, s)?; }
        Ok(())
    }
}
