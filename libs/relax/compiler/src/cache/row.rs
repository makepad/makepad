//! Pending records can still move between stores on ledger refusal. Assign IDs
//! only under the destination's lock. Image assembly and verification can undo
//! that substitution without decoding any keys or changing their order.

use super::*;

pub(super) fn compact_code(payload: &[u8], table_id: u128, mut intern: impl FnMut(&[u8]) -> Option<u32>) -> Option<Vec<u8>> {
    let mut d = D { b: payload, p: 0 };
    if table_id == 0 || d.u32()? != PENDING_VERSION { return None; }
    let mut out = E(Vec::with_capacity(payload.len()));
    out.u32(ENTRY_VERSION);
    out.u128(table_id);
    rewrite(d, out, |d, out, embedded| {
        let b = if embedded {
            let start = d.p;
            image::skip_fnkey(d, 0, &mut image::no_atoms)?;
            &d.b[start..d.p]
        } else {
            d.bytes()?
        };
        out.u32(intern(b)?);
        Some(())
    })
}

pub(super) fn expand_code(payload: &[u8], view: &IdentView) -> Option<Vec<u8>> {
    expand(payload, view.table_id(), |id| view.bytes(id))
}

fn expand<'a>(payload: &[u8], table_id: u128, bytes: impl Fn(u32) -> Option<&'a [u8]>) -> Option<Vec<u8>> {
    let mut d = D { b: payload, p: 0 };
    if table_id == 0 || d.u32()? != ENTRY_VERSION || d.u128()? != table_id { return None; }
    let mut out = E(Vec::with_capacity(payload.len()));
    out.u32(PENDING_VERSION);
    rewrite(d, out, |d, out, embedded| {
        let b = bytes(d.u32()?)?;
        if embedded { out.0.extend_from_slice(b); } else { out.bytes(b); }
        Some(())
    })
}

/// Copy the spans between identities verbatim, including the code, addends,
/// row-local references and the entire PC and digest tail. Only thunk and
/// counter symbols embed a key without its length in the pending record.
fn rewrite(mut d: D, mut out: E, mut replace: impl FnMut(&mut D, &mut E, bool) -> Option<()>) -> Option<Vec<u8>> {
    let mut start = d.p;
    let mut key = |d: &mut D, embedded| {
        out.0.extend_from_slice(&d.b[start..d.p]);
        replace(d, &mut out, embedded)?;
        start = d.p;
        Some(())
    };
    read_features(&mut d)?;
    d.str()?;
    d.u8()?;
    for _ in 0..2 {
        for _ in 0..d.u32()? { key(&mut d, false)?; }
    }
    for _ in 0..d.u32()? {
        key(&mut d, false)?;
        d.u8()?;
    }
    // CertSpec: crate identities and fingerprints, coarse files, inline
    // positions, then the direct and transitive summary inputs.
    let crates = d.u32()? as usize;
    d.take(crates.checked_mul(16)?)?;
    d.take(16 + 16 + 1 + 16)?;
    let files = d.u32()? as usize;
    d.take(files.checked_mul(32)?)?;
    let inlined = d.u32()? as usize;
    d.take(inlined.checked_mul(4 + 16)?)?;
    for _ in 0..d.u32()? {
        key(&mut d, false)?;
        let flags = d.u8()?;
        d.u128()?;
        if flags == CERT_TRANSITIVE { d.u64()?; }
    }
    d.bytes()?;
    let mut sites = LocationPatchTable::read(&mut d)?;
    for _ in 0..d.u32()? {
        d.u32()?;
        d.u8()?;
        match *d.b.get(d.p)? {
            tag if is_callee_tag(tag) => {
                d.u8()?;
                if callee_tag(tag) == tag { key(&mut d, false)?; } else { d.u32()?; }
            }
            RELOC_SYM_REF => { d.u8()?; d.u32()?; }
            RELOC_SITE => image::skip_sym(sites.site(&mut d)?, false)?,
            22..=24 => { d.u8()?; }
            _ => {
                // Sandbox place/TLS and made cells wrap another symbol. Each
                // wrapper owns a separate addend after its inner symbol.
                let outer = d.p;
                while matches!(*d.b.get(d.p)?, 15 | 16 | 28) { d.u8()?; }
                let wrappers = d.p - outer;
                match *d.b.get(d.p)? {
                    7 | 12 => { d.u8()?; key(&mut d, true)?; d.u64()?; }
                    14 => { d.u8()?; image::skip_fnkey(&mut d, 0, &mut image::no_atoms)?; d.u64()?; }
                    17 => { d.u8()?; d.u64()?; }
                    18 => { d.u8()?; d.str()?; d.u64()?; }
                    _ => image::skip_sym(&mut d, true)?,
                }
                d.take(wrappers.checked_mul(8)?)?;
            }
        }
    }
    sites.finish(&mut d)?;
    out.0.extend_from_slice(&d.b[start..]);
    Some(out.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_identities_roundtrip_in_wire_order() {
        let mut a = E::default();
        a.u8(KeyKind::Inst as u8);
        a.u128(1);
        a.u128(2);
        a.u32(0);
        let mut b = E::default();
        b.u8(KeyKind::Glue as u8);
        b.u8(0xff);
        b.u32(512);
        b.u8(1);
        let (a, b) = (a.0, b.0);
        let mut e = E::default();
        e.u32(PENDING_VERSION);
        write_features(&mut e, 1);
        e.str("host");
        e.u8(TIER_O3);
        for k in [&a, &b, &a] { e.u32(1); e.bytes(k); }
        e.u8(1);
        CertSpec {
            crate_idents: vec![1], coarse: true, coarse_files: vec![(3, 4)],
            exact_inl: vec![(0, 5)], exact_extra: vec![(b.clone(), CERT_NOUNWIND | CERT_NOCAPTURE, 6)],
            indirect: vec![(a.clone(), 7, 8)], ..CertSpec::default()
        }.write(&mut e);
        e.bytes(&[0; 64]);
        let pointer = e.0.len();
        e.u32(0);
        let tags = [20, 25 + RELOC_KEY_REF, 7, 12, RELOC_SYM_REF, 15, 14, 28];
        e.u32(tags.len() as u32);
        for (i, tag) in tags.into_iter().enumerate() {
            e.u32(i as u32 * 8);
            e.u8(kind_code(RelocKind::Pool64));
            e.u8(tag);
            match tag {
                20 => e.bytes(&b),
                31 | RELOC_SYM_REF => e.u32(0),
                7 | 12 => { e.0.extend_from_slice(if tag == 7 { &a } else { &b }); e.u64(11); }
                15 => { e.u8(7); e.0.extend_from_slice(&a); e.u64(12); e.u64(13); }
                14 => { e.u8(KeyKind::Sandbox as u8); e.str("domain"); e.0.extend_from_slice(&b); e.u64(14); }
                28 => { e.u8(2); e.u128(15); e.u64(16); e.u64(17); }
                _ => unreachable!(),
            }
        }
        let sites_at = e.0.len();
        PcSection::new(vec![1, 2], vec![0]).write_header(&mut e).unwrap();
        e.u128(18);
        e.u64(19);
        let tail = (e.0.len() - sites_at) as u32;
        e.0[pointer..pointer + 4].copy_from_slice(&tail.to_le_bytes());

        let keys = [a.as_slice(), b.as_slice()];
        let mut mentions = Vec::new();
        let row = compact_code(&e.0, 123, |k| {
            let id = keys.iter().position(|&b| b == k)? as u32;
            mentions.push(id);
            Some(id)
        }).unwrap();
        assert_eq!(mentions, [0, 1, 0, 1, 0, 1, 0, 1, 0]);
        let lookup = |id: u32| keys.get(id as usize).copied();
        assert_eq!(expand(&row, 123, lookup).as_ref(), Some(&e.0));
        assert!(expand(&row, 124, lookup).is_none());
        assert!(expand(&row, 123, |id| keys[..1].get(id as usize).copied()).is_none());
    }
}
