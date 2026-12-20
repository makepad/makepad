//! Plan a contiguous store-backed fault fill within one cluster and one region.
#![forbid(unsafe_code)]

use super::STORE_BLOCK_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterPlan {
    pub start_va: u64,
    pub page_count: usize,
    pub file_off: u64,
    pub disk_blocks: usize,
    pub file_valid_bytes: usize,
}

pub fn file_offset_for_va(va: u64, va_origin: u64, file_origin: u64) -> Option<u64> {
    file_origin.checked_add(va.checked_sub(va_origin)?)
}

pub fn plan_cluster<F>(
    fault_va: u64, region_base: u64, region_len: u64, va_origin: u64, file_origin: u64,
    file_byte_len: u64, page_size: u64, cluster_bytes: u64, is_mapped: F,
) -> Option<ClusterPlan>
where
    F: Fn(u64) -> bool,
{
    let start = fault_va.checked_sub(fault_va.checked_rem(cluster_bytes)?)?;
    plan_cluster_window(fault_va, region_base, region_len, va_origin, file_origin, file_byte_len,
        page_size, start, cluster_bytes, is_mapped)
}

/// Clip a page-aligned window containing the fault to this region and its missing pages.
pub fn plan_cluster_window<F>(
    fault_va: u64, region_base: u64, region_len: u64, va_origin: u64, file_origin: u64,
    file_byte_len: u64, page_size: u64, start: u64, cluster_bytes: u64, is_mapped: F,
) -> Option<ClusterPlan>
where
    F: Fn(u64) -> bool,
{
    if !page_size.is_power_of_two() || page_size < STORE_BLOCK_SIZE as u64
        || cluster_bytes < page_size || cluster_bytes % page_size != 0 || start % page_size != 0
        || region_base % page_size != 0 || region_len % page_size != 0
        || va_origin % page_size != 0 || file_origin % page_size != 0
    {
        return None;
    }
    let region_end = region_base.checked_add(region_len)?;
    let fault_page = fault_va & !(page_size - 1);
    if !(region_base..region_end).contains(&fault_page) || is_mapped(fault_page) { return None; }

    let win_lo = start.max(region_base);
    let win_hi = start.saturating_add(cluster_bytes).min(region_end);
    if !(win_lo..win_hi).contains(&fault_page) { return None; }
    let mut lo = fault_page;
    let mut hi = fault_page + page_size;
    while lo > win_lo && !is_mapped(lo - page_size) { lo -= page_size; }
    while hi < win_hi && !is_mapped(hi) { hi += page_size; }

    let file_off = file_offset_for_va(lo, va_origin, file_origin)?;
    let run_bytes = hi - lo;
    let file_valid_bytes = usize::try_from(file_byte_len.saturating_sub(file_off).min(run_bytes)).ok()?;
    Some(ClusterPlan {
        start_va: lo,
        page_count: usize::try_from(run_bytes / page_size).ok()?,
        file_off,
        disk_blocks: file_valid_bytes.div_ceil(STORE_BLOCK_SIZE),
        file_valid_bytes,
    })
}

pub fn zero_tail_slice(buf: &mut [u8], file_valid_bytes: usize) {
    let end = file_valid_bytes.min(buf.len());
    buf[end..].fill(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_window_clamps_to_region_and_eof() {
        for p in [4096, 16384] {
            // Three-page clusters exercise division rounding; the region cuts both outer windows.
            let plan = |fault, len| plan_cluster(fault, 4*p, 4*p, 4*p, 2*p, len, p, 3*p, |_| false);
            assert_eq!(plan(5*p + 9, 3*p + 17), Some(ClusterPlan {
                start_va: 4*p, page_count: 2, file_off: 2*p,
                disk_blocks: p as usize / STORE_BLOCK_SIZE + 1, file_valid_bytes: p as usize + 17,
            }));
            let last = plan(8*p - 1, 100*p).unwrap();
            assert_eq!((last.start_va, last.page_count, last.file_off), (6*p, 2, 4*p));
            assert_eq!(plan(4*p - 1, 100*p), None);
            assert_eq!(plan(8*p, 100*p), None);
            assert_eq!(plan_cluster(0, 0, p, 0, 0, p, p, p+1, |_| false), None);
            assert_eq!(plan_cluster(0, u64::MAX - p + 1, p, 0, 0, p, p, p, |_| false), None);
        }
    }

    #[test]
    fn cluster_skips_mapped_pages() {
        for p in [4096, 16384] {
            let plan = |fault| plan_cluster(fault, 0, 8*p, 0, 0, 8*p, p, 8*p, |va| va == p || va == 5*p);
            let fill = plan(3*p + 1).unwrap();
            assert_eq!((fill.start_va, fill.page_count, fill.file_off), (2*p, 3, 2*p));
            assert_eq!(plan(5*p), None);
        }
    }

    #[test]
    fn replan_excludes_published_pages() {
        for p in [4096, 16384] {
            // A grown stream starts at the fault, which need not be a multiple of its width.
            let forward = plan_cluster_window(3*p, p, 12*p, p, 8*p, 40*p, p, 3*p, 8*p, |va| va == 9*p).unwrap();
            assert_eq!((forward.start_va, forward.page_count, forward.file_off), (3*p, 6, 10*p));
            let plan = |published: &[u64]| plan_cluster(2*p, 0, 4*p, 0, 0, 4*p, p, 4*p, |va| published.contains(&va));
            assert_eq!(plan(&[]).unwrap().page_count, 4);
            let remaining = plan(&[p]).unwrap();
            assert_eq!((remaining.start_va, remaining.page_count, remaining.file_off), (2*p, 2, 2*p));
            assert_eq!(plan(&[p, 2*p]), None);
        }
    }

    #[test]
    fn file_offset_split_invariant() {
        let p = 4096;
        let original = |base, len| plan_cluster(12*p, base, len, 8*p, 3*p, 30*p, p, 8*p, |_| false).unwrap();
        let whole = original(8*p, 8*p);
        let split = original(11*p, 5*p);
        assert_eq!(split.file_off, 6*p);
        assert_eq!(whole.file_off + (split.start_va - whole.start_va), split.file_off);
        assert_eq!(file_offset_for_va(1, 2, 0), None);
        assert_eq!(file_offset_for_va(2, 1, u64::MAX), None);
    }

    #[test]
    fn zero_tail_past_eof() {
        for p in [4096, 16384] {
            for len in [2*p - 1, 2*p, 2*p + 7, 3*p] {
                let plan = plan_cluster(2*p, 2*p, p, 0, 0, len, p, p, |_| false).unwrap();
                let valid = len.saturating_sub(2*p) as usize;
                assert_eq!(plan.file_valid_bytes, valid);
                assert_eq!(plan.disk_blocks, valid.div_ceil(STORE_BLOCK_SIZE));
                let mut buf = alloc::vec![0xab; p as usize];
                zero_tail_slice(&mut buf, usize::MAX);
                zero_tail_slice(&mut buf, plan.file_valid_bytes);
                assert!(buf[..valid].iter().all(|&b| b == 0xab));
                assert!(buf[valid..].iter().all(|&b| b == 0));
            }
        }
    }
}
