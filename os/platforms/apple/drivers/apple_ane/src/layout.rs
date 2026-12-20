//! Host-side storage arithmetic. The caller chooses the block size pending H16G verification.

pub const ROW_ALIGNMENT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    InvalidGeometry,
    Overflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Element {
    Fp16,
    Fp32,
}

impl Element {
    pub const fn bytes(self) -> usize {
        match self {
            Self::Fp16 => 2,
            Self::Fp32 => 4,
        }
    }
}

/// Logical NCHW stored as `[N, ceil(C / block), H, W, block]`. A block of one
/// gives planar storage. Each physical row includes all lanes and trailing padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TensorLayout {
    shape: [usize; 4],
    block: usize,
    element: Element,
    row_stride: usize,
    block_stride: usize,
    batch_stride: usize,
    bytes: usize,
}

impl TensorLayout {
    pub fn new(shape: [usize; 4], block: usize, element: Element) -> Result<Self, LayoutError> {
        let [n, c, h, w] = shape;
        if block == 0 || shape.contains(&0) {
            return Err(LayoutError::InvalidGeometry);
        }
        let row_stride = w.checked_mul(block)
            .and_then(|v| v.checked_mul(element.bytes()))
            .and_then(|v| v.checked_next_multiple_of(ROW_ALIGNMENT))
            .ok_or(LayoutError::Overflow)?;
        let block_stride = row_stride.checked_mul(h).ok_or(LayoutError::Overflow)?;
        let batch_stride = block_stride.checked_mul(c.div_ceil(block)).ok_or(LayoutError::Overflow)?;
        let bytes = batch_stride.checked_mul(n).ok_or(LayoutError::Overflow)?;
        Ok(Self { shape, block, element, row_stride, block_stride, batch_stride, bytes })
    }

    pub fn row_stride_bytes(&self) -> usize { self.row_stride }
    pub fn byte_len(&self) -> usize { self.bytes }

    pub fn offset_bytes(&self, [n, c, h, w]: [usize; 4]) -> Option<usize> {
        let [batches, channels, height, width] = self.shape;
        if n >= batches || c >= channels || h >= height || w >= width {
            return None;
        }
        // The constructor checked the full padded extent, which bounds each term and the sum.
        Some(n * self.batch_stride + (c / self.block) * self.block_stride + h * self.row_stride
            + (w * self.block + c % self.block) * self.element.bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_sequence_stride_includes_padding() {
        let layout = TensorLayout::new([1, 1280, 1, 1500], 1, Element::Fp16).unwrap();
        assert_eq!(layout.row_stride_bytes(), 3008);
        assert_eq!(layout.row_stride_bytes() / Element::Fp16.bytes(), 1504);
        assert_eq!(layout.byte_len(), 1280 * 3008);
        assert_eq!(layout.offset_bytes([0, 0, 0, 1499]), Some(2998));
        assert_eq!(layout.offset_bytes([0, 0, 0, 1500]), None);
        assert_eq!(layout.offset_bytes([0, 1, 0, 0]), Some(3008));
    }

    #[test]
    fn blocked_channels_interleave_lanes_and_pad_the_tail() {
        let layout = TensorLayout::new([2, 17, 3, 5], 16, Element::Fp16).unwrap();
        assert_eq!(layout.row_stride_bytes(), 192);
        assert_eq!(layout.byte_len(), 2 * 2 * 3 * 192);
        assert_eq!(layout.offset_bytes([0, 15, 0, 0]), Some(30));
        assert_eq!(layout.offset_bytes([0, 0, 0, 1]), Some(32));
        assert_eq!(layout.offset_bytes([1, 16, 2, 4]), Some(11 * 192 + 128));
        assert_eq!(layout.offset_bytes([1, 17, 2, 4]), None);
    }

    #[test]
    fn invalid_or_unrepresentable_extents_are_rejected() {
        let fp16 = |shape, block| TensorLayout::new(shape, block, Element::Fp16);
        assert_eq!(fp16([1, 0, 1, 1], 1), Err(LayoutError::InvalidGeometry));
        assert_eq!(fp16([1; 4], 0), Err(LayoutError::InvalidGeometry));
        for shape in [[1, 1, 1, usize::MAX], [1, 1, 1, usize::MAX / 2], [usize::MAX, 1, 1, 1]] {
            assert_eq!(fp16(shape, 1), Err(LayoutError::Overflow));
        }
    }
}
