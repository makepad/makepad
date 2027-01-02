#![forbid(unsafe_code)]
//! SPIR-V shader modules to the shared shader IR. The source interface is
//! retained separately from the names and bindings used by the backends.

use crate::shader_ir::*;
use crate::shader_output::TextureType;
use crate::spirv::*;
use makepad_live_id::LiveId;
use std::collections::{HashMap, HashSet};
use std::fmt;

mod check;
mod types;
mod globals;
mod expr;
mod math;
mod image;
mod compute;
mod ssa;
mod flow;
pub use check::ir_check;

#[derive(Debug)]
pub struct SpirvModule {
    pub ir: IrModule,
    pub entries: Vec<SpirvEntry>,
    pub reflection: SpirvReflection,
}

#[derive(Debug)]
pub struct SpirvEntry {
    pub stage: IrStage,
    pub func: FuncId,
    /// Original OpEntryPoint name. Never interpolated into text source.
    pub name: String,
}

#[derive(Debug, Default)]
pub struct SpirvReflection {
    pub version: u32,
    pub resources: Vec<SpirvResource>,
    /// The variables of `resources` without a DescriptorSet or Binding, which reads as 0 there.
    pub unbound: Vec<u32>,
    /// A push block retained as a single uniform buffer.
    pub push_constant: Option<(GlobalId, u32)>,
    /// Source byte ranges for a push block split into parameter globals.
    pub push_members: Vec<PushMember>,
    pub spec_ids: Vec<u32>,
    pub notes: Vec<SpirvNote>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PushMember {
    pub global: GlobalId,
    pub vk_offset: u32,
    pub size: u32,
}

#[derive(Debug)]
pub struct SpirvResource {
    pub global: GlobalId,
    pub set: u32,
    pub binding: u32,
    pub storage_class: u32,
    pub combined: bool,
    pub writable: bool,
    pub integer_texels: bool,
}

#[derive(Debug)]
pub struct SpirvNote {
    pub target: u32,
    pub member: Option<u32>,
    pub decoration: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpirvReadError {
    Header(&'static str),
    Malformed { word: usize, what: &'static str },
    BadId { word: usize, id: u32, what: &'static str },
    Unsupported { word: usize, what: String },
    Specialization { spec_id: u32, what: &'static str },
    Layout { global: u32, what: String },
    Flow { function: u32, what: &'static str },
}

impl fmt::Display for SpirvReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header(s) => write!(f, "invalid SPIR-V header: {s}"),
            Self::Malformed { word, what } => write!(f, "malformed SPIR-V at word {word}: {what}"),
            Self::BadId { word, id, what } => write!(f, "invalid id %{id} at word {word}: {what}"),
            Self::Unsupported { word, what } => write!(f, "unsupported SPIR-V at word {word}: {what}"),
            Self::Specialization { spec_id, what } => write!(f, "invalid override for SpecId {spec_id}: {what}"),
            Self::Layout { global, what } => write!(f, "layout of %{global}: {what}"),
            Self::Flow { function, what } => write!(f, "control flow in %{function}: {what}"),
        }
    }
}

impl std::error::Error for SpirvReadError {}

type Read<T> = Result<T, SpirvReadError>;

fn name(s: &str) -> LiveId {
    LiveId::from_str_with_lut(s).unwrap_or_else(|_| LiveId::from_str(s))
}

#[derive(Clone, Copy, Debug)]
struct Inst<'a> {
    word: usize,
    op: u32,
    args: &'a [u32],
}

impl<'a> Inst<'a> {
    fn at(self, n: usize) -> Read<u32> {
        self.args.get(n).copied().ok_or(self.malformed("missing operand"))
    }

    fn rest(self, n: usize) -> Read<&'a [u32]> {
        self.args.get(n..).ok_or(self.malformed("missing operands"))
    }

    fn exact(self, n: usize) -> Read<()> {
        if self.args.len() != n { return Err(self.malformed("wrong operand count")) }
        Ok(())
    }

    fn string(self, start: usize) -> Read<(String, &'a [u32])> {
        let mut words = self.rest(start)?.iter();
        let mut bytes = Vec::new();
        for w in words.by_ref() {
            let b = w.to_le_bytes();
            if let Some(n) = b.iter().position(|v| *v == 0) {
                if b.iter().skip(n).any(|v| *v != 0) { return Err(self.malformed("string padding")) }
                bytes.extend(b.iter().take(n));
                let s = String::from_utf8(bytes).map_err(|_| self.malformed("non-UTF8 string"))?;
                return Ok((s, words.as_slice()))
            }
            bytes.extend(b);
        }
        Err(self.malformed("unterminated string"))
    }

    fn malformed(self, what: &'static str) -> SpirvReadError {
        SpirvReadError::Malformed { word: self.word, what }
    }

    fn bad(self, id: u32, what: &'static str) -> SpirvReadError {
        SpirvReadError::BadId { word: self.word, id, what }
    }

    fn unsupported(self, what: impl Into<String>) -> SpirvReadError {
        SpirvReadError::Unsupported { word: self.word, what: what.into() }
    }

    fn result(self) -> Read<Option<u32>> {
        let index = match self.op {
            OP_TYPE_VOID..=OP_TYPE_STRUCT | OP_TYPE_POINTER | OP_TYPE_FUNCTION |
            OP_TYPE_COOPERATIVE_MATRIX_KHR | OP_EXT_INST_IMPORT | OP_STRING | OP_LABEL => 0,
            OP_CAPABILITY | OP_EXTENSION | OP_MEMORY_MODEL | OP_ENTRY_POINT | OP_EXECUTION_MODE |
            OP_EXECUTION_MODE_ID | OP_DECORATE | OP_MEMBER_DECORATE | OP_FUNCTION_END |
            OP_STORE | OP_IMAGE_WRITE | OP_CONTROL_BARRIER | OP_MEMORY_BARRIER | OP_ATOMIC_STORE |
            OP_COOPERATIVE_MATRIX_STORE_KHR | OP_LOOP_MERGE | OP_SELECTION_MERGE |
            OP_BRANCH..=OP_UNREACHABLE | OP_TERMINATE_INVOCATION => return Ok(None),
            _ => 1,
        };
        self.at(index).map(Some)
    }
}

#[derive(Clone, Copy, Debug)]
enum Root {
    Global(GlobalId),
    Input(u32, TyId),
    Output(u32, TyId),
    Compute(Builtin, TyId),
    Wrapper(GlobalId),
    Members,
}

#[derive(Default)]
struct Reader<'a> {
    m: IrModule,
    reflection: SpirvReflection,
    entries: Vec<SpirvEntry>,
    defs: HashMap<u32, Inst<'a>>,
    glsl: u32,
    iter_counter: Option<u32>,
    private_initializers: Vec<(GlobalId, u32)>,
    spec_overrides: HashMap<u32, u32>,
    first_function: Option<usize>,
    deco: HashMap<(u32, Option<u32>, u32), u32>,
    types: HashMap<u32, TyId>,
    structs: HashMap<u32, u32>,
    layouts: HashMap<TyId, (u32, u32)>,
    members: HashMap<(TyId, u32), u32>,
    literals: HashMap<u32, IrLit>,
    functions: HashMap<u32, FuncId>,
    roots: HashMap<(u32, Option<u32>), Root>,
    entry_io: HashMap<(FuncId, u32, Option<u32>), Root>,
    samplers: HashMap<GlobalId, (u32, GlobalId)>,
    // Maximum number of expanded operands for constructs such as insert.
    expansion: usize,
}

impl<'a> Reader<'a> {
    fn def(&self, i: Inst<'_>, id: u32) -> Read<Inst<'a>> {
        self.defs.get(&id).copied().ok_or(i.bad(id, "undefined"))
    }

    fn ty(&self, i: Inst<'_>, id: u32) -> Read<TyId> {
        self.types.get(&id).copied().ok_or(i.bad(id, "expected a value type"))
    }

    fn pointer(&self, i: Inst<'_>, id: u32) -> Read<(u32, u32)> {
        let p = self.def(i, id)?;
        if p.op != OP_TYPE_POINTER { return Err(i.bad(id, "expected a pointer type")) }
        Ok((p.at(1)?, p.at(2)?))
    }

    fn decoration(&self, id: u32, member: Option<u32>, kind: u32) -> Option<u32> {
        self.deco.get(&(id, member, kind)).copied()
    }

    fn constant(&self, i: Inst<'_>, id: u32) -> Read<u32> {
        match self.literals.get(&id) {
            Some(IrLit::U32(v)) => Ok(*v),
            Some(IrLit::I32(v)) => Ok(*v as u32),
            _ => Err(i.bad(id, "expected 32-bit integer constant")),
        }
    }

    fn decorate(&mut self, i: Inst<'a>) -> Read<()> {
        let id = i.at(0)?;
        let d = self.def(i, id)?;
        let member = if i.op == OP_MEMBER_DECORATE {
            let k = i.at(1)?;
            if d.op != OP_TYPE_STRUCT || d.rest(1)?.get(k as usize).is_none() {
                return Err(i.bad(id, "invalid struct member decoration"))
            }
            Some(k)
        } else { None };
        let at = if member.is_some() { 2 } else { 1 };
        let kind = i.at(at)?;
        let arg = match kind {
            DECO_SPEC_ID | DECO_LOCATION | DECO_BUILT_IN | DECO_OFFSET | DECO_BINDING |
            DECO_DESCRIPTOR_SET | DECO_MATRIX_STRIDE | DECO_ARRAY_STRIDE => i.at(at+1)?,
            DECO_NON_READABLE | DECO_NON_WRITABLE | DECO_FLAT | DECO_NOPERSPECTIVE |
            DECO_ROW_MAJOR | DECO_COL_MAJOR | DECO_BUFFER_BLOCK | DECO_BLOCK | DECO_NO_CONTRACTION => 0,
            DECO_RELAXED_PRECISION | DECO_CENTROID | DECO_SAMPLE | DECO_INVARIANT |
            DECO_RESTRICT | DECO_ALIASED => {
                self.reflection.notes.push(SpirvNote { target: id, member, decoration: kind });
                return Ok(())
            }
            _ => return Err(i.unsupported(format!("decoration {kind}"))),
        };
        if kind == DECO_SPEC_ID {
            i.exact(3)?;
            if !matches!(d.op, OP_SPEC_CONSTANT | OP_SPEC_CONSTANT_TRUE | OP_SPEC_CONSTANT_FALSE) || d.word < i.word {
                return Err(i.bad(id, "SpecId must precede a scalar specialization constant"))
            }
            self.reflection.spec_ids.push(arg);
        }
        if kind == DECO_NO_CONTRACTION { self.m.precise = true; }
        if self.deco.insert((id, member, kind), arg).is_some_and(|v| v != arg) {
            return Err(i.malformed("conflicting decorations"))
        }
        Ok(())
    }
}

/// Read one logical module. All offsets are word offsets into `words`.
pub fn spirv_to_ir(words: &[u32]) -> Result<SpirvModule, SpirvReadError> {
    spirv_to_ir_with(words, &[])
}

/// Override scalar specialization constants by SpecId before evaluating dependent
/// expressions, types and workgroup sizes. Values are raw bits (nonzero for true).
/// Unused ids are ignored. Duplicate ids and overrides wider than 32 bits are errors.
pub fn spirv_to_ir_with(words: &[u32], spec_overrides: &[(u32, u32)]) -> Result<SpirvModule, SpirvReadError> {
    use SpirvReadError::Header;
    let &[magic, version, _, bound, schema, ref body @ ..] = words else { return Err(Header("truncated")) };
    if magic != SPIRV_MAGIC { return Err(Header("magic")) }
    if !(0x10000..=0x10600).contains(&version) || version & 255 != 0 { return Err(Header("version")) }
    if schema != 0 { return Err(Header("schema")) }
    // A sparse table allocates for definitions only, even when ids are far apart.
    if bound == 0 || bound > 0x3f_ffff { return Err(Header("id bound")) }
    let mut r = Reader { expansion: words.len(), ..Reader::default() };
    r.reflection.version = version;
    for &(spec_id, value) in spec_overrides {
        if r.spec_overrides.insert(spec_id, value).is_some() {
            return Err(SpirvReadError::Specialization { spec_id, what: "duplicate id" })
        }
    }
    let mut counter_name = Vec::new();
    spv_string(&mut counter_name, crate::shader_ir_spirv::ITER_COUNTER_NAME);
    let mut stream = Vec::new();
    let mut rest = body;
    while let Some(&head) = rest.first() {
        let word = words.len() - rest.len();
        let count = (head >> 16) as usize;
        let Some((inst, tail)) = rest.split_at_checked(count) else {
            return Err(SpirvReadError::Malformed { word, what: "truncated instruction" })
        };
        let Some((_, args)) = inst.split_first() else {
            return Err(SpirvReadError::Malformed { word, what: "zero word count" })
        };
        rest = tail;
        let i = Inst { word, op: head & 0xffff, args };
        match i.op {
            OP_NAME if args.get(1..) == Some(counter_name.as_slice()) => {
                r.iter_counter = Some(i.at(0)?);
                continue
            }
            OP_NOP | OP_SOURCE | OP_SOURCE_CONTINUED | OP_SOURCE_EXTENSION | OP_NAME |
            OP_MEMBER_NAME | OP_LINE | OP_NO_LINE | OP_MODULE_PROCESSED => continue,
            _ => {}
        }
        if let Some(id) = i.result()? {
            if id == 0 || id >= bound { return Err(i.bad(id, "outside module bound")) }
            if r.defs.insert(id, i).is_some() { return Err(i.bad(id, "redefined")) }
        }
        stream.push(i);
    }
    r.reserve_structs(&stream)?;
    let mut memory = false;
    let mut code = Vec::new();
    let mut start = None;
    let mut vars = Vec::new();
    let mut entries = Vec::new();
    let mut modes = Vec::new();
    for (pos, &i) in stream.iter().enumerate() {
        if start.is_some() {
            match i.op {
                OP_FUNCTION => return Err(i.malformed("nested function")),
                OP_FUNCTION_END => {
                    i.exact(0)?;
                    let first = start.take().ok_or(i.malformed("function start"))?;
                    code.push(stream.get(first..pos).ok_or(i.malformed("function range"))?);
                }
                _ => {}
            }
            continue
        }
        if !code.is_empty() && i.op != OP_FUNCTION { return Err(i.malformed("instruction after functions")) }
        match i.op {
            OP_CAPABILITY => i.exact(1)?,
            OP_EXTENSION => { i.string(0)?; }
            OP_EXT_INST_IMPORT => {
                let (s, _) = i.string(1)?;
                if s != "GLSL.std.450" { return Err(i.unsupported("extended instruction set")) }
                r.glsl = i.at(0)?;
            }
            OP_MEMORY_MODEL => {
                i.exact(2)?;
                if memory { return Err(i.malformed("duplicate memory model")) }
                if !matches!(i.at(0)?, ADDRESSING_LOGICAL | ADDRESSING_PHYSICAL_STORAGE_BUFFER_64)
                    || !matches!(i.at(1)?, 1 | 3) { return Err(i.unsupported("memory model")) }
                memory = true;
            }
            _ if !memory => return Err(i.malformed("missing memory model")),
            OP_ENTRY_POINT => entries.push(i),
            OP_EXECUTION_MODE | OP_EXECUTION_MODE_ID => modes.push(i),
            OP_DECORATE | OP_MEMBER_DECORATE => r.decorate(i)?,
            OP_STRING => { i.string(1)?; }
            OP_VARIABLE => vars.push(i),
            OP_FUNCTION => {
                i.exact(4)?;
                let id = i.at(1)?;
                r.first_function.get_or_insert(i.word);
                let fi = r.m.functions.len() as FuncId;
                let ret = r.ty(i, i.at(0)?)?;
                let f = IrFunction::new(String::new(), ret);
                r.m.functions.push(f);
                r.functions.insert(id, fi);
                start = Some(pos);
            }
            _ => r.declaration(i).map_err(|e| types::layout_owner(e, &stream))?,
        }
    }
    if start.is_some() || entries.is_empty() || code.is_empty() {
        return Err(SpirvReadError::Malformed { word: words.len(), what: "incomplete module" })
    }
    r.globals(&vars, &entries, &modes, &stream)?;
    for (fi, body) in code.into_iter().enumerate() {
        r.function(fi as FuncId, body)?;
    }
    // The writer reserves callee ids before emitting call arguments. Once
    // nested calls have been separated into statements, physical declaration
    // order can change. Name functions by call order from the entry points.
    let mut pending = Vec::new();
    let mut named = HashSet::new();
    for root in r.entries.iter().map(|e| e.func).chain(0..r.m.functions.len() as FuncId) {
        pending.push(root);
        while let Some(fi) = pending.pop() {
            if !named.insert(fi) { continue }
            let f = r.m.functions.get_mut(fi as usize).ok_or(Header("missing function"))?;
            f.name = format!("f{}", named.len() - 1);
            f.key_name = name(&f.name);
            pending.extend(f.exprs.iter().rev().filter_map(|e| match e.kind {
                ExprKind::Call(callee, _) => Some(callee),
                _ => None,
            }));
        }
    }
    for f in &mut r.m.functions {
        for e in &mut f.exprs {
            if let ExprKind::Global(g) = e.kind {
                if let Some(global) = r.m.globals.get(g as usize) { e.ty = global.ty; }
            }
        }
    }
    check::validate(&r.m).map_err(|what| SpirvReadError::Malformed { word: words.len(), what })?;
    Ok(SpirvModule { ir: r.m, entries: r.entries, reflection: r.reflection })
}

struct Func<'r, 'a> {
    r: &'r mut Reader<'a>,
    f: IrFunction,
    fi: FuncId,
    id: u32,
    values: HashMap<u32, ExprId>,
    wrappers: HashMap<u32, GlobalId>,
    sampled: HashMap<u32, (ExprId, u32, GlobalId)>,
    addresses: HashMap<u32, (ExprId, ExprId)>,
    events: Vec<Event>,
    unseen: HashSet<u32>,
    declared: HashSet<LocalId>,
}

enum Event {
    Def(ExprId, bool, Option<ExprId>),
    Statement(Stmt),
    End(u32, ExprId),
}

impl Func<'_, '_> {
    fn flow(&self, what: &'static str) -> SpirvReadError {
        SpirvReadError::Flow { function: self.id, what }
    }

    fn local(&mut self, ty: TyId, kind: LocalKind) -> LocalId {
        let n = self.f.locals.len();
        self.f.local(name(&format!("l{n}")), 0, ty, true, kind)
    }

    fn global_expr(&mut self, i: Inst<'_>, g: GlobalId) -> Read<ExprId> {
        let ty = self.r.m.globals.get(g as usize).ok_or(i.malformed("missing global"))?.ty;
        Ok(self.f.expr(ExprKind::Global(g), ty))
    }

    fn root(&self, id: u32, k: Option<u32>) -> Option<Root> {
        self.r.roots.get(&(id, k)).or_else(|| self.r.entry_io.get(&(self.fi, id, k))).copied()
    }

    fn root_expr(&mut self, i: Inst<'_>, root: Root) -> Read<ExprId> {
        Ok(match root {
            Root::Global(g) => self.global_expr(i, g)?,
            Root::Input(n, t) => self.f.expr(ExprKind::EntryIn(n), t),
            Root::Output(n, t) => self.f.expr(ExprKind::EntryOut(n), t),
            Root::Compute(op, t) => self.f.expr(ExprKind::Builtin(op, vec![]), t),
            _ => return Err(i.unsupported("whole block access")),
        })
    }

    // Only constants are built on demand. A value from another function,
    // a forward reference or a label can never enter this function's arena.
    fn val(&mut self, i: Inst<'_>, id: u32) -> Read<ExprId> {
        if self.addresses.contains_key(&id) { return Err(i.unsupported("address used as a value")) }
        self.unseen.remove(&id);
        if let Some(&v) = self.values.get(&id) { return Ok(v) }
        if let Some(root) = self.root(id, None) {
            let v = self.root_expr(i, root)?;
            self.values.insert(id, v);
            return Ok(v)
        }
        let mut stack = vec![(id, false)];
        while let Some((n, ready)) = stack.pop() {
            if self.values.contains_key(&n) { continue }
            let d = self.r.def(i, n)?;
            if !d.is_constant() || d.word >= i.word || self.r.first_function.is_some_and(|start| d.word >= start) {
                return Err(i.bad(n, "expected previously defined value"))
            }
            let ty = self.r.ty(d, d.at(0)?)?;
            let value = if let Some(&lit) = self.r.literals.get(&n) {
                self.f.expr(ExprKind::Lit(lit), ty)
            } else if matches!(d.op, OP_UNDEF | OP_CONSTANT_NULL) {
                self.f.expr(ExprKind::Construct(vec![]), ty)
            } else if ready {
                let args = d.rest(2)?.iter().map(|p| self.values.get(p).copied()
                    .ok_or(d.bad(*p, "constant constituent"))).collect::<Read<Vec<_>>>()?;
                self.construct(d, ty, args)?
            } else {
                let parts = d.rest(2)?;
                // Constant composites are shared by the module but each IR
                // function needs its own arena. Bound the total expansion.
                self.r.expansion = self.r.expansion.checked_sub(parts.len())
                    .ok_or(i.unsupported("constant expansion exceeds input size"))?;
                stack.push((n, true));
                stack.extend(parts.iter().rev().map(|&part| (part, false)));
                continue
            };
            self.values.insert(n, value);
        }
        self.values.get(&id).copied().ok_or(i.bad(id, "missing constant"))
    }
}
