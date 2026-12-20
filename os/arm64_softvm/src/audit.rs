#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditEvent {
    SysregUndef { op0: u8, op1: u8, crn: u8, crm: u8, op2: u8, is_write: bool, pc: u64 },
    VirtioNeedsReset { slot: u8, reason: u8 },
    FsQuotaHit { kind: u8 },
    SnapshotReseeded { generation: u64 },
}

/// Retains the most recent events in chronological order.
pub struct VmAuditRing {
    events: [Option<AuditEvent>; 256],
    head: usize,
    len: usize,
    pub dropped: u64,
}
impl Default for VmAuditRing {
    fn default() -> Self {
        Self { events: [None; 256], head: 0, len: 0, dropped: 0 }
    }
}
impl VmAuditRing {
    pub fn push(&mut self, event: AuditEvent) {
        self.events[(self.head + self.len) % self.events.len()] = Some(event);
        if self.len == self.events.len() {
            self.head = (self.head + 1) % self.events.len();
            self.dropped = self.dropped.saturating_add(1);
        } else {
            self.len += 1;
        }
    }
    pub fn pop(&mut self) -> Option<AuditEvent> {
        if self.len == 0 {
            return None;
        }
        let event = self.events[self.head].take();
        self.head = (self.head + 1) % self.events.len();
        self.len -= 1;
        event
    }
}

/// `AuditEvent::VirtioNeedsReset::reason`: why a virtqueue could not be followed.
pub mod reason {
    /// A ring or a buffer lies outside guest RAM (or wraps the address space).
    pub const QUEUE_MEM: u8 = 1;
    /// A descriptor loop, an index beyond the queue, a readable buffer after a
    /// writable one, a misaligned ring, or an available index too far ahead.
    pub const BAD_CHAIN: u8 = 2;
    /// An indirect descriptor: a feature no device here offers.
    pub const INDIRECT: u8 = 3;
    /// The host could not allocate what the chain needed.
    pub const OUT_OF_MEMORY: u8 = 4;
}

/// `AuditEvent::FsQuotaHit::kind`: which overlay cap a guest write reached.
pub mod quota {
    pub const OVERLAY_BYTES: u8 = 1;
    pub const OVERLAY_INODES: u8 = 2;
}

impl VmAuditRing {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
