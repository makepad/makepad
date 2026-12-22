use super::*;

fn number(v: &Value, arg: &str) -> Result<f32, String> {
    match v { Value::Number(n) if n.is_finite() && (*n as f32).is_finite() => Ok(*n as f32), _ => Err(format!("{arg}: expected a finite f32 number")) }
}
fn range(v: &Value, arg: &str, lo: f32, hi: f32) -> Result<f32, String> {
    let n = number(v, arg)?;
    if n < lo || n > hi { Err(format!("{arg}: expected {lo}..{hi}")) } else { Ok(n) }
}
fn uint(v: &Value, arg: &str, lo: u32) -> Result<u32, String> {
    match v {
        Value::Number(n) if n.is_finite() && *n >= lo as f64 && *n <= u32::MAX as f64 && n.fract() == 0.0 => Ok(*n as u32),
        _ => Err(format!("{arg}: expected an integer >= {lo} fitting u32")),
    }
}
fn vector(v: &Value, arg: &str) -> Result<[f32; 2], String> {
    match v {
        Value::Vector(v) if v.iter().all(|x| x.is_finite()) => Ok(*v),
        Value::List(v) if v.len() == 2 => Ok([number(&v[0], arg)?, number(&v[1], arg)?]),
        _ => Err(format!("{arg}: expected vec2")),
    }
}
fn rgb(v: &Value, arg: &str) -> Result<[f32; 3], String> {
    match v { Value::Rgb(c) if c.iter().all(|c| c.is_finite() && (0.0..=1.0).contains(c)) => Ok(*c), _ => Err(format!("{arg}: expected an sRGB colour")) }
}
struct Options<'a>(&'a [(String, Value)]);
impl<'a> Options<'a> {
    fn new(v: &'a Value, keys: &[&str]) -> Result<Self, String> {
        let pairs = match v { Value::Nil => &[][..], Value::Object(p) => p, _ => return Err("options: expected an object".into()) };
        for (k, _) in pairs { if !keys.contains(&k.as_str()) { return Err(format!("options.{k}: unknown argument")); } }
        Ok(Self(pairs))
    }
    fn get(&self, key: &str) -> &'a Value { self.0.iter().find(|(k, _)| k == key).map_or(&Value::Nil, |(_, v)| v) }
    fn num(&self, key: &str, default: f32, lo: f32, hi: f32) -> Result<f32, String> {
        match self.get(key) { Value::Nil => Ok(default), v => range(v, key, lo, hi) }
    }
    fn integer(&self, key: &str, default: u32, lo: u32) -> Result<u32, String> {
        match self.get(key) { Value::Nil => Ok(default), v => uint(v, key, lo) }
    }
    fn text(&self, key: &str, default: &'a str) -> Result<&'a str, String> {
        match self.get(key) { Value::Nil => Ok(default), Value::Text(s) => Ok(s), _ => Err(format!("{key}: expected a string")) }
    }
}

impl Program {
    fn reference(&self, value: &Value, arg: &str, color: bool) -> Result<usize, String> {
        let index = match (value, color) { (Value::Field(i), false) | (Value::Color(i), true) => *i, _ => return Err(format!("{arg}: expected a {} handle from this builder", if color { "colour" } else { "field" })) };
        if self.nodes.get(index).is_none_or(|n| n.is_color() != color) { return Err(format!("{arg}: invalid handle")); }
        Ok(index)
    }
    fn push(&mut self, node: Node) -> Value {
        let index = self.nodes.len();
        let color = node.is_color();
        self.nodes.push(node);
        if color { Value::Color(index) } else { Value::Field(index) }
    }

    /// Validate and append one operation. A failed call changes no nodes.
    pub fn record(&mut self, method: &str, args: &[Value]) -> Result<Value, String> {
        self.record_inner(method, args).map_err(|e| format!("{method}: {e}"))
    }
    fn record_inner(&mut self, method: &str, args: &[Value]) -> Result<Value, String> {
        let arity = match method {
            "noise" | "cells" | "gradient" | "speckle" | "scratches" | "cracks" | "drips" | "invert" | "const" | "color" | "out" => 1,
            "levels" | "threshold" | "blur" | "colorize" => 2,
            "blend" | "warp" | "slope_blur" | "mix_color" => 3,
            _ => return Err("method: unknown texture method".into()),
        };
        if args.len() > arity { return Err(format!("arguments: expected at most {arity}")); }
        let arg = |i| args.get(i).unwrap_or(&Value::Nil);
        let field = |i, name| self.reference(arg(i), name, false);
        let node = match method {
            "noise" => {
                let o = Options::new(arg(0), &["kind", "scale", "octaves", "seed"])?;
                let kind = match o.text("kind", "fbm")? { "value" => Noise::Value, "perlin" => Noise::Perlin, "fbm" => Noise::Fbm, "worley" => Noise::Worley, _ => return Err("kind: expected value, perlin, fbm or worley".into()) };
                Node::Noise { kind, scale: o.integer("scale", 8, 1)?, octaves: o.integer("octaves", 4, 1)?, seed: o.integer("seed", self.seed, 0)? }
            }
            "cells" => {
                let o = Options::new(arg(0), &["kind", "count", "gap", "bevel", "jitter", "seed"])?;
                let kind = match o.text("kind", "tiles")? { "bricks" => Cells::Bricks, "tiles" => Cells::Tiles, "planks" => Cells::Planks, "hex" => Cells::Hex, "voronoi" => Cells::Voronoi, _ => return Err("kind: expected bricks, tiles, planks, hex or voronoi".into()) };
                let count = match o.get("count") { Value::Nil => [4.0, 8.0], v => vector(v, "count")? };
                let count = [uint(&Value::Number(count[0] as f64), "count.x", 1)?, uint(&Value::Number(count[1] as f64), "count.y", 1)?];
                if matches!(kind, Cells::Bricks | Cells::Hex) && count[1] % 2 != 0 { return Err("count.y: staggered rows require an even count to tile".into()); }
                let (gap, bevel, jitter, seed) = (o.num("gap", 0.04, 0.0, 1.0)?, o.num("bevel", 0.3, 0.0, 1.0)?, o.num("jitter", 0.1, 0.0, 1.0)?, o.integer("seed", self.seed, 0)?);
                let mut out = Vec::new();
                for (key, channel) in [("height", Channel::Height), ("id", Channel::Id), ("edge", Channel::Edge)] {
                    out.push((key.into(), self.push(Node::Cells { kind, count, gap, bevel, jitter, seed, channel })));
                }
                return Ok(Value::Object(out));
            }
            "gradient" => {
                let o = Options::new(arg(0), &["dir"])?;
                let dir = match o.get("dir") { Value::Nil => [0.0, 1.0], v => vector(v, "dir")? };
                if dir == [0.0, 0.0] { return Err("dir: expected a nonzero direction".into()); }
                Node::Gradient(dir)
            }
            "speckle" => {
                let o = Options::new(arg(0), &["density", "size", "seed"])?;
                Node::Speckle { density: o.num("density", 0.5, 0.0, 1.0)?, size: o.num("size", 0.025, f32::MIN_POSITIVE, 1.0)?, seed: o.integer("seed", self.seed, 0)? }
            }
            "scratches" | "drips" => {
                let o = Options::new(arg(0), &["count", "length", "seed"])?;
                let (count, length, seed) = (o.integer("count", 24, 0)?, o.num("length", 0.4, 0.0, 1.0)?, o.integer("seed", self.seed, 0)?);
                if method == "drips" { Node::Drips { count, length, seed } } else { Node::Scratches { count, length, seed } }
            }
            "cracks" => {
                let o = Options::new(arg(0), &["scale", "width", "seed"])?;
                Node::Cracks { scale: o.integer("scale", 8, 1)?, width: o.num("width", 0.04, f32::MIN_POSITIVE, 1.0)?, seed: o.integer("seed", self.seed, 0)? }
            }
            "blend" => {
                let (a, b) = (field(0, "a")?, field(1, "b")?);
                let o = Options::new(arg(2), &["mode", "amount", "mask"])?;
                let mode = match o.text("mode", "mix")? { "mix" => Blend::Mix, "add" => Blend::Add, "multiply" => Blend::Multiply, "max" => Blend::Max, "min" => Blend::Min, "overlay" => Blend::Overlay, "height" => Blend::Height, _ => return Err("mode: expected mix, add, multiply, max, min, overlay or height".into()) };
                let mask = match o.get("mask") { Value::Nil => None, v => Some(self.reference(v, "mask", false)?) };
                Node::Blend { a, b, mode, amount: o.num("amount", 0.5, 0.0, 1.0)?, mask }
            }
            "levels" => {
                let a = field(0, "a")?;
                let o = Options::new(arg(1), &["lo", "hi", "gamma"])?;
                let (lo, hi) = (o.num("lo", 0.0, 0.0, 1.0)?, o.num("hi", 1.0, 0.0, 1.0)?);
                if hi <= lo { return Err("hi: must be greater than lo".into()); }
                Node::Levels { a, lo, hi, gamma: o.num("gamma", 1.0, f32::MIN_POSITIVE, f32::MAX)? }
            }
            "invert" => Node::Invert(field(0, "a")?),
            "threshold" => {
                let a = field(0, "a")?;
                let o = Options::new(arg(1), &["at", "soft"])?;
                Node::Threshold { a, at: o.num("at", 0.5, 0.0, 1.0)?, soft: o.num("soft", 0.0, 0.0, 1.0)? }
            }
            "warp" | "slope_blur" => {
                let (a, by, amount) = (field(0, "a")?, field(1, "by")?, range(arg(2), "amount", 0.0, 1.0)?);
                if method == "warp" { Node::Warp { a, by, amount } } else { Node::SlopeBlur { a, by, amount } }
            }
            "blur" => Node::Blur { a: field(0, "a")?, radius: range(arg(1), "radius", 0.0, 1.0)? },
            "const" => Node::Const(range(arg(0), "v", 0.0, 1.0)?),
            "color" => Node::Color(rgb(arg(0), "color")?),
            "colorize" => {
                let a = field(0, "field")?;
                let Value::List(stops) = arg(1) else { return Err("ramp: expected [[position, colour], ...]".into()) };
                if stops.len() < 2 { return Err("ramp: expected at least two stops".into()); }
                let mut ramp = Vec::new();
                for (i, stop) in stops.iter().enumerate() {
                    let Value::List(pair) = stop else { return Err(format!("ramp[{i}]: expected [position, colour]")) };
                    if pair.len() != 2 { return Err(format!("ramp[{i}]: expected [position, colour]")); }
                    let at = range(&pair[0], &format!("ramp[{i}].position"), 0.0, 1.0)?;
                    if ramp.last().is_some_and(|(prev, _)| *prev >= at) { return Err(format!("ramp[{i}].position: stops must increase")); }
                    ramp.push((at, rgb(&pair[1], &format!("ramp[{i}].color"))?));
                }
                Node::Colorize { a, ramp }
            }
            "mix_color" => Node::MixColor { a: self.reference(arg(0), "c1", true)?, b: self.reference(arg(1), "c2", true)?, mask: field(2, "mask")? },
            "out" => {
                let o = Options::new(arg(0), &["base_color", "height", "roughness", "alpha", "normal_strength"])?;
                let base_color = self.reference(o.get("base_color"), "base_color", true)?;
                let height = self.reference(o.get("height"), "height", false)?;
                let normal_strength = o.num("normal_strength", 1.0, 0.0, f32::MAX)?;
                // A number becomes a constant node. Check both fields before
                // recording either, so a failed call changes no nodes.
                let scalar = |name| match o.get(name) {
                    v @ Value::Number(_) => Ok(Err(range(v, name, 0.0, 1.0)?)),
                    v => self.reference(v, name, false).map(Ok),
                };
                let roughness: Result<usize, f32> = scalar("roughness")?;
                let alpha: Option<Result<usize, f32>> = match o.get("alpha") { Value::Nil => None, _ => Some(scalar("alpha")?) };
                let mut node = |v: Result<usize, f32>| v.unwrap_or_else(|value| { let i = self.nodes.len(); self.push(Node::Const(value)); i });
                let roughness = node(roughness);
                let alpha = alpha.map(node);
                self.outputs = Some(Outputs { base_color, height, roughness, alpha, normal_strength });
                return Ok(Value::Nil);
            }
            _ => unreachable!(),
        };
        Ok(self.push(node))
    }
}
