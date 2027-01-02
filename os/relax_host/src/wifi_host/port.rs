//! Ethernet frames between the radio's thread and the network stack: two bounded queues, and
//! the link as one atomic word. Neither side ever waits for the other.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};

const EAGAIN: i32 = 11;
/// At the lowest rate a longer transmit queue only adds delay. The stack keeps the rest.
const TO_RADIO: usize = 32;
const TO_STACK: usize = 256;
/// Buffers kept for the frames to come: more than a step of either side has under way.
const KEEP_BUFFERS: usize = 64;
/// Drop oversized allocations instead of pinning them in the frame pool.
const MAX_KEEP_CAPACITY: usize = 4096;
const UP: u64 = 1 << 63;

pub struct Port {
    /// Up, a 15-bit association count, and the station's address.
    link: AtomicU64,
    mbps: AtomicU32,
    /// A frame was refused, and the stack waits for room.
    refused: AtomicBool,
    to_radio: SyncSender<Vec<u8>>,
    to_stack: SyncSender<Vec<u8>>,
    radio_end: Mutex<Option<Receiver<Vec<u8>>>>,
    stack_end: Mutex<Option<Receiver<Vec<u8>>>>,
    stack_work: OnceLock<fn()>,
    /// The emptied buffers of frames either side is done with. Only ever tried, never waited for.
    buffers: Mutex<Vec<Vec<u8>>>,
}

/// The port between this image's radio and its network stack.
pub fn port() -> &'static Port {
    static PORT: OnceLock<Port> = OnceLock::new();
    PORT.get_or_init(Port::new)
}

impl Port {
    pub fn new() -> Self {
        let (to_radio, radio_end) = sync_channel(TO_RADIO);
        let (to_stack, stack_end) = sync_channel(TO_STACK);
        Self {
            link: AtomicU64::new(0),
            mbps: AtomicU32::new(0),
            refused: AtomicBool::new(false),
            to_radio,
            to_stack,
            radio_end: Mutex::new(Some(radio_end)),
            stack_end: Mutex::new(Some(stack_end)),
            stack_work: OnceLock::new(),
            buffers: Mutex::new(Vec::with_capacity(KEEP_BUFFERS)),
        }
    }

    /// An empty buffer for a frame, one that carried another if there is any.
    pub fn buffer(&self) -> Vec<u8> {
        self.buffers.try_lock().ok().and_then(|mut kept| kept.pop()).unwrap_or_default()
    }
    /// Takes back the buffer of a frame that is done with.
    pub fn recycle(&self, mut buffer: Vec<u8>) {
        if buffer.capacity() == 0 || buffer.capacity() > MAX_KEEP_CAPACITY { return; }
        buffer.clear();
        if let Ok(mut kept) = self.buffers.try_lock() {
            if kept.len() < KEEP_BUFFERS { kept.push(buffer); }
        }
    }

    /// The queue only the radio's thread takes from. `None` for a second caller.
    pub fn radio_end(&self) -> Option<Receiver<Vec<u8>>> {
        self.radio_end.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    pub fn stack_end(&self) -> Option<Receiver<Vec<u8>>> {
        self.stack_end.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// `wake` runs on the radio's thread when the stack has something to look at.
    pub fn on_stack_work(&self, wake: fn()) {
        let _ = self.stack_work.set(wake);
    }
    fn wake_stack(&self) {
        if let Some(wake) = self.stack_work.get() { wake(); }
    }

    /// The station's address and which association this is, while there is one.
    pub fn link(&self) -> Option<([u8; 6], u16)> {
        let word = self.link.load(Ordering::Acquire);
        let mac = word.to_be_bytes();
        (word & UP != 0).then(|| ([mac[2], mac[3], mac[4], mac[5], mac[6], mac[7]], (word >> 48) as u16 & 0x7fff))
    }
    pub fn mbps(&self) -> u32 {
        self.mbps.load(Ordering::Relaxed)
    }

    /// One Ethernet frame for the radio: 0, or `-EAGAIN` when its queue is full.
    pub fn send(&self, frame: &[u8]) -> i32 {
        let mut buffer = self.buffer();
        buffer.extend_from_slice(frame);
        let Err(full) = self.to_radio.try_send(buffer) else { return 0 };
        self.refused.store(true, Ordering::SeqCst);
        // The radio may have emptied the queue before it could see the mark.
        match self.to_radio.try_send(match full {
            TrySendError::Full(f) | TrySendError::Disconnected(f) => f,
        }) {
            Ok(()) => 0,
            Err(TrySendError::Full(f) | TrySendError::Disconnected(f)) => {
                self.recycle(f);
                -EAGAIN
            }
        }
    }

    /// The radio took frames off its queue.
    pub fn sent(&self) {
        if self.refused.swap(false, Ordering::SeqCst) { self.wake_stack(); }
    }

    /// Frames for the stack. Returns how many found no room, as on any full receive ring.
    pub fn deliver(&self, frames: impl IntoIterator<Item = Vec<u8>>) -> u64 {
        let (mut any, mut dropped) = (false, 0);
        for frame in frames {
            match self.to_stack.try_send(frame) {
                Ok(()) => any = true,
                Err(TrySendError::Full(f) | TrySendError::Disconnected(f)) => {
                    self.recycle(f);
                    dropped += 1;
                }
            }
        }
        if any { self.wake_stack(); }
        dropped
    }

    pub fn set_up(&self, mac: [u8; 6], mbps: u32) {
        let [a, b, c, d, e, f] = mac;
        let count = (self.link.load(Ordering::Relaxed) >> 48) + 1 & 0x7fff;
        self.mbps.store(mbps, Ordering::Relaxed);
        self.link.store(UP | count << 48 | u64::from_be_bytes([0, 0, a, b, c, d, e, f]), Ordering::Release);
        self.wake_stack();
    }
    pub fn set_down(&self) {
        if self.link.fetch_and(!UP, Ordering::AcqRel) & UP != 0 { self.wake_stack(); }
    }
}

#[test]
fn the_port_never_waits_and_tells_associations_apart() {
    static WAKES: AtomicU32 = AtomicU32::new(0);
    let port = Port::new();
    port.on_stack_work(|| { WAKES.fetch_add(1, Ordering::Relaxed); });
    let (radio, stack) = (port.radio_end().unwrap(), port.stack_end().unwrap());
    assert!(port.radio_end().is_none());
    assert_eq!(port.link(), None);
    port.set_up([2, 0, 0, 0, 0, 9], 6);
    let first = port.link().unwrap();
    assert_eq!((first.0, port.mbps()), ([2, 0, 0, 0, 0, 9], 6));
    port.set_down();
    port.set_down();
    assert_eq!((port.link(), WAKES.load(Ordering::Relaxed)), (None, 2));
    port.set_up([2, 0, 0, 0, 0, 9], 6);
    assert_ne!(port.link().unwrap().1, first.1);

    for i in 0..TO_RADIO { assert_eq!(port.send(&[i as u8]), 0); }
    assert_eq!(port.send(&[0]), -EAGAIN);
    assert_eq!(radio.try_recv().unwrap(), [0]);
    port.sent();
    port.sent();
    assert_eq!((port.send(&[99]), WAKES.load(Ordering::Relaxed)), (0, 4));
    assert_eq!(port.deliver((0..TO_STACK + 3).map(|_| vec![1])), 3);
    // The three without room gave their buffers back.
    assert_eq!([0; 4].map(|_| port.buffer().capacity() > 0), [true, true, true, false]);
    assert_eq!((stack.try_iter().count(), WAKES.load(Ordering::Relaxed)), (TO_STACK, 5));
}
