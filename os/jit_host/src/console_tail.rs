//! The last 64 KiB a guest wrote to its console, drained from the VM's console channel by a
//! reader thread of its own: what a crash report shows of a guest's last moments.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// How much of a guest's console a crash report keeps.
pub const CONSOLE_TAIL_BYTES: usize = 64 << 10;

pub struct ConsoleTail {
    ring: Arc<Mutex<VecDeque<u8>>>,
    reader: JoinHandle<()>,
}

impl ConsoleTail {
    /// Drains `console` until the VM closes it (its device thread ends), keeping its last
    /// [`CONSOLE_TAIL_BYTES`]; the reader thread ends with it.
    pub fn follow(console: Receiver<Vec<u8>>) -> io::Result<Self> {
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(CONSOLE_TAIL_BYTES)));
        let kept = ring.clone();
        let reader = std::thread::Builder::new().name("guest-console".into()).spawn(move || {
            for chunk in console {
                keep(&mut kept.lock().unwrap_or_else(|e| e.into_inner()), &chunk);
            }
        })?;
        Ok(Self { ring, reader })
    }

    /// The bytes kept so far.
    pub fn snapshot(&self) -> Vec<u8> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect()
    }

    /// Everything the guest wrote before its VM stopped, within the bound: waits for the reader
    /// to drain the closed console. Only once the VM is stopped, or it waits for that.
    pub fn finish(self) -> Vec<u8> {
        let Self { ring, reader } = self;
        let _ = reader.join();
        let kept = ring.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().collect();
        kept
    }
}

/// Appends `chunk` to `ring`, dropping its oldest bytes past [`CONSOLE_TAIL_BYTES`].
pub fn keep(ring: &mut VecDeque<u8>, chunk: &[u8]) {
    let chunk = &chunk[chunk.len().saturating_sub(CONSOLE_TAIL_BYTES)..];
    let over = (ring.len() + chunk.len()).saturating_sub(CONSOLE_TAIL_BYTES);
    ring.drain(..over);
    ring.extend(chunk);
}
