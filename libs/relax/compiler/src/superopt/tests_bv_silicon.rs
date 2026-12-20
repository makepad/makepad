//! Real-silicon truth for the binary lifters of `relax_backend::bv`: every family assembles one
//! function for the host, runs it on the processor through [`exec::Session`] over corner and
//! random inputs, lifts the same bytes ([`lift_x64`] on x86-64, [`lift_arm64`] on AArch64),
//! evaluates the lifted terms on the same inputs and demands the same output bytes, bit for bit.
//! A family passes on at least 64 inputs whose every output the terms pin down (a float result
//! that is a NaN is left unpinned by the float atoms; that output alone is skipped).
//!
//! A family's function takes a read-only input buffer in its first argument register and a
//! pre-filled output buffer in its second, and stores what it computes into the output, the
//! condition flags as `setcc` / `cset` bytes.

use relax_backend::bv::{lift_arm64, lift_x64, Dag, LiftErr, LiftLimits};

#[test]
fn lifters_refuse_traps_and_system_calls() {
    // ud2, syscall
    for code in [[0x0F, 0x0B], [0x0F, 0x05]] {
        let mut d = Dag::new();
        let st = lift_x64::entry_state(&mut d);
        let r = lift_x64::lift(&mut d, st, &code, &LiftLimits::default());
        assert!(matches!(r, Err(LiftErr::Unsupported { offset: 0, .. })), "{:02x?}: {:?}", code, r.map(|l| l.len()));
    }
    // brk #0, svc #0
    for w in [0xD420_0000u32, 0xD400_0001] {
        let mut d = Dag::new();
        let st = lift_arm64::entry_state(&mut d);
        let r = lift_arm64::lift(&mut d, st, &w.to_le_bytes(), &LiftLimits::default());
        assert!(matches!(r, Err(LiftErr::Unsupported { offset: 0, .. })), "{:08x}: {:?}", w, r.map(|l| l.len()));
    }
}

#[cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod silicon {
    use super::super::exec;
    use relax_backend::bv::{explore, BvId, ConeEval, Dag, LiftErr, LiftLimits, StepFn, SymPtr, SymState, VAR_CODE_BASE, VAR_FREE};
    use std::collections::HashMap;

    const IN_BYTES: usize = 64;
    const OUT_BYTES: usize = 256;
    const CASES: usize = 160;
    const MIN_PINNED: usize = 64;
    /// Mismatches reported in full per family
    const SHOWN: usize = 4;

    /// What the input buffer holds
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Kind {
        Int,
        F32,
        F64,
    }

    pub(super) struct Family {
        name: String,
        kind: Kind,
        /// Processor features the family needs (skipped, and said so, without them)
        needs: &'static [&'static str],
        body: String,
    }

    /// A family whose function is `body` and then a return
    pub(super) fn fam(name: impl Into<String>, kind: Kind, needs: &'static [&'static str], body: impl Into<String>) -> Family {
        Family { name: name.into(), kind, needs, body: body.into() + "ret\n" }
    }

    // ---- inputs

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Neighbours pair up as the first two operands: i64::MIN / −1, i32::MIN / −1 (as 32 bits),
    /// equal values, lane boundaries, shift counts
    const CORNERS: [u64; 26] = [
        0,
        1,
        0x8000_0000_0000_0000,
        u64::MAX,
        0x8000_0000,
        0xFFFF_FFFF,
        0x7FFF_FFFF,
        0xFFFF_FFFF_8000_0000,
        0x7FFF_FFFF_FFFF_FFFF,
        2,
        0xDEAD_BEEF,
        0xDEAD_BEEF_DEAD_BEEF,
        0x8080_8080_8080_8080,
        0x7F7F_7F7F_7F7F_7F7F,
        0x8000_8000_8000_8000,
        0x7FFF_7FFF_7FFF_7FFF,
        0xFF00_FF00_FF00_FF00,
        0x0000_FFFF_0000_FFFF,
        0x0102_0304_0506_0708,
        31,
        32,
        63,
        64,
        0xFFFF_FFFF_FFFF_FFFE,
        0x0000_0001_0000_0000,
        0x00FF_00FF_00FF_00FF,
    ];

    const F32_CORNERS: [f32; 18] = [0.0, -0.0, 1.0, -1.0, 0.5, -2.5, 3.0, 1e-40, -1e-40, f32::MIN_POSITIVE, f32::MAX, -f32::MAX, f32::INFINITY, f32::NEG_INFINITY, 1e10, 0.1, 65504.0, -7.0];
    const F64_CORNERS: [f64; 18] = [0.0, -0.0, 1.0, -1.0, 0.5, -2.5, 3.0, 1e-310, -1e-310, f64::MIN_POSITIVE, f64::MAX, -f64::MAX, f64::INFINITY, f64::NEG_INFINITY, 1e100, 0.1, 65504.0, -7.0];
    /// Quiet and signalling NaNs of both signs
    const NAN32: [u32; 4] = [0x7FC0_0000, 0xFFC0_1234, 0x7F80_0001, 0xFFA0_0000];
    const NAN64: [u64; 4] = [0x7FF8_0000_0000_0000, 0xFFF8_0000_0000_1234, 0x7FF0_0000_0000_0001, 0xFFF4_0000_0000_0000];

    /// Input number `case`: corners alone, then mixed, then random (floats: finite of moderate
    /// size, a corner now and then)
    fn input(kind: Kind, case: usize, rng: &mut Rng) -> [u8; IN_BYTES] {
        let mut out = [0u8; IN_BYTES];
        match kind {
            Kind::Int => {
                let c = CORNERS.len();
                for j in 0..IN_BYTES / 8 {
                    let v = match case {
                        _ if case < c => CORNERS[case],
                        _ if case < 2 * c => CORNERS[(case - c + j) % c],
                        _ if case < 3 * c => CORNERS[(case + 3 * j + 1) % c],
                        _ => {
                            let r = rng.next();
                            match rng.below(4) {
                                0 => r,
                                1 => r >> rng.below(64),
                                2 => (rng.below(512) as i64 - 256) as u64,
                                _ => CORNERS[rng.below(c)] ^ (1 << rng.below(64)),
                            }
                        }
                    };
                    out[8 * j..8 * j + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            Kind::F32 => {
                let c = F32_CORNERS.len();
                for j in 0..IN_BYTES / 4 {
                    let v = match case {
                        _ if case < 48 => F32_CORNERS[(case + j * (1 + case / c)) % c].to_bits(),
                        _ if case < 56 && (j == case % 16 || j == (case * 3 + 1) % 16) => NAN32[(case + j) % 4],
                        _ if case < 56 => F32_CORNERS[(case + j) % c].to_bits(),
                        _ if rng.below(16) == 0 => F32_CORNERS[rng.below(c)].to_bits(),
                        _ => (rng.next() as u32 & 0x807F_FFFF) | ((127 + rng.below(41) as u32 - 20) << 23),
                    };
                    out[4 * j..4 * j + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            Kind::F64 => {
                let c = F64_CORNERS.len();
                for j in 0..IN_BYTES / 8 {
                    let v = match case {
                        _ if case < 48 => F64_CORNERS[(case + j * (1 + case / c)) % c].to_bits(),
                        _ if case < 56 && (j == case % 8 || j == (case * 3 + 1) % 8) => NAN64[(case + j) % 4],
                        _ if case < 56 => F64_CORNERS[(case + j) % c].to_bits(),
                        _ if rng.below(16) == 0 => F64_CORNERS[rng.below(c)].to_bits(),
                        _ => (rng.next() & 0x800F_FFFF_FFFF_FFFF) | ((1023 + rng.below(41) as u64 - 20) << 52),
                    };
                    out[8 * j..8 * j + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
        }
        out
    }

    /// The output buffer's byte `k` before the run
    fn fill(k: usize) -> u8 {
        0xA5 ^ (k * 29) as u8
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    // ---- lifting and checking

    #[cfg(target_arch = "x86_64")]
    const HOST: (fn(&mut Dag) -> SymState, StepFn, [usize; 2]) = (super::lift_x64::entry_state, super::lift_x64::step, [7, 6]);
    #[cfg(target_arch = "aarch64")]
    const HOST: (fn(&mut Dag) -> SymState, StepFn, [usize; 2]) = (super::lift_arm64::entry_state, super::lift_arm64::step, [0, 1]);

    /// One path of a lifted family: its condition, the output buffer's 8-byte words at its end,
    /// and its memory-safety obligations
    struct Path {
        cond: BvId,
        outs: Vec<BvId>,
        safety: Vec<BvId>,
    }

    fn lift_family(dag: &mut Dag, code: &[u8]) -> Result<Vec<Path>, LiftErr> {
        let (entry, step, [arg_in, arg_out]) = HOST;
        let mut st = entry(dag);
        let len_in = dag.mk_const(64, IN_BYTES as u128);
        let r_in = st.add_region(dag, VAR_FREE, IN_BYTES as u16, len_in, false, 64);
        let len_out = dag.mk_const(64, OUT_BYTES as u128);
        let r_out = st.add_region(dag, VAR_FREE + IN_BYTES as u16, OUT_BYTES as u16, len_out, true, 64);
        st.gpr[arg_in] = SymState::region_ptr(dag, r_in);
        st.gpr[arg_out] = SymState::region_ptr(dag, r_out);
        let leaves = explore(dag, st, code, &LiftLimits::default(), step)?;
        Ok(leaves
            .into_iter()
            .map(|l| {
                let outs = (0..OUT_BYTES / 8)
                    .map(|k| {
                        let off = dag.mk_const(64, 8 * k as u128);
                        dag.mk_load(l.state.mem, SymPtr { region: r_out, off }, 8)
                    })
                    .collect();
                Path { cond: l.cond, outs, safety: l.state.mem_safety }
            })
            .collect())
    }

    /// Runs one family; a disagreement goes to `fails`. Returns (inputs with every output
    /// pinned, output words compared)
    fn run_family(session: &exec::Session, f: &Family, fails: &mut Vec<String>) -> (usize, usize) {
        let code = match exec::assemble_plain(&f.body) {
            Ok(c) => c,
            Err(e) => {
                fails.push(format!("{}: does not assemble: {}", f.name, e));
                return (0, 0);
            }
        };
        let mut dag = Dag::new();
        let paths = match lift_family(&mut dag, &code) {
            Ok(p) => p,
            Err(e) => {
                fails.push(format!("{}: not lifted: {:?}", f.name, e));
                return (0, 0);
            }
        };
        let mem = exec::ExecMem::new(&code, |_, _| Ok(())).expect("executable memory");
        let roots: Vec<BvId> = paths.iter().flat_map(|p| [p.cond].into_iter().chain(p.outs.iter().copied()).chain(p.safety.iter().copied())).collect();
        let mut ev = ConeEval::new(&dag, &roots);
        let mut rng = Rng(f.name.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)));
        let fill_bytes: Vec<u8> = (0..OUT_BYTES).map(fill).collect();
        let mut env: HashMap<u16, u128> = HashMap::new();
        for k in 0..OUT_BYTES {
            env.insert(VAR_FREE + (IN_BYTES + k) as u16, fill(k) as u128);
        }
        env.insert(VAR_CODE_BASE, mem.addr() as u128);
        let (mut pinned, mut compared, mut wrong) = (0, 0, 0);
        for case in 0..CASES {
            let input = input(f.kind, case, &mut rng);
            let in_buf = exec::GuardedBuf::new(&input, true, false, 0).expect("input buffer");
            let out_buf = exec::GuardedBuf::new(&fill_bytes, true, true, 0).expect("output buffer");
            let run = session.run(mem.addr(), &[in_buf.ptr(), out_buf.ptr(), 0, 0, 0, 0, 0, 0], &[0; 8]);
            if run.fault.is_some() || run.clobber.is_some() {
                fails.push(format!("{}: case {} faulted on the processor: {:?} {:?}", f.name, case, run.fault, run.clobber));
                return (pinned, compared);
            }
            let real = out_buf.bytes();
            for (k, &b) in input.iter().enumerate() {
                env.insert(VAR_FREE + k as u16, b as u128);
            }
            ev.run(&env);
            let taken: Vec<&Path> = paths.iter().filter(|p| ev.get(p.cond) == Some(1)).collect();
            let [path] = taken[..] else {
                fails.push(format!("{}: case {} takes {} lifted paths, not one; input {}", f.name, case, taken.len(), hex(&input)));
                continue;
            };
            if let Some(i) = path.safety.iter().position(|&s| ev.get(s) != Some(1)) {
                fails.push(format!("{}: case {} breaks memory-safety obligation {}; input {}", f.name, case, i, hex(&input)));
            }
            let mut all = true;
            for (k, &o) in path.outs.iter().enumerate() {
                let want = u64::from_le_bytes(real[8 * k..8 * k + 8].try_into().unwrap());
                match ev.get(o) {
                    Some(v) if v as u64 == want => compared += 1,
                    Some(v) => {
                        compared += 1;
                        if wrong < SHOWN {
                            fails.push(format!("{}: case {} output bytes {}..{}: lifted {:#018x}, processor {:#018x}; input {}", f.name, case, 8 * k, 8 * k + 8, v, want, hex(&input)));
                        }
                        wrong += 1;
                        all = false;
                    }
                    None => all = false,
                }
            }
            pinned += all as usize;
        }
        if wrong > SHOWN {
            fails.push(format!("{}: {} more mismatched words", f.name, wrong - SHOWN));
        }
        if pinned < MIN_PINNED {
            fails.push(format!("{}: only {} of {} inputs pinned every output (at least {} wanted)", f.name, pinned, CASES, MIN_PINNED));
        }
        (pinned, compared)
    }

    /// Runs every family the processor can, and fails with every disagreement at once
    pub(super) fn check(families: Vec<Family>) {
        let session = exec::Session::begin().expect("verification session");
        let mut fails = Vec::new();
        let mut ran = 0;
        for f in &families {
            if let Some(missing) = f.needs.iter().find(|n| !has(n)) {
                eprintln!("{}: skipped, the processor lacks {}", f.name, missing);
                continue;
            }
            let (pinned, compared) = run_family(&session, f, &mut fails);
            eprintln!("{}: {} of {} inputs pinned every output, {} output words compared", f.name, pinned, CASES, compared);
            ran += 1;
        }
        assert!(fails.is_empty(), "{} disagreements with the processor over {} families:\n{}", fails.len(), ran, fails.join("\n"));
        assert!(ran > 0, "no family ran");
    }

    #[cfg(target_arch = "x86_64")]
    fn has(feature: &str) -> bool {
        match feature {
            "ssse3" => std::arch::is_x86_feature_detected!("ssse3"),
            "sse4.1" => std::arch::is_x86_feature_detected!("sse4.1"),
            "sse4.2" => std::arch::is_x86_feature_detected!("sse4.2"),
            "popcnt" => std::arch::is_x86_feature_detected!("popcnt"),
            "lzcnt" => std::arch::is_x86_feature_detected!("lzcnt"),
            "bmi1" => std::arch::is_x86_feature_detected!("bmi1"),
            "bmi2" => std::arch::is_x86_feature_detected!("bmi2"),
            "avx" => std::arch::is_x86_feature_detected!("avx"),
            "avx2" => std::arch::is_x86_feature_detected!("avx2"),
            "fma" => std::arch::is_x86_feature_detected!("fma"),
            _ => panic!("unknown feature {}", feature),
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn has(feature: &str) -> bool {
        match feature {
            "dotprod" => std::arch::is_aarch64_feature_detected!("dotprod"),
            _ => panic!("unknown feature {}", feature),
        }
    }
}

// ---- x86-64 families: rdi is the input, rsi the output

#[cfg(all(unix, target_arch = "x86_64"))]
mod x64 {
    use super::silicon::{check, fam, Family, Kind};

    const LOAD: &str = "mov rax, qword ptr [rdi]\nmov rcx, qword ptr [rdi + 8]\nmov rdx, qword ptr [rdi + 16]\nmov r8, qword ptr [rdi + 24]\n";
    /// Sets the flags from the inputs (and CF for adc / sbb)
    const PRE: &str = "cmp rdx, r8\n";
    const CC: [&str; 16] = ["o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g"];

    /// `setcc` bytes from `at` for the flags in `fl` (c z s o p)
    fn flags(at: usize, fl: &str) -> String {
        fl.chars().enumerate().map(|(i, f)| format!("set{} byte ptr [rsi + {}]\n", f, at + i)).collect()
    }

    /// Slot `k`: fresh inputs, `pre`, `op`, then `reg` at 16k and the flags at 16k + 8
    fn slot(k: usize, pre: &str, op: &str, reg: &str, fl: &str) -> String {
        format!("{LOAD}{pre}{op}\nmov qword ptr [rsi + {}], {reg}\n{}", 16 * k, flags(16 * k + 8, fl))
    }

    /// Slot `k` whose `op` writes its own memory operand at 16k: the flags at 16k + 8
    fn mem_slot(k: usize, pre: &str, op: &str, fl: &str) -> String {
        format!("{LOAD}{pre}{op}\n{}", flags(16 * k + 8, fl))
    }

    fn slots(ops: &[(&str, &str, &str, &str)]) -> String {
        ops.iter().enumerate().map(|(k, &(pre, op, reg, fl))| slot(k, pre, op, reg, fl)).collect()
    }

    /// xmm0, xmm1, xmm3: input bytes 0, 16, 32; xmm7: 0x7fffffff lanes, xmm6: 0x7fff... qwords
    /// (float absolute value); each op works on xmm2 = xmm0 and xmm2 lands in slot `first + k`
    fn vec(pre: &str, first: usize, ops: &[&str]) -> String {
        let mut s = format!("movdqu xmm0, xmmword ptr [rdi]\nmovdqu xmm1, xmmword ptr [rdi + 16]\nmovdqu xmm3, xmmword ptr [rdi + 32]\npcmpeqd xmm7, xmm7\npsrld xmm7, 1\npcmpeqd xmm6, xmm6\npsrlq xmm6, 1\n{pre}");
        for (k, op) in ops.iter().enumerate() {
            s += &format!("movdqa xmm2, xmm0\n{op}\nmovdqu xmmword ptr [rsi + {}], xmm2\n", 16 * (first + k));
        }
        s
    }

    fn bin(ms: &[&str]) -> Vec<String> {
        ms.iter().map(|m| format!("{m} xmm2, xmm1")).collect()
    }

    /// ymm0, ymm1: input bytes 0, 32; ymm3: ymm1 with its dwords swapped in pairs; each op writes
    /// ymm2 (= ymm1 before it), stored at 32k
    fn ymm(ops: &[&str]) -> String {
        let mut s = "vmovdqu ymm0, ymmword ptr [rdi]\nvmovdqu ymm1, ymmword ptr [rdi + 32]\nvpshufd ymm3, ymm1, 0xb1\n".to_string();
        for (k, op) in ops.iter().enumerate() {
            s += &format!("vmovdqu ymm2, ymm1\n{op}\nvmovdqu ymmword ptr [rsi + {}], ymm2\n", 32 * k);
        }
        s + "vzeroupper\n"
    }

    fn refs(v: &[String]) -> Vec<&str> {
        v.iter().map(|s| s.as_str()).collect()
    }

    fn integer() -> Vec<Family> {
        let mut fams = Vec::new();
        let alu: Vec<String> = ["add", "sub", "adc", "sbb", "and", "or", "xor", "cmp"]
            .iter()
            .enumerate()
            .flat_map(|(k, op)| [slot(k, PRE, &format!("{op} rax, rcx"), "rax", "czsop"), slot(8 + k, "cmp edx, r8d\n", &format!("{op} eax, ecx"), "rax", "czsop")])
            .collect();
        fams.push(fam("x64 alu r64 r32", Kind::Int, &[], alu.concat()));
        let mut narrow = slots(&[
            ("", "add al, cl", "rax", "czsop"),
            ("", "sub ax, cx", "rax", "czsop"),
            ("", "xor ah, ch", "rax", "czsop"),
            (PRE, "adc al, 0x7f", "rax", "czsop"),
            ("", "add eax, 0x7fffffff", "rax", "czsop"),
            ("", "sub rax, -128", "rax", "czsop"),
            ("", "and r8d, 0xff00", "r8", "czsop"),
            ("", "or r8w, 0x8001", "r8", "czsop"),
            ("", "cmp al, 0x80", "rax", "czsop"),
            ("", "test rax, rcx", "rax", "czsop"),
            ("", "test al, 0x81", "rax", "czsop"),
            ("", "test cx, ax", "rax", "czsop"),
            (PRE, "sbb ecx, -1", "rcx", "czsop"),
        ]);
        narrow += &mem_slot(13, "", "add qword ptr [rsi + 208], rax", "czsop");
        narrow += &mem_slot(14, "", "sub dword ptr [rsi + 224], ecx", "czsop");
        narrow += &slot(15, "", "xor rax, qword ptr [rdi + 8]", "rax", "czsop");
        fams.push(fam("x64 alu narrow imm mem", Kind::Int, &[], narrow));
        let mut unary = slots(&[
            ("", "neg rax", "rax", "czsop"),
            ("", "neg ecx", "rcx", "czsop"),
            ("", "neg cl", "rcx", "czsop"),
            (PRE, "not rax", "rax", "czsop"),
            (PRE, "inc rax", "rax", "czsop"),
            (PRE, "dec ecx", "rcx", "czsop"),
            (PRE, "inc r8b", "r8", "czsop"),
            (PRE, "dec ax", "rax", "czsop"),
        ]);
        unary += &mem_slot(8, "", "neg qword ptr [rsi + 128]", "czsop");
        unary += &mem_slot(9, PRE, "inc dword ptr [rsi + 144]", "czsop");
        unary += &mem_slot(10, PRE, "not word ptr [rsi + 160]", "czsop");
        fams.push(fam("x64 neg not inc dec", Kind::Int, &[], unary));
        let mut by_cl: Vec<String> = Vec::new();
        for a in ["rax", "eax"] {
            for op in ["shl", "shr", "sar", "rol", "ror"] {
                by_cl.push(slot(by_cl.len(), PRE, &format!("{op} {a}, cl"), "rax", "czsp"));
            }
        }
        for (op, fl) in [("shl ax, cl", "zsp"), ("shr al, cl", "zsp"), ("sar al, cl", "czsp"), ("rol ax, cl", "czsp"), ("ror al, cl", "czsp")] {
            by_cl.push(slot(by_cl.len(), PRE, op, "rax", fl));
        }
        by_cl.push(mem_slot(15, PRE, "sar word ptr [rsi + 240], cl", "czsp"));
        fams.push(fam("x64 shifts by cl", Kind::Int, &[], by_cl.concat()));
        let mut by_imm = slots(&[
            (PRE, "shl rax, 1", "rax", "czsop"),
            (PRE, "shr rax, 1", "rax", "czsop"),
            (PRE, "sar rax, 1", "rax", "czsop"),
            (PRE, "rol rax, 1", "rax", "czsop"),
            (PRE, "ror eax, 1", "rax", "czsop"),
            (PRE, "shl rax, 13", "rax", "czsp"),
            (PRE, "shr eax, 31", "rax", "czsp"),
            (PRE, "sar rax, 63", "rax", "czsp"),
            (PRE, "rol rax, 17", "rax", "czsp"),
            (PRE, "ror eax, 9", "rax", "czsp"),
            (PRE, "shl al, 3", "rax", "czsp"),
            (PRE, "shr ax, 15", "rax", "czsp"),
            (PRE, "sar cl, 7", "rcx", "czsp"),
            (PRE, "shl rax, 0", "rax", "czsop"),
        ]);
        by_imm += &mem_slot(14, PRE, "shl qword ptr [rsi + 224], 1", "czsop");
        by_imm += &slot(15, PRE, "sar r8d, 5", "r8", "czsp");
        fams.push(fam("x64 shifts by immediate", Kind::Int, &[], by_imm));
        // the one-operand forms leave the high half in rdx, stored at 16k + 16
        let mut mul = String::new();
        for (k, op) in [(0, "mul rcx"), (2, "imul rcx"), (4, "mul ecx"), (6, "imul ecx")] {
            mul += &slot(k, "", op, "rax", "co");
            mul += &format!("mov qword ptr [rsi + {}], rdx\n", 16 * k + 16);
        }
        for (k, op, reg) in [
            (8, "mul cl", "rax"),
            (9, "imul cl", "rax"),
            (10, "imul rax, rcx", "rax"),
            (11, "imul eax, ecx", "rax"),
            (12, "imul rax, rcx, -7", "rax"),
            (13, "imul eax, ecx, 0x12345", "rax"),
            (14, "imul ax, cx, 300", "rax"),
            (15, "imul rcx, qword ptr [rdi + 16]", "rcx"),
        ] {
            mul += &slot(k, "", op, reg, "co");
        }
        fams.push(fam("x64 multiply", Kind::Int, &[], mul));
        fams.push(fam(
            "x64 extend and move",
            Kind::Int,
            &[],
            slots(&[
                ("", "movzx eax, byte ptr [rdi + 3]", "rax", ""),
                ("", "movzx rax, cx", "rax", ""),
                ("", "movsx rax, byte ptr [rdi + 7]", "rax", ""),
                ("", "movsx eax, cx", "rax", ""),
                ("", "movsxd rax, ecx", "rax", ""),
                ("", "movsxd rax, dword ptr [rdi + 12]", "rax", ""),
                ("", "cbw", "rax", ""),
                ("", "cwde", "rax", ""),
                ("", "cdqe", "rax", ""),
                ("", "cdq", "rdx", ""),
                ("", "cqo", "rdx", ""),
                ("", "cwd", "rdx", ""),
                ("", "mov al, cl", "rax", ""),
                ("", "mov ah, 0x12", "rax", ""),
                ("", "mov ax, 0x8001", "rax", ""),
                ("", "mov cx, ax", "rcx", ""),
            ]),
        ));
        let mut addr = slots(&[
            ("", "lea rax, [rcx + rdx*4 + 0x12345]", "rax", ""),
            ("", "lea eax, [rcx + rcx*8 - 1]", "rax", ""),
            ("", "lea r8, [rdx*2]", "r8", ""),
            ("", "lea ax, [rcx + rdx]", "rax", ""),
            ("", "xchg rax, rcx\nmov qword ptr [rsi + 80], rcx", "rax", ""),
        ]);
        addr += &slot(6, "", "xchg eax, ecx", "rax", "");
        addr += &slot(7, "", "xchg al, cl", "rax", "");
        addr += &slot(8, "", "push rcx\npush rdx\npop rax\npop r9\nmov qword ptr [rsi + 144], r9", "rax", "");
        addr += &slot(10, "", "mov ecx, dword ptr [rdi]\nand ecx, 7\nmov rax, qword ptr [rdi + rcx*8]", "rax", "");
        addr += &slot(11, "", "lea r9, [rdi + 32]\nmov rax, qword ptr [r9 + 8]", "rax", "");
        addr += &slot(12, "", "mov r9, rdi\nadd r9, 24\nmov rax, qword ptr [r9]", "rax", "");
        addr += &slot(13, "", "lea r9, [rdi + 48]\nmov rax, r9\nsub rax, rdi", "rax", "");
        addr += &slot(14, "", "sub rsp, 32\nmov qword ptr [rsp + 8], rcx\nmov rax, qword ptr [rsp + 8]\nadd rsp, 32", "rax", "");
        addr += &format!("{LOAD}xchg qword ptr [rsi + 240], rax\nmov qword ptr [rsi + 248], rax\n");
        fams.push(fam("x64 lea xchg stack addressing", Kind::Int, &[], addr));
        for flag_op in ["cmp rax, rcx", "add rax, rcx", "sub eax, ecx"] {
            let mut s = format!("{LOAD}{flag_op}\n");
            for (i, cc) in CC.iter().enumerate() {
                s += &format!("set{cc} byte ptr [rsi + {i}]\n");
            }
            for (i, cc) in CC.iter().enumerate() {
                s += &format!("mov r9, qword ptr [rdi + 32]\ncmov{cc} r9, rcx\nmov qword ptr [rsi + {}], r9\n", 16 + 8 * i);
            }
            for (i, cc) in ["b", "e", "be", "s", "p", "l", "le", "o"].iter().enumerate() {
                s += &format!("mov r9, qword ptr [rdi + 32]\ncmov{cc} r9d, ecx\nmov qword ptr [rsi + {}], r9\n", 144 + 8 * i);
            }
            for (i, cc) in ["a", "ge", "np", "ne"].iter().enumerate() {
                s += &format!("mov r9, qword ptr [rdi + 32]\ncmov{cc} r9w, cx\nmov qword ptr [rsi + {}], r9\n", 208 + 8 * i);
            }
            s += "mov r9, qword ptr [rdi + 32]\ncmovl r9, qword ptr [rdi + 40]\nmov qword ptr [rsi + 240], r9\n";
            fams.push(fam(format!("x64 setcc cmovcc after {flag_op}"), Kind::Int, &[], s));
        }
        // four conditional branches each (16 paths), a loop with a constant trip count, a jump
        // over a trap, long branches over nop padding
        for (n, ccs) in CC.chunks(4).enumerate() {
            let mut s = format!("endbr64\n.byte 0x0f, 0x1f, 0x44, 0x00, 0x00\n{LOAD}xor r9d, r9d\n");
            for (j, cc) in ccs.iter().enumerate() {
                let l = 10 + j;
                let pad = if j == 0 { ".fill 140, 1, 0x90\n" } else { "" };
                s += &format!("cmp rax, rcx\nj{cc} {l}f\n{pad}or r9, {}\n{l}:\n", 1 << j);
            }
            s += "mov qword ptr [rsi], r9\nmov r10d, 5\nxor r11d, r11d\n20:\nadd r11, rax\ndec r10d\njnz 20b\nmov qword ptr [rsi + 8], r11\njmp 21f\nud2\n21:\n";
            fams.push(fam(format!("x64 branches {}", n), Kind::Int, &[], s));
        }
        fams.push(fam(
            "x64 bit counts",
            Kind::Int,
            &["popcnt", "lzcnt", "bmi1"],
            slots(&[
                ("", "bswap rcx", "rcx", ""),
                ("", "bswap ecx", "rcx", ""),
                ("", "popcnt rax, rcx", "rax", "czsop"),
                ("", "popcnt eax, ecx", "rax", "czsop"),
                ("", "popcnt ax, cx", "rax", "czsop"),
                ("", "lzcnt rax, rcx", "rax", "cz"),
                ("", "lzcnt eax, ecx", "rax", "cz"),
                ("", "tzcnt rax, rcx", "rax", "cz"),
                ("", "tzcnt eax, ecx", "rax", "cz"),
                ("", "tzcnt ax, cx", "rax", "cz"),
                ("", "bsf rax, rcx", "rax", "z"),
                ("", "bsr rax, rcx", "rax", "z"),
                ("", "bsf ax, cx", "rax", "z"),
                ("", "bsr ax, cx", "rax", "z"),
                ("", "lzcnt ax, cx", "rax", "cz"),
                ("", "popcnt rax, qword ptr [rdi + 16]", "rax", "czsop"),
            ]),
        ));
        // BMI by bytes: andn, blsr, blsmsk, blsi, bzhi, shlx, sarx, shrx, rorx
        fams.push(fam(
            "x64 bmi1 bmi2",
            Kind::Int,
            &["bmi1", "bmi2"],
            slots(&[
                ("", ".byte 0xc4, 0xe2, 0xf0, 0xf2, 0xc2", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0x70, 0xf2, 0xc2", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0xf8, 0xf3, 0xc9", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0xf8, 0xf3, 0xd1", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0xf8, 0xf3, 0xd9", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0x78, 0xf3, 0xc9", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0xe8, 0xf5, 0xc1", "rax", "czso"),
                ("", ".byte 0xc4, 0xe2, 0x68, 0xf5, 0xc1", "rax", "czso"),
                (PRE, ".byte 0xc4, 0xe2, 0xe9, 0xf7, 0xc1", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe2, 0xea, 0xf7, 0xc1", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe2, 0xeb, 0xf7, 0xc1", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe2, 0x69, 0xf7, 0xc1", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe2, 0x6a, 0xf7, 0xc1", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe3, 0xfb, 0xf0, 0xc1, 0x0d", "rax", "czsop"),
                (PRE, ".byte 0xc4, 0xe3, 0x7b, 0xf0, 0xc1, 0x07", "rax", "czsop"),
                ("", ".byte 0xc4, 0xe2, 0x78, 0xf3, 0xd9", "rax", "czso"),
            ]),
        ));
        fams
    }

    fn vector() -> Vec<Family> {
        let mut fams = Vec::new();
        let int_sets: [(&str, &[&str]); 3] = [
            ("x64 sse2 add sub", &["paddb", "paddw", "paddd", "paddq", "psubb", "psubw", "psubd", "psubq", "paddsb", "paddsw", "paddusb", "paddusw", "psubsb", "psubsw", "psubusb", "psubusw"]),
            ("x64 sse2 mul min max logic", &["pmullw", "pmulhw", "pmulhuw", "pmuludq", "pmaddwd", "psadbw", "pavgb", "pavgw", "pminub", "pmaxub", "pminsw", "pmaxsw", "pand", "pandn", "por", "pxor"]),
            ("x64 sse2 compare unpack pack", &["pcmpeqb", "pcmpeqw", "pcmpeqd", "pcmpgtb", "pcmpgtw", "pcmpgtd", "punpcklbw", "punpcklwd", "punpckldq", "punpcklqdq", "punpckhbw", "punpckhwd", "punpckhdq", "punpckhqdq", "packsswb", "packuswb"]),
        ];
        for (name, ms) in int_sets {
            fams.push(fam(name, Kind::Int, &[], vec("", 0, &refs(&bin(ms)))));
        }
        fams.push(fam(
            "x64 sse2 shuffles shifts",
            Kind::Int,
            &[],
            vec(
                "",
                0,
                &[
                    "packssdw xmm2, xmm1",
                    "pshufd xmm2, xmm1, 0x1b",
                    "pshufhw xmm2, xmm1, 0x93",
                    "pshuflw xmm2, xmm1, 0x4e",
                    "psllw xmm2, 3",
                    "pslld xmm2, 31",
                    "psllq xmm2, 33",
                    "psrlw xmm2, 15",
                    "psrld xmm2, 1",
                    "psrlq xmm2, 63",
                    "psraw xmm2, 4",
                    "psrad xmm2, 31",
                    "pslldq xmm2, 5",
                    "psrldq xmm2, 9",
                    "psllw xmm2, 16",
                    "psrad xmm2, 40",
                ],
            ),
        ));
        let mut s41 = bin(&["pshufb"]);
        s41.extend(["palignr xmm2, xmm1, 5", "palignr xmm2, xmm1, 20", "pabsb xmm2, xmm1", "pabsw xmm2, xmm1", "pabsd xmm2, xmm1", ".byte 0x66, 0x0f, 0x38, 0x04, 0xd1"].map(String::from));
        s41.extend(bin(&["pmulld", "pminsb", "pminsd", "pminuw", "pminud", "pmaxsb", "pmaxsd", "pmaxuw"]));
        fams.push(fam("x64 ssse3 sse4.1", Kind::Int, &["ssse3", "sse4.1"], vec("", 0, &refs(&s41))));
        fams.push(fam(
            "x64 sse4 memory moves blend",
            Kind::Int,
            &["sse4.1", "sse4.2"],
            vec(
                "",
                0,
                &[
                    "pmaxud xmm2, xmm1",
                    "pcmpeqq xmm2, xmm1",
                    "packusdw xmm2, xmm1",
                    "pcmpgtq xmm2, xmm1",
                    "paddd xmm2, xmmword ptr [rdi + 32]",
                    "pxor xmm2, xmmword ptr [rdi + 48]",
                    "pshufd xmm2, xmmword ptr [rdi + 16], 0xb1",
                    "movdqa xmm2, xmmword ptr [rdi + 32]\nmovaps xmm4, xmmword ptr [rdi + 16]\npaddq xmm2, xmm4",
                    "movups xmm2, xmmword ptr [rdi + 3]",
                    "movdqu xmm2, xmmword ptr [rdi + 47]",
                    ".byte 0x66, 0x0f, 0x38, 0x10, 0xd1",
                    "movss xmm2, xmm1",
                    "movsd xmm2, xmm1",
                    "movss xmm2, dword ptr [rdi + 4]",
                    "movsd xmm2, qword ptr [rdi + 8]",
                    "movq xmm2, xmm1",
                ],
            ),
        ));
        let mut moves = format!("{LOAD}movdqu xmm0, xmmword ptr [rdi]\nmovdqu xmm1, xmmword ptr [rdi + 16]\nmovdqu xmm3, xmmword ptr [rdi + 32]\n");
        moves += "movdqa xmm2, xmm3\nmovd xmm2, eax\nmovdqu xmmword ptr [rsi], xmm2\n";
        moves += "movdqa xmm2, xmm3\nmovq xmm2, rax\nmovdqu xmmword ptr [rsi + 16], xmm2\n";
        moves += "movd ecx, xmm1\nmov qword ptr [rsi + 32], rcx\n";
        moves += "movq rcx, xmm1\nmov qword ptr [rsi + 48], rcx\n";
        moves += "movq qword ptr [rsi + 64], xmm1\n";
        moves += "movd dword ptr [rsi + 80], xmm1\n";
        moves += "movdqa xmm2, xmm3\nmovq xmm2, qword ptr [rdi + 8]\nmovdqu xmmword ptr [rsi + 96], xmm2\n";
        moves += "pmovmskb ecx, xmm1\nmov qword ptr [rsi + 112], rcx\n";
        moves += &format!("ptest xmm0, xmm1\n{}", flags(128, "czsop"));
        moves += &format!("ptest xmm1, xmm1\n{}", flags(136, "czsop"));
        moves += "movdqa xmm2, xmm3\nmovd xmm2, dword ptr [rdi + 4]\nmovdqu xmmword ptr [rsi + 144], xmm2\n";
        moves += "movsd qword ptr [rsi + 160], xmm1\n";
        moves += "movss dword ptr [rsi + 176], xmm1\n";
        moves += "movaps xmmword ptr [rsi + 192], xmm1\n";
        moves += "movdqa xmmword ptr [rsi + 208], xmm0\n";
        moves += "movups xmmword ptr [rsi + 225], xmm1\n";
        fams.push(fam("x64 sse moves masks ptest", Kind::Int, &["sse4.1"], moves));
        let avx_sets: [(&str, [&str; 8]); 3] = [
            ("x64 avx2 int a", ["vpaddb ymm2, ymm0, ymm1", "vpsubw ymm2, ymm0, ymm1", "vpmulld ymm2, ymm0, ymm1", "vpmullw ymm2, ymm0, ymm1", "vpminsd ymm2, ymm0, ymm1", "vpmaxub ymm2, ymm0, ymm1", "vpcmpgtq ymm2, ymm0, ymm1", "vpcmpeqb ymm2, ymm0, ymm3"]),
            ("x64 avx2 int b", ["vpunpcklbw ymm2, ymm0, ymm1", "vpunpckhdq ymm2, ymm0, ymm1", "vpackssdw ymm2, ymm0, ymm1", "vpackuswb ymm2, ymm0, ymm1", "vpshufb ymm2, ymm0, ymm1", "vpalignr ymm2, ymm0, ymm1, 3", "vpsadbw ymm2, ymm0, ymm1", "vpmaddwd ymm2, ymm0, ymm1"]),
            ("x64 avx2 int c", [".byte 0xc4, 0xe2, 0x7d, 0x04, 0xd1", "vpsllq ymm2, ymm0, 7", "vpsrld ymm2, ymm0, 33", "vpsraw ymm2, ymm0, 3", "vpslldq ymm2, ymm0, 3", "vpsrldq ymm2, ymm0, 7", "vpshufd ymm2, ymm0, 0x1b", "vpabsb ymm2, ymm0"]),
        ];
        for (name, ops) in avx_sets {
            fams.push(fam(name, Kind::Int, &["avx2"], ymm(&ops)));
        }
        fams.push(fam(
            "x64 avx2 lanes broadcasts",
            Kind::Int,
            &["avx2"],
            ymm(&[
                "vpbroadcastb ymm2, xmm0",
                "vpbroadcastw ymm2, word ptr [rdi + 6]",
                "vpbroadcastd xmm2, xmm1",
                "vpbroadcastq ymm2, qword ptr [rdi + 8]",
                "vextracti128 xmm2, ymm0, 1",
                "vinserti128 ymm2, ymm0, xmm1, 1",
                "vpxor ymm4, ymm0, ymm1\nvpblendvb ymm2, ymm0, ymm1, ymm4",
                "vextracti128 xmmword ptr [rsi + 224], ymm0, 1\nvmovdqu xmm2, xmmword ptr [rsi + 224]\nvpaddd xmm2, xmm2, xmm1",
            ]),
        ));
        let mut enc = "vmovdqu ymm0, ymmword ptr [rdi]\nvmovdqu ymm1, ymmword ptr [rdi + 32]\n".to_string();
        enc += "vmovdqu ymm4, ymm0\npaddd xmm4, xmm1\nvmovdqu ymmword ptr [rsi], ymm4\n";
        enc += "vmovdqu ymm5, ymm0\nvpaddd xmm5, xmm5, xmm1\nvmovdqu ymmword ptr [rsi + 32], ymm5\n";
        enc += &format!("vptest ymm0, ymm1\n{}", flags(64, "czsop"));
        enc += "vpmovmskb ecx, ymm0\nmov qword ptr [rsi + 96], rcx\n";
        enc += "vmovdqa ymm2, ymmword ptr [rdi]\nvpsubb ymm2, ymm2, ymm1\nvmovdqu ymmword ptr [rsi + 128], ymm2\n";
        enc += "vmovaps ymmword ptr [rsi + 160], ymm1\n";
        enc += "vmovdqu ymm6, ymm0\nvzeroupper\nvmovdqu ymmword ptr [rsi + 192], ymm6\n";
        enc += "vmovdqu ymm7, ymm1\nvzeroall\nvmovdqu ymmword ptr [rsi + 224], ymm7\nvzeroupper\n";
        fams.push(fam("x64 avx encodings", Kind::Int, &["avx2"], enc));
        fams
    }

    fn float() -> Vec<Family> {
        let mut fams = Vec::new();
        let mut ps = bin(&["addps", "subps", "mulps", "divps", "minps", "maxps", "andps", "andnps", "orps", "xorps", "unpcklps", "unpckhps"]);
        ps.extend(["shufps xmm2, xmm1, 0x4e", "cmpps xmm2, xmm1, 0", "cmpps xmm2, xmm1, 1", "cmpps xmm2, xmm1, 2"].map(String::from));
        fams.push(fam("x64 sse ps a", Kind::F32, &[], vec("", 0, &refs(&ps))));
        fams.push(fam(
            "x64 sse ps b",
            Kind::F32,
            &[],
            vec(
                "",
                0,
                &[
                    "cmpps xmm2, xmm1, 3",
                    "cmpps xmm2, xmm1, 4",
                    "cmpps xmm2, xmm1, 5",
                    "cmpps xmm2, xmm1, 6",
                    "cmpps xmm2, xmm1, 7",
                    "andps xmm2, xmm7\nsqrtps xmm2, xmm2",
                    "minps xmm2, xmmword ptr [rdi + 32]",
                    "maxps xmm2, xmm3",
                    "movaps xmm2, xmm1",
                    "unpcklps xmm2, xmmword ptr [rdi + 16]",
                    "addps xmm2, xmm2",
                    "mulps xmm2, xmm3",
                    "subps xmm2, xmm3",
                    "divps xmm2, xmm3",
                    "shufps xmm2, xmm3, 0xd8",
                    "cmpps xmm2, xmm3, 1",
                ],
            ),
        ));
        let comis = |s: &str, m: &str| format!("comi{s} xmm0, xmm1\n{}ucomi{s} xmm0, xmm3\n{}comi{s} xmm1, xmm1\n{}ucomi{s} xmm1, {m} ptr [rdi + 40]\n{}", flags(0, "czsop"), flags(8, "czsop"), flags(16, "czsop"), flags(24, "czsop"));
        let mut ss = bin(&["addss", "subss", "mulss", "divss", "minss", "maxss"]);
        ss.extend(["cmpss xmm2, xmm1, 1", "cmpss xmm2, xmm1, 7", "andps xmm2, xmm7\nsqrtss xmm2, xmm2", "movss xmm2, xmm1", "addss xmm2, dword ptr [rdi + 36]", "minss xmm2, xmm3", "maxss xmm2, dword ptr [rdi + 20]", "mulss xmm2, xmm3"].map(String::from));
        fams.push(fam("x64 sse ss comiss", Kind::F32, &[], vec(&comis("ss", "dword"), 2, &refs(&ss))));
        let mut pd = bin(&["addpd", "subpd", "mulpd", "divpd", "minpd", "maxpd", "andpd", "xorpd", "unpcklpd", "unpckhpd", "orpd"]);
        pd.extend(["shufpd xmm2, xmm1, 1", "cmppd xmm2, xmm1, 1", "cmppd xmm2, xmm1, 3", "cmppd xmm2, xmm1, 4", "andpd xmm2, xmm6\nsqrtpd xmm2, xmm2"].map(String::from));
        fams.push(fam("x64 sse pd", Kind::F64, &[], vec("", 0, &refs(&pd))));
        // cmpsd by bytes: the mnemonic is also a string instruction
        let mut sd = bin(&["addsd", "subsd", "mulsd", "divsd", "minsd", "maxsd"]);
        sd.extend([".byte 0xf2, 0x0f, 0xc2, 0xd1, 0x02", ".byte 0xf2, 0x0f, 0xc2, 0xd1, 0x03", "andpd xmm2, xmm6\nsqrtsd xmm2, xmm2", "movsd xmm2, xmm1", "addsd xmm2, qword ptr [rdi + 40]", "minsd xmm2, xmm3", "maxsd xmm2, qword ptr [rdi + 16]", "mulsd xmm2, xmm3"].map(String::from));
        fams.push(fam("x64 sse sd comisd", Kind::F64, &[], vec(&comis("sd", "qword"), 2, &refs(&sd))));
        fams.push(fam(
            "x64 avx ps",
            Kind::F32,
            &["avx"],
            ymm(&["vaddps ymm2, ymm0, ymm1", "vmulps ymm2, ymm0, ymm1", "vminps ymm2, ymm0, ymm1", "vmaxps ymm2, ymm0, ymm3", "vcmpps ymm2, ymm0, ymm1, 1", "vdivps ymm2, ymm0, ymm1", "vandps ymm2, ymm0, ymm1", "vshufps ymm2, ymm0, ymm1, 0x1b"]),
        ));
        fams.push(fam(
            "x64 avx pd",
            Kind::F64,
            &["avx"],
            ymm(&["vaddpd ymm2, ymm0, ymm1", "vsubpd ymm2, ymm0, ymm1", "vmulpd ymm2, ymm0, ymm1", "vmaxpd ymm2, ymm0, ymm1", "vminpd ymm2, ymm0, ymm3", "vcmppd ymm2, ymm0, ymm1, 4", "vunpcklpd ymm2, ymm0, ymm1", "vaddsd xmm2, xmm0, xmm1"]),
        ));
        fams.push(fam(
            "x64 fma ps",
            Kind::F32,
            &["avx", "fma"],
            ymm(&["vfmadd132ps ymm2, ymm0, ymm3", "vfmadd213ps ymm2, ymm0, ymm3", "vfmadd231ps ymm2, ymm0, ymm3", "vfmsub231ps ymm2, ymm0, ymm3", "vfnmadd231ps ymm2, ymm0, ymm3", "vfnmsub231ps ymm2, ymm0, ymm3", "vfmadd231ss xmm2, xmm0, xmm3", "vfmadd213ps xmm2, xmm0, xmm3"]),
        ));
        fams.push(fam(
            "x64 fma pd",
            Kind::F64,
            &["avx", "fma"],
            ymm(&["vfmadd132pd ymm2, ymm0, ymm3", "vfmsub213pd ymm2, ymm0, ymm3", "vfnmadd231pd ymm2, ymm0, ymm3", "vfnmsub132pd ymm2, ymm0, ymm3", "vfmadd231sd xmm2, xmm0, xmm3", "vfmsub231sd xmm2, xmm0, xmm3", "vfmadd213pd xmm2, xmm0, xmm3", "vfnmadd213sd xmm2, xmm0, xmm3"]),
        ));
        fams
    }

    #[test]
    fn x64_integer_matches_silicon() {
        check(integer());
    }

    #[test]
    fn x64_vector_matches_silicon() {
        check(vector());
    }

    #[test]
    fn x64_float_matches_silicon() {
        check(float());
    }
}

// ---- AArch64 families: x0 is the input, x1 the output

#[cfg(all(unix, target_arch = "aarch64"))]
mod arm64 {
    use super::silicon::{check, fam, Family, Kind};

    const LOAD: &str = "ldp x2, x3, [x0]\nldp x4, x5, [x0, #16]\nldp x6, x7, [x0, #32]\n";
    const VLOAD: &str = "ldp q0, q1, [x0]\nldp q2, q3, [x0, #32]\n";
    /// Sets the flags from the inputs (C for adc / sbc; what an instruction that sets none
    /// leaves)
    const PRE: &str = "cmp x4, x5\n";
    const CONDS: [&str; 14] = ["eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le"];

    /// Z C N V as `cset` bytes from `at`
    fn flags(at: usize) -> String {
        ["eq", "cs", "mi", "vs"].iter().enumerate().map(|(i, c)| format!("cset w9, {c}\nstrb w9, [x1, #{}]\n", at + i)).collect()
    }

    /// Slot `k`: fresh inputs, `pre`, `op` writing x10, then x10 at 16k and the flags at 16k + 8
    fn slot(k: usize, pre: &str, op: &str, with_flags: bool) -> String {
        let f = if with_flags { flags(16 * k + 8) } else { String::new() };
        format!("{LOAD}{pre}{op}\nstr x10, [x1, #{}]\n{f}", 16 * k)
    }

    fn slots(ops: &[(&str, &str)], with_flags: bool) -> String {
        ops.iter().enumerate().map(|(k, &(pre, op))| slot(k, pre, op, with_flags)).collect()
    }

    /// v0..v3: the input; each op writes v16 (= v2 before it), stored at 16k
    fn vec(ops: &[&str]) -> String {
        let mut s = format!("{LOAD}{VLOAD}");
        for (k, op) in ops.iter().enumerate() {
            s += &format!("mov v16.16b, v2.16b\n{op}\nstr q16, [x1, #{}]\n", 16 * k);
        }
        s
    }

    /// `op` over the arrangement in every listed form: "add" with ["16b", "4s"] gives
    /// `add v16.16b, v0.16b, v1.16b`, ...
    fn three(op: &str, arrs: &[&str]) -> Vec<String> {
        arrs.iter().map(|a| format!("{op} v16.{a}, v0.{a}, v1.{a}")).collect()
    }

    fn refs(v: &[String]) -> Vec<&str> {
        v.iter().map(|s| s.as_str()).collect()
    }

    fn integer() -> Vec<Family> {
        let mut fams = Vec::new();
        fams.push(fam(
            "arm64 add sub flags",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "adds x10, x2, x3"),
                    ("", "subs x10, x2, x3"),
                    (PRE, "adcs x10, x2, x3"),
                    (PRE, "sbcs x10, x2, x3"),
                    ("", "adds w10, w2, w3"),
                    ("", "subs w10, w2, w3"),
                    (PRE, "adcs w10, w2, w3"),
                    (PRE, "sbcs w10, w2, w3"),
                    ("", "negs x10, x3"),
                    (PRE, "ngcs w10, w3"),
                    ("mov x10, x4\n", "cmn x2, x3"),
                    ("mov x10, x4\n", "cmp w2, #4095"),
                    ("", "adds x10, x2, #0x123"),
                    ("", "subs x10, x2, #1, lsl #12"),
                    ("", "adds x10, x2, x3, lsl #7"),
                    ("", "subs w10, w2, w3, asr #31"),
                ],
                true,
            ),
        ));
        fams.push(fam(
            "arm64 add sub shifted extended",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "add x10, x2, x3"),
                    ("", "sub x10, x2, x3"),
                    ("", "add x10, x2, x3, lsl #7"),
                    ("", "sub x10, x2, x3, asr #63"),
                    ("", "add x10, x2, w3, sxtw"),
                    ("", "sub x10, x2, w3, uxtb #2"),
                    ("", "add w10, w2, #4095"),
                    ("", "sub x10, x2, #1, lsl #12"),
                    ("", "add x10, x2, w3, sxth #1"),
                    ("", "sub w10, w2, w3, uxth #4"),
                    ("", "add x10, x2, x3, uxtx #3"),
                    (PRE, "adc x10, x2, x3"),
                    (PRE, "sbc w10, w2, w3"),
                    ("", "neg w10, w3, lsl #3"),
                    ("", "add w10, w2, w3, lsr #5"),
                    ("", "sub x10, x2, x3, lsr #1"),
                ],
                false,
            ),
        ));
        fams.push(fam(
            "arm64 logic",
            Kind::Int,
            &[],
            slots(
                &[
                    (PRE, "and x10, x2, x3"),
                    (PRE, "orr x10, x2, x3, lsl #3"),
                    (PRE, "eor x10, x2, x3, ror #17"),
                    (PRE, "bic x10, x2, x3, lsr #9"),
                    (PRE, "orn w10, w2, w3, asr #4"),
                    (PRE, "eon x10, x2, x3"),
                    (PRE, "ands x10, x2, x3"),
                    (PRE, "bics w10, w2, w3"),
                    (PRE, "and x10, x2, #0xff00ff00ff00ff00"),
                    (PRE, "orr w10, w2, #0x80000001"),
                    (PRE, "eor x10, x2, #0x5555555555555555"),
                    ("mov x10, x3\n", "tst x2, #1"),
                    (PRE, "ands w10, w2, #0xf0"),
                    (PRE, "mvn x10, x2"),
                    (PRE, "mov x10, x3"),
                    (PRE, "and w10, w2, w3, lsl #31"),
                ],
                true,
            ),
        ));
        fams.push(fam(
            "arm64 shifts bitfields",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "lsl x10, x2, x3"),
                    ("", "lsr x10, x2, x3"),
                    ("", "asr w10, w2, w3"),
                    ("", "ror x10, x2, x3"),
                    ("", "lsl x10, x2, #13"),
                    ("", "lsr w10, w2, #31"),
                    ("", "asr x10, x2, #1"),
                    ("", "ror x10, x2, #7"),
                    ("", "ubfx x10, x2, #8, #12"),
                    ("", "sbfx w10, w2, #3, #5"),
                    ("mov x10, x3\n", "bfi x10, x2, #16, #8"),
                    ("mov x10, x3\n", "bfxil w10, w2, #4, #7"),
                    ("", "extr x10, x2, x3, #17"),
                    ("", "extr w10, w2, w3, #5"),
                    ("", "sxtb x10, w2"),
                    ("", "uxth w10, w2"),
                ],
                false,
            ),
        ));
        fams.push(fam(
            "arm64 moves extends counts",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "movz x10, #0x1234, lsl #16"),
                    ("", "movn w10, #5"),
                    ("mov x10, x2\n", "movk x10, #0xbeef, lsl #48"),
                    ("", "mov x10, #-1"),
                    ("", "mov w10, #0x10000"),
                    ("", "sxtw x10, w2"),
                    ("", "sxtb w10, w3"),
                    ("", "sxth x10, w3"),
                    ("", "mov x10, #0x00ff00ff00ff00ff"),
                    ("", "adr x10, ."),
                    ("mov x10, x2\n", "movk w10, #0x8000, lsl #16"),
                    ("", "mov w10, w2"),
                    ("", "cls x10, x2"),
                    ("", "cls w10, w2"),
                    ("", "clz x10, x2"),
                    ("", "clz w10, w3"),
                ],
                false,
            ),
        ));
        fams.push(fam(
            "arm64 multiply divide",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "mul x10, x2, x3"),
                    ("", "madd x10, x2, x3, x4"),
                    ("", "msub x10, x2, x3, x4"),
                    ("", "mneg w10, w2, w3"),
                    ("", "umull x10, w2, w3"),
                    ("", "smull x10, w2, w3"),
                    ("", "umaddl x10, w2, w3, x4"),
                    ("", "smsubl x10, w2, w3, x4"),
                    ("", "umulh x10, x2, x3"),
                    ("", "smulh x10, x2, x3"),
                    ("", "udiv x10, x2, x3"),
                    ("", "sdiv x10, x2, x3"),
                    ("", "udiv w10, w2, w3"),
                    ("", "sdiv w10, w2, w3"),
                    ("", "mul w10, w2, w3"),
                    ("", "smaddl x10, w2, w3, x4"),
                ],
                false,
            ),
        ));
        fams.push(fam(
            "arm64 byte and bit order",
            Kind::Int,
            &[],
            slots(
                &[
                    ("", "rev x10, x2"),
                    ("", "rev w10, w2"),
                    ("", "rev16 x10, x2"),
                    ("", "rev16 w10, w2"),
                    ("", "rev32 x10, x2"),
                    ("", "rbit x10, x2"),
                    ("", "rbit w10, w2"),
                    ("", "uxtb w10, w2"),
                ],
                false,
            ),
        ));
        let mut cs = format!("{LOAD}cmp x2, x3\n");
        for (i, c) in CONDS.iter().enumerate() {
            cs += &format!("cset w9, {c}\nstrb w9, [x1, #{i}]\n");
        }
        for (k, op) in [
            "csel x10, x4, x5, lt",
            "csinc x10, x4, x5, ge",
            "csinv w10, w4, w5, hi",
            "csneg x10, x4, x5, ls",
            "csetm x10, gt",
            "cinc x10, x4, mi",
            "cneg w10, w4, vs",
            "csel x10, x2, x3, al",
            "csel x10, x2, x3, nv",
        ]
        .iter()
        .enumerate()
        {
            cs += &format!("{op}\nstr x10, [x1, #{}]\n", 16 * (k + 1));
        }
        for (k, op) in ["ccmp x2, x3, #4, ne", "ccmn w2, #5, #2, ge", "ccmp x4, #31, #0, hi"].iter().enumerate() {
            cs += &format!("cmp x4, x5\n{op}\n{}", flags(16 * (10 + k)));
        }
        cs += "cmp w2, w3\n";
        for (i, c) in CONDS.iter().enumerate() {
            cs += &format!("cset w9, {c}\nstrb w9, [x1, #{}]\n", 208 + i);
        }
        fams.push(fam("arm64 conditions select compare", Kind::Int, &[], cs));
        // five conditional branches each (32 paths), a loop with a constant trip count, a branch
        // over a trap
        let setters = ["cmp x2, x3", "cmp w2, w3", "adds x9, x2, x3", "subs w9, w6, w7"];
        let tests = ["cbz x4,", "cbnz w4,", "tbz x5, #63,", "tbnz w5, #3,"];
        for (n, conds) in [["eq", "ne", "cs", "cc"], ["mi", "pl", "vs", "vc"], ["hi", "ls", "ge", "lt"], ["gt", "le", "al", "nv"]].iter().enumerate() {
            let mut s = format!("{LOAD}mov x10, #0\n");
            for (j, c) in conds.iter().enumerate() {
                s += &format!("{}\nb.{c} {}f\norr x10, x10, #{}\n{}:\n", setters[j], 10 + j, 1 << j, 10 + j);
            }
            s += &format!("{} 14f\norr x10, x10, #16\n14:\n", tests[n]);
            s += "str x10, [x1]\nmov w11, #5\nmov x12, #0\n20:\nadd x12, x12, x2\nsubs w11, w11, #1\nb.ne 20b\nstr x12, [x1, #8]\nb 21f\nbrk #0\n21:\n";
            fams.push(fam(format!("arm64 branches {}", n), Kind::Int, &[], s));
        }
        let store = |at: usize| format!("str x10, [x1, #{at}]\n");
        let mut ld = LOAD.to_string();
        for (k, op) in [
            "ldr x10, [x0, #8]",
            "ldr w10, [x0, #4]",
            "ldrh w10, [x0, #6]",
            "ldrb w10, [x0, #7]",
            "ldrsb x10, [x0, #3]",
            "ldrsh w10, [x0, #10]",
            "ldrsw x10, [x0, #12]",
            "ldrsb w10, [x0, #63]",
            "ldur x10, [x0, #3]",
            "add x9, x0, #32\nldur x10, [x9, #-5]",
            "and x11, x2, #7\nldr x10, [x0, x11, lsl #3]",
            "and w11, w2, #15\nldr w10, [x0, w11, uxtw #2]",
        ]
        .iter()
        .enumerate()
        {
            ld += &format!("{op}\n{}", store(8 * k));
        }
        ld += "add x9, x0, #8\nldr x10, [x9, #8]!\nsub x11, x9, x0\nstr x10, [x1, #96]\nstr x11, [x1, #104]\n";
        ld += "add x9, x0, #8\nldr x10, [x9], #16\nsub x11, x9, x0\nstr x10, [x1, #112]\nstr x11, [x1, #120]\n";
        ld += "ldp x10, x11, [x0, #16]\nstp x10, x11, [x1, #128]\n";
        ld += "ldp w10, w11, [x0, #40]\nstr x10, [x1, #144]\nstr x11, [x1, #152]\n";
        ld += "ldpsw x10, x11, [x0, #48]\nstp x10, x11, [x1, #160]\n";
        ld += "and x11, x2, #31\nldrh w10, [x0, x11]\nstr x10, [x1, #176]\n";
        ld += "ldrsh x10, [x0, #62]\nstr x10, [x1, #184]\n";
        ld += "add x9, x0, #64\nldp x10, x11, [x9, #-16]!\nsub x12, x9, x0\nstp x10, x11, [x1, #192]\nstr x12, [x1, #208]\n";
        ld += "and w11, w3, #31\nldr x10, [x0, w11, sxtw]\nstr x10, [x1, #216]\n";
        fams.push(fam("arm64 loads", Kind::Int, &[], ld));
        let mut st = LOAD.to_string();
        st += "str x2, [x1]\nstr w3, [x1, #12]\nstrh w4, [x1, #18]\nstrb w5, [x1, #23]\nstur x6, [x1, #27]\n";
        st += "add x9, x1, #40\nstur w7, [x9, #-3]\nstp x2, x3, [x1, #48]\nstp w4, w5, [x1, #68]\n";
        st += "and x11, x2, #7\nstr x3, [x1, x11, lsl #3]\n";
        st += "add x9, x1, #96\nstr x4, [x9, #8]!\nstr x5, [x9], #8\nsub x10, x9, x1\nstr x10, [x1, #128]\n";
        st += "add x9, x1, #144\nstp x6, x7, [x9, #-8]!\nstp x2, x3, [x9], #16\nsub x10, x9, x1\nstr x10, [x1, #200]\n";
        st += "stp x29, x30, [sp, #-32]!\nmov x29, sp\nstr x2, [sp, #16]\nldr x10, [sp, #16]\nldp x29, x30, [sp], #32\nstr x10, [x1, #208]\n";
        st += "sub sp, sp, #64\nstp x3, x4, [sp, #16]\nldp x10, x11, [sp, #16]\nadd sp, sp, #64\nstp x11, x10, [x1, #216]\n";
        st += "and w11, w3, #7\nstr w4, [x1, w11, uxtw #2]\nstrb w2, [x1, #255]\n";
        fams.push(fam("arm64 stores stack", Kind::Int, &[], st));
        let mut sv = LOAD.to_string();
        sv += "ldr q16, [x0]\nstr q16, [x1]\nldr d17, [x0, #8]\nstr q17, [x1, #16]\nldr s18, [x0, #4]\nstr q18, [x1, #32]\n";
        sv += "ldp q19, q20, [x0, #16]\nstp q19, q20, [x1, #48]\nldp d21, d22, [x0, #40]\nstp q21, q22, [x1, #80]\n";
        sv += "ldp s23, s24, [x0, #56]\nstp q23, q24, [x1, #112]\nldur q25, [x0, #1]\nstr q25, [x1, #144]\n";
        sv += "str d16, [x1, #160]\nstr s17, [x1, #172]\nstur q16, [x1, #177]\n";
        sv += "and x11, x2, #3\nldr q26, [x0, x11, lsl #4]\nstr q26, [x1, #208]\nstp d16, d17, [x1, #240]\n";
        fams.push(fam("arm64 simd loads stores", Kind::Int, &[], sv));
        fams
    }

    fn neon() -> Vec<Family> {
        let mut fams = Vec::new();
        let mut arith = three("add", &["16b", "8h", "4s", "2d"]);
        arith.extend(three("sub", &["16b", "8h", "4s", "2d"]));
        arith.extend(three("mul", &["16b", "8h", "4s"]));
        arith.extend(three("mla", &["4s"]));
        arith.extend(three("mls", &["8h"]));
        arith.extend(three("add", &["8b"]));
        arith.extend(three("sub", &["2s"]));
        arith.extend(three("mul", &["4h"]));
        fams.push(fam("arm64 neon add sub mul", Kind::Int, &[], vec(&refs(&arith))));
        let mut logic: Vec<String> = ["and", "orr", "eor", "bic", "orn", "bsl", "bit", "bif"].iter().flat_map(|op| three(op, &["16b"])).collect();
        logic.extend(three("cmeq", &["16b"]));
        logic.extend(three("cmgt", &["8h"]));
        logic.extend(three("cmge", &["4s"]));
        logic.extend(three("cmhi", &["2d"]));
        logic.extend(three("cmhs", &["16b"]));
        logic.extend(three("cmtst", &["4s"]));
        logic.extend(["cmeq v16.4s, v0.4s, #0", "cmlt v16.8h, v0.8h, #0"].map(String::from));
        fams.push(fam("arm64 neon logic compare", Kind::Int, &[], vec(&refs(&logic))));
        let mut mm = three("smin", &["16b"]);
        mm.extend(three("smax", &["8h"]));
        mm.extend(three("umin", &["4s"]));
        mm.extend(three("umax", &["16b"]));
        mm.extend(three("addp", &["4s", "16b"]));
        mm.extend(three("smaxp", &["8h"]));
        mm.extend(three("uminp", &["4s"]));
        mm.extend(three("umaxp", &["16b"]));
        mm.extend(three("sminp", &["4s"]));
        mm.extend(["abs v16.16b, v0.16b", "neg v16.8h, v0.8h", "not v16.16b, v0.16b", "rbit v16.16b, v0.16b", "cnt v16.16b, v0.16b", "abs v16.2d, v0.2d"].map(String::from));
        fams.push(fam("arm64 neon min max pairwise unary", Kind::Int, &[], vec(&refs(&mm))));
        let mut perm = three("zip1", &["16b"]);
        perm.extend(three("zip2", &["8h"]));
        perm.extend(three("uzp1", &["4s"]));
        perm.extend(three("uzp2", &["2d"]));
        perm.extend(three("trn1", &["16b"]));
        perm.extend(three("trn2", &["4s"]));
        perm.extend(three("zip1", &["2s"]));
        perm.extend(
            [
                "ext v16.16b, v0.16b, v1.16b, #3",
                "ext v16.8b, v0.8b, v1.8b, #5",
                "tbl v16.16b, {v0.16b}, v1.16b",
                "movi v20.16b, #0x1f\nand v21.16b, v1.16b, v20.16b\ntbl v16.16b, {v0.16b, v1.16b}, v21.16b",
                "tbx v16.16b, {v0.16b}, v1.16b",
                "rev64 v16.16b, v0.16b",
                "rev32 v16.8h, v0.8h",
                "rev16 v16.16b, v0.16b",
                "movi v20.16b, #0x0f\nand v21.16b, v3.16b, v20.16b\ntbl v16.8b, {v0.16b}, v21.8b",
            ]
            .map(String::from),
        );
        fams.push(fam("arm64 neon permutes tables", Kind::Int, &[], vec(&refs(&perm))));
        fams.push(fam(
            "arm64 neon widen reduce",
            Kind::Int,
            &[],
            vec(&[
                "uaddlp v16.8h, v0.16b",
                "saddlp v16.4s, v0.8h",
                "uaddl v16.8h, v0.8b, v1.8b",
                "saddl2 v16.4s, v0.8h, v1.8h",
                "umull v16.2d, v0.2s, v1.2s",
                "smull2 v16.8h, v0.16b, v1.16b",
                "umlal v16.4s, v0.4h, v1.4h",
                "usubl2 v16.2d, v0.4s, v1.4s",
                "addv b16, v0.16b",
                "addv h16, v0.8h",
                "addv s16, v0.4s",
                "umaxv b16, v0.16b",
                "uminv h16, v0.8h",
                "smaxv s16, v0.4s",
                "sminv b16, v0.8b",
                "uaddlv h16, v0.16b",
            ]),
        ));
        fams.push(fam(
            "arm64 neon dup insert immediate",
            Kind::Int,
            &[],
            vec(&[
                "dup v16.16b, w2",
                "dup v16.4s, w3",
                "dup v16.2d, x4",
                "dup v16.8h, v0.h[3]",
                "dup v16.2d, v1.d[1]",
                "ins v16.s[1], w2",
                "ins v16.b[15], v0.b[2]",
                "fmov d16, x2",
                "fmov v16.d[1], x3",
                "fmov s16, w4",
                "movi v16.16b, #0x5a",
                "movi v16.4s, #0x12, lsl #8",
                "mvni v16.8h, #0x34",
                "movi d16, #0xff00ff00ff00ff00",
                "movi v16.2d, #0xffffffff00000000",
                "orr v16.4s, #0x1, lsl #16",
            ]),
        ));
        let mut gen = format!("{LOAD}{VLOAD}");
        for (k, op) in ["umov w10, v0.b[5]", "smov x10, v0.h[3]", "mov x10, v0.d[1]", "smov w10, v1.b[15]", "umov w10, v1.h[7]", "smov x10, v1.s[2]", "fmov x10, d1", "fmov w10, s0", "mov w10, v2.s[3]"].iter().enumerate() {
            gen += &format!("mov x10, x5\n{op}\nstr x10, [x1, #{}]\n", 16 * k);
        }
        for (k, op) in ["bic v16.8h, #0x7f", "fmov v16.4s, #1.5", "fmov v16.2d, #-0.25", "dup d16, v1.d[1]", "mov v16.16b, v0.16b", "mov s16, v1.s[2]"].iter().enumerate() {
            gen += &format!("mov v16.16b, v2.16b\n{op}\nstr q16, [x1, #{}]\n", 16 * (9 + k));
        }
        fams.push(fam("arm64 neon to general and moves", Kind::Int, &[], gen));
        fams.push(fam(
            "arm64 neon shifts narrow",
            Kind::Int,
            &[],
            vec(&[
                "shl v16.16b, v0.16b, #3",
                "shl v16.2d, v0.2d, #63",
                "ushr v16.8h, v0.8h, #15",
                "ushr v16.4s, v0.4s, #32",
                "sshr v16.16b, v0.16b, #8",
                "sshr v16.2d, v0.2d, #1",
                "ssra v16.4s, v0.4s, #3",
                "usra v16.8h, v0.8h, #9",
                "sshll v16.8h, v0.8b, #2",
                "ushll2 v16.4s, v0.8h, #7",
                "sxtl v16.2d, v0.2s",
                "uxtl2 v16.8h, v0.16b",
                "shl v16.8b, v0.8b, #7",
                "ushr v16.2s, v0.2s, #1",
                "xtn v16.8b, v0.8h",
                "xtn2 v16.4s, v0.2d",
            ]),
        ));
        fams.push(fam(
            "arm64 neon dot product",
            Kind::Int,
            &["dotprod"],
            vec(&["sdot v16.4s, v0.16b, v1.16b", "udot v16.4s, v0.16b, v1.16b", "sdot v16.2s, v0.8b, v1.8b", "udot v16.2s, v0.8b, v1.8b"]),
        ));
        fams
    }

    fn float() -> Vec<Family> {
        let mut fams = Vec::new();
        for (kind, a) in [(Kind::F32, "4s"), (Kind::F64, "2d")] {
            let mut ops: Vec<String> = ["fadd", "fsub", "fmul", "fdiv", "fmax", "fmin", "fmaxnm", "fminnm", "fmla", "fmls", "fcmeq", "fcmge", "fcmgt", "faddp"].iter().flat_map(|op| three(op, &[a])).collect();
            ops.push(format!("fabs v16.{a}, v0.{a}"));
            ops.push(format!("fabs v17.{a}, v0.{a}\nfsqrt v16.{a}, v17.{a}"));
            fams.push(fam(format!("arm64 neon float {a}"), kind, &[], vec(&refs(&ops))));
        }
        for (kind, r) in [(Kind::F32, "s"), (Kind::F64, "d")] {
            let mut s = format!("{LOAD}{VLOAD}fcmp {r}0, {r}1\n{}fcmpe {r}1, {r}2\n{}", flags(0), flags(4));
            s += &format!("fcmp {r}0, #0.0\n{}", flags(8));
            let mut ops: Vec<String> = ["fadd", "fsub", "fmul", "fdiv", "fmax", "fmin", "fmaxnm", "fminnm", "fnmul"].iter().map(|op| format!("{op} {r}16, {r}0, {r}1")).collect();
            ops.push(format!("fneg {r}16, {r}0"));
            ops.push(format!("fabs {r}17, {r}0\nfsqrt {r}16, {r}17"));
            ops.extend(["fmadd", "fmsub", "fnmadd", "fnmsub"].iter().map(|op| format!("{op} {r}16, {r}0, {r}1, {r}2")));
            for (k, op) in ops.iter().enumerate() {
                s += &format!("mov v16.16b, v3.16b\n{op}\nstr q16, [x1, #{}]\n", 16 * (k + 1));
            }
            fams.push(fam(format!("arm64 float scalar {r}"), kind, &[], s));
            let mut m = format!("{LOAD}{VLOAD}");
            for (k, op) in [
                format!("fcmp {r}0, {r}1\nfcsel {r}16, {r}0, {r}1, gt"),
                format!("fcmp {r}0, {r}1\nfcsel {r}16, {r}2, {r}3, vs"),
                format!("fmov {r}16, {r}0"),
                format!("fmov {r}16, #-2.5"),
                format!("fmov {r}16, #0.125"),
                format!("fabs {r}16, {r}1"),
                format!("fcmp {r}2, {r}3\nfcsel {r}16, {r}0, {r}1, ls"),
            ]
            .iter()
            .enumerate()
            {
                m += &format!("mov v16.16b, v3.16b\n{op}\nstr q16, [x1, #{}]\n", 16 * k);
            }
            fams.push(fam(format!("arm64 float select move {r}"), kind, &[], m));
        }
        fams
    }

    #[test]
    fn arm64_integer_matches_silicon() {
        check(integer());
    }

    #[test]
    fn arm64_neon_matches_silicon() {
        check(neon());
    }

    #[test]
    fn arm64_float_matches_silicon() {
        check(float());
    }
}
