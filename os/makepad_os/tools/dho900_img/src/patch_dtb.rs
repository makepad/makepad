//! Rewrite a single property in an FDT. Keep unrelated structure tokens, property name
//! offsets, reservation entries and the boot CPU ID byte-for-byte.
use crate::Result;
use makepad_os_core::dtb::DtbView;
use std::ops::Range;

fn word(input: &[u8], at: usize) -> Result<usize> {
    let bytes = input.get(at..at + 4).ok_or("truncated FDT word")?;
    Ok(u32::from_be_bytes(bytes.try_into().unwrap()) as usize)
}

fn field(n: usize) -> Result<[u8; 4]> {
    Ok(u32::try_from(n).map_err(|_| "FDT exceeds 4 GiB")?.to_be_bytes())
}

fn cstr(input: &[u8], at: usize) -> Result<&[u8]> {
    let bytes = input.get(at..).ok_or("FDT string outside block")?;
    Ok(&bytes[..bytes.iter().position(|&b| b == 0).ok_or("unterminated FDT string")?])
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

pub fn patch(input: &[u8], args: &str, append: bool) -> Result<Vec<u8>> {
    if args.contains('\0') {
        return Err("bootargs contains a NUL".into());
    }
    let size = word(input, 4)?;
    let input = input.get(..size).ok_or("truncated FDT")?;
    let st = word(input, 8)?;
    let strings = word(input, 12)?;
    let reserve = word(input, 16)?;
    let version = word(input, 20)?;
    let struct_len = match version {
        16 => strings.checked_sub(st).ok_or("invalid v16 block order")?,
        17 => word(input, 36)?,
        _ => return Err("expected FDT version 16 or 17".into()),
    };
    let header_len = if version == 16 { 36 } else { 40 };
    if word(input, 0)? != 0xd00dfeed
        || word(input, 24)? > 17
        || [st, strings, reserve].iter().any(|&v| v < header_len)
        || st % 4 != 0
        || reserve % 8 != 0
    {
        return Err("invalid FDT header".into());
    }
    let str_range = strings..strings.checked_add(word(input, 32)?).ok_or("invalid strings size")?;
    let st_range = st..st.checked_add(struct_len).ok_or("invalid structure size")?;
    let structure = input.get(st_range.clone()).ok_or("truncated structure")?;
    let mut names = input.get(str_range.clone()).ok_or("truncated strings")?.to_vec();
    let mut end = reserve;
    loop {
        let pair = input.get(end..end + 16).ok_or("unterminated memory reservations")?;
        end += 16;
        if pair == [0; 16] {
            break;
        }
    }
    let overlaps = |a: Range<usize>, b: Range<usize>| a.start < b.end && b.start < a.end;
    if overlaps(reserve..end, st_range.clone()) || overlaps(reserve..end, str_range.clone()) || overlaps(str_range, st_range) {
        return Err("overlapping FDT blocks".into());
    }

    let (mut depth, mut at) = (0usize, 0usize);
    let mut in_chosen = false;
    let mut chosen_start = None;
    let mut root_end = None;
    let mut existing = None;
    let mut text = String::new();
    loop {
        let start = at;
        let token = word(structure, at)?;
        at += 4;
        match token {
            1 => {
                let name = cstr(structure, at)?;
                at = (at + name.len() + 1).next_multiple_of(4);
                if depth == 0 && (root_end.is_some() || !name.is_empty()) {
                    return Err("invalid root node".into());
                }
                if depth == 1 && name == b"chosen" {
                    if chosen_start.replace(at).is_some() {
                        return Err("duplicate /chosen".into());
                    }
                    in_chosen = true;
                }
                depth += 1;
            }
            2 => {
                depth = depth.checked_sub(1).ok_or("unbalanced FDT nodes")?;
                if depth == 1 {
                    in_chosen = false;
                }
                if depth == 0 {
                    root_end = Some(start);
                }
            }
            3 => {
                let len = word(structure, at)?;
                let name = cstr(&names, word(structure, at + 4)?)?;
                at += 8;
                let data = structure.get(at..at + len).ok_or("truncated property")?;
                at = (at + len).next_multiple_of(4);
                if depth == 2 && in_chosen && name == b"bootargs" {
                    if existing.replace(start..at).is_some() {
                        return Err("duplicate /chosen/bootargs".into());
                    }
                    if append {
                        let old = data.strip_suffix(&[0]).ok_or("bootargs lacks NUL terminator")?;
                        if old.contains(&0) {
                            return Err("bootargs contains embedded NUL".into());
                        }
                        text.push_str(std::str::from_utf8(old).map_err(|_| "invalid UTF-8 bootargs")?);
                    }
                }
            }
            4 => {}
            9 if depth == 0 && root_end.is_some() => break,
            _ => return Err("invalid FDT structure token".into()),
        }
    }
    if !text.is_empty() && !args.is_empty() && !text.ends_with(char::is_whitespace) && !args.starts_with(char::is_whitespace) {
        text.push(' ');
    }
    text.push_str(args);
    let name = names.windows(b"bootargs\0".len()).position(|w| w == b"bootargs\0").unwrap_or_else(|| {
        let off = names.len();
        names.extend_from_slice(b"bootargs\0");
        off
    });
    let pos = chosen_start.unwrap_or(root_end.unwrap());
    let replace = existing.unwrap_or(pos..pos);
    let mut tree = structure[..replace.start].to_vec();
    if chosen_start.is_none() {
        tree.extend_from_slice(&1u32.to_be_bytes());
        tree.extend_from_slice(b"chosen\0");
        pad(&mut tree);
    }
    tree.extend_from_slice(&3u32.to_be_bytes());
    tree.extend_from_slice(&field(text.len() + 1)?);
    tree.extend_from_slice(&field(name)?);
    tree.extend_from_slice(text.as_bytes());
    tree.push(0);
    pad(&mut tree);
    if chosen_start.is_none() {
        tree.extend_from_slice(&2u32.to_be_bytes());
    }
    tree.extend_from_slice(&structure[replace.end..]);
    let mut out = input[..header_len].to_vec();
    out.resize(40, 0);
    out.extend_from_slice(&input[reserve..end]);
    let st = out.len();
    out.extend_from_slice(&tree);
    let strings = out.len();
    out.extend_from_slice(&names);
    for (off, value) in [(4, out.len()), (8, st), (12, strings), (16, 40), (20, 17), (32, names.len()), (36, tree.len())] {
        out[off..off + 4].copy_from_slice(&field(value)?);
    }
    let check = DtbView::parse(&out).map_err(|_| "edited FDT failed validation")?;
    if check.chosen_bootargs() != Some(&text) {
        return Err("edited bootargs failed readback".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chosen_roundtrip_preserves_sibling_property_and_reservation() {
        let mut b = Vec::new();
        // The sibling has a property also named bootargs. Only /chosen may change.
        for n in [0xd00dfeedu32, 159, 72, 144, 40, 17, 16, 7, 15, 72] {
            b.extend(n.to_be_bytes());
        }
        for n in [0x34000u64, 4096, 0, 0] {
            b.extend(n.to_be_bytes());
        }
        for n in [1u32, 0, 3, 6, 0] {
            b.extend(n.to_be_bytes());
        }
        b.extend(b"scope\0\0\0");
        b.extend(1u32.to_be_bytes());
        b.extend(b"sensor\0\0");
        for n in [3u32, 4, 6] {
            b.extend(n.to_be_bytes());
        }
        b.extend(b"abc\0");
        b.extend(2u32.to_be_bytes());
        for n in [4u32, 2, 9] {
            b.extend(n.to_be_bytes());
        }
        b.extend(b"model\0bootargs\0");
        for (args, append, expected) in [
            ("console=ttyS0", true, "console=ttyS0"),
            ("mkp_ip=192.0.2.3/24", true, "console=ttyS0 mkp_ip=192.0.2.3/24"),
            ("quiet", false, "quiet"),
            ("", false, ""),
        ] {
            b = patch(&b, args, append).unwrap();
            let view = DtbView::parse(&b).unwrap();
            assert_eq!(view.chosen_bootargs(), Some(expected));
            assert_eq!(view.top_level("sensor").unwrap().prop("bootargs").unwrap().value, b"abc\0");
            assert_eq!(view.root().unwrap().prop("model").unwrap().as_str(), Some("scope"));
            assert_eq!((view.reserved_regions().as_slice()[0].base, view.reserved_regions().as_slice()[0].size), (0x34000, 4096));
            assert_eq!(word(&b, 28).unwrap(), 7);
            assert_eq!(word(&b, 32).unwrap(), 15, "reuse the existing bootargs name");
        }
        let mut bad = b.clone();
        bad[16..20].copy_from_slice(&72u32.to_be_bytes());
        assert!(patch(&bad, "quiet", false).is_err());
    }
}
