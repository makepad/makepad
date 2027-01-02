// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ownership of the current zero-copy encoder source.
use std::sync::{atomic::{AtomicU64, Ordering}, Mutex};

/// Linear DMA `BGRA8888` scanout surface published on every presented frame so zero-copy
/// hardware encoders (`apple_scaler` + `apple_ave` via `hwenc_bridge`) can encode directly
/// from the composited framebuffer without any CPU copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgxPresentedSurface {
    pub phys_addr: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub frame: u64,
    pub present_ns: u64,
    /// The session and window that drew it.
    pub owner: Option<(u32, makepad_hal::Id)>,
}

/// The renderer is the only writer. The resident encoder serializes its DMA reads.
/// A new presentation can replace `latest` while a previous frame is still being read.
pub(super) struct Scanout {
    latest: Mutex<Option<AgxPresentedSurface>>,
    reading: AtomicU64,
}

/// Keeps one linear framebuffer out of the render queue until the encoder returns.
pub struct AgxSurfaceRead<'a> {
    pub surface: AgxPresentedSurface,
    reading: &'a AtomicU64,
}

impl Drop for AgxSurfaceRead<'_> {
    fn drop(&mut self) {
        self.reading.store(0, Ordering::Release);
    }
}

impl Scanout {
    pub(super) const fn new() -> Self {
        Self { latest: Mutex::new(None), reading: AtomicU64::new(0) }
    }

    pub(super) fn try_read(&self) -> Option<AgxSurfaceRead<'_>> {
        let latest = self.latest.try_lock().ok()?;
        let surface = (*latest)?;
        self.reading.compare_exchange(0, surface.phys_addr, Ordering::AcqRel, Ordering::Relaxed).ok()?;
        Some(AgxSurfaceRead { surface, reading: &self.reading })
    }

    pub(super) fn try_draw(&self, pa: u64) -> bool {
        let Ok(mut latest) = self.latest.try_lock() else { return false };
        // Withdraw this generation before the first write, even on a retry. A
        // cancelled draw must never leave the old pixels eligible for capture.
        if latest.is_some_and(|s| s.phys_addr == pa) { *latest = None; }
        self.reading.load(Ordering::Acquire) != pa
    }

    /// The frame shown stays, but it is no window's any more: its session closed, and the next
    /// under that id may have the same windows. Every other use of the lock is as short.
    pub(super) fn disown(&self, session: u32) {
        let mut latest = self.latest.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = &mut *latest { s.owner.take_if(|(sid, _)| *sid == session); }
    }

    /// The display callback only queues the retired buffer. On contention
    /// retain the acquired slot and retry before posting it to the display.
    pub(super) fn try_present(&self, surface: AgxPresentedSurface, queue: impl FnOnce() -> Result<(), String>) -> Result<bool, String> {
        let Ok(mut latest) = self.latest.try_lock() else { return Ok(false) };
        queue()?;
        *latest = Some(surface);
        Ok(true)
    }
}

#[cfg(test)]
mod scanout_tests {
    use super::*;

    #[test]
    fn scanout_read_survives_new_frames_and_excludes_only_its_buffer() {
        let scanout = Scanout::new();
        let a = AgxPresentedSurface { phys_addr: 0x4000, frame: 1, ..Default::default() };
        let b = AgxPresentedSurface { phys_addr: 0x8000, frame: 2, ..a };
        assert!(scanout.try_present(a, || Ok(())).unwrap());
        let read = scanout.try_read().unwrap();
        assert!(scanout.try_draw(b.phys_addr));
        assert!(scanout.try_present(b, || Ok(())).unwrap());
        assert_eq!(read.surface, a);
        assert!(!scanout.try_draw(a.phys_addr));
        assert!(scanout.try_read().is_none());
        drop(read);
        assert!(scanout.try_draw(a.phys_addr));
        assert_eq!(scanout.try_read().unwrap().surface, b);
    }

    #[test]
    fn scanout_retry_withdraws_stale_frame_and_never_waits() {
        let scanout = Scanout::new();
        let mut latest = scanout.latest.lock().unwrap();
        let a = AgxPresentedSurface { phys_addr: 0x4000, frame: 1, ..Default::default() };
        *latest = Some(a);
        assert!(scanout.try_read().is_none());
        assert!(!scanout.try_draw(a.phys_addr));
        assert!(!scanout.try_present(a, || panic!("busy slot was queued")).unwrap());
        drop(latest);
        let read = scanout.try_read().unwrap();
        assert!(!scanout.try_draw(a.phys_addr));
        drop(read);
        assert!(scanout.try_read().is_none());
        assert!(scanout.try_draw(a.phys_addr));
        // A cancelled draw never publishes its partially written buffer.
        assert!(scanout.try_read().is_none());
        assert!(scanout.try_present(a, || Err("rejected".into())).is_err());
        assert!(scanout.try_read().is_none());
        assert!(scanout.try_present(AgxPresentedSurface { frame: 2, ..a }, || Ok(())).unwrap());
        assert_eq!(scanout.try_read().unwrap().surface.frame, 2);
    }
}
