//! Persistent, compiler-ABI-specific NVIDIA draw binaries (`/cache/nv_sass_shaders.bin`), the
//! SASS counterpart of `mali_midgard::shader_cache`: a warm boot links every draw shader it
//! compiled before instead of running the SASS compiler again.
//!
//! File: `MKPNCA01`, the compiler ABI (u32 LE), the entry count (u32 LE), then per entry its
//! 32-byte key and its length-prefixed binary, then an IEEE CRC-32 over everything before it.
//! A file with another ABI, a bad CRC, a duplicate key or a short entry is ignored whole (the
//! cache starts empty). Writes go to a `.tmp_` sibling and are renamed over the file, so a crash
//! leaves the old file or the new one. The binaries themselves are made by the caller's compiler
//! (`makepad-os-nv`'s `NvDrawBinary::compile_dialect`, which builds on this crate), so this
//! module takes the compile and the validity check as arguments.
use makepad_os_core::{abi::crc32_ieee, ota::Sha256};
use makepad_shader::{
    shader_ir::*, shader_output::{ShaderIoKind, ShaderOutput},
    shader_schema::{ShaderEnumVariant, ShaderField, ShaderTypeData, ShaderTypeKind},
    shader_types::ShaderTypes,
};
use std::{collections::VecDeque, fs, io::{self, Read}, path::PathBuf, sync::{Arc, Mutex}};

pub const SHADER_CACHE_PATH: &str = "/cache/nv_sass_shaders.bin";
pub const MAX_CACHE_ENTRIES: usize = 512;
pub const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"MKPNCA01";
const HEADER_AND_CRC: usize = 20;
/// An entry's key and length.
const ENTRY_HEAD: usize = 36;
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

/// The cache key of a draw shader: SHA-256 over the compiler ABI, the GPU, the shader's
/// interface (`output`'s io and samplers, their types as `types` describes them) and its whole
/// IR, written as a canonical little-endian stream (ids and names, never addresses).
pub fn compute_shader_cache_key(compiler_abi: u32, gpu_id: u32, output: &ShaderOutput, ir: &IrModule, types: &dyn ShaderTypes) -> [u8; 32] {
    use ShaderIoKind::*;
    let mut w = KeyWriter(Sha256::new());
    w.0.update(b"MKPNVSASS-KEY-V1\0");
    w.word(compiler_abi); w.word(gpu_id);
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
    w.list(&ir.structs, |w, s| {
        w.long(s.name.0); w.option(s.synth, KeyWriter::string);
        w.list(&s.fields, |w, f| { w.long(f.name.0); w.word(f.ty); });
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

/// The persistent SASS draw-binary cache: the entries in RAM (oldest first, evicted first past
/// MAX_CACHE_ENTRIES or MAX_CACHE_BYTES), written back by `flush_if_dirty` or
/// `flush_async_if_dirty` after the first app frame. A failed write disables persistence for
/// the run and never fails a compile.
pub struct NvSassShaderCache {
    path: PathBuf,
    compiler_abi: u32,
    gpu_id: u32,
    state: Mutex<State>,
}

impl NvSassShaderCache {
    /// Reads `path` (an unreadable, foreign or damaged file: an empty cache).
    pub fn open(path: impl Into<PathBuf>, compiler_abi: u32, gpu_id: u32) -> Self {
        let path = path.into();
        let mut bytes = Vec::new();
        let entries = fs::File::open(&path).ok().and_then(|f| {
            f.take(MAX_CACHE_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
            Self::decode_file(&bytes, compiler_abi)
        }).unwrap_or_default();
        Self { path, compiler_abi, gpu_id, state: Mutex::new(State { entries, ..Default::default() }) }
    }

    /// Entries in RAM.
    pub fn len(&self) -> usize {
        self.state.lock().unwrap().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn decode_file(bytes: &[u8], abi: u32) -> Option<Entries> {
        if !(HEADER_AND_CRC..=MAX_CACHE_BYTES).contains(&bytes.len()) { return None; }
        let (body, crc) = bytes.split_at(bytes.len() - 4);
        if crc32_ieee(body).to_le_bytes() != crc { return None; }
        let mut rest = body;
        if rest.split_off(..8)? != MAGIC || rest.split_off(..4)? != abi.to_le_bytes() { return None; }
        let count = u32::from_le_bytes(rest.split_off(..4)?.try_into().ok()?) as usize;
        if count > MAX_CACHE_ENTRIES { return None; }
        let mut entries = Entries::with_capacity(count);
        for _ in 0..count {
            let key: Key = rest.split_off(..32)?.try_into().ok()?;
            let len = u32::from_le_bytes(rest.split_off(..4)?.try_into().ok()?) as usize;
            if entries.iter().any(|(k, _)| *k == key) { return None; }
            entries.push_back((key, Arc::from(rest.split_off(..len)?)));
        }
        rest.is_empty().then_some(entries)
    }

    /// The binary of this draw shader: a cached one that `valid` accepts (no compile, `ir`
    /// untouched), else `compile`'s, which is then cached. A cached binary `valid` refuses is
    /// compiled again and replaced.
    pub fn compile_or_lookup(
        &self,
        output: &ShaderOutput,
        ir: &mut IrModule,
        types: &dyn ShaderTypes,
        compile: impl FnOnce(&ShaderOutput, &mut IrModule, &dyn ShaderTypes) -> Result<Vec<u8>, String>,
        valid: impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>, String> {
        let key = compute_shader_cache_key(self.compiler_abi, self.gpu_id, output, ir, types);
        let hit = self.state.lock().unwrap().entries.iter().find(|(k, _)| *k == key).map(|(_, b)| b.clone());
        if let Some(bytes) = hit {
            if valid(&bytes) { return Ok(bytes.to_vec()); }
        }
        let binary = compile(output, ir, types)?;
        self.insert(key, &binary);
        Ok(binary)
    }

    fn insert(&self, key: Key, binary: &[u8]) {
        let mut s = self.state.lock().unwrap();
        s.entries.retain(|(k, _)| *k != key);
        if binary.len() > MAX_CACHE_BYTES - HEADER_AND_CRC - ENTRY_HEAD { return; }
        let mut size = HEADER_AND_CRC + ENTRY_HEAD + binary.len() + s.entries.iter().map(|(_, b)| b.len() + ENTRY_HEAD).sum::<usize>();
        while size > MAX_CACHE_BYTES || s.entries.len() >= MAX_CACHE_ENTRIES {
            let (_, b) = s.entries.pop_front().unwrap();
            size -= ENTRY_HEAD + b.len();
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
        let mut bytes = Vec::with_capacity(HEADER_AND_CRC + entries.iter().map(|(_, b)| ENTRY_HEAD + b.len()).sum::<usize>());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.compiler_abi.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (k, b) in entries {
            bytes.extend_from_slice(&k);
            bytes.extend_from_slice(&(b.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&b);
        }
        bytes.extend_from_slice(&crc32_ieee(&bytes).to_le_bytes());
        let tmp = self.tmp_path();
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() { fs::create_dir_all(parent)?; }
        }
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
                eprintln!("[hal-nv] shader cache persistence disabled: {e}");
            }
        } else {
            self.state.lock().unwrap().flushing = false;
        }
    }

    /// The entries to write when there is something new and no write runs; marks it running.
    fn take_flush(&self) -> Option<Entries> {
        let mut s = self.state.lock().unwrap();
        if s.persist_disabled || !s.dirty || s.flushing { return None; }
        s.flushing = true;
        s.dirty = false;
        Some(s.entries.clone())
    }

    /// Writes the cache on this thread (a background thread's, after the first app frame) when
    /// it has entries the file lacks. True: written; false: nothing to write, a write already
    /// running or persistence disabled; a failed write disables persistence and is returned.
    pub fn flush_if_dirty(&self) -> io::Result<bool> {
        let Some(entries) = self.take_flush() else { return Ok(false) };
        let r = self.write_file(entries);
        let out = match &r { Ok(()) => Ok(true), Err(e) => Err(io::Error::new(e.kind(), e.to_string())) };
        self.finish_flush(r);
        out
    }

    /// `flush_if_dirty` on a thread of its own (None: nothing to write).
    pub fn flush_async_if_dirty(self: &Arc<Self>) -> Option<std::thread::JoinHandle<()>> {
        let entries = self.take_flush()?;
        let cache = self.clone();
        match std::thread::Builder::new().name("nv-sass-cache".into()).spawn(move || {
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
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Temp {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("nv-sass-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            Temp(dir)
        }
        fn path(&self) -> PathBuf { self.0.join("nv_sass_shaders.bin") }
        fn cache(&self) -> Arc<NvSassShaderCache> { Arc::new(NvSassShaderCache::open(self.path(), 1, 0x1b2)) }
    }
    impl Drop for Temp { fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); } }

    struct Types(ShaderTypeData);
    impl ShaderTypes for Types {
        fn type_data(&self, _: ShaderTypeId) -> &ShaderTypeData { &self.0 }
    }

    /// A one-function shader and its interface.
    fn shader(lit: f32) -> (ShaderOutput, IrModule, Types) {
        let types = Types(ShaderTypeData::new(None, ShaderTypeKind::Vec(ShaderVec::Vec2f)));
        let mut ir = IrModule::default();
        let mut f = IrFunction::new("fragment".into(), TY_F32);
        f.expr(ExprKind::Lit(IrLit::F32(lit)), TY_F32);
        ir.functions.push(f);
        let mut output = ShaderOutput::default();
        output.io.push(ShaderIo { name: Default::default(), kind: ShaderIoKind::Uniform, ty: ShaderTypeId(1), buffer_index: None, instance_lane: None });
        (output, ir, types)
    }

    /// The tests' compiler: a binary named after the IR, and a mark on the IR (a real compile
    /// lowers it), counted.
    fn compile(n: &Cell<u32>) -> impl FnOnce(&ShaderOutput, &mut IrModule, &dyn ShaderTypes) -> Result<Vec<u8>, String> + '_ {
        move |_, ir, _| {
            n.set(n.get() + 1);
            ir.functions.push(IrFunction::new("lowered".into(), TY_F32));
            Ok(format!("SASS{}", ir.functions.len()).into_bytes())
        }
    }
    fn valid(b: &[u8]) -> bool { b.starts_with(b"SASS") }

    #[test]
    fn nv_sass_shader_cache_roundtrip_and_atomic_rename() {
        let temp = Temp::new();
        let cache = temp.cache();
        let (output, ir, types) = shader(0.5);
        let n = Cell::new(0);
        let code = cache.compile_or_lookup(&output, &mut ir.clone(), &types, compile(&n), valid).unwrap();
        assert_eq!(n.get(), 1, "a miss compiles");
        assert!(!temp.path().exists(), "nothing is written before a flush");
        cache.flush_async_if_dirty().unwrap().join().unwrap();
        assert!(temp.path().exists() && !cache.tmp_path().exists(), "written and renamed into place");
        assert_eq!(&fs::read(temp.path()).unwrap()[..8], MAGIC);
        assert!(cache.flush_async_if_dirty().is_none(), "nothing new to write");

        let reopened = temp.cache();
        assert_eq!(reopened.len(), 1);
        let mut hit_ir = ir.clone();
        assert_eq!(reopened.compile_or_lookup(&output, &mut hit_ir, &types, compile(&n), valid).unwrap(), code);
        assert_eq!(n.get(), 1, "a disk hit does not compile");
        assert_eq!(hit_ir.functions.len(), ir.functions.len(), "and leaves the IR as it was");
        assert!(!reopened.flush_if_dirty().unwrap(), "a hit leaves the file as it is");

        // a cached binary the backend refuses is compiled again and replaced
        let key = compute_shader_cache_key(1, 0x1b2, &output, &ir, &types);
        reopened.insert(key, b"damaged binary");
        assert_eq!(reopened.compile_or_lookup(&output, &mut ir.clone(), &types, compile(&n), valid).unwrap(), code);
        assert_eq!(n.get(), 2, "an invalid hit recompiles");
        assert!(reopened.flush_if_dirty().unwrap(), "and the replacement is written");
        assert_eq!(NvSassShaderCache::open(temp.path(), 1, 0x1b2).len(), 1, "one entry per key");
    }

    #[test]
    fn nv_sass_shader_cache_rejects_abi_mismatch_corrupt_crc_and_truncation() {
        let temp = Temp::new();
        let cache = temp.cache();
        cache.insert([7; 32], b"SASS payload");
        cache.insert([8; 32], b"SASS other");
        assert!(cache.flush_if_dirty().unwrap());
        let file = fs::read(temp.path()).unwrap();
        assert_eq!(NvSassShaderCache::decode_file(&file, 1).map(|e| e.len()), Some(2), "the file reads back");
        assert!(NvSassShaderCache::open(temp.path(), 2, 0x1b2).is_empty(), "another compiler ABI reads as empty");
        let mut flipped = file.clone();
        flipped[17] ^= 1;
        assert!(NvSassShaderCache::decode_file(&flipped, 1).is_none(), "a bad CRC");
        let mut truncated = file[..file.len() - 9].to_vec();
        truncated.extend_from_slice(&crc32_ieee(&truncated).to_le_bytes());
        assert!(NvSassShaderCache::decode_file(&truncated, 1).is_none(), "a short entry under a valid CRC");
        let mut magic = file.clone();
        magic[..8].copy_from_slice(b"MKPMCA01");
        let n = magic.len();
        let crc = crc32_ieee(&magic[..n - 4]).to_le_bytes();
        magic[n - 4..].copy_from_slice(&crc);
        assert!(NvSassShaderCache::decode_file(&magic, 1).is_none(), "the Midgard cache's file is not this one");
        fs::write(temp.path(), &flipped).unwrap();
        assert!(temp.cache().is_empty(), "a damaged file opens as an empty cache");
    }

    #[test]
    fn nv_sass_shader_cache_key_sensitive_to_ir_io_and_gpu() {
        let (mut output, mut ir, mut types) = shader(0.0);
        let key = |o: &ShaderOutput, i: &IrModule, t: &Types| compute_shader_cache_key(1, 0x1b2, o, i, t);
        let base = key(&output, &ir, &types);
        output.io[0].ty = ShaderTypeId(22);
        output.io[0].buffer_index = Some(8);
        types.0.def = Some(ShaderDef(10));
        assert_eq!(base, key(&output, &ir, &types), "ids and buffer slots are not the shader");
        ir.functions[0].exprs[0].kind = ExprKind::Lit(IrLit::F32(-0.0));
        assert_ne!(base, key(&output, &ir, &types), "the IR");
        ir.functions[0].exprs[0].kind = ExprKind::Lit(IrLit::F32(0.0));
        types.0.ty = ShaderTypeKind::Vec(ShaderVec::Vec4f);
        assert_ne!(base, key(&output, &ir, &types), "an io type");
        let typed = key(&output, &ir, &types);
        output.samplers.push(ShaderSampler::default());
        assert_ne!(typed, key(&output, &ir, &types), "the samplers");
        assert_ne!(compute_shader_cache_key(1, 0x1b2, &output, &ir, &types), compute_shader_cache_key(1, 0x1b3, &output, &ir, &types), "the GPU");
        assert_ne!(compute_shader_cache_key(1, 0x1b2, &output, &ir, &types), compute_shader_cache_key(2, 0x1b2, &output, &ir, &types), "the compiler ABI");
    }

    #[test]
    fn nv_sass_shader_cache_bounds_and_flush_error() {
        let temp = Temp::new();
        let cache = temp.cache();
        for k in 0..MAX_CACHE_ENTRIES + 3 {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(k as u64).to_le_bytes());
            cache.insert(key, b"SASS");
        }
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES, "the oldest entries go past the entry cap");
        cache.insert([0xee; 32], &vec![0u8; MAX_CACHE_BYTES]);
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES, "a binary over the byte cap is not kept");

        fs::create_dir(temp.path()).unwrap(); // the write succeeds, the rename over a directory fails
        assert!(cache.flush_if_dirty().is_err());
        assert!(!cache.tmp_path().exists(), "the temporary file is removed");
        cache.insert([0xab; 32], b"SASS more");
        assert!(cache.flush_async_if_dirty().is_none(), "persistence stays off for the run");
        let (output, ir, types) = shader(1.0);
        let n = Cell::new(0);
        assert!(cache.compile_or_lookup(&output, &mut ir.clone(), &types, compile(&n), valid).is_ok(), "compiles still work");
    }
}
