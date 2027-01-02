use super::*;
use makepad_shader::spirv::*;
use soft::{MockIsaBackend, SoftCmd, SoftContext};
use GpuError::*;

mod pixels;

type Exec = VkExec<SoftContext>;

fn executor(cap: u64) -> Exec {
    VkExec::new(SoftContext::new(cap), Arc::new(MockIsaBackend))
}

fn buffer(exec: &mut Exec, mem: Handle, off: u64, size: u64, usage: BufferUsage) -> Handle {
    let buf = exec.create_buffer(size, usage).unwrap();
    exec.bind_buffer_memory(buf, mem, off).unwrap();
    buf
}

fn recording(exec: &mut Exec) -> Handle {
    let cmd = exec.create_command_buffer().unwrap();
    exec.begin(cmd).unwrap();
    cmd
}

fn barrier(exec: &mut Exec) -> Handle {
    let cmd = recording(exec);
    exec.pipeline_barrier(cmd).unwrap();
    exec.end(cmd).unwrap();
    cmd
}

#[test]
fn viewport_accepts_inverted_y_and_rejects_nonfinite_edges() {
    let mut e = executor(64);
    let cmd = recording(&mut e);
    e.set_viewport(cmd, [2., 12., 8., -10., 0., 1.]).unwrap();
    for viewport in [
        [0., 0., 2., -0., 0., 1.],
        [0., 0., -2., 4., 0., 1.],
        [f32::MAX, 0., f32::MAX, 2., 0., 1.],
        [0., f32::MIN, 2., f32::MIN, 0., 1.],
        [0., f32::NAN, 2., -1., 0., 1.],
        [0., 2., 2., -1., 0., 1.5],
    ] {
        assert_eq!(e.set_viewport(cmd, viewport), Err(OutOfBounds));
    }
}

#[test]
fn hostile_and_recycled_handles_cannot_reach_new_objects() {
    let mut e = executor(64);
    let mem = e.allocate_memory(64, 16, Placement::HostVisible).unwrap();
    let old = buffer(&mut e, mem, 0, 64, BufferUsage::TRANSFER_DST);
    let cmd = recording(&mut e);
    e.fill_buffer(cmd, old, 0, 64, 7).unwrap();
    e.end(cmd).unwrap();
    e.destroy_buffer(old).unwrap();
    let replacement = buffer(&mut e, mem, 0, 64, BufferUsage::TRANSFER_DST);
    assert_eq!(old.0 as u32, replacement.0 as u32);
    assert_ne!(old, replacement);
    for bad in [Handle(0), Handle(u64::MAX), Handle(1 << 60), mem, old, cmd] {
        assert_eq!(e.destroy_buffer(bad), Err(InvalidHandle));
    }
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    e.begin(cmd).unwrap();
    e.fill_buffer(cmd, replacement, 0, 64, 8).unwrap();
    e.end(cmd).unwrap();
    e.free_memory(mem).unwrap();
    let new_mem = e.allocate_memory(64, 16, Placement::HostVisible).unwrap();
    assert_eq!(e.read_memory(mem, 0, &mut [0]), Err(InvalidHandle));
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    let mut bytes = [1; 64];
    e.read_memory(new_mem, 0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 64]);
}

#[test]
fn memory_and_transfer_validation_includes_overflows_and_update_limit() {
    let mut e = executor(131072);
    assert_eq!(e.allocate_memory(0, 16, Placement::Device), Err(OutOfBounds));
    assert_eq!(e.allocate_memory(32, 0, Placement::Device), Err(InvalidAlignment));
    assert_eq!(e.allocate_memory(32, 3, Placement::Device), Err(InvalidAlignment));
    let mem = e.allocate_memory(65536, 256, Placement::HostVisible).unwrap();
    let device = e.allocate_memory(64, 16, Placement::Device).unwrap();
    assert_eq!(e.memory_info(mem).unwrap().va % 256, 0);
    assert_eq!(e.write_memory(mem, u64::MAX, &[1, 2]), Err(OutOfBounds));
    assert_eq!(e.read_memory(mem, 65535, &mut [0; 2]), Err(OutOfBounds));
    assert_eq!(e.read_memory(device, 0, &mut [0]), Err(Unsupported));
    assert_eq!(e.write_memory(device, 0, &[1]), Err(Unsupported));
    let usage = BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST;
    let buf = e.create_buffer(65536, usage).unwrap();
    assert_eq!(e.bind_buffer_memory(buf, mem, 1), Err(InvalidAlignment));
    assert_eq!(e.bind_buffer_memory(buf, mem, u64::MAX - 15), Err(OutOfBounds));
    assert_eq!(e.bind_buffer_memory(buf, mem, 16), Err(OutOfBounds));
    e.bind_buffer_memory(buf, mem, 0).unwrap();
    assert_eq!(e.bind_buffer_memory(buf, mem, 0), Err(InvalidHandle));
    let alias = buffer(&mut e, mem, 16, 64, usage);
    let cmd = recording(&mut e);
    assert_eq!(e.fill_buffer(cmd, buf, 0, 5, 0), Err(InvalidAlignment));
    assert_eq!(e.fill_buffer(cmd, buf, 4, u64::MAX - 3, 0), Err(OutOfBounds));
    assert_eq!(e.update_buffer(cmd, buf, 2, &[1; 4]), Err(InvalidAlignment));
    assert_eq!(e.update_buffer(cmd, buf, 0, &[]), Err(OutOfBounds));
    assert_eq!(e.update_buffer(cmd, buf, 0, &vec![0; MAX_UPDATE_BYTES + 4]), Err(OutOfBounds));
    assert_eq!(e.copy_buffer(cmd, buf, 8, alias, 0, 16), Err(OutOfBounds));
    assert_eq!(e.copy_buffer(cmd, buf, u64::MAX, alias, 0, 4), Err(OutOfBounds));
    e.update_buffer(cmd, buf, 0, &vec![42; MAX_UPDATE_BYTES]).unwrap();
    e.end(cmd).unwrap();
    e.submit(&[cmd], None).unwrap();
    let mut bytes = vec![0; MAX_UPDATE_BYTES];
    e.read_memory(mem, 0, &mut bytes).unwrap();
    assert_eq!(bytes, vec![42; MAX_UPDATE_BYTES]);
}

#[test]
fn transfers_snapshot_updates_and_respect_bound_offsets_and_order() {
    let mut e = executor(256);
    let host = e.allocate_memory(128, 16, Placement::HostVisible).unwrap();
    let device = e.allocate_memory(128, 16, Placement::Device).unwrap();
    let usage = BufferUsage::TRANSFER_SRC | BufferUsage::TRANSFER_DST;
    let staging = buffer(&mut e, host, 32, 64, usage);
    let dst = buffer(&mut e, device, 16, 64, usage);
    e.write_memory(host, 32, &[9, 8, 7, 6]).unwrap();
    let cmd = recording(&mut e);
    e.fill_buffer(cmd, dst, 4, 16, 0x11223344).unwrap();
    e.copy_buffer(cmd, staging, 0, dst, 8, 4).unwrap();
    let mut data = [1, 2, 3, 4];
    e.update_buffer(cmd, dst, 12, &data).unwrap();
    data.fill(0);
    e.pipeline_barrier(cmd).unwrap();
    e.copy_buffer(cmd, dst, 4, staging, 4, 16).unwrap();
    e.end(cmd).unwrap();
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(1)));
    let mut bytes = [0; 24];
    e.read_memory(host, 32, &mut bytes).unwrap();
    assert_eq!(bytes, [9, 8, 7, 6, 0x44, 0x33, 0x22, 0x11, 9, 8, 7, 6,
        1, 2, 3, 4, 0x44, 0x33, 0x22, 0x11, 0, 0, 0, 0]);
    assert_eq!(e.context().commands(), &[SoftCmd::Barrier]);
}

#[test]
fn image_footprints_and_render_pass_state_are_checked() {
    let mut e = executor(1536);
    let mem = e.allocate_memory(1536, 256, Placement::HostVisible).unwrap();
    let info = ImageCreateInfo {
        width: 5, height: 3, format: ImageFormat::Rgba8, row_pitch: None,
        usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC, samples: Samples::One,
    };
    for (width, height, row_pitch) in [(0, 3, None), (5, 0, None), (u32::MAX, 1, None),
        (u32::MAX / 4, 1, None), (5, 3, Some(16))] {
        assert_eq!(e.create_image(ImageCreateInfo { width, height, row_pitch, ..info }), Err(OutOfBounds));
    }
    assert_eq!(e.create_image(ImageCreateInfo { row_pitch: Some(21), ..info }), Err(InvalidAlignment));
    let color = e.create_image(info).unwrap();
    let cmd = recording(&mut e);
    let clear = Clear { color: Some([0.0, 0.25, 0.5, 1.0]), depth: None };
    assert_eq!(e.end_render_pass(cmd), Err(InvalidHandle));
    assert_eq!(e.begin_render_pass(cmd, color, None, clear), Err(InvalidHandle));
    assert_eq!(e.bind_image_memory(color, mem, 1), Err(InvalidAlignment));
    assert_eq!(e.bind_image_memory(color, mem, u64::MAX - 255), Err(OutOfBounds));
    assert_eq!(e.bind_image_memory(color, mem, 1024), Err(OutOfBounds));
    e.bind_image_memory(color, mem, 768).unwrap();
    assert_eq!(e.bind_image_memory(color, mem, 0), Err(InvalidHandle));
    assert_eq!(e.destroy_buffer(color), Err(InvalidHandle));
    let depth = e.create_image(ImageCreateInfo {
        format: ImageFormat::D32F, usage: ImageUsage::DEPTH_ATTACHMENT, height: 2, ..info
    }).unwrap();
    e.bind_image_memory(depth, mem, 0).unwrap();
    assert_eq!(e.begin_render_pass(cmd, depth, None, clear), Err(Unsupported));
    assert_eq!(e.begin_render_pass(cmd, color, Some(color), clear), Err(Unsupported));
    assert_eq!(e.begin_render_pass(cmd, color, Some(depth), clear), Err(OutOfBounds));
    let readback = buffer(&mut e, mem, 512, 64, BufferUsage::TRANSFER_DST);
    assert_eq!(e.destroy_image(readback), Err(InvalidHandle));
    e.begin_render_pass(cmd, color, None, clear).unwrap();
    assert_eq!(e.begin_render_pass(cmd, color, None, clear), Err(InvalidHandle));
    assert_eq!(e.copy_image_to_buffer(cmd, color, [0, 0, 5, 3], readback, 0, 20), Err(InvalidHandle));
    assert_eq!(e.end(cmd), Err(InvalidHandle));
    e.end_render_pass(cmd).unwrap();
    assert_eq!(e.end_render_pass(cmd), Err(InvalidHandle));
    e.copy_image_to_buffer(cmd, color, [0, 0, 5, 3], readback, 0, 20).unwrap();
    e.end(cmd).unwrap();
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(1)));
    let mut data = [0; 60];
    e.read_memory(mem, 512, &mut data).unwrap();
    assert_eq!(data.as_slice(), [0, 64, 128, 255].repeat(15));
    let mut row = [0; 24];
    e.read_memory(mem, 768 + 2 * 256, &mut row).unwrap();
    assert_eq!(&row[..20], [0, 64, 128, 255].repeat(5));
    assert_eq!(&row[20..], &[0; 4]);
    e.destroy_image(color).unwrap();
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    assert_eq!(e.context().commands().len(), 2);
}

#[test]
fn pitch_linear_clears_and_copies_preserve_padding_and_subrectangles() {
    let mut e = executor(1024);
    let mem = e.allocate_memory(1024, 256, Placement::HostVisible).unwrap();
    let color = e.create_image(ImageCreateInfo {
        width: 5, height: 3, format: ImageFormat::Bgra8, row_pitch: Some(32),
        usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC | ImageUsage::TRANSFER_DST, samples: Samples::One,
    }).unwrap();
    let depth = e.create_image(ImageCreateInfo {
        width: 5, height: 3, format: ImageFormat::D32F, row_pitch: Some(24), usage: ImageUsage::DEPTH_ATTACHMENT, samples: Samples::One,
    }).unwrap();
    e.bind_image_memory(color, mem, 256).unwrap();
    e.bind_image_memory(depth, mem, 512).unwrap();
    let src = buffer(&mut e, mem, 0, 32, BufferUsage::TRANSFER_SRC);
    let dst = buffer(&mut e, mem, 768, 32, BufferUsage::TRANSFER_DST);
    let mut expected = [0xcc; 1024];
    for (i, b) in expected[..32].iter_mut().enumerate() { *b = i as u8; }
    e.write_memory(mem, 0, &expected).unwrap();
    let cmd = recording(&mut e);
    let clear = Clear { color: Some([1.0, 0.5, 0.25, 0.0]), depth: Some(0.625) };
    let rect = [1, 1, 3, 2];
    e.begin_render_pass(cmd, color, Some(depth), clear).unwrap();
    assert_eq!(e.copy_buffer_to_image(cmd, src, 4, 16, color, rect), Err(InvalidHandle));
    e.end_render_pass(cmd).unwrap();
    for bad in [[0, 0, 0, 1], [1, 0, 1, 0], [3, 1, 3, 1], [1, 2, 1, 2], [u32::MAX, 0, 1, 1],
        [0, 1, 1, u32::MAX]] {
        assert_eq!(e.copy_buffer_to_image(cmd, src, 0, 16, color, bad), Err(OutOfBounds));
        assert_eq!(e.copy_image_to_buffer(cmd, color, bad, dst, 0, 16), Err(OutOfBounds));
    }
    assert_eq!(e.copy_buffer_to_image(cmd, src, 4, 8, color, rect), Err(OutOfBounds));
    assert_eq!(e.copy_buffer_to_image(cmd, src, 8, 16, color, rect), Err(OutOfBounds));
    assert_eq!(e.copy_image_to_buffer(cmd, color, rect, dst, 8, 16), Err(OutOfBounds));
    assert_eq!(e.copy_image_to_buffer(cmd, color, rect, dst, u64::MAX - 3, 12), Err(OutOfBounds));
    assert_eq!(e.copy_image_to_buffer(cmd, color, rect, dst, 0, 13), Err(InvalidAlignment));
    e.copy_buffer_to_image(cmd, src, 4, 16, color, rect).unwrap();
    e.copy_image_to_buffer(cmd, color, rect, dst, 8, 12).unwrap();
    e.end(cmd).unwrap();
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(1)));

    for y in 0..3 {
        for x in 0..5 {
            let c = 256 + y * 32 + x * 4;
            let z = 512 + y * 24 + x * 4;
            expected[c..c + 4].copy_from_slice(&[64, 128, 255, 0]);
            expected[z..z + 4].copy_from_slice(&0.625f32.to_le_bytes());
        }
    }
    for y in 0..2 {
        let start = 4 + y * 16;
        expected.copy_within(start..start + 12, 256 + (y + 1) * 32 + 4);
        expected.copy_within(start..start + 12, 768 + 8 + y * 12);
    }
    let mut got = [0; 1024];
    e.read_memory(mem, 0, &mut got).unwrap();
    assert_eq!(got, expected);
}

#[test]
fn full_ring_and_invalid_batch_leave_work_and_fence_intact() {
    let mut e = executor(0);
    let cmd = barrier(&mut e);
    let other = recording(&mut e);
    let fence = e.create_fence().unwrap();
    assert_eq!(e.submit(&[cmd, other], Some(fence)), Err(InvalidHandle));
    assert_eq!(e.submit(&[cmd], Some(cmd)), Err(InvalidHandle));
    assert_eq!(e.pipeline_barrier(cmd), Err(InvalidHandle));
    e.soft_mut().set_ring_full(true);
    assert_eq!(e.submit(&[cmd], Some(fence)), Ok(SubmitOutcome::RingFull));
    assert!(e.context().commands().is_empty());
    assert_eq!(e.fence_status(fence), Ok(false));
    e.soft_mut().set_ring_full(false);
    assert_eq!(e.poll_fences(), Ok(0));
    assert_eq!(e.submit(&[cmd], Some(fence)), Ok(SubmitOutcome::Submitted(1)));
    assert_eq!(e.submit(&[cmd], Some(fence)), Err(InvalidHandle));
    assert_eq!(e.context().commands(), &[SoftCmd::Barrier]);
}

#[test]
fn fences_retire_in_order_and_frees_wait_for_the_last_submit() {
    let mut e = executor(64);
    let mem = e.allocate_memory(64, 16, Placement::Device).unwrap();
    let id = e.memory_info(mem).unwrap().id;
    let buf = buffer(&mut e, mem, 0, 64, BufferUsage::TRANSFER_DST);
    let cmd = recording(&mut e);
    e.fill_buffer(cmd, buf, 0, 64, 0).unwrap();
    e.end(cmd).unwrap();
    let a = e.create_fence().unwrap();
    let b = e.create_fence().unwrap();
    assert_eq!(e.submit(&[cmd], Some(a)), Ok(SubmitOutcome::Submitted(1)));
    assert_eq!(e.submit(&[cmd], Some(b)), Ok(SubmitOutcome::Submitted(2)));
    e.destroy_buffer(buf).unwrap();
    e.free_memory(mem).unwrap();
    assert_eq!(e.context().frees(), &[(id, 2)]);
    assert_eq!(e.reset_fence(a), Err(InvalidHandle));
    assert_eq!(e.fence_status(a), Ok(false));
    e.soft_mut().advance_to(1);
    assert_eq!(e.poll_fences(), Ok(1));
    assert_eq!(e.fence_status(a), Ok(true));
    assert_eq!(e.fence_status(b), Ok(false));
    assert_eq!(e.allocate_memory(1, 16, Placement::Device), Err(BudgetExceeded));
    e.reset_fence(a).unwrap();
    e.soft_mut().advance_to(2);
    assert_eq!(e.poll_fences(), Ok(2));
    assert_eq!(e.fence_status(a), Ok(false));
    assert_eq!(e.fence_status(b), Ok(true));
    assert_eq!(e.context().budget().used, 0);
    assert_eq!(e.destroy(), Teardown { reclaimed_bytes: 64, quarantined_bytes: 0 });
}

#[test]
fn budget_and_teardown_account_only_for_the_context_pool() {
    let mut e = executor(256);
    let a = e.allocate_memory(128, 16, Placement::HostVisible).unwrap();
    e.allocate_memory(64, 16, Placement::Device).unwrap();
    assert_eq!(e.allocate_memory(65, 16, Placement::Device), Err(BudgetExceeded));
    assert_eq!(e.allocate_memory(u64::MAX, 16, Placement::Device), Err(BudgetExceeded));
    e.free_memory(a).unwrap();
    e.allocate_memory(32, 16, Placement::Device).unwrap();
    assert_eq!(e.context().budget(), Budget { cap: 256, used: 96 });
    assert_eq!(e.destroy(), Teardown { reclaimed_bytes: 192, quarantined_bytes: 0 });
}

#[test]
fn fault_is_terminal_whether_first_seen_on_poll_or_submit() {
    for fault in [Fault::Timeout, Fault::Mmu { va: 0x1234 }] {
        let mut e = executor(64);
        e.allocate_memory(64, 16, Placement::Device).unwrap();
        let cmd = barrier(&mut e);
        let f = e.create_fence().unwrap();
        e.submit(&[cmd], Some(f)).unwrap();
        e.soft_mut().inject_fault(fault);
        if fault == Fault::Timeout { assert_eq!(e.poll_fences(), Err(ContextLost(fault))); }
        assert_eq!(e.submit(&[cmd], None), Err(ContextLost(fault)));
        assert_eq!(e.fence_status(f), Err(ContextLost(fault)));
        assert_eq!(e.poll_fences(), Err(ContextLost(fault)));
        assert_eq!(e.context().commands(), &[SoftCmd::Barrier]);
        assert_eq!(e.destroy(), Teardown { reclaimed_bytes: 64, quarantined_bytes: 0 });
    }
}

fn begin_compute(b: &mut SpvBuilder, workgroup: [u32; 3]) {
    let main = begin_stage(b, EXEC_MODEL_GL_COMPUTE, &[]);
    b.execution_mode_args(main, EXEC_MODE_LOCAL_SIZE, &workgroup);
}

fn begin_stage(b: &mut SpvBuilder, stage: u32, interface: &[u32]) -> u32 {
    let void = b.type_void();
    let signature = b.type_function(void, &[]);
    let main = b.id();
    let label = b.id();
    b.entry_point(stage, main, "main", interface);
    if stage == EXEC_MODEL_FRAGMENT { b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT); }
    spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
    spv_inst(&mut b.functions, OP_LABEL, &[label]);
    main
}

fn finish_shader(mut b: SpvBuilder) -> Vec<u32> {
    spv_inst(&mut b.functions, OP_RETURN, &[]);
    spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
    b.finish()
}

fn block_variable(b: &mut SpvBuilder, storage: u32, fields: &[(u32, u32)], binding: u32) -> u32 {
    let types: Vec<_> = fields.iter().map(|&(ty, _)| ty).collect();
    let block = b.intern_type(OP_TYPE_STRUCT, &types);
    b.decorate(block, DECO_BLOCK, &[]);
    for (i, &(_, offset)) in fields.iter().enumerate() {
        b.member_decorate(block, i as u32, DECO_OFFSET, &[offset]);
    }
    let ptr = b.type_pointer(storage, block);
    let var = b.global_variable(ptr, storage, 0);
    if storage != SC_PUSH_CONSTANT {
        b.decorate(var, DECO_DESCRIPTOR_SET, &[0]);
        b.decorate(var, DECO_BINDING, &[binding]);
    }
    var
}

// dst[0] = src[0] + push.x. Both storage buffers have binding zero. The
// second push member is a vec2, leaving a four-byte hole after x.
fn shader_words(workgroup: [u32; 3], shared_words: u32) -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let t = b.type_u32();
    let zero = b.const_u32(0);
    let array = b.type_runtime_array(t, 4);
    let block = b.intern_type(OP_TYPE_STRUCT, &[array]);
    b.decorate(block, DECO_BLOCK, &[]);
    b.member_decorate(block, 0, DECO_OFFSET, &[0]);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, block);
    let dst = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
    let src = b.global_variable(ptr, SC_STORAGE_BUFFER, 0);
    b.decorate(src, DECO_NON_WRITABLE, &[]);
    for (var, set) in [(src, 0), (dst, 1)] {
        b.decorate(var, DECO_DESCRIPTOR_SET, &[set]);
        b.decorate(var, DECO_BINDING, &[0]);
    }
    let v2 = b.type_vector(t, 2);
    if shared_words != 0 {
        for (ty, count) in [(t, shared_words), (v2, 1)] {
            let array = b.type_array_unlaid(ty, count);
            let ptr = b.type_pointer(SC_WORKGROUP, array);
            b.global_variable(ptr, SC_WORKGROUP, 0);
        }
    }
    let push = block_variable(&mut b, SC_PUSH_CONSTANT, &[(t, 0), (v2, 8)], 0);
    let element = b.type_pointer(SC_STORAGE_BUFFER, t);
    let scalar = b.type_pointer(SC_PUSH_CONSTANT, t);
    begin_compute(&mut b, workgroup);
    let from = b.id();
    let to = b.id();
    let x = b.id();
    let first = b.id();
    let addend = b.id();
    let sum = b.id();
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[element, from, src, zero, zero]);
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[element, to, dst, zero, zero]);
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[scalar, x, push, zero]);
    spv_inst(&mut b.functions, OP_LOAD, &[t, first, from]);
    spv_inst(&mut b.functions, OP_LOAD, &[t, addend, x]);
    spv_inst(&mut b.functions, OP_I_ADD, &[t, sum, first, addend]);
    spv_inst(&mut b.functions, OP_STORE, &[to, sum]);
    finish_shader(b)
}

struct ReorderedIsa;

impl IsaBackend for ReorderedIsa {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout), String> {
        let (native, mut layout) = MockIsaBackend.compile_compute(ir, entry)?;
        layout.slots.reverse();
        Ok((native, layout))
    }

    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> Result<NativeDraw, String> {
        MockIsaBackend.compile_draw(ir, info)
    }
}

fn set_layout(e: &mut Exec, ty: DescriptorType) -> Handle {
    e.create_descriptor_set_layout(&[DescriptorBinding { binding: 0, ty }]).unwrap()
}

// Vertex position = geometry + instance + dynamic UBO. The fragment colour
// comes from the second push member, after a natural 12-byte alignment gap.
fn draw_shader(stage: u32) -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v = b.type_vector(f, 4);
    let output_ptr = b.type_pointer(SC_OUTPUT, v);
    let out = b.global_variable(output_ptr, SC_OUTPUT, 0);
    let (storage, block, member, inputs) = if stage == EXEC_MODEL_VERTEX {
        b.decorate(out, DECO_BUILT_IN, &[BUILTIN_POSITION]);
        let ptr = b.type_pointer(SC_INPUT, v);
        let pos = b.global_variable(ptr, SC_INPUT, 0);
        let delta = b.global_variable(ptr, SC_INPUT, 0);
        b.decorate(pos, DECO_LOCATION, &[0]);
        b.decorate(delta, DECO_LOCATION, &[1]);
        let buf = block_variable(&mut b, SC_UNIFORM, &[(v, 0)], 0);
        begin_stage(&mut b, stage, &[pos, delta, out]);
        (SC_UNIFORM, buf, 0, Some((pos, delta)))
    } else {
        b.decorate(out, DECO_LOCATION, &[0]);
        let push = block_variable(&mut b, SC_PUSH_CONSTANT, &[(f, 0), (v, 16)], 0);
        begin_stage(&mut b, stage, &[out]);
        (SC_PUSH_CONSTANT, push, 1, None)
    };
    let ptr = b.type_pointer(storage, v);
    let member = b.const_u32(member);
    let field = b.id();
    let value = b.id();
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[ptr, field, block, member]);
    spv_inst(&mut b.functions, OP_LOAD, &[v, value, field]);
    let result = if let Some((pos, delta)) = inputs {
        let p = b.id();
        let d = b.id();
        let moved = b.id();
        let clip = b.id();
        spv_inst(&mut b.functions, OP_LOAD, &[v, p, pos]);
        spv_inst(&mut b.functions, OP_LOAD, &[v, d, delta]);
        spv_inst(&mut b.functions, OP_F_ADD, &[v, moved, p, d]);
        spv_inst(&mut b.functions, OP_F_ADD, &[v, clip, moved, value]);
        clip
    } else { value };
    spv_inst(&mut b.functions, OP_STORE, &[out, result]);
    finish_shader(b)
}

#[test]
fn draw_and_draw_indexed_snapshot_streams_state_and_packed_bank_zero() {
    let mut e = executor(2112);
    let vertex_module = e.create_shader_module(&draw_shader(EXEC_MODEL_VERTEX)).unwrap();
    let fragment_module = e.create_shader_module(&draw_shader(EXEC_MODEL_FRAGMENT)).unwrap();
    let bindings = set_layout(&mut e, DescriptorType::UniformBufferDynamic);
    let layout = e.create_pipeline_layout(&[bindings], Some(PushRange { offset: 0, size: 32 })).unwrap();
    let desc = GraphicsPipelineDesc {
        vertex_module, vertex_entry: "main".into(), fragment_module, fragment_entry: "main".into(), layout,
        vertex_layout: DrawVertexLayout { vertex_words: 4, instance_words: 4, attrs: vec![
            VertexAttr { location: 0, step: VertexStep::Vertex, word_offset: 0, words: 4 },
            VertexAttr { location: 1, step: VertexStep::Instance, word_offset: 0, words: 4 },
        ] },
        cull: Cull::Back, front_ccw: true, depth_test: false, depth_write: false, depth_compare: CompareOp::Less, blend: Blend::Over,
        samples: Samples::One, alpha_to_coverage: false,
    };
    let mut bad = desc.clone();
    bad.fragment_entry = "absent".into();
    assert!(matches!(e.create_graphics_pipeline(bad), Err(ShaderError(_))));
    let short = e.create_pipeline_layout(&[bindings], Some(PushRange { offset: 0, size: 28 })).unwrap();
    assert_eq!(e.create_graphics_pipeline(GraphicsPipelineDesc { layout: short, ..desc.clone() }), Err(OutOfBounds));
    let pipeline = e.create_graphics_pipeline(desc).unwrap();
    e.destroy_shader_module(vertex_module).unwrap();
    e.destroy_shader_module(fragment_module).unwrap();

    let mem = e.allocate_memory(2048, 256, Placement::HostVisible).unwrap();
    let id = e.memory_info(mem).unwrap().id;
    let image = e.create_image(ImageCreateInfo {
        width: 4, height: 4, format: ImageFormat::Rgba8, row_pitch: None, usage: ImageUsage::COLOR_ATTACHMENT, samples: Samples::One,
    }).unwrap();
    e.bind_image_memory(image, mem, 0).unwrap();
    let geometry = buffer(&mut e, mem, 1024, 144, BufferUsage::VERTEX);
    let instance = buffer(&mut e, mem, 1184, 128, BufferUsage::VERTEX);
    let indices = buffer(&mut e, mem, 1312, 32, BufferUsage::INDEX);
    let uniform = buffer(&mut e, mem, 1360, 128, BufferUsage::UNIFORM);
    let set = e.allocate_descriptor_set(bindings).unwrap();
    e.write_descriptor(set, 0, uniform, 16, 16).unwrap();
    e.write_memory(mem, 1360 + 16 + 16, &[0xab; 16]).unwrap();
    e.write_memory(mem, 1360 + 16 + 48, &[0xcd; 16]).unwrap();

    let cmd = recording(&mut e);
    let clear = Clear { color: None, depth: None };
    let viewport = [0.0, 0.0, 4.0, 4.0, 0.0, 1.0];
    let scissor = [0, 0, 4, 4];
    e.bind_graphics_pipeline(cmd, pipeline).unwrap();
    assert_eq!(e.draw(cmd, 3, 1, 0, 0), Err(InvalidHandle));
    e.begin_render_pass(cmd, image, None, clear).unwrap();
    e.set_viewport(cmd, viewport).unwrap();
    e.set_scissor(cmd, scissor).unwrap();
    e.bind_vertex_buffers(cmd, 0, &[(geometry, 16, 16)]).unwrap();
    e.bind_vertex_buffers(cmd, 1, &[(instance, 0, 16)]).unwrap();
    assert_eq!(e.draw(cmd, 3, 1, 0, 0), Err(InvalidHandle));
    e.bind_descriptor_sets(cmd, 0, &[set], &[16]).unwrap();
    let push: Vec<u8> = (0..32).collect();
    e.push_constants(cmd, 0, &push).unwrap();
    assert_eq!(e.draw(cmd, 3, 1, 6, 0), Err(OutOfBounds));
    assert_eq!(e.draw(cmd, 3, 2, 0, u32::MAX), Err(OutOfBounds));
    assert_eq!(e.draw_indexed(cmd, 3, 1, 0, 0, 0), Err(InvalidHandle));
    e.draw(cmd, 3, 2, 2, 3).unwrap();
    e.push_constants(cmd, 16, &[42; 16]).unwrap();
    e.bind_descriptor_sets(cmd, 0, &[set], &[48]).unwrap();
    e.set_scissor(cmd, [1, 1, 2, 2]).unwrap();
    assert_eq!(e.bind_index_buffer(cmd, indices, 1, IndexType::U16), Err(InvalidAlignment));
    e.bind_index_buffer(cmd, indices, 2, IndexType::U16).unwrap();
    assert_eq!(e.draw_indexed(cmd, 6, 1, 10, 0, 0), Err(OutOfBounds));
    e.draw_indexed(cmd, 6, 1, 1, 2, 1).unwrap();
    e.end_render_pass(cmd).unwrap();
    e.end(cmd).unwrap();
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(1)));

    let state = DrawState {
        viewport, scissor, cull: Cull::Back, front_ccw: true, depth_test: false, depth_write: false, depth_compare: CompareOp::Less, blend: Blend::Over,
        samples: Samples::One, alpha_to_coverage: false,
    };
    let color = Target { mem: id, offset: 0, width: 4, height: 4, row_pitch: 256, format: ImageFormat::Rgba8, samples: Samples::One };
    let vertex = vec![
        VertexBind { mem: id, offset: 1040, len: 128, stride: 16 },
        VertexBind { mem: id, offset: 1184, len: 128, stride: 16 },
    ];
    let first = [&[0xab; 16][..], &push[..4], &push[16..]].concat();
    let second = [&[0xcd; 16][..], &push[..4], &[42; 16][..]].concat();
    assert_eq!(e.context().commands(), &[
        SoftCmd::BeginPass { color, depth: None, clear, resolve: None },
        SoftCmd::Draw { prog: DrawProgId(1), state, params: first, vertex: vertex.clone(), textures: vec![], index: None,
            count: 3, instances: 2, first: 2, base_vertex: 0, first_instance: 3 },
        SoftCmd::Draw { prog: DrawProgId(1), state: DrawState { scissor: [1, 1, 2, 2], ..state },
            params: second, vertex, textures: vec![], index: Some(IndexBind { mem: id, offset: 1314, ty: IndexType::U16 }),
            count: 6, instances: 1, first: 1, base_vertex: 2, first_instance: 1 },
        SoftCmd::EndPass,
    ]);
    e.destroy_buffer(indices).unwrap();
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    assert_eq!(e.context().commands().len(), 4);

    // The device-only descriptor aliases an upload buffer. An inline update
    // replaces the middle of a fill, leaving the fill on either side.
    let device = e.allocate_memory(64, 16, Placement::Device).unwrap();
    let upload = buffer(&mut e, device, 0, 64, BufferUsage::TRANSFER_DST);
    let ubo = buffer(&mut e, device, 16, 16, BufferUsage::UNIFORM);
    e.write_descriptor(set, 0, ubo, 0, 16).unwrap();
    for update in [false, true] {
        e.begin(cmd).unwrap();
        if update {
            e.fill_buffer(cmd, upload, 8, 32, 0x11223344).unwrap();
            e.update_buffer(cmd, upload, 20, &[0x77; 8]).unwrap();
        }
        e.begin_render_pass(cmd, image, None, clear).unwrap();
        e.bind_pipeline(cmd, pipeline).unwrap();
        e.bind_descriptor_sets(cmd, 0, &[set], &[0]).unwrap();
        e.bind_vertex_buffers(cmd, 0, &[(geometry, 0, 16), (instance, 0, 16)]).unwrap();
        assert_eq!(e.draw(cmd, 3, 1, 0, 0), if update { Ok(()) } else { Err(Unsupported) });
        e.end_render_pass(cmd).unwrap();
        e.end(cmd).unwrap();
    }
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(2)));
    let SoftCmd::Draw { params, .. } = &e.context().commands()[5] else { panic!("missing draw") };
    let word = 0x11223344u32.to_le_bytes();
    assert_eq!(*params, [&word[..], &[0x77; 8], &word, &[0; 20]].concat());

    // Sharing a layout does not share the binding point. Neither a compute
    // descriptor nor its push bytes may be picked up by a graphics draw.
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    block_variable(&mut b, SC_UNIFORM, &[(f, 0)], 0);
    begin_compute(&mut b, [1; 3]);
    let shader = e.create_shader_module(&finish_shader(b)).unwrap();
    let compute = e.create_compute_pipeline(layout, shader, "main").unwrap();
    e.write_descriptor(set, 0, uniform, 16, 16).unwrap();
    e.begin(cmd).unwrap();
    e.bind_pipeline(cmd, compute).unwrap();
    e.bind_descriptor_sets(cmd, 0, &[set], &[16]).unwrap();
    e.push_constants(cmd, 0, &[0xff; 32]).unwrap();
    e.bind_graphics_pipeline(cmd, pipeline).unwrap();
    e.begin_render_pass(cmd, image, None, clear).unwrap();
    e.bind_vertex_buffers(cmd, 0, &[(geometry, 0, 16), (instance, 0, 16)]).unwrap();
    assert_eq!(e.draw(cmd, 3, 1, 0, 0), Err(InvalidHandle));
    e.bind_descriptor_sets(cmd, 0, &[set], &[16]).unwrap();
    e.draw(cmd, 3, 1, 0, 0).unwrap();
    e.end_render_pass(cmd).unwrap();
    e.bind_pipeline(cmd, compute).unwrap();
    assert_eq!(e.dispatch(cmd, [1; 3]), Err(InvalidHandle));
    e.end(cmd).unwrap();
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(3)));
    let SoftCmd::Draw { params, .. } = &e.context().commands()[8] else { panic!("missing draw") };
    assert_eq!(*params, [&[0xab; 16][..], &[0; 20]].concat());
}

// Both stages start at sampler slot zero. Each split image is sampled
// through the other stage's set. Only the fragment stage needs dimensions.
fn texture_shader(stage: u32, split: bool) -> Vec<u32> {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v2 = b.type_vector(f, 2);
    let v4 = b.type_vector(f, 4);
    let image = b.type_image(f, DIM_2D, false, false);
    let combined = b.type_sampled_image(image);
    let ptr = b.type_pointer(SC_UNIFORM_CONSTANT, if split { image } else { combined });
    let tex = b.global_variable(ptr, SC_UNIFORM_CONSTANT, 0);
    b.decorate(tex, DECO_DESCRIPTOR_SET, &[u32::from(stage == EXEC_MODEL_FRAGMENT)]);
    b.decorate(tex, DECO_BINDING, &[7]);
    let separate = split.then(|| {
        let ty = b.type_sampler();
        let ptr = b.type_pointer(SC_UNIFORM_CONSTANT, ty);
        let sampler = b.global_variable(ptr, SC_UNIFORM_CONSTANT, 0);
        b.decorate(sampler, DECO_DESCRIPTOR_SET, &[u32::from(stage == EXEC_MODEL_VERTEX)]);
        b.decorate(sampler, DECO_BINDING, &[5]);
        (ty, sampler)
    });
    let out_ptr = b.type_pointer(SC_OUTPUT, v4);
    let out = b.global_variable(out_ptr, SC_OUTPUT, 0);
    if stage == EXEC_MODEL_VERTEX {
        b.decorate(out, DECO_BUILT_IN, &[BUILTIN_POSITION]);
    } else {
        b.capability(CAP_IMAGE_QUERY);
        b.decorate(out, DECO_LOCATION, &[0]);
    }
    begin_stage(&mut b, stage, &[out]);
    let handle = b.id();
    let result = b.id();
    if let Some((ty, sampler)) = separate {
        let (view, state) = (b.id(), b.id());
        spv_inst(&mut b.functions, OP_LOAD, &[image, view, tex]);
        spv_inst(&mut b.functions, OP_LOAD, &[ty, state, sampler]);
        spv_inst(&mut b.functions, OP_SAMPLED_IMAGE, &[combined, handle, view, state]);
    } else {
        spv_inst(&mut b.functions, OP_LOAD, &[combined, handle, tex]);
    }
    if stage == EXEC_MODEL_VERTEX {
        let zero = b.const_f32(0.);
        let uv = b.const_composite(v2, &[zero, zero]);
        spv_inst(&mut b.functions, OP_IMAGE_SAMPLE_EXPLICIT_LOD, &[v4, result, handle, uv, IMAGE_OPERAND_LOD, zero]);
    } else {
        let u = b.type_u32();
        let u2 = b.type_vector(u, 2);
        let zero = b.const_u32(0);
        let (raw, dims, uv) = (b.id(), b.id(), b.id());
        spv_inst(&mut b.functions, OP_IMAGE, &[image, raw, handle]);
        spv_inst(&mut b.functions, OP_IMAGE_QUERY_SIZE_LOD, &[u2, dims, raw, zero]);
        spv_inst(&mut b.functions, OP_CONVERT_U_TO_F, &[v2, uv, dims]);
        spv_inst(&mut b.functions, OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[v4, result, handle, uv]);
    }
    spv_inst(&mut b.functions, OP_STORE, &[out, result]);
    finish_shader(b)
}

#[test]
fn sampled_draw_snapshots_stage_bindings_and_packs_texture_dimensions() {
    sampled_draw(false);
}

#[test]
fn split_draw_uses_the_linked_sampler_in_the_other_set_and_checks_both_lifetimes() {
    sampled_draw(true);
}

fn sampled_draw(split: bool) {
    let mut e = executor(256);
    let mut bindings = vec![DescriptorBinding { binding: 7,
        ty: if split { DescriptorType::SampledImage } else { DescriptorType::CombinedImageSampler },
    }];
    if split { bindings.push(DescriptorBinding { binding: 5, ty: DescriptorType::Sampler }); }
    let textures = e.create_descriptor_set_layout(&bindings).unwrap();
    for binding in &mut bindings { binding.ty = DescriptorType::UniformBuffer; }
    let buffers = e.create_descriptor_set_layout(&bindings).unwrap();
    let desc = GraphicsPipelineDesc {
        vertex_module: e.create_shader_module(&texture_shader(EXEC_MODEL_VERTEX, split)).unwrap(),
        fragment_module: e.create_shader_module(&texture_shader(EXEC_MODEL_FRAGMENT, split)).unwrap(),
        vertex_entry: "main".into(), fragment_entry: "main".into(),
        layout: e.create_pipeline_layout(&[textures, textures], None).unwrap(),
        vertex_layout: DrawVertexLayout::default(), cull: Cull::None, front_ccw: true,
        depth_test: false, depth_write: false, depth_compare: CompareOp::Less, blend: Blend::Replace,
        samples: Samples::One, alpha_to_coverage: false,
    };
    let wrong = e.create_pipeline_layout(&[textures, buffers], None).unwrap();
    assert_eq!(e.create_graphics_pipeline(GraphicsPipelineDesc { layout: wrong, ..desc.clone() }), Err(Unsupported));
    let pipeline = e.create_graphics_pipeline(desc).unwrap();
    let info = ImageCreateInfo {
        width: 2, height: 2, format: ImageFormat::Rgba8, row_pitch: Some(16), usage: ImageUsage::SAMPLED, samples: Samples::One,
    };
    let color = e.create_image(ImageCreateInfo { usage: ImageUsage::COLOR_ATTACHMENT, ..info }).unwrap();
    let a = e.create_image(info).unwrap();
    let b = e.create_image(ImageCreateInfo {
        width: 5, height: 3, format: ImageFormat::Bgra8, row_pitch: Some(32), ..info
    }).unwrap();
    let memory = e.allocate_memory(256, 16, Placement::Device).unwrap();
    let mem = e.memory_info(memory).unwrap().id;
    for (image, off) in [(color, 0), (a, 32), (b, 64)] { e.bind_image_memory(image, memory, off).unwrap(); }
    let filter = SamplerCreateInfo {
        mag_filter: FilterMode::Nearest, min_filter: FilterMode::Linear,
        wrap_u: WrapMode::Repeat, wrap_v: WrapMode::ClampToEdge,
    };
    let other = SamplerCreateInfo { mag_filter: FilterMode::Linear, ..filter };
    let sa = e.create_sampler(filter).unwrap();
    let sb = e.create_sampler(other).unwrap();
    let vs = e.allocate_descriptor_set(textures).unwrap();
    let fs = e.allocate_descriptor_set(textures).unwrap();
    let write = |e: &mut Exec, set, image, sampler| {
        if split {
            e.update_descriptor(set, DescriptorWrite::SampledImage { binding: 7, image }).unwrap();
            let other = if set == vs { fs } else { vs };
            e.update_descriptor(other, DescriptorWrite::Sampler { binding: 5, sampler }).unwrap();
        } else {
            e.update_descriptor(set, DescriptorWrite::Image { binding: 7, image, sampler }).unwrap();
        }
    };
    if split {
        assert_eq!(e.update_descriptor(vs, DescriptorWrite::Sampler { binding: 7, sampler: sa }), Err(Unsupported));
        assert_eq!(e.update_descriptor(vs, DescriptorWrite::SampledImage { binding: 5, image: a }), Err(Unsupported));
        assert_eq!(e.update_descriptor(vs, DescriptorWrite::Image { binding: 7, image: a, sampler: sa }), Err(Unsupported));
        assert_eq!(e.update_descriptor(vs, DescriptorWrite::Sampler { binding: 5, sampler: a }), Err(InvalidHandle));
        assert_eq!(e.update_descriptor(vs, DescriptorWrite::SampledImage { binding: 7, image: sa }), Err(InvalidHandle));
    }
    write(&mut e, vs, a, sa);
    let cmd = recording(&mut e);
    let bind = |e: &mut Exec| {
        e.bind_pipeline(cmd, pipeline).unwrap();
        e.bind_descriptor_sets(cmd, 0, &[vs, fs], &[]).unwrap();
        e.begin_render_pass(cmd, color, None, Clear { color: None, depth: None }).unwrap();
    };
    bind(&mut e);
    assert_eq!(e.draw(cmd, 3, 1, 0, 0), Err(InvalidHandle));
    let alias = e.create_image(info).unwrap();
    e.bind_image_memory(alias, memory, 0).unwrap();
    write(&mut e, fs, alias, sb);
    assert_eq!(e.draw(cmd, 3, 1, 0, 0), Err(OutOfBounds));
    write(&mut e, fs, b, sb);
    e.draw(cmd, 3, 1, 0, 0).unwrap();
    e.end_render_pass(cmd).unwrap();
    e.end(cmd).unwrap();
    write(&mut e, fs, a, sa);
    assert_eq!(e.submit(&[cmd], None), Ok(SubmitOutcome::Submitted(1)));
    let SoftCmd::Draw { textures, params, .. } = &e.context().commands()[1] else { panic!("missing draw") };
    let first = TextureBind {
        mem, offset: 32, width: 2, height: 2, row_pitch: 16, format: ImageFormat::Rgba8,
        sampler: filter, handle_cbuf_off: 0, size_cbuf_off: None,
    };
    let second = TextureBind {
        mem, offset: 64, width: 5, height: 3, row_pitch: 32, format: ImageFormat::Bgra8,
        sampler: other, handle_cbuf_off: 4, size_cbuf_off: Some(8),
    };
    assert_eq!(textures, &[first, second]);
    assert_eq!(*params, [1u32.to_le_bytes(), 2u32.to_le_bytes(), 5f32.to_le_bytes(), 3f32.to_le_bytes()].concat());
    e.destroy_sampler(sb).unwrap();
    assert_ne!(e.create_sampler(other).unwrap(), sb);
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    e.begin(cmd).unwrap();
    bind(&mut e);
    e.draw(cmd, 3, 1, 0, 0).unwrap();
    e.end_render_pass(cmd).unwrap();
    e.end(cmd).unwrap();
    e.destroy_image(a).unwrap();
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    assert_eq!(e.context().commands().len(), 3);
}

#[test]
fn malformed_texture_offsets_leave_the_bank_intact() {
    let bind = TextureBind {
        mem: MemId(1), offset: 0, width: 3, height: 2, row_pitch: 32, format: ImageFormat::Rgba8,
        sampler: SamplerCreateInfo {
            mag_filter: FilterMode::Nearest, min_filter: FilterMode::Nearest,
            wrap_u: WrapMode::ClampToEdge, wrap_v: WrapMode::ClampToEdge,
        },
        handle_cbuf_off: 0, size_cbuf_off: Some(4),
    };
    for (handle_cbuf_off, size, error) in [
        (u32::MAX - 3, 0, OutOfBounds), (0, u32::MAX - 3, OutOfBounds),
        (4, 0, OutOfBounds), (0, 0, OutOfBounds), (0, 8, OutOfBounds),
        (1, 4, InvalidAlignment), (0, 3, InvalidAlignment),
    ] {
        let bad = TextureBind { handle_cbuf_off, size_cbuf_off: Some(size), ..bind };
        let mut bytes = [0xa5; 12];
        assert_eq!(bad.write_params(&mut bytes, 42), Err(error));
        assert_eq!(bytes, [0xa5; 12]);
    }
}

#[test]
fn combined_descriptors_reject_unbound_stale_and_wrong_kind_resources() {
    let mut e = executor(64);
    let layout = set_layout(&mut e, DescriptorType::CombinedImageSampler);
    let set = e.allocate_descriptor_set(layout).unwrap();
    let mem = e.allocate_memory(64, 16, Placement::Device).unwrap();
    let buf = buffer(&mut e, mem, 0, 64, BufferUsage::UNIFORM);
    let sampler = e.create_sampler(SamplerCreateInfo {
        mag_filter: FilterMode::Nearest, min_filter: FilterMode::Nearest,
        wrap_u: WrapMode::Repeat, wrap_v: WrapMode::Repeat,
    }).unwrap();
    assert_eq!(e.bind_buffer_memory(sampler, mem, 0), Err(InvalidHandle));
    assert_eq!(e.bind_image_memory(sampler, mem, 0), Err(InvalidHandle));
    assert_eq!(e.destroy_buffer(sampler), Err(InvalidHandle));
    let info = ImageCreateInfo {
        width: 4, height: 4, format: ImageFormat::Rgba8, row_pitch: Some(16), usage: ImageUsage::SAMPLED, samples: Samples::One,
    };
    assert_eq!(e.create_image(ImageCreateInfo { format: ImageFormat::D32F, usage: ImageUsage::COLOR_ATTACHMENT, ..info }), Err(Unsupported));
    assert_eq!(e.create_image(ImageCreateInfo { format: ImageFormat::D32F, ..info }), Err(Unsupported));
    let image = e.create_image(info).unwrap();
    let copy = e.create_image(ImageCreateInfo { usage: ImageUsage::TRANSFER_SRC, ..info }).unwrap();
    e.bind_image_memory(copy, mem, 0).unwrap();
    let write = |image, sampler| DescriptorWrite::Image { binding: 0, image, sampler };
    assert_eq!(e.update_descriptor(set, write(copy, sampler)), Err(Unsupported));
    assert_eq!(e.update_descriptor(set, write(image, sampler)), Err(InvalidHandle));
    e.bind_image_memory(image, mem, 0).unwrap();
    for bad in [Handle(u64::MAX), mem, buf, set] {
        assert_eq!(e.update_descriptor(set, write(bad, sampler)), Err(InvalidHandle));
        assert_eq!(e.update_descriptor(set, write(image, bad)), Err(InvalidHandle));
    }
    assert_eq!(e.destroy_sampler(image), Err(InvalidHandle));
    assert_eq!(e.update_descriptor(set, write(sampler, image)), Err(InvalidHandle));
    assert_eq!(e.write_descriptor(set, 0, buf, 0, 16), Err(Unsupported));
    let layout = set_layout(&mut e, DescriptorType::UniformBuffer);
    let other = e.allocate_descriptor_set(layout).unwrap();
    assert_eq!(e.update_descriptor(other, write(image, sampler)), Err(Unsupported));
    e.update_descriptor(set, write(image, sampler)).unwrap();
    e.free_memory(mem).unwrap();
    assert_eq!(e.update_descriptor(set, write(image, sampler)), Err(InvalidHandle));
}

#[test]
fn spirv_sets_colliding_at_binding_zero_pack_device_addresses_and_push_members() {
    let mut e = VkExec::new(SoftContext::new(1024), Arc::new(ReorderedIsa));
    let words = shader_words([8, 1, 1], 0);
    let shader = e.create_shader_module(&words).unwrap();
    let set = set_layout(&mut e, DescriptorType::StorageBufferDynamic);
    let layout = e.create_pipeline_layout(&[set, set], Some(PushRange { offset: 0, size: 16 })).unwrap();
    let pipeline = e.create_compute_pipeline(layout, shader, "main").unwrap();
    let plan = e.bind_plan(pipeline).unwrap();
    assert_eq!(plan.param_size, 32);
    assert_eq!(plan.buffer_offset(0, 0), Some(0));
    assert_eq!(plan.buffer_offset(1, 0), Some(8));
    assert_eq!(plan.buffer_offset(1, 1), None);
    e.destroy_shader_module(shader).unwrap();

    let a = e.allocate_memory(512, 16, Placement::Device).unwrap();
    let b = e.allocate_memory(512, 16, Placement::HostVisible).unwrap();
    let src = buffer(&mut e, a, 16, 256, BufferUsage::STORAGE);
    let dst = buffer(&mut e, b, 64, 256, BufferUsage::STORAGE);
    let s0 = e.allocate_descriptor_set(set).unwrap();
    let s1 = e.allocate_descriptor_set(set).unwrap();
    e.write_descriptor(s0, 0, src, 32, 128).unwrap();
    e.write_descriptor(s1, 0, dst, 16, 128).unwrap();
    let cmd = recording(&mut e);
    e.bind_pipeline(cmd, pipeline).unwrap();
    assert_eq!(e.dispatch(cmd, [1; 3]), Err(InvalidHandle));
    assert_eq!(e.bind_descriptor_sets(cmd, u32::MAX, &[s1], &[0]), Err(OutOfBounds));
    assert_eq!(e.bind_descriptor_sets(cmd, 0, &[s0, s1], &[0]), Err(OutOfBounds));
    assert_eq!(e.bind_descriptor_sets(cmd, 0, &[s0, s1], &[0, 0, 0]), Err(OutOfBounds));
    e.bind_descriptor_sets(cmd, 0, &[s0, s1], &[48, 80]).unwrap();
    assert_eq!(e.bind_descriptor_sets(cmd, 0, &[s0, s1], &[0, 1]), Err(InvalidAlignment));
    assert_eq!(e.bind_descriptor_sets(cmd, 0, &[s0, s1], &[0, 128]), Err(OutOfBounds));
    assert_eq!(e.push_constants(cmd, 14, &[0; 4]), Err(InvalidAlignment));
    assert_eq!(e.push_constants(cmd, 16, &[0; 4]), Err(OutOfBounds));
    assert_eq!(e.push_constants(cmd, u32::MAX - 3, &[0; 4]), Err(OutOfBounds));
    let push = [1, 2, 3, 4, 99, 99, 99, 99, 5, 6, 7, 8, 9, 10, 11, 12];
    e.push_constants(cmd, 0, &push).unwrap();
    assert_eq!(e.dispatch(cmd, [1, 1, 65536]), Err(OutOfBounds));
    e.dispatch(cmd, [5, 2, 3]).unwrap();
    e.pipeline_barrier(cmd).unwrap();
    e.push_constants(cmd, 0, &[42; 4]).unwrap();
    e.bind_descriptor_sets(cmd, 1, &[s1], &[0]).unwrap();
    e.dispatch(cmd, [1; 3]).unwrap();
    e.end(cmd).unwrap();

    let mut first = Vec::new();
    first.extend_from_slice(&(e.memory_info(a).unwrap().va + 16 + 32 + 48).to_le_bytes());
    first.extend_from_slice(&(e.memory_info(b).unwrap().va + 64 + 16 + 80).to_le_bytes());
    first.extend_from_slice(&push[..4]);
    first.extend_from_slice(&[0; 4]);
    first.extend_from_slice(&push[8..]);
    let mut second = first.clone();
    second[8..16].copy_from_slice(&(e.memory_info(b).unwrap().va + 64 + 16).to_le_bytes());
    second[16..20].fill(42);
    e.submit(&[cmd], None).unwrap();
    assert_eq!(e.context().commands(), &[
        SoftCmd::Dispatch { kernel: KernelId(1), params: first, groups: [5, 2, 3] },
        SoftCmd::Barrier,
        SoftCmd::Dispatch { kernel: KernelId(1), params: second, groups: [1; 3] },
    ]);
    e.free_memory(a).unwrap();
    assert_eq!(e.submit(&[cmd], None), Err(InvalidHandle));
    assert_eq!(e.context().commands().len(), 3);
}

#[test]
fn structured_push_members_use_vulkan_offsets_and_native_alignment() {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let wide = b.type_u64();
    let f = b.type_f32();
    let col = b.type_vector(f, 2);
    let mat = b.type_matrix(col, 2);
    let nested = b.intern_type(OP_TYPE_STRUCT, &[wide, mat]);
    b.member_decorate(nested, 0, DECO_OFFSET, &[0]);
    b.member_decorate(nested, 1, DECO_OFFSET, &[8]);
    b.member_decorate(nested, 1, DECO_COL_MAJOR, &[]);
    b.member_decorate(nested, 1, DECO_MATRIX_STRIDE, &[8]);
    let array = b.type_array(u, 4, 4);
    block_variable(&mut b, SC_PUSH_CONSTANT, &[(u, 4), (nested, 24), (array, 96)], 0);
    begin_compute(&mut b, [1; 3]);

    let mut e = VkExec::new(SoftContext::new(0), Arc::new(ReorderedIsa));
    let shader = e.create_shader_module(&finish_shader(b)).unwrap();
    for (offset, size) in [(8, 104), (4, 104)] {
        let short = e.create_pipeline_layout(&[], Some(PushRange { offset, size })).unwrap();
        assert_eq!(e.create_compute_pipeline(short, shader, "main"), Err(OutOfBounds));
    }
    let layout = e.create_pipeline_layout(&[], Some(PushRange { offset: 4, size: 108 })).unwrap();
    let pipeline = e.create_compute_pipeline(layout, shader, "main").unwrap();
    let cmd = recording(&mut e);
    e.bind_pipeline(cmd, pipeline).unwrap();
    let bytes: Vec<u8> = (0..112).collect();
    e.push_constants(cmd, 4, &bytes[4..]).unwrap();
    e.push_constants(cmd, 104, &[0xff; 4]).unwrap();
    e.dispatch(cmd, [1; 3]).unwrap();
    e.end(cmd).unwrap();
    e.submit(&[cmd], None).unwrap();
    let mut params = vec![0; 48];
    params[0..4].copy_from_slice(&bytes[4..8]);
    params[8..32].copy_from_slice(&bytes[24..48]);
    params[32..48].copy_from_slice(&bytes[96..112]);
    params[40..44].fill(0xff);
    assert_eq!(e.context().commands(), &[SoftCmd::Dispatch { kernel: KernelId(1), params, groups: [1; 3] }]);
}

#[test]
fn compute_uniform_descriptors_pack_fixed_and_dynamic_addresses() {
    let mut b = SpvBuilder::new();
    let f = b.type_f32();
    let v = b.type_vector(f, 4);
    block_variable(&mut b, SC_UNIFORM, &[(f, 0), (v, 32)], 0);
    begin_compute(&mut b, [1; 3]);
    let words = finish_shader(b);
    for (ty, offsets) in [(DescriptorType::UniformBuffer, &[][..]), (DescriptorType::UniformBufferDynamic, &[48][..])] {
        let mut e = executor(256);
        let shader = e.create_shader_module(&words).unwrap();
        let wrong = set_layout(&mut e, DescriptorType::StorageBuffer);
        let layout = e.create_pipeline_layout(&[wrong], None).unwrap();
        assert_eq!(e.create_compute_pipeline(layout, shader, "main"), Err(Unsupported));
        let bindings = set_layout(&mut e, ty);
        let layout = e.create_pipeline_layout(&[bindings], None).unwrap();
        let pipeline = e.create_compute_pipeline(layout, shader, "main").unwrap();
        let mem = e.allocate_memory(256, 16, Placement::Device).unwrap();
        let buf = buffer(&mut e, mem, 16, 192, BufferUsage::UNIFORM);
        let set = e.allocate_descriptor_set(bindings).unwrap();
        e.write_descriptor(set, 0, buf, 32, 48).unwrap();
        let cmd = recording(&mut e);
        e.bind_pipeline(cmd, pipeline).unwrap();
        e.bind_descriptor_sets(cmd, 0, &[set], offsets).unwrap();
        e.dispatch(cmd, [1; 3]).unwrap();
        e.end(cmd).unwrap();
        e.submit(&[cmd], None).unwrap();
        let va = e.memory_info(mem).unwrap().va + 16 + 32 + u64::from(offsets.first().copied().unwrap_or(0));
        assert_eq!(e.context().commands(), &[
            SoftCmd::Dispatch { kernel: KernelId(1), params: va.to_le_bytes().to_vec(), groups: [1; 3] },
        ]);
    }
}

#[test]
fn dispatch_counts_complete_runtime_elements_after_each_storage_header() {
    let mut b = SpvBuilder::new();
    let u = b.type_u32();
    let v = b.type_vector(u, 3);
    let words = b.type_runtime_array(u, 4);
    let vectors = b.type_runtime_array(v, 16);
    let a = block_variable(&mut b, SC_STORAGE_BUFFER, &[(words, 0)], 2);
    let b_with_header = block_variable(&mut b, SC_STORAGE_BUFFER, &[(u, 0), (vectors, 48)], 6);
    let zero = b.const_u32(0);
    let ptr = b.type_pointer(SC_STORAGE_BUFFER, u);
    begin_compute(&mut b, [1; 3]);
    let na = b.id();
    let nb = b.id();
    let sum = b.id();
    let out = b.id();
    spv_inst(&mut b.functions, OP_ARRAY_LENGTH, &[u, nb, b_with_header, 1]);
    spv_inst(&mut b.functions, OP_ARRAY_LENGTH, &[u, na, a, 0]);
    spv_inst(&mut b.functions, OP_I_ADD, &[u, sum, na, nb]);
    spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[ptr, out, b_with_header, zero]);
    spv_inst(&mut b.functions, OP_STORE, &[out, sum]);

    let mut e = VkExec::new(SoftContext::new(256), Arc::new(ReorderedIsa));
    let shader = e.create_shader_module(&finish_shader(b)).unwrap();
    let bindings = e.create_descriptor_set_layout(&[
        DescriptorBinding { binding: 6, ty: DescriptorType::StorageBufferDynamic },
        DescriptorBinding { binding: 2, ty: DescriptorType::StorageBuffer },
    ]).unwrap();
    let layout = e.create_pipeline_layout(&[bindings], None).unwrap();
    let pipeline = e.create_compute_pipeline(layout, shader, "main").unwrap();
    let mem = e.allocate_memory(256, 16, Placement::Device).unwrap();
    let buf = buffer(&mut e, mem, 0, 256, BufferUsage::STORAGE);
    let set = e.allocate_descriptor_set(bindings).unwrap();
    e.write_descriptor(set, 2, buf, 0, 19).unwrap();
    e.write_descriptor(set, 6, buf, 32, 47).unwrap();
    let cmd = recording(&mut e);
    e.bind_pipeline(cmd, pipeline).unwrap();
    e.bind_descriptor_sets(cmd, 0, &[set], &[16]).unwrap();
    assert_eq!(e.dispatch(cmd, [1; 3]), Err(OutOfBounds));
    for range in [48 + 3 * 16 + 12, 48] {
        e.write_descriptor(set, 6, buf, 32, range).unwrap();
        e.dispatch(cmd, [1; 3]).unwrap();
    }
    e.end(cmd).unwrap();
    e.submit(&[cmd], None).unwrap();
    let va = e.memory_info(mem).unwrap().va;
    let expected = [3u32, 0].map(|count| {
        let mut params = va.to_le_bytes().to_vec();
        params.extend_from_slice(&(va + 32 + 16).to_le_bytes());
        params.extend_from_slice(&4u32.to_le_bytes());
        params.extend_from_slice(&count.to_le_bytes());
        SoftCmd::Dispatch { kernel: KernelId(1), params, groups: [1; 3] }
    });
    assert_eq!(e.context().commands(), &expected);
}

#[test]
fn shader_cache_preserves_reflection_and_checks_entries_and_workgroup_size() {
    let mut cache = pipeline::ShaderCache::default();
    let words = shader_words([1; 3], 0);
    let a = cache.parse(&words).unwrap();
    let b = cache.parse(&words.clone()).unwrap();
    assert!(Arc::ptr_eq(&a.parsed, &b.parsed));
    let resources = &a.parsed.reflection.resources;
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[1].binding, 0);
    assert_eq!(a.parsed.ir.globals[resources[1].global as usize].binding, Some(1));
    cache.release(a);
    cache.release(b);

    let mut e = executor(0);
    assert!(matches!(e.create_shader_module(&[0, 1]), Err(ShaderError(_))));
    let shader = e.create_shader_module(&words).unwrap();
    let set = set_layout(&mut e, DescriptorType::StorageBuffer);
    let layout = e.create_pipeline_layout(&[set, set], Some(PushRange { offset: 0, size: 16 })).unwrap();
    assert_eq!(e.create_compute_pipeline(layout, shader, "absent"),
        Err(ShaderError("missing compute entry".into())));
    for wg in [[1025, 1, 1], [64, 32, 1], [1, 1, 65]] {
        let large = e.create_shader_module(&shader_words(wg, 0)).unwrap();
        assert_eq!(e.create_compute_pipeline(layout, large, "main"), Err(OutOfBounds));
    }
    let short = e.create_pipeline_layout(&[set, set], Some(PushRange { offset: 0, size: 12 })).unwrap();
    assert_eq!(e.create_compute_pipeline(short, shader, "main"), Err(OutOfBounds));
    let uniform = set_layout(&mut e, DescriptorType::UniformBuffer);
    let wrong = e.create_pipeline_layout(&[set, uniform], Some(PushRange { offset: 0, size: 16 })).unwrap();
    assert_eq!(e.create_compute_pipeline(wrong, shader, "main"), Err(Unsupported));
    e.destroy_shader_module(shader).unwrap();
    assert_eq!(e.create_compute_pipeline(layout, shader, "main"), Err(InvalidHandle));
}

#[test]
fn descriptor_ranges_usages_and_sparse_dynamic_offsets_are_checked() {
    let mut e = executor(256);
    let mem = e.allocate_memory(256, 16, Placement::Device).unwrap();
    let buf = buffer(&mut e, mem, 0, 256, BufferUsage::UNIFORM);
    let dynamic = DescriptorBinding { binding: u32::MAX, ty: DescriptorType::UniformBufferDynamic };
    let fixed = DescriptorBinding { binding: 5, ty: DescriptorType::UniformBuffer };
    assert_eq!(e.create_descriptor_set_layout(&[fixed, fixed]), Err(InvalidHandle));
    let uniforms = e.create_descriptor_set_layout(&[dynamic, fixed]).unwrap();
    let u = e.allocate_descriptor_set(uniforms).unwrap();
    assert_eq!(e.write_descriptor(u, 4, buf, 0, 16), Err(InvalidHandle));
    assert_eq!(e.write_descriptor(u, 5, buf, 1, 16), Err(InvalidAlignment));
    assert_eq!(e.write_descriptor(u, 5, buf, 0, 0), Err(OutOfBounds));
    assert_eq!(e.write_descriptor(u, 5, buf, 16, u64::MAX), Err(OutOfBounds));
    e.write_descriptor(u, 5, buf, 0, 256).unwrap();
    e.write_descriptor(u, u32::MAX, buf, 64, 128).unwrap();
    let set = set_layout(&mut e, DescriptorType::StorageBuffer);
    let storage = e.allocate_descriptor_set(set).unwrap();
    assert_eq!(e.write_descriptor(storage, 0, buf, 0, 16), Err(Unsupported));
    assert_eq!(e.create_pipeline_layout(&[], Some(PushRange { offset: 0, size: 3 })), Err(InvalidAlignment));
    assert_eq!(e.create_pipeline_layout(&[], Some(PushRange { offset: 4, size: 128 })), Err(OutOfBounds));
    let layout = e.create_pipeline_layout(&[set, set, uniforms], Some(PushRange { offset: 0, size: 16 })).unwrap();
    let shader = e.create_shader_module(&shader_words([1; 3], 0)).unwrap();
    let pipe = e.create_compute_pipeline(layout, shader, "main").unwrap();
    let cmd = recording(&mut e);
    e.bind_pipeline(cmd, pipe).unwrap();
    assert_eq!(e.bind_descriptor_sets(cmd, 0, &[u], &[0]), Err(InvalidHandle));
    assert_eq!(e.bind_descriptor_sets(cmd, 2, &[u], &[80]), Err(OutOfBounds));
    assert_eq!(e.bind_descriptor_sets(cmd, 2, &[u], &[64]), Ok(()));
    e.free_descriptor_set(u).unwrap();
    assert_eq!(e.bind_descriptor_sets(cmd, 2, &[u], &[64]), Err(InvalidHandle));
}

#[test]
fn shared_arrays_must_fit_including_alignment_between_globals() {
    let mut e = executor(0);
    let set = set_layout(&mut e, DescriptorType::StorageBuffer);
    let layout = e.create_pipeline_layout(&[set, set], Some(PushRange { offset: 0, size: 16 })).unwrap();
    // A final vec2 needs eight aligned bytes after the u32 array.
    let fit = e.create_shader_module(&shader_words([1; 3], 8190)).unwrap();
    e.create_compute_pipeline(layout, fit, "main").unwrap();
    for count in [8191, u32::MAX / 4] {
        let large = e.create_shader_module(&shader_words([1; 3], count)).unwrap();
        assert_eq!(e.create_compute_pipeline(layout, large, "main"), Err(OutOfBounds));
    }
}

#[test]
fn malformed_native_layout_cannot_overwrite_a_device_address() {
    let mut cache = pipeline::ShaderCache::default();
    let module = cache.parse(&shader_words([1; 3], 0)).unwrap();
    let caps = GpuCaps::default();
    let entry = module.compute_entry("main", &caps).unwrap();
    let (_, mut abi) = MockIsaBackend.compile_compute(&module.parsed.ir, entry).unwrap();
    let mut sets = slab::Slab::new(slab::Kind::SetLayout);
    let bindings = vec![DescriptorBinding { binding: 0, ty: DescriptorType::StorageBuffer }];
    let set = sets.insert(pipeline::DescriptorSetLayout { bindings }).unwrap();
    let layout = pipeline::PipelineLayout {
        sets: vec![set, set], push: Some(PushRange { offset: 0, size: 16 }),
    };
    for (off, error) in [(0, Unsupported), (20, Unsupported), (24, Unsupported), (31, InvalidAlignment), (32, OutOfBounds)] {
        let mut bad = abi.clone();
        bad.slots[0].length_offset = Some(off);
        bad.slots[1].length_offset = Some(20);
        assert_eq!(BindPlan::build(&module.parsed, &bad, &layout, &sets, &caps).unwrap_err(), error);
    }
    let mut short = abi.clone();
    short.slots[3].size = 4;
    assert!(matches!(BindPlan::build(&module.parsed, &short, &layout, &sets, &caps), Err(Unsupported)));
    abi.slots[2].offset = 0;
    assert!(matches!(BindPlan::build(&module.parsed, &abi, &layout, &sets, &caps), Err(Unsupported)));
    abi.slots[2].offset = u32::MAX;
    assert!(matches!(BindPlan::build(&module.parsed, &abi, &layout, &sets, &caps), Err(OutOfBounds)));
}
