//! Conservative eligibility for dense, single-plane, half-precision I/O.
//! An eligible layout still needs a real IOSurface and a page-aligned base.
#![forbid(unsafe_code)]
use makepad_ai_accel::{StorageEncoding, TensorSpec};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelBufferIo {
    pub width: usize,
    pub height: usize,
    pub row_bytes: usize,
}

impl PixelBufferIo {
    pub const FORMAT: u32 = u32::from_be_bytes(*b"L00h");

    pub fn layout(spec: &TensorSpec) -> Option<Self> {
        if spec.encoding != StorageEncoding::F16 || !(2..=5).contains(&spec.shape.len()) ||
            *spec != TensorSpec::dense(&spec.shape[..], spec.encoding).ok()? {
            return None;
        }
        let (&width, outer) = spec.shape.split_last()?;
        let row_bytes = width.checked_mul(2)?;
        // This backend shares tightly packed rows only. CoreVideo may
        // choose a larger stride, which is checked again after allocation.
        if !row_bytes.is_multiple_of(64) { return None }
        Some(Self { width, height: outer.iter().product(), row_bytes })
    }

    pub fn accepts(self, format: u32, row_bytes: usize, base: usize, page: usize) -> bool {
        format == Self::FORMAT && row_bytes == self.row_bytes && page.is_power_of_two() &&
            base != 0 && base.is_multiple_of(page)
    }
}
