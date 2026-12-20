//! The memory layout check for a CoreVideo biplanar 4:2:0 buffer before
//! its planes are copied into a tightly packed NV12 frame.

/// kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, also called P010.
pub(crate) const P010: u32 = u32::from_be_bytes(*b"x420");

#[derive(Clone, Copy, Default)]
pub(crate) struct Plane {
    pub base: *const u8,
    pub width: usize,
    pub height: usize,
    pub bytes_per_row: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct PlaneLayout {
    pub format: u32,
    pub plane_count: usize,
    pub y: Plane,
    pub uv: Plane,
}

impl PlaneLayout {
    /// Checks the source bytes needed for the tightly packed NV12 copy.
    pub fn validate(&self, width: usize, height: usize) -> Result<(), &'static str> {
        // Video range ('420v') and full range ('420f') share one memory layout.
        let row_bytes = match self.format {
            P010 => width.checked_mul(2).ok_or("P010 row too large")?,
            f if f == u32::from_be_bytes(*b"420v") || f == u32::from_be_bytes(*b"420f") => width,
            _ => return Err("expected 420v, 420f or x420"),
        };
        if self.plane_count != 2 {
            return Err("expected two planes");
        }
        if self.y.base.is_null() {
            return Err("null Y plane");
        }
        if self.uv.base.is_null() {
            return Err("null UV plane");
        }
        if self.y.width < width || self.y.height < height {
            return Err("Y plane dimensions are too small");
        }
        if self.uv.height < height / 2 || self.uv.width < width / 2 {
            return Err("UV plane dimensions are too small");
        }
        if self.y.bytes_per_row < row_bytes {
            return Err("Y stride is too short");
        }
        if self.uv.bytes_per_row < row_bytes {
            return Err("UV stride is too short");
        }
        Ok(())
    }

    /// Round the high ten bits of each P010 component to an 8-bit code.
    /// The caller validates both plane sizes before constructing the slices.
    pub fn p010_to_nv12(&self, y: &[u8], uv: &[u8], w: usize, h: usize, out: &mut Vec<u8>) -> Option<()> {
        let len = w.checked_mul(h.checked_add(h / 2)?)?;
        out.clear();
        out.try_reserve_exact(len).ok()?;
        for (src, stride, rows) in [(y, self.y.bytes_per_row, h), (uv, self.uv.bytes_per_row, h / 2)] {
            for row in 0..rows {
                let offset = row.checked_mul(stride)?;
                let bytes = src.get(offset..offset.checked_add(w.checked_mul(2)?)?)?;
                out.extend(bytes.chunks_exact(2).map(|p| {
                    let code = u16::from_le_bytes([p[0], p[1]]) >> 6;
                    ((code + 2) >> 2).min(255) as u8
                }));
            }
        }
        Some(())
    }
}

#[cfg(target_vendor = "apple")]
impl PlaneLayout {
    /// Reads the layout of a pixel buffer whose base address is locked. Plane
    /// fields are read only when CoreVideo reports exactly two planes.
    pub unsafe fn read(image: makepad_apple_sys::CVImageBufferRef) -> Self {
        use makepad_apple_sys::*;
        let plane_count = CVPixelBufferGetPlaneCount(image);
        let plane = |index| Plane {
            base: CVPixelBufferGetBaseAddressOfPlane(image, index).cast(),
            width: CVPixelBufferGetWidthOfPlane(image, index),
            height: CVPixelBufferGetHeightOfPlane(image, index),
            bytes_per_row: CVPixelBufferGetBytesPerRowOfPlane(image, index),
        };
        let [y, uv] = if plane_count == 2 { [plane(0), plane(1)] } else { [Plane::default(); 2] };
        PlaneLayout { format: CVPixelBufferGetPixelFormatType(image), plane_count, y, uv }
    }
}

#[cfg(test)]
mod tests {
    use super::{Plane, PlaneLayout};

    #[test]
    fn p010_keeps_video_range_and_rounds_fractional_codes() {
        let plane = Plane { base: &0u8, width: 2, height: 2, bytes_per_row: 6 };
        let layout = PlaneLayout { format: super::P010, plane_count: 2, y: plane, uv: plane };
        assert!(layout.validate(2, 2).is_ok());
        assert!(PlaneLayout { uv: Plane { bytes_per_row: 3, ..plane }, ..layout }.validate(2, 2).is_err());
        let bytes = |codes: &[u16]| codes.iter().flat_map(|v| (v << 6).to_le_bytes()).collect::<Vec<_>>();
        let y = bytes(&[64, 940, 0, 65, 66]);
        let uv = bytes(&[512, 960]);
        let mut out = vec![0; 20];
        layout.p010_to_nv12(&y, &uv, 2, 2, &mut out).unwrap();
        assert_eq!(out, [16, 235, 16, 17, 128, 240]);
        assert!(layout.p010_to_nv12(&y[..9], &uv, 2, 2, &mut out).is_none());
    }

    #[test]
    fn nv12_plane_layout_checks_each_field() {
        let base = &0u8 as *const u8;
        let y = Plane { base, width: 8, height: 4, bytes_per_row: 8 };
        let uv = Plane { base, width: 4, height: 2, bytes_per_row: 8 };
        let good = PlaneLayout {
            format: u32::from_be_bytes(*b"420v"),
            plane_count: 2,
            y,
            uv,
        };
        assert!(good.validate(8, 4).is_ok());
        let full_range = PlaneLayout { format: u32::from_be_bytes(*b"420f"), ..good };
        assert!(full_range.validate(8, 4).is_ok(), "rejected full-range 420f");
        for (field, bad) in [
            ("format", PlaneLayout { format: u32::from_be_bytes(*b"444v"), ..good }),
            ("missing plane", PlaneLayout { plane_count: 1, ..good }),
            ("extra plane", PlaneLayout { plane_count: 3, ..good }),
            ("Y base", PlaneLayout { y: Plane { base: std::ptr::null(), ..y }, ..good }),
            ("UV base", PlaneLayout { uv: Plane { base: std::ptr::null(), ..uv }, ..good }),
            ("Y width", PlaneLayout { y: Plane { width: 7, ..y }, ..good }),
            ("Y height", PlaneLayout { y: Plane { height: 3, ..y }, ..good }),
            ("UV height", PlaneLayout { uv: Plane { height: 1, ..uv }, ..good }),
            ("Y stride", PlaneLayout { y: Plane { bytes_per_row: 7, ..y }, ..good }),
            ("UV stride", PlaneLayout { uv: Plane { bytes_per_row: 7, ..uv }, ..good }),
        ] {
            assert!(bad.validate(8, 4).is_err(), "accepted invalid {field}");
        }
    }
}
