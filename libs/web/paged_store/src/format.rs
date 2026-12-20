//! Little-endian disk encoding. No host struct layout enters the format.
use crate::{btree, hash, AppMetaHeader, Page, Result, StoreError, Uuid};
use std::sync::Arc;

pub const PAGE_SIZE: usize = 4096;
pub const MAX_INLINE_KEY: usize = 480;
pub const MAX_INLINE_VALUE: usize = 480;
pub const OVERFLOW_KEY_PREFIX: usize = 468;
pub const MIN_PAGE_BYTES: usize = 1536;
pub const TAG_CAP: usize = 3840;
pub const TRUNK_CAP: usize = 509;
pub(crate) const OVERFLOW_HEADER: usize = 24;
pub(crate) const OVERFLOW_CAP: usize = PAGE_SIZE - OVERFLOW_HEADER;
pub(crate) const BLOCK: u64 = PAGE_SIZE as u64;
pub(crate) const FRAME_MAGIC: &[u8; 8] = b"WALF0003";

pub(crate) fn get16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i+2].try_into().unwrap())
}
pub(crate) fn get32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i+4].try_into().unwrap())
}
pub(crate) fn get64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i+8].try_into().unwrap())
}
pub(crate) fn put16(b: &mut [u8], i: usize, n: u16) {
    b[i..i+2].copy_from_slice(&n.to_le_bytes());
}
pub(crate) fn put32(b: &mut [u8], i: usize, n: u32) {
    b[i..i+4].copy_from_slice(&n.to_le_bytes());
}
pub(crate) fn put64(b: &mut [u8], i: usize, n: u64) {
    b[i..i+8].copy_from_slice(&n.to_le_bytes());
}
pub(crate) fn check(ok: bool, why: &'static str) -> Result<()> {
    if ok { Ok(()) } else { Err(StoreError::Corrupt(why)) }
}
pub(crate) fn valid(id: u64, hwm: u64) -> bool {
    (2..hwm).contains(&id)
}
pub(crate) fn overflow_fits(bytes: usize, hwm: u64) -> bool {
    bytes.div_ceil(OVERFLOW_CAP) as u64 <= hwm.saturating_sub(2)
}
pub(crate) fn zeros(b: &[u8]) -> bool {
    b.iter().all(|&x| x == 0)
}

// Row n advances a byte's CRC through n more zero bytes. This lets the
// eight contributions to a word be looked up independently.
const TABLE: [[u32; 256]; 8] = {
    let mut table = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut n = 0;
        while n < 8 {
            c = (c >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(c & 1));
            n += 1;
        }
        table[0][i] = c;
        i += 1;
    }
    let mut n = 1;
    while n < 8 {
        i = 0;
        while i < 256 {
            let c = table[n - 1][i];
            table[n][i] = table[0][c as u8 as usize] ^ (c >> 8);
            i += 1;
        }
        n += 1;
    }
    table
};

fn checksum(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for &part in parts {
        let (words, tail) = part.as_chunks::<8>();
        for word in words {
            let b = (u64::from_le_bytes(*word) ^ u64::from(c)).to_le_bytes();
            c = TABLE[7][b[0] as usize] ^ TABLE[6][b[1] as usize]
                ^ TABLE[5][b[2] as usize] ^ TABLE[4][b[3] as usize]
                ^ TABLE[3][b[4] as usize] ^ TABLE[2][b[5] as usize]
                ^ TABLE[1][b[6] as usize] ^ TABLE[0][b[7] as usize];
        }
        for &b in tail {
            c = TABLE[0][(c as u8 ^ b) as usize] ^ (c >> 8);
        }
    }
    !c
}
pub fn crc32c(bytes: &[u8]) -> u32 {
    checksum(&[bytes])
}
fn page_crc(uuid: &Uuid, id: u64, page: &Page) -> u32 {
    checksum(&[b"MKPIDB-PG3\0", uuid, &id.to_le_bytes(), &page[..4], &[0;4], &page[8..]])
}
pub(crate) fn seal(page: &mut Page, uuid: &Uuid, id: u64, tx: u64) {
    put64(page, 8, tx);
    let crc = page_crc(uuid, id, page);
    put32(page, 4, crc);
}
pub(crate) fn validate(page: &Page, uuid: &Uuid, id: u64, tx: u64, hwm: u64) -> Result<()> {
    check(valid(id, hwm) && page[1] == 0 && (1..=tx).contains(&get64(page, 8))
        && get32(page, 4) == page_crc(uuid, id, page), "page header or checksum")?;
    let count = get16(page, 2) as usize;
    match page[0] {
        1 | 2 => btree::validate_page(page, hwm),
        3 | 4 => {
            let next = get64(page, 16);
            check(next == 0 || (valid(next, hwm) && next != id), "chain link")?;
            check(if page[0] == 3 { (1..=OVERFLOW_CAP).contains(&count) }
                else { count <= TRUNK_CAP && (count > 0 || next == 0) }, "chain count")
        }
        _ => Err(StoreError::Corrupt("page kind")),
    }
}

#[derive(Clone, Default)]
pub(crate) struct Meta {
    pub uuid: Uuid,
    pub tx_id: u64,
    pub ckpt_seq: u64,
    pub app: Arc<AppMetaHeader>,
    pub tag_len: u32,
    pub tag_head: u64,
    pub data_root: u64,
    pub freelist_root: u64,
    pub next_page_id: u64,
    pub wal_gen: u64,
    pub live_kv_bytes: u64,
    pub live_blob_bytes: u64,
    pub tip: [u8; 32],
}

impl Meta {
    pub fn inline(&self) -> &[u8] {
        if self.tag_head == 0 { &self.app.app_tag } else { &[] }
    }
    pub fn decode_tag(&mut self, version: u64, total: u32, head: u64, bytes: &[u8]) -> Result<()> {
        let hwm = self.next_page_id;
        check((2..=u64::MAX / BLOCK).contains(&hwm) && self.tx_id != 0
            && (self.data_root == 0 || valid(self.data_root, hwm))
            && (self.freelist_root == 0 || valid(self.freelist_root, hwm)), "meta bounds")?;
        check(if total as usize > TAG_CAP {
            valid(head, hwm) && bytes.is_empty() && overflow_fits(total as usize, hwm)
        } else {
            head == 0 && bytes.len() == total as usize
        }, "app tag")?;
        self.tag_len = total;
        self.tag_head = head;
        self.app = Arc::new(AppMetaHeader { app_version: version, app_tag: bytes.to_vec() });
        Ok(())
    }
}

/// Encoded dual-slot record. The digest also binds the destination slot.
#[repr(transparent)]
pub struct MetaPage(pub Page);
const _: [(); 4096] = [(); std::mem::size_of::<MetaPage>()];

impl MetaPage {
    pub(crate) fn encode(m: &Meta, slot: u8) -> Self {
        let mut p = [0; PAGE_SIZE];
        p[..8].copy_from_slice(b"MKPIDB03");
        put32(&mut p, 8, 3);
        put32(&mut p, 12, 4096);
        p[16..32].copy_from_slice(&m.uuid);
        for (i, n) in [m.tx_id, m.ckpt_seq, m.app.app_version, m.data_root, m.freelist_root,
            m.next_page_id, m.wal_gen, m.live_kv_bytes, m.live_blob_bytes].into_iter().enumerate() {
            put64(&mut p, 32 + 8*i, n);
        }
        let bytes = m.inline();
        put32(&mut p, 104, m.tag_len);
        put32(&mut p, 108, bytes.len() as u32);
        put64(&mut p, 112, m.tag_head);
        p[120..120+bytes.len()].copy_from_slice(bytes);
        p[3960..3992].copy_from_slice(&m.tip);
        let digest = hash(&[b"MKPIDB-MT3\0", &[slot], &p[..4064]]);
        p[4064..].copy_from_slice(&digest);
        Self(p)
    }

    pub(crate) fn decode(&self, slot: u8) -> Result<Meta> {
        let p = &self.0;
        let len = get32(p, 108) as usize;
        check(&p[..8] == b"MKPIDB03" && get32(p, 8) == 3 && get32(p, 12) == 4096
            && len <= TAG_CAP && zeros(&p[120+len..3960]) && zeros(&p[3992..4064])
            && p[4064..] == hash(&[b"MKPIDB-MT3\0", &[slot], &p[..4064]]), "meta page")?;
        let mut m = Meta {
            uuid: p[16..32].try_into().unwrap(), tx_id: get64(p, 32), ckpt_seq: get64(p, 40),
            data_root: get64(p, 56), freelist_root: get64(p, 64), next_page_id: get64(p, 72),
            wal_gen: get64(p, 80), live_kv_bytes: get64(p, 88), live_blob_bytes: get64(p, 96),
            tip: p[3960..3992].try_into().unwrap(), ..Meta::default()
        };
        check(m.ckpt_seq > 0 && m.wal_gen > 0, "meta sequence")?;
        m.decode_tag(get64(p, 48), get32(p, 104), get64(p, 112), &p[120..120+len])?;
        Ok(m)
    }
}

pub(crate) fn wal_header(m: &Meta, generation: u64, hwm: u64) -> Page {
    let mut p = [0; PAGE_SIZE];
    p[..8].copy_from_slice(b"MKPIDBW3");
    p[8..24].copy_from_slice(&m.uuid);
    put64(&mut p, 24, generation);
    put64(&mut p, 32, m.tx_id);
    put64(&mut p, 40, hwm);
    p[48..80].copy_from_slice(&m.tip);
    let digest = hash(&[b"MKPIDB-WH3\0", &p[..96]]);
    p[96..128].copy_from_slice(&digest);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn castagnoli_and_domains() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        let data: Page = std::array::from_fn(|i| (i ^ (i >> 8)) as u8);
        let bytewise = checksum(&data.chunks(1).collect::<Vec<_>>());
        for split in 0..8 {
            assert_eq!(checksum(&[&data[..split], &data[split..]]), bytewise);
        }
        let mut p = [0; PAGE_SIZE];
        p[0] = 4;
        seal(&mut p, &[1;16], 2, 1);
        assert!(validate(&p, &[1;16], 2, 1, 4).is_ok());
        assert!(validate(&p, &[1;16], 3, 1, 4).is_err());
        assert!(validate(&p, &[2;16], 2, 1, 4).is_err());
        p[0] ^= 1;
        assert!(validate(&p, &[1;16], 2, 1, 4).is_err());
    }
}
