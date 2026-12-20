// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

use apple_agx::{apple9::{desc::{AgxCdmEncoder, APPLE9_CDM_CONFIG, APPLE9_CDM_TAIL_BARRIER},
    isa::Apple9Program, validate_apple9_compute_stage}, ring::WorkClass, uat::UAT_PAGE_SIZE,
    AgxMemError, FwError};
use makepad_ai_accel::{MemDomain::UnifiedShared, WorkloadClass::*, *};
use makepad_os_agx_ai::*;
use makepad_os_gpu_exec::qos::{GpuClass, GpuQosArbiter};
use std::{cell::{Cell, RefCell}, collections::BTreeMap, rc::Rc, sync::Arc};

const PAGE: usize = UAT_PAGE_SIZE as usize;
const RELU: &str = r#"{
    relu: {
        workgroup_size: 256
        x: shader.buffer(f32)
        y: shader.buffer_rw(f32)
        main: fn() {
            let i = global_id().x
            self.y[i] = max(self.x[i], 0.0)
        }
    }
}"#;
const LAUNCH: Launch = Launch { grid: [1; 3], block: [256, 1, 1], shared_mem: 0 };

#[derive(Default, Clone)]
struct Ram(Rc<RefCell<BTreeMap<u64, Vec<u8>>>>);

impl PageIo for Ram {
    fn read(&self, pa: u64, bytes: &mut [u8]) -> Result<(), AgxMemError> {
        let start = pa as usize % PAGE;
        bytes.copy_from_slice(&self.0.borrow()[&(pa - start as u64)][start..start + bytes.len()]);
        Ok(())
    }
    fn write(&mut self, pa: u64, bytes: &[u8]) -> Result<(), AgxMemError> {
        let start = pa as usize % PAGE;
        let mut pages = self.0.borrow_mut();
        let data = pages.get_mut(&(pa - start as u64)).unwrap();
        data[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }
}

struct Lease {
    ram: Ram,
    frames: Vec<u64>,
    bytes: usize,
}

impl Drop for Lease {
    fn drop(&mut self) {
        for pa in &self.frames { assert!(self.ram.0.borrow_mut().remove(pa).is_some()); }
    }
}

#[derive(Default, Clone)]
struct Mock {
    ram: Ram,
    next: Rc<Cell<u64>>,
    streams: Rc<RefCell<Vec<Vec<u8>>>>,
    busy: Rc<Cell<bool>>,
    fault: Rc<Cell<Option<FwError>>>,
    reject: Rc<Cell<Option<FwError>>>,
}

impl AgxComputeDevice for Mock {
    type Pages = Rc<Lease>;
    type Kernel = usize;

    fn kernel(program: Apple9Program, resources: usize) -> Result<usize, &'static str> {
        validate_apple9_compute_stage(&program.bytes, resources)?;
        assert_eq!(program.publication_count, 0);
        Ok(resources)
    }

    fn alloc_unified_pages(&mut self, bytes: u64) -> Result<Rc<Lease>, String> {
        if bytes >= 1 << 40 { return Err("aperture exhausted".into()) }
        let frames = (0..bytes.div_ceil(UAT_PAGE_SIZE)).map(|_| {
            let pa = self.next.get() + 2 * UAT_PAGE_SIZE;
            self.next.set(pa);
            self.ram.0.borrow_mut().insert(pa, vec![0; PAGE]);
            pa
        }).collect();
        Ok(Rc::new(Lease { ram: self.ram.clone(), frames, bytes: bytes as usize }))
    }

    fn agx_va(pages: &Rc<Lease>) -> u64 { (1 << 32) + pages.frames[0] }

    fn with_unified_pages<V>(&mut self, pages: &Rc<Lease>,
        access: impl FnOnce(UnifiedMapping<'_>) -> V) -> Result<V, FwError> {
        if self.busy.get() { return Err(FwError::WorkStillPending) }
        Ok(access(UnifiedMapping { agx_va: Self::agx_va(pages),
            phys_pages: &pages.frames, bytes: pages.bytes }))
    }

    fn submit_compute_slice(&mut self, class: WorkClass, batch: &[Dispatch<Self>],
        recommended_ns: u64, slack_ns: u64) -> Result<usize, FwError> {
        assert_eq!(class.compute_priority(), 3);
        let ceiling = if class == WorkClass::Background { 750_000 } else { 1_500_000 };
        let time: u64 = batch.iter().map(|d| d.estimated_ns).sum();
        assert!(time <= recommended_ns.min(slack_ns).min(ceiling));
        if let Some(e) = self.reject.take() { return Err(e) }
        assert!(!self.busy.replace(true));
        let mut cdm = AgxCdmEncoder::new();
        for (i, d) in batch.iter().enumerate() {
            assert_eq!(d.buffers.len(), *d.kernel);
            cdm.push((1 << 40) + 64 * i as u64, d.global, d.local, d.depends_on_prior).unwrap();
        }
        self.streams.borrow_mut().push(cdm.finish().unwrap());
        Ok(batch.len())
    }

    fn compute_retired(&mut self, class: WorkClass) -> Result<bool, FwError> {
        assert_eq!(class.compute_priority(), 3);
        if let Some(e) = self.fault.take() { return Err(e) }
        Ok(!self.busy.get())
    }
}

fn spec<'a>(source: &'a str, entry: &'a str) -> SplashKernelSpec<'a> {
    SplashKernelSpec { source, entry, constants: &[], file: "test.splash" }
}

fn relu(ai: &mut impl ComputeBackend, x: &BufferHandle, y: &BufferHandle) {
    let k = ai.compile_splash_ir(spec(RELU, "relu")).unwrap();
    ai.launch_kernel(k, LAUNCH, Arc::from([
        ("y".into(), KernelArg::Buffer(y.clone(), 0)),
        ("x".into(), KernelArg::Buffer(x.clone(), 0)),
    ])).unwrap();
}

fn accepted(outcome: SubmitOutcome<FenceHandle>) -> FenceHandle {
    let SubmitOutcome::Accepted(fence) = outcome else { panic!("{outcome:?}") };
    fence
}

#[test]
fn canonical_ir_cache_includes_geometry_and_rejects_unverified_selectors() {
    let mut device = Mock::default();
    let mut cpu = device.ram.clone();
    let mut worker = AgxStream::new(0, Arc::default(), || (0, u64::MAX), |_, _| 1).unwrap();
    let mut ai = worker.bind(&mut device, &mut cpu);
    let s = spec(RELU, "relu");
    let k = ai.compile_splash_ir(s).unwrap();
    let source = format!("// same IR\n{RELU}");
    assert_eq!(ai.compile_splash_ir(SplashKernelSpec { source: &source, file: "renamed", ..s }), Ok(k.clone()));
    let other = ai.compile_splash_ir(SplashKernelSpec { constants: &[("workgroup_size", 64)], ..s }).unwrap();
    assert_ne!(other, k);
    let renamed = RELU.replace("x:", "input:").replace("self.x", "self.input");
    assert_ne!(ai.compile_splash_ir(spec(&renamed, "relu")).unwrap(), k);
    let local = RELU.replace("global_id", "local_id");
    assert_eq!(ai.compile_splash_ir(spec(&local, "relu")),
        Err(AccelError::Unsupported(UnsupportedReason::Operation)));
    assert!(ai.diagnostic().unwrap().contains("UnverifiedEncoding(ReadId(LocalX))"));
    assert_eq!(ai.compile_splash_ir(s), Ok(k));
    assert_eq!(ai.diagnostic(), None);
}

#[test]
fn shared_handoff_parameters_and_hazards_follow_the_compiler_layout() {
    let mut device = Mock::default();
    let peer = device.clone();
    let mut cpu = device.ram.clone();
    let mut worker = AgxStream::new(0, Arc::default(), || (1, u64::MAX), |_, _| 100_000).unwrap();
    let mut ai = worker.bind(&mut device, &mut cpu);
    assert_eq!(ai.stream().context(), COMPUTE_ASID);
    assert_eq!(ai.stream().timeline(), 3);
    assert_eq!(ai.caps().device.backend, BackendId::BareMetalAgx);
    assert_eq!(ai.alloc(1 << 40, UnifiedShared), Err(AccelError::InvalidResource));
    assert_eq!(ai.diagnostic(), Some("aperture exhausted"));
    let x = ai.alloc(PAGE + 4, UnifiedShared).unwrap();
    let y = ai.alloc(1024, UnifiedShared).unwrap();
    let z = ai.alloc(1024, UnifiedShared).unwrap();
    ai.upload(&x, PAGE - 1, &[1, 2, 3]).unwrap();
    let x_va = ai.with_unified_pages(&x, |m| {
        assert_eq!(m.phys_pages.len(), 2);
        let mut pages = peer.ram.0.borrow_mut();
        let data = pages.get_mut(&m.phys_pages[1]).unwrap();
        assert_eq!(&data[..2], &[2, 3]);
        data[1] = 9;
        m.agx_va
    }).unwrap();
    let y_va = ai.with_unified_pages(&y, |m| m.agx_va).unwrap();
    let mut output = [0; 3];
    ai.download(&x, PAGE - 1, &mut output).unwrap();
    assert_eq!(output, [1, 2, 9]);
    let scale = ai.compile_splash_ir(spec(
        include_str!("../../../../../libs/ai/vulkan/kernels/elementwise.splash"), "scale")).unwrap();
    ai.launch_kernel(scale, LAUNCH, Arc::from([
        ("scale".into(), KernelArg::F32(1.25)), ("dst".into(), KernelArg::Buffer(y.clone(), 0)),
        ("n".into(), KernelArg::U32(245)), ("src".into(), KernelArg::Buffer(x.clone(), 0)),
    ])).unwrap();
    relu(&mut ai, &x, &z);
    relu(&mut ai, &y, &x);
    ai.record(ComputeCommand::Barrier).unwrap();
    relu(&mut ai, &y, &z);
    let f = accepted(ai.submit_batch(InteractiveAi, CancelToken::default()));
    let mut params = [0; 24];
    peer.ram.read(peer.next.get(), &mut params).unwrap();
    let a = u64::from_le_bytes(params[..8].try_into().unwrap());
    let b = u64::from_le_bytes(params[8..16].try_into().unwrap());
    assert!((a, b) == (x_va, y_va) || (a, b) == (y_va, x_va));
    assert_eq!(&params[16..20], &245u32.to_le_bytes());
    assert_eq!(&params[20..24], &1.25f32.to_le_bytes());
    let streams = peer.streams.borrow();
    let word = |at| u32::from_le_bytes(streams[0][at..at + 4].try_into().unwrap());
    assert_eq!(streams.len(), 1);
    assert_eq!([word(0), word(40)], [APPLE9_CDM_CONFIG; 2]);
    assert_eq!([word(80), word(124)], [APPLE9_CDM_TAIL_BARRIER; 2]);
    assert_eq!(word(168), 0x4000_0000);
    assert_eq!(ai.with_unified_pages(&x, |_| ()), Err(AccelError::WouldBlock));
    peer.busy.set(false);
    assert_eq!(ai.fence_state(f), Ok(FenceState::Completed));
    assert_eq!(peer.ram.0.borrow().len(), 4);
}

#[test]
fn guarded_admission_renews_and_cancellation_does_not_retire_dma() {
    for (class, gpu, count) in [(BackgroundAi, GpuClass::BackgroundAi, 2),
        (InteractiveAi, GpuClass::InteractiveAi, 4)] {
        let mut device = Mock::default();
        let peer = device.clone();
        let mut cpu = device.ram.clone();
        let qos = Arc::new(GpuQosArbiter::default());
        let mut worker = AgxStream::new(0, qos.clone(), || (1, u64::MAX), |_, _| 375_000).unwrap();
        let mut ai = worker.bind(&mut device, &mut cpu);
        let x = ai.alloc(1024, UnifiedShared).unwrap();
        let y = ai.alloc(1024, UnifiedShared).unwrap();
        for _ in 0..6 { relu(&mut ai, &x, &y); }
        let cancel = CancelToken::default();
        assert_eq!(ai.submit_batch(RealtimeAi, cancel.clone()), SubmitOutcome::Unsupported(UnsupportedReason::Backend));
        qos.compositor_deadline(100);
        assert_eq!(ai.submit_batch(class, cancel.clone()), SubmitOutcome::WouldBlock);
        assert!(!qos.is_active(gpu));
        qos.compositor_deadline(0);
        peer.reject.set(Some(FwError::Memory(AgxMemError::OutOfMemory)));
        assert_eq!(ai.submit_batch(class, cancel.clone()), SubmitOutcome::InvalidResource);
        assert!(ai.diagnostic().unwrap().contains("OutOfMemory"));
        assert!(!qos.is_active(gpu));
        assert!(peer.streams.borrow().is_empty());
        let f = accepted(ai.submit_batch(class, cancel.clone()));
        assert_eq!(peer.streams.borrow()[0].len(), 44 * count + 4);
        assert!(qos.is_active(gpu));
        assert_eq!(ai.release_fence(f), Err(AccelError::WouldBlock));
        qos.compositor_deadline(100);
        peer.busy.set(false);
        assert_eq!(ai.progress(), Ok(FenceState::Pending));
        assert!(!qos.is_active(gpu));
        assert_eq!(peer.streams.borrow().len(), 1);
        qos.compositor_deadline(0);
        assert_eq!(ai.progress(), Ok(FenceState::Pending));
        assert_eq!(peer.streams.borrow().len(), 2);
        ai.free(x.clone()).unwrap();
        assert_eq!(ai.free(x), Err(AccelError::InvalidResource));
        ai.free(y).unwrap();
        cancel.cancel();
        peer.fault.set(Some(FwError::GpuTimeout));
        assert_eq!(ai.fence_state(f), Err(AccelError::DeviceLost));
        assert_eq!(ai.sync(), Err(AccelError::WouldBlock));
        assert!(qos.is_active(gpu));
        assert_eq!(peer.ram.0.borrow().len(), 2);
        peer.busy.set(false);
        assert_eq!(ai.fence_state(f), Ok(FenceState::Cancelled));
        assert_eq!(peer.streams.borrow().len(), 2);
        assert!(!qos.is_active(gpu));
        assert!(peer.ram.0.borrow().is_empty());
    }
}

#[test]
fn captured_byte_ranges_pin_live_leases_and_replay_through_dispatch() {
    let mut device = Mock::default();
    let peer = device.clone();
    let mut cpu = device.ram.clone();
    let mut worker = AgxStream::new(0, Arc::default(), || (1, u64::MAX), |_, _| 1).unwrap();
    let mut ai = worker.bind(&mut device, &mut cpu);
    let a = ai.alloc(16, UnifiedShared).unwrap();
    let b = ai.alloc(16, MemDomain::DeviceLocal).unwrap();
    ai.begin_graph_capture().unwrap();
    assert_eq!(ai.d2d(&a, 0, &a, 1, 4), Err(AccelError::InvalidResource));
    assert_eq!(ai.memset(&b, 15, 7, 2), Err(AccelError::InvalidResource));
    ai.memset(&a, 1, 7, 5).unwrap();
    ai.d2d(&b, 2, &a, 1, 5).unwrap();
    let graph = ai.end_graph_capture().unwrap();
    ai.free(a.clone()).unwrap();
    assert_eq!(ai.buffer_len(&a), Err(AccelError::InvalidResource));
    let token = CancelToken::default();
    token.cancel();
    assert_eq!(ai.launch_graph(&graph, BackgroundAi, token), SubmitOutcome::Cancelled);
    assert!(peer.streams.borrow().is_empty());
    for _ in 0..2 {
        let f = accepted(ai.launch_graph(&graph, BackgroundAi, CancelToken::default()));
        assert_eq!(peer.streams.borrow().last().unwrap().len(), 92);
        peer.busy.set(false);
        ai.sync().unwrap();
        ai.release_fence(f).unwrap();
    }
    let f = accepted(ai.launch_graph(&graph, BackgroundAi, CancelToken::default()));
    ai.destroy_graph(graph).unwrap();
    ai.free(b).unwrap();
    assert_eq!(peer.ram.0.borrow().len(), 4);
    peer.busy.set(false);
    assert_eq!(ai.fence_state(f), Ok(FenceState::Completed));
    assert!(peer.ram.0.borrow().is_empty());
}

#[test]
fn stream_generation_rejects_recycled_handles_and_invalid_bindings() {
    let mut device = Mock::default();
    let mut cpu = device.ram.clone();
    let stream = || AgxStream::new(0, Arc::default(), || (0, u64::MAX), |_, _| 1).unwrap();
    let (old, old_kernel, old_graph, old_fence) = {
        let mut first = stream();
        let mut ai = first.bind(&mut device, &mut cpu);
        let x = ai.alloc(1024, UnifiedShared).unwrap();
        let kernel = ai.compile_splash_ir(spec(RELU, "relu")).unwrap();
        ai.begin_graph_capture().unwrap();
        relu(&mut ai, &x, &x);
        let graph = ai.end_graph_capture().unwrap();
        let f = accepted(ai.submit_batch(BackgroundAi, CancelToken::default()));
        ai.sync().unwrap();
        (x, kernel, graph, f)
    };
    let mut second = stream();
    let mut ai = second.bind(&mut device, &mut cpu);
    let x = ai.alloc(1024, UnifiedShared).unwrap();
    assert_eq!(x.slot(), old.slot());
    assert_ne!(x.stream(), old.stream());
    let k = ai.compile_splash_ir(spec(RELU, "relu")).unwrap();
    assert_eq!(k.id(), old_kernel.id());
    assert_eq!(ai.free(old), Err(AccelError::InvalidResource));
    assert_eq!(ai.launch_kernel(old_kernel, LAUNCH, Arc::from([])), Err(AccelError::InvalidResource));
    assert_eq!(ai.launch_graph(&old_graph, BackgroundAi, CancelToken::default()), SubmitOutcome::InvalidResource);
    assert_eq!(ai.fence_state(old_fence), Err(AccelError::InvalidResource));
    let args = |name: &str, offset| Arc::from([
        ("x".into(), KernelArg::Buffer(x.clone(), 0)),
        (name.into(), KernelArg::Buffer(x.clone(), offset)),
    ]);
    assert_eq!(ai.launch_kernel(k.clone(), LAUNCH, args("x", 0)), Err(AccelError::InvalidLayout));
    assert_eq!(ai.launch_kernel(k.clone(), LAUNCH, args("y", 4)),
        Err(AccelError::Unsupported(UnsupportedReason::Layout)));
    assert_eq!(ai.launch_kernel(k.clone(), Launch { block: [32, 1, 1], ..LAUNCH }, args("y", 0)),
        Err(AccelError::Unsupported(UnsupportedReason::Launch)));
    assert_eq!(ai.launch_kernel(k, Launch { grid: [u32::MAX, 1, 1], ..LAUNCH }, args("y", 0)),
        Err(AccelError::Overflow));
    ai.sync().unwrap();
}

#[test]
fn invalid_tail_rejects_whole_batch_and_failed_renewal_terminates_its_fence() {
    let mut device = Mock::default();
    let peer = device.clone();
    let mut cpu = device.ram.clone();
    let qos = Arc::new(GpuQosArbiter::default());
    let mut worker = AgxStream::new(0, qos.clone(), || (1, u64::MAX),
        |_, launch| if launch.grid[0] == 1 { 750_000 } else { 750_001 }).unwrap();
    let mut ai = worker.bind(&mut device, &mut cpu);
    let x = ai.alloc(2048, UnifiedShared).unwrap();
    let y = ai.alloc(2048, UnifiedShared).unwrap();
    relu(&mut ai, &x, &y);
    let k = ai.compile_splash_ir(spec(RELU, "relu")).unwrap();
    ai.launch_kernel(k, Launch { grid: [2, 1, 1], ..LAUNCH }, Arc::from([
        ("x".into(), KernelArg::Buffer(x.clone(), 0)),
        ("y".into(), KernelArg::Buffer(y.clone(), 0)),
    ])).unwrap();
    assert_eq!(ai.submit_batch(BackgroundAi, CancelToken::default()),
        SubmitOutcome::Unsupported(UnsupportedReason::Launch));
    assert!(peer.streams.borrow().is_empty());
    let cancelled = CancelToken::default();
    cancelled.cancel();
    assert_eq!(ai.submit_batch(InteractiveAi, cancelled), SubmitOutcome::Cancelled);
    ai.sync().unwrap();
    relu(&mut ai, &x, &y);
    relu(&mut ai, &y, &x);
    let f = accepted(ai.submit_batch(BackgroundAi, CancelToken::default()));
    peer.busy.set(false);
    peer.reject.set(Some(FwError::Memory(AgxMemError::OutOfMemory)));
    assert_eq!(ai.fence_state(f), Ok(FenceState::Failed(AccelError::InvalidResource)));
    assert!(!qos.is_active(GpuClass::BackgroundAi));
    assert_eq!(peer.streams.borrow().len(), 1);
    ai.release_fence(f).unwrap();
}
