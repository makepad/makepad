//! SoftContext handles allocation, transfers, draws, the native dispatch ABI
//! and timeline accounting. Its stock dispatch is trace-only. This narrow software
//! profile also evaluates straight-line u32 kernels on a single storage array.
//! Unsupported instructions fail closed. Native backends use their own ISA.
use super::*;
use makepad_os_gpu_exec::soft::{MockIsaBackend, SoftContext};
use std::collections::BTreeMap;

pub(super) fn renderer(bytes: u64) -> Result<Vulkan> {
    let (tx, source) = mpsc::sync_channel(1);
    let ctx = Software {
        inner: SoftContext::new(bytes), allocations: BTreeMap::new(),
        source, kernels: HashMap::new(), retained: 0,
    };
    let mut vk = Vulkan::start(ctx, Arc::new(MockIsaBackend))?;
    vk.software = Some(tx);
    Ok(vk)
}

struct Software {
    inner: SoftContext,
    allocations: BTreeMap<u64, GpuMem>,
    // MockIsaBackend returns only the entry ID. Pair each load with its
    // validated module through the single outstanding pipeline request.
    source: mpsc::Receiver<Arc<[u32]>>,
    kernels: HashMap<u32, Arc<[u32]>>,
    retained: u64,
}

type Exec<T> = std::result::Result<T, GpuError>;

impl Software {
    fn dispatch(&mut self, kernel: KernelId, params: &[u8], groups: [u32; 3]) -> Result<()> {
        if groups.contains(&0) { return Ok(()) }
        ensure(groups == [1; 3])?;
        let va = Reader::new(params).u64()?;
        let (&start, mem) = self.allocations.range(..=va).next_back().ok_or(Fatal)?;
        let base = va - start;
        ensure(mem.host.is_some() && base < mem.len)?;
        let mut words = self.kernels.get(&kernel.0).ok_or(Fatal)?.get(5..).ok_or(Fatal)?;
        let mut values = HashMap::<u32, u32>::new();
        let mut arrays = HashSet::new();
        let mut pointers = HashMap::<u32, u64>::new();
        let mut buffer = None;
        let mut local = false;
        let mut main = false;
        while let Some(&first) = words.first() {
            let count = (first >> 16) as usize;
            let args = words.get(1..count).ok_or(Fatal)?;
            words = &words[count..];
            let op = first & 0xffff;
            let value = |id: &u32| values.get(id).copied().ok_or(Fatal);
            match (op, args) {
                // Source/debug records, memory model, types and decorations.
                (0..=8 | 10 | 11 | 14 | 17 | 19 | 21 | 29 | 30 | 32 | 33 | 71 | 72 | 248 | 253, _) => {}
                (15, [5, ..]) => { ensure(!main)?; main = true; }
                (16, [_, 17, 1, 1, 1]) => local = true,
                (43, [_, id, n]) => { values.insert(*id, *n); }
                (54, _) => ensure(local && main)?,
                (56, []) => return ensure(words.is_empty()),
                (59, [_, var, 12]) => ensure(buffer.replace(*var).is_none())?,
                // OpAccessChain can select the block's runtime array and
                // index it in one instruction or in two separate steps.
                (65, [_, dst, var, member]) if Some(*var) == buffer => {
                    ensure(value(member)? == 0)?;
                    arrays.insert(*dst);
                }
                (65, [_, dst, var, path @ ..]) => {
                    let index = match path {
                        [member, index] if Some(*var) == buffer && value(member)? == 0 => index,
                        [index] if arrays.contains(var) => index,
                        _ => return Err(Fatal),
                    };
                    let offset = base.checked_add(u64::from(value(index)?) * 4).ok_or(Fatal)?;
                    ensure(offset.checked_add(4).is_some_and(|end| end <= mem.len))?;
                    pointers.insert(*dst, offset);
                }
                (61, [_, id, ptr]) => {
                    let mut data = [0; 4];
                    self.inner.read_host(mem.id, *pointers.get(ptr).ok_or(Fatal)?, &mut data).map_err(|_| Fatal)?;
                    values.insert(*id, u32::from_le_bytes(data));
                }
                (62, [ptr, id]) => {
                    let offset = *pointers.get(ptr).ok_or(Fatal)?;
                    self.inner.write_host(mem.id, offset, &value(id)?.to_le_bytes()).map_err(|_| Fatal)?;
                }
                (128 | 130 | 132 | 197..=199, [_, id, left, right]) => {
                    let (a, b) = (value(left)?, value(right)?);
                    let n = match op {
                        128 => a.wrapping_add(b),
                        130 => a.wrapping_sub(b),
                        132 => a.wrapping_mul(b),
                        197 => a | b,
                        198 => a ^ b,
                        _ => a & b,
                    };
                    values.insert(*id, n);
                }
                _ => return Err(Fatal),
            }
        }
        Err(Fatal)
    }
}

impl GpuContext for Software {
    fn caps(&self) -> &GpuCaps { self.inner.caps() }
    fn budget(&self) -> Budget { self.inner.budget() }

    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Exec<GpuMem> {
        let allocation = self.inner.alloc(len, align, place)?;
        self.allocations.insert(allocation.va, allocation);
        Ok(allocation)
    }

    fn free(&mut self, mem: MemId, after: u64) {
        self.allocations.retain(|_, m| m.id != mem);
        self.inner.free(mem, after);
    }

    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Exec<()> {
        self.inner.read_host(mem, off, dst)
    }

    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Exec<()> {
        self.inner.write_host(mem, off, data)
    }

    fn load_kernel(&mut self, k: &NativeKernel) -> Exec<KernelId> {
        let source = self.source.try_recv().map_err(|_| GpuError::InvalidHandle)?;
        self.retained = self.retained.checked_add(source.len() as u64 * 4).ok_or(GpuError::BudgetExceeded)?;
        if self.retained > self.budget().cap { return Err(GpuError::BudgetExceeded) }
        let kernel = self.inner.load_kernel(k)?;
        self.kernels.insert(kernel.0, source);
        Ok(kernel)
    }

    fn load_draw(&mut self, d: &NativeDraw) -> Exec<DrawProgId> { self.inner.load_draw(d) }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Exec<Option<u64>> {
        // Preserve transfer/dispatch order. Every accepted prefix stays
        // inside this context, and a failed dispatch loses the whole queue.
        let deadline = self.inner.hang_deadline();
        let mut start = 0;
        for (i, cmd) in cmds.iter().enumerate() {
            if let Cmd::Dispatch { kernel, params, groups } = *cmd {
                self.inner.try_submit_by(&cmds[start..=i], deadline)?.ok_or(GpuError::ContextLost(Fault::Lost))?;
                self.dispatch(kernel, params, groups).map_err(|_| GpuError::ContextLost(Fault::Lost))?;
                start = i + 1;
            }
        }
        let seq = self.inner.try_submit_by(&cmds[start..], deadline)?;
        if let Some(seq) = seq { self.inner.advance_to(seq); }
        Ok(seq)
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) { self.inner.stop_with(stop) }
    fn poll(&mut self) -> Progress { self.inner.poll() }
    fn destroy(self: Box<Self>) -> Teardown { Box::new(self.inner).destroy() }
}
