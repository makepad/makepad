//! All inter-item edges go through the body verdict's stable definition table.
use super::*;
use crate::body_facts::{FactCodec, FactDecodec, read_u8, read_u32, read_str, write_str};

fn write_target(t: Target, c: &mut dyn FactCodec, out: &mut Vec<u8>) -> Option<()> {
    let (tag, id) = match t {
        Target::Item(d) => (0, c.def(d)?),
        Target::Closure(i) => (1, i),
        Target::Param(i) => (2, i),
        Target::Compare(i) => (3, i),
        Target::Scalar => (4, 0),
    };
    out.push(tag);
    out.extend_from_slice(&id.to_le_bytes());
    Some(())
}

fn read_target(bytes: &mut &[u8], d: &mut dyn FactDecodec, n: u32) -> Option<Target> {
    let tag = read_u8(bytes)?;
    let id = read_u32(bytes)?;
    Some(match tag {
        0 => Target::Item(d.def(id)?),
        1 if id > 0 && id < n => Target::Closure(id),
        2 => Target::Param(id),
        3 => Target::Compare(id),
        4 if id == 0 => Target::Scalar,
        _ => return None,
    })
}

fn write_pairs(out: &mut Vec<u8>, pairs: &[(u32, u32)]) -> Option<()> {
    out.extend_from_slice(&u32::try_from(pairs.len()).ok()?.to_le_bytes());
    for (a, b) in pairs {
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    Some(())
}

fn read_pairs(bytes: &mut &[u8]) -> Option<Vec<(u32, u32)>> {
    let mut pairs = Vec::new();
    for _ in 0..read_u32(bytes)? { pairs.push((read_u32(bytes)?, read_u32(bytes)?)); }
    Some(pairs)
}

impl BodyEffectSummary {
    pub(crate) fn encode(&self, c: &mut dyn FactCodec, out: &mut Vec<u8>) -> Option<()> {
        out.extend_from_slice(&u32::try_from(self.0.len()).ok()?.to_le_bytes());
        for node in &self.0 {
            out.push(u8::from(node.drop_glue));
            write_pairs(out, &node.drop_params)?;
            out.extend_from_slice(&u32::try_from(node.sites.len()).ok()?.to_le_bytes());
            for site in &node.sites {
                out.extend_from_slice(&site.bits.0.to_le_bytes());
                out.extend_from_slice(&site.open.0.to_le_bytes());
                out.extend_from_slice(&site.rel.to_le_bytes());
                write_str(out, &site.name)?;
            }
            out.extend_from_slice(&u32::try_from(node.calls.len()).ok()?.to_le_bytes());
            for call in &node.calls {
                write_pairs(out, &call.drop_args)?;
                write_target(call.target, c, out)?;
                out.extend_from_slice(&call.rel.to_le_bytes());
                if let Some(rank) = call.held { out.extend_from_slice(&[1, rank]); } else { out.push(0); }
                out.extend_from_slice(&u32::try_from(call.args.len()).ok()?.to_le_bytes());
                for &(i, arg) in &call.args {
                    out.extend_from_slice(&i.to_le_bytes());
                    write_target(arg, c, out)?;
                }
            }
        }
        Some(())
    }

    pub(crate) fn decode(bytes: &mut &[u8], d: &mut dyn FactDecodec) -> Option<Self> {
        let n = read_u32(bytes)?;
        if n == 0 { return None; }
        let mut nodes = Vec::new();
        for _ in 0..n {
            let drop_glue = match read_u8(bytes)? { 0 => false, 1 => true, _ => return None };
            let mut node = Node { drop_glue, drop_params: read_pairs(bytes)?, ..Node::default() };
            for _ in 0..read_u32(bytes)? {
                let bits = EffectBits(read_u32(bytes)?);
                let open = EffectBits(read_u32(bytes)?);
                if !EffectBits::ALL.contains(bits | open) { return None; }
                node.sites.push(Site { bits, open, rel: read_u32(bytes)?, name: read_str(bytes)? });
            }
            for _ in 0..read_u32(bytes)? {
                let drop_args = read_pairs(bytes)?;
                if drop_args.iter().any(|&(_, i)| i == 0 || i >= n) { return None; }
                let target = read_target(bytes, d, n)?;
                if target == Target::Scalar { return None; }
                let rel = read_u32(bytes)?;
                let held = match read_u8(bytes)? { 0 => None, 1 => Some(read_u8(bytes)?), _ => return None };
                let mut args = Vec::new();
                for _ in 0..read_u32(bytes)? {
                    args.push((read_u32(bytes)?, read_target(bytes, d, n)?));
                }
                node.calls.push(Call { target, rel, held, args, drop_args });
            }
            nodes.push(node);
        }
        Some(Self(nodes))
    }
}
