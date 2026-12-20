//! Composition root for native NVIDIA execution. The LLM only sees the GPU
//! interface. The shader compiler and OS device remain independently usable.
#![forbid(unsafe_code)]

mod native;
mod splash;
#[cfg(makepad_nv_llm_cuda)]
mod cuda_ptx;

#[cfg(makepad_nv_llm_cuda)]
pub use cuda_ptx::open_ptx;
#[cfg(all(makepad_nv_llm_cuda, target_os = "linux"))]
pub use cuda_ptx::open_cubin;

pub use native::NvStream;

use makepad_ai_llm::gpu_exec::{GpuResult, SplashKernel};
use makepad_ai_llm::gpu_exec::makepados_nv::MakepadOsNvDriver;
use makepad_ai_llm::gpu_exec::sass_cubin::{Cubin, CubinLoader, CubinSlot, KernelLayout, SassCubinDriver, SlotType};
use makepad_os_nv::{NvDevice, NvTransport};
use makepad_os_nv_sass::{CompileOptions, CompiledSass};
use makepad_script::shader_ir::IrScalar;
use makepad_script::shader_ir_compute::{build_compute_entry, compute_target_layout, prune_const_ifs, ComputeSlotKind, ComputeTarget};

pub type CubinCompiler = fn(SplashKernel<'_>) -> GpuResult<Cubin>;
pub type SassCompiler = fn(SplashKernel<'_>) -> GpuResult<CompiledSass>;

pub fn cubin_driver<B: CubinLoader>(loader: B) -> GpuResult<SassCubinDriver<B, CubinCompiler>> {
    SassCubinDriver::from_loader(loader, compile_cubin)
}

pub fn native_driver<'d, 't, T: NvTransport>(device: &'d mut NvDevice<'t, T>)
    -> GpuResult<MakepadOsNvDriver<NvStream<'d, 't, T>, SassCompiler>> {
    MakepadOsNvDriver::from_bridge(NvStream::new(device), compile_sass)
}

pub fn compile_sass(kernel: SplashKernel<'_>) -> GpuResult<CompiledSass> {
    let lower = splash::lower_document(kernel.file, kernel.source, &[kernel.entry], kernel.constants)?
        .pop().ok_or("missing lowered Splash entry")?;
    let mut ir = lower.ir;
    let entry = build_compute_entry(&mut ir, lower.main);
    prune_const_ifs(&mut ir, entry);
    let layout = compute_target_layout(&ir, ComputeTarget::Ptx)?;
    makepad_os_nv_sass::compile_ir(&ir, entry, &layout, CompileOptions { max_regs: u8::MAX, ..Default::default() })
        .map_err(|why| format!("{}: {why}", lower.name))
}

pub fn compile_cubin(kernel: SplashKernel<'_>) -> GpuResult<Cubin> {
    cubin_image(&compile_sass(kernel)?)
}

fn cubin_image(sass: &CompiledSass) -> GpuResult<Cubin> {
    let layout = kernel_layout(sass)?;
    Ok(Cubin {
        // cuLaunchKernel receives the entire packed block. The default word
        // records cover alignment gaps and trailing padding as well as values.
        elf: sass.to_cubin()?,
        symbol: sass.entry_name.clone(),
        layout,
    })
}

fn slot_type(s: &makepad_script::shader_ir_compute::ComputeSlot) -> GpuResult<SlotType> {
    if s.length_offset.is_some() {
        return Err(format!("{} needs a runtime array length", s.name));
    }
    let kind = match (s.kind, s.size) {
        (ComputeSlotKind::Buffer { .. }, 8) => SlotType::Buffer,
        (ComputeSlotKind::Param { scalar: IrScalar::U32, lanes: 1 }, 4) => SlotType::U32,
        (ComputeSlotKind::Param { scalar: IrScalar::I32, lanes: 1 }, 4) => SlotType::I32,
        (ComputeSlotKind::Param { scalar: IrScalar::F32, lanes: 1 }, 4) => SlotType::F32,
        (ComputeSlotKind::Param { scalar: IrScalar::I64, lanes: 1 }, 8) => SlotType::I64,
        (ComputeSlotKind::Param { scalar: IrScalar::U64, lanes: 1 }, 8) => SlotType::U64,
        _ => return Err(format!("unsupported kernel parameter {}", s.name)),
    };
    Ok(kind)
}

fn kernel_layout(sass: &CompiledSass) -> GpuResult<KernelLayout> {
    let slots = sass.layout.slots.iter().map(|s| {
        let kind = slot_type(s)?;
        let alignment = sass.layout.buffers.iter().find(|b| b.global == s.global).map_or(1, |b| b.alignment.max(1));
        Ok(CubinSlot { name: s.name.to_string(), offset: s.offset, kind, alignment })
    }).collect::<GpuResult<_>>()?;
    Ok(KernelLayout { block: sass.workgroup, shared_mem: sass.dynamic_shared_bytes, param_bytes: sass.param_size, slots })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_llm::gpu_exec::gemm::{GemmInput, GemmLaunchSpec, GemmShape};
    use makepad_os_nv_sass::cubin::{text_of, ElfView, EM_CUDA};
    use makepad_os_nv_sass::isa::{disasm, HmmaKind, LdgstsMode, LdsmCount, MemWidth, Opc};

    fn check_sm120_descriptor(sass: &CompiledSass, grid: [u32; 3]) {
        use makepad_os_nv::{qmd_gb202::*, GpuPtr};
        let desc = sass.to_qmd_desc().unwrap();
        let q = Gb202QmdV5::from_desc_sm120(GpuPtr(0x1000), &desc, grid, GpuPtr(0x2000), desc.cbuf0_size, None).unwrap();
        assert_eq!(q.to_bytes().len(), 384);
        assert_eq!(q.get(CTA_THREAD_DIMENSION0), Ok(u64::from(sass.workgroup[0])));
        assert_eq!(q.get(GRID_WIDTH), Ok(u64::from(grid[0])));
        assert_eq!(q.get(GRID_HEIGHT), Ok(u64::from(grid[1])));
        assert_eq!(q.get(REGISTER_COUNT), Ok(u64::from(desc.reg_count)));
        assert_eq!(q.get(BARRIER_COUNT), Ok(u64::from(desc.barrier_count)));
        assert_eq!(q.get(SHARED_MEMORY_SIZE_SHIFTED7), Ok(u64::from(desc.shared_bytes_total.div_ceil(128))));
    }

    #[test]
    fn production_attention_and_mmq_load_through_the_native_adapter() {
        use makepad_ai_llm::gpu_exec::{GpuStream, SplashGpuDevice};
        use makepad_os_nv::{NvConfig, SimNvTransport};
        let transport = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&transport, None, NvConfig::mock()).unwrap();
        let initial = dev.vram_live_allocs();
        {
            let compile = |kernel: SplashKernel<'_>| {
                let sass = compile_sass(kernel)?;
                let image = cubin_image(&sass)?;
                assert_eq!(text_of(&image.elf, &image.symbol).unwrap().1, sass.code_bytes());
                assert!(image.layout.slots.iter().any(|slot| slot.kind == SlotType::Buffer));
                Ok(sass)
            };
            let mut native = MakepadOsNvDriver::from_bridge(NvStream::new(&mut dev), compile).unwrap();
            assert!(native.caps().prefers_splash_gemm);
            for (file, source, entry) in [
                ("llm_fattn_mma.splash", include_str!("../../../../../../libs/ai/cuda/kernels/splash/llm_fattn_mma.splash"), "fattn_mma_d128"),
                ("llm_mmq.splash", include_str!("../../../../../../libs/ai/cuda/kernels/splash/llm_mmq.splash"), "mmq_q4k"),
            ] {
                let k = SplashKernel { file, source, entry, constants: &[] };
                drop(native.compile_splash_ir(k).unwrap());
            }
        }
        assert_eq!(dev.pipeline_count(), 0);
        assert_eq!(dev.vram_live_allocs(), initial);
        dev.shutdown().unwrap();
    }

    #[test]
    fn prefill_cubin_carries_the_compiled_code_and_launch_abi() {
        let kernel = GemmLaunchSpec::Tile16(GemmInput::Bf16).kernel();
        let sass = compile_sass(kernel).unwrap();
        check_sm120_descriptor(&sass, [8, 12, 1]);
        let image = compile_cubin(kernel).unwrap();
        assert_eq!(ElfView::parse(&image.elf).unwrap().machine, EM_CUDA);
        let (_, text) = text_of(&image.elf, &image.symbol).unwrap();
        assert_eq!(text, sass.code_bytes());
        assert_eq!(image.layout.block, [32, 1, 1]);
        assert_eq!(image.layout.param_bytes, sass.param_size);
        let ptr = image.layout.slots.iter().find(|s| s.name == "w").unwrap();
        assert_eq!(ptr.kind, SlotType::Buffer);
        assert!(ptr.alignment >= 2);
        let rows = image.layout.slots.iter().find(|s| s.name == "rows").unwrap();
        assert_eq!(rows.kind, SlotType::U32);
        assert_ne!(ptr.offset, rows.offset);
    }

    #[test]
    fn tiled_prefill_sass_has_two_stages_and_no_spills() {
        let shape = GemmShape::new(128, 192, 80, 135).unwrap();
        for (spec, precision) in [
            (GemmLaunchSpec::F16Tile64, HmmaKind::F16),
            (GemmLaunchSpec::Bf16Tile64, HmmaKind::Bf16),
        ] {
            let launch = spec.launch(shape).unwrap();
            let sass = compile_sass(spec.kernel()).unwrap();
            check_sm120_descriptor(&sass, launch.grid);
            let layout = kernel_layout(&sass).unwrap();
            eprintln!("{spec:?} uses {} registers, {} static shared bytes, {} local bytes, {} instructions",
                sass.reg_count, sass.static_shared_bytes, sass.local_mem_bytes, sass.words.len());
            assert_eq!(launch.grid, [2, 3, 1]);
            assert_eq!(layout.block, launch.block);
            assert_eq!(layout.shared_mem, launch.shared_mem);
            assert_eq!(layout.slots.len(), 8);
            for name in ["w", "x", "dst", "rows", "tokens", "k", "dst_stride", "accumulate"] {
                let slot = layout.slots.iter().find(|s| s.name == name).unwrap();
                match name {
                    "w" | "x" => assert_eq!((slot.kind, slot.alignment), (SlotType::Buffer, 16)),
                    "dst" => assert_eq!((slot.kind, slot.alignment), (SlotType::Buffer, 4)),
                    _ => assert_eq!(slot.kind, SlotType::U32),
                }
            }
            assert_eq!(sass.local_mem_bytes, 0);
            assert!(sass.reg_count <= CompileOptions::default().max_regs);
            assert_eq!(sass.static_shared_bytes, 2 * 2 * 64 * 16 * 2);
            assert!(sass.static_shared_bytes + sass.dynamic_shared_bytes <= 99 * 1024);
            assert_eq!(sass.to_qmd_desc().unwrap().shared_bytes_total, 9 * 1024);
            assert_eq!(sass.barrier_count, 1);

            // The prologue and the conditional prefetch each issue one pair
            // of copies. The loop drains the current stage on entry and
            // synchronizes the entire CTA before reusing it on the next trip.
            let mut events = Vec::new();
            for (pc, word) in sass.words.iter().enumerate() {
                let op = disasm::decode(*word, (pc * 16) as u32).unwrap().inst.opc;
                match op {
                    Opc::Ldgsts { width: MemWidth::B128, bypass: true, mode: LdgstsMode::Full, .. } => events.push("copy"),
                    Opc::Ldgdepbar => events.push("commit"),
                    Opc::Depbar { bar: 0, count: 0 } => events.push("wait"),
                    Opc::BarSync => events.push("sync"),
                    Opc::Ldsm { count: LdsmCount::X4, trans: false, .. } => events.push("load"),
                    Opc::Hmma { kind } if kind == precision => events.push("mma"),
                    Opc::Ldgsts { .. } | Opc::Depbar { .. } | Opc::Ldsm { .. } | Opc::Hmma { .. } =>
                        panic!("unexpected instruction {op:?}"),
                    _ => {}
                }
            }
            let ["copy", "copy", "commit", "wait", "sync", "copy", "copy", "commit", compute @ .., "sync"]
                = events.as_slice() else { panic!("unexpected pipeline {events:?}") };
            // The scheduler may interleave fragment loads and independent MMAs.
            assert_eq!(compute.len(), 12);
            assert_eq!(compute.iter().filter(|&&e| e == "load").count(), 4);
            assert_eq!(compute.iter().filter(|&&e| e == "mma").count(), 8);
        }
    }

    #[test]
    fn host_swizzled_stages_match_dense_dot_products() {
        // Model the copy lanes separately from the LDSM byte addresses.
        // Each eight-lane transaction touches eight distinct groups of four
        // 32-bit banks. This is a static address check.
        let destination = |tid: usize| tid ^ ((tid >> 3) & 1);
        for start in (0..128).step_by(8) {
            let mut banks = 0u32;
            for tid in start..start + 8 {
                banks |= 15 << ((destination(tid) % 8) * 4);
            }
            assert_eq!(banks, u32::MAX);
        }
        let segment = |row: usize, half: usize| {
            let byte = row * 32 + half * 16;
            (byte ^ ((byte >> 3) & 16)) / 16
        };
        for rows in (0..64).step_by(8) {
            for half in 0..2 {
                let mut banks = 0u32;
                for row in rows..rows + 8 {
                    banks |= 15 << ((segment(row, half) % 8) * 4);
                }
                assert_eq!(banks, u32::MAX);
            }
        }

        // K48 fills both stages then reuses the first. These small integers
        // are exact in f16 and bf16, including intermediate f32 sums.
        const K: usize = 48;
        let w: Vec<f32> = (0..64*K).map(|i| (i * 3 % 17) as f32 - 8.0).collect();
        let x: Vec<f32> = (0..64*K).map(|i| (i * 7 % 23) as f32 - 11.0).collect();
        let mut stages = [[[[0.0; 8]; 128]; 2]; 2];
        let mut out = [[0.0; 64]; 64];
        for step in 0..=K / 16 {
            if step < K / 16 {
                for tid in 0..128 {
                    let at = destination(tid);
                    let src = tid / 2 * K + step * 16 + (tid & 1) * 8;
                    let [wt, xt] = &mut stages[step & 1];
                    wt[at].copy_from_slice(&w[src..src + 8]);
                    xt[at].copy_from_slice(&x[src..src + 8]);
                }
            }
            if step == 0 { continue }
            let [wt, xt] = &stages[(step - 1) & 1];
            for tid in 0..128 {
                for i in 0..32 {
                    let t = (tid >> 6) * 32 + i / 16 * 16 + (i & 2) * 4 + (tid % 32) / 4;
                    let r = ((tid >> 5) & 1) * 32 + (i / 4 % 4) * 8 + (tid & 3) * 2 + (i & 1);
                    for d in 0..16 {
                        out[t][r] += xt[segment(t, d / 8)][d % 8] * wt[segment(r, d / 8)][d % 8];
                    }
                }
            }
        }
        for t in 0..64 {
            for r in 0..64 {
                assert_eq!(out[t][r], (0..K).map(|d| x[t*K+d] * w[r*K+d]).sum::<f32>());
            }
        }
    }
}
