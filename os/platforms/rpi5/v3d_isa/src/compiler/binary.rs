//! Little-endian draw dialect payload for the native HAL. Only accept payloads
//! from the host compiler. Structural and hazard checks cannot authenticate code.
use alloc::{string::String, vec::Vec};
use super::*;
use crate::{decode, isa::{Add, BranchCond, Dst, Instruction, Magic, Mul, Sig, Src}, validate};

const MAGIC: &[u8; 8] = b"MKPV3D1\0";

fn put(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn count(value: usize) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| "draw field exceeds u32".into())
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let (head, rest) = self.0.split_first_chunk().ok_or("short V3D draw payload")?;
        self.0 = rest;
        Ok(*head)
    }

    fn word(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T, String>) -> Result<Vec<T>, String> {
        let n = self.word()? as usize;
        let mut out = Vec::new();
        // Every item consumes at least a word. Avoid allocating from a
        // declared length until the corresponding bytes are present.
        if n > self.0.len() / 4 { return Err("invalid V3D item count".into()); }
        for _ in 0..n { out.push(read(self)?); }
        Ok(out)
    }

    fn stage(&mut self) -> Result<ShaderBinary, String> {
        let [threads, flags] = self.take()?;
        if flags > 3 { return Err("invalid stage flags".into()); }
        let vpm_input_words = u16::from_le_bytes(self.take()?);
        let vpm_output_words = u16::from_le_bytes(self.take()?);
        let code = self.list(|r| Ok(u64::from_le_bytes(r.take()?)))?;
        let uniforms = self.list(|r| {
            use UniformSource::*;
            Ok(match r.word()? {
                0 => Constant(r.word()?),
                1 => ViewportScaleX,
                2 => ViewportScaleY,
                3 => ViewportScaleZ,
                4 => ViewportOffsetZ,
                5 => Texture(r.word()?),
                6 => Sampler(r.word()?),
                7 => TextureSize { slot: r.word()?, axis: r.take::<1>()?[0] },
                8 => {
                    let [target, fmt] = r.take()?;
                    let format = match fmt {
                        0 => ColorFormat::Rgba8,
                        1 => ColorFormat::Rgba16F,
                        _ => return Err("invalid TLB format".into()),
                    };
                    TlbColor { target, format }
                }
                9 => Word { block: r.take::<1>()?[0], word: r.word()? },
                10 => User { io: r.word()? as usize, word: r.word()? },
                _ => return Err("invalid V3D uniform source".into()),
            })
        })?;
        Ok(ShaderBinary { code, uniforms, vpm_input_words, vpm_output_words, threads,
            single_seg: flags & 1 != 0, reads_instance_id: flags & 2 != 0 })
    }
}

impl ShaderBinary {
    fn store(&self, out: &mut Vec<u8>) -> Result<(), String> {
        out.extend([self.threads, self.single_seg as u8 | (self.reads_instance_id as u8) << 1]);
        out.extend(self.vpm_input_words.to_le_bytes());
        out.extend(self.vpm_output_words.to_le_bytes());
        put(out, count(self.code.len())?);
        for word in &self.code { out.extend(word.to_le_bytes()); }
        put(out, count(self.uniforms.len())?);
        for &u in &self.uniforms {
            use UniformSource::*;
            match u {
                Constant(v) => { put(out, 0); put(out, v); }
                ViewportScaleX => put(out, 1),
                ViewportScaleY => put(out, 2),
                ViewportScaleZ => put(out, 3),
                ViewportOffsetZ => put(out, 4),
                Texture(i) => { put(out, 5); put(out, i); }
                Sampler(i) => { put(out, 6); put(out, i); }
                TextureSize { slot, axis } => { put(out, 7); put(out, slot); out.push(axis); }
                TlbColor { target, format } => {
                    put(out, 8);
                    out.extend([target, u8::from(format == ColorFormat::Rgba16F)]);
                }
                Word { block, word } => { put(out, 9); out.push(block); put(out, word); }
                User { io, word } => { put(out, 10); put(out, count(io)?); put(out, word); }
            }
        }
        Ok(())
    }

    fn check(&self, textures: usize, varyings: u8, discard: bool) -> Result<(), String> {
        validate(&self.code, self.threads)?;
        let mut stream = self.uniforms.iter();
        let (mut n, mut stores, mut switches) = (0usize, 0usize, 0usize);
        let mut iid = false;
        let mut clears_msf = false;
        let mut last_pop = None;
        let mut loaded = [None; 64];
        let mut pending_ba = false;
        for (pc, &word) in self.code.iter().enumerate() {
            let a = match decode(word)? {
                Instruction::Alu(a) => a,
                Instruction::Branch(b) => {
                    let head = crate::validate::destination(pc, b, self.code.len())?;
                    if b.bdu.is_some() || b.cond != BranchCond::Anyna || head >= pc
                        || last_pop.is_some_and(|p| p >= head)
                    {
                        return Err("invalid draw loop or repeated uniform read".into());
                    }
                    continue;
                }
            };
            n += usize::from(a.sig.ldvary());
            switches += usize::from(a.sig.thrsw());
            clears_msf |= a.add.op == Add::Setmsf;
            if a.add.op.vpm_store() {
                if a.add.op != Add::Stvpmv || a.add.a != Src::Imm(stores as u8) || stores >= 16 {
                    return Err("invalid indexed VPM store".into());
                }
                stores += 1;
            }
            if a.add.op.vpm_load() {
                let row = match a.add.a {
                    Src::Imm(i) => crate::isa::small_imm(i),
                    Src::Rf(r) => match loaded[r as usize] {
                        Some(UniformSource::Constant(i)) => Some(i),
                        _ => None,
                    },
                    Src::None => None,
                };
                if a.add.op != Add::LdvpmvIn || row.is_none_or(|r| r >= self.vpm_input_words as u32) {
                    return Err("draw reads outside its VPM inputs".into());
                }
            }
            iid |= a.add.op == Add::Iid;
            let mut pop = matches!(a.sig, Sig::Ldunifrf | Sig::Wrtmuc);
            if !matches!(a.sig, Sig::None | Sig::Thrsw | Sig::Ldvary | Sig::Ldunifrf | Sig::Wrtmuc | Sig::Ldtmu) {
                return Err("unexpected draw signal".into());
            }
            let mut tlb = false;
            for dst in a.destinations() {
                let m = match dst {
                    Dst::Magic(m) => m,
                    Dst::Rf(r) => { loaded[r as usize] = None; continue; }
                };
                match m {
                    Magic::Vpm => stores += 1,
                    Magic::Tlbu if !pending_ba && !pop => { pop = true; tlb = true; }
                    Magic::Tlb if pending_ba => pending_ba = false,
                    Magic::Tmuc if a.mul.op == Mul::Mov && a.mul.dst == dst => {
                        let Src::Rf(r) = a.mul.a else { return Err("expected TMU config register".into()); };
                        if !matches!(loaded[r as usize], Some(UniformSource::Texture(_) | UniformSource::Sampler(_))) {
                            return Err("unbound TMU configuration".into());
                        }
                    }
                    Magic::Nop | Magic::Tmut | Magic::Tmus
                    | Magic::Tmub | Magic::Tmuslod => {}
                    _ => return Err("unexpected draw write port".into()),
                }
            }
            if pop {
                use UniformSource::*;
                let &u = stream.next().ok_or("missing uniform word")?;
                last_pop = Some(pc);
                if matches!(u, TlbColor { .. }) != tlb { return Err("misplaced TLB uniform".into()); }
                if tlb { pending_ba = matches!(u, TlbColor { format: ColorFormat::Rgba16F, .. }); }
                if a.sig == Sig::Wrtmuc && !matches!(u, Texture(_) | Sampler(_)) {
                    return Err("unbound wrtmuc configuration".into());
                }
                if let Some(Dst::Rf(r)) = a.sig_dst { loaded[r as usize] = Some(u); }
                match u {
                    Texture(i) | Sampler(i) | TextureSize { slot: i, .. } if i as usize >= textures =>
                        return Err("texture slot outside table".into()),
                    TextureSize { axis: 2.., .. } | TlbColor { target: 8.., .. } | Word { block: 9.., .. } =>
                        return Err("invalid uniform binding".into()),
                    _ => {}
                }
            }
        }
        if n != varyings as usize || stores != self.vpm_output_words as usize || stream.next().is_some()
            || self.single_seg != (switches == 1) || iid != self.reads_instance_id
            || clears_msf != discard || pending_ba
        {
            return Err("V3D stage metadata mismatch".into());
        }
        Ok(())
    }
}

impl CompiledV3dProgram {
    pub fn validate(&self) -> Result<(), String> {
        if self.attributes.len() > 31 || self.varying_count > 128 ||
            self.flat_shade_mask.checked_shr(u32::from(self.varying_count)).unwrap_or(0) != 0
        {
            return Err("invalid draw layout".into());
        }
        let (mut cs, mut vs) = (0, 0);
        for a in &self.attributes {
            let stride = if a.instance { self.instance_words } else { self.geometry_words };
            if !(1..=4).contains(&a.words) || a.cs_words > a.words || a.vs_words > a.words
                || stride.checked_sub(a.offset).is_none_or(|left| left < u16::from(a.words))
            {
                return Err("invalid attribute layout".into());
            }
            cs += u16::from(a.cs_words);
            vs += u16::from(a.vs_words);
        }
        if cs != self.cs.vpm_input_words || vs != self.vs.vpm_input_words
            || self.cs.vpm_output_words != 7 + u16::from(self.point_size)
            || self.vs.vpm_output_words != 3 + u16::from(self.point_size) + u16::from(self.varying_count)
            || self.fs.vpm_input_words != 0 || self.fs.vpm_output_words != 0
        {
            return Err("inconsistent VPM layout".into());
        }
        if self.writes_z { return Err("no depth output in the native draw interface".into()); }
        self.cs.check(self.textures.len(), 0, false)?;
        self.vs.check(self.textures.len(), 0, false)?;
        self.fs.check(self.textures.len(), self.varying_count, self.uses_discard)
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut out = MAGIC.to_vec();
        out.extend(self.geometry_words.to_le_bytes());
        out.extend(self.instance_words.to_le_bytes());
        out.extend(self.flat_shade_mask.to_le_bytes());
        out.extend([self.varying_count, self.point_size as u8 | (self.uses_discard as u8) << 1
            | (self.writes_z as u8) << 2]);
        put(&mut out, count(self.attributes.len())?);
        for a in &self.attributes {
            out.extend(a.offset.to_le_bytes());
            out.extend([a.instance as u8, a.words, a.cs_words, a.vs_words]);
        }
        put(&mut out, count(self.textures.len())?);
        for t in &self.textures {
            put(&mut out, count(t.io)?);
            if t.sampler == Some(u32::MAX) { return Err("reserved sampler index".into()); }
            put(&mut out, t.sampler.unwrap_or(u32::MAX));
            if let Some(s) = t.state {
                let mode = match s.address {
                    AddressMode::ClampToEdge => 0, AddressMode::ClampToZero => 1,
                    AddressMode::Repeat => 2, AddressMode::MirroredRepeat => 3,
                };
                out.extend([1, s.linear as u8, mode, s.anisotropy]);
                put(&mut out, s.binding);
            } else { out.push(0); }
        }
        for s in [&self.cs, &self.vs, &self.fs] { s.store(&mut out)?; }
        Ok(out)
    }

    /// Revalidate a compiler-produced payload before mapping it into HAL state.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut r = Reader(bytes.strip_prefix(MAGIC).ok_or("bad V3D draw header")?);
        let geometry_words = u16::from_le_bytes(r.take()?);
        let instance_words = u16::from_le_bytes(r.take()?);
        let flat_shade_mask = u128::from_le_bytes(r.take()?);
        let [varying_count, flags] = r.take()?;
        if flags > 7 { return Err("invalid draw flags".into()); }
        let attributes = r.list(|r| {
            let offset = u16::from_le_bytes(r.take()?);
            let [instance, words, cs_words, vs_words] = r.take()?;
            if instance > 1 { return Err("invalid instance divisor".into()); }
            Ok(Attribute { offset, instance: instance != 0, words, cs_words, vs_words })
        })?;
        let textures = r.list(|r| {
            let io = r.word()? as usize;
            let sampler = r.word()?;
            let state = match r.take()? {
                [0] => None,
                [1] => {
                    let [linear, mode, anisotropy] = r.take()?;
                    if linear > 1 { return Err("invalid filter".into()); }
                    let address = match mode {
                        0 => AddressMode::ClampToEdge, 1 => AddressMode::ClampToZero,
                        2 => AddressMode::Repeat, 3 => AddressMode::MirroredRepeat,
                        _ => return Err("invalid address mode".into()),
                    };
                    Some(SamplerState { binding: r.word()?, linear: linear != 0, address, anisotropy })
                }
                _ => return Err("invalid sampler".into()),
            };
            Ok(TextureBinding { io, sampler: (sampler != u32::MAX).then_some(sampler), state })
        })?;
        let program = Self {
            cs: r.stage()?, vs: r.stage()?, fs: r.stage()?, geometry_words, instance_words,
            attributes, textures, varying_count, flat_shade_mask,
            point_size: flags & 1 != 0, uses_discard: flags & 2 != 0, writes_z: flags & 4 != 0,
        };
        if !r.0.is_empty() { return Err("trailing V3D payload bytes".into()); }
        program.validate()?;
        Ok(program)
    }
}
