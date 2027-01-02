// A patch reaches every inlined copy at the host's next call, of the callee itself and of a body
// the callee inlined. Two threads spin in loops (`spin_a`, `spin_b`) whose O3 code holds a copy of
// `mid`; `mid`'s body inlined `leaf`. The edit rebuilds both hosts while the spinners run their old
// code. Each run stops the spinners the previous run started, calls the hosts again, then starts new
// spinners (each run sleeps so its O3 code installs before the spinners enter it).
//   v0: leaf = 1, mid(i) = leaf * 10 + i;  v1: leaf = 2;  v2: mid(i) = leaf * 100 + i
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

static STOP: AtomicBool = AtomicBool::new(false);
static LAST_A: AtomicU64 = AtomicU64::new(0);
static LAST_B: AtomicU64 = AtomicU64::new(0);
static SPINNERS: Mutex<Vec<std::thread::JoinHandle<u64>>> = Mutex::new(Vec::new());

fn leaf() -> u64 {
    2
}

fn mid(i: u64) -> u64 {
    leaf() * 100 + i
}

fn spin_a(hold: bool) -> u64 {
    loop {
        let v = mid(1);
        LAST_A.store(v, Ordering::Relaxed);
        if !hold || STOP.load(Ordering::Relaxed) {
            return v;
        }
    }
}

fn spin_b(hold: bool) -> u64 {
    loop {
        let v = mid(2);
        LAST_B.store(v, Ordering::Relaxed);
        if !hold || STOP.load(Ordering::Relaxed) {
            return v;
        }
    }
}

#[test]
fn run() {
    let mut spinners = SPINNERS.lock().unwrap();
    if !spinners.is_empty() {
        STOP.store(true, Ordering::SeqCst);
        for h in spinners.drain(..) {
            h.join().unwrap();
        }
    }
    println!("out fresh {} {}", spin_a(false), spin_b(false));
    std::thread::sleep(std::time::Duration::from_millis(300));
    STOP.store(false, Ordering::SeqCst);
    spinners.push(std::thread::spawn(|| spin_a(true)));
    spinners.push(std::thread::spawn(|| spin_b(true)));
}
