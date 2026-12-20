//! Scalar draw operations. Keep values virtual until dead outputs (including
//! varyings unused in the fragment stage) have been removed.
use alloc::{format, string::String, vec, vec::Vec};
use crate::{encode, isa::*, regalloc::{allocate, Interval}, sched};
use super::{ColorFormat, ShaderBinary, UniformSource};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Value(usize);
const NONE: Value = Value(usize::MAX);

#[derive(Clone, Copy)]
enum Kind {
    Load(UniformSource),
    Payload(u8),
    Attribute(u16),
    Varying(u8),
    Alu(Add, Unpack),
    Mul(Mul),
    Compare(Add, Cond, bool),
    Select,
    Start,
    Repeat,
    Discard,
    Sample { slot: u32, explicit_lod: bool },
    Vpm,
    Color(Option<UniformSource>),
}

#[derive(Clone, Copy)]
struct Op {
    kind: Kind,
    dst: Value,
    src: [Value; 5],
}

impl Op {
    fn new(kind: Kind, dst: Value, inputs: &[Value]) -> Self {
        let mut src = [NONE; 5];
        src[..inputs.len()].copy_from_slice(inputs);
        Self { kind, dst, src }
    }

    fn outputs(self) -> core::ops::Range<usize> {
        match (self.kind, self.dst) {
            (_, NONE) => 0..0,
            (Kind::Sample { .. }, Value(v)) => v..v + 4,
            (_, Value(v)) => v..v + 1,
        }
    }
}

/// Scalar code generator, usable with alloc alone. Values belong to one
/// builder. End a stage with vertex_outputs or color, then call finish.
#[derive(Clone, Default)]
pub struct ShaderBuilder {
    ops: Vec<Op>,
    count: usize,
    depth: usize,
    loop_start: usize,
    invariant: Vec<Op>,
}

impl ShaderBuilder {
    fn value(&mut self, kind: Kind, src: &[Value]) -> Value {
        let dst = Value(self.count);
        self.count += 1;
        self.ops.push(Op::new(kind, dst, src));
        dst
    }

    pub fn load(&mut self, source: UniformSource) -> Value {
        // Relative loop branches leave the uniform pointer unchanged. Hoist
        // every stream pop out of the outermost loop, including sampler state.
        if self.depth != 0 {
            if let Some(op) = self.invariant.iter().find(|op| matches!(op.kind, Kind::Load(s) if s == source)) {
                return op.dst;
            }
            let v = Value(self.count);
            self.count += 1;
            self.invariant.push(Op::new(Kind::Load(source), v, &[]));
            return v;
        }
        self.value(Kind::Load(source), &[])
    }

    pub fn bits(&mut self, bits: u32) -> Value {
        self.load(UniformSource::Constant(bits))
    }

    pub fn float(&mut self, f: f32) -> Value {
        self.bits(f.to_bits())
    }

    pub fn attribute(&mut self, row: u16) -> Value {
        self.value(Kind::Attribute(row), &[])
    }

    pub fn frag_coord(&mut self) -> [Value; 4] {
        // §4.2. Save W before any varying or ordinary temporary. Z is provisional.
        let w = self.value(Kind::Payload(3), &[]);
        let z = self.value(Kind::Payload(1), &[]);
        [self.query(Add::Fxcd), self.query(Add::Fycd), z, w]
    }

    pub fn varying(&mut self, lane: u8, perspective_w: Option<Value>) -> Value {
        let v = self.value(Kind::Varying(lane), &[]);
        match perspective_w {
            Some(w) => self.mul(Mul::Fmul, v, w),
            None => v,
        }
    }

    pub fn query(&mut self, op: Add) -> Value {
        self.value(Kind::Alu(op, Unpack::None), &[])
    }

    pub fn unary(&mut self, op: Add, a: Value) -> Value {
        self.value(Kind::Alu(op, Unpack::None), &[a])
    }

    pub fn unpack(&mut self, a: Value, unpack: Unpack) -> Value {
        self.value(Kind::Alu(Add::Fmov, unpack), &[a])
    }

    pub fn binary(&mut self, op: Add, a: Value, b: Value) -> Value {
        if a == b && matches!(op, Add::Fmax | Add::Fmin) {
            return a;
        }
        self.value(Kind::Alu(op, Unpack::None), &[a, b])
    }

    pub fn mul(&mut self, op: Mul, a: Value, b: Value) -> Value {
        self.value(Kind::Mul(op), &[a, b])
    }

    pub fn convert(&mut self, op: Mul, a: Value) -> Value {
        self.value(Kind::Mul(op), &[a])
    }

    pub fn compare(&mut self, op: Add, flag: Cond, invert: bool, a: Value, b: Value) -> Value {
        self.value(Kind::Compare(op, flag, invert), &[a, b])
    }

    pub fn select(&mut self, test: Value, yes: Value, no: Value) -> Value {
        if yes == no { return yes; }
        self.value(Kind::Select, &[test, yes, no])
    }

    /// Assign a loop-carried variable. Other expressions produce fresh values.
    pub fn assign(&mut self, dst: Value, value: Value) {
        self.ops.push(Op::new(Kind::Alu(Add::Mov, Unpack::None), dst, &[value]));
    }

    pub fn start_loop(&mut self) {
        if self.depth == 0 { self.loop_start = self.ops.len(); }
        self.depth += 1;
        self.ops.push(Op::new(Kind::Start, NONE, &[]));
    }

    pub fn repeat_while_any(&mut self, mask: Value) -> Result<(), String> {
        self.depth = self.depth.checked_sub(1).ok_or("repeat outside loop")?;
        self.ops.push(Op::new(Kind::Repeat, NONE, &[mask]));
        if self.depth == 0 {
            self.ops.splice(self.loop_start..self.loop_start, self.invariant.drain(..));
        }
        Ok(())
    }

    pub fn discard(&mut self, mask: Value) {
        self.ops.push(Op::new(Kind::Discard, NONE, &[mask]));
    }

    pub fn sample(&mut self, slot: u32, uv: [Value; 2], lod: Option<Value>) -> [Value; 4] {
        let config = if self.depth != 0 {
            [self.load(UniformSource::Texture(slot)), self.load(UniformSource::Sampler(slot))]
        } else {
            [NONE; 2]
        };
        let first = self.value(Kind::Sample { slot, explicit_lod: lod.is_some() },
            &[uv[0], uv[1], lod.unwrap_or(NONE), config[0], config[1]]);
        self.count += 3;
        core::array::from_fn(|i| Value(first.0 + i))
    }

    pub fn color(&mut self, target: u8, format: ColorFormat, rgba: [Value; 4]) {
        let rg = self.binary(Add::Vfpack, rgba[0], rgba[1]);
        let ba = self.binary(Add::Vfpack, rgba[2], rgba[3]);
        let config = Some(UniformSource::TlbColor { target, format });
        match format {
            ColorFormat::Rgba8 => {
                let rg = self.convert(Mul::Vftounorm8, rg);
                let ba = self.convert(Mul::Vftounorm8, ba);
                let pixel = self.binary(Add::Vpack, rg, ba);
                self.ops.push(Op::new(Kind::Color(config), NONE, &[pixel]));
            }
            ColorFormat::Rgba16F => {
                self.ops.push(Op::new(Kind::Color(config), NONE, &[rg]));
                self.ops.push(Op::new(Kind::Color(None), NONE, &[ba]));
            }
        }
    }

    /// X and Y scale already include the viewport half extent and 12.4 factor.
    /// The rasterizer applies the XY offset. Depth is scaled and biased here.
    pub fn vertex_outputs(&mut self, coordinate: bool, clip: [Value; 4], varyings: &[Value]) {
        use UniformSource::*;
        let inv = self.unary(Add::Recip, clip[3]);
        let mut screen = [NONE; 3];
        for (i, source) in [ViewportScaleX, ViewportScaleY, ViewportScaleZ].into_iter().enumerate() {
            let ndc = self.mul(Mul::Fmul, clip[i], inv);
            let scale = self.load(source);
            let scaled = self.mul(Mul::Fmul, ndc, scale);
            screen[i] = if i < 2 {
                self.unary(Add::Ftoin, scaled)
            } else {
                let offset = self.load(ViewportOffsetZ);
                self.binary(Add::Fadd, scaled, offset)
            };
        }
        let xy = self.binary(Add::Vpack, screen[0], screen[1]);
        let words = [xy, screen[2], inv];
        let (prefix, suffix): (&[Value], &[Value]) = if coordinate { (&clip, &[]) } else { (&[], varyings) };
        for &v in prefix.iter().chain(&words).chain(suffix) {
            self.ops.push(Op::new(Kind::Vpm, NONE, &[v]));
        }
    }

    // Follow all definitions of a live value, including updates on loop back edges.
    fn trim(&mut self) -> Result<(), String> {
        if self.depth != 0 { return Err("unclosed loop".into()); }
        let mut defs = vec![Vec::new(); self.count];
        let mut work = Vec::new();
        for (i, op) in self.ops.iter().enumerate() {
            if op.dst == NONE { work.push(i); }
            for d in op.outputs() {
                defs.get_mut(d).ok_or("invalid destination")?.push(i);
            }
        }
        let mut used = vec![false; self.ops.len()];
        while let Some(i) = work.pop() {
            if core::mem::replace(&mut used[i], true) { continue; }
            for v in self.ops[i].src {
                if v == NONE { continue; }
                let inputs = defs.get_mut(v.0).ok_or("invalid source")?;
                work.append(inputs);
            }
        }
        let mut keep = used.into_iter();
        self.ops.retain(|_| keep.next().unwrap());
        Ok(())
    }

    /// Remove unused inputs and return the surviving FS lanes in stream order.
    /// Call after emitting all outputs.
    pub fn live_varyings(&mut self) -> Result<Vec<u8>, String> {
        self.trim()?;
        Ok(self.ops.iter().filter_map(|op| match op.kind {
            Kind::Varying(lane) => Some(lane),
            _ => None,
        }).collect())
    }

    fn registers(&self) -> Result<(Vec<u8>, u8), String> {
        let mut intervals = vec![Interval { start: usize::MAX, end: 0 }; self.count];
        let mut implicit = Vec::new();
        let mut stack = Vec::new();
        for (pc, op) in self.ops.iter().enumerate() {
            for i in op.outputs().chain(op.src.into_iter().filter(|v| *v != NONE).map(|v| v.0)) {
                intervals[i].start = intervals[i].start.min(pc);
                intervals[i].end = pc;
            }
            match op.kind {
                Kind::Varying(_) => implicit.push(pc),
                Kind::Start => stack.push(pc),
                Kind::Repeat => {
                    let head = stack.pop().ok_or("unmatched repeat")?;
                    for span in &mut intervals {
                        if span.start < head && span.end >= head {
                            span.end = pc;
                        }
                    }
                }
                _ => {}
            }
        }
        let live: Vec<_> = intervals.iter().copied().filter(|i| i.start != usize::MAX).collect();
        let alloc = allocate(&live, &implicit, 0)?;
        let mut regs = alloc.registers.into_iter();
        Ok((intervals.iter().map(|i| {
            if i.start == usize::MAX { 0 } else { regs.next().unwrap() }
        }).collect(), alloc.threads))
    }

    pub fn finish(mut self) -> Result<ShaderBinary, String> {
        self.trim()?;
        let (regs, threads) = self.registers()?;
        let mut out = Emitter {
            indexed: self.ops.iter().filter(|op| matches!(op.kind, Kind::Vpm)).count() <= 16,
            ..Emitter::default()
        };
        for op in self.ops {
            out.emit(op, &regs)?;
        }
        if out.output != 0 {
            out.alu(Alu::default().add(Add::Vpmwt, Dst::NONE, Src::None, Src::None))?;
        }
        out.switch(3)?;
        let code = sched::schedule(&out.words, threads)?;
        Ok(ShaderBinary {
            code, uniforms: out.uniforms,
            vpm_input_words: out.input, vpm_output_words: out.output,
            threads, single_seg: !out.sampled, reads_instance_id: out.iid,
        })
    }
}

#[derive(Default)]
struct Emitter {
    words: Vec<u64>,
    uniforms: Vec<UniformSource>,
    heads: Vec<usize>,
    input: u16,
    output: u16,
    sampled: bool,
    indexed: bool,
    iid: bool,
}

impl Emitter {
    fn alu(&mut self, alu: Alu) -> Result<(), String> {
        let word = encode(Instruction::Alu(alu)).map_err(|e| format!("{e} in {alu:?}"))?;
        self.words.push(word);
        Ok(())
    }

    fn switch(&mut self, slots: usize) -> Result<(), String> {
        self.alu(Alu::default().signal(Sig::Thrsw, None))?;
        for _ in 0..slots { self.alu(Alu::default())?; }
        Ok(())
    }

    fn load(&mut self, dst: Dst, source: UniformSource) -> Result<(), String> {
        if let UniformSource::Constant(bits) = source {
            if let Some(i) = small_imm_index(bits) {
                return self.alu(Alu::default().add(Add::Mov, dst, Src::Imm(i), Src::None));
            }
        }
        self.uniforms.push(source);
        self.alu(Alu::default().signal(Sig::Ldunifrf, Some(dst)))
    }

    fn magic(&mut self, m: Magic, src: Src) -> Result<(), String> {
        self.alu(Alu::default().mul(Mul::Mov, Dst::Magic(m), src, Src::None))
    }

    fn test(&mut self, mask: Src) -> Result<(), String> {
        self.alu(Alu::default().add(Add::Mov, Dst::NONE, mask, Src::None).flags(Cond::PUSHZ))
    }

    fn emit(&mut self, op: Op, regs: &[u8]) -> Result<(), String> {
        let [a, b, c, p0, p1] = op.src.map(|v| if v == NONE { Src::None } else { Src::Rf(regs[v.0]) });
        let rf = |i| Dst::Rf(regs[op.dst.0 + i]);
        let dst = if op.dst == NONE { Dst::NONE } else { rf(0) };
        let alu = Alu::default();
        match op.kind {
            Kind::Load(source) => self.load(dst, source)?,
            Kind::Payload(r) => self.alu(alu.add(Add::Mov, dst, Src::Rf(r), Src::None))?,
            Kind::Varying(_) => {
                self.alu(alu.signal(Sig::Ldvary, Some(dst)))?;
                self.alu(alu.add(Add::Fadd, dst, Src::Rf(0), Src::Rf(regs[op.dst.0])))?;
            }
            Kind::Attribute(row) => {
                self.input = self.input.max(row.checked_add(1).ok_or("VPM input overflow")?);
                let index = if row < 16 { Src::Imm(row as u8) } else {
                    self.load(dst, UniformSource::Constant(u32::from(row)))?;
                    Src::Rf(regs[op.dst.0])
                };
                self.alu(alu.add(Add::LdvpmvIn, dst, index, Src::None))?;
            }
            Kind::Alu(add, unpack) => {
                self.iid |= add == Add::Iid;
                let mut inst = alu.add(add, dst, a, b);
                inst.add.unpack_a = unpack;
                self.alu(inst)?;
            }
            Kind::Mul(mul) => self.alu(alu.mul(mul, dst, a, b))?,
            Kind::Compare(add, cond, invert) => {
                self.alu(alu.add(add, Dst::NONE, a, b).flags(cond))?;
                let read = if invert { Add::Vflna } else { Add::Vfla };
                self.alu(alu.add(read, dst, Src::None, Src::None))?;
            }
            Kind::Select => {
                self.test(a)?;
                self.alu(alu.add(Add::Mov, dst, c, Src::None))?;
                self.alu(alu.add(Add::Mov, dst, b, Src::None).flags(Cond::IFNA))?;
            }
            Kind::Discard => {
                self.test(a)?;
                self.alu(Alu::clrmsf(Cond::IFNA))?;
            }
            Kind::Start => self.heads.push(self.words.len()),
            Kind::Repeat => {
                self.test(a)?;
                let target = self.heads.pop().ok_or("unmatched loop")?;
                let distance = self.words.len() + 4 - target;
                let back = i32::try_from(distance * 8).map_err(|_| "loop branch out of range")?;
                let branch = Branch::relative(-back, BranchCond::Anyna);
                self.words.push(encode(Instruction::Branch(branch))?);
                for _ in 0..3 { self.alu(alu)?; }
            }
            Kind::Sample { slot, explicit_lod } => {
                self.sampled = true;
                if p0 == Src::None {
                    for source in [UniformSource::Texture(slot), UniformSource::Sampler(slot)] {
                        self.uniforms.push(source);
                        self.alu(alu.signal(Sig::Wrtmuc, None))?;
                    }
                } else {
                    self.magic(Magic::Tmuc, p0)?;
                    self.magic(Magic::Tmuc, p1)?;
                }
                if explicit_lod { self.magic(Magic::Tmub, c)?; }
                self.magic(Magic::Tmut, b)?;
                self.magic(if explicit_lod { Magic::Tmuslod } else { Magic::Tmus }, a)?;
                self.switch(2)?;
                for i in 0..4 { self.alu(alu.signal(Sig::Ldtmu, Some(rf(i))))?; }
            }
            Kind::Vpm => {
                if self.indexed {
                    self.alu(alu.add(Add::Stvpmv, Dst::NONE, Src::Imm(self.output as u8), a))?;
                } else {
                    self.magic(Magic::Vpm, a)?;
                }
                self.output = self.output.checked_add(1).ok_or("VPM output overflow")?;
            }
            Kind::Color(source) => {
                if let Some(s) = source {
                    self.uniforms.push(s);
                    self.magic(Magic::Tlbu, a)?;
                } else {
                    self.magic(Magic::Tlb, a)?;
                }
            }
        }
        Ok(())
    }
}
