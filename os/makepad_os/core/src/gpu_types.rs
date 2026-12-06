//! Core ABI types of the "no graphics API" GPU layer (makepad-gpu): raw GPU pointers, small
//! integer handles, inline root data and one command-encoder trait. Zero dependencies, `repr(C)`.

use crate::hal::HalError;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuPtr(pub u64);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexId(pub u32);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplerId(pub u32);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipelineId(pub u32);

impl TexId {
    pub const INVALID: Self = Self(u32::MAX);
}
impl SamplerId {
    pub const INVALID: Self = Self(u32::MAX);
}
impl PipelineId {
    pub const INVALID: Self = Self(u32::MAX);
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimelineSem {
    pub id: u32,
    pub value: u64,
}

/// Inline push constants, at most 128 bytes (NVIDIA QMD constants, Vulkan push constants,
/// AGX/RDNA scalar registers).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootData {
    pub bytes: [u8; 128],
    pub len: u8,
}

impl RootData {
    pub const MAX_BYTES: usize = 128;

    pub const fn empty() -> Self {
        Self { bytes: [0; 128], len: 0 }
    }

    pub fn from_bytes(src: &[u8]) -> Result<Self, HalError> {
        if src.len() > Self::MAX_BYTES {
            return Err(HalError::InvalidArg);
        }
        let mut out = Self::empty();
        out.bytes[..src.len()].copy_from_slice(src);
        out.len = src.len() as u8;
        Ok(out)
    }

    fn push(&mut self, bytes: &[u8]) -> Result<u8, HalError> {
        let offset = (self.len as usize).next_multiple_of(bytes.len());
        if offset + bytes.len() > Self::MAX_BYTES {
            return Err(HalError::OutOfMemory);
        }
        self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        self.len = (offset + bytes.len()) as u8;
        Ok(offset as u8)
    }

    /// Appends at the next 8-byte boundary; returns the offset.
    pub fn push_u64(&mut self, val: u64) -> Result<u8, HalError> {
        self.push(&val.to_le_bytes())
    }

    /// Appends at the next 4-byte boundary; returns the offset.
    pub fn push_u32(&mut self, val: u32) -> Result<u8, HalError> {
        self.push(&val.to_le_bytes())
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadOp {
    Load,
    Clear,
    DontCare,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreOp {
    Store,
    DontCare,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RenderPassDesc {
    pub color_targets: [TexId; 4],
    pub color_count: u8,
    pub depth_target: TexId,
    pub load_ops: [LoadOp; 5],
    pub store_ops: [StoreOp; 5],
    pub clear_rgba: [f32; 4],
    pub clear_depth: f32,
    pub width: u32,
    pub height: u32,
}

pub trait GpuCmdEncoder {
    fn begin_render_pass(&mut self, desc: &RenderPassDesc);
    fn end_render_pass(&mut self);
    fn set_pipeline(&mut self, pipeline: PipelineId);
    fn set_root_data(&mut self, root: &RootData);
    fn draw(&mut self, vertex_count: u32, instance_count: u32, first_vertex: u32, first_instance: u32);
    fn draw_indexed(
        &mut self,
        index_ptr: GpuPtr,
        index_u32: bool,
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        vertex_offset: i32,
        first_instance: u32,
    );
    fn draw_indirect(&mut self, args_ptr: GpuPtr, draw_count: u32, stride: u32);
    fn dispatch(&mut self, groups_x: u32, groups_y: u32, groups_z: u32);
    fn dispatch_indirect(&mut self, args_ptr: GpuPtr);
    fn copy_buffer(&mut self, dst: GpuPtr, src: GpuPtr, bytes: u64);
    fn copy_texture(&mut self, dst: TexId, src: TexId, width: u32, height: u32);
    fn barrier_all(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    fn gpu_types_layout_and_root_data_packing() {
        assert_eq!(size_of::<GpuPtr>(), 8);
        assert_eq!(size_of::<TexId>(), 4);
        assert_eq!(size_of::<SamplerId>(), 4);
        assert_eq!(size_of::<PipelineId>(), 4);
        assert_eq!(size_of::<TimelineSem>(), 16);
        assert_eq!(RootData::MAX_BYTES, 128);
        assert_eq!(align_of::<RootData>(), 16);
        assert_eq!(TexId::INVALID.0, u32::MAX);

        // Natural alignment: a u32, then a u64 at the next 8-byte boundary, then a u32 after it.
        let mut root = RootData::empty();
        assert_eq!(root.push_u32(0x1122_3344), Ok(0));
        assert_eq!(root.push_u64(0x0102_0304_0506_0708), Ok(8), "a u64 is 8-byte aligned");
        assert_eq!(root.push_u32(0xAABB_CCDD), Ok(16), "a u32 packs right after the u64");
        assert_eq!(root.push_u32(7), Ok(20));
        assert_eq!(root.len, 24);
        assert_eq!(&root.bytes[0..4], &0x1122_3344u32.to_le_bytes());
        assert_eq!(&root.bytes[4..8], &[0; 4], "padding stays zero");
        assert_eq!(&root.bytes[8..16], &0x0102_0304_0506_0708u64.to_le_bytes());

        // Exactly 128 bytes fit; one more push overflows and changes nothing.
        let mut full = RootData::empty();
        for i in 0..16u64 {
            assert_eq!(full.push_u64(i), Ok((i * 8) as u8));
        }
        assert_eq!(full.len, 128);
        assert_eq!(full.push_u32(1), Err(HalError::OutOfMemory));
        assert_eq!(full.push_u64(1), Err(HalError::OutOfMemory));
        assert_eq!(full.len, 128);

        assert_eq!(RootData::from_bytes(&[5; 128]).unwrap().len, 128);
        assert_eq!(RootData::from_bytes(&[5; 129]), Err(HalError::InvalidArg));
        assert_eq!(RootData::from_bytes(&[1, 2, 3]).unwrap().bytes[..4], [1, 2, 3, 0]);
    }
}
