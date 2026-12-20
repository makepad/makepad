#![forbid(unsafe_code)]
//! Charge every tensor, retained constant and dispatch workspace to its
//! context. A cancelled dispatch keeps its charge until it actually retires.

use makepad_web_types::ai::WebNnError;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

pub(crate) fn limit(device_bytes: u64) -> u64 {
    const DEFAULT: u64 = 256 << 20;
    if device_bytes == 0 { return DEFAULT }
    #[cfg(feature = "llm")]
    let reserve = makepad_ai_llm::ui_reserve_bytes();
    #[cfg(not(feature = "llm"))]
    let reserve = 0;
    DEFAULT.min(device_bytes.saturating_sub(reserve) / 4)
}

pub(crate) struct Budget {
    limit: u64,
    used: AtomicU64,
    total: Arc<AtomicU64>,
}

pub(crate) struct Charge {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Budget {
    pub fn new(limit: u64, total: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self { limit, used: AtomicU64::new(0), total })
    }

    pub fn reserve(self: &Arc<Self>, bytes: u64) -> Result<Charge, WebNnError> {
        self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(bytes).filter(|&n| n <= self.limit)
        }).map_err(|_| WebNnError::QuotaExceeded)?;
        self.total.fetch_add(bytes, Ordering::Relaxed);
        Ok(Charge { budget: self.clone(), bytes })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.total.fetch_sub(self.bytes, Ordering::Relaxed);
        self.budget.used.fetch_sub(self.bytes, Ordering::Release);
    }
}
