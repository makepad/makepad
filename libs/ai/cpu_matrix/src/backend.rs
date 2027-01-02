use crate::{scalar, AccelError, AccelResult, CpuMatrixBackend, StorageEncoding, Q4_0, Q4_K, Q8_0};
use alloc::{vec, vec::Vec};
use makepad_ai_accel::{BackendCapabilities, BackendId, ConvAxis, DeviceId, Precision, UnsupportedReason};

/// Worker-local adapter. Direct entry points do not require constructing it.
pub struct CpuMatrix {
    caps: BackendCapabilities,
}

impl Default for CpuMatrix {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuMatrix {
    pub fn new() -> Self {
        let mut caps = BackendCapabilities::new(DeviceId { backend: BackendId::CpuMatrix, ordinal: 0 });
        caps.name = "CPU matrix".into();
        caps.unified_memory = true;
        caps.matrix_precisions = vec![Precision::F32, Precision::F16, Precision::Bf16];
        Self { caps }
    }
}

impl CpuMatrixBackend for CpuMatrix {
    fn caps(&self) -> &BackendCapabilities { &self.caps }

    fn matmul_nt(&mut self, a: &[f32], b: &[u8], encoding: StorageEncoding,
        mnk: [usize; 3], out: &mut [f32]) -> AccelResult<()> {
        Product::new(a, Weights::Bytes(b, encoding), mnk, out)?.dispatch();
        Ok(())
    }

    /// Input [time, in], filters [out, kernel, in], result [output_time, out].
    fn conv1d_small(&mut self, input: &[f32], weights: &[f32], axis: ConvAxis,
        [time, ic, oc, kernel]: [usize; 4], out: &mut [f32]) -> AccelResult<()> {
        let len = axis.output_len(time, kernel)?;
        let filter = size(kernel, ic)?;
        if ic == 0 || oc == 0 || size(time, ic)? != input.len() ||
            size(oc, filter)? != weights.len() || size(len, oc)? != out.len() {
            return Err(AccelError::InvalidShape);
        }
        // ConvAxis checked the padded span and the full dilated window.
        for (t, row) in out.chunks_exact_mut(oc).enumerate() {
            for (dst, w) in row.iter_mut().zip(weights.chunks_exact(filter)) {
                let mut sum = 0.0;
                for (j, tap) in w.chunks_exact(ic).enumerate() {
                    let pos = t * axis.stride + j * axis.dilation;
                    let Some(x) = pos.checked_sub(axis.pad_before) else { continue };
                    if x >= time { continue }
                    for c in 0..ic { sum += input[x * ic + c] * tap[c] }
                }
                *dst = sum;
            }
        }
        Ok(())
    }
}

/// A [m, k] times the transpose of B [n, k].
pub fn gemm_f32(a: &[f32], b: &[f32], mnk: [usize; 3], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::F32(b), mnk, out)?.dispatch();
    Ok(())
}

/// Constant weights [n, k] arranged once for the matrix unit, for products that repeat.
pub struct PackedF32 {
    n: usize,
    k: usize,
    /// F32 lanes of the panels: `data` is [panel, k, 2 * lanes], zeros past the last weight row.
    /// Zero without a matrix unit: `data` is then [n, k].
    lanes: usize,
    data: Vec<f32>,
}

impl PackedF32 {
    pub fn new(weights: Vec<f32>, n: usize, k: usize) -> AccelResult<Self> {
        if n == 0 || k == 0 || size(n, k)? != weights.len() { return Err(AccelError::InvalidShape) }
        let lanes = crate::detect().svl_bytes / 4;
        if lanes == 0 { return Ok(Self { n, k, lanes, data: weights }) }
        let wide = 2 * lanes;
        let mut data = vec![0.0; size(size(n.div_ceil(wide), wide)?, k)?];
        for (panel, rows) in data.chunks_exact_mut(wide * k).zip(weights.chunks(wide * k)) {
            for (i, row) in rows.chunks_exact(k).enumerate() {
                for (column, value) in panel.chunks_exact_mut(wide).zip(row) { column[i] = *value }
            }
        }
        Ok(Self { n, k, lanes, data })
    }
}

/// `gemm_f32` with packed weights. `scratch` is reused between calls.
pub fn gemm_packed_f32(a: &[f32], b: &PackedF32, scratch: &mut Vec<f32>, out: &mut [f32]) -> AccelResult<()> {
    let (n, k) = (b.n, b.k);
    if b.lanes == 0 { return gemm_f32(a, &b.data, [a.len() / k, n, k], out) }
    if a.is_empty() || a.len() % k != 0 || size(a.len() / k, n)? != out.len() {
        return Err(AccelError::InvalidShape);
    }
    #[cfg(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos"))]
    if crate::sme2::multiply_packed(a, &b.data, [n, k, b.lanes], scratch, out) { return Ok(()) }
    #[cfg(not(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos")))]
    let _ = scratch;
    // This thread cannot use the matrix unit now.
    let wide = 2 * b.lanes;
    for (row, out) in a.chunks_exact(k).zip(out.chunks_exact_mut(n)) {
        for (panel, out) in b.data.chunks_exact(wide * k).zip(out.chunks_mut(wide)) {
            out.fill(0.0);
            for (x, column) in row.iter().zip(panel.chunks_exact(wide)) {
                for (out, w) in out.iter_mut().zip(column) { *out += x * w }
            }
        }
    }
    Ok(())
}

/// F32 activations and IEEE binary16 weight bits, widened before multiplication.
pub fn gemm_f16_acc_f32(a: &[f32], b: &[u16], mnk: [usize; 3], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::F16(b), mnk, out)?.dispatch();
    Ok(())
}

/// One activation row. The length of `out` gives the number of Q8_0 rows.
pub fn gemv_q8_0_f32(a: &[f32], b: &[u8], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::Bytes(b, Q8_0), [1, out.len(), a.len()], out)?.dispatch();
    Ok(())
}

/// One activation row against `out.len()` Q4_0 rows.
pub fn gemv_q4_0_f32(a: &[f32], b: &[u8], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::Bytes(b, Q4_0), [1, out.len(), a.len()], out)?.dispatch();
    Ok(())
}

/// One activation row against `out.len()` Q4_K rows.
pub fn gemv_q4_k_f32(a: &[f32], b: &[u8], out: &mut [f32]) -> AccelResult<()> {
    Product::new(a, Weights::Bytes(b, Q4_K), [1, out.len(), a.len()], out)?.dispatch();
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Weights<'a> {
    F32(&'a [f32]),
    F16(&'a [u16]),
    Bytes(&'a [u8], StorageEncoding),
}

fn size(a: usize, b: usize) -> AccelResult<usize> {
    a.checked_mul(b).ok_or(AccelError::Overflow)
}

impl<'a> Weights<'a> {
    fn checked(self, n: usize, k: usize) -> AccelResult<(Self, usize)> {
        use StorageEncoding::*;
        let (weights, len, stride) = match self {
            Self::F32(b) => (self, b.len(), k),
            Self::F16(b) => (self, b.len(), k),
            Self::Bytes(b, F32) => (self, b.len(), size(k, 4)?),
            Self::Bytes(b, F16 | Bf16) => (self, b.len(), size(k, 2)?),
            Self::Bytes(b, Packed { format, elements, bytes, alignment }) => {
                let canonical = [Q4_0, Q8_0, Q4_K].into_iter().find(|e|
                    matches!(e, Packed { format: id, .. } if *id == format))
                    .ok_or(AccelError::Unsupported(UnsupportedReason::Precision))?;
                if !alignment.is_power_of_two() || bytes % alignment != 0 ||
                    !matches!(canonical, Packed { elements: e, bytes: b, .. } if e == elements && b == bytes) {
                    return Err(AccelError::InvalidLayout);
                }
                let stride = size(k.div_ceil(elements as usize), bytes as usize)?;
                (Self::Bytes(b, canonical), b.len(), stride)
            }
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Precision)),
        };
        if len != size(n, stride)? { return Err(AccelError::InvalidShape) }
        Ok((weights, stride))
    }

    fn row(self, j: usize, stride: usize) -> Self {
        let range = j * stride..(j + 1) * stride;
        match self {
            Self::F32(b) => Self::F32(&b[range]),
            Self::F16(b) => Self::F16(&b[range]),
            Self::Bytes(b, e) => Self::Bytes(&b[range], e),
        }
    }

    #[cfg(any(all(target_arch = "aarch64", target_endian = "little"),
        all(feature = "std", not(makepad_os), target_arch = "x86_64")))]
    pub(crate) fn raw(self) -> (*const u8, StorageEncoding) {
        match self {
            Self::F32(b) => (b.as_ptr().cast(), StorageEncoding::F32),
            Self::F16(b) => (b.as_ptr().cast(), StorageEncoding::F16),
            Self::Bytes(b, encoding) => (b.as_ptr(), encoding),
        }
    }
}

/// Only validated products reach the ISA modules. Each tile reuses decoded
/// weights across R activation rows without a packed scratch matrix.
pub(crate) struct Product<'a> {
    a: &'a [f32],
    b: Weights<'a>,
    mnk: [usize; 3],
    stride: usize,
    out: &'a mut [f32],
}

pub(crate) trait Kernel {
    fn dot<const R: usize>(a: [&[f32]; R], b: Weights<'_>) -> [f32; R];
}

// Keep four independent accumulators at constant register indices. Return
// the first element outside the last complete vector.
#[cfg(any(all(target_arch = "aarch64", target_endian = "little"),
    all(feature = "std", not(makepad_os), target_arch = "x86_64")))]
#[inline(always)]
pub(crate) fn dense_vectors<const W: usize>(k: usize, mut apply: impl FnMut(usize, usize)) -> usize {
    let mut i = 0;
    while i + 4 * W <= k {
        apply(i, 0);
        apply(i + W, 1);
        apply(i + 2 * W, 2);
        apply(i + 3 * W, 3);
        i += 4 * W;
    }
    while i + W <= k {
        apply(i, 0);
        i += W;
    }
    i
}

impl<'a> Product<'a> {
    pub(crate) fn new(a: &'a [f32], b: Weights<'a>, mnk: [usize; 3], out: &'a mut [f32])
        -> AccelResult<Self> {
        let [m, n, k] = mnk;
        if mnk.contains(&0) { return Err(AccelError::InvalidShape) }
        let (b, stride) = b.checked(n, k)?;
        if size(m, k)? != a.len() || size(m, n)? != out.len() {
            return Err(AccelError::InvalidShape);
        }
        Ok(Self { a, b, mnk, stride, out })
    }

    fn dispatch(mut self) {
        #[cfg(all(feature = "std", not(makepad_os), not(relax), target_arch = "aarch64", target_os = "macos"))]
        if crate::sme2::multiply(&mut self) { return }
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        if crate::neon::multiply(&mut self) { return }
        #[cfg(all(feature = "std", not(makepad_os), target_arch = "x86_64"))]
        if crate::x86::multiply(&mut self) { return }
        self.run::<scalar::Scalar>();
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    pub(crate) fn operands(&mut self) -> (&[f32], Weights<'_>, [usize; 3], &mut [f32]) {
        (self.a, self.b, self.mnk, self.out)
    }

    pub(crate) fn run<K: Kernel>(&mut self) {
        let [m, _, _] = self.mnk;
        let mut i = 0;
        while m - i >= 4 {
            self.tile::<K, 4>(i);
            i += 4;
        }
        if m - i >= 2 {
            self.tile::<K, 2>(i);
            i += 2;
        }
        if i < m { self.tile::<K, 1>(i) }
    }

    #[inline]
    fn tile<K: Kernel, const R: usize>(&mut self, i: usize) {
        let [_, n, k] = self.mnk;
        let rows: [_; R] = core::array::from_fn(|r| &self.a[(i + r) * k..(i + r + 1) * k]);
        for j in 0..n {
            let values = K::dot(rows, self.b.row(j, self.stride));
            for r in 0..R { self.out[(i + r) * n + j] = values[r] }
        }
    }
}
