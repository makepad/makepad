// SPDX-License-Identifier: MIT OR Apache-2.0
//! One resident input reader can outlive a display backend. Only the active
//! desktop's pump needs a notification when a physical report arrives.

use super::{AgxInputEvent, Arc, Mutex, Ordering};
use std::sync::{atomic::AtomicU32, mpsc::{sync_channel, Receiver, TryRecvError}};

struct Batch {
    events: [AgxInputEvent; 64],
    count: usize,
}

impl Default for Batch {
    fn default() -> Self {
        Self { events: [AgxInputEvent::default(); 64], count: 0 }
    }
}

struct Reader {
    rx: Receiver<Batch>,
    pending: Batch,
    start: usize,
}

#[derive(Clone)]
pub struct AgxInputInbox {
    owner: Arc<AtomicU32>,
    reader: Arc<Mutex<Reader>>,
}

impl AgxInputInbox {
    /// The caller supplies the blocking read on a dedicated worker. Backpressure
    /// leaves further events in the kernel FIFO. The pump always uses try_recv.
    pub fn start(notify: makepad_hal::SessionNotify,
        mut read: impl FnMut(&mut [AgxInputEvent]) -> usize + Send + 'static,
    ) -> std::io::Result<Self> {
        let owner = Arc::new(AtomicU32::new(0));
        let session = owner.clone();
        let (tx, rx) = sync_channel(1);
        std::thread::Builder::new().name("hid-input".into()).spawn(move || {
            loop {
                let mut batch = Batch::default();
                batch.count = read(&mut batch.events).min(batch.events.len());
                if batch.count == 0 || tx.send(batch).is_err() { break; }
                let sid = session.load(Ordering::Acquire);
                if sid != 0 { notify(sid, false); }
            }
        })?;
        let reader = Reader { rx, pending: Batch::default(), start: 0 };
        Ok(Self { owner, reader: Arc::new(Mutex::new(reader)) })
    }

    /// None means the worker ended. Earlier kernels return immediately on
    /// an empty blocking read, so the caller can resume nonblocking reads.
    pub fn drain(&mut self, out: &mut [AgxInputEvent]) -> Option<usize> {
        let Ok(mut r) = self.reader.try_lock() else { return Some(0) };
        let mut n = 0;
        while n < out.len() {
            if r.start == r.pending.count {
                match r.rx.try_recv() {
                    Ok(batch) => { r.pending = batch; r.start = 0; }
                    Err(TryRecvError::Disconnected) if n == 0 => return None,
                    Err(_) => break,
                }
            }
            let take = (r.pending.count - r.start).min(out.len() - n);
            out[n..n+take].copy_from_slice(&r.pending.events[r.start..r.start+take]);
            r.start += take;
            n += take;
        }
        Some(n)
    }

    pub fn set_session(&self, owner: Option<u32>) {
        self.owner.store(owner.unwrap_or(0), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_desktop_wakes_and_partial_drains_preserve_the_tail() {
        let (send, commands) = sync_channel(1);
        let (wake, ready) = sync_channel(1);
        let mut input = AgxInputInbox::start(Arc::new(move |sid, frame| {
            wake.send((sid,frame)).unwrap();
        }), move |events| {
            let Ok(value) = commands.recv() else { return 0 };
            events[0].value = value;
            events[1].value = value + 1;
            2
        }).unwrap();
        let mut one = [AgxInputEvent::default()];
        for sid in [3, 5] {
            input.set_session(Some(sid));
            assert_eq!(input.drain(&mut one), Some(0));
            send.send(sid as i32).unwrap();
            assert_eq!(ready.recv_timeout(Duration::from_millis(500)).unwrap(), (sid,false));
            for value in [sid, sid+1] {
                assert_eq!(input.drain(&mut one), Some(1));
                assert_eq!(one[0].value, value as i32);
            }
        }
    }
}
