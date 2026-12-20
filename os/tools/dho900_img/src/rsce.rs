//! The Rockchip resource container (`RSCE`), in 512-byte blocks: a header block, one block
//! per entry (`ENTR`, a NUL-terminated name, the first block and the byte length of its data),
//! then each entry's data padded to whole blocks. The stock loader takes the device tree from
//! the entry named `rk-kernel.dtb`.

use crate::{c_str, le32, put_le32, Result};

pub const BLOCK: usize = 512;
pub const DTB_ENTRY: &str = "rk-kernel.dtb";
const NAME_AT: usize = 4;
const NAME_LEN: usize = 256;
const START_AT: usize = 260;
const SIZE_AT: usize = 264;
const FDT_MAGIC: [u8; 4] = [0xD0, 0x0D, 0xFE, 0xED];

pub fn build(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut out = vec![0u8; BLOCK * (1 + entries.len())];
    out[0..4].copy_from_slice(b"RSCE");
    // Header blocks, the table's offset in blocks, blocks per entry.
    out[8..12].copy_from_slice(&[1, 1, 1, 0]);
    put_le32(&mut out, 12, entries.len() as u32);
    for (i, (name, data)) in entries.iter().enumerate() {
        if name.is_empty() || name.len() >= NAME_LEN || name.as_bytes().contains(&0) {
            return Err(format!("entry name {name:?}: 1 to {} bytes, no NUL", NAME_LEN - 1));
        }
        let first = out.len() / BLOCK;
        let row = BLOCK * (1 + i);
        out[row..row + 4].copy_from_slice(b"ENTR");
        out[row + NAME_AT..row + NAME_AT + name.len()].copy_from_slice(name.as_bytes());
        put_le32(&mut out, row + START_AT, first as u32);
        put_le32(&mut out, row + SIZE_AT, data.len() as u32);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(BLOCK), 0);
    }
    Ok(out)
}

/// One with the device tree only, checked to be one.
pub fn build_dtb(dtb: &[u8]) -> Result<Vec<u8>> {
    if !dtb.starts_with(&FDT_MAGIC) {
        return Err("the device tree has no FDT magic (0xd00dfeed)".into());
    }
    build(&[(DTB_ENTRY, dtb)])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

pub fn parse(bytes: &[u8]) -> Result<Vec<Entry>> {
    if bytes.len() < BLOCK || &bytes[0..4] != b"RSCE" {
        return Err("no RSCE header".into());
    }
    let (table_at, per_entry) = (bytes[9] as usize, bytes[10] as usize);
    if table_at == 0 || per_entry == 0 {
        return Err("an RSCE header with an empty table geometry".into());
    }
    let count = le32(bytes, 12) as usize;
    let mut out = Vec::with_capacity(count.min(1024));
    for i in 0..count {
        let row = BLOCK * (table_at + i * per_entry);
        let r = bytes.get(row..row + BLOCK).ok_or_else(|| format!("entry {i}: past the end"))?;
        if &r[0..4] != b"ENTR" {
            return Err(format!("entry {i}: no ENTR tag"));
        }
        let name = String::from_utf8(c_str(&r[NAME_AT..NAME_AT + NAME_LEN]).to_vec()).map_err(|_| format!("entry {i}: name is not UTF-8"))?;
        let (start, size) = (le32(r, START_AT) as usize * BLOCK, le32(r, SIZE_AT) as usize);
        let data = bytes.get(start..start + size).ok_or_else(|| format!("entry {name}: data past the end"))?;
        out.push(Entry { name, data: data.to_vec() });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsce_round_trip_layout_and_refusals() {
        let dtb = [&FDT_MAGIC[..], &[0u8; 600]].concat();
        let extra = b"logo".to_vec();
        let built = build(&[(DTB_ENTRY, &dtb), ("logo.bmp", &extra)]).unwrap();
        assert_eq!(built.len() % BLOCK, 0, "whole blocks");
        assert_eq!(le32(&built, BLOCK + START_AT), 3, "first data block after the header and two entries");
        assert_eq!(le32(&built, 2 * BLOCK + START_AT), 5, "a 604-byte entry takes two blocks");
        let back = parse(&built).unwrap();
        assert_eq!(back, vec![Entry { name: DTB_ENTRY.into(), data: dtb.clone() }, Entry { name: "logo.bmp".into(), data: extra }], "round trip");

        assert_eq!(parse(&build_dtb(&dtb).unwrap()).unwrap()[0].name, DTB_ENTRY, "the dtb-only container");
        assert!(build_dtb(b"not a tree").is_err(), "a non-FDT blob is refused");
        assert!(parse(&built[..BLOCK]).is_err(), "truncated");
        assert!(build(&[("", b"x")]).is_err(), "empty name");
    }
}
