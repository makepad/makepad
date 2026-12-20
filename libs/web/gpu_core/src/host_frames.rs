#![forbid(unsafe_code)]

//! The frames a device may sample that another producer made: a decoded video picture, a
//! canvas of another document. A lease token names the frame; this table says what backs it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use makepad_web_types::{GpuError, GpuSurfaceBroker, SurfaceLeaseToken, SurfacePlaneLayout, SurfaceSlotId};

/// One slot of one surface of one broker: what a lease token says of where its frame lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostFrameKey {
    pub context_id: u64,
    pub slot: SurfaceSlotId,
}

impl From<SurfaceLeaseToken> for HostFrameKey {
    fn from(token: SurfaceLeaseToken) -> Self { Self { context_id: token.context_id, slot: token.slot } }
}

/// The matrix coefficients of a Y'CbCr picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum YuvMatrix {
    Bt601,
    #[default]
    Bt709,
    Bt2020,
}

/// How a picture's Y'CbCr codes become R'G'B'.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct YuvColor {
    pub matrix: YuvMatrix,
    /// Codes span the whole range, not 16..235 (luma) and 16..240 (chroma) of 8 bits.
    pub full_range: bool,
}

impl YuvColor {
    /// Rows mapping `(y, cb, cr, 1)` codes of `bits` each, as fractions of the largest code,
    /// to R'G'B'.
    pub fn rows(self, bits: u32) -> [[f32; 4]; 3] {
        let (kr, kb) = match self.matrix {
            YuvMatrix::Bt601 => (0.299, 0.114),
            YuvMatrix::Bt709 => (0.2126, 0.0722),
            YuvMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let (top, unit) = (((1u32 << bits) - 1) as f32, (1u32 << (bits - 8)) as f32);
        let neutral = 128.0 * unit / top;
        let (luma, chroma, black) = if self.full_range { (1.0, 1.0, 0.0) } else {
            (top / (219.0 * unit), top / (224.0 * unit), 16.0 * unit / top)
        };
        let (cr_r, cb_b) = (2.0 * (1.0 - kr) * chroma, 2.0 * (1.0 - kb) * chroma);
        let (cb_g, cr_g) = (-cb_b * kb / kg, -cr_r * kr / kg);
        let row = |cb: f32, cr: f32| [luma, cb, cr, -luma * black - neutral * (cb + cr)];
        [row(0.0, cr_r), row(cb_g, cr_g), row(cb_b, 0.0)]
    }
}

/// What backs the frames of one slot.
#[derive(Clone)]
pub struct HostFrame {
    /// The broker that leases the slot: a draw holds a reader of it until the GPU is done.
    pub broker: Arc<dyn GpuSurfaceBroker>,
    /// The backend's native shared image handle. It never leaves the host.
    pub handle: u64,
    pub width: u32,
    pub height: u32,
    pub layout: SurfacePlaneLayout,
    pub color: YuvColor,
    /// Colour is stored times alpha.
    pub premultiplied: bool,
    /// Alpha carries nothing: the picture is opaque.
    pub opaque: bool,
    /// Rows are stored bottom first.
    pub flip_y: bool,
    /// The content revision of the frame the slot holds.
    pub revision: u64,
}

#[derive(Default)]
struct Table {
    frames: Mutex<HashMap<HostFrameKey, HostFrame>>,
    reads: AtomicUsize,
    retired: AtomicU64,
}

/// The frame table of one GPU backend, shared with its devices.
#[derive(Clone, Default)]
pub struct HostFrames(Arc<Table>);

impl HostFrames {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<HostFrameKey, HostFrame>> {
        self.0.frames.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Says what backs a slot, or what it holds now.
    pub fn publish(&self, key: HostFrameKey, frame: HostFrame) { self.lock().insert(key, frame); }

    /// Moves a slot to the revision of the frame just put into it.
    pub fn set_revision(&self, key: HostFrameKey, revision: u64) {
        if let Some(frame) = self.lock().get_mut(&key) { frame.revision = revision; }
    }

    /// Forgets a slot whose backing went away. Reads already taken keep their slots.
    pub fn retire(&self, key: HostFrameKey) {
        if self.lock().remove(&key).is_some() { self.0.retired.fetch_add(1, Ordering::AcqRel); }
    }

    /// How many slots went away so far: a device drops its views of them when this moves.
    pub fn retirements(&self) -> u64 { self.0.retired.load(Ordering::Acquire) }

    pub fn get(&self, key: HostFrameKey) -> Option<HostFrame> { self.lock().get(&key).cloned() }

    pub fn len(&self) -> usize { self.lock().len() }

    pub fn is_empty(&self) -> bool { self.lock().is_empty() }

    /// Reads devices hold until their GPU work is done. Zero once every queue drained or closed.
    pub fn live_reads(&self) -> usize { self.0.reads.load(Ordering::Acquire) }

    /// Pins the frame `token` names for one GPU read. A token of another frame is refused:
    /// no other frame is sampled in its place.
    pub(crate) fn pin(&self, token: SurfaceLeaseToken) -> Result<(HostFrame, SurfaceRead), GpuError> {
        let frame = self.get(token.into())
            .ok_or_else(|| GpuError::Validation("the lease names no frame of this host".into()))?;
        let reader = frame.broker.acquire_presented_tap(token)
            .map_err(|err| GpuError::Validation(format!("the leased frame is gone: {err:?}")))?;
        self.0.reads.fetch_add(1, Ordering::AcqRel);
        Ok((frame.clone(), SurfaceRead { broker: frame.broker, slot: reader.slot, table: self.0.clone() }))
    }
}

/// One reader of a leased frame. A device's queue keeps it until the frame that sampled it
/// has completed, so the slot is never reused under a pending read.
pub(crate) struct SurfaceRead {
    broker: Arc<dyn GpuSurfaceBroker>,
    slot: SurfaceSlotId,
    table: Arc<Table>,
}

impl Drop for SurfaceRead {
    fn drop(&mut self) {
        let _ = self.broker.release_reader(self.slot, None);
        self.table.reads.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yuv_rows_map_black_white_and_primaries() {
        let apply = |rows: [[f32; 4]; 3], y: f32, cb: f32, cr: f32| rows.map(|r| r[0] * y + r[1] * cb + r[2] * cr + r[3]);
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.003);
        for matrix in [YuvMatrix::Bt601, YuvMatrix::Bt709, YuvMatrix::Bt2020] {
            let video = YuvColor { matrix, full_range: false }.rows(8);
            assert!(near(apply(video, 16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0), [0.0; 3]), "{matrix:?} black");
            assert!(near(apply(video, 235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0), [1.0; 3]), "{matrix:?} white");
            let full = YuvColor { matrix, full_range: true }.rows(8);
            assert!(near(apply(full, 1.0, 128.0 / 255.0, 128.0 / 255.0), [1.0; 3]), "{matrix:?} full-range white");
            let deep = YuvColor { matrix, full_range: false }.rows(10);
            assert!(near(apply(deep, 64.0 / 1023.0, 512.0 / 1023.0, 512.0 / 1023.0), [0.0; 3]), "{matrix:?} 10-bit black");
            assert!(near(apply(deep, 940.0 / 1023.0, 512.0 / 1023.0, 512.0 / 1023.0), [1.0; 3]), "{matrix:?} 10-bit white");
        }
        // BT.709 video-range red is (63, 102, 240).
        let red = apply(YuvColor::default().rows(8), 63.0 / 255.0, 102.0 / 255.0, 240.0 / 255.0);
        assert!(near(red, [1.0, 0.0, 0.0]), "{red:?}");
        // BT.601 video-range blue is (41, 240, 110).
        let blue = apply(YuvColor { matrix: YuvMatrix::Bt601, full_range: false }.rows(8), 41.0 / 255.0, 240.0 / 255.0, 110.0 / 255.0);
        assert!(near(blue, [0.0, 0.0, 1.0]), "{blue:?}");
    }
}
