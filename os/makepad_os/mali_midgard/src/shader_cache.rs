//! Persistent, compiler-ABI-specific MKPMAL1 binaries for the T860.
use crate::{MaliDrawBinary, MKPMAL_ARCH_T860, MKPMAL_VERSION};
use makepad_os_core::{abi::crc32_ieee, ota::Sha256};
use makepad_shader::{
    shader_ir::*, shader_output::{ShaderIoKind, ShaderOutput},
    shader_schema::{ShaderEnumVariant, ShaderField, ShaderTypeData, ShaderTypeKind},
    shader_types::ShaderTypes,
};
use std::{collections::VecDeque, fs, io::{self, Read}, path::PathBuf, sync::{Arc, Mutex}};

pub const SHADER_CACHE_PATH: &str = "/cache/midgard_shaders.bin";
pub const MAX_CACHE_ENTRIES: usize = 256;
pub const MAX_CACHE_BYTES: usize = 2 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"MKPMCA01";
const HEADER_AND_CRC: usize = 20;
type Key = [u8; 32];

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

type Entries = VecDeque<(Key, Arc<[u8]>)>;

#[derive(Default)]
struct State {
    entries: Entries,
    dirty: bool,
    flushing: bool,
    persist_disabled: bool,
}

pub struct MidgardShaderCache {
    path: PathBuf,
    compiler_abi: u32,
    gpu_id: u32,
    state: Mutex<State>,
}

impl MidgardShaderCache {
    pub fn open(path: impl Into<PathBuf>, compiler_abi: u32, gpu_id: u32) -> Self {
        let path = path.into();
        let mut bytes = Vec::new();
        let entries = fs::File::open(&path).ok().and_then(|f| {
            f.take(MAX_CACHE_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
            Self::decode_file(&bytes, compiler_abi)
        }).unwrap_or_default();
        Self { path, compiler_abi, gpu_id, state: Mutex::new(State { entries, ..Default::default() }) }
    }

    fn decode_file(bytes: &[u8], abi: u32) -> Option<Entries> {
        if !(HEADER_AND_CRC..=MAX_CACHE_BYTES).contains(&bytes.len()) { return None; }
        let (body, crc) = bytes.split_at(bytes.len()-4);
        if crc32_ieee(body).to_le_bytes() != crc { return None; }
        let mut rest = body;
        if rest.split_off(..8)? != MAGIC || rest.split_off(..4)? != abi.to_le_bytes() { return None; }
        let count = u32::from_le_bytes(rest.split_off(..4)?.try_into().ok()?) as usize;
        if count > MAX_CACHE_ENTRIES { return None; }
        let mut entries = Entries::with_capacity(count);
        for _ in 0..count {
            let key: Key = rest.split_off(..32)?.try_into().ok()?;
            let len = u32::from_le_bytes(rest.split_off(..4)?.try_into().ok()?) as usize;
            if entries.iter().any(|(k,_)| *k == key) { return None; }
            entries.push_back((key, Arc::from(rest.split_off(..len)?)));
        }
        rest.is_empty().then_some(entries)
    }

    pub fn compile_or_lookup(&self, output: &ShaderOutput, ir: &mut IrModule, types: &dyn ShaderTypes) -> Result<Vec<u8>, String> {
        let key = compute_shader_cache_key(self.compiler_abi, self.gpu_id, output, ir, types);
        let hit = self.state.lock().unwrap().entries.iter().find(|(k,_)| *k == key).map(|(_,b)| b.clone());
        if let Some(bytes) = hit {
            if MaliDrawBinary::decode(&bytes).is_ok() { return Ok(bytes.to_vec()); }
        }
        let binary = MaliDrawBinary::compile_dialect(output, ir, types)?;
        self.insert(key, &binary);
        Ok(binary)
    }

    fn insert(&self, key: Key, binary: &[u8]) {
        let mut s = self.state.lock().unwrap();
        s.entries.retain(|(k,_)| *k != key);
        if binary.len() > MAX_CACHE_BYTES - HEADER_AND_CRC - 36 { return; }
        let mut size = HEADER_AND_CRC + 36 + binary.len() + s.entries.iter().map(|(_,b)| b.len()+36).sum::<usize>();
        while size > MAX_CACHE_BYTES || s.entries.len() >= MAX_CACHE_ENTRIES {
            let (_, b) = s.entries.pop_front().unwrap();
            size -= 36 + b.len();
        }
        s.entries.push_back((key, Arc::from(binary)));
        s.dirty = true;
    }

    fn tmp_path(&self) -> PathBuf {
        let mut name = std::ffi::OsString::from(".tmp_");
        name.push(self.path.file_name().unwrap_or_default());
        self.path.with_file_name(name)
    }

    fn write_file(&self, entries: Entries) -> io::Result<()> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.compiler_abi.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (k,b) in entries {
            bytes.extend_from_slice(&k);
            bytes.extend_from_slice(&(b.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&b);
        }
        bytes.extend_from_slice(&crc32_ieee(&bytes).to_le_bytes());
        let tmp = self.tmp_path();
        fs::write(&tmp, bytes)?;
        fs::rename(tmp, &self.path)
    }

    fn finish_flush(&self, result: io::Result<()>) {
        if let Err(e) = result {
            let _ = fs::remove_file(self.tmp_path());
            let mut s = self.state.lock().unwrap();
            s.flushing = false;
            if !s.persist_disabled {
                s.persist_disabled = true;
                drop(s);
                eprintln!("[hal-mali] shader cache persistence disabled: {e}");
            }
        } else {
            self.state.lock().unwrap().flushing = false;
        }
    }

    pub fn flush_async_if_dirty(self: &Arc<Self>) -> Option<std::thread::JoinHandle<()>> {
        let mut s = self.state.lock().unwrap();
        if s.persist_disabled || !s.dirty || s.flushing { return None; }
        s.flushing = true;
        s.dirty = false;
        let entries = s.entries.clone();
        drop(s);
        let cache = self.clone();
        match std::thread::Builder::new().name("midgard-cache".into()).spawn(move || {
            cache.finish_flush(cache.write_file(entries));
        }) {
            Ok(worker) => Some(worker),
            Err(e) => { self.finish_flush(Err(e)); None }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_shader::{shader_ids::{ShaderDef, ShaderTypeId}, shader_output::{ShaderIo, ShaderSampler}, shader_schema::ShaderVec};
    use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost, shader_backend::ShaderBackend, shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions}};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Temp {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("midgard-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
        fn path(&self) -> PathBuf { self.0.join("midgard_shaders.bin") }
        fn cache(&self) -> Arc<MidgardShaderCache> { Arc::new(MidgardShaderCache::open(self.path(), 1, 0x860)) }
    }
    impl Drop for Temp { fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); } }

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
    fn shader_cache_roundtrip_and_atomic_rename() {
        let temp = Temp::new();
        let cache = temp.cache();
        with_shader(|output, types| {
            let code = cache.compile_or_lookup(output, &mut output.ir.clone(), types).unwrap();
            assert!(!temp.path().exists());
            cache.flush_async_if_dirty().unwrap().join().unwrap();
            assert!(!cache.tmp_path().exists());
            let reopened = temp.cache();
            let mut ir = output.ir.clone();
            assert_eq!(reopened.compile_or_lookup(output, &mut ir, types).unwrap(), code);
            assert_eq!(ir.functions.len(), output.ir.functions.len(), "a disk hit bypasses compilation");
            assert!(reopened.flush_async_if_dirty().is_none());
            let key = compute_shader_cache_key(1, 0x860, output, &ir, types);
            reopened.insert(key, b"invalid MKPMAL1");
            assert_eq!(reopened.compile_or_lookup(output, &mut ir, types).unwrap(), code);
            assert!(ir.functions.len() > output.ir.functions.len(), "corrupt hit recompiles");
        });
    }
    #[test]
    fn shader_cache_rejects_abi_mismatch() {
        let temp = Temp::new();
        let cache = temp.cache();
        cache.insert([4;32], b"old shader");
        cache.flush_async_if_dirty().unwrap().join().unwrap();
        let other = MidgardShaderCache::open(temp.path(), 2, 0x860);
        assert!(other.state.lock().unwrap().entries.is_empty());
    }
    #[test]
    fn shader_cache_rejects_corrupt_crc_and_truncated_file() {
        let temp = Temp::new();
        let cache = temp.cache();
        cache.insert([7;32], b"payload");
        cache.flush_async_if_dirty().unwrap().join().unwrap();
        let mut file = fs::read(temp.path()).unwrap();
        file[17] ^= 1;
        assert!(MidgardShaderCache::decode_file(&file, 1).is_none());
        file.truncate(file.len()-5);
        file.extend_from_slice(&crc32_ieee(&file).to_le_bytes());
        assert!(MidgardShaderCache::decode_file(&file, 1).is_none(), "valid CRC on a truncated entry");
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
    #[test]
    fn shader_cache_flush_error_disables_persist_without_failing() {
        let temp = Temp::new();
        fs::create_dir(temp.path()).unwrap(); // write succeeds, rename over a directory fails
        let cache = temp.cache();
        with_shader(|o,t| {
            let code = cache.compile_or_lookup(o, &mut o.ir.clone(), t).unwrap();
            cache.flush_async_if_dirty().unwrap().join().unwrap();
            assert!(cache.state.lock().unwrap().persist_disabled);
            assert!(!cache.tmp_path().exists());
            let mut ir = o.ir.clone();
            assert_eq!(cache.compile_or_lookup(o,&mut ir,t).unwrap(), code);
            assert_eq!(ir.functions.len(), o.ir.functions.len());
            cache.insert([9;32], b"new entry");
            assert!(cache.flush_async_if_dirty().is_none());
        });
    }
}
