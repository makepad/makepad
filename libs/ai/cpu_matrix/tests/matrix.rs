use makepad_ai_accel::{BackendId, ConvAxis, UnsupportedReason};
use makepad_ai_cpu_matrix::*;
use StorageEncoding::{Bf16, F16, F32};

const FORMATS: [StorageEncoding; 6] = [F32, F16, Bf16, Q8_0, Q4_0, Q4_K];

#[test]
fn runtime_features() {
    let caps = detect();
    println!("{caps:?}");
    assert_eq!(caps.makepad_os, cfg!(makepad_os));
    if caps.svl_bytes != 0 {
        assert!(caps.sme && caps.sme2 && caps.sme_f32f32);
        assert!(caps.svl_bytes.is_multiple_of(16));
    }
    if cfg!(makepad_os) || !cfg!(feature = "std") {
        assert!(!caps.sme && !caps.sme2 && !caps.avx2 && !caps.fma && !caps.f16c && !caps.avx512vnni);
    }
    #[cfg(all(feature = "std", not(makepad_os), target_arch = "aarch64"))]
    assert_eq!(caps.neon, std::arch::is_aarch64_feature_detected!("neon"));
    #[cfg(all(feature = "std", not(makepad_os), target_arch = "x86_64"))]
    {
        assert_eq!(caps.avx2, std::is_x86_feature_detected!("avx2"));
        assert_eq!(caps.fma, std::is_x86_feature_detected!("fma"));
        assert_eq!(caps.f16c, std::is_x86_feature_detected!("f16c"));
        assert_eq!(caps.avx512vnni, std::is_x86_feature_detected!("avx512f") &&
            std::is_x86_feature_detected!("avx512vnni"));
    }
}

#[test]
fn f32_nt() {
    let mut cpu = CpuMatrix::new();
    assert_eq!(cpu.caps().device.backend, BackendId::CpuMatrix);
    for m in [1, 2, 3, 7, 16, 17, 33] {
        for (k, n) in [(1, 1), (3, 7), (15, 5), (16, 16), (17, 19), (37, 33), (257, 3)] {
            let a = activations(m * k);
            let b: Vec<_> = (0..n * k).map(|i| ((i * 131 % 89) as f32 - 42.0) / 47.0).collect();
            let bytes: Vec<_> = b.iter().flat_map(|x| x.to_le_bytes()).collect();
            let shape = [m, n, k];
            let mut out = vec![f32::NAN; m * n];
            gemm_f32(&a, &b, shape, &mut out).unwrap();
            let actual = check_backend(&mut cpu, &a, &bytes, F32, &b, shape);
            assert_eq!(out, actual);
        }
    }
}

fn activations(len: usize) -> Vec<f32> {
    (0..len).map(|i| ((i * 37 + 13) % 103) as f32 / 51.0 - 1.0).collect()
}

// Bound error by the sum of absolute products so near-cancellation does
// not accidentally reject a valid F32 reduction. All test inputs are finite.
fn check(a: &[f32], b: &[f32], reference: &[f32], out: &[f32], [m, n, k]: [usize; 3]) {
    assert_eq!(out.len(), m * n);
    for (i, &got) in out.iter().enumerate() {
        let mut expected = 0.0;
        let mut magnitude = 0.0;
        for l in 0..k {
            let term = a[i / n * k + l] as f64 * b[i % n * k + l] as f64;
            expected += term;
            magnitude += term.abs();
        }
        assert_eq!(reference[i], expected as f32, "scalar mismatch at [{m},{n},{k}] output {i}");
        let err = (got as f64 - reference[i] as f64).abs();
        assert!(err <= 2e-6 * magnitude,
            "[{m},{n},{k}] output {i}: got {got}, expected {expected}, |products|={magnitude}");
    }
}

fn check_backend(cpu: &mut dyn CpuMatrixBackend, a: &[f32], bytes: &[u8], encoding: StorageEncoding,
    weights: &[f32], shape: [usize; 3]) -> Vec<f32> {
    let [m, n, _] = shape;
    let mut unaligned = vec![0x55];
    unaligned.extend_from_slice(bytes);
    let b = &unaligned[1..];
    let mut reference = vec![f32::NAN; m * n];
    scalar::matmul_nt(a, b, encoding, shape, &mut reference).unwrap();
    let mut guarded = vec![f32::NAN; m * n + 2];
    let out = &mut guarded[1..=m * n];
    cpu.matmul_nt(a, b, encoding, shape, out).unwrap();
    check(a, weights, &reference, out, shape);
    assert!(guarded[0].is_nan() && guarded[m * n + 1].is_nan());
    guarded[1..=m * n].to_vec()
}

#[test]
fn half_and_bfloat() {
    // Include both ends of the binary16 subnormal range and signed zeros.
    let half = [(0u16, 0.0), (0x8000, -0.0), (1, 2f32.powi(-24)),
        (0x83ff, -1023.0 * 2f32.powi(-24)), (0x0400, 2f32.powi(-14)),
        (0x3c00, 1.0), (0xc100, -2.5), (0x3555, 1365.0 / 4096.0), (0x7bff, 65504.0)];
    let mut cpu = CpuMatrix::new();
    for m in [1, 2, 3, 7, 16, 17, 33] {
        for (k, n) in [(1, 3), (3, 5), (4, 1), (15, 17), (32, 7), (67, 3)] {
            let shape = [m, n, k];
            let a = activations(m * k);
            let (bits, weights): (Vec<_>, Vec<_>) = half.into_iter().cycle().take(n * k).unzip();
            let bytes: Vec<_> = bits.iter().flat_map(|x| x.to_le_bytes()).collect();
            let mut out = vec![f32::NAN; m * n];
            gemm_f16_acc_f32(&a, &bits, shape, &mut out).unwrap();
            let actual = check_backend(&mut cpu, &a, &bytes, F16, &weights, shape);
            assert_eq!(out, actual);
            let weights: Vec<f32> = (0..n * k).map(|i| (i % 129) as f32 * 0.125 - 8.0).collect();
            let bytes: Vec<_> = weights.iter().flat_map(|x| ((x.to_bits() >> 16) as u16).to_le_bytes()).collect();
            check_backend(&mut cpu, &a, &bytes, Bf16, &weights, shape);
        }
    }
}

// Encode from logical values, keeping the decoded weights independently.
// Every row owns its final block, including arbitrary nonzero padding.
fn packed(encoding: StorageEncoding, n: usize, k: usize) -> (Vec<u8>, Vec<f32>) {
    let mut bytes = Vec::new();
    let mut weights = Vec::new();
    for row in 0..n {
        let start = weights.len();
        let mut block = row * 19;
        while weights.len() - start < k {
            let (bits, d) = if block.is_multiple_of(2) { (0x2800u16, 1.0 / 32.0) }
                else { (0xac00, -1.0 / 16.0) };
            bytes.extend(bits.to_le_bytes());
            match encoding {
                Q8_0 => {
                    for i in 0..32 {
                        let q = (i * 43 + block * 67 + 128) as i8;
                        bytes.push(q as u8);
                        weights.push(d * q as f32);
                    }
                }
                Q4_0 => {
                    let mut data = [0; 16];
                    for i in 0..32 {
                        let q = ((i * 7 + i / 13 + block) & 15) as u8;
                        data[i % 16] |= q << (4 * (i / 16));
                        weights.push(d * (q as f32 - 8.0));
                    }
                    bytes.extend(data);
                }
                Q4_K => {
                    bytes.extend(0x3000u16.to_le_bytes()); // dmin = 1/8
                    let mut meta = [0u8; 12];
                    let mut data = [0u8; 128];
                    for g in 0..8 {
                        let scale = ((g * 23 + block * 11) % 64) as u8;
                        let min = (63 - (g * 17 + block * 29) % 64) as u8;
                        if g < 4 {
                            meta[g] = scale;
                            meta[g + 4] = min;
                        } else {
                            meta[g - 4] |= (scale >> 4) << 6;
                            meta[g] |= (min >> 4) << 6;
                            meta[g + 4] = (scale & 15) | ((min & 15) << 4);
                        }
                        for i in 0..32 {
                            let q = ((g * 5 + i * 7 + block) % 16) as u8;
                            data[g / 2 * 32 + i] |= q << ((g % 2) * 4);
                            weights.push(d * scale as f32 * q as f32 - 0.125 * min as f32);
                        }
                    }
                    bytes.extend(meta);
                    bytes.extend(data);
                }
                _ => unreachable!(),
            }
            block += 1;
        }
        weights.truncate(start + k);
    }
    (bytes, weights)
}

#[test]
fn packed_nt_and_decode() {
    let mut cpu = CpuMatrix::new();
    for encoding in [Q8_0, Q4_0, Q4_K] {
        for (k, n) in [(1, 1), (7, 3), (31, 5), (32, 3), (33, 17), (63, 7),
            (127, 3), (255, 3), (256, 5), (259, 7), (513, 3)] {
            let (bytes, weights) = packed(encoding, n, k);
            for m in [1, 2, 3, 7, 16, 17, 33] {
                let a = activations(m * k);
                let actual = check_backend(&mut cpu, &a, &bytes, encoding, &weights, [m, n, k]);
                if m == 1 {
                    let mut out = vec![f32::NAN; n];
                    let gemv = match encoding {
                        Q8_0 => gemv_q8_0_f32,
                        Q4_0 => gemv_q4_0_f32,
                        Q4_K => gemv_q4_k_f32,
                        _ => unreachable!(),
                    };
                    gemv(&a, &bytes, &mut out).unwrap();
                    assert_eq!(out, actual);
                }
            }
        }
    }
}

#[test]
fn every_q4_k_group_and_nibble() {
    let (bytes, weights) = packed(Q4_K, 2, 256);
    let mut a = [0.0; 256];
    for i in 0..256 {
        a[i] = 1.0;
        let mut out = [f32::NAN; 2];
        gemv_q4_k_f32(&a, &bytes, &mut out).unwrap();
        assert_eq!(out, [weights[i], weights[i + 256]]);
        a[i] = 0.0;
    }
}

#[test]
fn zero_rows_overwrite_output() {
    let mut cpu = CpuMatrix::new();
    for encoding in FORMATS {
        let len = match encoding {
            F32 => 256 * 4, F16 | Bf16 => 256 * 2,
            Q4_0 => 8 * 18, Q8_0 => 8 * 34, Q4_K => 144,
            _ => unreachable!(),
        };
        let mut out = [f32::NAN; 21];
        cpu.matmul_nt(&[-1.0; 7 * 256], &vec![0; 3 * len], encoding, [7, 3, 256], &mut out).unwrap();
        assert_eq!(out, [0.0; 21]);
        out.fill(f32::NAN);
        cpu.matmul_nt(&[0.0; 7 * 256], &vec![0x31; 3 * len], encoding, [7, 3, 256], &mut out).unwrap();
        assert_eq!(out, [0.0; 21]);
    }
}

#[test]
fn invalid_inputs_leave_output_untouched() {
    use AccelError::*;
    let mut cpu = CpuMatrix::new();
    let mut out = [123.0];
    let wrong = StorageEncoding::Packed { format: 12, elements: 32, bytes: 144, alignment: 2 };
    for (encoding, len, expected) in [(wrong, 144, InvalidLayout), (F32, 3, InvalidShape),
        (Q4_0, 17, InvalidShape), (Q4_K, 145, InvalidShape), (Q8_0, 33, InvalidShape),
        (StorageEncoding::I8, 1, Unsupported(UnsupportedReason::Precision))] {
        assert_eq!(cpu.matmul_nt(&[1.0], &vec![0; len], encoding, [1, 1, 1], &mut out), Err(expected));
    }
    assert_eq!(gemm_f32(&[], &[], [1, 1, 0], &mut out), Err(InvalidShape));
    assert_eq!(gemm_f32(&[], &[1.0], [1, 1, 1], &mut out), Err(InvalidShape));
    assert_eq!(gemm_f32(&[1.0], &[1.0, 1.0], [1, 2, 1], &mut out), Err(InvalidShape));
    assert_eq!(gemm_f32(&[], &[], [1, usize::MAX, 2], &mut out), Err(Overflow));
    assert_eq!(cpu.matmul_nt(&[], &[], F32, [1, 1, usize::MAX], &mut out), Err(Overflow));
    assert_eq!(out, [123.0]);
}

#[test]
fn conv_channels_padding_and_dilation() {
    let mut cpu = CpuMatrix::new();
    let mut out = [f32::NAN; 4];
    let axis = ConvAxis { stride: 2, dilation: 2, pad_before: 1, pad_after: 1 };
    let x = [1., 2., 3., 4., 5., 6., 7., 8.];
    let w = [1., 2., -1., 3., 2., 0., 0., -1.];
    cpu.conv1d_small(&x, &w, axis, [4, 2, 2, 2], &mut out).unwrap();
    assert_eq!(out, [9., -4., 28., -2.]);
}

#[test]
fn packed_weights_give_the_same_product_at_every_edge() {
    let mut scratch = Vec::new();
    for [m, n, k] in [[1, 1, 1], [9, 5, 3], [16, 16, 16], [32, 32, 17], [33, 31, 40], [70, 65, 33], [128, 100, 9]] {
        let a: Vec<f32> = (0..m * k).map(|i| (i % 7) as f32 - 3.0).collect();
        let b: Vec<f32> = (0..n * k).map(|i| (i % 13) as f32 - 6.0).collect();
        let packed = PackedF32::new(b.clone(), n, k).unwrap();
        let mut out = vec![f32::NAN; m * n];
        gemm_packed_f32(&a, &packed, &mut scratch, &mut out).unwrap();
        // Small whole numbers: exact in any order.
        for (i, got) in out.iter().enumerate() {
            let want: f32 = (0..k).map(|j| a[i / n * k + j] * b[i % n * k + j]).sum();
            assert_eq!(*got, want, "{m}x{n}x{k} at {i}");
        }
        assert!(gemm_packed_f32(&a, &packed, &mut scratch, &mut out[1..]).is_err());
        assert!(PackedF32::new(b, n + 1, k).is_err());
    }
}
