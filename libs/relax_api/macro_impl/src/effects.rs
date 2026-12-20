// Shared by the stock attribute macros and relax-base. The input is one string per
// token, so punctuation inside a reason never participates in argument parsing.

/// Lock acquisitions are ordered by increasing rank, including both endpoints.
pub type LockRank = u8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EffectBits(pub u32);

macro_rules! effect_bits {
    ($($bit:ident = $n:literal => $name:literal),+ $(,)?) => {
        impl EffectBits {
            $(pub const $bit: Self = Self(1 << $n);)+
            pub const ALL: Self = Self(0 $(| Self::$bit.0)+);

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$bit => $name,)+
                    _ => "effects",
                }
            }

            fn named(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$bit),)+
                    _ => None,
                }
            }
        }
    };
}

effect_bits! {
    ALLOC = 0 => "alloc",
    DEALLOC = 1 => "dealloc",
    LOCK = 2 => "lock",
    BLOCKING_WAIT = 3 => "blocking_wait",
    FS_IO = 4 => "fs_io",
    NET_IO = 5 => "net_io",
    PROC_IO = 6 => "proc_io",
    CLOCK_ENV = 7 => "clock_env",
    GLOBAL_MUT = 8 => "global_mut",
    PANIC = 9 => "panic",
    UNSAFE_OP = 10 => "unsafe_op",
    UNBOUNDED_LOOP = 11 => "unbounded_loop",
    INDIRECT_OPEN = 12 => "indirect_open",
    INLINE_ASM = 13 => "inline_asm",
}

impl EffectBits {
    pub const NONE: Self = Self(0);
    pub const NO_ALLOC: Self = Self(Self::ALLOC.0 | Self::DEALLOC.0);
    pub const NO_LOCK: Self = Self(Self::LOCK.0 | Self::BLOCKING_WAIT.0);
    pub const NO_IO: Self = Self(Self::FS_IO.0 | Self::NET_IO.0 | Self::PROC_IO.0);
    pub const PURE: Self = Self(Self::NO_IO.0 | Self::CLOCK_ENV.0 | Self::GLOBAL_MUT.0 | Self::NO_LOCK.0);
    pub const IRQ_CONTEXT: Self = Self(Self::NO_ALLOC.0 | Self::NO_IO.0 | Self::UNBOUNDED_LOOP.0);
    pub const RT_AUDIO: Self = Self(Self::IRQ_CONTEXT.0 | Self::NO_LOCK.0 | Self::PANIC.0);
    pub const UI_THREAD: Self = Self(Self::BLOCKING_WAIT.0 | Self::NO_IO.0);

    pub const fn is_empty(self) -> bool { self.0 == 0 }
    pub const fn contains(self, bits: Self) -> bool { self.0 & bits.0 == bits.0 }
    pub const fn intersects(self, bits: Self) -> bool { self.0 & bits.0 != 0 }
}

impl std::ops::BitOr for EffectBits {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
}

impl std::ops::BitAnd for EffectBits {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self { Self(self.0 & rhs.0) }
}

impl std::ops::Not for EffectBits {
    type Output = Self;
    fn not(self) -> Self { Self(!self.0 & Self::ALL.0) }
}

impl std::ops::BitOrAssign for EffectBits {
    fn bitor_assign(&mut self, rhs: Self) { self.0 |= rhs.0; }
}

impl std::ops::BitAndAssign for EffectBits {
    fn bitand_assign(&mut self, rhs: Self) { self.0 &= rhs.0; }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectContract {
    pub forbid: EffectBits,
    pub lock_rank: Option<LockRank>,
    /// An interrupt handler may only acquire locks declared at rank zero.
    pub lock_ceiling: Option<LockRank>,
    pub allow: EffectBits,
    pub allow_reasons: Box<[(EffectBits, Box<str>)]>,
    pub rt_entry: bool,
    /// The operands an audited `allow_effect(inline_asm, ..)` names; present with that effect.
    pub asm: Option<AsmClaim>,
    /// What a leaf declares it does (`effect(lock, ..)`): a lock, an allocator, a syscall wrapper
    /// whose body the checker cannot see through. Its callers reach these effects; never inherited.
    pub produces: EffectBits,
}

/// What an audited `asm!` leaf claims of its operands, each by the name of an operand
/// (`src = in(reg) ..`) or of the local its input is taken from: it reads memory only through
/// `reads` and `writes`, writes only through `writes`, and keeps no pointer it gets through
/// `nocapture`. An omitted list is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AsmClaim {
    pub reads: Vec<Box<str>>,
    pub writes: Vec<Box<str>>,
    pub nocapture: Vec<Box<str>>,
}

impl AsmClaim {
    fn merge(&mut self, other: Self) {
        for (to, from) in [(&mut self.reads, other.reads), (&mut self.writes, other.writes), (&mut self.nocapture, other.nocapture)] {
            for name in from {
                if !to.contains(&name) { to.push(name); }
            }
        }
    }
}

impl EffectContract {
    /// Combine directives from nearest to outermost. Exceptions stay with their owner.
    pub fn inherit(&mut self, outer: &Self) {
        self.forbid |= outer.forbid;
        self.lock_rank = self.lock_rank.or(outer.lock_rank);
        self.lock_ceiling = self.lock_ceiling.or(outer.lock_ceiling);
        self.rt_entry |= outer.rt_entry;
    }

    /// A combination of independent directives may have no single name.
    pub fn directive(&self) -> Option<&'static str> {
        DIRECTIVES.iter().find_map(|&(name, bits)| {
            (self.forbid == bits && self.rt_entry == rt_entry(name)).then_some(name)
        })
    }

    pub fn add(&mut self, own: Self) {
        self.inherit(&own);
        self.allow |= own.allow;
        self.produces |= own.produces;
        match (&mut self.asm, own.asm) {
            (Some(asm), Some(other)) => asm.merge(other),
            (asm, other) => if other.is_some() { *asm = other; },
        }
        if !own.allow_reasons.is_empty() {
            let mut reasons = std::mem::take(&mut self.allow_reasons).into_vec();
            reasons.extend(own.allow_reasons.into_vec());
            self.allow_reasons = reasons.into_boxed_slice();
        }
    }
}

const DIRECTIVES: &[(&str, EffectBits)] = &[
    ("no_alloc", EffectBits::NO_ALLOC),
    ("no_alloc_only", EffectBits::ALLOC),
    ("no_lock", EffectBits::NO_LOCK),
    ("no_io", EffectBits::NO_IO),
    ("no_net", EffectBits::NET_IO),
    ("no_panic", EffectBits::PANIC),
    ("bounded_loop", EffectBits::UNBOUNDED_LOOP),
    ("pure", EffectBits::PURE),
    ("rt_audio", EffectBits::RT_AUDIO),
    // (the general spelling of rt_audio: audio, DSP and kernel realtime paths alike)
    ("realtime", EffectBits::RT_AUDIO),
    ("irq_context", EffectBits::IRQ_CONTEXT),
    ("ui_thread", EffectBits::UI_THREAD),
];

/// The directives that mark a realtime entry, whose callees Relax compiles ahead of the first call.
fn rt_entry(name: &str) -> bool {
    matches!(name, "rt_audio" | "realtime" | "irq_context")
}

fn forbidden(name: &str) -> Option<EffectBits> {
    DIRECTIVES.iter().find(|&&(n, _)| n == name).map(|&(_, bits)| bits)
}

pub fn is_effect_attr(name: &str) -> bool {
    matches!(name, "lock_rank" | "allow_effect" | "effect") || forbidden(name).is_some()
}

/// Decode a single lexed Rust string, including whitespace hidden by escapes.
fn reason_text(literal: &str) -> Option<String> {
    if let Some(raw) = literal.strip_prefix('r') {
        let (hashes, text) = raw.split_once('"')?;
        if !hashes.bytes().all(|b| b == b'#') { return None; }
        return Some(text.strip_suffix(hashes)?.strip_suffix('"')?.to_string());
    }
    let text = literal.strip_prefix('"')?.strip_suffix('"')?;
    let mut chars = text.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            if c == '"' { return None; }
            out.push(c);
            continue;
        }
        out.push(match chars.next()? {
            c @ ('\\' | '\'' | '"') => c,
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '0' => '\0',
            'x' => char::from_u32(chars.next()?.to_digit(16)? * 16 + chars.next()?.to_digit(16)?)?,
            'u' if chars.next()? == '{' => {
                let mut value = 0u32;
                loop {
                    match chars.next()? {
                        '}' => break,
                        '_' => continue,
                        digit => value = value.checked_mul(16)?.checked_add(digit.to_digit(16)?)?,
                    }
                }
                char::from_u32(value)?
            }
            '\n' => {
                while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
                continue;
            }
            _ => return None,
        });
    }
    Some(out)
}

/// A parenthesized list of names after an `allow_effect` claim: one group token (stock rustc's
/// token trees) or its tokens one by one (Relax's). Returns the names and the tokens after it.
fn claim_names<'a, 'b>(args: &'a [&'b str]) -> Option<(Vec<Box<str>>, &'a [&'b str])> {
    let ident = |s: &str| s.chars().next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic()) && s.chars().all(|c| c == '_' || c.is_ascii_alphanumeric());
    let (first, rest) = args.split_first()?;
    let mut names = Vec::new();
    if *first == "(" {
        let end = rest.iter().position(|&t| t == ")")?;
        let mut list = &rest[..end];
        while let [name, tail @ ..] = list {
            if !ident(name) { return None; }
            names.push((*name).into());
            list = match tail {
                [",", more @ ..] => more,
                [] => tail,
                _ => return None,
            };
        }
        return Some((names, &rest[end + 1..]));
    }
    let inner = first.strip_prefix('(')?.strip_suffix(')')?;
    for name in inner.split(',').map(str::trim) {
        if name.is_empty() { continue; }
        if !ident(name) { return None; }
        names.push(name.into());
    }
    Some((names, rest))
}

/// Read the tokens inside an attribute's delimiters after its name has been resolved.
pub fn parse_effect_attr(name: &str, args: &[&str]) -> Result<EffectContract, String> {
    let mut contract = EffectContract::default();
    match name {
        "lock_rank" => {
            let rank = match args {
                [n] | [n, ","] if n.bytes().all(|b| b.is_ascii_digit()) => n.parse::<LockRank>().ok(),
                _ => None,
            };
            contract.lock_rank = Some(rank.ok_or("lock_rank requires an integer from 0 to 255")?);
        }
        "allow_effect" => {
            const EXPECTED: &str = "allow_effect requires an effect and a non-empty reason = \"...\"";
            let mut rest = args.strip_suffix(&[","]).unwrap_or(args);
            let mut claim = AsmClaim::default();
            let mut claimed: Vec<&str> = Vec::new();
            loop {
                match rest {
                    [kind @ ("reads" | "writes" | "nocapture"), tail @ ..] => {
                        let (names, tail) = claim_names(tail).ok_or_else(|| format!("`{kind}` takes a list of operand names: `{kind}(a, b)`"))?;
                        if claimed.contains(kind) { return Err(format!("duplicate `{kind}`")); }
                        claimed.push(kind);
                        match *kind {
                            "reads" => claim.reads = names,
                            "writes" => claim.writes = names,
                            _ => claim.nocapture = names,
                        }
                        let [",", tail @ ..] = tail else { return Err(EXPECTED.into()) };
                        rest = tail;
                    }
                    [effect, ",", tail @ ..] => {
                        let bits = forbidden(effect).or_else(|| EffectBits::named(effect))
                            .ok_or_else(|| format!("unknown effect `{effect}`"))?;
                        if contract.allow.intersects(bits) { return Err(format!("duplicate effect `{effect}`")); }
                        contract.allow |= bits;
                        rest = tail;
                    }
                    _ => break,
                }
            }
            let ["reason", "=", literal] = rest else { return Err(EXPECTED.into()) };
            let reason = reason_text(literal).filter(|s| !s.trim().is_empty()).ok_or(EXPECTED)?;
            if contract.allow.is_empty() { return Err(EXPECTED.into()); }
            if contract.allow.contains(EffectBits::INLINE_ASM) {
                contract.asm = Some(claim);
            } else if !claimed.is_empty() {
                return Err("`reads`, `writes` and `nocapture` describe the operands of `inline_asm`".into());
            }
            contract.allow_reasons = Box::new([(contract.allow, reason.into_boxed_str())]);
        }
        "effect" => {
            const EXPECTED: &str = "effect takes a list of the effects a leaf produces: effect(lock, blocking_wait)";
            let mut rest = args.strip_suffix(&[","]).unwrap_or(args);
            while let [effect, tail @ ..] = rest {
                let bits = EffectBits::named(effect).filter(|&b| b != EffectBits::INDIRECT_OPEN)
                    .ok_or_else(|| format!("unknown effect `{effect}`"))?;
                if contract.produces.intersects(bits) { return Err(format!("duplicate effect `{effect}`")); }
                contract.produces |= bits;
                rest = match tail {
                    [",", more @ ..] if !more.is_empty() => more,
                    [] => tail,
                    _ => return Err(EXPECTED.into()),
                };
            }
            if contract.produces.is_empty() { return Err(EXPECTED.into()); }
        }
        _ => {
            contract.forbid = forbidden(name).ok_or_else(|| format!("unknown effect directive `{name}`"))?;
            if !args.is_empty() { return Err(format!("`{name}` takes no arguments")); }
            contract.rt_entry = rt_entry(name);
            if name == "irq_context" { contract.lock_ceiling = Some(0); }
        }
    }
    Ok(contract)
}

#[cfg(test)]
mod inline_asm_claims {
    use super::{parse_effect_attr, AsmClaim, EffectBits};

    /// Relax hands the claims' tokens one by one, stock rustc each list as one group: both read
    /// the same, and the claims belong to `inline_asm` alone.
    #[test]
    fn inline_asm_claims_parse_in_both_token_forms() {
        let want = AsmClaim { reads: vec!["src".into()], writes: vec![], nocapture: vec!["src".into(), "dst".into()] };
        let flat = ["inline_asm", ",", "reads", "(", "src", ")", ",", "writes", "(", ")", ",", "nocapture", "(", "src", ",", "dst", ")", ",", "reason", "=", "\"fir\""];
        let grouped = ["inline_asm", ",", "reads", "(src)", ",", "writes", "()", ",", "nocapture", "(src, dst)", ",", "reason", "=", "\"fir\""];
        for args in [&flat[..], &grouped[..]] {
            let c = parse_effect_attr("allow_effect", args).unwrap();
            assert_eq!((c.allow, c.asm.as_ref()), (EffectBits::INLINE_ASM, Some(&want)), "{args:?}");
        }
        let plain = parse_effect_attr("allow_effect", &["inline_asm", ",", "unbounded_loop", ",", "reason", "=", "\"x\""]).unwrap();
        assert_eq!(plain.asm, Some(AsmClaim::default()));
        for bad in [
            &["alloc", ",", "reads", "(src)", ",", "reason", "=", "\"x\""][..],
            &["inline_asm", ",", "reads", "(src)", ",", "reads", "(dst)", ",", "reason", "=", "\"x\""],
            &["inline_asm", ",", "reads", "(1x)", ",", "reason", "=", "\"x\""],
            &["inline_asm", ",", "reads", "src", ",", "reason", "=", "\"x\""],
            &["inline_asm", ",", "reads", "(src)", "reason", "=", "\"x\""],
        ] {
            assert!(parse_effect_attr("allow_effect", bad).is_err(), "{bad:?}");
        }
    }
}
