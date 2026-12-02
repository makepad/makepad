use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
const ROWS: usize = 512;
static TID: [AtomicU64; ROWS] = [const { AtomicU64::new(0) }; ROWS];
/// wall ns the thread is counted from (0: not counted)
static SINCE: [AtomicU64; ROWS] = [const { AtomicU64::new(0) }; ROWS];
struct Row(usize);
impl Drop for Row {
    fn drop(&mut self) {
        if self.0 < ROWS {
            SINCE[self.0].store(0, Relaxed);
            TID[self.0].store(0, Release);
        }
    }
}
thread_local! {
    static ROW: Row = Row(claim());
}
fn claim() -> usize {
    let me = crate::os::thread::current().max(1);
    (0..ROWS).find(|&k| TID[k].load(Relaxed) == 0 && TID[k].compare_exchange(0, me, Acquire, Relaxed).is_ok()).unwrap_or(ROWS)
}
/// This thread is counted from now (true), or no longer (false).
pub(super) fn counted(on: bool) {
    let _ = ROW.try_with(|r| {
        if r.0 < ROWS {
            SINCE[r.0].store(if on { super::wall_ns().max(1) } else { 0 }, Relaxed);
        }
    });
}
/// (thread, counted since wall ns) of every listed thread counted now.
pub(crate) fn snapshot() -> Vec<(u64, u64)> {
    (0..ROWS)
        .filter_map(|k| {
            let tid = TID[k].load(Acquire);
            let since = SINCE[k].load(Relaxed);
            (tid != 0 && since != 0).then_some((tid, since))
        })
        .collect()
}
/// "name for 4.2 s, .." of the threads counted now (a pause's wait log).
pub(crate) fn describe() -> String {
    let now = super::wall_ns();
    let v: Vec<String> = snapshot().into_iter().map(|(t, since)| format!("{} for {:.1} s", crate::os::thread::name(t), now.saturating_sub(since) as f64 / 1e9)).collect();
    if v.is_empty() { "none listed".to_string() } else { v.join(", ") }
}
