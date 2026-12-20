//! The backend owns the mapping table. No public type contains a native address.
use crate::{AccelError, AccelResult, CoherencyMode, DeviceId};
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MemDomain {
    HostCpu,
    HostPinned,
    DeviceLocal,
    UnifiedShared,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheOp {
    None,
    CleanToDevice,
    InvalidateFromDevice,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum StorageEncoding {
    F32, F16, Bf16, F8E4M3, F8E5M2, I8, U8, I32, U32,
    /// An adapter supplies verified block geometry from the owning file format.
    /// Each stride on the innermost axis advances one complete storage block.
    Packed { format: u32, elements: u32, bytes: u32, alignment: u32 },
}

impl StorageEncoding {
    // Logical elements, stored bytes and required alignment per addressable unit.
    fn unit(self) -> AccelResult<(usize, usize, usize)> {
        let bytes = match self {
            Self::F32 | Self::I32 | Self::U32 => 4,
            Self::F16 | Self::Bf16 => 2,
            Self::F8E4M3 | Self::F8E5M2 | Self::I8 | Self::U8 => 1,
            Self::Packed { elements, bytes, alignment, .. } => {
                if elements == 0 || bytes == 0 || !alignment.is_power_of_two() || bytes % alignment != 0 {
                    return Err(AccelError::InvalidLayout);
                }
                return Ok((elements as usize, bytes as usize, alignment as usize));
            }
        };
        Ok((1, bytes, bytes))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ChannelBlock {
    pub axis: usize,
    pub lanes: usize,
}

/// Physical strides in bytes, in logical axis order. A blocked axis counts
/// groups and adds a final lane axis. Padding occupies real storage.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TensorLayout {
    pub strides: Vec<usize>,
    pub channel_block: Option<ChannelBlock>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TensorSpec {
    pub shape: Vec<usize>,
    pub encoding: StorageEncoding,
    pub layout: TensorLayout,
}

pub(crate) fn elements(shape: &[usize]) -> AccelResult<usize> {
    if shape.is_empty() || shape.contains(&0) { return Err(AccelError::InvalidShape) }
    shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d).ok_or(AccelError::Overflow))
}

impl TensorSpec {
    pub fn dense(shape: impl Into<Vec<usize>>, encoding: StorageEncoding) -> AccelResult<Self> {
        let mut spec = Self {
            shape: shape.into(), encoding,
            layout: TensorLayout { strides: Vec::new(), channel_block: None },
        };
        let dims = spec.physical_dims()?;
        let mut stride = encoding.unit()?.1;
        spec.layout.strides = vec![0; dims.len()];
        for (i, &dim) in dims.iter().enumerate().rev() {
            spec.layout.strides[i] = stride;
            stride = stride.checked_mul(dim).ok_or(AccelError::Overflow)?;
        }
        Ok(spec)
    }

    fn physical_dims(&self) -> AccelResult<Vec<usize>> {
        elements(&self.shape)?;
        let mut dims = self.shape.clone();
        if let Some(block) = self.layout.channel_block {
            if block.lanes == 0 || block.axis >= dims.len() { return Err(AccelError::InvalidLayout) }
            dims[block.axis] = dims[block.axis].div_ceil(block.lanes);
            dims.push(block.lanes);
        }
        let count = self.encoding.unit()?.0;
        let inner = dims.last_mut().ok_or(AccelError::InvalidShape)?;
        if *inner % count != 0 { return Err(AccelError::InvalidLayout) }
        *inner /= count;
        Ok(dims)
    }

    /// Reject ambiguous/overlapping spans, including aliases in a transposed view.
    pub fn required_bytes(&self) -> AccelResult<usize> {
        let dims = self.physical_dims()?;
        let (_, mut span, align) = self.encoding.unit()?;
        if dims.len() != self.layout.strides.len() { return Err(AccelError::InvalidLayout) }
        let mut axes: Vec<_> = self.layout.strides.iter().copied().zip(dims).collect();
        axes.sort_unstable();
        for (stride, dim) in axes {
            if stride == 0 || stride % align != 0 || (dim > 1 && stride < span) {
                return Err(AccelError::InvalidLayout);
            }
            span = (dim - 1).checked_mul(stride).and_then(|n| n.checked_add(span))
                .ok_or(AccelError::Overflow)?;
        }
        Ok(span)
    }
}

/// A fresh identity even when a driver reuses the same device, context and
/// timeline numbers after teardown. Exhaustion fails closed instead of wrapping.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct StreamId {
    device: DeviceId,
    context: u64,
    timeline: u64,
    generation: usize,
}

impl StreamId {
    pub(crate) fn new(device: DeviceId, context: u64, timeline: u64) -> AccelResult<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let generation = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| AccelError::Overflow)?;
        Ok(Self { device, context, timeline, generation })
    }

    pub fn device(self) -> DeviceId { self.device }
    pub fn context(self) -> u64 { self.context }
    pub fn timeline(self) -> u64 { self.timeline }
    pub fn generation(self) -> usize { self.generation }

    pub fn check(self, owner: Self) -> AccelResult<()> {
        if self == owner { Ok(()) } else { Err(AccelError::InvalidResource) }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocationInfo {
    pub bytes: usize,
    pub alignment: usize,
    pub domain: MemDomain,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BufferHandle {
    pub(crate) stream: StreamId,
    pub(crate) slot: u64,
    pub(crate) generation: u64,
    pub(crate) info: AllocationInfo,
}

impl BufferHandle {
    pub fn stream(&self) -> StreamId { self.stream }
    pub fn slot(&self) -> u64 { self.slot }
    pub fn generation(&self) -> u64 { self.generation }
    pub fn info(&self) -> AllocationInfo { self.info }

    pub fn check_range(&self, offset: usize, bytes: usize) -> AccelResult<()> {
        if offset > self.info.bytes || bytes > self.info.bytes - offset {
            return Err(AccelError::InvalidResource);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MappingHandle {
    pub(crate) buffer: BufferHandle,
    pub(crate) generation: u64,
    pub(crate) space: u64,
    pub(crate) access: AccessMode,
    pub(crate) coherency: CoherencyMode,
}

impl MappingHandle {
    pub fn buffer(&self) -> &BufferHandle { &self.buffer }
    pub fn generation(&self) -> u64 { self.generation }
    pub fn address_space(&self) -> u64 { self.space }
    pub fn access(&self) -> AccessMode { self.access }
    pub fn coherency(&self) -> CoherencyMode { self.coherency }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TensorView {
    mapping: MappingHandle,
    offset: usize,
    extent: usize,
    spec: TensorSpec,
    access: AccessMode,
}

impl TensorView {
    pub fn new(mapping: MappingHandle, offset: usize, extent: usize, spec: TensorSpec,
        access: AccessMode) -> AccelResult<Self> {
        mapping.buffer.check_range(offset, extent)?;
        if mapping.access == AccessMode::ReadOnly && access == AccessMode::ReadWrite {
            return Err(AccelError::InvalidResource);
        }
        let align = spec.encoding.unit()?.2;
        if !offset.is_multiple_of(align) || mapping.buffer.info.alignment < align || spec.required_bytes()? > extent {
            return Err(AccelError::InvalidLayout);
        }
        Ok(Self { mapping, offset, extent, spec, access })
    }

    pub fn mapping(&self) -> &MappingHandle { &self.mapping }
    pub fn buffer(&self) -> &BufferHandle { &self.mapping.buffer }
    pub fn offset(&self) -> usize { self.offset }
    pub fn extent(&self) -> usize { self.extent }
    pub fn spec(&self) -> &TensorSpec { &self.spec }
    pub fn access(&self) -> AccessMode { self.access }

    pub fn before_dispatch(&self) -> CacheOp {
        match self.mapping.coherency {
            CoherencyMode::HardwareCoherent => CacheOp::None,
            CoherencyMode::ExplicitFlush => CacheOp::CleanToDevice,
        }
    }

    pub fn after_retirement(&self) -> CacheOp {
        match (self.mapping.coherency, self.access) {
            (CoherencyMode::ExplicitFlush, AccessMode::ReadWrite) => CacheOp::InvalidateFromDevice,
            _ => CacheOp::None,
        }
    }
}
