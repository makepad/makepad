// M46, a loop: a thread spins in a loop that has no call left once O3 inlined `step` into it. The
// loop runs in bursts (`burst`, called again and again: each call enters its newest code). A live
// edit of `step` rebuilds `burst`, and the spinner's next burst runs it; a running burst never
// moves to new code. The session settles before its second run (RELAX_LIVE_SETTLE), so the edit
// meets the settled code. Each run stops the spinner the previous run started, prints what it
// computed after the run began, then starts a new one.
//   v0: step(i) = i + 10;  v1: step(i) = i + 20
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

static STOP: AtomicBool = AtomicBool::new(false);
static LAST: AtomicU64 = AtomicU64::new(0);
static SPINNER: Mutex<Option<std::thread::JoinHandle<u64>>> = Mutex::new(None);

fn step(i: u64) -> u64 {
    i + 20
}

#[inline(never)]
fn burst() -> u64 {
    let mut v = 0;
    for _ in 0..1000 {
        v = step(std::hint::black_box(1));
    }
    v
}

fn spin(hold: bool) -> u64 {
    loop {
        let v = burst();
        LAST.store(v, Ordering::Relaxed);
        if !hold || STOP.load(Ordering::Relaxed) {
            return v;
        }
    }
}

#[test]
fn run() {
    let mut spinner = SPINNER.lock().unwrap();
    if let Some(h) = spinner.take() {
        // twice: a burst in flight at the patch stores its value at most once
        for _ in 0..2 {
            LAST.store(0, Ordering::SeqCst);
            while LAST.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
        }
        println!("out spinning {}", LAST.load(Ordering::SeqCst));
        STOP.store(true, Ordering::SeqCst);
        h.join().unwrap();
    }
    println!("out fresh {}", spin(false));
    STOP.store(false, Ordering::SeqCst);
    *spinner = Some(std::thread::spawn(|| spin(true)));
}
