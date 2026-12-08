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
