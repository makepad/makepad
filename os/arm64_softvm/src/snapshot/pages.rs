//! Independent 4 KiB LZ4 blocks. The record length 4096 denotes a raw page.
use super::{codec::{Reader, Wire}, *};
use alloc::sync::Arc;
use makepad_os_core::lz4_boot::decompress_lz4_block;

fn extra(out: &mut Vec<u8>, mut n: usize) {
    if n < 15 { return; }
    n -= 15;
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

fn compress(src: &[u8; 4096], out: &mut Vec<u8>) {
    let mut table = [u16::MAX; 1024];
    let (mut anchor, mut pos) = (0, 0);
    // LZ4 leaves five final literals and starts its final match at least
    // twelve bytes before the end. Every match is entirely inside this page.
    while pos <= src.len() - 12 {
        let word = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
        let hash = (word.wrapping_mul(2654435761) >> 22) as usize;
        let prev = core::mem::replace(&mut table[hash], pos as u16) as usize;
        if prev >= pos || src[prev..prev + 4] != src[pos..pos + 4] {
            pos += 1;
            continue;
        }
        let mut len = 4;
        while pos + len < src.len() - 5 && src[prev + len] == src[pos + len] { len += 1; }
        let literals = pos - anchor;
        out.push(((literals.min(15) << 4) | (len - 4).min(15)) as u8);
        extra(out, literals);
        out.extend_from_slice(&src[anchor..pos]);
        ((pos - prev) as u16).put(out);
        extra(out, len - 4);
        pos += len;
        anchor = pos;
    }
    let literals = src.len() - anchor;
    out.push((literals.min(15) << 4) as u8);
    extra(out, literals);
    out.extend_from_slice(&src[anchor..]);
}

pub(super) fn write_pages(pages: &[PageSlot], out: &mut Vec<u8>) -> u64 {
    let mut count = 0;
    let mut compressed = Vec::with_capacity(4128);
    for (pfn, slot) in pages.iter().enumerate() {
        let page: &[u8; 4096] = match slot {
            PageSlot::Zero => continue,
            PageSlot::Private(p) => p,
            PageSlot::Shared(p) => p,
        };
        if page.iter().all(|&b| b == 0) { continue; }
        compressed.clear();
        compress(page, &mut compressed);
        let data = if compressed.len() < page.len() { &compressed[..] } else { page };
        (pfn as u32).put(out);
        (data.len() as u32).put(out);
        out.extend_from_slice(data);
        count += 1;
    }
    count
}

pub(super) fn read_pages(data: &[u8], valid: usize, count: u64, lz4: bool) -> Result<Vec<PageSlot>> {
    if count > valid as u64 || count > (data.len() / 9) as u64 { return Err(invalid("page count")); }
    let mut pages = Vec::new();
    pages.try_reserve_exact(valid).map_err(|_| SoftVmError::OutOfMemory)?;
    pages.resize_with(valid, || PageSlot::Zero);
    let mut r = Reader(data);
    let mut prev = None;
    for _ in 0..count {
        let pfn = u32::get(&mut r)? as usize;
        if pfn >= valid || prev.is_some_and(|last| pfn <= last) { return Err(invalid("page order")); }
        prev = Some(pfn);
        let len = u32::get(&mut r)? as usize;
        if !(1..=4096).contains(&len) { return Err(invalid("page length")); }
        let bytes = r.take(len)?;
        let mut page = [0; 4096];
        if len == page.len() {
            page.copy_from_slice(bytes);
        } else if !lz4 || decompress_lz4_block(bytes, &mut page) != Ok(4096) {
            return Err(invalid("LZ4 page"));
        }
        if page.iter().all(|&b| b == 0) { return Err(invalid("zero page record")); }
        pages[pfn] = PageSlot::Shared(Arc::new(page));
    }
    if !r.0.is_empty() { return Err(invalid("trailing page data")); }
    Ok(pages)
}
