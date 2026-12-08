//! Literal ACPI power packages. The scanner follows namespace declarations and skips executable
//! methods and opaque data. It never evaluates firmware code or reads a register.
#![forbid(unsafe_code)]

use crate::acpi::{checksum8, SDT_HEADER_LEN};
use core::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct S5SleepTypes {
    pub slp_typ_a: u8,
    pub slp_typ_b: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmlError {
    NotFound,
    MethodUnsupported,
    MalformedPackage,
    InvalidSleepType,
}

use AmlError::MalformedPackage;

/// The length includes its own encoding, but excludes the opcode.
fn package(bytes: &[u8], at: usize) -> Result<Range<usize>, AmlError> {
    let lead = *bytes.get(at).ok_or(MalformedPackage)?;
    let follow = usize::from(lead >> 6);
    let start = at + 1 + follow;
    let high = bytes.get(at + 1..start).ok_or(MalformedPackage)?;
    let mut len = usize::from(lead & 0x3F);
    if follow != 0 {
        if lead & 0x30 != 0 {
            return Err(MalformedPackage);
        }
        len &= 15;
        for (i, &b) in high.iter().enumerate() {
            len |= usize::from(b) << (4 + 8 * i);
        }
    }
    let end = at.checked_add(len).ok_or(MalformedPackage)?;
    bytes.get(start..end).ok_or(MalformedPackage)?;
    Ok(start..end)
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], AmlError> {
    let (head, tail) = bytes.split_at_checked(n).ok_or(MalformedPackage)?;
    *bytes = tail;
    Ok(head)
}

fn integer(bytes: &mut &[u8]) -> Result<u64, AmlError> {
    let size = match take(bytes, 1)?[0] {
        0 => return Ok(0),
        1 => return Ok(1),
        0xFF => return Ok(u64::MAX),
        0x0A => 1,
        0x0B => 2,
        0x0C => 4,
        0x0E => 8,
        _ => return Err(MalformedPackage),
    };
    let mut le = [0; 8];
    le[..size].copy_from_slice(take(bytes, size)?);
    Ok(u64::from_le_bytes(le))
}

struct Name<'a> {
    root: bool,
    parent: bool,
    segments: &'a [u8],
}

fn name_string<'a>(bytes: &mut &'a [u8]) -> Result<Name<'a>, AmlError> {
    let root = bytes.first() == Some(&0x5C);
    let parent = bytes.first() == Some(&0x5E);
    if root {
        take(bytes, 1)?;
    }
    if parent {
        while bytes.first() == Some(&0x5E) {
            take(bytes, 1)?;
        }
    }
    let count = match bytes.first() {
        Some(0) => {
            take(bytes, 1)?;
            0
        }
        Some(0x2E) => {
            take(bytes, 1)?;
            2
        }
        Some(0x2F) => {
            let count = usize::from(take(bytes, 2)?[1]);
            if count == 0 {
                return Err(MalformedPackage);
            }
            count
        }
        _ => 1,
    };
    let segments = take(bytes, count * 4)?;
    for segment in segments.chunks_exact(4) {
        if !(segment[0].is_ascii_uppercase() || segment[0] == b'_')
            || segment[1..].iter().any(|b| !(b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_'))
        {
            return Err(MalformedPackage);
        }
    }
    Ok(Name { root, parent, segments })
}

/// Scan once for the declaration, then walk only its enclosing scopes to validate every length
/// against its parent. With the target offset known, no return stack is needed for that walk.
fn scan<'a>(
    aml: &'a [u8],
    key: &[u8; 4],
    nested: bool,
    candidate: Option<usize>,
) -> Result<(usize, &'a [u8]), AmlError> {
    let mut at = 0;
    let mut end = aml.len();
    while at < end {
        let start = at;
        let mut op = u16::from(aml[at]);
        at += 1;
        if op == 0x5B {
            op = 0x5B00 | u16::from(*aml[..end].get(at).ok_or(MalformedPackage)?);
            at += 1;
        }
        let bytes = &aml[..end];
        match op {
            0x08 | 0x14 => {
                let body = if op == 0x14 { package(bytes, at)? } else { at..end };
                let mut terms = &bytes[body.clone()];
                let name = name_string(&mut terms)?;
                let matches = if key == b"_S5_" {
                    name.segments == key && !name.parent && (name.root || !nested)
                } else {
                    name.segments.ends_with(key)
                };
                if matches && candidate.is_none_or(|offset| offset == start) {
                    if op == 0x14 {
                        return Err(AmlError::MethodUnsupported);
                    }
                    if take(&mut terms, 1)?[0] != 0x12 {
                        return Err(MalformedPackage);
                    }
                    let data = package(terms, 0)?;
                    return Ok((start, &terms[data]));
                }
                at = if op == 0x14 { body.end } else { end - terms.len() };
            }
            // Scope, Device, Processor, PowerResource, ThermalZone. Processor and PowerResource
            // have fixed operands between the name and the child objects.
            0x10 | 0x5B82..=0x5B85 => {
                let body = package(bytes, at)?;
                let mut terms = &bytes[body.clone()];
                let name = name_string(&mut terms)?;
                let fixed = match op {
                    0x5B83 => 6,
                    0x5B84 => 3,
                    _ => 0,
                };
                take(&mut terms, fixed)?;
                let children = body.end - terms.len()..body.end;
                let descend = candidate
                    .map_or(nested || (op == 0x10 && name.root && name.segments.is_empty()), |offset| {
                        children.contains(&offset)
                    });
                if descend {
                    at = children.start;
                    if candidate.is_some() {
                        end = children.end;
                    }
                } else {
                    at = body.end;
                }
            }
            // Buffers, other packages, conditionals, loops and field lists are opaque.
            0x11..=0x13 | 0xA0..=0xA2 | 0x5B81 | 0x5B86 | 0x5B87 => at = package(bytes, at)?.end,
            0x0D => at += bytes[at..].iter().position(|&b| b == 0).ok_or(MalformedPackage)? + 1,
            0x0A..=0x0C | 0x0E => {
                let mut data = &bytes[start..];
                integer(&mut data)?;
                at = end - data.len();
            }
            // Alias, External, Mutex, Event and OperationRegion have name/fixed operands.
            0x06 | 0x15 | 0x5B01 | 0x5B02 | 0x5B80 => {
                let mut data = &bytes[at..];
                name_string(&mut data)?;
                match op {
                    0x06 => {
                        name_string(&mut data)?;
                    }
                    0x15 => {
                        take(&mut data, 2)?;
                    }
                    0x5B01 | 0x5B80 => {
                        take(&mut data, 1)?;
                    }
                    _ => {}
                }
                at = end - data.len();
            }
            _ => {}
        }
    }
    Err(AmlError::NotFound)
}

fn literal_package<'a>(aml: &'a [u8], key: &[u8; 4]) -> Result<&'a [u8], AmlError> {
    // Relative _S5_ names belong to the root namespace. An explicitly rooted declaration
    // can also occur inside a device. _CPC belongs to a processor's namespace.
    let mut nested = key == b"_CPC";
    let at = match scan(aml, key, nested, None) {
        Err(AmlError::NotFound) if !nested => {
            nested = true;
            scan(aml, key, nested, None)?.0
        }
        result => result?.0,
    };
    Ok(scan(aml, key, nested, Some(at))?.1)
}

fn sdt_body(bytes: &[u8]) -> Result<&[u8], AmlError> {
    let hdr = bytes.get(..SDT_HEADER_LEN).ok_or(MalformedPackage)?;
    if !matches!(&hdr[..4], b"DSDT" | b"SSDT") {
        return Err(AmlError::NotFound);
    }
    let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let table = bytes.get(..len).ok_or(MalformedPackage)?;
    if checksum8(table) != 0 {
        return Err(MalformedPackage);
    }
    table.get(SDT_HEADER_LEN..).ok_or(MalformedPackage)
}

pub fn eval_s5_package(aml: &[u8]) -> Result<S5SleepTypes, AmlError> {
    let mut data = literal_package(aml, b"_S5_")?;
    let count = take(&mut data, 1)?[0];
    if count == 0 {
        return Err(MalformedPackage);
    }
    let a = integer(&mut data)?;
    let b = if count == 1 { a } else { integer(&mut data)? };
    if a > 7 || b > 7 {
        return Err(AmlError::InvalidSleepType);
    }
    Ok(S5SleepTypes { slp_typ_a: a as u8, slp_typ_b: b as u8 })
}

pub fn eval_s5_from_sdt(sdt: &[u8]) -> Result<S5SleepTypes, AmlError> {
    eval_s5_package(sdt_body(sdt)?)
}

/// A CPPC integer or the Generic Register Descriptor in a ResourceTemplate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpcValue<'a> {
    /// Revision 4's list of resource-priority descriptor packages, in their original AML encoding.
    ResourcePriorities(&'a [u8]),
    Integer(u64),
    Register {
        space: u8,
        bit_width: u8,
        bit_offset: u8,
        access_size: u8,
        address: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpcPackage<'a> {
    pub revision: u8,
    // ACPI 6.6, table 8.23. The four revisions end at entries 17, 21, 23 and 25.
    count: u8,
    values: [CpcValue<'a>; 25],
}

impl<'a> CpcPackage<'a> {
    /// In ACPI order, starting with NumEntries and Revision.
    pub fn entries(&self) -> &[CpcValue<'a>] {
        &self.values[..usize::from(self.count)]
    }

    /// True if the four ACPI performance bounds can be checked before enabling the hardware.
    /// A register-backed bound needs a separate hardware-specific read.
    pub fn has_valid_literal_range(&self) -> bool {
        let [CpcValue::Integer(high), CpcValue::Integer(nom), CpcValue::Integer(efficient), CpcValue::Integer(low)] =
            self.values[2..6]
        else {
            return false;
        };
        high <= u64::from(u32::MAX) && high >= nom && nom >= efficient && efficient >= low && low != 0
    }
}

fn cpc_value<'a>(data: &mut &'a [u8]) -> Result<CpcValue<'a>, AmlError> {
    if data.first() != Some(&0x11) {
        return integer(data).map(CpcValue::Integer);
    }
    let range = package(data, 1)?;
    let mut buffer = &data[range.clone()];
    *data = &data[range.end..];
    // One large Generic Register descriptor (tag 0x82, payload 12), then EndTag.
    if integer(&mut buffer)? != 17 || buffer.len() != 17 || buffer[..3] != [0x82, 12, 0] || buffer[15] != 0x79 {
        return Err(MalformedPackage);
    }
    if buffer[16] != 0 && checksum8(buffer) != 0 {
        return Err(MalformedPackage);
    }
    Ok(CpcValue::Register {
        space: buffer[3],
        bit_width: buffer[4],
        bit_offset: buffer[5],
        access_size: buffer[6],
        address: u64::from_le_bytes(buffer[7..15].try_into().unwrap()),
    })
}

fn subpackage<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], AmlError> {
    if take(data, 1)?[0] != 0x12 {
        return Err(MalformedPackage);
    }
    let body = package(data, 0)?;
    let package = &data[body.clone()];
    *data = &data[body.end..];
    Ok(package)
}

fn priorities<'a>(data: &mut &'a [u8]) -> Result<CpcValue<'a>, AmlError> {
    let list = subpackage(data)?;
    let mut descriptors = list;
    for _ in 0..take(&mut descriptors, 1)?[0] {
        let mut descriptor = subpackage(&mut descriptors)?;
        if take(&mut descriptor, 1)?[0] != 5 {
            return Err(MalformedPackage);
        }
        let mut resources = subpackage(&mut descriptor)?;
        for _ in 0..take(&mut resources, 1)?[0] {
            integer(&mut resources)?;
        }
        for _ in 0..4 {
            cpc_value(&mut descriptor)?;
        }
        if !resources.is_empty() || !descriptor.is_empty() {
            return Err(MalformedPackage);
        }
    }
    if !descriptors.is_empty() {
        return Err(MalformedPackage);
    }
    Ok(CpcValue::ResourcePriorities(list))
}

/// Reads the first literal _CPC in a processor scope or definition block. A method needs an
/// interpreter. Register descriptors are returned as data for the caller to validate.
pub fn eval_cpc_package(aml: &[u8]) -> Result<CpcPackage<'_>, AmlError> {
    let mut data = literal_package(aml, b"_CPC")?;
    let count = take(&mut data, 1)?[0];
    if integer(&mut data)? != u64::from(count) {
        return Err(MalformedPackage);
    }
    let revision = integer(&mut data)?;
    if !matches!((revision, count), (1, 17) | (2, 21) | (3, 23) | (4, 25)) {
        return Err(MalformedPackage);
    }
    let mut values = [CpcValue::Integer(0); 25];
    values[0] = CpcValue::Integer(u64::from(count));
    values[1] = CpcValue::Integer(revision);
    for (i, value) in values[..usize::from(count)].iter_mut().enumerate().skip(2) {
        *value = if i == 24 { priorities(&mut data)? } else { cpc_value(&mut data)? };
    }
    if !data.is_empty() {
        return Err(MalformedPackage);
    }
    Ok(CpcPackage { revision: revision as u8, count, values })
}

pub fn eval_cpc_from_sdt(sdt: &[u8]) -> Result<CpcPackage<'_>, AmlError> {
    eval_cpc_package(sdt_body(sdt)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{vec, vec::Vec};

    fn sdt(body: &[u8], sig: &[u8; 4]) -> Vec<u8> {
        let mut table = vec![0; SDT_HEADER_LEN];
        table.extend_from_slice(body);
        let len = table.len() as u32;
        table[..4].copy_from_slice(sig);
        table[4..8].copy_from_slice(&len.to_le_bytes());
        table[9] = checksum8(&table).wrapping_neg();
        table
    }

    #[test]
    fn acpi_aml_s5_parses_qemu_ovmf_amd_am5_and_rejects_methods() {
        let name = b"\x08_S5_\x12";
        let result = |slp_typ_a, slp_typ_b| Ok(S5SleepTypes { slp_typ_a, slp_typ_b });
        let parse = |pkg: &[u8]| eval_s5_package(&[name.as_slice(), pkg].concat());
        let qemu = b"\x08\\_S5_\x12\x07\x04\x0A\x05\0\0\0";
        let mut table = sdt(qemu, b"DSDT");
        assert_eq!(eval_s5_from_sdt(&table), result(5, 0));
        table[9] ^= 1;
        assert_eq!(eval_s5_from_sdt(&table), Err(MalformedPackage));
        assert_eq!(parse(&[6, 4, 1, 0, 0, 0]), result(1, 0));
        assert_eq!(parse(&[4, 1, 0x0A, 7]), result(7, 7));
        assert_eq!(parse(&[0x4B, 0, 2, 0x0B, 6, 0, 0x0C, 3, 0, 0, 0]), result(6, 3));
        assert_eq!(parse(&[0x40, 1, 7, 0x0B, 6, 0, 0x0C, 3, 0, 0, 0, 0, 0, 0, 0, 0]), result(6, 3));
        assert_eq!(parse(&[0x84, 0, 0, 1]), Err(MalformedPackage));
        assert_eq!(parse(&[0xC6, 0, 0, 0, 1, 1]), result(1, 1));
        assert_eq!(parse(&[11, 1, 0x0E, 2, 0, 0, 0, 0, 0, 0, 0]), result(2, 2));
        for malformed in [
            &[0x41, 0][..],
            &[0x5B, 0, 2, 0x0B, 6, 0, 0x0C, 3, 0, 0, 0],
            &[0x80],
            &[0x40, 1, 1, 1],
            &[2, 0],
            &[3, 2, 1, 0],
        ] {
            assert_eq!(parse(malformed), Err(MalformedPackage));
        }
        assert_eq!(parse(&[4, 1, 0x0A, 9]), Err(AmlError::InvalidSleepType));
        assert_eq!(eval_s5_package(b"\x14\x06_S5_\x00"), Err(AmlError::MethodUnsupported));
        let buffer = [b"\x08BUFF\x11".as_slice(), &[qemu.len() as u8 + 3, 0x0A, qemu.len() as u8], qemu].concat();
        let method = [b"\x14".as_slice(), &[qemu.len() as u8 + 6], b"PROC\0", qemu].concat();
        for other in [&buffer[..], &method, b"\x08DESC\x0D_S5_\0", b"\x10\x0EDEV0\x08_S5_\x12\x03\x01\x01"] {
            assert_eq!(eval_s5_package(other), Err(AmlError::NotFound));
            assert_eq!(eval_s5_package(&[other, qemu].concat()), result(5, 0));
        }
        let scoped = [b"\x10".as_slice(), &[qemu.len() as u8 + 5], b"DEV0", qemu].concat();
        assert_eq!(eval_s5_package(&scoped), result(5, 0));
        let mut torn = scoped;
        torn[1] -= 1;
        assert_eq!(eval_s5_package(&torn), Err(MalformedPackage), "cannot borrow bytes outside a scope");
        for end in 0..qemu.len() {
            assert!(eval_s5_package(&qemu[..end]).is_err());
        }
    }

    #[test]
    fn acpi_aml_cpc_decodes_integer_and_register_entries_in_processor_scope() {
        let mut pkg = b"\x08_CPC\x12\x00\x17\x0A\x17\x0A\x03".to_vec();
        pkg.extend_from_slice(&[0x0A, 196, 0x0A, 152, 0x0A, 72, 0x0A, 16]);
        pkg.extend_from_slice(&[0x11, 20, 0x0A, 17, 0x82, 12, 0, 0x7F, 8, 24, 4]);
        pkg.extend_from_slice(&0xC001_02B0u64.to_le_bytes());
        pkg.extend_from_slice(&[0x79, 0]);
        pkg.extend_from_slice(&[0; 16]);
        pkg[6] = (pkg.len() - 6) as u8;
        let device = [b"\x5B\x82".as_slice(), &[pkg.len() as u8 + 5], b"CPU0", &pkg].concat();
        let table = sdt(&device, b"SSDT");
        let cpc = eval_cpc_from_sdt(&table).unwrap();
        assert_eq!(cpc.entries().len(), 23);
        assert_eq!(cpc.entries()[2], CpcValue::Integer(196));
        assert!(cpc.has_valid_literal_range());
        let mut inverted = pkg.clone();
        inverted[13] = 100;
        assert!(!eval_cpc_package(&inverted).unwrap().has_valid_literal_range());
        assert_eq!(
            cpc.entries()[6],
            CpcValue::Register { space: 0x7F, bit_width: 8, bit_offset: 24, access_size: 4, address: 0xC001_02B0 }
        );
        for (rev, count) in [(1, 17u8), (2, 21), (4, 25)] {
            let mut other = pkg.clone();
            other[7] = count;
            other[9] = count;
            other[11] = rev;
            if rev == 4 {
                other.extend_from_slice(&[0, 0x12, 2, 0]); // No resource priorities.
            } else {
                other.truncate(other.len() - usize::from(23 - count));
            }
            other[6] = (other.len() - 6) as u8;
            assert_eq!(eval_cpc_package(&other).unwrap().entries().len(), usize::from(count));
            if rev == 4 {
                *other.last_mut().unwrap() = 1;
                assert_eq!(eval_cpc_package(&other), Err(MalformedPackage));
            }
        }
        for i in [6, 7, 9, 11, 21, 24] {
            let mut torn = pkg.clone();
            torn[i] ^= 0x20;
            assert_eq!(eval_cpc_package(&torn), Err(MalformedPackage), "bad package/descriptor byte {i}");
        }
        assert_eq!(eval_cpc_package(b"\x14\x06_CPC\x00"), Err(AmlError::MethodUnsupported));
    }
}
