use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
const ROWS: usize = 256;
static TID: [AtomicU64; ROWS] = [const { AtomicU64::new(0) }; ROWS];
static SITE: [AtomicUsize; ROWS] = [const { AtomicUsize::new(0) }; ROWS];
static SITE_LEN: [AtomicUsize; ROWS] = [const { AtomicUsize::new(0) }; ROWS];
static SINCE: [AtomicU64; ROWS] = [const { AtomicU64::new(0) }; ROWS];
pub(crate) static UNLISTED: AtomicU64 = AtomicU64::new(0);

/// Claims a row for this thread's read at `site`, before it takes the read (None: every row
/// is taken). The read shows in `snapshot` once `holding` says it is held.
pub(crate) fn claim(site: &'static str) -> Option<usize> {
    let me = crate::os::thread::current().max(1);
    for k in 0..ROWS {
        if TID[k].load(Relaxed) == 0 && TID[k].compare_exchange(0, me, Acquire, Relaxed).is_ok() {
            SITE[k].store(site.as_ptr() as usize, Relaxed);
            SITE_LEN[k].store(site.len(), Relaxed);
            return Some(k);
        }
    }
    UNLISTED.fetch_add(1, Relaxed);
    None
}

/// Row `k`'s read is held from now.
pub(crate) fn holding(k: usize) {
    SINCE[k].store(crate::clock::wall_ns().max(1), Release);
}

/// Every thread with a row: about to take a front read, holding one, or just given it back.
/// The pause lets them run on (inspect::instrument::pause_lets_front_readers_go; the Linux
/// one asks the thread's own count).
#[cfg(any(target_vendor = "apple", all(windows, target_arch = "x86_64")))]
pub(crate) fn threads() -> Vec<u64> {
    (0..ROWS).map(|k| TID[k].load(Acquire)).filter(|&t| t != 0).collect()
}

pub(crate) fn release(k: usize) {
    SINCE[k].store(0, Relaxed);
    TID[k].store(0, Release);
}

/// (thread, site, held since wall ns) of every listed read now
pub(crate) fn snapshot() -> Vec<(u64, &'static str, u64)> {
    let mut v = Vec::new();
    for k in 0..ROWS {
        let tid = TID[k].load(Acquire);
        let since = SINCE[k].load(Acquire);
        if tid == 0 || since == 0 {
            continue;
        }
        let (p, n) = (SITE[k].load(Relaxed), SITE_LEN[k].load(Relaxed));
        // SAFETY: sites are &'static str literals; a row reused meanwhile pairs another literal's
        // pointer and length only if both changed between the loads, which the re-check rules out
        let site: &'static str = if p == 0 { "?" } else { unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(p as *const u8, n)) } };
        if TID[k].load(Acquire) == tid && SINCE[k].load(Relaxed) == since && SITE[k].load(Relaxed) == p && SITE_LEN[k].load(Relaxed) == n {
            v.push((tid, site, since));
        }
    }
    v
}

/// The longest-held read's thread (0: none listed): who a front write waits for.
pub(crate) fn oldest() -> u64 {
    snapshot().into_iter().min_by_key(|r| r.2).map_or(0, |r| r.0)
}
