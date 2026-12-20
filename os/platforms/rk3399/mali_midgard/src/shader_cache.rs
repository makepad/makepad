//! Compiler-ABI-specific MKPMAL1 binaries for the T860.
use crate::{MaliDrawBinary, MKPMAL_ARCH_T860, MKPMAL_VERSION};
use makepad_os_core::ota::Sha256;
use makepad_shader::{
    shader_ir::*, shader_output::{ShaderIoKind, ShaderOutput},
    shader_schema::{ShaderEnumVariant, ShaderField, ShaderTypeData, ShaderTypeKind},
    shader_types::ShaderTypes,
};
#[path = "../../../shader_cache.rs"]
mod packed;
pub use packed::{ShaderCache as MidgardShaderCache, ShaderCacheStats};

/// Canonical little-endian stream. All collections have a u64 length and optional values a tag.
struct KeyWriter(Sha256);
impl KeyWriter {
    fn byte(&mut self, n: u8) { self.0.update(&[n]); }
    fn word(&mut self, n: u32) { self.0.update(&n.to_le_bytes()); }
    fn long(&mut self, n: u64) { self.0.update(&n.to_le_bytes()); }
    fn len(&mut self, n: usize) { self.long(n as u64); }
    fn string(&mut self, s: &str) { self.len(s.len()); self.0.update(s.as_bytes()); }
    fn option<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.byte(u8::from(value.is_some()));
        if let Some(value) = value { write(self, value); }
    }
    fn list<T>(&mut self, items: &[T], mut write: impl FnMut(&mut Self, &T)) {
        self.len(items.len());
        for item in items { write(self, item); }
    }
    fn fields(&mut self, fields: &[ShaderField]) {
        self.list(fields, |w, f| { w.long(f.name.0); w.type_data(&f.ty.data); });
    }
    fn type_data(&mut self, t: &ShaderTypeData) {
        use ShaderTypeKind::*;
        self.option(t.name, |w, n| w.long(n.0));
        self.byte(t.ty.kind() as u8);
        match &t.ty {
            Void | ArrayBuilder | UndefinedStruct | F32 | F16 | U32 | I32 | Bool | AtomicU32 |
            AtomicI32 | BF16 | I8 | U8 | I16 | U16 | I64 | U64 => {}
            Vec(v) => self.byte(*v as u8),
            Mat(m) => self.byte(*m as u8),
            Packed(p) => self.byte(*p as u8),
            Struct { align_of, size_of, fields } => {
                self.len(*align_of); self.len(*size_of); self.fields(fields);
            }
            Enum { align_of, size_of, variants } => {
                self.len(*align_of); self.len(*size_of);
                self.list(variants, |w, v| {
                    w.long(v.name.0);
                    match &v.variant {
                        ShaderEnumVariant::Bare => w.byte(0),
                        ShaderEnumVariant::Tuple { items } => {
                            w.byte(1); w.list(items, |w, i| w.type_data(&i.data));
                        }
                        ShaderEnumVariant::Named { fields } => { w.byte(2); w.fields(fields); }
                    }
                });
            }
            FixedArray { align_of, size_of, len, ty } => {
                self.len(*align_of); self.len(*size_of); self.len(*len); self.type_data(&ty.data);
            }
            VariableArray { align_of, ty } => { self.len(*align_of); self.type_data(&ty.data); }
        }
    }

    fn ir_type(&mut self, ty: &IrTy) {
        use IrTy::*;
        match ty {
            Void => self.byte(0),
            Scalar(s) => { self.byte(1); self.byte(*s as u8); }
            AbstractInt => self.byte(2),
            AbstractFloat => self.byte(3),
            Vec(n,s) => { self.byte(4); self.byte(*n); self.byte(*s as u8); }
            Mat(c,r) => { self.byte(5); self.byte(*c); self.byte(*r); }
            CooperativeMatrix(m) => {
                self.byte(6); self.byte(m.scalar as u8); self.word(m.rows); self.word(m.cols); self.byte(m.usage as u8);
            }
            Array(e,n) => self.node(7, &[*e,*n]),
            Struct(i) => self.node(8, &[*i]),
            Texture(t) => { self.byte(9); self.byte(*t as u8); }
            Sampler(b) => { self.byte(10); self.byte(*b as u8); }
        }
    }
    fn node(&mut self, tag: u8, fields: &[u32]) {
        self.byte(tag);
        for &field in fields { self.word(field); }
    }
    fn ids(&mut self, ids: &[u32]) { self.list(ids, |w, i| w.word(*i)); }
    fn global(&mut self, g: &IrGlobal) {
        use IrGlobalKind::*;
        match g.kind {
            Io(io) => {
                self.byte(0);
                match io {
                    IrIo::Geometry => self.byte(0),
                    IrIo::DynInstance => self.byte(1),
                    IrIo::RustInstance => self.byte(2),
                    IrIo::Uniform => self.byte(3),
                    IrIo::ScopeUniform => self.byte(4),
                    IrIo::UniformBuffer => self.byte(5),
                    IrIo::Varying => self.byte(6),
                    IrIo::FragmentOutput(n) => { self.byte(7); self.byte(n); }
                    IrIo::FragmentDepth => self.byte(8),
                    IrIo::FragmentPosition => self.byte(9),
                    IrIo::Texture(t) => { self.byte(10); self.byte(t as u8); }
                    IrIo::Storage(b) => { self.byte(11); self.byte(b as u8); }
                    IrIo::Workgroup => self.byte(12),
                }
            }
            StorageTexture(fmt) => { self.byte(1); self.byte(fmt as u8); }
            VertexPosition => self.byte(2),
            IterCounter => self.byte(3),
            ViewId => self.byte(4),
            InstanceBuffer => self.byte(5),
            XrDepth => self.byte(6),
            Sampler(s) => self.node(7, &[s]),
            InstanceIndex => self.byte(8),
            DynUniformBlock => self.byte(9),
            ScopeUniformBlock => self.byte(10),
            ClipYFlip => self.byte(11),
            FragYOrigin => self.byte(12),
            InstanceBase => self.byte(13),
        }
        self.long(g.name.0); self.word(g.ty); self.option(g.binding, Self::word);
    }
    fn literal(&mut self, lit: IrLit) {
        use IrLit::*;
        match lit {
            Bool(v) => { self.byte(0); self.byte(v as u8); }
            F32(v) => self.node(1, &[v.to_bits()]),
            F16(v) => self.node(2, &[v.to_bits()]),
            I32(v) => self.node(3, &[v as u32]),
            U32(v) => self.node(4, &[v]),
            AbstractInt(v) => { self.byte(5); self.long(v as u64); }
            AbstractFloat(v) => { self.byte(6); self.long(v.to_bits()); }
            BF16(v) => self.node(7, &[v.to_bits()]),
            I8(v) => { self.byte(8); self.byte(v as u8); }
            U8(v) => { self.byte(9); self.byte(v); }
            I16(v) => { self.byte(10); self.0.update(&v.to_le_bytes()); }
            U16(v) => { self.byte(11); self.0.update(&v.to_le_bytes()); }
            I64(v) => { self.byte(12); self.long(v as u64); }
            U64(v) => { self.byte(13); self.long(v); }
        }
    }
    fn expression(&mut self, expr: &Expr) {
        use ExprKind::*;
        self.word(expr.ty);
        match &expr.kind {
            Lit(l) => { self.byte(0); self.literal(*l); }
            Local(i) => self.node(1, &[*i]),
            Param(i) => self.node(2, &[*i]),
            Global(i) => self.node(3, &[*i]),
            Field(a,b) => self.node(4, &[*a,*b]),
            Swizzle(b,lanes,n) => {
                self.node(5, &[*b]); self.byte(*n);
                let lanes = &lanes[..usize::from(*n).min(4)];
                self.len(lanes.len()); self.0.update(lanes);
            }
            Index(a,b) => self.node(6, &[*a,*b]),
            Deref(a) => self.node(7, &[*a]),
            Unary(op,a) => { self.byte(8); self.byte(*op as u8); self.word(*a); }
            Binary(op,a,b) => { self.byte(9); self.byte(*op as u8); self.word(*a); self.word(*b); }
            Convert(a) => self.node(10, &[*a]),
            Bitcast(a) => self.node(11, &[*a]),
            Construct(ids) => { self.byte(12); self.ids(ids); }
            Call(f, ids) => { self.node(13, &[*f]); self.ids(ids); }
            Builtin(op, ids) => { self.byte(14); self.0.update(&(*op as u16).to_le_bytes()); self.ids(ids); }
            AddrOf(a) => self.node(15, &[*a]),
            Select(a,b,c) => self.node(16, &[*a,*b,*c]),
            Sample(s) => {
                self.node(17, &[s.tex]); self.byte(s.tex_type as u8); self.word(s.sampler);
                self.byte(s.kind as u8); self.long(s.method.0);
                for i in [s.coord, s.lod, s.dx, s.dy, s.reference] { self.word(i); }
            }
            TexSize(a) => self.node(18, &[*a]),
            TexLoad(a,b,c,d) => self.node(19, &[*a,*b,*c,*d]),
            PassMatrix(m) => { self.byte(20); self.byte(*m as u8); }
            InstanceIndex => self.byte(21),
            InstanceTexWord(n) => self.node(22, &[*n]),
            DepthClip(a,b,c) => self.node(23, &[*a,*b,*c]),
            EntryIn(i) => self.node(24, &[*i]),
            EntryOut(i) => self.node(25, &[*i]),
            Nop => self.byte(26),
            Range(a,b) => self.node(27, &[*a,*b]),
            Error => self.byte(28),
        }
    }
    fn statements(&mut self, stmts: &[Stmt]) {
        use Stmt::*;
        self.list(stmts, |w, s| match s {
            Local(i,e) => w.node(0, &[*i,*e]),
            Assign(a,b) => w.node(1, &[*a,*b]),
            CompoundAssign(a,op,b) => { w.node(2, &[*a]); w.byte(*op as u8); w.word(*b); }
            Expr(e) => w.node(3, &[*e]),
            If(e,a,b) => { w.node(4, &[*e]); w.statements(a); w.statements(b); }
            For(i,a,b,body) => { w.node(5, &[*i,*a,*b]); w.statements(body); }
            Loop(body) => { w.byte(6); w.statements(body); }
            Break => w.byte(7),
            Continue => w.byte(8),
            Return(e) => w.node(9, &[*e]),
            Discard => w.byte(10),
        });
    }
    fn entry_io(&mut self, io: &IrEntryIo) {
        self.string(&io.name); self.word(io.ty);
        match io.binding {
            IrIoBinding::Builtin(b) => { self.byte(0); self.byte(b as u8); }
            IrIoBinding::Location(n) => self.node(1, &[n]),
        }
    }
    fn function(&mut self, f: &IrFunction) {
        self.string(&f.name);
        self.list(&f.params, |w,p| { w.long(p.name.0); w.word(p.shadow); w.word(p.ty); w.byte(p.inout as u8); });
        self.word(f.ret);
        self.list(&f.locals, |w,l| {
            w.long(l.name.0); w.word(l.shadow); w.word(l.index); w.word(l.ty);
            w.byte(l.mutable as u8); w.byte(l.kind as u8);
        });
        self.list(&f.exprs, Self::expression);
        self.statements(&f.body);
        self.option(f.entry.as_ref(), |w, e| {
            w.byte(e.stage as u8); w.list(&e.inputs, Self::entry_io); w.list(&e.outputs, Self::entry_io);
        });
    }
}

pub fn compute_shader_cache_key(compiler_abi: u32, gpu_id: u32, output: &ShaderOutput, ir: &IrModule, types: &dyn ShaderTypes) -> [u8;32] {
    use ShaderIoKind::*;
    let mut w = KeyWriter(Sha256::new());
    w.0.update(b"MKPMAL1-KEY-V1\0");
    w.word(compiler_abi); w.word(gpu_id);
    w.0.update(&MKPMAL_VERSION.to_le_bytes()); w.0.update(&MKPMAL_ARCH_T860.to_le_bytes());
    w.list(&output.io, |w, io| {
        w.byte(io.kind.kind() as u8);
        match &io.kind {
            StorageBuffer(f) => w.byte(f.is_read() as u8 | ((f.is_write() as u8) << 1)),
            Texture(t) => w.byte(*t as u8),
            FragmentOutput(n) | FragmentDepth(n) => w.byte(*n),
            UniformBuffer | Sampler(_) | Varying | VertexBuffer | VertexPosition | RustInstance |
            Uniform | DynInstance | ScopeUniform | Workgroup | FragmentPosition => {}
        }
        w.long(io.name.0); w.option(io.instance_lane, KeyWriter::len); w.type_data(types.type_data(io.ty));
    });
    w.list(&output.samplers, |w, s| w.0.update(&[s.filter as u8, s.address as u8, s.coord as u8,
        s.is_video as u8, s.compare as u8, s.anisotropy]));
    w.byte(ir.precise as u8);
    w.list(&ir.types, KeyWriter::ir_type);
    w.list(&ir.structs, |w,s| {
        w.long(s.name.0); w.option(s.synth, KeyWriter::string);
        w.list(&s.fields, |w,f| { w.long(f.name.0); w.word(f.ty); });
    });
    w.list(&ir.globals, KeyWriter::global);
    w.list(&ir.functions, KeyWriter::function);
    w.0.finalize()
}

impl MidgardShaderCache {
    /// Load and validate a packed MKPMAL1 cache, starting empty if unavailable.
    pub fn open(compiler_abi: u32, gpu_id: u32, path: &std::path::Path) -> Self {
        Self::from_file(compiler_abi, gpu_id, path, |bytes| MaliDrawBinary::decode(bytes).is_ok())
    }

    pub fn compile_or_lookup(&self, output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        let key = compute_shader_cache_key(self.compiler_abi, self.gpu_id, output, ir, types);
        self.get_or_compile(key, || MaliDrawBinary::compile_dialect(output, ir, types))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_shader::{shader_ids::{ShaderDef, ShaderTypeId}, shader_output::{ShaderIo, ShaderSampler}, shader_schema::ShaderVec};
    use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost, shader_backend::ShaderBackend, shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions}};

    fn with_shader(f: impl FnOnce(&ShaderOutput, &dyn ShaderTypes)) {
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        let shader = vm.eval(ScriptMod::new("", "", "cache_quad", 0, 0, r#"
use mod.pod.*
use mod.shader
{
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    vertex: fn() { self.vertex_pos = vec4f(0.0, 0.0, 0.0, 1.0) }
    fragment: fn() { self.fb0 = vec4f(1.0, 0.0, 0.0, 1.0) }
}
"#, &[]));
        let output = compile_draw_shader_ir_with(&mut vm, shader.as_object().unwrap(), &IrCompileOptions::new(ShaderBackend::Metal, false,false,false,false));
        assert!(!output.has_errors, "{:?}", output.errors);
        f(&output, &vm);
    }
    #[test]
    fn packed_shader_cache_round_trip() {
        packed::check_persistence(crate::COMPILER_ABI_VERSION, makepad_os_mali::GPU_ID_T860_R2P0, 77);
    }

    #[test]
    fn shader_cache_memoizes_in_ram() {
        let cache = MidgardShaderCache::in_memory(1, 0x860);
        with_shader(|output, types| {
            let code = cache.compile_or_lookup(output, &mut output.ir.clone(), types).unwrap();
            let mut ir = output.ir.clone();
            assert_eq!(cache.compile_or_lookup(output, &mut ir, types).unwrap(), code);
            assert_eq!(ir.functions.len(), output.ir.functions.len(), "a hit bypasses compilation");
            let other_abi = MidgardShaderCache::in_memory(2, 0x860);
            let mut ir = output.ir.clone();
            assert_eq!(other_abi.compile_or_lookup(output, &mut ir, types).unwrap(), code);
            assert!(ir.functions.len() > output.ir.functions.len(), "a fresh memo recompiles");
        });
    }
    #[test]
    fn shader_cache_key_sensitive_to_ir_and_io_changes() {
        struct Types(ShaderTypeData);
        impl ShaderTypes for Types {
            fn type_data(&self, _: ShaderTypeId) -> &ShaderTypeData { &self.0 }
        }
        let mut types = Types(ShaderTypeData::new(None, ShaderTypeKind::Vec(ShaderVec::Vec2f)));
        let mut ir = IrModule::default();
        let mut f = IrFunction::new("fragment".into(), TY_F32);
        f.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
        ir.functions.push(f);
        let mut output = ShaderOutput::default();
        output.io.push(ShaderIo { name: Default::default(), kind: ShaderIoKind::Uniform, ty: ShaderTypeId(1), buffer_index: None, instance_lane: None });
        let key = |o: &ShaderOutput, i: &IrModule, t: &Types| compute_shader_cache_key(1, 0x860, o, i, t);
        let base = key(&output, &ir, &types);
        output.io[0].ty = ShaderTypeId(22);
        output.io[0].buffer_index = Some(8);
        types.0.def = Some(ShaderDef(10));
        assert_eq!(base, key(&output, &ir, &types));
        ir.functions[0].exprs[0].kind = ExprKind::Lit(IrLit::F32(-0.0));
        assert_ne!(base, key(&output, &ir, &types));
        ir.functions[0].exprs[0].kind = ExprKind::Lit(IrLit::F32(0.0));
        types.0.ty = ShaderTypeKind::Vec(ShaderVec::Vec4f);
        assert_ne!(base, key(&output, &ir, &types));
        let typed = key(&output, &ir, &types);
        output.samplers.push(ShaderSampler::default());
        assert_ne!(typed, key(&output, &ir, &types));
    }
}
