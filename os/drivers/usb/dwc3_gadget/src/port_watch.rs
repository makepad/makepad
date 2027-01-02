//! What a log should tell of the port, and when. Nothing here writes a register.
use core::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortStatus {
    pub configured: bool,
    pub link_up: bool,
    /// 0 while the link is down.
    pub link_mbps: u32,
    pub transfer_errors: u32,
}

/// The status with the controller's own view of the bus. `DSTS` has the speed in [2:0].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortReport {
    pub status: PortStatus,
    pub dsts: u32,
    pub dctl: u32,
}

impl fmt::Display for PortReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let PortStatus { configured, link_up, link_mbps, transfer_errors } = self.status;
        write!(f, "configured={configured} link_up={link_up} mbps={link_mbps} dsts={:#010x} dctl={:#010x} tx_err={transfer_errors}", self.dsts, self.dctl)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum News {
    Changed,
    /// No host has configured the port within [`PortWatch::PATIENCE_NS`]. Comes once at most.
    StillUnconfigured,
}

/// Picks the moments worth a line.
#[derive(Clone, Copy, Debug)]
pub struct PortWatch {
    told: PortStatus,
    told_ns: u64,
    /// When to look whether a host came.
    look_ns: Option<u64>,
}

impl PortWatch {
    pub const PATIENCE_NS: u64 = 3_000_000_000;
    /// A count of errors that grows with every poll makes one line in this time.
    pub const ERRORS_NS: u64 = 1_000_000_000;

    pub const fn new(now_ns: u64) -> Self {
        let told = PortStatus { configured: false, link_up: false, link_mbps: 0, transfer_errors: 0 };
        Self { told, told_ns: now_ns, look_ns: Some(now_ns.saturating_add(Self::PATIENCE_NS)) }
    }

    /// When [`Self::polled`] may have news though the status stays as it is.
    pub fn next_ns(&self, status: PortStatus) -> Option<u64> {
        let errors_ns = (status != self.told).then(|| self.told_ns.saturating_add(Self::ERRORS_NS));
        self.look_ns.into_iter().chain(errors_ns).min()
    }

    pub fn polled(&mut self, now_ns: u64, status: PortStatus) -> Option<News> {
        if status != self.told {
            let only_errors = PortStatus { transfer_errors: self.told.transfer_errors, ..status } == self.told;
            if !only_errors || now_ns.saturating_sub(self.told_ns) >= Self::ERRORS_NS {
                (self.told, self.told_ns) = (status, now_ns);
                return Some(News::Changed);
            }
        }
        self.look_ns.take_if(|at| now_ns >= *at).filter(|_| !status.configured).map(|_| News::StillUnconfigured)
    }
}
