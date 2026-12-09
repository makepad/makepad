#![forbid(unsafe_code)]
//! Read the two glyph advances and two OS/2 heights used by CSS font-relative units.

use makepad_web_css::FaceUnitMetrics;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..)?.first_chunk().copied()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..)?.first_chunk().copied()?))
}

fn cmap_subtable(cmap: &[u8]) -> Option<&[u8]> {
    let count = usize::from(u16_at(cmap, 2)?);
    let records = cmap.get(4..)?.get(..count * 8)?;
    records.chunks_exact(8).filter_map(|record| {
        let sub = cmap.get(u32_at(record, 4)? as usize..)?;
        let format = u16_at(sub, 0)?;
        let rank = match (u16_at(record, 0)?, u16_at(record, 2)?, format) {
            (3, 10, 12) => 0,
            (3, 1, 4) => 1,
            (0, _, 4 | 12) => 2,
            _ => return None,
        };
        let len = if format == 12 { u32_at(sub, 4)? as usize } else { usize::from(u16_at(sub, 2)?) };
        Some((rank, sub.get(..len)?))
    }).min_by_key(|(rank, _)| *rank).map(|(_, sub)| sub)
}

fn glyph(sub: &[u8], code: u16) -> Option<u16> {
    let id = match u16_at(sub, 0)? {
        4 => {
            let count = usize::from(u16_at(sub, 6)?) / 2;
            let ends = sub.get(14..14 + 2 * count)?.as_chunks::<2>().0;
            let i = ends.partition_point(|end| u16::from_be_bytes(*end) < code);
            if i == count { return None; }
            let start = u16_at(sub, 16 + 2 * (count + i))?;
            let index = code.checked_sub(start)?;
            let delta = u16_at(sub, 16 + 2 * (2 * count + i))?;
            let at = 16 + 2 * (3 * count + i);
            let range = u16_at(sub, at)?;
            if range == 0 { code.wrapping_add(delta) } else {
                let base = u16_at(sub, at + usize::from(range) + 2 * usize::from(index))?;
                if base == 0 { return None; }
                base.wrapping_add(delta)
            }
        }
        12 => {
            let count = u32_at(sub, 12)? as usize;
            let groups = sub.get(16..)?.get(..count.checked_mul(12)?)?.as_chunks::<12>().0;
            let code = u32::from(code);
            let i = groups.partition_point(|g| u32::from_be_bytes([g[4], g[5], g[6], g[7]]) < code);
            let group = groups.get(i)?;
            let index = code.checked_sub(u32_at(group, 0)?)?;
            u16::try_from(u32_at(group, 8)?.checked_add(index)?).ok()?
        }
        _ => return None,
    };
    (id != 0).then_some(id)
}

pub(crate) fn face_unit_metrics(sfnt: &[u8]) -> Option<FaceUnitMetrics> {
    let font = if sfnt.starts_with(b"ttcf") {
        if u32_at(sfnt, 8)? == 0 { return None; }
        sfnt.get(u32_at(sfnt, 12)? as usize..)?
    } else { sfnt };
    if !matches!(font.get(..4)?, b"\x00\x01\x00\x00" | b"OTTO" | b"true") { return None; }
    let count = usize::from(u16_at(font, 4)?);
    let directory = font.get(12..)?.get(..count * 16)?;
    let (mut head, mut os2, mut cmap) = (None, None, None);
    let (mut hhea, mut hmtx, mut vhea, mut vmtx) = (None, None, None, None);
    for rec in directory.chunks_exact(16) {
        let start = u32_at(rec, 8)? as usize;
        let table = Some(sfnt.get(start..)?.get(..u32_at(rec, 12)? as usize)?);
        match &rec[..4] {
            b"head" => head = table,
            b"OS/2" => os2 = table,
            b"cmap" => cmap = table,
            b"hhea" => hhea = table,
            b"hmtx" => hmtx = table,
            b"vhea" => vhea = table,
            b"vmtx" => vmtx = table,
            _ => {}
        }
    }
    let upem = u16_at(head?, 18)?;
    if upem == 0 { return None; }
    let fraction = |n: u16| f32::from(n) / f32::from(upem);
    let height = |at| {
        let os2 = os2?;
        if u16_at(os2, 0)? < 2 { return None; }
        let value = u16_at(os2, at)?;
        (value as i16 > 0).then(|| fraction(value))
    };
    let sub = cmap.and_then(cmap_subtable);
    let zero = sub.and_then(|s| glyph(s, 0x30));
    let water = sub.and_then(|s| glyph(s, 0x6c34));
    let advance = |hea: Option<&[u8]>, mtx: Option<&[u8]>, glyph: Option<u16>| {
        let last = u16_at(hea?, 34)?.checked_sub(1)?;
        u16_at(mtx?, 4 * usize::from(glyph?.min(last))).map(fraction)
    };
    Some(FaceUnitMetrics {
        x_height: height(86), cap_height: height(88),
        zero_h: advance(hhea, hmtx, zero), zero_v: advance(vhea, vmtx, zero),
        water_h: advance(hhea, hmtx, water), water_v: advance(vhea, vmtx, water),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    pub(crate) fn test_font() -> Vec<u8> {
        let mut head = vec![0; 54];
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        let mut os2 = vec![0; 96];
        os2[..2].copy_from_slice(&2u16.to_be_bytes());
        os2[86..90].copy_from_slice(&words(&[125, 700]));
        // Three segments: '0' by idDelta, water by idRangeOffset, and the sentinel.
        let cmap = words(&[0, 1, 3, 1, 0, 12, 4, 42, 0, 6, 4, 1, 2,
            0x30, 0x6c34, 0xffff, 0, 0x30, 0x6c34, 0xffff,
            1u16.wrapping_sub(0x30), 0, 1, 0, 4, 0, 2]);
        let mut hhea = vec![0; 36];
        hhea[34..].copy_from_slice(&3u16.to_be_bytes());
        let mut vhea = vec![0; 36];
        vhea[34..].copy_from_slice(&1u16.to_be_bytes());
        let tables = [(b"head", head), (b"OS/2", os2), (b"cmap", cmap),
            (b"hhea", hhea), (b"hmtx", words(&[1000, 0, 0, 0, 500, 0])),
            (b"vhea", vhea), (b"vmtx", words(&[250, 0, 0, 0]))];
        let mut sfnt = vec![0; 12 + tables.len() * 16];
        sfnt[..4].copy_from_slice(&65536u32.to_be_bytes());
        sfnt[4..6].copy_from_slice(&(tables.len() as u16).to_be_bytes());
        for (i, (tag, data)) in tables.iter().enumerate() {
            sfnt.resize(sfnt.len().next_multiple_of(4), 0);
            let start = sfnt.len() as u32;
            let rec = &mut sfnt[12 + i * 16..][..16];
            rec[..4].copy_from_slice(*tag);
            rec[8..12].copy_from_slice(&start.to_be_bytes());
            rec[12..].copy_from_slice(&(data.len() as u32).to_be_bytes());
            sfnt.extend_from_slice(data);
        }
        sfnt
    }

    #[test]
    fn face_metrics_read_os2_cmap_hmtx_vmtx() {
        let mut font = test_font();
        let metrics = face_unit_metrics(&font).unwrap();
        assert_eq!((metrics.x_height, metrics.cap_height), (Some(0.125), Some(0.7)));
        assert_eq!((metrics.zero_h, metrics.water_h), (Some(0.), Some(0.5)));
        assert_eq!((metrics.zero_v, metrics.water_v), (Some(0.25), Some(0.25)));

        // Collection directories use offsets from the start of the entire file.
        for rec in font[12..12 + 7 * 16].chunks_exact_mut(16) {
            let offset = u32_at(rec, 8).unwrap() + 16;
            rec[8..12].copy_from_slice(&offset.to_be_bytes());
        }
        let mut ttc = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x10".to_vec();
        ttc.extend(font);
        assert_eq!(face_unit_metrics(&ttc), Some(metrics));

        // A 3/10 format 12 record takes precedence over the BMP record.
        let mut cmap = words(&[0, 2, 3, 1, 0, 20, 3, 10, 0, 62]);
        cmap.extend(words(&[4, 42]));
        cmap.resize(62, 0);
        cmap.extend(words(&[12, 0, 0, 28, 0, 0, 0, 1, 0, 0x30, 0, 0x32, 0, 4]));
        let sub = cmap_subtable(&cmap).unwrap();
        assert_eq!((glyph(sub, 0x31), glyph(sub, 0x6c34)), (Some(5), None));
    }

    #[test]
    fn face_metrics_reject_truncated_and_missing_glyphs() {
        let mut font = test_font();
        for end in 0..font.len() {
            assert_eq!(face_unit_metrics(&font[..end]), None, "truncated at {end}");
        }
        for i in 0..7 {
            let at = 12 + i * 16;
            let start = u32_at(&font, at + 8).unwrap() as usize;
            match &font[at..at + 4] {
                b"OS/2" => font[start..start + 2].copy_from_slice(&1u16.to_be_bytes()),
                b"cmap" => font[start + 52..start + 54].fill(0),
                b"vhea" => font[at..at + 4].copy_from_slice(b"xxxx"),
                _ => {}
            }
        }
        let m = face_unit_metrics(&font).unwrap();
        assert_eq!((m.x_height, m.cap_height, m.water_h, m.zero_v), (None, None, None, None));
        assert_eq!(m.zero_h, Some(0.));
    }
}
