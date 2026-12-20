//! The kernel's open pool file streams (PAL v23 `store_stage_*`), by handle. The table only
//! files [`KvStream`]s: the PAL takes one out for each step, works on it under the store's lock
//! and files it back, so neither lock is held across a copy from the caller.
#![forbid(unsafe_code)]

use super::{KvStream, STORE_MAX_STREAMS};
use crate::abi::PAL_STAGE_STREAMS;

const _: () = assert!(PAL_STAGE_STREAMS <= STORE_MAX_STREAMS);

const EBADF: i32 = 9;
const EAGAIN: i32 = 11;
const EBUSY: i32 = 16;

#[derive(Clone, Debug)]
enum Slot {
    Free,
    /// Filed between steps. `mount` is the store mount it was reserved on.
    Open { handle: u64, mount: u64, stream: KvStream },
    /// Taken out by a write in progress.
    Busy { handle: u64, mount: u64 },
}

#[derive(Clone, Debug)]
pub struct StageTable {
    slots: [Slot; PAL_STAGE_STREAMS],
    next: u64,
}

impl Default for StageTable {
    fn default() -> Self { Self::new() }
}

impl StageTable {
    pub const fn new() -> Self {
        Self { slots: [const { Slot::Free }; PAL_STAGE_STREAMS], next: 1 }
    }

    /// Whether another stream may open; the PAL asks before it reserves store blocks.
    pub fn has_room(&self) -> bool {
        self.slots.iter().any(|s| matches!(s, Slot::Free))
    }

    /// Files a new stream and returns its handle. `Err` gives the stream back with -EAGAIN
    /// when every slot is taken.
    pub fn insert(&mut self, stream: KvStream, mount: u64) -> Result<u64, (KvStream, i32)> {
        let Some(slot) = self.slots.iter_mut().find(|s| matches!(s, Slot::Free)) else { return Err((stream, -EAGAIN)) };
        let handle = self.next;
        self.next += 1;
        *slot = Slot::Open { handle, mount, stream };
        Ok(handle)
    }

    /// Takes the stream out for one write and marks its slot busy. -EBADF for an unknown handle,
    /// -EBUSY while another step has it.
    pub fn checkout(&mut self, handle: u64) -> Result<(KvStream, u64), i32> {
        let slot = self.find(handle)?;
        match core::mem::replace(slot, Slot::Free) {
            Slot::Open { handle, mount, stream } => {
                *slot = Slot::Busy { handle, mount };
                Ok((stream, mount))
            }
            busy => {
                *slot = busy;
                Err(-EBUSY)
            }
        }
    }

    /// Files a checked-out stream back after its write. `Err` gives it back when its slot went
    /// meanwhile (the process exited): the caller discards it.
    pub fn checkin(&mut self, handle: u64, stream: KvStream) -> Result<(), KvStream> {
        match self.find(handle) {
            Ok(slot) => match *slot {
                Slot::Busy { handle, mount } => {
                    *slot = Slot::Open { handle, mount, stream };
                    Ok(())
                }
                _ => Err(stream),
            },
            Err(_) => Err(stream),
        }
    }

    /// No stream is open.
    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(|s| matches!(s, Slot::Free))
    }

    /// Frees the slot of a checked-out stream whose write failed: the PAL discards it.
    pub fn drop_busy(&mut self, handle: u64) {
        if let Ok(slot) = self.find(handle) {
            if matches!(slot, Slot::Busy { .. }) { *slot = Slot::Free; }
        }
    }

    /// Removes the stream to close it. -EBADF for an unknown handle, -EBUSY while a write has it.
    pub fn remove(&mut self, handle: u64) -> Result<(KvStream, u64), i32> {
        let slot = self.find(handle)?;
        match core::mem::replace(slot, Slot::Free) {
            Slot::Open { mount, stream, .. } => Ok((stream, mount)),
            busy => {
                *slot = busy;
                Err(-EBUSY)
            }
        }
    }

    /// Removes any filed stream, for discarding every stream of an exiting process. A busy slot
    /// is freed too: the write that holds its stream finds the slot gone and discards it.
    pub fn take_any(&mut self) -> Option<(KvStream, u64)> {
        for slot in &mut self.slots {
            match core::mem::replace(slot, Slot::Free) {
                Slot::Open { mount, stream, .. } => return Some((stream, mount)),
                Slot::Busy { .. } | Slot::Free => {}
            }
        }
        None
    }

    fn find(&mut self, handle: u64) -> Result<&mut Slot, i32> {
        self.slots.iter_mut().find(|s| match s {
            Slot::Open { handle: h, .. } | Slot::Busy { handle: h, .. } => *h == handle,
            Slot::Free => false,
        }).ok_or(-EBADF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{workspace_len, Store, STORE_BLOCK_SIZE as B};
    use std::vec;

    #[test]
    fn streams_are_filed_by_handle_and_taken_out_one_step_at_a_time() {
        let mut ws = vec![0; workspace_len(64)];
        let mut disk = vec![0; 64 * B];
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        let mut table = StageTable::new();
        let mut handles = vec![];
        for i in 0..PAL_STAGE_STREAMS {
            assert!(table.has_room());
            let stream = store.begin_kv_stream(std::format!("/cache/code/{i}").as_bytes(), B as u64).unwrap();
            handles.push(table.insert(stream, 7).unwrap());
        }
        assert!(!table.has_room());
        let extra = store.begin_kv_stream(b"/cache/code/extra", 0).unwrap();
        let (extra, e) = table.insert(extra, 7).unwrap_err();
        assert_eq!(e, -EAGAIN);
        store.abort_kv_stream(extra);
        let h = handles[2];
        let (mut stream, mount) = table.checkout(h).unwrap();
        assert_eq!((mount, stream.key()), (7, &b"/cache/code/2"[..]));
        assert_eq!(table.checkout(h).map(|_| ()), Err(-EBUSY));
        assert_eq!(table.remove(h).map(|_| ()), Err(-EBUSY));
        store.write_kv_stream_chunk(&mut stream, &[2; B]).unwrap();
        table.checkin(h, stream).unwrap();
        let (stream, _) = table.remove(h).unwrap();
        assert_eq!(stream.written(), B as u64);
        store.finish_kv_stream(stream).unwrap();
        assert_eq!(table.remove(h).map(|_| ()), Err(-EBADF));
        assert_eq!(table.checkout(u64::MAX).map(|_| ()), Err(-EBADF));
        // A failed write drops its slot; an exit discards the rest, even past a busy write.
        let (stream, _) = table.checkout(handles[0]).unwrap();
        table.drop_busy(handles[0]);
        store.abort_kv_stream(stream);
        let (busy, _) = table.checkout(handles[1]).unwrap();
        let mut discarded = 0;
        while let Some((stream, _)) = table.take_any() {
            store.abort_kv_stream(stream);
            discarded += 1;
        }
        assert_eq!(discarded, PAL_STAGE_STREAMS - 3);
        assert!(table.is_empty());
        let busy = table.checkin(handles[1], busy).expect_err("the write in progress discards its stream");
        assert_eq!(table.remove(handles[1]).map(|_| ()), Err(-EBADF));
        store.abort_kv_stream(busy);
        // Every reservation ended: the store opens as many streams again.
        for i in 0..PAL_STAGE_STREAMS {
            let stream = store.begin_kv_stream(std::format!("/cache/code/again{i}").as_bytes(), B as u64).unwrap();
            table.insert(stream, 8).unwrap();
        }
    }
}
