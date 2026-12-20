//! Process-owned draw binaries shared by the MakepadOS shader compilers.
use makepad_os_core::ota::Sha256;
use relax_api::{process_heap, sync::Mutex};
use std::{
    collections::HashMap, fs, io, path::{Path, PathBuf},
    sync::{mpsc, Arc, OnceLock}, thread, time::{Duration, Instant},
};

const MAGIC: &[u8; 8] = b"MKPSHDR1";
type Key = [u8; 32];

#[derive(Clone, Copy, Default)]
pub struct ShaderCacheStats {
    pub loaded: usize,
    pub load_time: Duration,
    pub hits: usize,
    pub misses: usize,
}

struct Binary {
    bytes: Arc<[u8]>,
    used: bool,
}

#[derive(Default)]
struct Memo {
    entries: HashMap<Key, Binary>,
    stats: ShaderCacheStats,
    dirty: bool,
    published: bool,
}

struct Pack {
    path: PathBuf,
    writer: Mutex<()>,
    wake: OnceLock<mpsc::SyncSender<()>>,
}

/// A process memo with optional single-file persistence. The caller owns the returned Vec.
pub struct ShaderCache {
    pub(super) compiler_abi: u32,
    pub(super) gpu_id: u32,
    memo: Mutex<Memo>,
    pack: Option<Pack>,
}

impl ShaderCache {
    pub fn in_memory(compiler_abi: u32, gpu_id: u32) -> Self {
        Self { compiler_abi, gpu_id, memo: Mutex::new(Memo::default()), pack: None }
    }

    pub(super) fn from_file(compiler_abi: u32, gpu_id: u32, path: &Path, validate: fn(&[u8]) -> bool) -> Self {
        process_heap(|| {
            let start = Instant::now();
            let entries = fs::read(path).ok()
                .and_then(|bytes| decode(&bytes, compiler_abi, gpu_id, validate)).unwrap_or_default();
            let stats = ShaderCacheStats { loaded: entries.len(), load_time: start.elapsed(), ..Default::default() };
            Self {
                compiler_abi, gpu_id,
                memo: Mutex::new(Memo { entries, stats, ..Default::default() }),
                pack: Some(Pack { path: path.to_owned(), writer: Mutex::new(()), wake: OnceLock::new() }),
            }
        })
    }

    pub fn stats(&self) -> ShaderCacheStats {
        self.memo.lock().unwrap().stats
    }

    pub(super) fn get_or_compile(&self, key: Key, compile: impl FnOnce() -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
        let mut memo = self.memo.lock().unwrap();
        if let Some(binary) = memo.entries.get_mut(&key) {
            let bytes = binary.bytes.clone();
            let first_use = !binary.used;
            binary.used = true;
            memo.stats.hits += 1;
            // A late hit on a shader omitted from this boot's first snapshot.
            let publish = first_use && memo.published;
            memo.dirty |= publish;
            drop(memo);
            if publish { self.wake_writer(); }
            return Ok(bytes.to_vec());
        }
        memo.stats.misses += 1;
        drop(memo);
        let bytes = compile()?;
        // The compiler runs in an app's domain. Only the copy and the table outlive it.
        process_heap(|| {
            let binary = Binary { bytes: Arc::from(bytes.as_slice()), used: true };
            let mut memo = self.memo.lock().unwrap();
            memo.entries.insert(key, binary);
            memo.dirty = true;
        });
        self.wake_writer();
        Ok(bytes)
    }

    fn wake_writer(&self) {
        if let Some(tx) = self.pack.as_ref().and_then(|p| p.wake.get()) {
            // One pending wake covers all changes up to the writer's next snapshot.
            process_heap(|| { let _ = tx.try_send(()); });
        }
    }

    /// Called by the host after first present. Later shader bursts share the same writer.
    pub fn start_writer(&'static self) {
        let Some(pack) = &self.pack else { return };
        if pack.wake.get().is_some() { return; }
        process_heap(|| {
            let (send, receive) = mpsc::sync_channel(1);
            let worker = thread::Builder::new().name("shader-cache".into()).spawn(move || self.write_batches(receive));
            if let Err(e) = worker {
                eprintln!("[shader-cache] cannot start writer: {e}");
                return;
            }
            let _ = pack.wake.set(send);
            if self.memo.lock().unwrap().dirty { self.wake_writer(); }
        });
    }

    fn write_batches(&self, receive: mpsc::Receiver<()>) {
        let mut next = Instant::now();
        while receive.recv().is_ok() {
            // Write the first batch immediately, coalescing bursts behind each write.
            while let Some(left) = next.checked_duration_since(Instant::now()) {
                if receive.recv_timeout(left).is_err() { break; }
            }
            if let Err(e) = self.flush() { eprintln!("[shader-cache] write failed: {e}"); }
            next = Instant::now() + Duration::from_millis(250);
        }
    }

    /// Publish this boot's working set. A clean or memory-only memo writes nothing.
    pub fn flush(&self) -> io::Result<usize> {
        let Some(pack) = &self.pack else { return Ok(0) };
        let _writer = pack.writer.lock().unwrap();
        let snapshot: Vec<_> = {
            let mut memo = self.memo.lock().unwrap();
            if !memo.dirty { return Ok(0); }
            memo.dirty = false;
            memo.published = true;
            memo.entries.iter().filter(|(_, b)| b.used).map(|(key, b)| (*key, b.bytes.clone())).collect()
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.compiler_abi.to_le_bytes());
        bytes.extend_from_slice(&self.gpu_id.to_le_bytes());
        bytes.extend_from_slice(&(snapshot.len() as u64).to_le_bytes());
        for (key, binary) in &snapshot {
            let at = bytes.len();
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&(binary.len() as u64).to_le_bytes());
            bytes.extend_from_slice(binary);
            bytes.extend_from_slice(&Sha256::digest(&bytes[at..]));
        }
        // The MakepadOS store keeps a .tmp in RAM until rename publishes the complete value.
        let tmp = pack.path.with_added_extension("tmp");
        if let Err(e) = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, &pack.path)) {
            let _ = fs::remove_file(tmp);
            self.memo.lock().unwrap().dirty = true;
            return Err(e);
        }
        Ok(snapshot.len())
    }
}

// Each digest binds the key, little-endian length and binary. Trust neither counts nor
// lengths for allocation, and reject the entire pack on any malformed record.
fn decode(bytes: &[u8], compiler_abi: u32, gpu_id: u32, validate: fn(&[u8]) -> bool) -> Option<HashMap<Key, Binary>> {
    let bytes = bytes.strip_prefix(MAGIC)?.strip_prefix(&compiler_abi.to_le_bytes())?.strip_prefix(&gpu_id.to_le_bytes())?;
    let (count, mut rest) = bytes.split_first_chunk::<8>()?;
    let mut entries = HashMap::new();
    for _ in 0..u64::from_le_bytes(*count) {
        let (key, tail) = rest.split_first_chunk::<32>()?;
        let (len, tail) = tail.split_first_chunk::<8>()?;
        let (binary, tail) = tail.split_at_checked(usize::try_from(u64::from_le_bytes(*len)).ok()?)?;
        let (digest, next) = tail.split_first_chunk::<32>()?;
        if Sha256::digest(rest.get(..rest.len() - tail.len())?) != *digest || !validate(binary) { return None; }
        if entries.insert(*key, Binary { bytes: Arc::from(binary), used: false }).is_some() { return None; }
        rest = next;
    }
    rest.is_empty().then_some(entries)
}

#[test]
fn packed_shader_cache_batches_late_entries_and_retries_failed_writes() {
    let root = std::env::temp_dir().join(format!("{}-batch-{}", env!("CARGO_PKG_NAME"), std::process::id()));
    let path = root.join("draw");
    let open = || ShaderCache::from_file(1, 2, &path, |b| b.len() == 1);
    let initial = open();
    for i in [1, 2] { initial.get_or_compile([i; 32], || Ok(vec![i])).unwrap(); }
    assert!(initial.flush().is_err()); // Directory absent. The memo must remain dirty.
    fs::create_dir(&root).unwrap();
    assert_eq!(initial.flush().unwrap(), 2);

    let pack = fs::read(&path).unwrap();
    for i in 0..pack.len() {
        assert!(decode(&pack[..i], 1, 2, |_| true).is_none());
        let mut damaged = pack.clone();
        damaged[i] ^= 1;
        assert!(decode(&damaged, 1, 2, |_| true).is_none());
    }
    assert!(decode(&pack, 1, 2, |_| false).is_none());
    let mut warm = open();
    let (wake, queue) = mpsc::sync_channel(1);
    warm.pack.as_ref().unwrap().wake.set(wake).unwrap();
    assert_eq!(warm.get_or_compile([1; 32], || panic!("recompiled warm shader")).unwrap(), [1]);
    assert!(queue.try_recv().is_err());
    for i in [3, 4] { warm.get_or_compile([i; 32], || Ok(vec![i])).unwrap(); }
    assert_eq!(queue.try_recv(), Ok(()));
    assert_eq!(queue.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(warm.flush().unwrap(), 3); // Untouched shader 2 is absent from the snapshot.
    assert_eq!(open().stats().loaded, 3);
    assert_eq!(warm.get_or_compile([2; 32], || panic!("dropped a live shader")).unwrap(), [2]);
    drop(warm.pack.as_mut().unwrap().wake.take());
    warm.write_batches(queue); // Drain the late wake, then exit on disconnection.
    assert_eq!(open().stats().loaded, 4);
    fs::remove_file(path).unwrap();
    fs::remove_dir(root).unwrap();
}

#[cfg(test)]
pub(super) fn check_persistence(abi: u32, gpu: u32, count: usize) {
    use makepad_script::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost, shader_backend::ShaderBackend,
        shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions}};
    use makepad_shader::shader_ir::{ExprKind, IrLit};

    let mut host = ScriptVmHost::new(0i32, ());
    let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
    let shader = vm.eval(ScriptMod::new("", "", "cache_quad", 0, 0, r#"
use mod.pod.*
use mod.shader
{
    geom: shader.vertex_buffer(vec2f, nil)
    vertex_pos: shader.vertex_position(vec4f)
    fb0: shader.fragment_output(0, vec4f)
    uv: shader.varying(vec2f)
    vertex: fn() {
        self.uv = self.geom
        self.vertex_pos = vec4f(self.geom, 0.0, 1.0)
    }
    fragment: fn() { self.fb0 = vec4f(self.uv, 0.25, 1.0) }
}
"#, &[]));
    let output = compile_draw_shader_ir_with(&mut vm, shader.as_object().unwrap(),
        &IrCompileOptions::new(ShaderBackend::Metal, false, false, false, false));
    assert!(!output.has_errors, "{:?}", output.errors);
    let shaders: Vec<_> = (0..count).map(|i| {
        let mut ir = output.ir.clone();
        let blue = ir.functions.iter_mut().flat_map(|f| &mut f.exprs).find_map(|e| match &mut e.kind {
            ExprKind::Lit(IrLit::F32(v)) if *v == 0.25 => Some(v),
            _ => None,
        }).expect("fragment literal");
        *blue = (i + 1) as f32 / (count + 1) as f32;
        ir
    }).collect();
    let root = std::env::temp_dir().join(format!("{}-shaders-{}", env!("CARGO_PKG_NAME"), std::process::id()));
    fs::create_dir(&root).unwrap();
    let path = root.join("draw");
    let open = || ShaderCache::open(abi, gpu, &path);
    let cold = open();
    let binaries: Vec<_> = shaders.iter().map(|ir| cold.compile_or_lookup(&output, &mut ir.clone(), &vm).unwrap()).collect();
    assert_ne!(binaries[0], binaries[1]);
    assert_eq!(cold.stats().misses, count);
    assert!(!path.exists());
    assert_eq!(cold.flush().unwrap(), count);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    drop(cold);
    let pack = fs::read(&path).unwrap();
    let warm = open();
    assert_eq!(warm.stats().loaded, count);
    fs::remove_file(&path).unwrap(); // Every lookup must use the single read at open.
    let start = Instant::now();
    for (input, expected) in shaders.iter().zip(&binaries) {
        let mut ir = input.clone();
        assert_eq!(&warm.compile_or_lookup(&output, &mut ir, &vm).unwrap(), expected);
        assert_eq!(ir.functions.len(), input.functions.len());
    }
    let elapsed = start.elapsed();
    let stats = warm.stats();
    assert_eq!((stats.hits, stats.misses), (count, 0));
    assert_eq!(warm.flush().unwrap(), 0);
    assert!(!path.exists());
    eprintln!("[shader-cache] {} bytes={} hits={} misses={} load={:?} lookup={elapsed:?}",
        env!("CARGO_PKG_NAME"), pack.len(), stats.hits, stats.misses, stats.load_time);

    fs::write(&path, &pack).unwrap();
    for cache in [ShaderCache::open(abi + 1, gpu, &path), ShaderCache::open(abi, gpu + 1, &path)] {
        assert_eq!(cache.stats().loaded, 0);
        assert_eq!(cache.compile_or_lookup(&output, &mut shaders[0].clone(), &vm).unwrap(), binaries[0]);
        assert_eq!(cache.stats().misses, 1);
    }
    let mut corrupt = pack.clone();
    corrupt[pack.len() / 2] ^= 1;
    for damaged in [corrupt.as_slice(), &pack[..pack.len() - 1]] {
        fs::write(&path, damaged).unwrap();
        let cache = open();
        assert_eq!(cache.stats().loaded, 0);
        assert_eq!(cache.compile_or_lookup(&output, &mut shaders[0].clone(), &vm).unwrap(), binaries[0]);
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.flush().unwrap(), 1);
        assert_eq!(open().stats().loaded, 1);
    }
    fs::remove_file(path).unwrap();
    fs::remove_dir(root).unwrap();
}
