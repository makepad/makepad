//! Distil verified O4 wins into reviewable integer RIR rewrites and recurring O3 lessons.
//! Differential testing is evidence for review. These files are never executed by the JIT.
#![forbid(unsafe_code)]

use super::hard_cache::{write_atomic, HardCacheEntry};
use makepad_strict_json::{self as json, obj, s, Value};
use relax_backend::passes::{bit_op, cmp_i, fold_ibin};
use relax_backend::rir::{BitOp, Cond, IOp, IntTy, I64, U64};
use std::fs;
use std::path::Path;

/// Contract for the optional second block. Measurements always come from the verifier.
pub const PROMPT: &str = r#"- Optionally follow the asm with a fenced json block describing what O3 could learn. Use this shape with either or both arrays, replacing ARCH with the target arch.
{"rules":[{"kind":"rir_peephole","name":"scaled_index","arch":"ARCH","match":"(add ?x (mul ?y (const 8)))","replace":"(add_shl ?x ?y (const 3))","guards":["bits == 64"],"float_policy":"exact"}],"lessons":[{"kind":"vectorize_reduction","arch":"ARCH","o3_bottleneck":"...","transform":"...","rir_signature":"...","minimal_rust_repro":"fn ..."}]}
- Exact wrapping u64 rules only, up to three distinct inputs. Use ?x, (const 3), (const ?k), unary neg/not/popcnt/clz/ctz, binary add/sub/mul/shl/shr/sar/and/or/xor/rol/ror/icmp (equality), ternary select(cond,yes,no), add_shl/sub_shl(a,b,k) = a +/- (b << k), madd/msub(a,b,c) = c +/- a*b. Guards compare constant bindings to unsigned decimals, e.g. "k <= 4". Do not invent timing data.
"#;

/// Quote one string for the JSON output of the inspection command.
pub fn quote(text: &str) -> String {
    s(text).to_json()
}

fn field(v: &Value, k: &str) -> Result<String, String> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned).ok_or_else(|| format!("expected nonempty string {k}"))
}

fn speed(v: &Value, k: &str) -> Result<f64, String> {
    match v.get(k) {
        Some(Value::F64(x)) if *x > 0.0 && x.is_finite() => Ok(*x),
        Some(Value::Int(x)) if *x > 0 => Ok(*x as f64),
        _ => Err(format!("invalid {k}")),
    }
}

// Postorder instructions keep parsing, evaluation and Rust emission iterative even for
// deeply nested input. Compound addressing and multiply idioms expand to real RIR ops.
#[derive(Clone, Copy)]
enum Node {
    Input(usize),
    Literal(i64),
    Bin(IOp, IntTy, usize, usize),
    Neg(usize),
    Not(usize),
    Bit(BitOp, usize),
    Equal(usize, usize),
    Select(usize, usize, usize),
}

struct Binding {
    name: String,
    constant: bool,
    lo: u64,
    hi: u64,
}

fn identifier(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn literal(s: &str) -> Result<i64, String> {
    s.parse::<i64>().or_else(|_| s.parse::<u64>().map(|n| n as i64)).map_err(|_| "invalid integer literal".into())
}

fn parse_expr(text: &str, inputs: &mut Vec<Binding>, matching: bool) -> Result<Vec<Node>, String> {
    use Node::*;
    let text = text.replace('(', " ( ").replace(')', " ) ");
    let mut tokens = text.split_whitespace();
    let mut stack = Vec::new();
    let mut args = Vec::new();
    let mut nodes = Vec::new();
    while let Some(t) = tokens.next() {
        let node = match t {
            "(" => {
                let op = tokens.next().ok_or("missing operator")?;
                if op != "const" {
                    stack.push((op, args.len()));
                    continue;
                }
                let arg = tokens.next().ok_or("missing constant")?;
                if tokens.next() != Some(")") { return Err("expected one literal or binding in const".into()); }
                if arg.starts_with('?') {
                    Input(bind(inputs, arg, true, matching)?)
                } else {
                    Literal(literal(arg)?)
                }
            }
            ")" => {
                let (op, start) = stack.pop().ok_or("unmatched closing parenthesis")?;
                let result = match (op, &args[start..]) {
                    ("neg", &[a]) => Neg(a),
                    ("not", &[a]) => Not(a),
                    ("popcnt", &[a]) => Bit(BitOp::Popcnt, a),
                    ("clz", &[a]) => Bit(BitOp::Clz, a),
                    ("ctz", &[a]) => Bit(BitOp::Ctz, a),
                    ("icmp", &[a, b]) => Equal(a, b),
                    ("select", &[a, b, c]) => Select(a, b, c),
                    ("ror", &[a, b]) => {
                        nodes.push(Neg(b));
                        Bin(IOp::Rotl, U64, a, nodes.len() - 1)
                    }
                    ("add_shl" | "sub_shl", &[a, b, c]) => {
                        nodes.push(Bin(IOp::Shl, U64, b, c));
                        Bin(if op == "add_shl" { IOp::Add } else { IOp::Sub }, U64, a, nodes.len() - 1)
                    }
                    ("madd" | "msub", &[a, b, c]) => {
                        nodes.push(Bin(IOp::Mul, U64, a, b));
                        Bin(if op == "madd" { IOp::Add } else { IOp::Sub }, U64, c, nodes.len() - 1)
                    }
                    (op, &[a, b]) => {
                        let bin = match op {
                            "add" => IOp::Add,
                            "sub" => IOp::Sub,
                            "mul" => IOp::Mul,
                            "and" => IOp::And,
                            "or" => IOp::Or,
                            "xor" => IOp::Xor,
                            "shl" => IOp::Shl,
                            "shr" | "sar" => IOp::Shr,
                            "rol" => IOp::Rotl,
                            _ => return Err(format!("unknown binary operator {op:?}")),
                        };
                        Bin(bin, if op == "sar" { I64 } else { U64 }, a, b)
                    }
                    _ => return Err(format!("unknown operator or wrong arity for {op:?}")),
                };
                args.truncate(start);
                result
            }
            var => Input(bind(inputs, var, false, matching)?),
        };
        args.push(nodes.len());
        nodes.push(node);
    }
    if !stack.is_empty() || args.len() != 1 { return Err("expected exactly one complete expression".into()); }
    if matching && matches!(nodes.last(), Some(Input(_))) { return Err("match must name a root instruction".into()); }
    Ok(nodes)
}

fn bind(inputs: &mut Vec<Binding>, token: &str, constant: bool, matching: bool) -> Result<usize, String> {
    let name = token.strip_prefix('?').filter(|n| identifier(n) && *n != "bits").ok_or("expected ?variable")?;
    if let Some(i) = inputs.iter().position(|v| v.name == name) {
        if constant && !inputs[i].constant {
            if !matching { return Err(format!("{token} is not a constant")); }
            inputs[i].constant = true;
        }
        return Ok(i);
    }
    if !matching { return Err(format!("unbound {token}")); }
    // One unary, binary or ternary peephole. This makes the full edge product tractable.
    if inputs.len() == 3 { return Err("more than three distinct peephole inputs".into()); }
    inputs.push(Binding { name: name.into(), constant, lo: 0, hi: u64::MAX });
    Ok(inputs.len() - 1)
}

fn constrain(inputs: &mut [Binding], guard: &str) -> Result<(), String> {
    let mut fields = guard.split_whitespace();
    let (Some(name), Some(op), Some(value), None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
        return Err(format!("invalid guard {guard:?}"));
    };
    if name == "bits" && op == "==" && value == "64" { return Ok(()); }
    let key = name.strip_prefix('?').unwrap_or(name);
    let var = inputs.iter_mut().find(|v| v.name == key && v.constant).ok_or("guard needs a constant binding")?;
    let n: u64 = value.parse().map_err(|_| "expected unsigned guard operand")?;
    let (lo, hi) = match op {
        "==" => (n, n),
        "<=" => (0, n),
        ">=" => (n, u64::MAX),
        "<" => (0, n.checked_sub(1).ok_or("empty guard")?),
        ">" => (n.checked_add(1).ok_or("empty guard")?, u64::MAX),
        _ => return Err(format!("invalid guard operator {op:?}")),
    };
    var.lo = var.lo.max(lo);
    var.hi = var.hi.min(hi);
    if var.lo > var.hi { return Err("contradictory guards".into()); }
    Ok(())
}

fn eval(nodes: &[Node], args: &[u64], work: &mut Vec<i64>) -> i64 {
    work.clear();
    for &node in nodes {
        let value = match node {
            Node::Input(i) => args[i] as i64,
            Node::Literal(k) => k,
            Node::Bin(op, ty, a, b) => fold_ibin(op, ty, work[a], work[b]).expect("total integer op"),
            Node::Neg(a) => work[a].wrapping_neg(),
            Node::Not(a) => !work[a],
            Node::Bit(op, a) => bit_op(op, work[a] as u64) as i64,
            Node::Equal(a, b) => cmp_i(Cond::Eq, false, work[a], work[b]) as i64,
            Node::Select(c, a, b) => if work[c] != 0 { work[a] } else { work[b] },
        };
        work.push(value);
    }
    work[work.len() - 1]
}

/// A candidate scalar integer rewrite, independent of the assembly that suggested it.
#[derive(Clone, Debug)]
pub struct ProgrammableRule {
    pub kind: String,
    pub name: String,
    pub arch: String,
    pub pattern: String,
    pub replace: String,
    pub guards: Vec<String>,
    pub float_policy: String,
    pub verified_speedup_x: f64,
}

impl ProgrammableRule {
    fn parse(v: &Value, verified_speedup_x: f64) -> Result<Self, String> {
        let guards = match v.get("guards") {
            Some(Value::Arr(a)) => a.iter().map(|g| g.as_str().map(str::to_owned).ok_or("expected string guard")).collect::<Result<_, _>>()?,
            None => Vec::new(),
            _ => return Err("expected guards array".into()),
        };
        Ok(Self {
            kind: field(v, "kind")?, name: field(v, "name")?, arch: field(v, "arch")?,
            pattern: field(v, "match")?, replace: field(v, "replace")?, guards,
            float_policy: field(v, "float_policy")?, verified_speedup_x,
        })
    }

    pub fn json(&self) -> String {
        obj(vec![
            ("kind", s(&self.kind)), ("name", s(&self.name)), ("arch", s(&self.arch)),
            ("match", s(&self.pattern)), ("replace", s(&self.replace)),
            ("guards", Value::Arr(self.guards.iter().map(s).collect())),
            ("float_policy", s(&self.float_policy)), ("verified_speedup_x", Value::F64(self.verified_speedup_x)),
        ]).to_json()
    }

    fn expressions(&self) -> Result<(Vec<Binding>, Vec<Node>, Vec<Node>), String> {
        if !identifier(&self.name) || self.kind != "rir_peephole" || self.float_policy != "exact" || !matches!(self.arch.as_str(), "aarch64" | "x86_64") {
            return Err("invalid rule name, kind, arch or float policy".into());
        }
        let mut inputs = Vec::new();
        let from = parse_expr(&self.pattern, &mut inputs, true)?;
        let to = parse_expr(&self.replace, &mut inputs, false)?;
        for g in &self.guards { constrain(&mut inputs, g)?; }
        Ok((inputs, from, to))
    }

    /// Check the Cartesian product of edge inputs and 2048 deterministic random assignments.
    /// Draw within each guard interval directly, so narrow guards never pass vacuously.
    pub fn verify(&self) -> Result<(), String> {
        let (inputs, from, to) = self.expressions()?;
        let mut work = Vec::new();
        let mut check = |args: &[u64]| {
            let a = eval(&from, args, &mut work);
            let b = eval(&to, args, &mut work);
            if a != b { return Err(format!("counterexample {args:?}: {a} versus {b}")); }
            Ok(())
        };
        let edges: Vec<_> = inputs.iter().map(|v| {
            let mut xs = vec![0, 1, 2, 31, 32, 63, 64, 65, i64::MAX as u64, 1 << 63, u64::MAX - 1, u64::MAX, v.lo, v.hi];
            xs.retain(|&x| x >= v.lo && x <= v.hi);
            xs.sort_unstable();
            xs.dedup();
            xs
        }).collect();
        let mut args = vec![0; inputs.len()];
        for mut i in 0..edges.iter().map(Vec::len).product::<usize>() {
            for (arg, xs) in args.iter_mut().zip(&edges) {
                *arg = xs[i % xs.len()];
                i /= xs.len();
            }
            check(&args)?;
        }
        // Uniform random inputs almost never exercise equality with a literal.
        for nodes in [&from, &to] {
            for &node in nodes {
                let Node::Equal(a, b) = node else { continue };
                for side in [a, b] {
                    let Node::Literal(k) = nodes[side] else { continue };
                    for (arg, v) in args.iter_mut().zip(&inputs) { *arg = (k as u64).clamp(v.lo, v.hi); }
                    check(&args)?;
                }
            }
        }
        let mut rng = super::verify::Prng::new(0x7f4a7c159e3779b9);
        for _ in 0..2048 {
            for (arg, v) in args.iter_mut().zip(&inputs) {
                let width = u128::from(v.hi - v.lo) + 1;
                *arg = v.lo + ((u128::from(rng.next()) * width) >> 64) as u64;
            }
            check(&args)?;
        }
        Ok(())
    }
}

impl Node {
    // All tokens come from the typed IR or generated register numbers.
    fn rir(self, dst: &str, reg: impl Fn(usize) -> String) -> String {
        match self {
            Self::Input(i) => format!("Inst::Mov({dst}, {})", reg(i)),
            Self::Literal(k) => format!("Inst::Iconst({dst}, {k})"),
            Self::Bin(op, ty, a, b) => {
                let t = if ty.signed { "I64" } else { "U64" };
                format!("Inst::IBin(IOp::{op:?}, {t}, {dst}, {}, {})", reg(a), reg(b))
            }
            Self::Neg(a) => format!("Inst::INeg(U64, {dst}, {})", reg(a)),
            Self::Not(a) => format!("Inst::INot(U64, {dst}, {})", reg(a)),
            Self::Bit(op, a) => format!("Inst::IBit(BitOp::{op:?}, {dst}, {})", reg(a)),
            Self::Equal(a, b) => format!("Inst::ICmp(Cond::Eq, false, {dst}, {}, {})", reg(a), reg(b)),
            Self::Select(c, a, b) => format!("Inst::Sel({dst}, {}, {}, {})", reg(c), reg(a), reg(b)),
        }
    }
}

impl ProgrammableRule {
    /// Emit one review arm for a single-definition integer block before immediate folding.
    pub fn emit_rust_match_arm(&self) -> String {
        let Ok((inputs, from, to)) = self.expressions() else { return String::new() };
        let mut out = format!("// {} ({}), match an owned Inst, returning Option<Vec<Inst>>.\n", self.name, self.arch);
        out += "// def(VReg) -> Option<Inst> resolves a unique dominating SSA definition.\n";
        let mut bindings = vec![None; inputs.len()];
        for (i, &node) in from.iter().enumerate().rev() {
            if let Node::Input(k) = node {
                if let Some(prev) = bindings[k] {
                    out += &format!("    if _v{i} != _v{prev} {{ return None; }}\n");
                    continue;
                }
                bindings[k] = Some(i);
                let v = &inputs[k];
                if v.constant {
                    out += &format!("    let Inst::Iconst(_, _k{k}) = def(_v{i})? else {{ return None }};\n");
                    if (v.lo, v.hi) != (0, u64::MAX) {
                        out += &format!("    if !({}u64..={}u64).contains(&(_k{k} as u64)) {{ return None; }}\n", v.lo, v.hi);
                    }
                }
            } else if i == from.len() - 1 {
                let inst = node.rir("dst", |x| format!("_v{x}"));
                out += &format!("{inst} if arch == {:?} && f.vregs[dst.0 as usize] == Cls::I => {{\n", self.arch);
            } else {
                let inst = node.rir("_", |x| format!("_v{x}"));
                out += &format!("    let {inst} = def(_v{i})? else {{ return None }};\n");
            }
        }
        let input = |k: usize| format!("_v{}", bindings[k].expect("bound in match"));
        let mut seq = String::new();
        for (i, &node) in to.iter().enumerate() {
            let dst = if i == to.len() - 1 {
                "dst".to_string()
            } else if matches!(node, Node::Input(_)) {
                continue;
            } else {
                out += &format!("    let t{i} = f.vreg(Cls::I);\n");
                format!("t{i}")
            };
            let inst = match node {
                Node::Input(_) => node.rir(&dst, input),
                _ => node.rir(&dst, |x| match to[x] {
                    Node::Input(k) => input(k),
                    _ => format!("t{x}"),
                }),
            };
            seq += &format!("        {inst},\n");
        }
        out + "    Some(vec![\n" + &seq + "    ])\n},\n"
    }
}

/// One structural lesson with an online mean and the peak measured speedup.
#[derive(Clone, Debug)]
pub struct CompilerLesson {
    pub kind: String,
    pub arch: String,
    pub o3_bottleneck: String,
    pub transform: String,
    pub rir_signature: String,
    pub fn_name: String,
    /// Arithmetic mean over all occurrences.
    pub verified_speedup_x: f64,
    pub minimal_rust_repro: String,
    pub occurrences: u64,
    pub max_speedup_x: f64,
    pub graduated: bool,
}

impl CompilerLesson {
    fn parse(v: &Value, entry: Option<&HardCacheEntry>) -> Result<Self, String> {
        let (fn_name, mean, count, peak, graduated) = match entry {
            Some(e) => (e.fn_name.clone(), e.provenance.speedup_x, 1, e.provenance.speedup_x, false),
            None => (
                field(v, "fn_name")?, speed(v, "verified_speedup_x")?,
                v.get("occurrences").and_then(Value::as_u64).filter(|n| *n > 0).ok_or("invalid occurrences")?,
                speed(v, "max_speedup_x")?, v.get("graduated").and_then(Value::as_bool).ok_or("invalid graduated")?,
            ),
        };
        Ok(Self {
            kind: field(v, "kind")?, arch: field(v, "arch")?, o3_bottleneck: field(v, "o3_bottleneck")?,
            transform: field(v, "transform")?, rir_signature: field(v, "rir_signature")?, fn_name,
            verified_speedup_x: mean, minimal_rust_repro: field(v, "minimal_rust_repro")?,
            occurrences: count, max_speedup_x: peak, graduated,
        })
    }

    pub fn json(&self) -> String {
        obj(vec![
            ("kind", s(&self.kind)), ("arch", s(&self.arch)), ("o3_bottleneck", s(&self.o3_bottleneck)),
            ("transform", s(&self.transform)), ("rir_signature", s(&self.rir_signature)), ("fn_name", s(&self.fn_name)),
            ("verified_speedup_x", Value::F64(self.verified_speedup_x)), ("minimal_rust_repro", s(&self.minimal_rust_repro)),
            ("occurrences", Value::Int(self.occurrences as i64)), ("max_speedup_x", Value::F64(self.max_speedup_x)),
            ("graduated", Value::Bool(self.graduated)),
        ]).to_json()
    }

    pub fn impact(&self) -> f64 {
        self.occurrences as f64 * self.verified_speedup_x
    }

    fn key(&self) -> String {
        let mut h = super::key::KeyHasher::new("relax-superopt-lesson-v1");
        h.field("kind", self.kind.as_bytes());
        h.field("arch", self.arch.as_bytes());
        h.field("signature", self.rir_signature.as_bytes());
        format!("{:032x}", h.finish128())
    }

    fn store(mut self, dir: &Path) -> Result<(), String> {
        let dir = dir.join("lessons");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // Serialize read-modify-rename across background workers in different processes.
        let lock = fs::File::options().create(true).truncate(false).write(true).open(dir.join(".lock")).map_err(|e| e.to_string())?;
        lock.lock().map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}.json", self.key()));
        match fs::read(&path) {
            Ok(bytes) => {
                let prev = Self::parse(&json::parse(&bytes)?, None)?;
                if prev.key() != self.key() { return Err("wrong lesson key".into()); }
                if prev.occurrences >= i64::MAX as u64 { return Err("lesson count overflow".into()); }
                self.occurrences += prev.occurrences;
                self.verified_speedup_x = prev.verified_speedup_x + (self.verified_speedup_x - prev.verified_speedup_x) / self.occurrences as f64;
                self.max_speedup_x = self.max_speedup_x.max(prev.max_speedup_x);
                self.graduated = prev.graduated;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        write_atomic(&path, self.json().as_bytes()).map_err(|e| e.to_string())
    }
}

/// Called after the assembly gates. A malformed suggestion never invalidates a verified kernel.
pub fn record_verified(dir: &Path, answer: &str, entry: &HardCacheEntry) {
    let blocks = match super::dossier::fenced_blocks(answer) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("relax superopt: ignored distillation: {e}");
            return;
        }
    };
    let Some((tag, body)) = blocks.get(1) else { return };
    if !matches!(tag.as_str(), "json" | "rule") { return; }
    let Ok(data @ Value::Obj(_)) = json::parse(body.as_bytes()) else {
        eprintln!("relax superopt: expected JSON object after assembly");
        return;
    };
    let mut seen = std::collections::HashSet::new();
    for collection in ["rules", "lessons"] {
        let Some(items) = data.get(collection) else { continue };
        let Some(items) = items.as_arr() else {
            eprintln!("relax superopt: expected array for {collection}");
            continue;
        };
        for v in items {
            let mut save = || -> Result<(), String> {
                if field(v, "arch")? != entry.arch { return Err("wrong arch".into()); }
                if collection == "rules" {
                    let rule = ProgrammableRule::parse(v, entry.provenance.speedup_x)?;
                    rule.verify().map_err(|why| format!("{}: {why}", rule.name))?;
                    let path = dir.join("rules/verified").join(format!("{}.json", rule.name));
                    write_atomic(&path, rule.json().as_bytes()).map_err(|e| e.to_string())
                } else {
                    let lesson = CompilerLesson::parse(v, Some(entry))?;
                    if !seen.insert(lesson.key()) { return Ok(()); }
                    lesson.store(dir)
                }
            };
            if let Err(e) = save() { eprintln!("relax superopt: {collection} entry refused: {e}"); }
        }
    }
}

fn load<T>(dir: &Path, parse: impl Fn(&Value) -> Result<T, String>) -> Vec<T> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound { eprintln!("relax superopt: {e}"); }
            return out;
        }
    };
    for file in entries.flatten() {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") { continue; }
        let result = fs::read(&path).map_err(|e| e.to_string())
            .and_then(|bytes| json::parse(&bytes).map_err(str::to_string))
            .and_then(|v| parse(&v));
        match result {
            Ok(record) => out.push(record),
            Err(e) => eprintln!("relax superopt: skipping {}: {e}", path.display()),
        }
    }
    out
}

/// Recheck on read so a local edit cannot bypass validation at graduation time.
pub fn load_rules(dir: &Path) -> Vec<ProgrammableRule> {
    let mut rules = load(&dir.join("rules/verified"), |v| {
        let rule = ProgrammableRule::parse(v, speed(v, "verified_speedup_x")?)?;
        rule.verify()?;
        Ok(rule)
    });
    rules.sort_by(|a, b| a.name.cmp(&b.name));
    rules
}

/// Highest cumulative impact first, ties by structural identity.
pub fn load_lessons(dir: &Path) -> Vec<CompilerLesson> {
    let mut lessons = load(&dir.join("lessons"), |v| CompilerLesson::parse(v, None));
    lessons.sort_by(|a, b| b.impact().total_cmp(&a.impact()).then_with(|| a.key().cmp(&b.key())));
    lessons
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, replace: &str, guards: &[&str]) -> ProgrammableRule {
        ProgrammableRule {
            kind: "rir_peephole".into(), name: "scaled_index".into(), arch: "aarch64".into(),
            pattern: pattern.into(), replace: replace.into(), guards: guards.iter().map(|g| g.to_string()).collect(),
            float_policy: "exact".into(), verified_speedup_x: 1.25,
        }
    }

    #[test]
    fn verify_rir_and_emit_real_instructions() {
        let r = rule("(add ?x (mul ?y (const 8)))", "(add_shl ?x ?y (const 3))", &[]);
        r.verify().unwrap();
        let arm = r.emit_rust_match_arm();
        assert!(arm.contains("Inst::IBin(IOp::Add, U64, dst"));
        assert!(arm.contains("Inst::IBin(IOp::Mul, U64, _"));
        assert!(arm.contains("Inst::Iconst(_, 8)"));
        assert!(arm.contains("Inst::IBin(IOp::Shl, U64, t"));
        assert!(arm.contains("Inst::Iconst(t2, 3)"));
        let r = rule("(add ?x (shl ?y (const ?k)))", "(add_shl ?x ?y ?k)", &["k <= 4", "bits == 64"]);
        r.verify().unwrap();
        assert!(r.emit_rust_match_arm().contains("(0u64..=4u64).contains"));
        rule("(select (icmp ?x ?x) (ror ?x (const 1)) (const 0))", "(rol ?x (const 63))", &[]).verify().unwrap();
        rule("(xor ?x ?x)", "(const 0)", &[]).verify().unwrap();
        rule("(shr ?x (const ?k))", "?x", &["k == 64"]).verify().unwrap();
        rule("(sub ?x (mul ?y ?z))", "(msub ?y ?z ?x)", &[]).verify().unwrap();
        rule("(clz (const 0))", "(ctz (const 0))", &[]).verify().unwrap();
    }

    #[test]
    fn reject_invalid_or_inequivalent_rewrites() {
        for r in [
            rule("(add ?x ?y)", "(xor ?x ?y)", &[]),
            rule("(icmp ?x (const 1234567))", "(const 0)", &[]),
            rule("(shr ?x (const 1))", "(sar ?x (const 1))", &[]),
            rule("(and ?x ?y)", "(and ?x ?z)", &[]),
            rule("(add ?x ?y)", "(add ?x (const ?y))", &[]),
            rule("(xor ?x ?x)", "(const 0)", &["x == 0"]),
            rule("(xor ?x ?x)", "(const 0)", &["bits == 32"]),
            rule("(and ?x (const ?k))", "?x", &["k > 5", "k <= 5"]),
            rule("(and ?x (const ?k))", "?x", &["k == 279"]),
            rule("(inv ?x)", "(not ?x)", &[]),
            rule("(add ?x)", "?x", &[]),
            rule("(neg ?x)", "(not ?x", &[]),
            rule("(neg ?x)", "?x ?x", &[]),
            rule("(const (mul ?x ?x))", "?x", &[]),
        ] {
            assert!(r.verify().is_err(), "{r:?}");
        }
    }

    #[test]
    fn only_measured_wins_count_and_lessons_rank_by_total_impact() {
        use super::super::tests::{entry_for, scratch};
        let dir = scratch("rule-ledger");
        let mut entry = entry_for("sum", "fn sum() {}", "ret\n");
        entry.arch = "aarch64".into();
        let good = rule("(add ?x (mul ?y (const 8)))", "(add_shl ?x ?y (const 3))", &[]);
        let mut bad = rule("(add ?x ?y)", "(xor ?x ?y)", &[]);
        bad.name = "unsound".into();
        let mut escape = good.clone();
        escape.name = "../escape".into();
        let lesson = |signature: &str| obj(vec![
            ("kind", s("reduction")), ("arch", s("aarch64")), ("rir_signature", s(signature)),
            ("o3_bottleneck", s("loop dependency")), ("transform", s("split sums")),
            ("minimal_rust_repro", s("fn sum() {}")), ("fn_name", s("spoofed")),
            ("occurrences", Value::Int(500)), ("verified_speedup_x", Value::Int(900)),
            ("graduated", Value::Bool(true)),
        ]).to_json();
        let fence = "```";
        let reply = |tag: &str, sig: &str| format!(
            "{fence}asm\nret\n{fence}\n{fence}{tag}\n{{\"rules\":[{},{},{}],\"lessons\":[{},{}]}}\n{fence}\n",
            good.json(), bad.json(), escape.json(), lesson(sig), lesson(sig)
        );
        record_verified(&dir, &reply("json", "sum"), &entry);
        entry.provenance.speedup_x = 3.0;
        record_verified(&dir, &reply("rule", "product"), &entry);
        entry.provenance.speedup_x = 2.5;
        record_verified(&dir, &reply("json", "sum"), &entry);
        let rules = load_rules(&dir);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "scaled_index");
        assert_eq!(rules[0].verified_speedup_x, 2.5);
        assert!(!dir.join("rules/escape.json").exists());
        assert!(!dir.join("rules/verified/unsound.json").exists());
        let lessons = load_lessons(&dir);
        assert_eq!(lessons.len(), 2);
        let top = &lessons[0];
        assert_eq!(top.rir_signature, "sum");
        assert_eq!(top.fn_name, "sum");
        assert_eq!(top.occurrences, 2);
        assert_eq!(top.verified_speedup_x, 2.25);
        assert_eq!(top.max_speedup_x, 2.5);
        assert_eq!(top.impact(), 4.5);
        assert!(!top.graduated);
        assert_eq!(lessons[1].impact(), 3.0);
        fs::remove_dir_all(dir).unwrap();
    }
}
