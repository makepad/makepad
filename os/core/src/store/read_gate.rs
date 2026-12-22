//! Lets readers use the store's device without the store lock, and lets the lock's holder take
//! the device back: it closes the gate and waits until the last reader has left.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering};

const CLOSED: u32 = 1 << 31;

/// A device is published behind an open gate and retired behind a closed, drained one. Readers
/// never wait here, so the owner may drain while it holds the store lock. A reader must not
/// take that lock before it leaves.
pub struct ReadGate(AtomicU32);

/// One reader inside the gate.
pub struct ReadPass<'a>(&'a ReadGate);

impl ReadGate {
    /// Closed: nothing is published yet.
    pub const fn new() -> Self {
        Self(AtomicU32::new(CLOSED))
    }

    /// `None` once the gate is closed: the reader goes through the store lock instead.
    pub fn enter(&self) -> Option<ReadPass<'_>> {
        self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |s| (s & CLOSED == 0).then(|| s + 1)).ok()?;
        Some(ReadPass(self))
    }

    pub fn open(&self) {
        self.0.fetch_and(!CLOSED, Ordering::AcqRel);
    }

    /// Admits no further reader, then calls `pause` until those inside have left.
    pub fn close_and_drain(&self, mut pause: impl FnMut()) {
        self.0.fetch_or(CLOSED, Ordering::AcqRel);
        while self.readers() != 0 { pause(); }
    }

    pub fn readers(&self) -> u32 {
        self.0.load(Ordering::Acquire) & !CLOSED
    }
}

impl Default for ReadGate {
    fn default() -> Self { Self::new() }
}

impl Drop for ReadPass<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal::HalError;
    use crate::store::{workspace_len, BlockDevice, PinTable, Store, STORE_BLOCK_SIZE as B};
    use std::sync::{Arc, Barrier, Mutex};
    use std::vec::Vec;

    const BLOCKS: u64 = 64;

    /// A device many threads read at once. `meet` makes each payload read wait for the others:
    /// serialized reads would never finish.
    #[derive(Clone)]
    struct Shared {
        bytes: Arc<Mutex<Vec<u8>>>,
        meet: Option<Arc<Barrier>>,
    }

    impl BlockDevice for Shared {
        fn block_count(&self) -> u64 { BLOCKS }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if let Some(b) = &self.meet { b.wait(); }
            let at = start as usize * B;
            buf.copy_from_slice(&self.bytes.lock().unwrap()[at..at + buf.len()]);
            Ok(())
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            let at = start as usize * B;
            self.bytes.lock().unwrap()[at..at + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    #[test]
    fn pinned_reads_overlap_while_the_store_lock_is_held() {
        const READERS: usize = 4;
        let disk = Shared { bytes: Arc::new(Mutex::new(std::vec![0; BLOCKS as usize * B])), meet: None };
        let mut ws = [0; workspace_len(BLOCKS)];
        let mut store = Store::format(disk.clone(), &mut ws).unwrap();
        store.put_kv(b"key", &[7; 3 * B]).unwrap();
        let snap = store.snapshot_kv(b"key").unwrap();
        let pins = Mutex::new(PinTable::new());
        let id = pins.lock().unwrap().open(snap, 1, b"key").unwrap();
        let gate = ReadGate::new();
        gate.open();
        let store = Mutex::new(store);
        let meet = Arc::new(Barrier::new(READERS));
        // Held across every read below: a reader that wanted it would hang on the barrier.
        let held = store.lock().unwrap();
        std::thread::scope(|s| {
            for _ in 0..READERS {
                s.spawn(|| {
                    let (snap, mount) = pins.lock().unwrap().hold(id).unwrap();
                    assert_eq!(mount, 1);
                    let _pass = gate.enter().unwrap();
                    let mut dev = Shared { meet: Some(meet.clone()), ..disk.clone() };
                    let mut buf = [0; 3 * B];
                    snap.read_blocks(&mut dev, BLOCKS, 0, &mut buf).unwrap();
                    assert!(buf.iter().all(|&b| b == 7));
                    pins.lock().unwrap().dec_reader(id);
                });
            }
        });
        drop(held);
        assert_eq!((gate.readers(), pins.lock().unwrap().get(id).unwrap().readers), (0, 0));
    }

    #[test]
    fn closing_admits_nobody_and_waits_for_the_last_reader() {
        let gate = ReadGate::new();
        assert!(gate.enter().is_none(), "nothing is published yet");
        gate.open();
        let mut inside = std::vec![gate.enter().unwrap(), gate.enter().unwrap()];
        let mut pauses = 0;
        gate.close_and_drain(|| {
            pauses += 1;
            assert!(gate.enter().is_none(), "no reader slips in during the drain");
            inside.pop();
        });
        assert_eq!((pauses, gate.readers()), (2, 0));
        gate.close_and_drain(|| panic!("already drained"));
        gate.open();
        assert!(gate.enter().is_some());
    }
}
