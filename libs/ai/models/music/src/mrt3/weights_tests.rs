//! Tests of `weights.rs`: the JAX safetensors loader, its fail-closed checks and the
//! resident linear conversions.

use super::*;
use crate::mrt3::depthformer::{depthformer_step_traced, DepthformerState};
use crate::mrt3::spectrostream::{decoder_stages, encoder_stages};
use crate::mrt3::{Mrt3Control, Mrt3ExecMode};

struct TestTensor {
    name: String,
    dtype: &'static str,
    shape: Vec<usize>,
    bytes: Vec<u8>,
    offsets: Option<(u64, u64)>,
}

fn f32_tensor(name: &str, shape: &[usize], data: &[f32]) -> TestTensor {
    TestTensor { name: name.into(), dtype: "F32", shape: shape.to_vec(), bytes: data.iter().flat_map(|v| v.to_le_bytes()).collect(), offsets: None }
}

fn write_safetensors(path: &Path, tensors: &[TestTensor]) {
    let (mut header, mut payload) = (String::from("{"), Vec::new());
    for (i, t) in tensors.iter().enumerate() {
        let start = payload.len() as u64;
        let (a, b) = t.offsets.unwrap_or((start, start + t.bytes.len() as u64));
        let sep = if i > 0 { "," } else { "" };
        header += &format!("{sep}\"{}\":{{\"dtype\":\"{}\",\"shape\":{:?},\"data_offsets\":[{a},{b}]}}", t.name, t.dtype, t.shape);
        payload.extend_from_slice(&t.bytes);
    }
    header.push('}');
    let mut file = (header.len() as u64).to_le_bytes().to_vec();
    file.extend_from_slice(header.as_bytes());
    file.extend_from_slice(&payload);
    std::fs::write(path, file).unwrap();
}

fn as_tensors(raw: &[RawTensor]) -> Vec<TestTensor> {
    raw.iter().map(|t| f32_tensor(&t.name, &t.shape, &t.data)).collect()
}

/// Stacks every `x_layers_{i}` tensor into a scanned `x_layers` tensor (axis 0 = layer).
fn scanned(raw: &[RawTensor]) -> Vec<TestTensor> {
    let mut out: Vec<(String, Vec<usize>, Vec<f32>)> = Vec::new();
    for t in raw {
        let Some(pos) = t.name.find("/x_layers_") else {
            out.push((t.name.clone(), t.shape.clone(), t.data.clone()));
            continue;
        };
        let tail = &t.name[pos + "/x_layers_".len()..];
        let slash = tail.find('/').unwrap();
        let name = format!("{}/x_layers{}", &t.name[..pos], &tail[slash..]);
        match out.iter_mut().find(|(n, _, _)| *n == name) {
            Some((_, shape, data)) => {
                shape[0] += 1;
                data.extend_from_slice(&t.data);
            }
            None => out.push((name, [&[1usize][..], &t.shape].concat(), t.data.clone())),
        }
    }
    out.iter().map(|(n, s, d)| f32_tensor(n, s, d)).collect()
}

fn step_trace(w: &Mrt3Weights) -> (Vec<[u16; 12]>, Vec<Vec<f32>>) {
    let mut st = DepthformerState::new(&w.config, 3);
    let mut trace = Vec::new();
    let toks = (0..3)
        .map(|t| {
            let input = [t as i32 - 1; 8];
            depthformer_step_traced(w, &mut st, &input, &[2; 12], &Mrt3Control::default(), &[0; 12], Mrt3ExecMode::CpuOnly, Some(&mut trace)).unwrap()
        })
        .collect();
    (toks, trace)
}

fn convs(w: &Mrt3Weights) -> Vec<Conv2dWeights> {
    let (e, d) = (&w.spectro_enc, &w.spectro_dec);
    let mut v = vec![&e.base_conv_first, &e.bottleneck.conv_3x3, &e.bottleneck.conv_a, &e.out_last, &e.out_b1, &e.out_b2];
    v.extend([&d.in_first, &d.in_b1, &d.in_b2, &d.in_res_a, &d.in_res_b, &d.base_conv_last]);
    for s in &e.stages {
        v.extend([&s.conv_3x3, &s.conv_a].into_iter().chain(&s.shortcut));
    }
    for s in &d.stages {
        v.extend([&s.conv_t, &s.conv_3x3].into_iter().chain(&s.shortcut));
    }
    v.into_iter().map(|c| (**c).clone()).collect()
}

/// A safetensors file from a literal header and `payload` zero bytes.
fn raw_safetensors(path: &Path, header_len: u64, header: &str, payload: usize) {
    let mut file = header_len.to_le_bytes().to_vec();
    file.extend_from_slice(header.as_bytes());
    file.resize(file.len() + payload, 0);
    std::fs::write(path, file).unwrap();
}

/// Every grouped (stereo) conv the builder reads, by the upstream key map.
fn grouped_conv_names(cfg: &Mrt3Config) -> Vec<String> {
    let (e, d) = ("params/encoder", "params/soundstream/decoder");
    let mut v = vec![format!("{e}/base_conv_first/conv"), format!("{d}/output_layer/base_conv_last/conv")];
    for (i, s) in encoder_stages(cfg).iter().enumerate().filter(|(_, s)| s.groups > 1) {
        v.push(format!("{e}/encoder_{i}/conv2d_3x3/conv"));
        v.push(format!("{e}/encoder_{i}/conv2d_{}x{}_a/conv", s.kernel.0, s.kernel.1));
        v.extend((s.c_in != s.c_out).then(|| format!("{e}/encoder_{i}/shortcut_layer/conv1x1/conv")));
    }
    for (k, s) in decoder_stages(cfg).iter().enumerate().filter(|(_, s)| s.groups > 1) {
        v.push(format!("{d}/decoder_{k}/conv2dtranspose_{}x{}/conv", s.kernel.0, s.kernel.1));
        v.push(format!("{d}/decoder_{k}/conv2d_3x3/conv"));
        v.extend((s.c_in != s.c_out).then(|| format!("{d}/decoder_{k}/shortcut_layer/conv1x1/conv")));
    }
    v
}

/// The shared stereo bank's value at `[t, f, ci, co]`: exact binary fractions of both signs, and
/// no symmetry under the transpose flip.
fn bank(t: usize, f: usize, ci: usize, co: usize) -> f32 {
    ((t * 31 + f * 17 + ci * 7 + co * 3) % 23) as f32 / 16.0 - 0.6875
}

fn shared_bias(co: usize) -> f32 {
    co as f32 * 0.25 - 0.5
}

/// The synthetic tensors with every grouped conv rewritten into the shared layout: kernel
/// `[k_t, k_f, c_in_g, c_out_g]` from `bank`, bias `[c_out_g]` from `shared_bias`.
fn shared_layout(raw: &[RawTensor], names: &[String], groups: usize) -> Vec<TestTensor> {
    raw.iter()
        .map(|t| {
            let Some((_, field)) = t.name.rsplit_once('/').filter(|(conv, _)| names.iter().any(|n| n == conv)) else {
                return f32_tensor(&t.name, &t.shape, &t.data);
            };
            match (field, &t.shape[..]) {
                ("kernel", &[kt, kf, cin_g, c_out]) => {
                    let cout_g = c_out / groups;
                    let data: Vec<f32> = (0..kt * kf * cin_g * cout_g)
                        .map(|i| bank(i / (kf * cin_g * cout_g), (i / (cin_g * cout_g)) % kf, (i / cout_g) % cin_g, i % cout_g))
                        .collect();
                    f32_tensor(&t.name, &[kt, kf, cin_g, cout_g], &data)
                }
                ("bias", &[c_out]) => f32_tensor(&t.name, &[c_out / groups], &(0..c_out / groups).map(shared_bias).collect::<Vec<_>>()),
                other => panic!("unexpected grouped conv tensor {}: {other:?}", t.name),
            }
        })
        .collect()
}

#[test]
fn shared_stereo_conv_banks_load_symmetric_with_one_flip() {
    let cfg = Mrt3Config::tiny_test();
    let (_, ck, en) = Mrt3Weights::synthetic_with_tensors(&cfg, Mrt3WeightPrecision::F32, 5).unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    let dir = std::env::temp_dir().join(format!("mrt3_shared_conv_test_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (ck_path, en_path) = (dir.join("ckpt.safetensors"), dir.join("encoder.safetensors"));
    let names = grouped_conv_names(&cfg);
    let groups = cfg.channel_splits;
    assert!(groups > 1 && names.len() > 4, "the tiny config has stereo groups");
    write_safetensors(&ck_path, &shared_layout(&ck, &names, groups));
    write_safetensors(&en_path, &shared_layout(&en, &names, groups));
    let w = Mrt3Weights::load_safetensors_with_config(&cfg, &ck_path, &en_path, Mrt3WeightPrecision::F32, &mut |_, _| {}).unwrap();

    // Every grouped conv: the same bank and bias in each group.
    let grouped: Vec<Conv2dWeights> = convs(&w).into_iter().filter(|c| c.groups > 1).collect();
    assert_eq!(grouped.len(), names.len(), "every grouped conv read the shared layout");
    for c in &grouped {
        let (k, b) = (c.kernel.len() / c.groups, c.c_out / c.groups);
        assert!(c.kernel.chunks(k).all(|g| g == &c.kernel[..k]), "kernel groups identical ({}x{} {}->{})", c.k_t, c.k_f, c.c_in, c.c_out);
        assert!(c.bias.chunks(b).all(|g| g == &c.bias[..b]), "bias groups identical");
    }
    // A forward conv, `[c_out, k_t, k_f, c_in_g]`, value for value.
    let fwd = &w.spectro_enc.stages[0].conv_a;
    let (cin_g, cout_g) = (fwd.cin_g(), fwd.cout_g());
    for (g, co, t, f, ci) in (0..fwd.kernel.len()).map(|i| {
        (i / (cout_g * fwd.k_t * fwd.k_f * cin_g), (i / (fwd.k_t * fwd.k_f * cin_g)) % cout_g, (i / (fwd.k_f * cin_g)) % fwd.k_t, (i / cin_g) % fwd.k_f, i % cin_g)
    }) {
        assert_eq!(fwd.kernel[(((g * cout_g + co) * fwd.k_t + t) * fwd.k_f + f) * cin_g + ci], bank(t, f, ci, co), "conv g{g} co{co} t{t} f{f} ci{ci}");
        assert_eq!(fwd.bias[g * cout_g + co], shared_bias(co), "conv bias g{g} co{co}");
    }
    // A transpose conv, `[c_in, k_t, k_f, c_out_g]`, flipped `[::-1, ::-1]` exactly once per group.
    let ct = &w.spectro_dec.stages.iter().find(|s| s.conv_t.groups > 1).unwrap().conv_t;
    let (cin_g, cout_g, kt, kf) = (ct.cin_g(), ct.cout_g(), ct.k_t, ct.k_f);
    assert!(kt > 1 && kf > 1, "the flip is visible");
    for (g, ci, t, f, co) in (0..ct.kernel.len()).map(|i| (i / (cin_g * kt * kf * cout_g), (i / (kt * kf * cout_g)) % cin_g, (i / (kf * cout_g)) % kt, (i / cout_g) % kf, i % cout_g)) {
        let ours = ct.kernel[(((g * cin_g + ci) * kt + t) * kf + f) * cout_g + co];
        assert_eq!(ours, bank(kt - 1 - t, kf - 1 - f, ci, co), "transpose g{g} ci{ci} t{t} f{f} co{co}");
    }
    assert_eq!(ct.bias, (0..ct.groups).flat_map(|_| (0..cout_g).map(shared_bias)).collect::<Vec<_>>(), "transpose bias");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn linear_weights_narrow_in_place_and_refuse_overflow() {
    let owner = Arc::new(WeightOwner::new("mrt3-test"));
    let (rows, cols) = (3, 64);
    let values: Vec<f32> = (0..rows * cols).map(|i| ((i * 37) % 101) as f32 / 8.0 - 6.0).collect();
    // Row by row equals the whole-matrix encode, and a transposed source writes the same weight.
    let mut whole = vec![0u8; rows * cols / QK * Q8_0_BLOCK_BYTES];
    quant_encode::encode(TensorType::Q8_0, &values, &mut whole).unwrap();
    let jax: Vec<f32> = (0..rows * cols).map(|i| values[(i % rows) * cols + i / rows]).collect();
    for (precision, expect) in [(Mrt3WeightPrecision::Q8_0, whole), (Mrt3WeightPrecision::Bf16, values.iter().flat_map(|v| f32_to_bf16(*v).to_le_bytes()).collect())] {
        let rowwise = Mrt3LinearWeight::from_rows(&owner, "w", (rows, cols), &values, None, precision).unwrap();
        let transposed = Mrt3LinearWeight::from_fn(&owner, "t", (rows, cols), |r, c| jax[c * rows + r], None, precision).unwrap();
        for w in [rowwise, transposed] {
            match (&w.data, precision) {
                (Mrt3LinearData::Q8_0(b), Mrt3WeightPrecision::Q8_0) | (Mrt3LinearData::Bf16(b), Mrt3WeightPrecision::Bf16) => assert_eq!(b, &expect, "{precision:?} bytes"),
                _ => panic!("{precision:?} storage"),
            }
        }
    }
    let f32w = Mrt3LinearWeight::from_rows(&owner, "f", (rows, cols), &values, None, Mrt3WeightPrecision::F32).unwrap();
    let mut row = vec![0.0f32; cols];
    f32w.dequant_row(2, &mut row);
    assert_eq!(row, values[2 * cols..], "F32 rows land in place");
    // A finite source that narrows past the format's range is refused, not stored as inf.
    let mut big = vec![0.5f32; cols];
    big[1] = f32::MAX;
    let err = Mrt3LinearWeight::from_rows(&owner, "b", (1, cols), &big, None, Mrt3WeightPrecision::Bf16).err().unwrap().to_string();
    assert!(err.contains("(0, 1) is not finite in BF16"), "BF16 overflow: {err}");
    big[1] = 1e10;
    let err = Mrt3LinearWeight::from_rows(&owner, "q", (1, cols), &big, None, Mrt3WeightPrecision::Q8_0).err().unwrap().to_string();
    assert!(err.contains("f16 scale range"), "Q8_0 scale overflow: {err}");
    assert!(Mrt3LinearWeight::from_rows(&owner, "s", (2, cols), &values, None, Mrt3WeightPrecision::F32).is_err(), "shape mismatch refused");
}

fn load_err(dir: &Path, cfg: &Mrt3Config, ckpt: &[TestTensor], enc: &Path) -> String {
    let path = dir.join("broken.safetensors");
    write_safetensors(&path, ckpt);
    match Mrt3Weights::load_safetensors_with_config(cfg, &path, enc, Mrt3WeightPrecision::F32, &mut |_, _| {}) {
        Ok(_) => panic!("broken checkpoint loaded"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn jax_safetensors_loader_roundtrip_and_fail_closed() {
    let cfg = Mrt3Config { enc_layers: 2, temp_layers: 2, depth_layers: 2, ..Mrt3Config::tiny_test() };
    let (synth, ck, en) = Mrt3Weights::synthetic_with_tensors(&cfg, Mrt3WeightPrecision::F32, 77).unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    let dir = std::env::temp_dir().join(format!("mrt3_weights_test_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (ck_path, en_path, scan_path) = (dir.join("ckpt.safetensors"), dir.join("encoder.safetensors"), dir.join("scanned.safetensors"));
    write_safetensors(&ck_path, &as_tensors(&ck));
    write_safetensors(&en_path, &as_tensors(&en));
    write_safetensors(&scan_path, &scanned(&ck));

    let mut last = 0.0;
    let loaded = Mrt3Weights::load_safetensors_with_config(&cfg, &ck_path, &en_path, Mrt3WeightPrecision::F32, &mut |_, f| {
        assert!(f >= last, "progress is monotonic");
        last = f;
    })
    .unwrap();
    assert!((last - 1.0).abs() < 1e-9, "progress reaches 1.0 ({last})");
    let find = |n: &str| ck.iter().find(|t| t.name == n).unwrap();
    // Dense [in, out] -> [out, in].
    let q_raw = find("params/depthformer/encoder/body/transformer/x_layers_1/self_attention/attention/query_projection/kernel");
    let (din, dout) = (q_raw.shape[0], q_raw.shape[1]);
    let mut row = vec![0.0f32; din];
    for o in 0..dout {
        loaded.depthformer.encoder_layers[1].self_attn.q.dequant_row(o, &mut row);
        assert!((0..din).all(|i| row[i] == q_raw.data[i * dout + o]), "dense transpose row {o}");
    }
    // ConvTranspose [::-1, ::-1] flip of a grouped kernel in Flax layout [k_t, k_f, c_in_g, 2 * c_out_g].
    let t_raw = find("params/soundstream/decoder/decoder_1/conv2dtranspose_4x4/conv/kernel");
    let ct = &loaded.spectro_dec.stages[1].conv_t;
    let (cin_g, cout_g, c_out) = (ct.cin_g(), ct.cout_g(), ct.c_out);
    assert_eq!(t_raw.shape, vec![4, 4, cin_g, c_out]);
    for (g, dt, df, ci, co) in (0..2 * 16 * cin_g * cout_g).map(|i| (i / (16 * cin_g * cout_g), (i / (4 * cin_g * cout_g)) % 4, (i / (cin_g * cout_g)) % 4, (i / cout_g) % cin_g, i % cout_g)) {
        let ours = ct.kernel[(((g * cin_g + ci) * 4 + dt) * 4 + df) * cout_g + co];
        let jax = t_raw.data[(((3 - dt) * 4 + (3 - df)) * cin_g + ci) * c_out + g * cout_g + co];
        assert_eq!(ours, jax, "flip at g{g} dt{dt} df{df} ci{ci} co{co}");
    }
    // 12 pre-sliced to_logits rows, every conv, every table and the whole step match.
    let mut a = vec![0.0f32; cfg.depth_d_model];
    let mut b = a.clone();
    for q in 0..12 {
        for r in 0..cfg.codec_codebook {
            loaded.depthformer.to_logits_slices[q].dequant_row(r, &mut a);
            synth.depthformer.to_logits_slices[q].dequant_row(r, &mut b);
            assert_eq!(a, b, "to_logits slice {q} row {r}");
        }
    }
    assert!(convs(&loaded) == convs(&synth), "SpectroStream convs round-trip");
    assert!(loaded.rvq.codebooks == synth.rvq.codebooks && loaded.mulan_embedding == synth.mulan_embedding, "tables round-trip");
    let reference = step_trace(&synth);
    assert_eq!(step_trace(&loaded), reference, "per-layer checkpoint steps identically");
    let scan = Mrt3Weights::load_safetensors_with_config(&cfg, &scan_path, &en_path, Mrt3WeightPrecision::F32, &mut |_, _| {}).unwrap();
    assert_eq!(step_trace(&scan), reference, "scanned axis-0 checkpoint steps identically");
    // Upstream sequence_layers output_projection/kernel layout `[d, heads, dh]` (einsum `btnh,dnh->btd`)
    // is already `[out = d, in = heads * dh]` row-major and must NOT transpose on load (both per-layer and scanned).
    let seq_layers_synth: Vec<_> = ck
        .iter()
        .map(|t| {
            let mut copy = t.clone();
            if !copy.name.ends_with("/output_projection/kernel") {
                return copy;
            }
            let (hd, d) = (copy.shape[0], copy.shape[1]);
            let (heads, dh) = if copy.name.contains("/depth_body/") {
                (cfg.depth_num_heads, cfg.depth_d_head)
            } else {
                (cfg.num_heads, cfg.d_head)
            };
            assert_eq!(hd, heads * dh);
            // Convert synthetic `[in=hd, out=d]` into `[out=d, heads, dh]` so loading without transpose matches `synth`.
            let mut dnh = vec![0.0f32; d * hd];
            for o in 0..d {
                for i in 0..hd {
                    dnh[o * hd + i] = copy.data[i * d + o];
                }
            }
            copy.shape = vec![d, heads, dh];
            copy.data = dnh;
            copy
        })
        .collect();
    let seq_path = dir.join("seq_layers.safetensors");
    write_safetensors(&seq_path, &as_tensors(&seq_layers_synth));
    let seq_loaded = Mrt3Weights::load_safetensors_with_config(&cfg, &seq_path, &en_path, Mrt3WeightPrecision::F32, &mut |_, _| {}).unwrap();
    assert_eq!(step_trace(&seq_loaded), reference, "[d, heads, dh] output_projection loads row-major without transpose");
    let seq_scan_path = dir.join("seq_layers_scanned.safetensors");
    write_safetensors(&seq_scan_path, &scanned(&seq_layers_synth));
    let seq_scan_loaded = Mrt3Weights::load_safetensors_with_config(&cfg, &seq_scan_path, &en_path, Mrt3WeightPrecision::F32, &mut |_, _| {}).unwrap();
    assert_eq!(step_trace(&seq_scan_loaded), reference, "scanned [n, d, heads, dh] output_projection loads row-major without transpose");

    // Fail closed on the whole model: a missing key, a wrong shape.
    let drop_name = "params/depthformer/decoder/depth_body/final_ln/bias";
    let missing: Vec<TestTensor> = as_tensors(&ck).into_iter().filter(|t| t.name != drop_name).collect();
    let err = load_err(&dir, &cfg, &missing, &en_path);
    assert!(err.contains("missing tensor") && err.contains(drop_name), "missing key: {err}");
    let mut reshaped = as_tensors(&ck);
    let t = reshaped.iter_mut().find(|t| t.name == "params/depthformer/decoder/depth_body/final_ln/scale").unwrap();
    t.shape = vec![cfg.depth_d_model / 2, 2];
    let err = load_err(&dir, &cfg, &reshaped, &en_path);
    assert!(err.contains("has shape [16, 2]"), "wrong shape: {err}");

    // Fail closed per tensor: dtype, byte span, file bounds, finiteness; BF16 decodes.
    let one = dir.join("one.safetensors");
    let read = |t: TestTensor, shape: &[usize]| {
        write_safetensors(&one, &[t]);
        CheckedSafetensors::open(&one).and_then(|st| st.read_f32("w", shape))
    };
    for dtype in ["F16", "I32"] {
        let err = read(TestTensor { dtype, ..f32_tensor("w", &[2], &[1.0, 2.0]) }, &[2]).unwrap_err().to_string();
        assert!(err.contains("unsupported dtype"), "{dtype}: {err}");
    }
    let bf: Vec<u8> = [1.0f32, -2.5, 3.140625].iter().flat_map(|v| ((v.to_bits() >> 16) as u16).to_le_bytes()).collect();
    let got = read(TestTensor { name: "w".into(), dtype: "BF16", shape: vec![3], bytes: bf, offsets: None }, &[3]).unwrap();
    assert_eq!(got, vec![1.0, -2.5, 3.140625], "BF16 decode");
    let err = read(TestTensor { offsets: Some((0, 12)), ..f32_tensor("w", &[4], &[1.0, 2.0, 3.0]) }, &[4]).unwrap_err().to_string();
    assert!(err.contains("spans 12 bytes, expected 16"), "byte span: {err}");
    let err = read(TestTensor { offsets: Some((0, 16)), ..f32_tensor("w", &[4], &[1.0, 2.0]) }, &[4]).unwrap_err().to_string();
    assert!(err.contains("ends past the end"), "past file_len: {err}");
    let err = read(f32_tensor("w", &[2], &[1.0, f32::NAN]), &[2]).unwrap_err().to_string();
    assert!(err.contains("non-finite"), "non-finite: {err}");
    let err = read(f32_tensor("w", &[2], &[1.0, 2.0]), &[3]).unwrap_err().to_string();
    assert!(err.contains("has shape [2], expected [3]"), "exact shape: {err}");

    // Fail closed on the header: past the file's end, a name twice, shared bytes, inexact integers.
    let open_err = |header_len: Option<u64>, header: &str, payload: usize| {
        raw_safetensors(&one, header_len.unwrap_or(header.len() as u64), header, payload);
        CheckedSafetensors::open(&one).err().map(|e| e.to_string()).unwrap_or_default()
    };
    let w = |name: &str, a: &str, b: &str| format!("\"{name}\":{{\"dtype\":\"F32\",\"shape\":[2],\"data_offsets\":[{a},{b}]}}");
    let err = open_err(Some(1 << 20), "{}", 0);
    assert!(err.contains("runs past the end"), "header past EOF: {err}");
    let err = open_err(None, &format!("{{{},{}}}", w("w", "0", "8"), w("w", "8", "16")), 16);
    assert!(err.contains("names tensor w twice"), "duplicate key: {err}");
    let err = open_err(None, &format!("{{{},{}}}", w("a", "0", "8"), w("b", "4", "12")), 12);
    assert!(err.contains("'a' and 'b' overlap"), "overlapping spans: {err}");
    assert_eq!(open_err(None, &format!("{{{},{}}}", w("a", "0", "8"), w("b", "8", "16")), 16), "", "adjacent spans are fine");
    let long = "8.0000000000000001"; // 8 as an f64, so only an exact reader refuses it
    for (a, b) in [("0", "8.5"), ("0.5", "8"), ("-8", "0"), ("-0", "8"), ("0", "8e0"), ("0", "1e300"), ("0", long), ("0", "18446744073709551616")] {
        let err = open_err(None, &format!("{{{}}}", w("w", a, b)), 16);
        assert!(err.contains("malformed data_offsets"), "offsets [{a}, {b}]: {err}");
    }
    for dim in ["2.5", long, "-2", "2e0"] {
        let err = open_err(None, &format!("{{\"w\":{{\"dtype\":\"F32\",\"shape\":[{dim}],\"data_offsets\":[0,8]}}}}"), 8);
        assert!(err.contains("non-integer dim"), "dim {dim}: {err}");
    }
    let err = open_err(None, "{\"w\":{\"dtype\":\"F32\",\"dtype\":\"BF16\",\"shape\":[1],\"data_offsets\":[0,4]}}", 4);
    assert!(err.contains("gives w \"dtype\" twice"), "duplicate descriptor key: {err}");
    let err = open_err(None, &format!("{{\"__metadata__\":{{}},{},\"__metadata__\":{{}}}}", w("w", "0", "8")), 8);
    assert!(err.contains("names tensor __metadata__ twice"), "duplicate metadata: {err}");
    // Every u64 reads exactly; metadata is any JSON value, read and set aside.
    let meta = "\"__metadata__\":{\"format\":\"pt\",\"x\":[1,-2.5e3,true,null,\"\\u00e9\\ud83c\\udfb5\"]}";
    let header = format!("{{{meta},{}}}", w("w", "0", "18446744073709551615"));
    raw_safetensors(&one, header.len() as u64, &header, 8);
    let st = CheckedSafetensors::open(&one).unwrap();
    assert_eq!(st.header.tensors["w"].data_offsets, (0, u64::MAX), "full-range u64 offsets");
    assert!(st.read_f32("w", &[2]).unwrap_err().to_string().contains("spans"), "then refused per tensor");

    Mrt3Config::base().validate().unwrap();
    assert!(Mrt3Config { d_head: 100, ..Mrt3Config::base() }.validate().is_err(), "inconsistent heads refused");
    assert!(Mrt3Config { ffn_dim: 8200, ..Mrt3Config::base() }.validate().is_err(), "non-Q8_0 width refused");
    std::fs::remove_dir_all(&dir).unwrap();
}
