use std::cell::Cell;
use std::rc::{Rc, Weak};

struct Node<'a> {
    me: Weak<Self>,
    drops: &'a Cell<usize>,
}

impl Drop for Node<'_> {
    fn drop(&mut self) {
        let weak = std::mem::take(&mut self.me);
        let copy = weak.clone();
        drop(weak);
        let strong = copy.strong_count();
        assert_eq!(strong, 0);
        let upgraded = copy.upgrade().is_some();
        assert!(!upgraded);
        // The implicit weak reference must keep the allocation alive through this drop.
        drop(copy);
        self.drops.set(self.drops.get() + 1);
        println!("D inside drop: strong={strong} upgraded={upgraded}");
    }
}

fn work() {
    let drops = Cell::new(0);
    let node = Rc::new_cyclic(|me| Node { me: me.clone(), drops: &drops });
    drop(node.clone());
    assert_eq!(drops.get(), 0);
    assert_eq!(node.me.strong_count(), 1);
    assert!(node.me.upgrade().is_some());
    drop(node);
    println!("D drops={}", drops.get());
    assert_eq!(drops.get(), 1);
}

#[test]
fn run() {
    let ms = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for round in 0..4 {
        work();
        if round < 3 && ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}
