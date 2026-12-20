//! Binary SPIR-V through the shader reader, SASS compiler, driver and Mock-Blackwell.
#![forbid(unsafe_code)]

use makepad_os_nv::{NvConfig, NvDevice, SimNvTransport};
use makepad_os_nv_sass::{compile_ir, CompileOptions};
use makepad_shader::shader_ir::IrGlobalKind;
use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeTarget};
use makepad_shader::spirv::*;
use makepad_shader::spirv_read::{spirv_to_ir, spirv_to_ir_with, SpirvModule, SpirvReadError};

const GUARD: u32 = 0xDEAD_BEEF;

struct Kernel {
    b: SpvBuilder,
    main: u32,
    uint: u32,
    x: u32,
}

impl Kernel {
    fn new() -> Self {
        let mut b = SpvBuilder::new();
        let uint = b.type_u32();
        let xyz = b.type_vector(uint, 3);
        let ptr = b.type_pointer(SC_INPUT, xyz);
        let gid = b.global_variable(ptr, SC_INPUT, 0);
        b.decorate(gid, DECO_BUILT_IN, &[BUILTIN_GLOBAL_INVOCATION_ID]);
        let void = b.type_void();
        let signature = b.type_function(void, &[]);
        let main = b.id();
        let label = b.id();
        b.entry_point(EXEC_MODEL_GL_COMPUTE, main, "main", &[gid]);
        spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
        spv_inst(&mut b.functions, OP_LABEL, &[label]);
        let mut k = Self { b, main, uint, x: 0 };
        let id = k.result(OP_LOAD, xyz, &[gid]);
        k.x = k.result(OP_COMPOSITE_EXTRACT, uint, &[id, 0]);
        k
    }

    fn result(&mut self, op: u32, ty: u32, args: &[u32]) -> u32 {
        let id = self.b.id();
        let mut operands = vec![ty, id];
        operands.extend_from_slice(args);
        spv_inst(&mut self.b.functions, op, &operands);
        id
    }

    fn structure(&mut self, members: &[(u32, u32)]) -> u32 {
        let id = self.b.id();
        let mut args = vec![id];
        for (i, &(ty, offset)) in members.iter().enumerate() {
            args.push(ty);
            self.b.member_decorate(id, i as u32, DECO_OFFSET, &[offset]);
        }
        spv_inst(&mut self.b.globals, OP_TYPE_STRUCT, &args);
        id
    }

    fn matrix_member(&mut self, block: u32, index: u32) {
        self.b.member_decorate(block, index, DECO_COL_MAJOR, &[]);
        self.b.member_decorate(block, index, DECO_MATRIX_STRIDE, &[16]);
    }

    fn block(&mut self, sc: u32, block: u32, binding: Option<u32>) -> u32 {
        self.b.decorate(block, DECO_BLOCK, &[]);
        let ptr = self.b.type_pointer(sc, block);
        let var = self.b.global_variable(ptr, sc, 0);
        if let Some(binding) = binding {
            self.b.decorate(var, DECO_DESCRIPTOR_SET, &[2]);
            self.b.decorate(var, DECO_BINDING, &[binding]);
        }
        var
    }

    fn buffer(&mut self, ty: u32, binding: u32, writable: bool) -> u32 {
        let array = self.b.type_runtime_array(ty, 4);
        let block = self.structure(&[(array, 0)]);
        let var = self.block(SC_STORAGE_BUFFER, block, Some(binding));
        if !writable { self.b.decorate(var, DECO_NON_WRITABLE, &[]); }
        var
    }

    fn load(&mut self, sc: u32, ty: u32, path: &[u32]) -> u32 {
        let ptr = self.b.type_pointer(sc, ty);
        let p = self.result(OP_ACCESS_CHAIN, ptr, path);
        self.result(OP_LOAD, ty, &[p])
    }

    fn element(&mut self, ty: u32, var: u32, index: u32) -> u32 {
        let ptr = self.b.type_pointer(SC_STORAGE_BUFFER, ty);
        let zero = self.b.const_u32(0);
        self.result(OP_ACCESS_CHAIN, ptr, &[var, zero, index])
    }

    fn write(&mut self, var: u32, index: u32, value: u32) {
        let p = self.element(self.uint, var, index);
        spv_inst(&mut self.b.functions, OP_STORE, &[p, value]);
    }

    fn if_below(&mut self, bound: u32, then: impl FnOnce(&mut Self)) {
        let boolean = self.b.type_bool();
        let test = self.result(OP_U_LESS_THAN, boolean, &[self.x, bound]);
        let (body, merge) = (self.b.id(), self.b.id());
        spv_inst(&mut self.b.functions, OP_SELECTION_MERGE, &[merge, 0]);
        spv_inst(&mut self.b.functions, OP_BRANCH_CONDITIONAL, &[test, body, merge]);
        spv_inst(&mut self.b.functions, OP_LABEL, &[body]);
        then(self);
        spv_inst(&mut self.b.functions, OP_BRANCH, &[merge]);
        spv_inst(&mut self.b.functions, OP_LABEL, &[merge]);
    }

    fn finish(mut self) -> Vec<u32> {
        if self.b.execution_modes.is_empty() {
            self.b.execution_mode_args(self.main, EXEC_MODE_LOCAL_SIZE, &[8, 1, 1]);
        }
        spv_inst(&mut self.b.functions, OP_RETURN, &[]);
        spv_inst(&mut self.b.functions, OP_FUNCTION_END, &[]);
        self.b.finish()
    }
}

struct Buffer<'a> {
    words: &'a [u32],
    range_bytes: u32,
}

fn whole(words: &[u32]) -> Buffer<'_> {
    Buffer { words, range_bytes: words.len() as u32 * 4 }
}

// Set 2, binding 0 is the output. Join descriptors, lengths and push members to
// parameter slots by global id, including when the slot order differs from SPIR-V.
fn run(m: &SpirvModule, groups: u32, buffers: &[Buffer<'_>], push: &[u8]) -> Vec<u32> {
    let layout = compute_target_layout(&m.ir, ComputeTarget::Ptx).unwrap();
    let sass = compile_ir(&m.ir, m.entries[0].func, &layout, CompileOptions::default()).unwrap();
    let tx = SimNvTransport::default();
    let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
    let kernel = dev.upload_sass(&sass).unwrap();
    let mut params = vec![0; layout.push_size as usize];
    let mut addresses = Vec::new();
    for buffer in buffers {
        let bytes: Vec<_> = buffer.words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let p = dev.alloc_vram(bytes.len() as u64, 256).unwrap();
        dev.dma_h2d(p, &bytes).unwrap();
        addresses.push(p);
    }
    assert_eq!(m.reflection.resources.len(), buffers.len());
    for r in &m.reflection.resources {
        assert_eq!((r.set, r.writable), (2, r.binding == 0));
        let binding = r.binding as usize;
        let slot = layout.slots.iter().find(|s| s.global == r.global).unwrap();
        let buffer = layout.buffers.iter().find(|s| s.global == r.global).unwrap();
        assert_eq!((buffer.offset, buffer.writable), (slot.offset, r.writable));
        let at = slot.offset as usize;
        params[at..at + 8].copy_from_slice(&addresses[binding].0.to_le_bytes());
        if let Some(offset) = slot.length_offset {
            let (start, stride) = slot.runtime_array_layout(&m.ir).unwrap();
            assert_eq!(buffer.stride, stride);
            let count = buffers[binding].range_bytes.checked_sub(start).unwrap() / stride;
            let at = offset as usize;
            params[at..at + 4].copy_from_slice(&count.to_le_bytes());
        }
    }
    for member in &m.reflection.push_members {
        let slot = layout.slots.iter().find(|s| s.global == member.global).unwrap();
        assert_eq!(slot.size, member.size);
        let (src, dst, size) = (member.vk_offset as usize, slot.offset as usize, member.size as usize);
        params[dst..dst + size].copy_from_slice(&push[src..src + size]);
    }
    let fence = dev.launch_kernel(&kernel, [groups, 1, 1], &params).unwrap();
    dev.wait_fence(fence, 1000).unwrap();
    let stats = tx.with_hw(|hw, _| hw.stats);
    assert_eq!(stats.threads, u64::from(groups * m.ir.workgroup[0]));
    assert!(stats.sass_insts > stats.threads);
    let mut bytes = vec![0; buffers[0].words.len() * 4];
    dev.dma_d2h(&mut bytes, addresses[0]).unwrap();
    for p in addresses { dev.free_vram(p).unwrap(); }
    dev.free_kernel(kernel).unwrap();
    assert_eq!(dev.vram_live_allocs(), 0);
    dev.shutdown().unwrap();
    assert_eq!(tx.live_dma_allocs(), 0);
    assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

#[test]
fn vec_add() {
    for float in [true, false] {
        let mut k = Kernel::new();
        let ty = if float { k.b.type_f32() } else { k.uint };
        let a = k.buffer(ty, 1, false);
        let b = k.buffer(ty, 2, false);
        let out = k.buffer(ty, 0, true);
        let [a, b] = [a, b].map(|v| {
            let p = k.element(ty, v, k.x);
            k.result(OP_LOAD, ty, &[p])
        });
        let sum = k.result(if float { OP_F_ADD } else { OP_I_ADD }, ty, &[a, b]);
        let dst = k.element(ty, out, k.x);
        spv_inst(&mut k.b.functions, OP_STORE, &[dst, sum]);
        let m = spirv_to_ir(&k.finish()).unwrap();
        let layout = compute_target_layout(&m.ir, ComputeTarget::Ptx).unwrap();
        assert_eq!((layout.push_size, layout.length_slots().count()), (24, 0));
        let a: Vec<_> = (0u32..24).map(|i| if float { (i as f32 * 1.25).to_bits() } else { u32::MAX - i }).collect();
        let b: Vec<_> = (0u32..24).map(|i| if float { (i as f32 - 7.5).to_bits() } else { 3 * i + 1 }).collect();
        let result = run(&m, 3, &[whole(&[GUARD; 24]), whole(&a), whole(&b)], &[]);
        for i in 0..24 {
            let expected = if float { (f32::from_bits(a[i]) + f32::from_bits(b[i])).to_bits() } else { a[i].wrapping_add(b[i]) };
            assert_eq!(result[i], expected, "element {i}, float={float}");
        }
    }
}

#[test]
fn push_constant_member_offsets() {
    let mut k = Kernel::new();
    let out = k.buffer(k.uint, 0, true);
    let block = k.structure(&[(k.uint, 4), (k.uint, 20)]);
    let push = k.block(SC_PUSH_CONSTANT, block, None);
    let [mul, add] = [0, 1].map(|i| {
        let member = k.b.const_u32(i);
        k.load(SC_PUSH_CONSTANT, k.uint, &[push, member])
    });
    let product = k.result(OP_I_MUL, k.uint, &[k.x, mul]);
    let sum = k.result(OP_I_ADD, k.uint, &[product, add]);
    k.write(out, k.x, sum);
    let m = spirv_to_ir(&k.finish()).unwrap();
    assert_eq!(m.reflection.push_members.iter().map(|p| (p.vk_offset, p.size)).collect::<Vec<_>>(), [(4, 4), (20, 4)]);
    let mut push = [0xAA; 24];
    push[4..8].copy_from_slice(&11u32.to_le_bytes());
    push[20..24].copy_from_slice(&31u32.to_le_bytes());
    let result = run(&m, 1, &[whole(&[GUARD; 8])], &push);
    assert_eq!(result, (0..8).map(|i| 11 * i + 31).collect::<Vec<u32>>());
}

#[test]
fn workgroup_tree_reduction() {
    let mut k = Kernel::new();
    let out = k.buffer(k.uint, 0, true);
    let array = k.b.type_array_unlaid(k.uint, 8);
    let ptr = k.b.type_pointer(SC_WORKGROUP, array);
    let shared = k.b.global_variable(ptr, SC_WORKGROUP, 0);
    let elem = k.b.type_pointer(SC_WORKGROUP, k.uint);
    let mine = k.result(OP_ACCESS_CHAIN, elem, &[shared, k.x]);
    let one = k.b.const_u32(1);
    let value = k.result(OP_I_ADD, k.uint, &[k.x, one]);
    spv_inst(&mut k.b.functions, OP_STORE, &[mine, value]);
    let scope = k.b.const_u32(SCOPE_WORKGROUP);
    let sem = k.b.const_u32(SEMANTICS_ACQUIRE_RELEASE | SEMANTICS_WORKGROUP_MEMORY);
    for stride in [4, 2, 1] {
        spv_inst(&mut k.b.functions, OP_MEMORY_BARRIER, &[scope, sem]);
        spv_inst(&mut k.b.functions, OP_CONTROL_BARRIER, &[scope, scope, sem]);
        let step = k.b.const_u32(stride);
        k.if_below(step, |k| {
            let index = k.result(OP_I_ADD, k.uint, &[k.x, step]);
            let peer = k.result(OP_ACCESS_CHAIN, elem, &[shared, index]);
            let a = k.result(OP_LOAD, k.uint, &[mine]);
            let b = k.result(OP_LOAD, k.uint, &[peer]);
            let sum = k.result(OP_I_ADD, k.uint, &[a, b]);
            if stride == 1 { k.write(out, k.x, sum); }
            else { spv_inst(&mut k.b.functions, OP_STORE, &[mine, sum]); }
        });
    }
    let m = spirv_to_ir(&k.finish()).unwrap();
    assert_eq!(run(&m, 1, &[whole(&[GUARD])], &[]), [(1..=8).sum::<u32>()]);
}

fn atomic_counter(writable: bool) -> Vec<u32> {
    let mut k = Kernel::new();
    let counter = k.buffer(k.uint, 0, writable);
    let zero = k.b.const_u32(0);
    let scope = k.b.const_u32(SCOPE_DEVICE);
    let p = k.element(k.uint, counter, zero);
    k.result(OP_ATOMIC_I_ADD, k.uint, &[p, scope, zero, k.x]);
    k.finish()
}

#[test]
fn descriptor_atomic_add() {
    let m = spirv_to_ir(&atomic_counter(true)).unwrap();
    assert_eq!(run(&m, 4, &[whole(&[17])], &[]), [17 + (0..32).sum::<u32>()]);
}

fn bounded_write(member: u32) -> Vec<u32> {
    let mut k = Kernel::new();
    let out = k.buffer(k.uint, 0, true);
    let len = k.result(OP_ARRAY_LENGTH, k.uint, &[out, member]);
    k.if_below(len, |k| k.write(out, k.x, k.x));
    k.finish()
}

#[test]
fn array_length_limits_descriptor_range() {
    let m = spirv_to_ir(&bounded_write(0)).unwrap();
    let layout = compute_target_layout(&m.ir, ComputeTarget::Ptx).unwrap();
    assert_eq!(layout.length_slots().collect::<Vec<_>>(), [(m.reflection.resources[0].global, 8)]);
    for n in [0, 11, 16] {
        let out = Buffer { words: &[GUARD; 16], range_bytes: 4 * n };
        let result = run(&m, 2, &[out], &[]);
        for i in 0..16 {
            assert_eq!(result[i as usize], if i < n { i } else { GUARD }, "index {i} with length {n}");
        }
    }
}

#[test]
fn storage_block_length_excludes_padded_header() {
    let mut k = Kernel::new();
    let float = k.b.type_f32();
    let vec4 = k.b.type_vector(float, 4);
    let data = k.b.type_runtime_array(float, 4);
    let block = k.structure(&[(k.uint, 0), (vec4, 16), (data, 48)]);
    let out = k.block(SC_STORAGE_BUFFER, block, Some(0));
    let [zero, one, two] = [0, 1, 2].map(|i| k.b.const_u32(i));
    let len = k.result(OP_ARRAY_LENGTH, k.uint, &[out, 2]);
    k.if_below(len, |k| {
        let header = k.load(SC_STORAGE_BUFFER, k.uint, &[out, zero]);
        let scale = k.result(OP_CONVERT_U_TO_F, float, &[header]);
        let bias = k.load(SC_STORAGE_BUFFER, float, &[out, one, two]);
        let ptr = k.b.type_pointer(SC_STORAGE_BUFFER, float);
        let dst = k.result(OP_ACCESS_CHAIN, ptr, &[out, two, k.x]);
        let old = k.result(OP_LOAD, float, &[dst]);
        let product = k.result(OP_F_MUL, float, &[old, scale]);
        let value = k.result(OP_F_ADD, float, &[product, bias]);
        spv_inst(&mut k.b.functions, OP_STORE, &[dst, value]);
    });
    let m = spirv_to_ir(&k.finish()).unwrap();
    let mut words = [GUARD; 28];
    words[0] = 3;
    words[6] = 1.25f32.to_bits();
    for i in 0..16 { words[12 + i] = (i as f32).to_bits(); }
    for count in [0, 11, 16] {
        let out = Buffer { words: &words, range_bytes: 48 + count * 4 };
        let mut expected = words;
        for i in 0..count as usize { expected[12 + i] = (i as f32 * 3.0 + 1.25).to_bits(); }
        assert_eq!(run(&m, 2, &[out], &[]), expected);
    }
}

#[test]
fn storage_struct_array_read_modify_write() {
    let mut k = Kernel::new();
    let float = k.b.type_f32();
    let vec4 = k.b.type_vector(float, 4);
    let item = k.structure(&[(vec4, 0), (k.uint, 16)]);
    let array = k.b.type_runtime_array(item, 32);
    let block = k.structure(&[(array, 0)]);
    let out = k.block(SC_STORAGE_BUFFER, block, Some(0));
    let len = k.result(OP_ARRAY_LENGTH, k.uint, &[out, 0]);
    k.if_below(len, |k| {
        let p = k.element(item, out, k.x);
        let old = k.result(OP_LOAD, item, &[p]);
        let pos = k.result(OP_COMPOSITE_EXTRACT, vec4, &[old, 0]);
        let flags = k.result(OP_COMPOSITE_EXTRACT, k.uint, &[old, 1]);
        let pos = k.result(OP_F_ADD, vec4, &[pos, pos]);
        let flags = k.result(OP_BITWISE_XOR, k.uint, &[flags, k.x]);
        let new = k.result(OP_COMPOSITE_CONSTRUCT, item, &[pos, flags]);
        spv_inst(&mut k.b.functions, OP_STORE, &[p, new]);
    });
    let m = spirv_to_ir(&k.finish()).unwrap();
    let mut words = [GUARD; 64];
    for (i, item) in words.chunks_exact_mut(8).enumerate() {
        for c in 0..4 { item[c] = ((4 * i + c + 1) as f32).to_bits(); }
        item[4] = 0x8000_0000 + i as u32 * 11;
    }
    // The last partial element and all three tail padding words stay intact.
    let out = Buffer { words: &words, range_bytes: 7 * 32 + 20 };
    let mut expected = words;
    for (i, item) in expected.chunks_exact_mut(8).take(7).enumerate() {
        for word in &mut item[..4] { *word = (f32::from_bits(*word) * 2.0).to_bits(); }
        item[4] ^= i as u32;
    }
    assert_eq!(run(&m, 1, &[out], &[]), expected);
}

#[test]
fn uniform_block_nested_vector_and_column_major_matrices() {
    let mut k = Kernel::new();
    k.b.execution_mode_args(k.main, EXEC_MODE_LOCAL_SIZE, &[1, 1, 1]);
    let float = k.b.type_f32();
    let vec4 = k.b.type_vector(float, 4);
    let mat4 = k.b.type_matrix(vec4, 4);
    let vec3 = k.b.type_vector(float, 3);
    let mat3 = k.b.type_matrix(vec3, 3);
    let nested = k.structure(&[(float, 0), (vec4, 16)]);
    let uniforms = k.structure(&[(nested, 0), (mat4, 48), (mat3, 112)]);
    k.matrix_member(uniforms, 1);
    k.matrix_member(uniforms, 2);
    let input = k.block(SC_UNIFORM, uniforms, Some(1));
    let output = k.structure(&[(vec4, 0), (mat3, 16)]);
    k.matrix_member(output, 1);
    let out = k.block(SC_STORAGE_BUFFER, output, Some(0));
    let [zero, one, two] = [0, 1, 2].map(|i| k.b.const_u32(i));
    let v = k.load(SC_UNIFORM, vec4, &[input, zero, one]);
    let matrix = k.load(SC_UNIFORM, mat4, &[input, one]);
    let product = k.result(OP_MATRIX_TIMES_VECTOR, vec4, &[matrix, v]);
    let padded = k.load(SC_UNIFORM, mat3, &[input, two]);
    for (ty, index, value) in [(vec4, zero, product), (mat3, one, padded)] {
        let ptr = k.b.type_pointer(SC_STORAGE_BUFFER, ty);
        let dst = k.result(OP_ACCESS_CHAIN, ptr, &[out, index]);
        spv_inst(&mut k.b.functions, OP_STORE, &[dst, value]);
    }
    let m = spirv_to_ir(&k.finish()).unwrap();
    let mut ubo = [0xAAAA_AAAA; 40];
    ubo[4..8].copy_from_slice(&[1.0f32, 2.0, 3.0, 4.0].map(f32::to_bits));
    for i in 0..16 { ubo[12 + i] = ((i + 1) as f32).to_bits(); }
    let mut expected = [GUARD; 16];
    expected[..4].copy_from_slice(&[90.0f32, 100.0, 110.0, 120.0].map(f32::to_bits));
    for col in 0..3 {
        for row in 0..3 {
            let i = col * 4 + row;
            ubo[28 + i] = (i as f32 - 7.5).to_bits();
            expected[4 + i] = ubo[28 + i];
        }
    }
    assert_eq!(run(&m, 1, &[whole(&[GUARD; 16]), whole(&ubo)], &[]), expected);
}

#[test]
fn push_nested_u64_and_indexed_array_and_matrix() {
    let mut k = Kernel::new();
    k.b.execution_mode_args(k.main, EXEC_MODE_LOCAL_SIZE, &[4, 1, 1]);
    let wide = k.b.type_u64();
    let float = k.b.type_f32();
    let vec3 = k.b.type_vector(float, 3);
    let mat3 = k.b.type_matrix(vec3, 3);
    let nested = k.structure(&[(k.uint, 0), (wide, 8)]);
    let indices = k.b.type_array(k.uint, 4, 4);
    let block = k.structure(&[(nested, 8), (indices, 32), (mat3, 64)]);
    k.matrix_member(block, 2);
    let push = k.block(SC_PUSH_CONSTANT, block, None);
    let record = k.structure(&[(wide, 0), (k.uint, 8)]);
    let array = k.b.type_runtime_array(record, 16);
    let output = k.structure(&[(array, 0)]);
    let out = k.block(SC_STORAGE_BUFFER, output, Some(0));
    let [zero, one, two] = [0, 1, 2].map(|i| k.b.const_u32(i));
    let mask = k.load(SC_PUSH_CONSTANT, k.uint, &[push, zero, zero]);
    let tag = k.load(SC_PUSH_CONSTANT, wide, &[push, zero, one]);
    let col = k.load(SC_PUSH_CONSTANT, k.uint, &[push, one, k.x]);
    let value = k.load(SC_PUSH_CONSTANT, float, &[push, two, col, one]);
    let bits = k.result(OP_BITCAST, k.uint, &[value]);
    let masked = k.result(OP_BITWISE_XOR, k.uint, &[bits, mask]);
    for (ty, field, value) in [(wide, zero, tag), (k.uint, one, masked)] {
        let ptr = k.b.type_pointer(SC_STORAGE_BUFFER, ty);
        let dst = k.result(OP_ACCESS_CHAIN, ptr, &[out, zero, k.x, field]);
        spv_inst(&mut k.b.functions, OP_STORE, &[dst, value]);
    }
    let m = spirv_to_ir(&k.finish()).unwrap();
    let mut push = [0xAAAA_AAAAu32; 28];
    push[2] = 0x1122_3344;
    push[4] = 0x89AB_CDEF;
    push[5] = 0x0123_4567;
    push[8..12].copy_from_slice(&[2, 0, 1, 2]);
    for i in 0..3 { push[17 + 4 * i] = (i as f32 - 0.5).to_bits(); }
    let mut expected = [GUARD; 16];
    for (i, record) in expected.chunks_exact_mut(4).enumerate() {
        let col = push[8 + i] as usize;
        record[..3].copy_from_slice(&[push[4], push[5], push[17 + 4 * col] ^ push[2]]);
    }
    let bytes: Vec<_> = push.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert_eq!(run(&m, 1, &[whole(&[GUARD; 16])], &bytes), expected);
}

#[test]
fn specialize_multiplier_and_local_size() {
    let mut k = Kernel::new();
    let out = k.buffer(k.uint, 0, true);
    let width = k.b.intern_const(OP_SPEC_CONSTANT, k.uint, &[1]);
    let factor = k.b.intern_const(OP_SPEC_CONSTANT, k.uint, &[2]);
    k.b.decorate(width, DECO_SPEC_ID, &[41]);
    k.b.decorate(factor, DECO_SPEC_ID, &[7]);
    let one = k.b.const_u32(1);
    spv_inst(&mut k.b.execution_modes, OP_EXECUTION_MODE_ID, &[k.main, EXEC_MODE_LOCAL_SIZE_ID, width, one, one]);
    let value = k.result(OP_I_MUL, k.uint, &[k.x, factor]);
    k.write(out, k.x, value);
    let words = k.finish();
    for (width, factor) in [(4, 13), (8, 3)] {
        let m = spirv_to_ir_with(&words, &[(7, factor), (41, width)]).unwrap();
        assert_eq!(m.ir.workgroup, [width, 1, 1]);
        let result = run(&m, 2, &[whole(&[GUARD; 16])], &[]);
        for i in 0..16 {
            assert_eq!(result[i as usize], if i < 2 * width { i * factor } else { GUARD });
        }
    }
}

#[test]
fn private_scratch_is_per_invocation() {
    let mut k = Kernel::new();
    let out = k.buffer(k.uint, 0, true);
    let ptr = k.b.type_pointer(SC_PRIVATE, k.uint);
    let initial = k.b.const_u32(39);
    let scratch = k.b.global_variable(ptr, SC_PRIVATE, initial);
    let a = k.result(OP_LOAD, k.uint, &[scratch]);
    let b = k.result(OP_I_ADD, k.uint, &[a, k.x]);
    spv_inst(&mut k.b.functions, OP_STORE, &[scratch, b]);
    let result = k.result(OP_LOAD, k.uint, &[scratch]);
    k.write(out, k.x, result);
    let mut words = k.finish();
    words[2] = 0x0001_0001;
    let m = spirv_to_ir(&words).unwrap();
    assert!(m.ir.globals.iter().all(|g| g.kind != IrGlobalKind::IterCounter));
    assert_eq!(run(&m, 1, &[whole(&[GUARD; 8])], &[]), (39..47).collect::<Vec<u32>>());
}

#[test]
fn malformed_barrier_bad_member_and_read_only_atomic() {
    let mut k = Kernel::new();
    let scope = k.b.const_u32(SCOPE_WORKGROUP);
    spv_inst(&mut k.b.functions, OP_MEMORY_BARRIER, &[scope]);
    assert!(matches!(spirv_to_ir(&k.finish()), Err(SpirvReadError::Malformed { .. })));
    assert!(matches!(spirv_to_ir(&bounded_write(u32::MAX)), Err(SpirvReadError::Malformed { .. })));
    assert!(matches!(spirv_to_ir(&atomic_counter(false)), Err(SpirvReadError::Unsupported { .. })));
}
