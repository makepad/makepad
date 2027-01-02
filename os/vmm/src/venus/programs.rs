//! Compiled pipelines. An executor context keeps each loaded program until it
//! closes, even when its pipeline is destroyed. A guest that creates and destroys
//! pipelines would therefore grow the host without end. Equal pipelines share one
//! program, also after the guest destroyed the first, and every program stays
//! charged to the VM's budget for as long as the context can hold it.
use super::*;
use discovery::{DEVICE_ID, VENDOR};

/// Host bytes for one program besides its code.
const OVERHEAD: u64 = 1024;
/// VkPipelineCacheHeaderVersionOne.
const CACHE_HEADER: u64 = 32;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    code: Vec<Arc<[u32]>>,
    /// Everything else the executor compiles from, without the module handles.
    state: String,
}

struct Program {
    key: Key,
    layout: Handle,
    /// Guest pipelines using this program.
    users: usize,
}

#[derive(Default)]
pub(super) struct Programs {
    shared: HashMap<Key, Handle>,
    loaded: FastMap<u64, Program>,
    /// Bytes charged by all contexts of the VM, and by this one.
    pub total: Arc<AtomicU64>,
    held: u64,
}

impl Programs {
    fn charge(&mut self, bytes: u64, budget: u64) -> Result<()> {
        self.total.try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
            total.checked_add(bytes).filter(|&n| n <= budget)
        }).map_err(|_| Fatal)?;
        self.held += bytes;
        Ok(())
    }
}

impl Drop for Programs {
    fn drop(&mut self) { self.total.fetch_sub(self.held, Ordering::Relaxed); }
}

/// Bytes of a module with every call expanded, as the compilers do. The reader
/// has accepted these words, so calls are acyclic and of bounded depth.
fn expanded(code: &[u32]) -> u64 {
    let mut functions = HashMap::<u32, (u64, Vec<u32>)>::new();
    let mut current = 0;
    let mut words = code.get(5..).unwrap_or_default();
    while let Some(inst) = words.first().and_then(|&head| words.get(..(head >> 16) as usize)).filter(|i| !i.is_empty()) {
        words = &words[inst.len()..];
        match (inst[0] & 0xffff, inst) {
            (54, &[_, _, id, ..]) => current = id, // OpFunction
            (57, &[_, _, _, callee, ..]) => functions.entry(current).or_default().1.push(callee), // OpFunctionCall
            _ => {}
        }
        functions.entry(current).or_default().0 += inst.len() as u64 * 4;
    }
    fn size(id: u32, functions: &HashMap<u32, (u64, Vec<u32>)>, done: &mut HashMap<u32, u64>) -> u64 {
        if let Some(&bytes) = done.get(&id) { return bytes }
        let Some((own, calls)) = functions.get(&id) else { return 0 };
        let bytes = calls.iter().fold(*own, |sum, &callee| sum.saturating_add(size(callee, functions, done)));
        done.insert(id, bytes);
        bytes
    }
    let mut done = HashMap::new();
    // One entry point holds the largest expansion, but a module may have several.
    functions.keys().map(|&id| size(id, &functions, &mut done)).max().unwrap_or(0)
}

impl Vulkan {
    /// Equal pipelines already share one program, so a cache holds nothing and its
    /// data is the header alone. Mesa gives a guest its own cache UUID, and programs
    /// create caches although this device reports none.
    pub(super) fn pipeline_cache(&mut self, op: u32, r: &mut Reader<'_>, w: &mut Writer) -> Result<()> {
        self.device(r)?;
        match op {
            61 => {
                r.ptr()?;
                r.header(17)?;
                ensure(r.u32()? == 0)?;
                let bytes = r.u64()?;
                if r.optional(usize::try_from(bytes).map_err(|_| Fatal)?)? {
                    r.skip(usize::try_from(bytes.checked_next_multiple_of(4).ok_or(Fatal)?).map_err(|_| Fatal)?)?;
                }
                let id = r.output()?;
                self.insert(id, Kind::PipelineCache, None)?;
                w.created(id);
            }
            62 => {
                let id = r.u64()?;
                r.null()?;
                if id != 0 { self.remove(id, Kind::PipelineCache)?; }
            }
            63 => {
                self.check(r.u64()?, Kind::PipelineCache)?;
                r.ptr()?;
                let capacity = r.u64()?;
                let wanted = r.u64()?;
                ensure(wanted == 0 || wanted == capacity)?;
                let fits = wanted >= CACHE_HEADER;
                w.u32(if wanted == 0 || fits { 0 } else { 5 }); // VK_INCOMPLETE
                w.u64(1);
                w.u64(if wanted == 0 || fits { CACHE_HEADER } else { 0 });
                w.u64(if fits { CACHE_HEADER } else { 0 });
                if fits {
                    w.words(&[CACHE_HEADER as u32, 1, VENDOR, DEVICE_ID]);
                    w.zeros(16);
                }
            }
            64 => {
                self.check(r.u64()?, Kind::PipelineCache)?;
                for _ in 0..r.count()? { self.check(r.u64()?, Kind::PipelineCache)?; }
                w.u32(0);
            }
            _ => return Err(Fatal),
        }
        Ok(())
    }

    pub(super) fn create_pipeline(&mut self, op: GpuOp) -> Result<Handle> {
        let code = |h: &Handle| self.resources.shaders.get(&h.0).cloned().ok_or(Fatal);
        let (key, layout) = match &op {
            GpuOp::CreateComputePipeline { layout, shader, entry } =>
                (Key { code: vec![code(shader)?], state: format!("{layout:?} {entry:?}") }, *layout),
            GpuOp::CreateGraphicsPipeline(desc) => {
                let code = vec![code(&desc.vertex_module)?, code(&desc.fragment_module)?];
                let state = GraphicsPipelineDesc { vertex_module: Handle(0), fragment_module: Handle(0), ..desc.clone() };
                (Key { code, state: format!("{state:?}") }, desc.layout)
            }
            _ => return Err(Fatal),
        };
        if let Some(&handle) = self.programs.shared.get(&key) {
            self.programs.loaded.get_mut(&handle.0).ok_or(Fatal)?.users += 1;
            return Ok(handle)
        }
        let bytes = key.code.iter().fold(OVERHEAD, |sum, code| sum.saturating_add(expanded(code)));
        self.programs.charge(bytes, self.budget)?;
        let handle = self.create(op)?;
        self.programs.shared.insert(key.clone(), handle);
        self.programs.loaded.insert(handle.0, Program { key, layout, users: 1 });
        Ok(handle)
    }

    pub(super) fn destroy_pipeline(&mut self, handle: Handle) -> Result<()> {
        let program = self.programs.loaded.get_mut(&handle.0).ok_or(Fatal)?;
        program.users -= 1;
        if program.users != 0 || self.programs.shared.contains_key(&program.key) { return Ok(()) }
        self.programs.loaded.remove(&handle.0);
        self.done(GpuOp::DestroyPipeline(handle))
    }

    /// No later pipeline can match one of a destroyed layout.
    pub(super) fn retire_pipelines(&mut self, layout: Handle) -> Result<()> {
        let mut unused = Vec::new();
        for (&handle, program) in &self.programs.loaded {
            if program.layout != layout { continue }
            self.programs.shared.remove(&program.key);
            if program.users == 0 { unused.push(Handle(handle)); }
        }
        for handle in unused {
            self.programs.loaded.remove(&handle.0);
            self.done(GpuOp::DestroyPipeline(handle))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compute shader that multiplies one word by `factor`.
    fn renderer(factors: &[u32]) -> (Vulkan, Handle, Vec<Handle>) {
        let mut vk = Vulkan::soft().unwrap();
        let binding = DescriptorBinding { binding: 0, ty: DescriptorType::StorageBuffer };
        let set = vk.create(GpuOp::CreateDescriptorSetLayout([binding].into())).unwrap();
        let layout = vk.create(GpuOp::CreatePipelineLayout { sets: [set].into(), push: None }).unwrap();
        let shaders = factors.iter().map(|&factor| module(&mut vk, factor)).collect();
        (vk, layout, shaders)
    }

    fn module(vk: &mut Vulkan, factor: u32) -> Handle {
        let code: Arc<[u32]> = super::super::tests::shader(factor).into();
        let shader = vk.create(GpuOp::CreateShaderModule(code.clone())).unwrap();
        vk.resources.shaders.insert(shader.0, code);
        shader
    }

    fn compute(layout: Handle, shader: Handle) -> GpuOp {
        GpuOp::CreateComputePipeline { layout, shader, entry: "main".into() }
    }

    #[test]
    fn recreated_pipelines_share_one_program() {
        let (mut vk, layout, shaders) = renderer(&[5, 6]);
        let total = vk.programs.total.clone();
        let first = vk.create_pipeline(compute(layout, shaders[0])).unwrap();
        let used = total.load(Ordering::Relaxed);
        assert!(used > OVERHEAD);
        // The same words in another module are the same program.
        let copy = module(&mut vk, 5);
        for shader in [shaders[0], copy].into_iter().cycle().take(500) {
            assert_eq!(vk.create_pipeline(compute(layout, shader)), Ok(first));
            vk.destroy_pipeline(first).unwrap();
        }
        vk.destroy_pipeline(first).unwrap();
        assert_eq!(vk.create_pipeline(compute(layout, copy)), Ok(first));
        assert_eq!(total.load(Ordering::Relaxed), used);
        let second = vk.create_pipeline(compute(layout, shaders[1])).unwrap();
        assert_ne!(second, first);
        assert_eq!(total.load(Ordering::Relaxed), 2 * used);

        // A destroyed layout releases idle pipelines now and the others with their last user.
        vk.destroy_pipeline(second).unwrap();
        vk.retire_pipelines(layout).unwrap();
        assert_eq!(vk.programs.loaded.keys().collect::<Vec<_>>(), [&first.0]);
        vk.destroy_pipeline(first).unwrap();
        assert!(vk.programs.loaded.is_empty() && vk.programs.shared.is_empty());
        assert_eq!(vk.done(GpuOp::DestroyPipeline(first)), Err(Fatal));
        drop(vk);
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pipeline_caches_hold_only_a_header() {
        const DEVICE: u64 = 1;
        let mut vk = Vulkan::soft().unwrap();
        vk.insert(DEVICE, Kind::Device, None).unwrap();
        let mut call = |op: u32, body: &dyn Fn(&mut Writer)| {
            let (mut cs, mut reply) = (Writer::default(), Writer::default());
            cs.u64(DEVICE);
            body(&mut cs);
            let mut r = Reader::new(&cs.0);
            vk.dispatch(op, &mut r, &mut reply).map(|()| { assert_eq!(r.remaining(), 0); reply.0 })
        };
        for (id, data) in [(2, &[][..]), (3, &[7; 5])] {
            assert!(call(61, &|cs| {
                cs.u64(1);
                cs.chain(17, &[]);
                cs.u32(0);
                cs.u64(data.len() as u64);
                cs.u64(data.len() as u64);
                cs.0.extend_from_slice(data);
                cs.zeros(data.len().wrapping_neg() & 3);
                cs.u64(0);
                cs.u64(1);
                cs.u64(id);
            }).is_ok());
        }
        // Capacity and array length; then the result, the size and the bytes returned.
        for (capacity, array, result, size, bytes) in [(0, 0, 0, 32, 0), (99, 0, 0, 32, 0), (31, 31, 5, 0, 0), (40, 40, 0, 32, 32)] {
            let reply = call(63, &|cs| for n in [2, 1, capacity, array] { cs.u64(n); }).unwrap();
            let mut r = Reader::new(&reply);
            assert_eq!((r.u32(), r.u64(), r.u64(), r.u64()), (Ok(result), Ok(1), Ok(size), Ok(bytes)));
            assert_eq!(r.remaining() as u64, bytes);
            if bytes != 0 { assert_eq!((r.u32(), r.u32(), r.u32()), (Ok(32), Ok(1), Ok(VENDOR))); }
        }
        let merge = |source: u64| move |cs: &mut Writer| { cs.u64(2); cs.u32(1); cs.u64(1); cs.u64(source); };
        assert_eq!(call(64, &merge(3)), Ok(vec![0; 4]));
        for id in [0, 3] { assert_eq!(call(62, &|cs| for n in [id, 0] { cs.u64(n); }), Ok(vec![])); }
        assert_eq!(call(64, &merge(3)), Err(Fatal));
        assert_eq!(call(63, &|cs| for n in [2, 1, 40, 39] { cs.u64(n); }), Err(Fatal));
    }

    #[test]
    fn programs_of_all_contexts_share_one_budget() {
        let (mut vk, layout, shaders) = renderer(&[1, 2, 3]);
        vk.create_pipeline(compute(layout, shaders[0])).unwrap();
        let total = vk.programs.total.clone();
        vk.budget = 2 * total.load(Ordering::Relaxed);
        vk.create_pipeline(compute(layout, shaders[1])).unwrap();
        assert_eq!(vk.create_pipeline(compute(layout, shaders[2])), Err(Fatal));
        let (mut other, layout, shaders) = renderer(&[1]);
        other.programs.total = total.clone();
        other.budget = vk.budget;
        assert_eq!(other.create_pipeline(compute(layout, shaders[0])), Err(Fatal));
        drop(vk);
        other.create_pipeline(compute(layout, shaders[0])).unwrap();
        drop(other);
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_program_costs_its_expanded_size() {
        // 40 functions that each call the next one twice.
        let mut code = vec![0; 5];
        for id in 1..=40 {
            code.extend([5 << 16 | 54, 100, id, 0, 101]);
            if id < 40 { for _ in 0..2 { code.extend([4 << 16 | 57, 100, 200, id + 1]); } }
        }
        assert!(expanded(&code) > 1 << 40);
        assert_eq!(expanded(&code[..10]), 20);
        // Neither a truncated nor an empty instruction ends in a loop or a panic.
        for tail in [0, 9 << 16] { assert_eq!(expanded(&[&code[..10], &[tail][..]].concat()), 20); }
    }
}
