//! Bounded HID 1.11 short-item parser. Offsets exclude the optional report ID byte.
use alloc::vec::Vec;

pub const MAX_DESC_BYTES: usize = 4096;
pub const MAX_STACK: usize = 8;
// A force feedback descriptor nests a collection for each report, selector and axis set.
pub const MAX_COLLECTIONS: usize = 128;
pub const MAX_FIELDS: usize = 256;
pub const MAX_REPORT_IDS: usize = 64;
pub const MAX_REPORT_BITS: u16 = 8192;
pub const MAX_USAGES_LOCAL: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidAppKind {
    Keyboard,
    Mouse,
    Gamepad,
    Joystick,
    Touchscreen,
    Touchpad,
    Consumer,
    Other(u32),
}

impl HidAppKind {
    fn from_usage(usage: u32) -> Self {
        match usage {
            0x10006 | 0x10007 => Self::Keyboard,
            0x10002 => Self::Mouse,
            0x10005 => Self::Gamepad,
            0x10004 => Self::Joystick,
            0xd0004 | 0xd0002 | 0xd0001 => Self::Touchscreen,
            0xd0005 => Self::Touchpad,
            0xc0001 => Self::Consumer,
            _ => Self::Other(usage),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Input,
    Output,
    Feature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidField {
    pub report_id: u8,
    pub kind: FieldKind,
    pub bit_offset: u16,
    pub bit_size: u8,
    pub count: u16,
    pub flags: u16,
    pub logical_min: i32,
    pub logical_max: i32,
    pub physical_min: i32,
    pub physical_max: i32,
    /// The HID Unit item: the system in the low nibble, then one exponent nibble per dimension.
    pub unit: u32,
    /// Power of ten applied to physical values.
    pub unit_exponent: i8,
    pub usage_page: u16,
    pub usage_min: u16,
    pub usage_max: u16,
    pub usage_idx: u16,
    pub usage_len: u16,
    pub collection_idx: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidCollection {
    pub usage: u32,
    pub kind: u8,
    pub parent: Option<u8>,
    pub app: HidAppKind,
}

#[derive(Debug)]
pub struct HidReportMap {
    pub app_kind: HidAppKind,
    pub uses_report_ids: bool,
    pub max_input_bytes: u16,
    pub fields: Vec<HidField>,
    pub usages: Vec<u32>,
    pub collections: Vec<HidCollection>,
    pub(crate) layouts: Vec<Layout>,
}

#[derive(Debug)]
pub(crate) struct Layout {
    pub id: u8,
    pub bits: [u16; 3],
}

impl HidReportMap {
    /// The wire length of a report, with its ID byte when the device uses IDs.
    pub fn report_bytes(&self, kind: FieldKind, id: u8) -> Option<usize> {
        let layout = self.layouts.iter().find(|l| l.id == id)?;
        let bits = layout.bits[kind as usize];
        (bits != 0).then(|| usize::from(bits.div_ceil(8)) + usize::from(self.uses_report_ids))
    }

    /// Whether `field` sits inside a collection with this usage, at any depth.
    pub fn is_within(&self, field: &HidField, collection: u32) -> bool {
        self.ancestors(field.collection_idx).any(|i| self.collections[usize::from(i)].usage == collection)
    }

    pub(crate) fn ancestors(&self, start: u8) -> impl Iterator<Item = u8> + '_ {
        let first = self.collections.get(usize::from(start)).map(|_| start);
        core::iter::successors(first, |&i| self.collections[usize::from(i)].parent)
    }

    /// Variable items repeat their last usage. Array selectors outside their declared set are empty.
    pub(crate) fn usage(&self, field: &HidField, index: usize, repeat: bool) -> Option<u32> {
        if field.usage_len != 0 {
            let count = usize::from(field.usage_len);
            let idx = if repeat {
                index.min(count - 1)
            } else if index < count {
                index
            } else {
                return None;
            };
            self.usages.get(usize::from(field.usage_idx) + idx).copied()
        } else {
            let last = usize::from(field.usage_max - field.usage_min);
            if !repeat && index > last {
                return None;
            }
            Some((u32::from(field.usage_page) << 16) | (u32::from(field.usage_min) + index.min(last) as u32))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidParseError {
    Truncated,
    Limit,
    InvalidItem,
    InvalidRange,
    Stack,
    Collection,
    ReportId,
}
use HidParseError::*;

#[derive(Clone, Copy, Default)]
struct Globals {
    page: u16,
    id: u8,
    size: u8,
    count: u16,
    logical_min: i32,
    logical_max: i32,
    physical_min: i32,
    physical_max: i32,
    unit: u32,
    unit_exponent: i8,
}

#[derive(Default)]
struct Locals {
    // A single large range (e.g. NKRO) stays compressed. Mixed declarations retain wire order.
    spans: Vec<(u32, u32)>,
    pending: Option<u32>,
}
impl Locals {
    fn add(&mut self, first: u32, last: u32) -> Result<(), HidParseError> {
        if first > last || first >> 16 != last >> 16 {
            return Err(InvalidRange);
        }
        if self.spans.len() >= MAX_USAGES_LOCAL {
            return Err(Limit);
        }
        self.spans.push((first, last));
        Ok(())
    }
    fn save(&self, map: &mut HidReportMap, page: u16) -> Result<(u16, u16, u16, u16, u16), HidParseError> {
        let &(first, last) = match self.spans.first() {
            Some(pair) => pair,
            None => return Ok((page, 0, 0, 0, 0)),
        };
        if self.spans.len() == 1 {
            return Ok(((first >> 16) as u16, first as u16, last as u16, 0, 0));
        }
        let count: u32 = self.spans.iter().map(|(a, b)| b - a + 1).sum();
        if count > MAX_USAGES_LOCAL as u32 {
            return Err(Limit);
        }
        let idx = map.usages.len() as u16;
        for &(a, b) in &self.spans {
            map.usages.extend(a..=b);
        }
        Ok(((first >> 16) as u16, first as u16, last as u16, idx, count as u16))
    }
}

pub fn extract_bits(buf: &[u8], bit_off: u16, bit_size: u8, signed: bool) -> Option<i32> {
    if !(1..=32).contains(&bit_size) {
        return None;
    }
    let off = usize::from(bit_off / 8);
    let shift = usize::from(bit_off % 8);
    let bytes = buf.get(off..off + (shift + usize::from(bit_size)).div_ceil(8))?;
    let word = bytes.iter().enumerate().fold(0u64, |v, (i, b)| v | (u64::from(*b) << (i * 8)));
    let packed = ((word >> shift) as u32) << (32 - bit_size);
    Some(if signed { (packed as i32) >> (32 - bit_size) } else { (packed >> (32 - bit_size)) as i32 })
}

/// Writes the low `bit_size` bits of `value`, the inverse of `extract_bits`. Other bits stay.
/// False, with nothing written, when the field does not fit in `buf`.
#[must_use]
pub fn insert_bits(buf: &mut [u8], bit_off: u16, bit_size: u8, value: i32) -> bool {
    if !(1..=32).contains(&bit_size) {
        return false;
    }
    let off = usize::from(bit_off / 8);
    let shift = usize::from(bit_off % 8);
    let Some(bytes) = buf.get_mut(off..off + (shift + usize::from(bit_size)).div_ceil(8)) else {
        return false;
    };
    let mask = (u64::MAX >> (64 - u32::from(bit_size))) << shift;
    let word = (u64::from(value as u32) << shift) & mask;
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = *b & !((mask >> (i * 8)) as u8) | (word >> (i * 8)) as u8;
    }
    true
}

pub fn parse_report_descriptor(bytes: &[u8]) -> Result<HidReportMap, HidParseError> {
    if bytes.len() > MAX_DESC_BYTES {
        return Err(Limit);
    }
    let mut map = HidReportMap {
        app_kind: HidAppKind::Other(0),
        uses_report_ids: false,
        max_input_bytes: 0,
        fields: Vec::new(),
        usages: Vec::new(),
        collections: Vec::new(),
        layouts: Vec::new(),
    };
    let mut g = Globals::default();
    let mut stack = Vec::new();
    let mut collection: Option<u8> = None;
    let mut local = Locals::default();
    let mut rest = bytes;
    while let Some((&tag, tail)) = rest.split_first() {
        if tag == 0xfe {
            let &[len, _] = tail.first_chunk::<2>().ok_or(Truncated)?;
            rest = tail.get(2 + usize::from(len)..).ok_or(Truncated)?;
            continue;
        }
        let size = [0, 1, 2, 4][usize::from(tag & 3)];
        let value = tail.get(..size).ok_or(Truncated)?;
        rest = &tail[size..];
        let mut le = [0; 4];
        le[..size].copy_from_slice(value);
        let u = u32::from_le_bytes(le);
        let s = match size {
            1 => u as i8 as i32,
            2 => u as i16 as i32,
            _ => u as i32,
        };
        let maximum = |min| if min < 0 { Ok(s) } else { i32::try_from(u).map_err(|_| InvalidRange) };
        let usage = if size == 4 { u } else { (u32::from(g.page) << 16) | u };
        match tag & 0xfc {
            0x04 => g.page = u16::try_from(u).map_err(|_| InvalidItem)?,
            0x14 => g.logical_min = s,
            0x24 => g.logical_max = maximum(g.logical_min)?,
            0x34 => g.physical_min = s,
            0x44 => g.physical_max = maximum(g.physical_min)?,
            // A four-bit two's complement power of ten; some devices send it sign extended.
            0x54 => g.unit_exponent = ((u as u8) << 4) as i8 >> 4,
            0x64 => g.unit = u,
            0x74 if u <= 255 => g.size = u as u8,
            0x94 if u <= 512 => g.count = u as u16,
            0x74 | 0x94 => return Err(Limit),
            0x84 => {
                if !(1..=255).contains(&u) || map.layouts.iter().any(|r| r.id == 0) {
                    return Err(ReportId);
                }
                g.id = u as u8;
                map.uses_report_ids = true;
            }
            0xa4 => {
                if stack.len() == MAX_STACK {
                    return Err(Stack);
                }
                stack.push(g);
            }
            0xb4 => g = stack.pop().ok_or(Stack)?,
            0x08 => local.add(usage, usage)?,
            0x18 if local.pending.is_none() => local.pending = Some(usage),
            0x18 => return Err(InvalidRange),
            0x28 => {
                let first = local.pending.take().ok_or(InvalidRange)?;
                local.add(first, usage)?;
            }
            // Alternative usage sets cannot be mapped unambiguously.
            0xa8 => return Err(InvalidItem),
            main if main & 0x0c == 0 => {
                if local.pending.is_some() {
                    return Err(InvalidRange);
                }
                match main {
                    0xa0 => {
                        if map.collections.len() == MAX_COLLECTIONS {
                            return Err(Collection);
                        }
                        let usage = local.spans.first().map_or(0, |p| p.0);
                        let app = if u == 1 {
                            HidAppKind::from_usage(usage)
                        } else {
                            collection.map_or(HidAppKind::Other(0), |i| map.collections[usize::from(i)].app)
                        };
                        if u == 1 && map.app_kind == HidAppKind::Other(0) {
                            map.app_kind = app;
                        }
                        let idx = map.collections.len() as u8;
                        map.collections.push(HidCollection {
                            usage,
                            kind: u.try_into().map_err(|_| InvalidItem)?,
                            parent: collection,
                            app,
                        });
                        collection = Some(idx);
                    }
                    0xc0 => {
                        let i = collection.ok_or(Collection)?;
                        collection = map.collections[usize::from(i)].parent;
                    }
                    0x80 | 0x90 | 0xb0 => {
                        if g.size == 0 || g.count == 0 || map.fields.len() == MAX_FIELDS {
                            return Err(Limit);
                        }
                        if g.id == 0 && map.uses_report_ids {
                            return Err(ReportId);
                        }
                        let kind = match main {
                            0x80 => FieldKind::Input,
                            0x90 => FieldKind::Output,
                            _ => FieldKind::Feature,
                        };
                        if !map.layouts.iter().any(|r| r.id == g.id) {
                            if map.layouts.len() == MAX_REPORT_IDS {
                                return Err(Limit);
                            }
                            map.layouts.push(Layout { id: g.id, bits: [0; 3] });
                        }
                        let layout = map.layouts.iter_mut().find(|r| r.id == g.id).ok_or(ReportId)?;
                        let offset = layout.bits[kind as usize];
                        let end = u32::from(offset) + u32::from(g.size) * u32::from(g.count);
                        if end > u32::from(MAX_REPORT_BITS) {
                            return Err(Limit);
                        }
                        let end = end as u16;
                        layout.bits[kind as usize] = end;
                        if kind == FieldKind::Input {
                            map.max_input_bytes = map.max_input_bytes.max(end.div_ceil(8) + u16::from(g.id != 0));
                        }
                        // Vendor reports hold wider items, which are no values. They only take room.
                        if g.size > 32 {
                            local.spans.clear();
                            continue;
                        }
                        let (usage_page, usage_min, usage_max, usage_idx, usage_len) = local.save(&mut map, g.page)?;
                        map.fields.push(HidField {
                            report_id: g.id,
                            kind,
                            bit_offset: offset,
                            bit_size: g.size,
                            count: g.count,
                            flags: u.try_into().map_err(|_| InvalidItem)?,
                            logical_min: g.logical_min,
                            logical_max: g.logical_max,
                            physical_min: g.physical_min,
                            physical_max: g.physical_max,
                            unit: g.unit,
                            unit_exponent: g.unit_exponent,
                            usage_page,
                            usage_min,
                            usage_max,
                            usage_idx,
                            usage_len,
                            collection_idx: collection.unwrap_or(u8::MAX),
                        });
                    }
                    _ => return Err(InvalidItem),
                }
                local.spans.clear();
            }
            _ => {}
        }
    }
    if collection.is_some() {
        return Err(Collection);
    }
    if !stack.is_empty() {
        return Err(Stack);
    }
    if local.pending.is_some() {
        return Err(InvalidRange);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{touch, MEDIA, MOUSE, NKRO, PAD};
    #[test]
    fn hid_report_desc_parses_nkro_mouse_touch_gamepad_and_consumer() {
        let touch = touch();
        for (desc, kind, size) in [
            (NKRO, HidAppKind::Keyboard, 31),
            (MOUSE, HidAppKind::Mouse, 7),
            (&touch[..], HidAppKind::Touchscreen, 13),
            (PAD, HidAppKind::Gamepad, 8),
            (MEDIA, HidAppKind::Consumer, 1),
        ] {
            let map = parse_report_descriptor(desc).unwrap();
            assert_eq!(map.app_kind, kind);
            assert_eq!(map.max_input_bytes, size);
            assert_eq!(map.uses_report_ids, matches!(kind, HidAppKind::Keyboard | HidAppKind::Touchscreen));
            match kind {
                HidAppKind::Keyboard => {
                    assert_eq!((map.fields[1].bit_offset, map.fields[1].count, map.fields[1].usage_max), (8, 232, 231));
                    assert_eq!(
                        (map.fields[3].kind, map.fields[3].report_id, map.fields[3].bit_offset),
                        (FieldKind::Output, 2, 2)
                    );
                }
                HidAppKind::Mouse => {
                    let xy = &map.fields[2];
                    assert_eq!((xy.bit_offset, xy.bit_size, xy.logical_min, xy.logical_max), (8, 16, -32768, 32767));
                    assert_eq!(map.usage(xy, 1, true), Some(0x10031));
                    assert_eq!(map.usage(&map.fields[5], 0, true), Some(0xc0238));
                }
                HidAppKind::Touchscreen => assert_eq!(map.collections.iter().filter(|c| c.usage == 0xd0022).count(), 2),
                HidAppKind::Gamepad => {
                    assert_eq!(map.fields[0].logical_max, 255);
                    assert_eq!(map.fields[3].count, 12);
                }
                HidAppKind::Consumer => assert_eq!(map.usage(&map.fields[0], 3, true), Some(0xc00cd)),
                _ => unreachable!(),
            }
        }
        assert_eq!(extract_bits(&[0x1f, 0x80], 4, 12, true), Some(-2047));
        assert_eq!(extract_bits(&[255; 5], 7, 32, true), Some(-1));
        assert_eq!(extract_bits(&[255; 4], 7, 32, true), None);
    }
    #[test]
    fn hid_report_desc_passes_over_items_wider_than_a_value() {
        // A 64-bit vendor item between two bytes.
        let raw = [6, 0, 255, 0x75, 8, 0x95, 1, 9, 1, 0x81, 2, 9, 2, 0x75, 64, 0x81, 2, 9, 3, 0x75, 8, 0x81, 2];
        let map = parse_report_descriptor(&raw).unwrap();
        let fields: Vec<_> = map.fields.iter().map(|f| (f.bit_offset, f.bit_size, f.usage_min)).collect();
        assert_eq!(fields, [(0, 8, 1), (72, 8, 3)]);
        assert_eq!(map.max_input_bytes, 10);
    }
    #[test]
    fn hid_insert_bits_round_trips_and_keeps_its_neighbours() {
        for fill in [0x00, 0xff] {
            for size in 1..=32u8 {
                for off in 0..16u16 {
                    let mut buf = [fill; 7];
                    for value in [0i32, 1, -1, 0x5a5a_5a5a, i32::MIN] {
                        assert!(insert_bits(&mut buf, off, size, value));
                        let want = ((value as u32) << (32 - size)) as i32 >> (32 - size);
                        assert_eq!(extract_bits(&buf, off, size, true), Some(want));
                    }
                    for bit in (0..off).chain(off + u16::from(size)..56) {
                        assert_eq!(extract_bits(&buf, bit, 1, false), Some(i32::from(fill & 1)));
                    }
                }
            }
        }
        let mut buf = [0x5a; 4];
        for (off, size) in [(0, 0), (0, 33), (1, 32), (32, 1)] {
            assert!(!insert_bits(&mut buf, off, size, -1));
        }
        assert_eq!(buf, [0x5a; 4]);
    }
    #[test]
    fn hid_report_desc_rejects_hostile_fuzz_inputs_without_panic() {
        let mut collections = vec![];
        for _ in 0..=MAX_COLLECTIONS {
            collections.extend([0xa1, 1]);
        }
        let mut ids = vec![0x75, 8, 0x95, 1];
        for id in 1..=MAX_REPORT_IDS as u8 + 1 {
            ids.extend([0x85, id, 0x81, 2]);
        }
        let mut fields = vec![0x75, 1, 0x95, 1];
        for _ in 0..=MAX_FIELDS {
            fields.extend([0x81, 2]);
        }
        for (raw, err) in [
            (vec![0xb4], Stack),
            (vec![0xa4; 9], Stack),
            (vec![0xc0], Collection),
            (collections, Collection),
            (vec![0x76, 0, 1], Limit),
            (vec![0x75, 255, 0x96, 0, 2, 0x81, 2], Limit),
            (vec![0x75, 32, 0x96, 0, 2, 0x81, 2], Limit),
            (vec![0x97, 255, 255, 255, 255], Limit),
            (vec![0xfe, 2, 1, 0], Truncated),
            (vec![0x27, 1, 2], Truncated),
            (vec![0; 4097], Limit),
            (vec![0x85, 0], ReportId),
            (ids, Limit),
            (fields, Limit),
            (vec![0x19, 8, 0x29, 3], InvalidRange),
        ] {
            assert_eq!(parse_report_descriptor(&raw).unwrap_err(), err);
        }
        // Exercise every possible prefix byte at a truncated item boundary.
        for tag in 0..=255 {
            for len in 1..=5 {
                let mut raw = [0xff; 5];
                raw[0] = tag;
                let _ = parse_report_descriptor(&raw[..len]);
            }
        }
        for n in 0..NKRO.len() {
            let _ = parse_report_descriptor(&NKRO[..n]);
        }
    }
}
