//! Live NVIDIA driver tests. Every result below is copied back from a GPU.
use makepad_ai_cuda::ptx_driver::*;
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_loader::quant;
use std::ptr::null_mut;

struct Buffer<'a> {
    device: &'a PtxDevice,
    addr: CUdeviceptr,
    bytes: usize,
}
impl<'a> Buffer<'a> {
    fn new(device: &'a PtxDevice, data: &[u8]) -> Self {
        let addr = device.alloc(data.len()).unwrap();
        let buf = Self { device, addr, bytes: data.len() };
        device.upload(addr, data, null_mut()).unwrap();
        buf
    }
    fn words(&self) -> Vec<u32> {
        let mut bytes = vec![0; self.bytes];
        self.device.download(&mut bytes, self.addr, null_mut()).unwrap();
        bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
    }
    fn floats(&self) -> Vec<f32> {
        self.words().into_iter().map(f32::from_bits).collect()
    }
}
impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        self.device.free(self.addr).unwrap();
    }
}
fn fbytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}
fn run(kernel: &PtxModule, args: PtxArgs<'_>, grid: [u32; 3]) {
    unsafe {
        kernel.launch(&args, grid, null_mut()).unwrap();
    }
}

#[test]
fn ptx_pack_unpack_half2_order() {
    let d = PtxDevice::primary(0).unwrap();
    let mut lib = Library::new(&[(
        "half",
        r#"{ half_io: {
        dst: shader.buffer_rw(u32)
        src: shader.buffer(u32)
        out: shader.buffer_rw(f32)
        main: fn() {
            self.dst[0] = pack_half2(vec2f(1.5, -2.25))
            let pair = unpack_half2(self.src[0])
            self.out[0] = pair.x
            self.out[1] = pair.y
        }
    } }"#,
    )])
    .unwrap();
    let input = Buffer::new(&d, &0xc0803e00u32.to_le_bytes());
    let packed = Buffer::new(&d, &[0; 4]);
    let floats = Buffer::new(&d, &[0; 8]);
    let k = lib.get(&d, "half_io").unwrap();
    run(
        &k,
        k.args().buffer("src", input.addr).buffer("dst", packed.addr).buffer("out", floats.addr),
        [1, 1, 1],
    );
    assert_eq!(packed.words(), [0xc0803e00]);
    assert_eq!(floats.floats(), [1.5, -2.25]);
}

#[test]
fn ptx_live_elementwise_and_subgroup_reductions() {
    let d = PtxDevice::primary(0).unwrap();
    let sg = r#"{ partial_warp: {
        workgroup_size: 16
        dst: shader.buffer_rw(f32)
        main: fn() {
            let t=local_index()
            self.dst[t]=subgroup_add(1.0)
            if (t & 1) == 1 { self.dst[16+t]=subgroup_add(float(t)) }
        }
    }
    subgroup_ops: {
        workgroup_size: 32
        dst: shader.buffer_rw(u32)
        atom: shader.buffer_rw(i32)
        main: fn() {
            let t=local_index()
            let k=t*7
            self.dst[k]=subgroup_add(t)
            self.dst[k+1]=subgroup_min(t)
            self.dst[k+2]=subgroup_max(t)
            self.dst[k+3]=subgroup_shuffle(t,u32(17))
            self.dst[k+4]=subgroup_shuffle_xor(t,u32(4))
            self.dst[k+5]=subgroup_first(t)
            self.dst[k+6]=u32(subgroup_max(float(t))-subgroup_min(float(t)))
            atomic_add(self.atom[0],i32(t))
            atomic_min(self.atom[1],i32(t)-16)
            atomic_max(self.atom[2],i32(t)-16)
        }
    } }"#;
    let mut lib = Library::new(&[
        ("elementwise", include_str!("../../vulkan/kernels/elementwise.splash")),
        ("subgroups", sg),
    ])
    .unwrap();
    let data: Vec<_> = (0..514).map(|i| (i % 31) as f32 - 15.).collect();
    let bias: Vec<_> = (0..257).map(|i| (i % 11) as f32).collect();
    let input = Buffer::new(&d, &fbytes(&data));
    let biases = Buffer::new(&d, &fbytes(&bias));
    let out = Buffer::new(&d, &vec![0; 514 * 4]);
    let sums = Buffer::new(&d, &[0; 8]);
    let k = lib.get(&d, "scale").unwrap();
    run(
        &k,
        k.args().buffer("src", input.addr).buffer("dst", out.addr).u32("n", 514).f32("scale", 2.0),
        [3, 1, 1],
    );
    assert_eq!(out.floats(), data.iter().map(|x| 2. * x).collect::<Vec<_>>());
    let k = lib.get(&d, "add_row_bias").unwrap();
    run(
        &k,
        k.args().buffer("dst", out.addr).buffer("bias", biases.addr).u32("cols", 257).u32("len", 514),
        [3, 1, 1],
    );
    let expected: Vec<_> = data.iter().enumerate().map(|(i, x)| 2. * x + bias[i % 257]).collect();
    assert_eq!(out.floats(), expected);
    let k = lib.get(&d, "row_sum").unwrap();
    run(&k, k.args().buffer("x", out.addr).buffer("y", sums.addr).u32("cols", 257), [2, 1, 1]);
    assert_eq!(sums.floats(), expected.chunks_exact(257).map(|v| v.iter().sum::<f32>()).collect::<Vec<_>>());

    let partial = Buffer::new(&d, &[0; 32 * 4]);
    let k = lib.get(&d, "partial_warp").unwrap();
    run(&k, k.args().buffer("dst", partial.addr), [1, 1, 1]);
    let v = partial.floats();
    assert_eq!(v[..16], [16.; 16], "all 16 active lanes must receive the reduction");
    for t in 0..16 {
        assert_eq!(v[16 + t], if t % 2 == 1 { 64. } else { 0. }, "sparse mask, lane {t}");
    }

    let out = Buffer::new(&d, &[0; 32 * 7 * 4]);
    let atoms = Buffer::new(
        &d,
        &[0i32, i32::MAX, i32::MIN].into_iter().flat_map(i32::to_le_bytes).collect::<Vec<_>>(),
    );
    let k = lib.get(&d, "subgroup_ops").unwrap();
    run(&k, k.args().buffer("dst", out.addr).buffer("atom", atoms.addr), [1, 1, 1]);
    for (t, row) in out.words().chunks_exact(7).enumerate() {
        assert_eq!(row, [496, 0, 31, 17, t as u32 ^ 4, 0, 31]);
    }
    assert_eq!(atoms.words(), [496, (-16i32) as u32, 15]);
}

#[test]
fn ptx_dynamic_shared_over_48kib() {
    let d = PtxDevice::primary(0).unwrap();
    let mut lib = Library::new(&[(
        "shared",
        r#"{ big: {
        workgroup_size: 32
        sm: shader.workgroup(f32, 16384)
        dst: shader.buffer_rw(f32)
        main: fn(){
            let t=local_index()
            self.sm[16352+t]=float(t)
            barrier()
            self.dst[t]=self.sm[16383-t]
        }
    } }"#,
    )])
    .unwrap();
    let compiled = lib.compile("big", d.arch).unwrap();
    assert_eq!(compiled.layout.dynamic_shared_bytes, 65536);
    assert!(compiled.code.as_text().unwrap().contains(".extern .shared .align 16 .b8 _mp_dyn_smem[];"));
    let k = d.load_ptx("big", &compiled).unwrap();
    let dst = Buffer::new(&d, &[0; 32 * 4]);
    run(&k, k.args().buffer("dst", dst.addr), [1, 1, 1]);
    assert_eq!(dst.floats(), (0..32).rev().map(|i| i as f32).collect::<Vec<_>>());
}

#[test]
fn ptx_live_llm_gemv_q4k_q5k_q6k_q80_parity() {
    let d = PtxDevice::primary(0).unwrap();
    let mut lib = Library::new(&[("llm", include_str!("../../vulkan/kernels/llm.splash"))]).unwrap();
    // Two rows occupy a partial group of GEMV rows. Exact binary scales keep
    // reduction rounding below the tolerance while exercising signed codes.
    let x: Vec<i8> = (0..256).map(|i| ((17 * i + 5) % 23) as i8 - 11).collect();
    let xq = Buffer::new(&d, &x.iter().map(|&v| (v as i32 + 128) as u8).collect::<Vec<_>>());
    let meta: Vec<f32> =
        x.chunks_exact(32).flat_map(|c| [0.125, c.iter().map(|&v| v as f32).sum()]).collect();
    let xs = Buffer::new(&d, &fbytes(&meta));
    let dst = Buffer::new(&d, &[0; 8]);
    let mut rng = 1147u32;
    for (name, stride) in
        [("gemv_q4k_word", 144), ("gemv_q5k_word", 176), ("gemv_q6k_word", 224), ("gemv_q80_word", 272)]
    {
        let mut packed = vec![];
        let mut expected = vec![];
        for _ in 0..2 {
            let mut row: Vec<u8> = (0..stride)
                .map(|_| {
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    (rng >> 24) as u8
                })
                .collect();
            let scale = 0x2000u16.to_le_bytes();
            let mut reference = [0.; 256];
            match stride {
                144 | 176 => {
                    row[..2].copy_from_slice(&scale);
                    row[2..4].copy_from_slice(&0x1800u16.to_le_bytes());
                    if stride == 144 {
                        quant::dequantize_q4_k(&row, &mut reference)
                    } else {
                        quant::dequantize_q5_k(&row, &mut reference)
                    }
                }
                224 => {
                    row[208..210].copy_from_slice(&scale);
                    quant::dequantize_q6_k(&row[..210], &mut reference);
                }
                _ => {
                    let mut reordered = vec![0; 272];
                    for (i, b) in row.chunks_exact_mut(34).enumerate() {
                        b[..2].copy_from_slice(&scale);
                        quant::dequantize_q8_0(b, &mut reference[i * 32..i * 32 + 32]);
                        reordered[2 * i..2 * i + 2].copy_from_slice(&scale);
                        reordered[16 + 32 * i..48 + 32 * i].copy_from_slice(&b[2..]);
                    }
                    row = reordered;
                }
            }
            packed.extend(row);
            expected.push(reference.iter().zip(&x).map(|(w, &v)| w * v as f32 * 0.125).sum::<f32>());
        }
        let weights = Buffer::new(&d, &packed);
        let k = lib.get(&d, name).unwrap();
        run(
            &k,
            k.args()
                .buffer("w4", weights.addr)
                .buffer("xs4", xs.addr)
                .buffer("xs", xs.addr)
                .buffer("xq4", xq.addr)
                .buffer("dst", dst.addr)
                .u32("m", 1)
                .u32("n", 2)
                .u32("k", 256)
                .u32("d_col", 2)
                .u32("w_row", stride as u32)
                .u32("groups_x", 1),
            [1, 1, 1],
        );
        for (i, (a, b)) in dst.floats().into_iter().zip(expected).enumerate() {
            assert!((a - b).abs() < 1e-5, "{name} row {i}: GPU {a}, CPU {b}");
        }
    }
}

/// The text-only gate covers multiple architectures. On this device also let
/// the driver assemble each corpus entry, including ones the numeric cases
/// do not dispatch (e.g. dynamic local arrays and half arithmetic).
#[test]
fn ptx_driver_accepts_kernel_corpus() {
    let device = PtxDevice::primary(0).unwrap();
    let mut loaded = 0;
    for &(file, source) in makepad_ai_cuda::ptx_library::KERNEL_SOURCES {
        if matches!(file, "kernels/attention_d64.splash" | "kernels/gemm.splash" | "kernels/gemm_phone.splash") {
            continue;
        }
        let mut library = Library::new(&[(file, source)]).unwrap();
        for name in library.names() {
            let compiled = match library.compile(&name, device.arch) {
                Ok(k) => k,
                Err(e) if file == "kernels/gemm_int8.splash" && e.contains("cooperative matrices") => continue,
                Err(e) => panic!("{file}/{name}: {e}"),
            };
            device.load_ptx(&name, &compiled).unwrap();
            loaded += 1;
        }
    }
    assert!(loaded > 0);
    println!("CUDA driver assembled {loaded} kernels for {}", device.arch.target_str());
}
