#[derive(Clone, Copy)]
pub(crate) struct BgraLayout {
    pub format: u32,
    pub planar: bool,
    pub has_base: bool,
    pub bytes_per_row: usize,
    pub data_size: usize,
}

impl BgraLayout {
    /// Checks that a packed BGRA upload fits in the locked pixel buffer.
    pub fn validate(&self, width: usize, height: usize) -> Result<(), &'static str> {
        if self.format != u32::from_be_bytes(*b"BGRA") {
            return Err("expected 32BGRA");
        }
        if self.planar {
            return Err("expected a packed buffer");
        }
        if !self.has_base {
            return Err("null base address");
        }
        let row_bytes = width.checked_mul(4).ok_or("BGRA row size overflow")?;
        if self.bytes_per_row == 0 || self.bytes_per_row < row_bytes {
            return Err("BGRA stride is too short");
        }
        let required = self.bytes_per_row.checked_mul(height).ok_or("BGRA buffer size overflow")?;
        if self.data_size < required {
            return Err("BGRA buffer is too small");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::BgraLayout;

    #[test]
    fn bgra_layout_checks_each_field() {
        let good = BgraLayout {
            format: u32::from_be_bytes(*b"BGRA"),
            planar: false,
            has_base: true,
            bytes_per_row: 8,
            data_size: 16,
        };
        assert!(good.validate(2, 2).is_ok());
        let padded = BgraLayout { bytes_per_row: 12, data_size: 24, ..good };
        assert!(padded.validate(2, 2).is_ok());
        for (field, bad) in [
            ("format", BgraLayout { format: u32::from_be_bytes(*b"ARGB"), ..good }),
            ("planar", BgraLayout { planar: true, ..good }),
            ("base", BgraLayout { has_base: false, ..good }),
            ("row size", BgraLayout { bytes_per_row: 7, ..good }),
            ("buffer size", BgraLayout { data_size: 23, ..padded }),
        ] {
            assert!(bad.validate(2, 2).is_err(), "accepted invalid {field}");
        }
        assert!(good.validate(usize::MAX / 4 + 1, 1).is_err(), "row size overflow");
        assert!(good.validate(2, usize::MAX / 8 + 1).is_err(), "buffer size overflow");
    }
}
