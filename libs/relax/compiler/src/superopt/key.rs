//! The superoptimiser's identities: the durable key of a function's verified Tier-4 code, the
//! float policy it was verified under, the host CPU features it may use, and the ABI contract
//! the oracle and the verifier both read.
//!
//! A [`SuperoptKey`] names *what the code computes and how it is called*, never *who built it*:
//! the fn's canonical path, a hash of its body text, a hash of its ABI, the target arch, the
//! CPU feature set and the float policy. No `codegen_id`, no store format, no checkout path:
//! a Relax upgrade, a `cargo clean` or a second checkout of the same source finds the same key,
//! and an edit of the body, a signature change or another CPU misses it.

/// The durable key of a superoptimised fn (SHA-256 of its parts, first 16 bytes).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct SuperoptKey(pub u128);

impl SuperoptKey {
    /// 32 lowercase hex digits (the entry's file name).
    pub fn hex(&self) -> String {
        format!("{:032x}", self.0)
    }

    pub fn from_hex(s: &str) -> Option<SuperoptKey> {
        (s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| u128::from_str_radix(s, 16).ok().map(SuperoptKey)).flatten()
    }
}

/// How exactly a candidate's float results must match the baseline's.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FloatPolicy {
    /// bit for bit (the default: Rust's semantics)
    ExactIeee,
    /// within `max_ulp` units in the last place (an explicit opt-in: reassociated sums, FMA)
    FastMath { max_ulp: u32 },
}

impl FloatPolicy {
    pub fn from_env() -> Self {
        std::env::var("RELAX_SUPEROPT_FAST_MATH_ULP").ok().and_then(|v| v.trim().parse().ok())
            .map_or(Self::ExactIeee, |max_ulp| Self::FastMath { max_ulp })
    }

    pub fn text(&self) -> String {
        match self {
            FloatPolicy::ExactIeee => "exact".to_string(),
            FloatPolicy::FastMath { max_ulp } => format!("fast:{}", max_ulp),
        }
    }

    pub fn parse(s: &str) -> Option<FloatPolicy> {
        match s {
            "exact" => Some(FloatPolicy::ExactIeee),
            _ => s.strip_prefix("fast:").and_then(|n| n.parse().ok()).map(|max_ulp| FloatPolicy::FastMath { max_ulp }),
        }
    }
}

/// The CPU features code may use: the host's, detected at run time, sorted by name.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct CpuFeatures {
    pub arch: String,
    pub features: Vec<String>,
}

impl CpuFeatures {
    pub fn new(arch: &str, features: &[&str]) -> CpuFeatures {
        let mut f: Vec<String> = features.iter().map(|s| s.to_string()).collect();
        f.sort();
        f.dedup();
        CpuFeatures { arch: arch.to_string(), features: f }
    }

    /// This machine's features (std's run-time detection).
    pub fn host() -> CpuFeatures {
        let mut f: Vec<&str> = Vec::new();
        #[cfg(target_arch = "aarch64")]
        {
            macro_rules! probe { ($($n:tt),*) => { $( if std::arch::is_aarch64_feature_detected!($n) { f.push($n); } )* } }
            probe!("neon", "fp16", "dotprod", "lse", "crc", "aes", "sha2", "rdm", "i8mm", "bf16");
        }
        #[cfg(target_arch = "x86_64")]
        {
            macro_rules! probe { ($($n:tt),*) => { $( if std::arch::is_x86_feature_detected!($n) { f.push($n); } )* } }
            probe!("sse2", "sse3", "ssse3", "sse4.1", "sse4.2", "popcnt", "avx", "avx2", "fma", "bmi1", "bmi2", "lzcnt", "f16c", "avx512f");
        }
        CpuFeatures::new(host_arch(), &f)
    }

    /// The canonical feature string (`"dotprod,fp16,lse,neon"`).
    pub fn canonical(&self) -> String {
        self.features.join(",")
    }

    /// Whether every feature in `required` is here.
    pub fn covers(&self, required: &[String]) -> bool {
        required.iter().all(|r| self.features.iter().any(|f| f == r))
    }
}

/// The host arch's name as entries and prompts spell it.
pub fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

/// A buffer element's type.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Elem {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl Elem {
    pub fn size(self) -> usize {
        match self {
            Elem::U8 | Elem::I8 => 1,
            Elem::U16 | Elem::I16 => 2,
            Elem::U32 | Elem::I32 | Elem::F32 => 4,
            Elem::U64 | Elem::I64 | Elem::F64 => 8,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Elem::U8 => "u8",
            Elem::U16 => "u16",
            Elem::U32 => "u32",
            Elem::U64 => "u64",
            Elem::I8 => "i8",
            Elem::I16 => "i16",
            Elem::I32 => "i32",
            Elem::I64 => "i64",
            Elem::F32 => "f32",
            Elem::F64 => "f64",
        }
    }

    pub fn parse(s: &str) -> Option<Elem> {
        Some(match s {
            "u8" => Elem::U8,
            "u16" => Elem::U16,
            "u32" => Elem::U32,
            "u64" | "usize" => Elem::U64,
            "i8" => Elem::I8,
            "i16" => Elem::I16,
            "i32" => Elem::I32,
            "i64" | "isize" => Elem::I64,
            "f32" => Elem::F32,
            "f64" => Elem::F64,
            _ => return None,
        })
    }

    pub fn is_float(self) -> bool {
        matches!(self, Elem::F32 | Elem::F64)
    }
}

/// What a parameter or the result is, as the calling convention and the verifier see it.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum AbiClass {
    /// an integer of `bits` (bool: 8 unsigned), passed extended to 64 bits
    Int { bits: u8, signed: bool },
    F32,
    F64,
    /// a pointer to `elem`s whose count another parameter gives (`LenOf` naming this one);
    /// `mutable`: the fn may write them (they are compared after the call)
    Buf { elem: Elem, mutable: bool },
    /// the element count of the `Buf` parameter at this index
    LenOf(u8),
    /// a pointer the verifier cannot make inputs for (no superoptimisation of such fns)
    Opaque,
}

impl AbiClass {
    fn tag(&self) -> String {
        match self {
            AbiClass::Int { bits, signed } => format!("{}{}", if *signed { "i" } else { "u" }, bits),
            AbiClass::F32 => "f32".to_string(),
            AbiClass::F64 => "f64".to_string(),
            AbiClass::Buf { elem, mutable } => format!("buf{}:{}", if *mutable { "_mut" } else { "" }, elem.name()),
            AbiClass::LenOf(i) => format!("len_of:{}", i),
            AbiClass::Opaque => "opaque".to_string(),
        }
    }

    fn is_float(&self) -> bool {
        matches!(self, AbiClass::F32 | AbiClass::F64)
    }
}

/// One parameter: its name and Rust type (for the prompt), its class and its register.
#[derive(Clone, PartialEq, Debug)]
pub struct AbiParam {
    pub name: String,
    pub rust_ty: String,
    pub class: AbiClass,
    /// A shared UTF-8 slice, with a byte count.
    pub is_str: bool,
    /// the register the convention assigns it (`x0`, `d1`, `rdi`, `xmm0`)
    pub reg: String,
    /// inclusive bounds of the values the verifier tries (an integer that bounds a loop):
    /// None = the class's whole range
    pub range: Option<(i64, i64)>,
}

/// A symbol the candidate may name as `@SYM_<n>` (n = its index in the contract's table).
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct StableSymRef {
    /// `@SYM_<n>`
    pub placeholder: String,
    /// the stable name it links to (a fn's canonical path, or a host symbol)
    pub symbol_name: String,
    /// `SYM_CALL` / `SYM_ADDR`
    pub kind: u8,
}

/// The candidate calls the symbol (`bl @SYM_0` / `call @SYM_0`): a slot's thunk in the JIT.
pub const SYM_CALL: u8 = 0;
/// The candidate takes the symbol's address (a fn pointer value).
pub const SYM_ADDR: u8 = 1;

impl StableSymRef {
    pub fn new(index: usize, symbol_name: &str, kind: u8) -> StableSymRef {
        StableSymRef { placeholder: format!("@SYM_{}", index), symbol_name: symbol_name.to_string(), kind }
    }
}

/// The calling contract a candidate must keep: where each parameter comes in and the result
/// goes out, which registers it must preserve, the layouts of what pointers point to, and the
/// only symbols it may name.
#[derive(Clone, PartialEq, Debug)]
pub struct AbiContract {
    /// `aapcs64` / `sysv64`
    pub conv: String,
    pub params: Vec<AbiParam>,
    /// None: returns nothing
    pub ret: Option<AbiParam>,
    /// the result goes to memory the caller passes (x8 / rdi): not supported by the verifier
    pub sret: bool,
    pub callee_saved: Vec<String>,
    /// `Name { field: ty @ offset, .. } size N align A` lines for the pointed-to structs
    pub struct_layouts: Vec<String>,
    pub allowed_syms: Vec<StableSymRef>,
}

/// The registers the host convention passes integer and float arguments in, and returns them in.
pub fn arg_regs() -> (&'static [&'static str], &'static [&'static str], &'static str, &'static str) {
    if cfg!(target_arch = "aarch64") {
        (&["x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7"], &["d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7"], "x0", "d0")
    } else {
        (&["rdi", "rsi", "rdx", "rcx", "r8", "r9"], &["xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7"], "rax", "xmm0")
    }
}

/// The callee-saved registers of the host convention the verifier poisons and checks.
pub fn callee_saved_regs() -> Vec<String> {
    let r: &[&str] = if cfg!(target_arch = "aarch64") {
        &["x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26", "x27", "x28", "x29", "sp", "d8", "d9", "d10", "d11", "d12", "d13", "d14", "d15"]
    } else {
        &["rbx", "rbp", "r12", "r13", "r14", "r15", "rsp"]
    };
    r.iter().map(|s| s.to_string()).collect()
}

impl AbiContract {
    /// A contract over the host convention: `params` as (name, Rust type, class), registers
    /// assigned in order. Err: more arguments than registers (stack arguments are not supported).
    pub fn host(params: &[(&str, &str, AbiClass)], ret: Option<(&str, AbiClass)>, allowed_syms: Vec<StableSymRef>) -> Result<AbiContract, String> {
        let (iregs, fregs, iret, fret) = arg_regs();
        let (mut ni, mut nf) = (0usize, 0usize);
        let mut out = Vec::new();
        for (name, ty, class) in params {
            let reg = if class.is_float() {
                nf += 1;
                *fregs.get(nf - 1).ok_or_else(|| format!("parameter `{}`: more float arguments than registers", name))?
            } else {
                ni += 1;
                *iregs.get(ni - 1).ok_or_else(|| format!("parameter `{}`: more integer arguments than registers", name))?
            };
            out.push(AbiParam { name: name.to_string(), rust_ty: ty.to_string(), is_str: *ty == "&str", class: class.clone(), reg: reg.to_string(), range: None });
        }
        for (i, p) in out.iter().enumerate() {
            if let AbiClass::LenOf(b) = p.class {
                if !matches!(out.get(b as usize).map(|q| &q.class), Some(AbiClass::Buf { .. })) {
                    return Err(format!("parameter {} is the length of parameter {}, which is no buffer", i, b));
                }
            }
        }
        let ret = ret.map(|(ty, class)| {
            let reg = if class.is_float() { fret } else { iret };
            AbiParam { name: "ret".to_string(), rust_ty: ty.to_string(), is_str: false, class, reg: reg.to_string(), range: None }
        });
        Ok(AbiContract {
            conv: if cfg!(target_arch = "aarch64") { "aapcs64" } else { "sysv64" }.to_string(),
            params: out,
            ret,
            sret: false,
            callee_saved: callee_saved_regs(),
            struct_layouts: Vec::new(),
            allowed_syms,
        })
    }

    /// Sets the value range the verifier tries for parameter `i`.
    pub fn with_range(mut self, i: usize, lo: i64, hi: i64) -> AbiContract {
        self.params[i].range = Some((lo, hi));
        self
    }

    /// The hash of everything about the contract a caller depends on (names excluded: they
    /// change no machine code; so are the verifier's value ranges, which are no ABI).
    pub fn sig_hash(&self) -> u128 {
        let mut h = KeyHasher::new("relax-superopt-abi-v1");
        h.field("conv", self.conv.as_bytes());
        for p in &self.params {
            h.field("param", format!("{}|{}|{}", p.rust_ty, p.class.tag(), p.reg).as_bytes());
        }
        match &self.ret {
            Some(r) => h.field("ret", format!("{}|{}|{}", r.rust_ty, r.class.tag(), r.reg).as_bytes()),
            None => h.field("ret", b"()"),
        }
        h.field("sret", &[self.sret as u8]);
        for l in &self.struct_layouts {
            h.field("layout", l.as_bytes());
        }
        for s in &self.allowed_syms {
            h.field("sym", format!("{}|{}|{}", s.placeholder, s.symbol_name, s.kind).as_bytes());
        }
        h.finish128()
    }

    /// Whether the verifier can make inputs for every parameter (no opaque pointer, no sret).
    pub fn verifiable(&self) -> bool {
        !self.sret && !self.params.iter().any(|p| p.class == AbiClass::Opaque) && self.ret.as_ref().is_none_or(|r| matches!(r.class, AbiClass::Int { .. } | AbiClass::F32 | AbiClass::F64))
    }

    /// The contract as the prompt states it.
    pub fn describe(&self) -> String {
        let mut s = format!("calling convention: {}\n", self.conv);
        for (i, p) in self.params.iter().enumerate() {
            s += &format!("  param {} `{}: {}` in {} ({})", i, p.name, p.rust_ty, p.reg, p.class.tag());
            if let AbiClass::Buf { elem, mutable } = p.class {
                s += &format!(", non-null, align_of::<{}>() = {} bytes", elem.name(), elem.size());
                s += if mutable { ", exclusive (noalias)" } else { ", read-only, may alias other shared buffers" };
                if p.is_str { s += ", valid UTF-8"; }
            }
            if let Some((lo, hi)) = p.range {
                s += &format!(", values {}..={}", lo, hi);
            }
            s.push('\n');
        }
        match &self.ret {
            Some(r) => s += &format!("  returns `{}` in {} ({})\n", r.rust_ty, r.reg, r.class.tag()),
            None => s += "  returns nothing\n",
        }
        s += &format!("  callee-saved (must hold the same values on return): {}\n", self.callee_saved.join(", "));
        for l in &self.struct_layouts {
            s += &format!("  layout: {}\n", l);
        }
        if self.allowed_syms.is_empty() {
            s += "  allowed symbols: none (pure leaf: no calls, symbol references or global side effects; write only to mutable buffers and private stack)\n";
        } else {
            for sym in &self.allowed_syms {
                s += &format!("  allowed symbol {} = {} ({})\n", sym.placeholder, sym.symbol_name, if sym.kind == SYM_CALL { "call target" } else { "address" });
            }
        }
        s
    }
}

/// A SHA-256 over length-prefixed tagged fields: deterministic across Relax versions.
pub(crate) struct KeyHasher(Vec<u8>);

impl KeyHasher {
    pub(crate) fn new(domain: &str) -> KeyHasher {
        let mut h = KeyHasher(Vec::new());
        h.field("domain", domain.as_bytes());
        h
    }

    pub(crate) fn field(&mut self, tag: &str, bytes: &[u8]) {
        self.0.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        self.0.extend_from_slice(tag.as_bytes());
        self.0.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.0.extend_from_slice(bytes);
    }

    pub(crate) fn finish128(&self) -> u128 {
        let d = relax_base::sha256::sha256(&self.0);
        u128::from_be_bytes(d[..16].try_into().unwrap())
    }
}

/// A SHA-256 based hash of a text (a JIT slot's key takes a semantic hash instead,
/// `jit_link`).
pub fn source_hash(text: &str) -> u128 {
    let mut h = KeyHasher::new("relax-superopt-source-v1");
    h.field("text", text.as_bytes());
    h.finish128()
}

/// The durable key: canonical fn path, body source hash, ABI hash, arch, CPU features, float
/// policy. Deliberately nothing about the compiler or the checkout.
pub fn compute_superopt_key(canonical_fn: &str, orig_source_hash: u128, abi_sig_hash: u128, target_arch: &str, cpu_features: &str, float_policy: FloatPolicy) -> SuperoptKey {
    let mut h = KeyHasher::new("relax-superopt-key-v1");
    h.field("fn", canonical_fn.as_bytes());
    h.field("source", &orig_source_hash.to_le_bytes());
    h.field("abi", &abi_sig_hash.to_le_bytes());
    h.field("arch", target_arch.as_bytes());
    h.field("cpu", cpu_features.as_bytes());
    h.field("float", float_policy.text().as_bytes());
    SuperoptKey(h.finish128())
}
