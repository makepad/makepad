//! The desktop head's newest finished frame, handed from the Mali GPU worker to the screen
//! encoder. The worker never waits for the encoder: it draws into a buffer the encoder neither
//! reads nor may start reading, and the encoder takes a frame without blocking (`try_read`).
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// One finished desktop frame: linear BGRA8888 in physically contiguous DMA memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopFrame {
    /// Bus address; it names the buffer for the read guard.
    pub pa: u64,
    /// The CPU mapping of the same memory.
    pub va: u64,
    pub len: usize,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub frame: u64,
    pub present_ns: u64,
}

pub struct DesktopScanout {
    latest: Mutex<Option<DesktopFrame>>,
    /// The bus address of the buffer the encoder reads, or 0.
    reading: AtomicU64,
    /// The desktop's render size while a desktop head exists (`width << 32 | height`), or 0.
    size: AtomicU64,
    /// How often the encoder has asked for a frame.
    reads: AtomicU64,
}

/// Keeps one desktop buffer out of the render rotation until the encoder is done with it.
pub struct DesktopRead<'a> {
    pub frame: DesktopFrame,
    reading: &'a AtomicU64,
}

impl Drop for DesktopRead<'_> {
    fn drop(&mut self) {
        self.reading.store(0, Ordering::Release);
    }
}

impl Default for DesktopScanout {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopScanout {
    pub const fn new() -> Self {
        Self { latest: Mutex::new(None), reading: AtomicU64::new(0), size: AtomicU64::new(0), reads: AtomicU64::new(0) }
    }

    /// The size the desktop renders at, while there is a desktop head.
    pub fn size(&self) -> Option<[u32; 2]> {
        let packed = self.size.load(Ordering::Acquire);
        (packed != 0).then_some([(packed >> 32) as u32, packed as u32])
    }

    pub fn set_size(&self, size: Option<[u32; 2]>) {
        let packed = size.map_or(0, |[w, h]| (u64::from(w) << 32) | u64::from(h));
        self.size.store(packed, Ordering::Release);
    }

    /// Changes whenever the encoder asks for a frame, whether or not it gets one.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// The newest frame, held until the guard drops. `None` while nothing is published, the
    /// worker is publishing, or another read holds a frame.
    pub fn try_read(&self) -> Option<DesktopRead<'_>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let latest = self.latest.try_lock().ok()?;
        let frame = (*latest)?;
        self.reading.compare_exchange(0, frame.pa, Ordering::AcqRel, Ordering::Relaxed).ok()?;
        Some(DesktopRead { frame, reading: &self.reading })
    }

    /// Before the first write into buffer `pa`: withdraws it if it is the published frame, and
    /// answers whether it may be drawn (the encoder does not read it).
    pub fn begin_draw(&self, pa: u64) -> bool {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        if latest.is_some_and(|f| f.pa == pa) {
            *latest = None;
        }
        self.reading.load(Ordering::Acquire) != pa
    }

    pub fn publish(&self, frame: DesktopFrame) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
    }

    /// Nothing is published (the head closed or changed size).
    pub fn withdraw(&self) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The encoder reads buffer `pa`: it must not be drawn into or freed.
    pub fn is_reading(&self, pa: u64) -> bool {
        self.reading.load(Ordering::Acquire) == pa
    }
}
