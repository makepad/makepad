//! SPIR-V through the Vulkan executor and the domain's SM120 command stream.
#![cfg(feature = "mock-hw")]
#![forbid(unsafe_code)]

use makepad_os_gpu_exec::*;
use makepad_os_nv::gpu_exec::{NvGpuContext, NvIsaBackend};
use makepad_os_nv::{NvConfig, NvDevice, NvTransport, SimNvTransport};
use makepad_shader::spirv::*;
use std::sync::{Arc, Mutex};

type Device<'a> = Arc<Mutex<NvDevice<'a, SimNvTransport>>>;
type Exec<'a> = VkExec<NvGpuContext<'a, SimNvTransport>>;

fn device(tx: &SimNvTransport) -> Device<'_> {
    Arc::new(Mutex::new(NvDevice::probe_and_boot_with(tx, None, NvConfig::mock()).unwrap()))
}

fn shutdown(tx: &SimNvTransport, dev: Device<'_>) {
    let dev = Arc::into_inner(dev).expect("all contexts released").into_inner().unwrap();
    assert_eq!((dev.domain_channel_count(), dev.vram_live_allocs(), dev.pinned_live_count()), (0, 0, 0));
    dev.shutdown().unwrap();
    assert_eq!(tx.live_dma_allocs(), 0);
    assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
}

fn executor<'a>(dev: &Device<'a>) -> Exec<'a> {
    VkExec::new(NvGpuContext::new(dev.clone(), 256 << 10).unwrap(), Arc::new(NvIsaBackend))
}

#[test]
fn logical_domain_is_not_a_physical_guest_provider() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    assert!(matches!(dev.lock().unwrap().guest_factory(), Err(GpuError::Unsupported)));
    shutdown(&tx, dev);
}

const GROUPS: u32 = 3;
const WIDTH: u32 = 8;
const BYTES: u64 = (GROUPS * WIDTH * 4) as u64;

// dst[i + base] = dst[i] + src[i] * scale, i = GlobalInvocationId.x.
// The store index lets the fault test exercise the GPU page walk with valid descriptors.
fn vec_add_spirv() -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let xyz = b.type_vector(u, 3);
    let ptr = b.type_pointer(SC_INPUT, xyz);
    let gid = b.global_variable(ptr, SC_INPUT, 0);
    b.decorate(gid, DECO_BUILT_IN, &[BUILTIN_GLOBAL_INVOCATION_ID]);

    let array = b.type_runtime_array(u, 4);
    let block = b.intern_type(OP_TYPE_STRUCT, &[array]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
    let [src, dst] = [0, 1].map(|binding| {
        let var = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
        b.decorate(var, DECO_DESCRIPTOR_SET, &[0]);
        b.decorate(var, DECO_BINDING, &[binding]);
        var
    });
    b.decorate(src, DECO_NON_WRITABLE, &[]);
    let params = b.intern_type(OP_TYPE_STRUCT, &[u, u]);
    b.decorate(params, DECO_BLOCK, &[]);
    b.member_decorate(params, 0, DECO_OFFSET, &[0]);
    b.member_decorate(params, 1, DECO_OFFSET, &[4]);
    let ptr = b.type_pointer(SC_PUSH_CONSTANT, params);
    let push = b.global_variable(ptr, SC_PUSH_CONSTANT, 0);
    let param = b.type_pointer(SC_PUSH_CONSTANT, u);
    let elem = b.type_pointer(SC_STORAGE_BUFFER, u);
    let (zero, one) = (b.const_u32(0), b.const_u32(1));
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let (main, label) = (b.id(), b.id());
    b.entry_point(EXEC_MODEL_GL_COMPUTE, main, "main", &[gid]);
    b.execution_mode_args(main, EXEC_MODE_LOCAL_SIZE, &[WIDTH, 1, 1]);
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    let mut emit = |op, ty, args: &[u32]| {
        let id = b.id();
        let mut operands = vec![ty, id];
        operands.extend_from_slice(args);
        spv_inst(&mut b.functions, op, &operands);
        id
    };
    let id = emit(OP_LOAD, xyz, &[gid]);
    let i = emit(OP_COMPOSITE_EXTRACT, u, &[id, 0]);
    let [scale, base] = [zero, one].map(|member| {
        let p = emit(OP_ACCESS_CHAIN, param, &[push, member]);
        emit(OP_LOAD, u, &[p])
    });
    let [x, y] = [src, dst].map(|buf| {
        let p = emit(OP_ACCESS_CHAIN, elem, &[buf, zero, i]);
        emit(OP_LOAD, u, &[p])
    });
    let product = emit(OP_I_MUL, u, &[x, scale]);
    let sum = emit(OP_I_ADD, u, &[y, product]);
    let index = emit(OP_I_ADD, u, &[i, base]);
    let out = emit(OP_ACCESS_CHAIN, elem, &[dst, zero, index]);
    spv_inst(&mut b.functions, OP_STORE, &[out, sum]);
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

fn buffer(vm: &mut Exec<'_>, place: Placement) -> (Handle, Handle) {
    let mem = vm.allocate_memory(BYTES, 16, place).unwrap();
    let buf = vm.create_buffer(BYTES, BufferUsage::STORAGE | BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST).unwrap();
    vm.bind_buffer_memory(buf, mem, 0).unwrap();
    (mem, buf)
}

fn words(f: impl Fn(u32) -> u32) -> Vec<u8> {
    (0..GROUPS * WIDTH).flat_map(|i| f(i).to_le_bytes()).collect()
}

fn read(vm: &Exec<'_>, mem: Handle) -> Vec<u8> {
    let mut bytes = vec![0; BYTES as usize];
    vm.read_memory(mem, 0, &mut bytes).unwrap();
    bytes
}

fn recording(vm: &mut Exec<'_>) -> Handle {
    let cmd = vm.create_command_buffer().unwrap();
    vm.begin(cmd).unwrap();
    cmd
}

fn add(vm: &mut Exec<'_>, cmd: Handle, src: Handle, dst: Handle, scale: u32, base: u32) {
    let module = vm.create_shader_module(&vec_add_spirv()).unwrap();
    let bindings = [0, 1].map(|binding| DescriptorBinding { binding, ty: DescriptorType::StorageBuffer });
    let sets = vm.create_descriptor_set_layout(&bindings).unwrap();
    let layout = vm.create_pipeline_layout(&[sets], Some(PushRange { offset: 0, size: 8 })).unwrap();
    let pipeline = vm.create_compute_pipeline(layout, module, "main").unwrap();
    let set = vm.allocate_descriptor_set(sets).unwrap();
    vm.write_descriptor(set, 0, src, 0, BYTES).unwrap();
    vm.write_descriptor(set, 1, dst, 0, BYTES).unwrap();
    vm.bind_pipeline(cmd, pipeline).unwrap();
    vm.bind_descriptor_sets(cmd, 0, &[set], &[]).unwrap();
    vm.push_constants(cmd, 0, &scale.to_le_bytes()).unwrap();
    vm.push_constants(cmd, 4, &base.to_le_bytes()).unwrap();
    vm.dispatch(cmd, [GROUPS, 1, 1]).unwrap();
}

fn complete(vm: &mut Exec<'_>, cmd: Handle) -> u64 {
    let fence = vm.create_fence().unwrap();
    let SubmitOutcome::Submitted(seq) = vm.submit(&[cmd], Some(fence)).unwrap() else { panic!("busy on an idle VM") };
    assert!(seq > 0);
    assert!(!vm.fence_status(fence).unwrap());
    assert_eq!(vm.poll_fences(), Ok(seq));
    assert!(vm.fence_status(fence).unwrap());
    seq
}

#[test]
fn tier2_spirv_compute_vec_add_and_push_constants() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let initial = dev.lock().unwrap().free_vram_bytes();
    let mut vm = executor(&dev);
    let (x, src) = buffer(&mut vm, Placement::HostVisible);
    let (y, dst) = buffer(&mut vm, Placement::HostVisible);
    vm.write_memory(x, 0, &words(|i| i * i + 1)).unwrap();
    vm.write_memory(y, 0, &words(|i| i + 23)).unwrap();
    let cmd = recording(&mut vm);
    add(&mut vm, cmd, src, dst, 7, 0);
    vm.end(cmd).unwrap();
    complete(&mut vm, cmd);
    assert_eq!(read(&vm, y), words(|i| i + 23 + 7 * (i * i + 1)));
    assert_eq!(read(&vm, x), words(|i| i * i + 1));
    let stats = tx.with_hw(|hw, _| hw.stats);
    assert_eq!((stats.launches, stats.threads), (1, u64::from(GROUPS * WIDTH)));
    assert!(stats.sass_insts > stats.threads);
    // Two banks in the same submission must retain their own push values.
    let pair = recording(&mut vm);
    add(&mut vm, pair, src, dst, 3, 0);
    vm.pipeline_barrier(pair).unwrap();
    add(&mut vm, pair, src, dst, 11, 0);
    vm.end(pair).unwrap();
    complete(&mut vm, pair);
    assert_eq!(read(&vm, y), words(|i| i + 23 + (7 + 3 + 11) * (i * i + 1)));
    let vram = initial - dev.lock().unwrap().free_vram_bytes();
    assert!(vram > vm.context().budget().cap, "includes the separate code allocations");
    let dma = 2 * 4096 + NvConfig::mock().staging_bytes as u64;
    assert_eq!(vm.destroy(), Teardown { reclaimed_bytes: vram + dma, quarantined_bytes: 0 });
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial);
    shutdown(&tx, dev);
}

#[test]
fn tier2_copy_fill_write_barrier_dispatch_chain() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = executor(&dev);
    let (_, upload) = buffer(&mut vm, Placement::Device);
    let (_, src) = buffer(&mut vm, Placement::Device);
    let (_, dst) = buffer(&mut vm, Placement::Device);
    let (result, host) = buffer(&mut vm, Placement::HostVisible);
    let cmd = recording(&mut vm);
    vm.update_buffer(cmd, upload, 0, &words(|i| 3 * i + 2)).unwrap();
    vm.fill_buffer(cmd, dst, 0, BYTES, 0x1234_5678).unwrap();
    vm.copy_buffer(cmd, upload, 0, src, 0, BYTES).unwrap();
    vm.pipeline_barrier(cmd).unwrap();
    add(&mut vm, cmd, src, dst, 13, 0);
    vm.pipeline_barrier(cmd).unwrap();
    vm.copy_buffer(cmd, dst, 0, host, 0, BYTES).unwrap();
    vm.end(cmd).unwrap();
    let before = tx.with_hw(|hw, _| hw.stats);
    complete(&mut vm, cmd);
    let after = tx.with_hw(|hw, _| hw.stats);
    assert_eq!(after.doorbells - before.doorbells, 1);
    assert_eq!(after.ce_launches - before.ce_launches, 4);
    assert_eq!(after.launches - before.launches, 1);
    assert_eq!(read(&vm, result), words(|i| 0x1234_5678 + 13 * (3 * i + 2)));
    assert_eq!(vm.destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}

#[test]
fn tier2_multi_vm_isolation_and_fault_containment() {
    let tx = SimNvTransport::default();
    let mut driver = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
    let canary = driver.upload_sass(&makepad_os_nv::launch::canary_sass(0xCAFE_BABE).unwrap()).unwrap();
    let target = driver.alloc_vram(4096, 4096).unwrap();
    let dev = Arc::new(Mutex::new(driver));
    let make_vm = || {
        let mut vm = executor(&dev);
        let (mem, dst) = buffer(&mut vm, Placement::Device);
        let va = vm.memory_info(mem).unwrap().va;
        let (input, src) = buffer(&mut vm, Placement::HostVisible);
        vm.write_memory(input, 0, &words(|i| i + 1)).unwrap();
        (va, vm, src, dst)
    };
    // Choose the lower allocation as the writer so its unsigned index can reach the other.
    let (a, b) = (make_vm(), make_vm());
    let ((va_a, mut vm_a, src_a, dst_a), (va_b, mut vm_b, src_b, dst_b)) = if a.0 > b.0 { (a, b) } else { (b, a) };
    let (id_a, id_b) = (vm_a.context().domain_id(), vm_b.context().domain_id());
    {
        let d = dev.lock().unwrap();
        assert_ne!(d.domain_pdb_dma(id_a), d.domain_pdb_dma(id_b));
        assert!(d.domain_va_walk(id_a, va_a).unwrap().3);
        assert_eq!(d.domain_va_walk(id_b, va_a), None);
        assert_eq!(d.domain_va_walk(id_a, va_b), None);
    }
    let (result, host) = buffer(&mut vm_a, Placement::HostVisible);
    let good = recording(&mut vm_a);
    add(&mut vm_a, good, src_a, dst_a, 5, 0);
    vm_a.pipeline_barrier(good).unwrap();
    vm_a.copy_buffer(good, dst_a, 0, host, 0, BYTES).unwrap();
    vm_a.end(good).unwrap();
    let first = complete(&mut vm_a, good);
    assert_eq!(read(&vm_a, result), words(|i| 5 * (i + 1)));

    let bad = recording(&mut vm_b);
    let base = u32::try_from((va_a - va_b) / 4).unwrap();
    add(&mut vm_b, bad, src_b, dst_b, 11, base);
    vm_b.end(bad).unwrap();
    assert!(matches!(vm_b.submit(&[bad], None), Ok(SubmitOutcome::Submitted(_))));
    let lost = GpuError::ContextLost(Fault::Mmu { va: va_a });
    assert_eq!(vm_b.poll_fences(), Err(lost.clone()));
    assert_eq!(vm_b.submit(&[bad], None), Err(lost));
    assert_eq!(tx.with_hw(|hw, _| hw.stats.mmu_faults), 1);

    // Accumulation also verifies the failed write left A's previous result intact.
    assert!(complete(&mut vm_a, good) > first);
    assert_eq!(read(&vm_a, result), words(|i| 10 * (i + 1)));
    {
        let mut d = dev.lock().unwrap();
        assert_eq!(d.info().chid, 0);
        let seq = d.launch_kernel(&canary, [1; 3], &target.0.to_le_bytes()).unwrap();
        assert_eq!(d.completed_fence(), seq);
        let mut word = [0; 4];
        tx.bar1_read(d.bar1_offset(target).unwrap(), &mut word).unwrap();
        assert_eq!(word, 0xCAFE_BABEu32.to_le_bytes());
        assert_eq!((d.fault_va(), d.domain_fault_va(id_a), d.domain_fault_va(id_b)), (None, None, Some(va_a)));
        d.free_vram(target).unwrap();
        d.free_kernel(canary).unwrap();
    }
    assert_eq!(vm_b.destroy().quarantined_bytes, 0);
    assert_eq!(vm_a.destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}

// MockHw completes inside the doorbell. Hold back or forge the shader-writable
// timeline word to exercise retirement independently of that synchronous work.
fn set_completion(tx: &SimNvTransport, dev: &Device<'_>, vm: &NvGpuContext<'_, SimNvTransport>, value: u64) {
    use makepad_os_nv::mock_hw::MockMem;
    // map_sys_with reserves GPFIFO, pushbuffer, then semaphore on 64 KiB boundaries.
    let sem = makepad_os_nv::GPU_VA_BASE + 2 * (1 << 16);
    let (_, bus, _, writable) = dev.lock().unwrap().domain_va_walk(vm.domain_id(), sem).unwrap();
    assert!(writable);
    assert!(tx.with_hw(|_, mem| mem.sys_write(bus, &value.to_le_bytes())));
    assert_eq!(dev.lock().unwrap().domain_completed_fence(vm.domain_id()), Ok(value));
}

#[test]
fn tier2_untrusted_fence_subheap_and_teardown_accounting() {
    const PAGE: u64 = 4096;
    const CAP: u64 = 4 * PAGE;
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let initial = dev.lock().unwrap().free_vram_bytes();
    let dirty = {
        let mut d = dev.lock().unwrap();
        let ptr = d.alloc_vram(CAP, PAGE).unwrap();
        tx.bar1_write(d.bar1_offset(ptr).unwrap(), &[0xA5; CAP as usize]).unwrap();
        d.free_vram(ptr).unwrap();
        ptr
    };
    let mut a = NvGpuContext::new(dev.clone(), CAP).unwrap();
    let mut b = NvGpuContext::new(dev.clone(), 3 * PAGE).unwrap();
    let data = a.alloc(PAGE, 2 * PAGE, Placement::Device).unwrap();
    assert_eq!(data.va, dirty.0);
    assert_eq!(data.va % (2 * PAGE), 0);
    let mut scrubbed = [0xA5; CAP as usize];
    tx.bar1_read(dev.lock().unwrap().bar1_offset(dirty).unwrap(), &mut scrubbed).unwrap();
    assert!(scrubbed.iter().all(|&b| b == 0));
    let host = a.alloc(33, 2 * PAGE, Placement::HostVisible).unwrap();
    let pages = host.host.unwrap();
    assert!(pages.kva != 0 && pages.bus != 0 && pages.len == PAGE);
    assert_eq!(host.va % (2 * PAGE), 0);
    let mut bytes = [1; 33];
    a.read_host(host.id, 0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 33]);
    assert_eq!(a.write_host(host.id, 32, &[1, 2]), Err(GpuError::OutOfBounds));
    assert_eq!(a.read_host(host.id, u64::MAX, &mut bytes), Err(GpuError::OutOfBounds));
    assert_eq!(a.read_host(data.id, 0, &mut bytes), Err(GpuError::Unsupported));
    {
        let d = dev.lock().unwrap();
        let (_, bus, _, writable) = d.domain_va_walk(a.domain_id(), host.va).unwrap();
        assert_eq!((bus, writable), (pages.bus, true));
        assert_eq!(d.domain_va_walk(b.domain_id(), host.va), None);
        assert!(d.gpu_va_walk(host.va).is_none_or(|(_, bus, _, _)| bus != pages.bus));
        assert_eq!(d.free_vram_bytes(), initial - CAP - 3 * PAGE);
    }
    let seq = a.try_submit(&[Cmd::Fill { dst: data.id, off: 0, len: PAGE, word: 42 }]).unwrap().unwrap();
    set_completion(&tx, &dev, &a, seq - 1);
    a.free(data.id, seq);
    a.free(host.id, seq);
    assert_eq!(a.write_host(host.id, 0, &[0]), Err(GpuError::InvalidHandle));
    assert_eq!(a.poll().done, seq - 1);
    assert_eq!(a.budget(), Budget { cap: CAP, used: 3 * PAGE });
    assert_eq!(a.alloc(2 * PAGE, 1, Placement::Device), Err(GpuError::BudgetExceeded));
    assert_eq!(a.alloc(2 * PAGE, 1, Placement::HostVisible), Err(GpuError::BudgetExceeded));

    set_completion(&tx, &dev, &a, u64::MAX);
    assert_eq!(a.poll(), Progress { done: seq, fault: None });
    assert_eq!(a.budget().used, PAGE, "host pages stay charged");
    let reused = a.alloc(2 * PAGE, 1, Placement::Device).unwrap();
    assert_eq!(reused.va, data.va);
    assert_ne!(reused.id, data.id);
    for len in [PAGE, 2 * PAGE] {
        assert_ne!(b.alloc(len, PAGE, Placement::Device).unwrap().va, data.va);
    }
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial - CAP - 3 * PAGE);
    assert_eq!(dev.lock().unwrap().pinned_live_count(), 3);
    let staging = NvConfig::mock().staging_bytes as u64;
    assert_eq!(Box::new(a).destroy(), Teardown { reclaimed_bytes: CAP + PAGE + staging, quarantined_bytes: 0 });
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial - 3 * PAGE);
    assert_eq!(Box::new(b).destroy(), Teardown { reclaimed_bytes: 3 * PAGE + staging, quarantined_bytes: 0 });
    assert_eq!(dev.lock().unwrap().free_vram_bytes(), initial);
    shutdown(&tx, dev);
}

#[test]
fn tier2_ring_backpressure_all_or_nothing() {
    let tx = SimNvTransport::default();
    let dev = device(&tx);
    let mut vm = NvGpuContext::new(dev.clone(), 128 << 10).unwrap();
    let host = vm.alloc(MAX_UPDATE_BYTES as u64, 4, Placement::HostVisible).unwrap();
    let data = vec![0xD5; MAX_UPDATE_BYTES];
    let write = || Cmd::Write { dst: host.id, off: 0, data: &data };
    let fill = || Cmd::Fill { dst: host.id, off: 0, len: 4, word: 0xDEAD_BEEF };
    let bad = Cmd::Copy { src: host.id, src_off: 0, dst: MemId(u32::MAX), dst_off: 0, len: 4 };
    let before = tx.with_hw(|hw, _| hw.stats.doorbells);
    assert_eq!(vm.try_submit(&[write(), bad]), Err(GpuError::InvalidHandle));
    assert_eq!(vm.try_submit(&[fill(), Cmd::EndPass]), Err(GpuError::Unsupported));
    assert_eq!(vm.try_submit(&[fill(), Cmd::Dispatch { kernel: KernelId(0), params: &[], groups: [1; 3] }]), Err(GpuError::InvalidHandle));
    {
        let _busy = dev.lock().unwrap();
        assert_eq!(vm.try_submit(&[fill()]), Ok(None));
        assert_eq!(vm.poll(), Progress { done: 0, fault: None });
    }
    assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), before);
    let mut last = 0;
    for _ in 0..NvConfig::mock().staging_bytes / MAX_UPDATE_BYTES {
        let f = vm.try_submit(&[write()]).unwrap().unwrap();
        assert!(f > last);
        last = f;
    }
    let batch = [fill(), Cmd::Barrier, Cmd::Write { dst: host.id, off: 4, data: &[5, 6, 7, 8] }];
    let before = tx.with_hw(|hw, _| hw.stats);
    assert_eq!(vm.try_submit(&batch), Ok(None));
    let after = tx.with_hw(|hw, _| hw.stats);
    assert_eq!((after.doorbells, after.gp_entries, after.ce_launches), (before.doorbells, before.gp_entries, before.ce_launches));
    assert_eq!(dev.lock().unwrap().domain_last_fence(vm.domain_id()), Some(last));
    let mut got = vec![0; MAX_UPDATE_BYTES];
    vm.read_host(host.id, 0, &mut got).unwrap();
    assert_eq!(got, data);
    assert_eq!(vm.poll().done, last);
    assert_eq!(vm.try_submit(&batch), Ok(Some(last + 1)));
    assert_eq!(vm.poll().done, last + 1);
    vm.read_host(host.id, 0, &mut got).unwrap();
    assert_eq!(&got[..4], &0xDEAD_BEEFu32.to_le_bytes());
    assert_eq!(&got[4..8], &[5, 6, 7, 8]);
    assert_eq!(got[8..], data[8..]);
    assert_eq!(Box::new(vm).destroy().quarantined_bytes, 0);
    shutdown(&tx, dev);
}
