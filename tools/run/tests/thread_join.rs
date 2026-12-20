// Run with makepad test tools/run/tests/thread_join.rs under Relax's guest std.

#[test]
fn thread_join_rejected_wait_keeps_the_scope_alive() {
    use std::{sync::mpsc, thread};
    // The worker still owns the packet when the wait is refused. It must
    // finish the scope itself, without a second panic in the joiner.
    let mut finished = false;
    thread::scope(|scope| {
        let (send, receive) = mpsc::channel::<thread::ScopedJoinHandle<'_, ()>>();
        let done = &mut finished;
        let worker = scope.spawn(move || {
            let handle = receive.recv().unwrap();
            assert!(handle.join().is_err());
            *done = true;
        });
        send.send(worker).unwrap();
    });
    assert!(finished);
}

#[test]
fn thread_join_reaps_concurrent_exits() {
    use std::{sync::Barrier, thread};
    let stop = Barrier::new(3);
    for i in 0..32u32 {
        thread::scope(|scope| {
            let worker = scope.spawn(|| { stop.wait(); Box::new([i; 8]) });
            let watcher = scope.spawn(|| { stop.wait(); });
            let reaper = scope.spawn(move || {
                let result = worker.join().unwrap();
                watcher.join().unwrap();
                result
            });
            stop.wait();
            assert_eq!(*reaper.join().unwrap(), [i; 8]);
        });
    }
    thread::scope(|scope| {
        let worker = scope.spawn(|| -> () { std::panic::resume_unwind(Box::new(73u32)) });
        let payload = worker.join().unwrap_err();
        assert_eq!(payload.downcast_ref::<u32>(), Some(&73));
    });
}
