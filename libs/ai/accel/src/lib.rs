//! Worker-side accelerator interfaces. OS scheduling, physical mappings and
//! shader compilation belong to adapters. Only owned requests cross queues.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod cache;
pub mod caps;
pub mod compute;
pub mod fence;
pub mod graph;
pub mod memory;
pub mod qos;
pub mod reference;
pub mod router;

pub use cache::*;
pub use caps::*;
pub use compute::*;
pub use fence::*;
pub use graph::*;
pub use memory::*;
pub use qos::*;
pub use reference::*;
pub use router::*;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsupportedReason {
    Backend,
    Operation,
    Precision,
    Layout,
    Shape,
    PinnedMemory,
    Capture,
    Launch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccelError {
    WouldBlock,
    Unsupported(UnsupportedReason),
    Cancelled,
    InvalidResource,
    InvalidShape,
    InvalidLayout,
    Overflow,
    DeviceLost,
    TargetSpecIncomplete,
}

pub type AccelResult<T> = Result<T, AccelError>;

/// Only Accepted transfers work to the device. WouldBlock permits retry of
/// the entire request. A cancelled request must never restart on another tier.
#[must_use]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubmitOutcome<T> {
    Accepted(T),
    WouldBlock,
    Unsupported(UnsupportedReason),
    Cancelled,
    InvalidResource,
    DeviceLost,
    TargetSpecIncomplete,
}

impl<T> From<AccelError> for SubmitOutcome<T> {
    fn from(error: AccelError) -> Self {
        match error {
            AccelError::WouldBlock => Self::WouldBlock,
            AccelError::Unsupported(why) => Self::Unsupported(why),
            AccelError::Cancelled => Self::Cancelled,
            AccelError::DeviceLost => Self::DeviceLost,
            AccelError::TargetSpecIncomplete => Self::TargetSpecIncomplete,
            AccelError::InvalidResource | AccelError::InvalidLayout |
            AccelError::InvalidShape | AccelError::Overflow => Self::InvalidResource,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn check(&self) -> AccelResult<()> {
        if self.0.load(Ordering::Acquire) { Err(AccelError::Cancelled) } else { Ok(()) }
    }
}
