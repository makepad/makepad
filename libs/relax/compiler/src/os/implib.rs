//! Reads Windows COFF import archives: both MSVC short import members (`\0\0\xff\xff`) and
//! GNU `dlltool` long COFF object import members (`.idata$2`..`.idata$7`, as shipped by
//! `winapi-x86_64-pc-windows-gnu` and `windows_x86_64_gnu`). An import library can point to
//! several DLLs, so the runtime needs the DLL and export recorded for each symbol.

use std::collections::HashMap;

/// How the DLL exports one import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Export {
    Name(String),
    Ordinal(u16),
}

/// A short import member records the linker's symbol, its DLL and the DLL's export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Import {
    pub symbol: String,
    pub dll: String,
    pub export: Export,
    pub data: bool,
}

fn slice(bytes: &[u8], start: usize, len: usize) -> Option<&[u8]> {
    bytes.get(start..start.checked_add(len)?)
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let word = slice(bytes, offset, 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(word))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let word = slice(bytes, offset, 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(word))
}

fn field(header: &[u8], offset: usize, width: usize) -> Option<&str> {
    let text = std::str::from_utf8(slice(header, offset, width)?).ok()?;
    Some(text.trim_end_matches(' '))
}

fn import_name<'a>(names: &mut impl Iterator<Item = &'a [u8]>) -> Option<&'a str> {
    let name = names.next()?.strip_suffix(b"\0")?;
    if name.is_empty() {
        return None;
    }
    std::str::from_utf8(name).ok()
}

fn read_import(member: &[u8]) -> Option<Import> {
    let (header, payload) = member.split_at_checked(20)?;
    let size = usize::try_from(u32_at(header, 12)?).ok()?;
    let flags = u16_at(header, 18)?;
    let kind = flags & 3;
    if kind == 3 {
        return None;
    }
    let mut names = slice(payload, 0, size)?.split_inclusive(|&b| b == 0);
    let symbol = import_name(&mut names)?;
    let dll = import_name(&mut names)?;
    let name_type = (flags >> 2) & 7;
    let export = match name_type {
        0 => Export::Ordinal(u16_at(header, 16)?),
        1 => Export::Name(symbol.to_owned()),
        2 | 3 => {
            let name = symbol.strip_prefix(['?', '@', '_']).unwrap_or(symbol);
            let name = if name_type == 3 {
                name.split('@').next()?
            } else {
                name
            };
            Export::Name(name.to_owned())
        }
        4 => Export::Name(import_name(&mut names)?.to_owned()),
        _ => return None,
    };
    Some(Import {
        symbol: symbol.to_owned(),
        dll: dll.to_owned(),
        export,
        data: kind == 1,
    })
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let word = slice(bytes, offset, 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(word))
}

fn c_str(bytes: &[u8]) -> Option<&str> {
    let end = bytes.iter().position(|&b| b == 0)?;
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&bytes[..end]).ok()
}

fn coff_sym_name<'a>(member: &'a [u8], entry: &'a [u8], str_off: usize) -> Option<&'a str> {
    if u32_at(entry, 0)? == 0 {
        let off = usize::try_from(u32_at(entry, 4)?).ok()?;
        let start = str_off.checked_add(off)?;
        c_str(member.get(start..)?)
    } else {
        let raw = &entry[..8];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(8);
        if end == 0 {
            return None;
        }
        std::str::from_utf8(&raw[..end]).ok()
    }
}

enum CoffMember {
    DllName { iname: String, dll: String },
    Head { head: String, iname: String },
    Stub { head: String, symbol: String, export: Export, data: bool },
}

/// Parses one GNU `dlltool` COFF object import member (head, DLL-name tail, or import stub).
/// Ordinary COFF object members without `.idata$` import sections return `None`.
fn read_coff_import_member(member: &[u8]) -> Option<CoffMember> {
    const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
    const IMAGE_SYM_CLASS_EXTERNAL: u8 = 2;

    if member.len() < 20 {
        return None;
    }
    let machine = u16_at(member, 0)?;
    if !matches!(machine, IMAGE_FILE_MACHINE_AMD64 | IMAGE_FILE_MACHINE_ARM64 | IMAGE_FILE_MACHINE_I386) {
        return None;
    }
    let nsec = u16_at(member, 2)? as usize;
    let sym_off = usize::try_from(u32_at(member, 8)?).ok()?;
    let nsym = usize::try_from(u32_at(member, 12)?).ok()?;
    let opt_sz = u16_at(member, 16)? as usize;
    if opt_sz != 0 || nsec == 0 || sym_off == 0 || nsym == 0 {
        return None;
    }
    let str_off = sym_off.checked_add(nsym.checked_mul(18)?)?;
    if str_off > member.len() {
        return None;
    }

    let mut text_sec: Option<i16> = None;
    let mut idata2_sec: Option<i16> = None;
    let mut idata4_data: Option<&[u8]> = None;
    let mut idata5_sec: Option<i16> = None;
    let mut idata5_data: Option<&[u8]> = None;
    let mut idata6_data: Option<&[u8]> = None;
    let mut idata7_sec: Option<i16> = None;
    let mut idata7_data: Option<&[u8]> = None;

    for i in 0..nsec {
        let sh = slice(member, 20usize.checked_add(i.checked_mul(40)?)?, 40)?;
        let raw_name = &sh[..8];
        let name_end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
        let sname = &raw_name[..name_end];
        let raw_sz = usize::try_from(u32_at(sh, 16)?).ok()?;
        let raw_ptr = usize::try_from(u32_at(sh, 20)?).ok()?;
        let data = if raw_sz > 0 && raw_ptr > 0 { slice(member, raw_ptr, raw_sz) } else { None };
        let sec_num = i16::try_from(i + 1).ok()?;
        match sname {
            b".text" => text_sec = Some(sec_num),
            b".idata$2" => idata2_sec = Some(sec_num),
            b".idata$4" => idata4_data = data,
            b".idata$5" => {
                idata5_sec = Some(sec_num);
                idata5_data = data;
            }
            b".idata$6" => idata6_data = data,
            b".idata$7" => {
                idata7_sec = Some(sec_num);
                idata7_data = data;
            }
            _ => {}
        }
    }
    if idata2_sec.is_none() && idata5_sec.is_none() && idata7_sec.is_none() {
        return None;
    }

    let mut undef_sym: Option<&str> = None;
    let mut idata2_sym: Option<&str> = None;
    let mut idata7_sym: Option<&str> = None;
    let mut text_sym: Option<&str> = None;
    let mut imp_sym: Option<&str> = None;

    let mut idx = 0usize;
    while idx < nsym {
        let entry = slice(member, sym_off.checked_add(idx.checked_mul(18)?)?, 18)?;
        let sec = u16_at(entry, 12)? as i16;
        let cls = entry[16];
        let aux = entry[17] as usize;
        idx = idx.checked_add(1)?.checked_add(aux)?;
        if cls != IMAGE_SYM_CLASS_EXTERNAL {
            continue;
        }
        let Some(name) = coff_sym_name(member, entry, str_off) else { continue };
        if sec == 0 && undef_sym.is_none() {
            undef_sym = Some(name);
        } else if Some(sec) == idata2_sec && idata2_sym.is_none() {
            idata2_sym = Some(name);
        } else if Some(sec) == idata7_sec && idata7_sym.is_none() {
            idata7_sym = Some(name);
        } else if Some(sec) == text_sec && text_sym.is_none() {
            text_sym = Some(name);
        } else if Some(sec) == idata5_sec && imp_sym.is_none() {
            if let Some(stripped) = name.strip_prefix("__imp_") {
                imp_sym = Some(stripped);
            }
        }
    }

    if idata2_sec.is_some() {
        return Some(CoffMember::Head {
            head: idata2_sym?.to_owned(),
            iname: undef_sym?.to_owned(),
        });
    }
    if idata7_sec.is_some() && idata6_data.is_none() && text_sym.is_none() && imp_sym.is_none() {
        let data = idata7_data?;
        if data.first().is_some_and(|&b| b != 0) {
            return Some(CoffMember::DllName {
                iname: idata7_sym?.to_owned(),
                dll: c_str(data)?.to_owned(),
            });
        }
    }
    if idata5_sec.is_some() {
        let head = undef_sym?.to_owned();
        let symbol = text_sym.or(imp_sym)?.to_owned();
        let data = text_sym.is_none();
        let export = if let Some(d6) = idata6_data.filter(|d| d.len() > 2) {
            Export::Name(c_str(&d6[2..])?.to_owned())
        } else if let Some(thunk) = idata5_data.or(idata4_data) {
            let ord = if machine == IMAGE_FILE_MACHINE_I386 {
                let v = u32_at(thunk, 0)?;
                ((v & 0x8000_0000) != 0).then_some((v & 0xffff) as u16)?
            } else {
                let v = u64_at(thunk, 0)?;
                ((v & 0x8000_0000_0000_0000) != 0).then_some((v & 0xffff) as u16)?
            };
            Export::Ordinal(ord)
        } else {
            return None;
        };
        return Some(CoffMember::Stub { head, symbol, export, data });
    }
    None
}

/// Reads the imports in archive order and counts malformed short import members.
/// Other members are skipped. A damaged archive returns the offset and reason.
pub(crate) fn parse(bytes: &[u8]) -> Result<(Vec<Import>, usize), String> {
    let mut remaining = bytes
        .strip_prefix(b"!<arch>\n")
        .ok_or("offset 0: invalid archive signature")?;
    let mut imports = Vec::new();
    let mut malformed = 0;
    let mut inames: HashMap<String, String> = HashMap::new();
    let mut heads: HashMap<String, String> = HashMap::new();
    let mut stubs: Vec<(String, String, Export, bool)> = Vec::new();
    while !remaining.is_empty() {
        let offset = bytes.len() - remaining.len();
        let (header, rest) = remaining
            .split_at_checked(60)
            .ok_or_else(|| format!("offset {offset}: truncated member header"))?;
        if slice(header, 58, 2) != Some(b"`\n") {
            return Err(format!("offset {offset}: invalid member header terminator"));
        }
        let size = field(header, 48, 10)
            .map(|s| s.trim_start_matches(' '))
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| format!("offset {offset}: invalid decimal member size"))?;
        let (member, tail) = usize::try_from(size)
            .ok()
            .and_then(|size| rest.split_at_checked(size))
            .ok_or_else(|| format!("offset {offset}: member data extends past end of archive"))?;
        if !matches!(field(header, 0, 16), Some("/" | "//")) {
            if member.starts_with(b"\0\0\xff\xff") {
                match read_import(member) {
                    Some(import) => imports.push(import),
                    None => malformed += 1,
                }
            } else if let Some(coff) = read_coff_import_member(member) {
                match coff {
                    CoffMember::DllName { iname, dll } => { inames.insert(iname, dll); }
                    CoffMember::Head { head, iname } => { heads.insert(head, iname); }
                    CoffMember::Stub { head, symbol, export, data } => stubs.push((head, symbol, export, data)),
                }
            }
        }
        // An odd last member may end at EOF without its alignment byte.
        remaining = tail.get(member.len() % 2..).unwrap_or(&[]);
    }
    for (head, symbol, export, data) in stubs {
        let dll = heads.get(&head).and_then(|iname| inames.get(iname)).or_else(|| inames.get(&head));
        if let Some(dll) = dll {
            imports.push(Import { symbol, dll: dll.clone(), export, data });
        }
    }
    Ok((imports, malformed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, size: usize) -> Vec<u8> {
        format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n", 0, 0, 0, 0).into_bytes()
    }

    fn member(name: &str, data: &[u8]) -> Vec<u8> {
        let mut bytes = header(name, data.len());
        bytes.extend_from_slice(data);
        if data.len() % 2 == 1 {
            bytes.push(b'\n');
        }
        bytes
    }

    fn short_import(
        symbol: &str,
        dll: &str,
        ordinal_or_hint: u16,
        kind: u16,
        name_type: u16,
        export_as: Option<&str>,
    ) -> Vec<u8> {
        let mut names = Vec::new();
        for name in [Some(symbol), Some(dll), export_as].into_iter().flatten() {
            names.extend_from_slice(name.as_bytes());
            names.push(0);
        }
        let mut bytes = vec![0, 0, 0xff, 0xff];
        bytes.extend(0u16.to_le_bytes()); // version
        bytes.extend(0x8664u16.to_le_bytes()); // machine
        bytes.extend(0u32.to_le_bytes()); // timestamp
        bytes.extend((names.len() as u32).to_le_bytes());
        bytes.extend(ordinal_or_hint.to_le_bytes());
        bytes.extend((kind | (name_type << 2)).to_le_bytes());
        bytes.extend(names);
        bytes
    }

    fn named(name: &str) -> Export {
        Export::Name(name.to_owned())
    }

    fn import(symbol: &str, dll: &str, export: Export, data: bool) -> Import {
        Import {
            symbol: symbol.to_owned(),
            dll: dll.to_owned(),
            export,
            data,
        }
    }

    #[test]
    fn reads_imports_in_archive_order() {
        let mut bytes = b"!<arch>\n".to_vec();
        bytes.extend(member("/", &short_import("hidden", "x.dll", 0, 0, 1, None)));
        bytes.extend(member("//", b"\0\0\xff\xff"));
        bytes.extend(member("object/", b"obj"));

        let cases = [
            (import("f", "a.dll", named("f"), false), 0, 1, None),
            (import("_f", "b.dll", named("f"), false), 0, 2, None),
            (import("?_f", "b.dll", named("_f"), false), 0, 2, None),
            (import("_g@8", "a.dll", named("g"), false), 0, 3, None),
            (import("@h@8@4", "b.dll", named("h"), false), 0, 3, None),
            (import("ord", "a.dll", Export::Ordinal(0x1234), false), 0, 0, None),
            (import("alias", "a.dll", named("actual"), false), 0, 4, Some("actual")),
            (import("var", "b.dll", named("var"), true), 1, 1, None),
            (import("c", "a.dll", named("c"), false), 2, 1, None),
        ];
        let mut expected = Vec::new();
        for (want, kind, name_type, export_as) in cases {
            let data = short_import(&want.symbol, &want.dll, 0x1234, kind, name_type, export_as);
            bytes.extend(member("/0", &data));
            expected.push(want);
        }
        assert_eq!(
            parse(&bytes),
            Ok((expected, 0)),
            "imports, DLLs, exports and data flags in member order"
        );
    }

    #[test]
    fn truncations_end_only_at_member_boundaries() {
        let mut bytes = b"!<arch>\n".to_vec();
        let empty = bytes.len();
        bytes.extend(member("object/", b"obj"));
        let first = bytes.len();
        bytes.extend(member("f/", &short_import("f", "xy", 0, 0, 1, None)));
        let full = bytes.len();
        // Both members are odd-sized, so EOF can fall on either side of each pad.
        let complete = [empty, first - 1, first, full - 1, full];
        for n in 0..=full {
            let result = parse(&bytes[..n]);
            assert_eq!(
                result.is_ok(),
                complete.contains(&n),
                "archive completeness at length {n}: {result:?}"
            );
        }
    }

    #[test]
    fn counts_malformed_imports_and_continues() {
        let before = short_import("first", "x.dll", 0, 0, 1, None);
        let after = short_import("last", "y.dll", 0, 0, 1, None);
        let mut oversized = before.clone();
        oversized[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut missing_nul = before.clone();
        *missing_nul.last_mut().expect("fixture ends with DLL terminator") = b'x';
        missing_nul.push(0); // Outside SizeOfData, still inside the member.
        let mut invalid_utf8 = before.clone();
        invalid_utf8[20] = 0xff;

        let malformed = [
            b"\0\0\xff\xff".to_vec(),
            oversized,
            missing_nul,
            invalid_utf8,
            short_import("", "x.dll", 0, 0, 1, None),
            short_import("f", "", 0, 0, 1, None),
            short_import("f", "x.dll", 0, 0, 4, None),
            short_import("f", "x.dll", 0, 0, 4, Some("")),
            short_import("f", "x.dll", 0, 3, 1, None),
            short_import("f", "x.dll", 0, 0, 5, None),
        ];
        let count = malformed.len();
        let mut bytes = b"!<arch>\n".to_vec();
        bytes.extend(member("first/", &before));
        for bad in malformed {
            bytes.extend(member("bad/", &bad));
        }
        bytes.extend(member("last/", &after));
        let expected = vec![
            import("first", "x.dll", named("first"), false),
            import("last", "y.dll", named("last"), false),
        ];
        assert_eq!(
            parse(&bytes),
            Ok((expected, count)),
            "count each malformed import and preserve the good imports on either side"
        );
    }

    #[test]
    fn reports_offset_and_reason_for_archive_damage() {
        let error = parse(b"!<wrong>").expect_err("reject a wrong archive signature");
        assert!(
            error.contains("offset 0") && error.contains("signature"),
            "locate and identify the bad signature: {error}"
        );

        let mut prefix = b"!<arch>\n".to_vec();
        prefix.extend(member("object/", b"obj"));
        let offset = prefix.len();
        let mut bad_size = header("bad/", 0);
        bad_size[48] = b'x';
        let mut bad_end = header("bad/", 0);
        bad_end[58] = b'!';
        for (bad, reason) in [
            (bad_size, "decimal member size"),
            (bad_end, "header terminator"),
            (header("bad/", 1), "member data"),
            (vec![b'x'], "truncated member header"),
        ] {
            let mut bytes = prefix.clone();
            bytes.extend(bad);
            let error = parse(&bytes).expect_err(reason);
            assert!(
                error.contains(&format!("offset {offset}")) && error.contains(reason),
                "locate and identify {reason}: {error}"
            );
        }
    }

    fn coff_obj(sections: &[(&str, &[u8])], symbols: &[(&str, i16, u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut strtab = vec![0u8; 4];
        let mut data_off = 20 + sections.len() * 40;
        let mut raw_ptrs = Vec::with_capacity(sections.len());
        for (_, data) in sections {
            if data.is_empty() {
                raw_ptrs.push(0u32);
            } else {
                raw_ptrs.push(data_off as u32);
                data_off += data.len();
            }
        }
        let sym_off = data_off;
        out.extend_from_slice(&0x8664u16.to_le_bytes()); // AMD64
        out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(sym_off as u32).to_le_bytes());
        out.extend_from_slice(&(symbols.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for ((name, data), ptr) in sections.iter().zip(raw_ptrs) {
            let mut sh = [0u8; 40];
            let nb = name.as_bytes();
            sh[..nb.len().min(8)].copy_from_slice(&nb[..nb.len().min(8)]);
            sh[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
            sh[20..24].copy_from_slice(&ptr.to_le_bytes());
            out.extend_from_slice(&sh);
        }
        for (_, data) in sections {
            out.extend_from_slice(data);
        }
        for &(name, sec, cls) in symbols {
            let mut sym = [0u8; 18];
            let nb = name.as_bytes();
            if nb.len() <= 8 {
                sym[..nb.len()].copy_from_slice(nb);
            } else {
                let off = strtab.len() as u32;
                strtab.extend_from_slice(nb);
                strtab.push(0);
                sym[4..8].copy_from_slice(&off.to_le_bytes());
            }
            sym[12..14].copy_from_slice(&(sec as u16).to_le_bytes());
            sym[16] = cls;
            out.extend_from_slice(&sym);
        }
        let str_len = strtab.len() as u32;
        strtab[..4].copy_from_slice(&str_len.to_le_bytes());
        out.extend_from_slice(&strtab);
        out
    }

    #[test]
    fn parses_gnu_dlltool_coff_import_members_in_either_order() {
        // Stub-before-head order (windows_x86_64_gnu) and head-before-stub order (winapi-x86_64-pc-windows-gnu),
        // covering named code exports, ordinal exports, and data-only (__imp_) imports.
        let stub_named = coff_obj(
            &[(".text", &[0xff, 0x25, 0, 0, 0, 0, 0x90, 0x90]), (".idata$5", &[0; 8]), (".idata$6", b"\x01\x00SHGetKnownFolderPath\0")],
            &[("SHGetKnownFolderPath", 1, 2), ("__imp_SHGetKnownFolderPath", 2, 2), ("_head_shell32", 0, 2)],
        );
        let stub_ordinal = coff_obj(
            &[(".text", &[0xff, 0x25, 0, 0, 0, 0, 0x90, 0x90]), (".idata$5", &(0x8000_0000_0000_0042u64).to_le_bytes())],
            &[("OrdFn", 1, 2), ("__imp_OrdFn", 2, 2), ("_head_shell32", 0, 2)],
        );
        let head_shell = coff_obj(
            &[(".idata$2", &[0; 20])],
            &[("_head_shell32", 1, 2), ("__shell32_iname", 0, 2)],
        );
        let tail_shell = coff_obj(
            &[(".idata$7", b"SHELL32.dll\0")],
            &[("__shell32_iname", 1, 2)],
        );
        let tail_ole = coff_obj(
            &[(".idata$7", b"ole32.dll\0")],
            &[("__ole32_iname", 1, 2)],
        );
        let head_ole = coff_obj(
            &[(".idata$2", &[0; 20])],
            &[("_head_ole32", 1, 2), ("__ole32_iname", 0, 2)],
        );
        let stub_data = coff_obj(
            &[(".idata$5", &[0; 8]), (".idata$6", b"\x00\x00GlobalSym\0")],
            &[("__imp_GlobalSym", 1, 2), ("_head_ole32", 0, 2)],
        );
        let mut bytes = b"!<arch>\n".to_vec();
        for (name, obj) in [
            ("s1.o/", stub_named),
            ("s2.o/", stub_ordinal),
            ("h1.o/", head_shell),
            ("t1.o/", tail_shell),
            ("t2.o/", tail_ole),
            ("h2.o/", head_ole),
            ("d1.o/", stub_data),
        ] {
            bytes.extend(member(name, &obj));
        }
        assert_eq!(
            parse(&bytes),
            Ok((
                vec![
                    import("SHGetKnownFolderPath", "SHELL32.dll", named("SHGetKnownFolderPath"), false),
                    import("OrdFn", "SHELL32.dll", Export::Ordinal(0x42), false),
                    import("GlobalSym", "ole32.dll", named("GlobalSym"), true),
                ],
                0
            ))
        );
    }
}
