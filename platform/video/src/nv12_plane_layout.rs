//! The memory layout check for a CoreVideo 8-bit biplanar 4:2:0 buffer before
//! its planes are copied into a tightly packed NV12 frame.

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
        if self.format != u32::from_be_bytes(*b"420v") && self.format != u32::from_be_bytes(*b"420f") {
            return Err("expected 420v or 420f");
        }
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
        if self.uv.height < height / 2 {
            return Err("UV plane has too few rows");
        }
        if self.y.bytes_per_row < width {
            return Err("Y stride is too short");
        }
        if self.uv.bytes_per_row < width {
            return Err("UV stride is too short");
        }
        Ok(())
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
