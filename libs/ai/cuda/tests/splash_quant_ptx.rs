use makepad_ai_cuda::ptx_library::Library;
use makepad_script::shader_ir_compute::PtxArch;

use makepad_ai_cuda::splash_quant::QUANT_SPLASH_SOURCES;

#[cfg(target_os = "linux")]
mod gpu {
    use makepad_ai_cuda::{ptx_driver::PtxDevice, splash_quant as quant};
    use std::ptr::null_mut;

    struct Buffer<'a>(&'a PtxDevice, u64);

    impl<'a> Buffer<'a> {
        fn new(device: &'a PtxDevice, bytes: usize) -> Self {
            Self(device, device.alloc(bytes).unwrap())
        }
        fn upload(&self, bytes: &[u8]) {
            self.0.upload(self.1, bytes, null_mut()).unwrap();
        }
        fn read(&self, bytes: usize) -> Vec<u8> {
            let mut out = vec![0; bytes];
            self.0.download(&mut out, self.1, null_mut()).unwrap();
            out
        }
    }

    impl Drop for Buffer<'_> {
        fn drop(&mut self) {
            self.0.free(self.1).unwrap();
        }
    }

    type BlockKernel = unsafe fn(*const std::ffi::c_void, *mut std::ffi::c_void, u32, makepad_ai_cuda::cudaStream_t) -> i32;

    fn buffered<'a>(device: &'a PtxDevice, bytes: &[u8]) -> Buffer<'a> {
        let v = Buffer::new(device, bytes.len());
        v.upload(bytes);
        v
    }

    fn bf16(v: f32) -> u16 { (v.to_bits() >> 16) as u16 }

    #[test]
    fn parity_kquants_dequant_all_formats_bit_exact() {
        use makepad_ai_loader::quant as cpu;
        let device = PtxDevice::primary(0).unwrap();
        let formats: [(usize,usize,BlockKernel,fn(&[u8],&mut [f32]));4] = [
            (144,256,quant::dequant_q4_k_bf16,cpu::dequantize_q4_k),
            (176,256,quant::dequant_q5_k_bf16,cpu::dequantize_q5_k),
            (210,256,quant::dequant_q6_k_bf16,cpu::dequantize_q6_k),
            (18,32,quant::dequant_q4_0_bf16,cpu::dequantize_q4_0),
        ];
        for (size,width,launch,decode) in formats {
            assert_eq!(unsafe { launch(std::ptr::null(),null_mut(),0,null_mut()) },0);
            let mut raw = vec![0u8;size*1025];
            let mut expected = Vec::new();
            for (b, block) in raw.chunks_mut(size).enumerate() {
                for (i,v) in block.iter_mut().enumerate() { *v = (b*71+i*37+i/7) as u8; }
                let scales = [1u16,0,0x8001,0x3c00,0xba00,0x8000,0x0400,0x3555];
                let offset = if size == 210 { 208 } else { 0 };
                block[offset..offset+2].copy_from_slice(&scales[b%8].to_le_bytes());
                if size == 144 || size == 176 { block[2..4].copy_from_slice(&scales[(b+3)%8].to_le_bytes()); }
                let mut values = vec![0.0;width];
                decode(block,&mut values);
                expected.extend(values.into_iter().flat_map(|x| bf16(x).to_le_bytes()));
            }
            for offset in [0,1] {
                let mut padded = vec![0;offset];
                padded.extend_from_slice(&raw);
                let src = buffered(&device,&padded);
                let out = Buffer::new(&device,expected.len()+2*offset);
                for n in [1,1025] {
                    assert_eq!(unsafe { launch((src.1+offset as u64) as _,(out.1+2*offset as u64) as _,n,null_mut()) },0);
                    let bytes = n as usize*width*2;
                    let got = out.read(bytes+2*offset);
                    let first = got[2*offset..].iter().zip(&expected).position(|(a,b)| a!=b);
                    assert_eq!(first,None,"{size}-byte format, {n} blocks, offset {offset}, first BF16 byte mismatch");
                }
            }
        }
    }

    fn encode_e4(v: f32) -> u8 {
        use makepad_ai_loader::quant::f8_e4m3_to_f32;
        if v.is_nan() { return 127 }
        let sign = u8::from(v.is_sign_negative()) << 7;
        for code in 0..126u8 {
            let mid = 0.5*(f8_e4m3_to_f32(code) + f8_e4m3_to_f32(code+1));
            if v.abs() < mid || (v.abs() == mid && code % 2 == 0) { return sign|code; }
        }
        sign|126
    }

    fn encode_e2(v: f32) -> u8 {
        use makepad_ai_loader::quant::E2M1_VALUES;
        let err = |i: usize| (v.abs() - E2M1_VALUES[i]).abs();
        let code = (0..8).min_by(|&a,&b| err(a).total_cmp(&err(b))
            .then((a%2).cmp(&(b%2)))).unwrap();
        code as u8 | (u8::from(v.is_sign_negative()) << 3)
    }

    #[test]
    fn parity_kquants_nvfp4_pairs_and_fp8_bit_exact() {
        use makepad_ai_loader::quant as cpu;
        let device = PtxDevice::primary(0).unwrap();
        let cols = 16;
        for rows in [256,257] {
        let scales: Vec<_> = (0..rows).map(|i| i as u8).collect();
        let codes: Vec<_> = (0..rows*cols/2).map(|i| ((i%8)*2 + ((15-i%8*2)<<4)) as u8).collect();
        let pre: Vec<f32> = (0..cols).map(|i| (i as f32-5.)*0.25).collect();
        let pre_bytes: Vec<_> = pre.iter().flat_map(|&v| bf16(v).to_le_bytes()).collect();
        for flag in [false,true] {
            let packed = cpu::h3_nvfp4_pairs_pack(rows,cols,1.25,&scales,&codes,flag.then_some(&pre_bytes)).unwrap();
            let mut ref_row = vec![0.;cols];
            let mut expected = Vec::new();
            for r in 0..rows {
                cpu::dequantize_nvfp4_pairs_row(&codes[r*8..r*8+8], &scales[r..=r],1.25,
                                                flag.then_some(pre.as_slice()),&mut ref_row);
                expected.extend(ref_row.iter().flat_map(|&x| bf16(x).to_le_bytes()));
            }
            for off in [0,1] {
                let src = Buffer::new(&device,packed.len()+off);
                device.upload(src.1+off as u64,&packed,null_mut()).unwrap();
                let dst = Buffer::new(&device,expected.len()+2*off);
                assert_eq!(unsafe { quant::dequant_nvfp4_pairs_bf16((src.1+off as u64) as _, (dst.1+2*off as u64) as _, rows as _, cols as _,null_mut()) },0);
                assert_eq!(&dst.read(expected.len()+2*off)[2*off..],expected,"prescale {flag} offset {off}");
            }
        }
        }
        let raw: Vec<_> = (0..1027).map(|i| i as u8).collect();
        for count in [1,3,5,1027] {
            for off in [0,1] {
                let src = Buffer::new(&device,count+off);
                device.upload(src.1+off as u64,&raw[..count],null_mut()).unwrap();
                let dst = Buffer::new(&device,2*(count+off));
                let at = dst.1+2*off as u64;
                assert_eq!(unsafe { quant::dequant_f8_e4m3_bf16((src.1+off as u64) as _, at as _,count as _,null_mut()) },0);
                let decoded: Vec<_> = raw[..count].iter().map(|&b| cpu::f8_e4m3_to_f32(b)).collect();
                let expected: Vec<_> = decoded.iter().flat_map(|&f| bf16(f).to_le_bytes()).collect();
                assert_eq!(&dst.read(2*(count+off))[2*off..],expected);
                for inv in [0.5f32,1.0,1.875,512.] {
                    assert_eq!(unsafe { quant::quant_bf16_f8_e4m3(at as _,(src.1+off as u64) as _,inv,count as _,null_mut()) },0);
                    let expected: Vec<_> = decoded.iter().map(|v| {
                        let bits=(v*inv).to_bits();
                        let rn=if v.is_nan(){0x7fc0} else {bits.wrapping_add(32767+((bits>>16)&1)) >> 16};
                        encode_e4(f32::from_bits(rn << 16))
                    }).collect();
                    assert_eq!(&src.read(count+off)[off..],expected,"inv {inv} width {count}");
                }
            }
        }
        let indices = [5i32,1,7,0,3,2,6,4];
        let ids = buffered(&device,&indices.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<_>>());
        let src = buffered(&device,&raw);
        let dst = Buffer::new(&device,1024);
        assert_eq!(unsafe { quant::get_rows_f8_e4m3_f32(src.1 as _,ids.1 as _,dst.1 as _,32,8,null_mut()) },0);
        let expected: Vec<_> = indices.iter().flat_map(|&i| raw[i as usize*32..(i as usize+1)*32].iter().flat_map(|&b|cpu::f8_e4m3_to_f32(b).to_le_bytes())).collect();
        assert_eq!(dst.read(1024), expected);
        let gathered = Buffer::new(&device,8*31*4+4);
        assert_eq!(unsafe { quant::get_rows_f8_e4m3_f32((src.1+1) as _,ids.1 as _,(gathered.1+4) as _,31,8,null_mut()) },0);
        let expected: Vec<_> = indices.iter().flat_map(|&i| raw[1+i as usize*31..1+(i as usize+1)*31].iter()
            .flat_map(|&b| cpu::f8_e4m3_to_f32(b).to_le_bytes())).collect();
        assert_eq!(&gathered.read(expected.len()+4)[4..],expected);
        for bf in [0,1] {
            for values in [vec![0.0;5], vec![f32::from_bits(65536);5], vec![-9.,1.5,2.,4.,0.],
                           vec![1.,0.,f32::NAN,-2.,3.], vec![0.,f32::INFINITY]] {
                let words: Vec<u8> = if bf == 1 { values.iter().flat_map(|&x| bf16(x).to_le_bytes()).collect() }
                    else { values.iter().flat_map(|x| x.to_le_bytes()).collect() };
                let input = buffered(&device,&words);
                let out = Buffer::new(&device,values.len());
                let scale = Buffer::new(&device,4);
                assert_eq!(unsafe { quant::quant_scaled_f8_e4m3(input.1 as _,out.1 as _,scale.1 as _,values.len() as _,bf,null_mut()) },0);
                let m = if values.iter().any(|v| !v.is_finite()) { f32::INFINITY }
                    else { values.iter().fold(0f32,|m,v| m.max(v.abs())) };
                let s = if m>0.0 {(m/448.).max(f32::MIN_POSITIVE)} else {1.0};
                assert_eq!(scale.read(4),s.to_le_bytes());
                let expect: Vec<_> = values.iter().map(|v| if s.is_finite() {encode_e4(v/s)} else {127}).collect();
                assert_eq!(out.read(values.len()),expect);
            }
        }
    }

    fn floats(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn expect_floats(buf: &Buffer<'_>, expected: &[f32], tolerance: f32, case: &str) {
        for (i,(bytes,&want)) in buf.read(expected.len()*4).chunks_exact(4).zip(expected).enumerate() {
            let got = f32::from_le_bytes(bytes.try_into().unwrap());
            assert!((got-want).abs() <= tolerance, "{case} [{i}] got {got}, expected {want}");
        }
    }

    #[test]
    fn parity_q8_quant_and_gemv_and_dense() {
        use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16_rn};
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        // One finite neighbour on each side of a bad half warp; the last
        // block of the launch shares a warp with an out-of-range block.
        let mut blocks = vec![[0u16;32];4097];
        for (i,b) in blocks.iter_mut().enumerate() {
            for (j,v) in b.iter_mut().enumerate() {
                *v = bf16(match i % 11 {
                    0 => 0.0, 1 => if j == 2 { f32::NAN } else { 1.0 },
                    2 => if j == 0 { 127.0 } else { j as f32 - 16.5 },
                    3 => if j == 31 { f32::NEG_INFINITY } else { 0.25 },
                    4 => if j%2 == 0 { f32::from_bits(65536) } else { 0.0 },
                    _ => (((i*3+j*5)%251) as f32 - 125.)/64.,
                });
            }
        }
        let raw: Vec<_> = blocks.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let mut expect = Vec::new();
        for b in &blocks {
            let v = b.map(|x| f32::from_bits(u32::from(x)<<16));
            if v.iter().any(|x| !x.is_finite()) { expect.extend([165;34]); continue }
            let scale = v.iter().fold(0.0f32, |m,x| m.max(x.abs())) / 127.;
            let inv = if scale == 0. {0.} else {1./scale};
            expect.extend(f32_to_f16_rn(scale).to_le_bytes());
            expect.extend(v.map(|x| ((x*inv).round().clamp(-127.,127.) as i8) as u8));
        }
        for off in [0,1] {
            let mut padded = vec![0u8;off*2];
            padded.extend_from_slice(&raw);
            let input = buffered(&device,&padded);
            let dst = buffered(&device,&vec![165; expect.len()+off+1]);
            let flag = buffered(&device,&[0;4]);
            assert_eq!(unsafe { quant::quant_bf16_q8_0((input.1+2*off as u64) as _,(dst.1+off as u64) as _,
                blocks.len() as _,flag.1 as _,null_mut()) },0);
            let actual = dst.read(expect.len()+off+1);
            assert_eq!(actual[off..off+expect.len()].iter().zip(&expect).position(|(a,b)|a!=b),None,"Q8 offset {off}");
            assert_eq!(actual.last(),Some(&165));
            assert_eq!(flag.read(4),1u32.to_le_bytes());
        }

        // Derive geometry thresholds from the device so all four variants
        // are reached on GPUs with different SM counts.
        let target = device.sm_count as usize*4;
        for (n,k) in [(7,96),(7,1280),(2*target+1,4096),(2*target+1,2048),(4*target+1,2048)] {
            let stride = n+3;
            let act: Vec<_> = (0..2*k).map(|i| (((i*13+i/k*7)%29) as f32-14.)/513.).collect();
            let input = buffered(&device,&floats(&act));
            // Five distinct weight rows repeat, including on the gate side.
            let mut patterns = Vec::new();
            let mut reference = [[0f32;5];2];
            for r in 0..5 {
                let mut bytes = Vec::new();
                for b in 0..k/32 {
                    let d = [0.125, -0.25, 0.0625][(r+b)%3];
                    bytes.extend(f32_to_f16_rn(d).to_le_bytes());
                    for j in 0..32 { bytes.push((((r*7+b*9+j*13)%17) as i32-8) as u8); }
                }
                for m in 0..2 {
                    reference[m][r] = bytes.chunks_exact(34).enumerate().map(|(b,data)| {
                        let d = f64::from(f16_to_f32(u16::from_le_bytes(data[..2].try_into().unwrap())));
                        data[2..].iter().enumerate().map(|(j,&w)| {
                            let x = f32::from_bits(act[m*k+32*b+j].to_bits() & 0xffff0000);
                            f64::from(x)*d*f64::from(w as i8)
                        }).sum::<f64>()
                    }).sum::<f64>() as f32;
                }
                patterns.push(bytes);
            }
            let mut weights = Vec::new();
            for r in 0..2*n { weights.extend_from_slice(&patterns[r%5]); }
            let w = buffered(&device,&weights);
            for m in [1,2] {
                let mut expected = vec![-19.;stride*m];
                let out = buffered(&device,&floats(&expected));
                assert_eq!(unsafe { quant::q8_0_gemv_f32(input.1 as _,w.1 as _,out.1 as _,
                    m as _, k as _, n as _, stride as _,null_mut()) },0);
                for i in 0..m { for r in 0..n { expected[i*stride+r] = reference[i][r%5]; } }
                expect_floats(&out,&expected,1e-4,"Q8 GEMV with stride");
            }
            let out = Buffer::new(&device,n*4);
            assert_eq!(unsafe { quant::q8_0_gemv_swiglu_f32(input.1 as _,w.1 as _,out.1 as _,k as _,n as _,null_mut()) },0);
            let expected: Vec<_> = (0..n).map(|r| {
                let g = reference[0][(n+r)%5];
                reference[0][r%5]*(g/(1.+(-g).exp()))
            }).collect();
            expect_floats(&out,&expected,1e-4,"Q8 SwiGLU");
            if k == 1280 {
                // A two-byte sub-slice forces the halfword fallback on the same full and short tiles.
                let mut padded = vec![0u8; 2];
                padded.extend_from_slice(&weights);
                let unaligned = buffered(&device, &padded);
                let unaligned_out = buffered(&device, &floats(&vec![f32::NAN; n]));
                assert_eq!(unsafe { quant::q8_0_gemv_swiglu_f32(input.1 as _, (unaligned.1+2) as _,
                    unaligned_out.1 as _, k as _, n as _, null_mut()) }, 0);
                expect_floats(&unaligned_out, &expected, 1e-4, "Q8 SwiGLU unaligned weight rows");
            }
        }

        for k in [32,256,1024] {
            let x: Vec<_> = (0..130*k).map(|i| (((i/k%3+i%k*5)%19) as f32-9.)/64.).collect();
            let input = buffered(&device,&floats(&x));
            let mut w = Vec::new();
            let mut refs = [[0f32;5];3];
            for r in 0..512 {
                for b in 0..k/32 {
                    let d = [0.25,-0.5][(b+r%5)%2];
                    w.extend(f32_to_f16_rn(d).to_le_bytes());
                    for j in 0..32 {
                        let q = ((r%5*7+b*3+j)%17) as i8-8;
                        w.push(q as u8);
                        if r<5 { for row in 0..3 { refs[row][r] += x[row*k+b*32+j]*d*f32::from(q); } }
                    }
                }
            }
            let weights = buffered(&device,&w);
            for m in [0,1,2,17,64,130] { for n in [1,13,64,129,512] {
                let out = Buffer::new(&device,4*(m*n).max(1));
                assert_eq!(unsafe { quant::mkq8_gemm_nt(input.1 as _,weights.1 as _,out.1 as _,m as _,k as _,n as _,null_mut()) },0);
                if m != 0 {
                    let expected: Vec<_> = (0..m*n).map(|i|refs[(i/n)%3][(i%n)%5]).collect();
                    expect_floats(&out,&expected,1e-4,"Q8 dense");
                }
            }}
        }
    }

    #[test]
    fn parity_nvfp4_quant_get_row_matvec_matmul() {
        use makepad_ai_loader::quant::{dequantize_nvfp4,f8_e4m3_to_f32,f32_to_f16_rn};
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        for n in [64,256,4096] {
            let x: Vec<f32> = (0..n).map(|i| if i%16 == 0 { 6. } else { ((i*11%41) as f32-20.)/4. }).collect();
            for off in [0,4] {
                let mut data = vec![0;off];
                data.extend(floats(&x));
                let input = buffered(&device,&data);
                let out = Buffer::new(&device,n/64*36);
                for scale in [0.0,1.0,0.25] {
                    assert_eq!(unsafe { quant::quantize_nvfp4_f32((input.1+off as u64) as _,scale,out.1 as _,n as _,null_mut()) },0);
                    let effective = if scale == 0. {1.} else {scale};
                    let mut expected = Vec::new();
                    for block in x.chunks_exact(64) {
                        let mut packed = [0u8;36];
                        for (s,sub) in block.chunks_exact(16).enumerate() {
                            let m = sub.iter().fold(0f32,|m,v|m.max(v.abs()));
                            let e = encode_e4(m/6./effective);
                            packed[s] = e;
                            let d = f8_e4m3_to_f32(e)*effective;
                            for (i,&v) in sub.iter().enumerate() {
                                let value = if d == 0. {0.} else {v.abs()/d};
                                // RN chooses the even encoding on a midpoint.
                                packed[4+8*s+i%8] |= (encode_e2(value) | (u8::from(v<0.)<<3)) << ((i/8)*4);
                            }
                        }
                        expected.extend(packed);
                    }
                    assert_eq!(out.read(expected.len()),expected,"NVFP4 n={n} scale={scale} offset={off}");
                }
            }
        }

        // Repeat three distinct rows to exercise the four-output CTA, tail
        // handling, gathers, and both batched and single-row dispatch.
        let fill = |r:usize,b:usize| {
            let mut block = [0u8;36];
            for (i,v) in block.iter_mut().enumerate() {
                *v = if i<4 { [48,56,60,64][(i+b+r)%4] } else { (i*37+b*41+r*53) as u8 };
            }
            block
        };
        for cols in [64,4096] {
            let blocks = cols/64;
            let mut packed = Vec::new();
            let mut refs = Vec::new();
            for r in 0..7 {
                let mut values = Vec::new();
                for b in 0..blocks {
                    let w = fill(r,b);
                    packed.extend(w);
                    let mut v = [0.;64];
                    dequantize_nvfp4(&w,&mut v);
                    values.extend(v);
                }
                refs.push(values);
            }
            let weights = buffered(&device,&packed);
            let ids = [5u32,2,3,6,0,4,1];
            let idx = buffered(&device,&ids.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>());
            let out = Buffer::new(&device,4*cols);
            for host in [true,false] {
                let code = unsafe { if host { quant::nvfp4_get_row_f32(weights.1 as _,out.1 as _,cols as _,5,null_mut()) }
                    else { quant::nvfp4_get_row_f32_device_u32(weights.1 as _,out.1 as _,cols as _,idx.1 as _,null_mut()) } };
                assert_eq!(code,0);
                assert_eq!(out.read(cols*4),floats(&refs[5]));
            }
            let stride = cols+3;
            for rows in [1,7] {
                let mut expected = vec![-91.;rows*stride];
                let out = buffered(&device,&floats(&expected));
                assert_eq!(unsafe { quant::nvfp4_get_rows_f32_device_u32(weights.1 as _,idx.1 as _,out.1 as _,
                    cols as _,rows as _,stride as _,null_mut()) },0);
                for r in 0..rows { expected[r*stride..r*stride+cols].copy_from_slice(&refs[ids[r] as usize]); }
                assert_eq!(out.read(rows*stride*4),floats(&expected));
            }
        }

        let blocks = 3;
        let mut xq = Vec::new();
        let mut xf = Vec::new();
        let mut qrefs = [[0f32;3];19];
        let mut frefs = [[0f32;3];19];
        for m in 0..19 { for b in 0..blocks {
            let block = fill(m+5,b);
            xf.extend(block);
            let mut fv = [0.;64];
            dequantize_nvfp4(&block,&mut fv);
            let mut qv = [0.;64];
            for half in 0..2 {
                let d = [0.125,0.25][(m+half+b)%2];
                xq.extend(f32_to_f16_rn(d).to_le_bytes());
                xq.extend([0;2]);
                for j in 0..32 {
                    let q = ((m*5+b*7+j+half)%31) as i8-15;
                    xq.push(q as u8);
                    qv[half*32+j] = f32::from(q)*d;
                }
            }
            for r in 0..3 {
                let mut w = [0.;64];
                dequantize_nvfp4(&fill(r,b),&mut w);
                for i in 0..64 {
                    qrefs[m][r] += qv[i]*w[i];
                    frefs[m][r] += fv[i]*w[i]*0.5;
                }
            }
        }}
        let iq = buffered(&device,&xq);
        let fp = buffered(&device,&xf);
        for n in [17,1024,32768,32769] {
            let mut packed = Vec::new();
            for r in 0..n { for b in 0..blocks { packed.extend(fill(r%3,b)); } }
            let w = buffered(&device,&packed);
            for m in [1,5,19] {
                if m == 19 && n != 17 { continue }
                let out = Buffer::new(&device,m*n*4);
                for fp4 in [false,true] {
                    let status = unsafe { match (m,fp4) {
                        (1,false) => quant::nvfp4_q8_1_matvec(iq.1 as _,w.1 as _,out.1 as _,2*blocks as u32,n as _,null_mut()),
                        (1,true) => quant::nvfp4_nvfp4_matvec(fp.1 as _,w.1 as _,0.5,out.1 as _,blocks as _,n as _,null_mut()),
                        (_,false) => quant::nvfp4_q8_1_matmul(iq.1 as _,w.1 as _,out.1 as _,2*blocks as u32,n as _,m as _,null_mut()),
                        (_,true) => quant::nvfp4_nvfp4_matmul(fp.1 as _,w.1 as _,0.5,out.1 as _,blocks as _,n as _,m as _,null_mut()),
                    }};
                    assert_eq!(status,0);
                    let refs = if fp4 {&frefs} else {&qrefs};
                    let expected: Vec<_> = (0..m*n).map(|i|refs[i/n][(i%n)%3]).collect();
                    expect_floats(&out,&expected,1e-4,"NVFP4 product");
                }
            }
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn parity_cuda_graph_capture_and_launch_profile() {
        use makepad_ai_cuda as cuda;
        use makepad_ai_cuda::launch_profile as profile;
        struct Cleanup;
        impl Drop for Cleanup { fn drop(&mut self) { profile::clear(); } }
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        quant::preload_quant_kernels(0).unwrap();
        let stream = Stream::new();
        let x = buffered(&device,&floats(&[1.;64]));
        let mut wb = vec![1u8;68];
        wb[..2].copy_from_slice(&0x3c00u16.to_le_bytes());
        wb[34..36].copy_from_slice(&0x3800u16.to_le_bytes());
        let w = buffered(&device,&wb);
        let weight = buffered(&device,&[vec![56;4],vec![34;32]].concat());
        let activation = buffered(&device,&[vec![0,60,0,0],vec![1;32]].concat().repeat(2));
        let out = Buffer::new(&device,12);
        let bytes = Buffer::new(&device,64);
        let scale = Buffer::new(&device,4);
        let _cleanup = Cleanup;
        assert_eq!(profile::begin(2,stream.0),0);
        cuda::begin_stream_capture(stream.0,cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        unsafe {
            assert_eq!(profile::capture_start(),0);
            assert_eq!(quant::q8_0_gemv_f32(x.1 as _,w.1 as _,out.1 as _,1,32,1,1,stream.0),0);
            assert_eq!(quant::q8_0_gemv_swiglu_f32(x.1 as _,w.1 as _,(out.1+4) as _,32,1,stream.0),0);
            assert_eq!(quant::quant_scaled_f8_e4m3(x.1 as _,bytes.1 as _,scale.1 as _,64,0,stream.0),0);
            assert_eq!(quant::nvfp4_q8_1_matvec(activation.1 as _,weight.1 as _,(out.1+8) as _,2,1,stream.0),0);
            assert_eq!(profile::capture_stop(),0);
        }
        let graph = cuda::end_stream_capture(stream.0).unwrap().instantiate().unwrap();
        graph.launch(stream.0).unwrap();
        device.sync_stream(stream.0).unwrap();
        expect_floats(&out,&[32.,32.*(16./(1.+(-16f32).exp())),64.],1e-4,"graph replay");
        assert_eq!(bytes.read(64),vec![126;64]);
        assert_eq!(scale.read(4),(1f32/448.).to_le_bytes());
        let mut span = 0.;
        let mut count = 0;
        assert_eq!(profile::end(&mut span,&mut count),0);
        assert!(span.is_finite() && span >= 0.);
        assert_eq!(count,2);
        for (index,name) in ["q8.gemv","q8.gemv_swiglu"].into_iter().enumerate() {
            let timing = profile::read(index).unwrap();
            assert_eq!(timing.name.to_bytes(),name.as_bytes());
            assert_eq!((timing.rows,timing.cols),(1,32));
            assert!(timing.microseconds.is_finite() && timing.microseconds >= 0.);
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn dense_native_and_reference_projections() -> Result<(), String> {
        use makepad_ai_cuda::{gpu_download, gpu_graph_capture, gpu_graph_launch, gpu_linear_nt_cached,
            gpu_upload, gpu_weight_cache_evict_owner, native_mma_enabled, GpuLinearPart};
        use makepad_ai_loader::{quant::*, WeightOwner};

        let device = PtxDevice::primary(0)?;
        device.make_current()?;
        let (m,k) = (35usize,192usize);
        let x: Vec<_> = (0..m*k).map(|i| {
            if (i/16)%23 == 0 { 0.0 }
            else if i%16 == 0 { 7.0 }
            else { ((i*11+i/k*3)%77) as f32/8.0-4.75 }
        }).collect();
        let input = gpu_upload(&x,m,k)?;
        // An odd output stride, an unaligned second projection and a small
        // part that stays on the BF16 path even on a native-capable device.
        let widths = [17,38,6];
        let ldc: usize = widths.iter().sum();
        let bias: Vec<_> = (0..ldc).map(|i| i as f32/16.0).collect();
        for ty in [GGML_TYPE_F8_E4M3, GGML_TYPE_H3_NVFP4_PAIRS, GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE] {
            let raw = ty == GGML_TYPE_F8_E4M3;
            let awq = ty == GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE;
            let native = native_mma_enabled() && if raw { device.arch.supports_fp8_mma() } else { device.arch.supports_fp4_mma() };
            let plan = quant::NativeLinear::select(ty,m,k,ldc)?;
            assert_eq!(native, plan.is_some());
            assert!(quant::NativeLinear::select(ty,8,k,ldc)?.is_none());
            assert!(quant::NativeLinear::select(ty,m,k-16,ldc)?.is_none());
            let mut blobs = Vec::new();
            let mut want = bias.repeat(m);
            let mut offset = 0;
            for (p,n) in widths.into_iter().enumerate() {
                let mma = native && n >= 16;
                let mut act = x.clone();
                let mut weights = vec![0.0;n*k];
                if raw {
                    let codes: Vec<_> = (0..n*k).map(|i| [48,184,56,40,176][(i*7+i/k+p)%5]).collect();
                    for (dst,&v) in weights.iter_mut().zip(&codes) { *dst = f8_e4m3_to_f32(v); }
                    blobs.push(codes);
                    if mma {
                        for v in &mut act { *v = f8_e4m3_to_f32(encode_e4(*v*64.0))/64.0; }
                    }
                } else {
                    let scales: Vec<_> = (0..n*k/16).map(|i| [0,48,56,60,64,127,184][(i+i/(k/16)*3+p)%7]).collect();
                    let pairs: Vec<_> = (0..n*k/2).map(|i| (i*37+i/(k/2)*53+p) as u8).collect();
                    let scale2 = [0.5,1.5,2.0][p];
                    let pre: Vec<_> = (0..k).map(|i| [0.5,1.0,2.0][(i+p)%3]).collect();
                    let bytes: Vec<_> = pre.iter().flat_map(|&v| bf16(v).to_le_bytes()).collect();
                    blobs.push(h3_nvfp4_pairs_pack(n,k,scale2,&scales,&pairs,awq.then_some(&bytes)).unwrap());
                    for (r,row) in weights.chunks_mut(k).enumerate() {
                        dequantize_nvfp4_pairs_row(&pairs[r*k/2..(r+1)*k/2], &scales[r*k/16..(r+1)*k/16],
                            scale2, (awq && !mma).then_some(&pre), row);
                    }
                    if mma {
                        if awq { for (v,factor) in act.iter_mut().zip(pre.iter().cycle()) { *v *= factor; } }
                        let mut packed = vec![0u8;m*k/2+m*k/16];
                        for (b,group) in act.chunks_exact_mut(16).enumerate() {
                            let e = encode_e4(group.iter().fold(0f32,|a,v| a.max(v.abs()))/6.0);
                            packed[m*k/2+b] = e;
                            let d = e4m3_scale_to_f32(e);
                            for (i,v) in group.iter_mut().enumerate() {
                                let q = if d == 0.0 { 0 } else { encode_e2(*v/d) };
                                packed[b*8+i/2] |= q << (4*(i%2));
                                *v = E2M1_VALUES[q as usize]*d;
                            }
                        }
                        let plan = plan.as_ref().unwrap();
                        assert_eq!(plan.scratch_bytes(), packed.len());
                        let tmp = Buffer::new(&device,packed.len());
                        let src = buffered(&device,&floats(&x));
                        let w = buffered(&device,&blobs[p]);
                        let dst = Buffer::new(&device,m*ldc*4);
                        // SAFETY: the four allocations cover the exact spans selected above.
                        unsafe { plan.project(src.1 as _,w.1 as _,n,dst.1 as _,tmp.1 as _,true,null_mut())?; }
                        let got = tmp.read(packed.len());
                        assert_eq!(got.iter().zip(packed).position(|(a,b)| *a != b),None,"activation byte {ty}/{p}");
                    }
                }
                for (i,row) in act.chunks(k).enumerate() {
                    for (j,w) in weights.chunks(k).enumerate() {
                        want[i*ldc+offset+j] += row.iter().zip(w).map(|(a,b)| a*b).sum::<f32>();
                    }
                }
                offset += n;
            }
            let owner = WeightOwner::new("quant-projections");
            if !raw {
                let mut bad = blobs[0].clone();
                bad[12] ^= 1;
                let part = GpuLinearPart { n: widths[0], bt_ggml_type: ty, cache_key: "bad", bytes: &bad };
                assert!(gpu_linear_nt_cached(&input,&owner,&[part],&[]).err()
                    .is_some_and(|e| e.contains("invalid H3 NVFP4 header")));
            }
            let parts = [0,1,2].map(|i| GpuLinearPart { n: widths[i], bt_ggml_type: ty,
                cache_key: ["a","b","c"][i], bytes: &blobs[i] });
            let run = || gpu_linear_nt_cached(&input,&owner,&parts,&bias);
            let check = |got: Vec<f32>| {
                assert_eq!(got.len(),want.len());
                for (i,(&y,&v)) in got.iter().zip(&want).enumerate() {
                    assert!((y-v).abs() <= 2e-4, "{ty} native={native} index {i}: {y} vs {v}");
                }
            };
            check(gpu_download(&run()?)?);
            let (graph,out) = gpu_graph_capture(run)?;
            gpu_weight_cache_evict_owner(&owner)?;
            makepad_ai_cuda::gpu_runtime_trim()?;
            gpu_graph_launch(&graph)?;
            check(gpu_download(&out)?);
        }
        Ok(())
    }

    #[cfg(makepad_ai_cuda_kernels)]
    struct Stream(makepad_ai_cuda::cudaStream_t);

    #[cfg(makepad_ai_cuda_kernels)]
    impl Stream {
        fn new() -> Self {
            Self(makepad_ai_cuda::create_non_blocking_stream().unwrap())
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    impl Drop for Stream {
        fn drop(&mut self) { makepad_ai_cuda::destroy_stream(self.0).unwrap(); }
    }

    #[test]
    fn parity_nvfp4_mmq_stream_k_and_fixup_all_tiles() {
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        quant::preload_quant_kernels(0).unwrap();
        let mut tmp_len = 0;
        assert_eq!(unsafe { quant::nvfp4_q8_1_mmq_fixup_f32_len(&mut tmp_len) }, 0);
        assert_eq!(tmp_len, device.sm_count * 128 * 128);
        let tmp = Buffer::new(&device, tmp_len as usize * 4 + 4);
        for (case, rows) in [1, 7, 8, 15, 16, 23, 24, 31, 32, 39, 40, 47, 48, 63, 64,
                              79, 80, 95, 96, 111, 112, 127, 128, 257, 8, 64, 128].into_iter().enumerate() {
            // The last two cases split full aligned tiles across several CTAs.
            // Their work exceeds four blocks per CTA, selecting the unrolled fixup.
            let k = if case >= 25 { 4096 } else { [512usize, 128, 1024][case % 3] };
            let outputs = if case >= 25 { 128 * (device.sm_count as usize).div_ceil(8) }
                else if case == 24 { 128 * device.sm_count as usize }
                else if case % 2 == 0 { 129 } else { 128 };
            let padded = rows + 2;
            // Each 32-element activation group has exactly known quantized bytes.
            let x = |row: usize, col: usize| {
                if col % 32 == 0 { 127i32 } else { ((row % 3 + col * 5) % 39) as i32 - 19 }
            };
            let input: Vec<u8> = (0..rows).flat_map(|r| (0..k).flat_map(move |c| (x(r,c) as f32).to_le_bytes())).collect();
            let src = Buffer::new(&device, input.len());
            src.upload(&input);
            let offset = if case == 3 || case == 8 {4usize} else {0};
            let q = Buffer::new(&device, padded*k/128*144+offset);
            let input_address = q.1+offset as u64;
            device.memset_u8(q.1, 165, padded*k/128*144, null_mut()).unwrap();
            assert_eq!(unsafe { quant::quantize_q8_1_mmq_f32_padded(src.1 as _, q.1 as _, k as _,
                        rows as _, padded as _, null_mut()) }, 0);
            let packed = q.read(padded*k/128*144);
            for (idx, block) in packed.chunks_exact(144).enumerate() {
                let row = idx % padded;
                let col = idx / padded * 128;
                let d: f32 = if row < rows { 1.0 } else { 0.0 };
                for scale in block[..16].chunks_exact(4) { assert_eq!(scale, d.to_le_bytes()); }
                for (i, &v) in block[16..].iter().enumerate() {
                    assert_eq!(v as i8 as i32, if row < rows { x(row, col+i) } else { 0 });
                }
            }
            // The product takes tightly interleaved rows. Only the padded encoder
            // above uses the longer column stride.
            assert_eq!(unsafe { quant::quantize_q8_1_mmq_f32(src.1 as _, input_address as _, k as _, rows as _, null_mut()) }, 0);
            let code = |r: usize, i: usize| ((i * 3 + i / 16 + r % 2 * 5) % 16) as u8;
            let scale = |r: usize, i: usize| 1u8 << ((r % 2 + i / 16) % 3);
            let mut weights = Vec::with_capacity(outputs * k / 64 * 36);
            for r in 0..outputs {
                for b in 0..k/64 {
                    for sub in 0..4 {
                        weights.push(56 + 8 * scale(r, b*64+sub*16).trailing_zeros() as u8);
                    }
                    for sub in 0..4 {
                        for t in 0..8 {
                            let i = b*64 + sub*16+t;
                            weights.push(code(r,i) | code(r,i+8)<<4);
                        }
                    }
                }
            }
            let w = Buffer::new(&device, weights.len());
            w.upload(&weights);
            let out = Buffer::new(&device, rows*outputs*4+offset);
            device.memset_u8(out.1, 255, rows*outputs*4, null_mut()).unwrap();
            quant::preload_nvfp4_mmq(0, rows as _, outputs as _).unwrap();
            assert_eq!(unsafe { quant::nvfp4_q8_1_mmq_matmul(input_address as _, w.1 as _, (out.1+offset as u64) as _, (tmp.1+offset as u64) as _,
                    tmp_len, k as _, outputs as _, rows as _, null_mut()) }, 0);
            // The ordinary Q8_1 product uses one FP16 scale per 32
            // activations and stores blocks in row-major order.
            let mut direct_input = Vec::with_capacity(rows*k/32*36);
            for row in 0..rows {
                for b in 0..k/32 {
                    direct_input.extend(0x3c00u16.to_le_bytes());
                    let sum: i32 = (0..32).map(|j| x(row,b*32+j)).sum();
                    direct_input.extend(makepad_ai_loader::quant::f32_to_f16_rn(sum as f32).to_le_bytes());
                    direct_input.extend((0..32).map(|j| x(row,b*32+j) as u8));
                }
            }
            let direct_input = buffered(&device,&direct_input);
            let direct_output = Buffer::new(&device,rows*outputs*4);
            assert_eq!(unsafe { quant::nvfp4_q8_1_matmul(direct_input.1 as _,w.1 as _,direct_output.1 as _,
                (k/32) as _,outputs as _,rows as _,null_mut()) },0);
            let direct = direct_output.read(rows*outputs*4);
            let mut expected = [[0f32; 2]; 3];
            for (r, sums) in expected.iter_mut().enumerate() {
                for (c, sum) in sums.iter_mut().enumerate() {
                    for i in 0..k {
                        let nibble = code(c,i);
                        let m = [0.0,0.5,1.0,1.5,2.0,3.0,4.0,6.0][usize::from(nibble & 7)];
                        let w = if nibble >= 8 { -m } else { m };
                        *sum += x(r,i) as f32 * w * f32::from(scale(c,i));
                    }
                }
            }
            for (i, bytes) in out.read(rows*outputs*4+offset)[offset..].chunks_exact(4).enumerate() {
                let want = expected[(i / outputs) % 3][(i % outputs) % 2];
                let other = f32::from_le_bytes(direct[i*4..i*4+4].try_into().unwrap());
                assert!((f32::from_le_bytes(bytes.try_into().unwrap())-other).abs() <= 1e-4,
                        "MMQ vs Q8_1 matmul, {rows}x{k}x{outputs} index {i}");
                assert_eq!(f32::from_le_bytes(bytes.try_into().unwrap()), want, "{rows}x{k}x{outputs} index {i}");
            }
        }
    }
}

#[test]
fn emit_all_quant_kernels_clean_ptx_sm89_and_sm120() {
    let mut library = Library::new(QUANT_SPLASH_SOURCES).unwrap();
    assert_eq!(library.names().len(), 59);
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for name in library.names() {
            if matches!(name.as_str(), "linear_h3" | "linear_ggml_fp4") && !arch.supports_fp4_mma() {
                assert!(library.compile(&name, arch).is_err());
                continue;
            }
            let variants: &[&[(&str, u32)]] = if name.starts_with("nvfp4_mmq_fixup_") {
                &[&[], &[("need_check", 1)]]
            } else if name.starts_with("nvfp4_mmq_") {
                &[&[], &[("need_check", 1)], &[("check_y", 1)], &[("need_check", 1), ("check_y", 1)]]
            } else if name.starts_with("scaled_f8_") && name != "scaled_f8_scale" {
                &[&[], &[("bf16", 1)]]
            } else if matches!(name.as_str(), "nvfp4_q8_1_matvec" | "nvfp4_nvfp4_matvec_r1") {
                &[&[], &[("batched", 1)]]
            } else { &[&[]] };
            for &constants in variants {
                let kernel = library.compile_constants(&name, arch, constants).unwrap();
                let ptx = kernel.code.as_text().unwrap();
                assert!(!ptx.contains(".local "), "{name} {arch:?} uses local memory");
                if matches!(name.as_str(), "linear_h3" | "linear_ggml_fp4") {
                    assert!(ptx.contains("m16n8k64") && ptx.contains(".f32.ue4m3"), "{name}");
                }
                if name == "linear_fp8" {
                    assert!(ptx.contains("m16n8k32.row.col.f32.e4m3.e4m3.f32"));
                }
                if name.starts_with("q8_0_gemv_") && name.ends_with("_swiglu") {
                    for op in ["cp.async.cg.shared.global", "cp.async.commit_group;", "cp.async.wait_all;"] {
                        assert!(ptx.contains(op), "{name} {arch:?} missing {op}");
                    }
                }
                if name == "nvfp4_nvfp4_matvec_r4" || name == "nvfp4_q8_1_matvec" {
                    assert!(ptx.contains("prmt.b32") && ptx.contains("dp4a.s32.s32"), "{name} packed dot");
                    assert_eq!(ptx.matches("bar.sync 0;").count(), 1, "{name} CTA reductions");
                }
                if name == "quantize_nvfp4_f32" { assert!(!ptx.contains("bar.sync"), "{name} uses shared staging"); }
                if name == "quant_bf16_q8_0" {
                    assert!(ptx.contains("mul.rn.f32") && ptx.contains("div.rn.f32"), "{arch:?} Q8 rounding");
                }
                if arch == PtxArch::Sm120 && (name == "dequant_f8_e4m3_bf16" || name == "dequant_nvfp4_pairs_bf16") {
                    assert!(ptx.contains("cvt.rn.f16x2.e4m3x2"), "{name} scale decode");
                    if name == "dequant_nvfp4_pairs_bf16" { assert!(ptx.contains("cvt.rn.f16x2.e2m1x2")); }
                }
                if name == "quantize_q8_1_mmq" {
                    assert!(ptx.contains("div.rn.f32"), "{name} {arch:?} scale division");
                } else if let Some(width) = name.strip_prefix("nvfp4_mmq_").and_then(|s| s.parse::<u32>().ok()) {
                    let shared = 43_008 + (width * 36).next_multiple_of(256) * 4;
                    assert_eq!(kernel.layout.shared_bytes, shared, "{name} {arch:?}");
                    assert_eq!(kernel.layout.dynamic_shared_bytes, if shared > 49_152 { shared } else { 0 });
                    for op in [
                        "ldmatrix.sync.aligned.m8n8.x2.shared.b16",
                        "ldmatrix.sync.aligned.m8n8.x1.shared.b16",
                        "mma.sync.aligned.m16n8k16.row.col.s32.s8.s8.s32",
                        "cp.async.cg.shared.global",
                        "cp.async.commit_group;",
                        "cp.async.wait_all;",
                        ".minnctapersm 1",
                    ] {
                        assert!(ptx.contains(op), "{name} {arch:?} missing {op}");
                    }
                    for (line, op) in ptx.lines().enumerate() {
                        if op.contains("and.b64") && op.ends_with(", 15;") {
                            let context = ptx.lines().skip(line.saturating_sub(2)).take(20).collect::<Vec<_>>();
                            panic!("{name} {arch:?} runtime alignment check\n{}", context.join("\n"));
                        }
                    }
                    if shared > 49_152 {
                        assert!(ptx.contains(".extern .shared .align 16 .b8 _mp_dyn_smem[]"), "{name}");
                    }
                }
            }
        }
    }
}
