//! The arbiter supplies a fresh slice and outstanding work at each admission
//! boundary, including replay. Accepted work stays charged until retirement.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkloadClass {
    RealtimeAi,
    InteractiveAi,
    BackgroundAi,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DispatchAllowance(u64);

impl DispatchAllowance {
    pub fn new(class_slice_ns: u64, remaining_ns: u64, guard_ns: u64, outstanding_ns: u64) -> Self {
        Self(class_slice_ns.min(remaining_ns.saturating_sub(guard_ns).saturating_sub(outstanding_ns)))
    }

    pub fn nanoseconds(self) -> u64 { self.0 }

    /// Zero means unknown cost or no time left. Split or retry at the next boundary.
    pub fn admits(self, estimated_ns: u64) -> bool {
        estimated_ns != 0 && estimated_ns <= self.0
    }
}
