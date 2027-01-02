//! The Ethernet function's frame queues and notifications (USB CDC ECM 1.2). One bulk transfer
//! is one frame without its FCS; a packet shorter than the endpoint's, maybe empty, ends it.
use crate::usb_desc::ECM_CONTROL;
use makepad_os_core::net_proto::{ETH_HDR_LEN, ETH_MAX_FRAME};

/// The longest frame the function announces, and the longest the kernel's raw rings take: one they
/// refuse for its length would hold up all behind it.
pub const MAX_FRAME: usize = ETH_MAX_FRAME;
pub const MIN_FRAME: usize = ETH_HDR_LEN;
/// Frames each queue holds, beside the controller's own ring.
pub const QUEUE_FRAMES: usize = 8;

/// Whole frames in fixed slots. The slot behind the last frame gathers the next one.
pub struct FrameQueue<const N: usize> {
    frames: [[u8; MAX_FRAME]; N],
    lens: [u16; N],
    head: usize,
    count: usize,
    /// Bytes of the unfinished frame so far.
    partial: usize,
    /// The unfinished frame is too long or damaged: drop it once it ends.
    oversize: bool,
    dropped: u32,
}
impl<const N: usize> FrameQueue<N> {
    pub const fn new() -> Self {
        const { assert!(N > 0) };
        Self { frames: [[0; MAX_FRAME]; N], lens: [0; N], head: 0, count: 0, partial: 0, oversize: false, dropped: 0 }
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn is_full(&self) -> bool {
        self.count == N
    }
    /// Frames that were too short, too long or damaged.
    pub fn dropped(&self) -> u32 {
        self.dropped
    }
    pub fn clear(&mut self) {
        (self.head, self.count) = (0, 0);
        self.forget_unfinished()
    }
    /// The rest of the unfinished frame will not come. The whole ones stay.
    pub fn forget_unfinished(&mut self) {
        (self.partial, self.oversize) = (0, false)
    }
    /// The next piece is lost, and the unfinished frame with it. `last` is `Some(true)` on a
    /// trustworthy short packet (ending the frame now), `Some(false)` on a full buffer (more of
    /// this frame still comes), and `None` when the boundary is untrustworthy (keeps discarding
    /// if already mid-frame, or drops a single frame at start).
    pub fn lose_piece(&mut self, last: Option<bool>) {
        match last {
            Some(true) => {
                (self.partial, self.oversize) = (0, false);
                self.dropped = self.dropped.wrapping_add(1);
            }
            Some(false) => {
                (self.partial, self.oversize) = (0, true);
            }
            None => {
                if self.partial != 0 || self.oversize {
                    (self.partial, self.oversize) = (0, true);
                } else {
                    self.dropped = self.dropped.wrapping_add(1);
                }
            }
        }
    }
    /// Takes the next `n` bytes of the unfinished frame, which `fill` writes, and finishes the
    /// frame when they are its `last`. False, and nothing changes, while the queue is full.
    pub fn receive(&mut self, n: usize, last: bool, fill: impl FnOnce(&mut [u8])) -> bool {
        if self.is_full() {
            return false;
        }
        let slot = (self.head + self.count) % N;
        let end = self.partial.checked_add(n);
        match end.and_then(|end| self.frames[slot].get_mut(self.partial..end)) {
            Some(space) if !self.oversize => {
                if n != 0 {
                    fill(space)
                }
                self.partial += n;
            }
            _ => self.oversize = true,
        }
        if last {
            if self.oversize || self.partial < MIN_FRAME {
                self.dropped = self.dropped.wrapping_add(1);
            } else {
                self.lens[slot] = self.partial as u16;
                self.count += 1;
            }
            (self.partial, self.oversize) = (0, false);
        }
        true
    }
    /// Queues a whole frame. False when the queue is full or the length is no frame's.
    pub fn push(&mut self, frame: &[u8]) -> bool {
        (MIN_FRAME..=MAX_FRAME).contains(&frame.len()) && self.receive(frame.len(), true, |slot| slot.copy_from_slice(frame))
    }
    /// Lets `pull` write a frame into a free slot; it answers the length. False when it had none
    /// or no slot is free.
    pub fn pull(&mut self, pull: impl FnOnce(&mut [u8]) -> Option<usize>) -> bool {
        if self.is_full() {
            return false;
        }
        let slot = (self.head + self.count) % N;
        let Some(len) = pull(&mut self.frames[slot]) else { return false };
        if (MIN_FRAME..=MAX_FRAME).contains(&len) {
            self.lens[slot] = len as u16;
            self.count += 1;
        } else {
            self.dropped = self.dropped.wrapping_add(1);
        }
        true
    }
    pub fn front(&self) -> Option<&[u8]> {
        (self.count != 0).then(|| &self.frames[self.head][..usize::from(self.lens[self.head])])
    }
    pub fn pop(&mut self) {
        if self.count != 0 {
            self.head = (self.head + 1) % N;
            self.count -= 1;
        }
    }
}
impl<const N: usize> Default for FrameQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct EthernetQueues {
    /// From the host.
    pub rx: FrameQueue<QUEUE_FRAMES>,
    /// To the host.
    pub tx: FrameQueue<QUEUE_FRAMES>,
}
impl EthernetQueues {
    pub const fn new() -> Self {
        Self { rx: FrameQueue::new(), tx: FrameQueue::new() }
    }
}
impl Default for EthernetQueues {
    fn default() -> Self {
        Self::new()
    }
}

/// The two ends of the link. Both are locally administered and differ in the last bit only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacPair {
    /// Our own interface's.
    pub device: [u8; 6],
    /// The one the host's interface takes, from the function's string descriptor.
    pub host: [u8; 6],
}
impl MacPair {
    /// The same `unit` (a chip serial number) always has the same addresses, so a host keeps its
    /// network settings for it.
    pub const fn from_unit(unit: u64) -> Self {
        // FNV-1a, to spread serial numbers that differ in a few high bits.
        let (bytes, mut hash, mut i) = (unit.to_le_bytes(), 0x811c_9dc5u32, 0);
        while i < bytes.len() {
            hash = (hash ^ bytes[i] as u32).wrapping_mul(0x0100_0193);
            i += 1;
        }
        let [a, b, c, d] = hash.to_le_bytes();
        let last = c ^ d;
        Self { device: [0x02, 0x4d, 0x4b, a, b, last & !1], host: [0x02, 0x4d, 0x4b, a, b, last | 1] }
    }
}

/// What the host asked to receive. Kept for the owner of the port: the link has one listener,
/// which drops what it did not ask for, so frames are not filtered here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PacketFilter(pub u16);
impl PacketFilter {
    pub const PROMISCUOUS: u16 = 1;
    pub const ALL_MULTICAST: u16 = 2;
    pub const DIRECTED: u16 = 4;
    pub const BROADCAST: u16 = 8;
    pub const MULTICAST: u16 = 16;
}

/// `NETWORK_CONNECTION`: the link is up.
pub const CONNECTED: [u8; 8] = [0xa1, 0x00, 1, 0, ECM_CONTROL, 0, 0, 0];

/// `CONNECTION_SPEED_CHANGE`, the same both ways.
pub const fn speed_change(bits_per_second: u32) -> [u8; 16] {
    let [a, b, c, d] = bits_per_second.to_le_bytes();
    [0xa1, 0x2a, 0, 0, ECM_CONTROL, 0, 8, 0, a, b, c, d, a, b, c, d]
}
