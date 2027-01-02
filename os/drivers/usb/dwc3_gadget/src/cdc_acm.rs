//! The serial function's byte queues and line settings (USB CDC PSTN 1.2, abstract control model).
use crate::usb_desc::ACM_CONTROL;

/// Bytes each direction holds.
pub const QUEUE_BYTES: usize = 4096;

/// A byte ring that hands out its memory, so that bytes move between it and DMA memory in one copy.
pub struct ByteQueue<const N: usize> {
    bytes: [u8; N],
    start: usize,
    len: usize,
}
impl<const N: usize> ByteQueue<N> {
    pub const fn new() -> Self {
        const { assert!(N > 0) };
        Self { bytes: [0; N], start: 0, len: 0 }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn room(&self) -> usize {
        N - self.len
    }
    pub fn clear(&mut self) {
        (self.start, self.len) = (0, 0)
    }
    /// Takes what fits of `data` and answers how much that was.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.room());
        self.append(n, |at, part| part.copy_from_slice(&data[at..at + part.len()]));
        n
    }
    /// Appends `n` bytes that `fill` writes: called with the offset of each contiguous part.
    /// False, and nothing changes, when they do not fit.
    pub fn append(&mut self, n: usize, mut fill: impl FnMut(usize, &mut [u8])) -> bool {
        if n > self.room() {
            return false;
        }
        let at = (self.start + self.len) % N;
        let first = n.min(N - at);
        if first != 0 {
            fill(0, &mut self.bytes[at..at + first])
        }
        if first != n {
            fill(first, &mut self.bytes[..n - first])
        }
        self.len += n;
        true
    }
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() {
            let part = self.front(out.len() - n);
            if part.is_empty() {
                break;
            }
            let len = part.len();
            out[n..n + len].copy_from_slice(part);
            self.consume(len);
            n += len;
        }
        n
    }
    /// The oldest bytes that lie in one piece, `max` at most.
    pub fn front(&self, max: usize) -> &[u8] {
        let n = self.len.min(max).min(N - self.start);
        &self.bytes[self.start..self.start + n]
    }
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.start = (self.start + n) % N;
        self.len -= n;
    }
}
impl<const N: usize> Default for ByteQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct SerialQueues {
    /// From the host.
    pub rx: ByteQueue<QUEUE_BYTES>,
    /// To the host.
    pub tx: ByteQueue<QUEUE_BYTES>,
}
impl SerialQueues {
    pub const fn new() -> Self {
        Self { rx: ByteQueue::new(), tx: ByteQueue::new() }
    }
}
impl Default for SerialQueues {
    fn default() -> Self {
        Self::new()
    }
}

/// The line settings a host asked for. No wire follows them; they are for whoever reads the port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCoding {
    pub baud: u32,
    /// 0 is one stop bit, 1 one and a half, 2 two.
    pub stop: u8,
    /// None, odd, even, mark, space.
    pub parity: u8,
    pub bits: u8,
}
impl LineCoding {
    pub const BYTES: usize = 7;
    pub const DEFAULT: Self = Self { baud: 115_200, stop: 0, parity: 0, bits: 8 };
    pub const fn to_wire(self) -> [u8; Self::BYTES] {
        let [a, b, c, d] = self.baud.to_le_bytes();
        [a, b, c, d, self.stop, self.parity, self.bits]
    }
    pub fn from_wire(wire: &[u8]) -> Option<Self> {
        let &[a, b, c, d, stop, parity, bits] = wire else { return None };
        (stop <= 2 && parity <= 4 && matches!(bits, 5..=8 | 16))
            .then_some(Self { baud: u32::from_le_bytes([a, b, c, d]), stop, parity, bits })
    }
}

/// `SET_CONTROL_LINE_STATE`: a host raises DTR while a program has the port open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlLines {
    pub dtr: bool,
    pub rts: bool,
}
impl ControlLines {
    pub const fn from_wire(value: u16) -> Self {
        Self { dtr: value & 1 != 0, rts: value & 2 != 0 }
    }
}

/// `SERIAL_STATE` with carrier and DSR up: some hosts block an open until they see the carrier.
pub const SERIAL_READY: [u8; 10] = [0xa1, 0x20, 0, 0, ACM_CONTROL, 0, 2, 0, 3, 0];
