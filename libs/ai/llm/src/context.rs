use std::collections::HashMap;
use std::sync::Arc;

use crate::core::{ggml_pad, InitParams, ScaleMode, TriType, GGML_MEM_ALIGN, GGML_MROPE_SECTIONS};
use crate::mmap::MappedRegion;
use crate::op::{GluOp, Op, Prec, UnaryOp};
use crate::tensor::{
    ggml_row_size_for_type, ggml_type_size_for_type, BufferUsage, Tensor, TensorDesc, TensorId,
    TensorLayout, TensorType,
};

/// Load-time memory placement for a weight tensor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TensorPlacement {
    /// Uploaded to / mapped for GPU execution (default for all models).
    #[default]
    DeviceResident,
    /// Kept strictly in host read-only mmap memory (zero GPU upload).
    HostMmap,
    /// Neither uploaded to GPU nor mapped for execution on this node.
    Skip,
}

/// One read-only memory-mapped backing region attached to a [`Context`].
///
/// `DeviceResident` regions occupy contiguous ranges `[logical_base .. logical_base + len)`
/// below `Context::ro_split()`. `HostMmap` regions carry `logical_base = None` and stay
/// outside the device-visible address space so GPU backends never allocate or upload them.
#[derive(Clone, Debug)]
pub struct RoRegion {
    pub region: Arc<MappedRegion>,
    pub placement: TensorPlacement,
    pub logical_base: Option<usize>,
    pub shard_index: Option<u16>,
}

impl RoRegion {
    pub fn device(region: Arc<MappedRegion>, logical_base: usize, shard_index: Option<u16>) -> Self {
        Self {
            region,
            placement: TensorPlacement::DeviceResident,
            logical_base: Some(logical_base),
            shard_index,
        }
    }

    pub fn host_mmap(region: Arc<MappedRegion>, shard_index: Option<u16>) -> Self {
        Self {
            region,
            placement: TensorPlacement::HostMmap,
            logical_base: None,
            shard_index,
        }
    }

    pub fn len(&self) -> usize {
        self.region.len()
    }

    pub fn is_empty(&self) -> bool {
        self.region.is_empty()
    }

    pub fn logical_end(&self) -> Option<usize> {
        self.logical_base
            .and_then(|base| base.checked_add(self.region.len()))
    }
}

/// Descriptor for a tensor kept exclusively in a host-only `RoRegion`
/// (`TensorPlacement::HostMmap`), outside the GPU logical address space.
#[derive(Clone, Debug)]
pub struct HostMmapTensor {
    pub name: String,
    pub ty: TensorType,
    pub ne: [i64; 4],
    pub n_dims: usize,
    pub row_bytes: usize,
    pub n_rows: usize,
    pub size_bytes: usize,
    pub ro_region_index: usize,
    pub region_offset: usize,
}

impl HostMmapTensor {
    pub fn n_cols(&self) -> usize {
        usize::try_from(self.ne[0]).unwrap_or(0)
    }
}

// Contiguous rows consist of complete GGML blocks. Decode a whole run with
// one dispatch, including IQ3_XXS, IQ2_S and IQ2_XS via the loader codebooks.
fn dequantize_weights(ty: TensorType, bytes: &[u8], out: &mut [f32]) -> Result<(), String> {
    let ggml_ty = ty.ggml_type();
    if makepad_ai_loader::quant::get_rows_ggml_bytes_cpu_into(
        bytes, ggml_ty, out.len(), 1, &[0], out,
    )
    .is_some()
        || makepad_ai_loader::quant_iq::dequantize_row_iq(ggml_ty, bytes, out.len(), out)
    {
        return Ok(());
    }
    Err(format!("cannot dequantize {} weights", ty.name()))
}

#[derive(Clone, Debug)]
pub struct Context {
    mem_size: usize,
    mem_buffer: Vec<u8>,
    /// Read-only memory-mapped regions attached to this context.
    /// `DeviceResident` regions back logical offsets `[0, ro_split())` in order;
    /// `HostMmap` regions stay outside the device logical space (`logical_base = None`).
    /// Shared via Arc so cloning a context never remaps any file.
    ro_regions: Vec<RoRegion>,
    /// Total length of all `DeviceResident` read-only regions (0 when none).
    /// `mem_buffer` backs `[ro_split, mem_size)` and new device tensors allocate past `ro_split`.
    ro_split: usize,
    no_alloc: bool,
    next_data_offset: usize,
    max_tensor_size: usize,
    tensors: Vec<Tensor>,
    name_to_tensor: HashMap<String, TensorId>,
    host_tensors: Vec<HostMmapTensor>,
    name_to_host_tensor: HashMap<String, usize>,
}

impl Context {
    pub fn new(params: InitParams) -> Self {
        let mem_buffer = match params.mem_buffer {
            Some(buffer) => buffer,
            None if params.mem_size > 0 => vec![0; params.mem_size],
            None => Vec::new(),
        };

        let mem_size = params.mem_size.max(mem_buffer.len());

        Self {
            mem_size,
            mem_buffer,
            ro_regions: Vec::new(),
            ro_split: 0,
            no_alloc: params.no_alloc,
            next_data_offset: 0,
            max_tensor_size: 0,
            tensors: Vec::new(),
            name_to_tensor: HashMap::new(),
            host_tensors: Vec::new(),
            name_to_host_tensor: HashMap::new(),
        }
    }

    /// Two-region context: logical offsets [0, region.len()) resolve into
    /// the read-only mapping (weights at their file offsets, placed with
    /// `new_named_tensor_at_offset`), [region.len(), region.len() +
    /// dirty_size) into an owned zeroed arena. The allocator starts at
    /// region.len(), so caches/activations/inputs land in the dirty arena
    /// automatically.
    pub fn new_with_ro_region(ro_region: Arc<MappedRegion>, dirty_size: usize) -> Self {
        let ro_len = ro_region.len();
        Self {
            mem_size: ro_len + dirty_size,
            mem_buffer: vec![0; dirty_size],
            ro_regions: vec![RoRegion::device(ro_region, 0, Some(0))],
            ro_split: ro_len,
            no_alloc: false,
            next_data_offset: ro_len,
            max_tensor_size: 0,
            tensors: Vec::new(),
            name_to_tensor: HashMap::new(),
            host_tensors: Vec::new(),
            name_to_host_tensor: HashMap::new(),
        }
    }

    /// Multi-region context supporting multiple `DeviceResident` shard mappings
    /// and/or `HostMmap` regions. `DeviceResident` regions are assigned contiguous
    /// logical offsets `[0, ro_split())` in the order supplied; `HostMmap` regions
    /// keep `logical_base = None` and do not contribute to `ro_split()` or `mem_size()`.
    pub fn new_with_ro_regions(
        mut ro_regions: Vec<RoRegion>,
        dirty_size: usize,
    ) -> Result<Self, String> {
        let mut ro_split = 0usize;
        for region in &mut ro_regions {
            match region.placement {
                TensorPlacement::DeviceResident => {
                    region.logical_base = Some(ro_split);
                    ro_split = ro_split
                        .checked_add(region.region.len())
                        .ok_or_else(|| "read-only regions total length overflow".to_string())?;
                }
                TensorPlacement::HostMmap => {
                    region.logical_base = None;
                }
                TensorPlacement::Skip => {
                    return Err("cannot attach a Skip region to Context".to_string());
                }
            }
        }
        let mem_size = ro_split
            .checked_add(dirty_size)
            .ok_or_else(|| "context memory size overflow".to_string())?;
        Ok(Self {
            mem_size,
            mem_buffer: vec![0; dirty_size],
            ro_regions,
            ro_split,
            no_alloc: false,
            next_data_offset: ro_split,
            max_tensor_size: 0,
            tensors: Vec::new(),
            name_to_tensor: HashMap::new(),
            host_tensors: Vec::new(),
            name_to_host_tensor: HashMap::new(),
        })
    }

    pub fn reset(&mut self) {
        self.next_data_offset = self.ro_split();
        self.max_tensor_size = 0;
        self.tensors.clear();
        self.name_to_tensor.clear();
        self.host_tensors.clear();
        self.name_to_host_tensor.clear();
    }

    /// Forget every tensor from id `len` on, such as a graph that was built
    /// over the weights and is no longer used. Data placed for them stays.
    pub(crate) fn truncate_tensors(&mut self, len: usize) {
        self.tensors.truncate(len);
        self.name_to_tensor.retain(|_, id| *id < len);
    }

    /// Length of the device-visible read-only region space (0 for single-arena
    /// or host-mmap-only contexts). Logical offsets below this are weight bytes
    /// and must never be written.
    pub fn ro_split(&self) -> usize {
        self.ro_split
    }

    /// Single device-resident read-only mapping when exactly one is attached
    /// (preserves backward compatibility with single-buffer GPU backends).
    pub fn ro_region(&self) -> Option<&Arc<MappedRegion>> {
        let mut device = self.device_ro_regions();
        let first = device.next()?;
        if device.next().is_some() {
            return None;
        }
        Some(&first.region)
    }

    pub fn ro_regions(&self) -> &[RoRegion] {
        &self.ro_regions
    }

    pub fn device_ro_regions(&self) -> impl Iterator<Item = &RoRegion> {
        self.ro_regions
            .iter()
            .filter(|region| region.placement == TensorPlacement::DeviceResident)
    }

    pub fn host_ro_regions(&self) -> impl Iterator<Item = &RoRegion> {
        self.ro_regions
            .iter()
            .filter(|region| region.placement == TensorPlacement::HostMmap)
    }

    /// Attach a host-only read-only mapping (`TensorPlacement::HostMmap`) without
    /// growing `ro_split()` or `mem_size()`. Returns its index in `ro_regions()`.
    pub fn add_host_ro_region(
        &mut self,
        region: Arc<MappedRegion>,
        shard_index: Option<u16>,
    ) -> usize {
        let idx = self.ro_regions.len();
        self.ro_regions.push(RoRegion::host_mmap(region, shard_index));
        idx
    }

    /// Register a tensor backed strictly by a `HostMmap` `RoRegion`.
    /// It is excluded from `tensors()`, `ro_split()`, and `mem_size()` so no GPU
    /// backend uploads or allocates device memory for it.
    pub fn register_host_mmap_tensor(
        &mut self,
        name: impl Into<String>,
        ty: TensorType,
        n_dims: usize,
        ne: &[i64],
        ro_region_index: usize,
        region_offset: usize,
    ) -> Result<usize, String> {
        if n_dims == 0 || n_dims > 4 {
            return Err(format!("invalid host tensor rank {}", n_dims));
        }
        if ne.len() != n_dims {
            return Err(format!("rank {} but got {} extents", n_dims, ne.len()));
        }
        let region = self
            .ro_regions
            .get(ro_region_index)
            .ok_or_else(|| format!("invalid ro_region_index {}", ro_region_index))?;
        if region.placement != TensorPlacement::HostMmap {
            return Err(format!(
                "ro_region {} has placement {:?}, expected HostMmap",
                ro_region_index, region.placement
            ));
        }

        let mut padded_ne = [1_i64; 4];
        for (i, &extent) in ne.iter().enumerate() {
            if extent <= 0 {
                return Err(format!("invalid host tensor extent {} at dim {}", extent, i));
            }
            padded_ne[i] = extent;
        }
        let row_bytes = ggml_row_size_for_type(ty, padded_ne[0])?;
        let n_rows = padded_ne[1..]
            .iter()
            .try_fold(1usize, |acc, &d| {
                usize::try_from(d)
                    .ok()
                    .and_then(|v| acc.checked_mul(v))
            })
            .ok_or_else(|| "host tensor row count overflow".to_string())?;
        let size_bytes = row_bytes
            .checked_mul(n_rows)
            .ok_or_else(|| "host tensor byte length overflow".to_string())?;
        let end = region_offset
            .checked_add(size_bytes)
            .ok_or_else(|| "host tensor byte range overflow".to_string())?;
        if end > region.len() {
            return Err(format!(
                "host tensor range [{}..{}) exceeds mapped region length {}",
                region_offset,
                end,
                region.len()
            ));
        }

        let name = name.into();
        let idx = self.host_tensors.len();
        self.name_to_host_tensor.insert(name.clone(), idx);
        self.host_tensors.push(HostMmapTensor {
            name,
            ty,
            ne: padded_ne,
            n_dims,
            row_bytes,
            n_rows,
            size_bytes,
            ro_region_index,
            region_offset,
        });
        Ok(idx)
    }

    pub fn host_tensors(&self) -> &[HostMmapTensor] {
        &self.host_tensors
    }

    pub fn get_host_tensor(&self, name: &str) -> Option<&HostMmapTensor> {
        self.name_to_host_tensor
            .get(name)
            .and_then(|&idx| self.host_tensors.get(idx))
    }

    pub fn host_mmap_total_bytes(&self) -> usize {
        self.host_tensors
            .iter()
            .map(|tensor| tensor.size_bytes)
            .sum()
    }

    pub fn tensor_placement(&self, name: &str) -> TensorPlacement {
        if self.name_to_tensor.contains_key(name) {
            TensorPlacement::DeviceResident
        } else if self.name_to_host_tensor.contains_key(name) {
            TensorPlacement::HostMmap
        } else {
            TensorPlacement::Skip
        }
    }

    /// Whole raw byte slice of a registered `HostMmap` tensor (zero copy).
    pub fn host_tensor_bytes(&self, name: &str) -> Result<&[u8], String> {
        let tensor = self
            .get_host_tensor(name)
            .ok_or_else(|| format!("missing host-mmap tensor '{}'", name))?;
        let region = self
            .ro_regions
            .get(tensor.ro_region_index)
            .ok_or_else(|| format!("invalid ro_region_index {} for '{}'", tensor.ro_region_index, name))?;
        let end = tensor
            .region_offset
            .checked_add(tensor.size_bytes)
            .ok_or_else(|| format!("host tensor '{}' range overflow", name))?;
        region.region.as_slice().get(tensor.region_offset..end).ok_or_else(|| {
            format!(
                "host tensor '{}' range [{}..{}) is out of mapped region bounds",
                name, tensor.region_offset, end
            )
        })
    }

    /// Zero-copy raw byte slice for one row of a registered `HostMmap` tensor.
    pub fn host_tensor_row_bytes(&self, name: &str, row: usize) -> Result<&[u8], String> {
        let tensor = self
            .get_host_tensor(name)
            .ok_or_else(|| format!("missing host-mmap tensor '{}'", name))?;
        if row >= tensor.n_rows {
            return Err(format!(
                "host tensor '{}' row index {} out of bounds (n_rows={})",
                name, row, tensor.n_rows
            ));
        }
        let bytes = self.host_tensor_bytes(name)?;
        let start = row * tensor.row_bytes;
        Ok(&bytes[start..start + tensor.row_bytes])
    }

    /// Gather raw quantized/unquantized rows from a `HostMmap` tensor into `dst`.
    pub fn gather_host_rows_raw(
        &self,
        name: &str,
        row_indices: &[usize],
        dst: &mut [u8],
    ) -> Result<(), String> {
        let tensor = self
            .get_host_tensor(name)
            .ok_or_else(|| format!("missing host-mmap tensor '{}'", name))?;
        let expected = row_indices
            .len()
            .checked_mul(tensor.row_bytes)
            .ok_or_else(|| format!("host tensor '{}' raw gather size overflow", name))?;
        if dst.len() != expected {
            return Err(format!(
                "host tensor '{}' raw gather length mismatch: got {} expected {}",
                name,
                dst.len(),
                expected
            ));
        }
        if row_indices.is_empty() {
            return Ok(());
        }
        let bytes = self.host_tensor_bytes(name)?;
        let row_bytes = tensor.row_bytes;
        for (i, &row) in row_indices.iter().enumerate() {
            if row >= tensor.n_rows {
                return Err(format!(
                    "host tensor '{}' row index {} out of bounds (n_rows={})",
                    name, row, tensor.n_rows
                ));
            }
            let src_start = row * row_bytes;
            let dst_start = i * row_bytes;
            dst[dst_start..dst_start + row_bytes]
                .copy_from_slice(&bytes[src_start..src_start + row_bytes]);
        }
        Ok(())
    }

    /// Gather and dequantize selected rows of a `HostMmap` tensor into caller-provided `f32` storage.
    pub fn gather_host_rows_f32_into(
        &self,
        name: &str,
        row_indices: &[usize],
        out: &mut [f32],
    ) -> Result<(), String> {
        let tensor = self
            .get_host_tensor(name)
            .ok_or_else(|| format!("missing host-mmap tensor '{}'", name))?;
        let n_cols = tensor.n_cols();
        let expected = row_indices
            .len()
            .checked_mul(n_cols)
            .ok_or_else(|| format!("host tensor '{}' gather length overflow", name))?;
        if out.len() != expected {
            return Err(format!(
                "host tensor '{}' gather length mismatch: got {} expected {}",
                name,
                out.len(),
                expected
            ));
        }
        if row_indices.is_empty() {
            return Ok(());
        }
        let bytes = self.host_tensor_bytes(name)?;
        let row_bytes = tensor.row_bytes;
        for (i, &row) in row_indices.iter().enumerate() {
            if row >= tensor.n_rows {
                return Err(format!(
                    "host tensor '{}' row index {} out of bounds (n_rows={})",
                    name, row, tensor.n_rows
                ));
            }
            let row_start = row * row_bytes;
            let row_src = &bytes[row_start..row_start + row_bytes];
            let row_dst = &mut out[i * n_cols..(i + 1) * n_cols];
            dequantize_weights(tensor.ty, row_src, row_dst)
                .map_err(|err| format!("host tensor '{name}': {err}"))?;
        }
        Ok(())
    }

    /// Gather and dequantize selected rows of a `HostMmap` tensor into a new `Vec<f32>`.
    pub fn gather_host_rows_f32(
        &self,
        name: &str,
        row_indices: &[usize],
    ) -> Result<Vec<f32>, String> {
        let tensor = self
            .get_host_tensor(name)
            .ok_or_else(|| format!("missing host-mmap tensor '{}'", name))?;
        let total = row_indices
            .len()
            .checked_mul(tensor.n_cols())
            .ok_or_else(|| format!("host tensor '{}' gather length overflow", name))?;
        let mut out = vec![0.0_f32; total];
        self.gather_host_rows_f32_into(name, row_indices, &mut out)?;
        Ok(out)
    }

    /// Return the largest contiguous read-only slice starting at `offset < ro_split()`
    /// up to `max_len` bytes without crossing a shard `RoRegion` boundary.
    pub fn ro_chunk_at(&self, offset: usize, max_len: usize) -> Result<&[u8], String> {
        if offset >= self.ro_split {
            return Err(format!(
                "offset {} is outside device read-only space (ro_split={})",
                offset, self.ro_split
            ));
        }
        let region = self
            .device_ro_region_for_offset(offset)
            .ok_or_else(|| format!("no device read-only region covers offset {}", offset))?;
        let base = region.logical_base.expect("device ro region has logical_base");
        let local_start = offset - base;
        let available = region.len() - local_start;
        let chunk_len = max_len.min(available);
        Ok(&region.region.as_slice()[local_start..local_start + chunk_len])
    }

    fn device_ro_region_for_offset(&self, offset: usize) -> Option<&RoRegion> {
        self.device_ro_regions().find(|region| {
            let Some(base) = region.logical_base else {
                return false;
            };
            offset >= base && offset < base.saturating_add(region.len())
        })
    }

    pub fn used_mem(&self) -> usize {
        self.next_data_offset
    }

    pub fn get_no_alloc(&self) -> bool {
        self.no_alloc
    }

    pub fn set_no_alloc(&mut self, no_alloc: bool) {
        self.no_alloc = no_alloc;
    }

    /// The owned arena. For single-arena contexts this is the whole
    /// logical space; for two-region contexts it is only the dirty region
    /// starting at logical offset ro_split() (use `data_at` for
    /// offset-based access).
    pub fn mem_buffer(&self) -> &[u8] {
        &self.mem_buffer
    }

    pub fn mem_buffer_mut(&mut self) -> &mut [u8] {
        &mut self.mem_buffer
    }

    pub fn mem_size(&self) -> usize {
        self.mem_size
    }

    pub fn max_tensor_size(&self) -> usize {
        self.max_tensor_size
    }

    pub fn tensors(&self) -> &[Tensor] {
        &self.tensors
    }

    pub fn tensor(&self, id: TensorId) -> Option<&Tensor> {
        self.tensors.get(id)
    }

    pub fn tensor_mut(&mut self, id: TensorId) -> Option<&mut Tensor> {
        self.tensors.get_mut(id)
    }

    pub fn get_tensor(&self, name: &str) -> Option<TensorId> {
        self.name_to_tensor.get(name).copied()
    }

    pub fn new_buffer(&mut self, nbytes: usize) -> Result<usize, String> {
        let offset = ggml_pad(self.next_data_offset, GGML_MEM_ALIGN);
        let end = offset
            .checked_add(nbytes)
            .ok_or_else(|| "buffer allocation overflow".to_string())?;
        if end > self.mem_size {
            return Err(format!(
                "context buffer too small: need {} bytes, have {} bytes",
                end, self.mem_size
            ));
        }
        self.next_data_offset = end;
        Ok(offset)
    }

    pub fn new_tensor(
        &mut self,
        ty: TensorType,
        n_dims: usize,
        ne: &[i64],
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        if n_dims == 0 || n_dims > 4 {
            return Err(format!("invalid tensor rank {}", n_dims));
        }
        if ne.len() != n_dims {
            return Err(format!("rank {} but got {} extents", n_dims, ne.len()));
        }

        let layout = TensorLayout::for_ggml(ty, ne)?;
        let desc = TensorDesc::new(ty, layout, usage);
        self.push_tensor(Tensor::from_desc(self.tensors.len(), desc), true)
    }

    pub fn new_named_tensor(
        &mut self,
        name: impl Into<String>,
        ty: TensorType,
        n_dims: usize,
        ne: &[i64],
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        if n_dims == 0 || n_dims > 4 {
            return Err(format!("invalid tensor rank {}", n_dims));
        }
        if ne.len() != n_dims {
            return Err(format!("rank {} but got {} extents", n_dims, ne.len()));
        }

        let layout = TensorLayout::for_ggml(ty, ne)?;
        let desc = TensorDesc::new(ty, layout, usage).with_name(name);
        self.push_tensor(Tensor::from_desc(self.tensors.len(), desc), true)
    }

    /// Like `new_named_tensor`, but places the tensor at an EXPLICIT
    /// logical offset inside the read-only region (its file offset in the
    /// mapped gguf) instead of bumping the allocator.
    pub fn new_named_tensor_at_offset(
        &mut self,
        name: impl Into<String>,
        ty: TensorType,
        n_dims: usize,
        ne: &[i64],
        usage: BufferUsage,
        offset: usize,
    ) -> Result<TensorId, String> {
        if n_dims == 0 || n_dims > 4 {
            return Err(format!("invalid tensor rank {}", n_dims));
        }
        if ne.len() != n_dims {
            return Err(format!("rank {} but got {} extents", n_dims, ne.len()));
        }

        let layout = TensorLayout::for_ggml(ty, ne)?;
        let desc = TensorDesc::new(ty, layout, usage).with_name(name);
        let mut tensor = Tensor::from_desc(self.tensors.len(), desc);
        let end = offset
            .checked_add(tensor.nbytes())
            .ok_or_else(|| "tensor byte range overflow".to_string())?;
        if end > self.ro_split() {
            return Err(format!(
                "explicit tensor range [{}..{}) exceeds read-only region {}",
                offset,
                end,
                self.ro_split()
            ));
        }
        if tensor.nbytes() > 0 {
            let region = self.device_ro_region_for_offset(offset).ok_or_else(|| {
                format!(
                    "explicit tensor offset {} does not fall in any device read-only region",
                    offset
                )
            })?;
            let region_end = region.logical_end().ok_or_else(|| {
                "device read-only region end overflow".to_string()
            })?;
            if end > region_end {
                return Err(format!(
                    "explicit tensor range [{}..{}) straddles read-only region boundary {}",
                    offset, end, region_end
                ));
            }
        }
        tensor.data_offset = Some(offset);
        self.push_tensor(tensor, false)
    }

    pub fn new_tensor_1d(
        &mut self,
        ty: TensorType,
        ne0: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.new_tensor(ty, 1, &[ne0], usage)
    }

    pub fn new_tensor_2d(
        &mut self,
        ty: TensorType,
        ne0: i64,
        ne1: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.new_tensor(ty, 2, &[ne0, ne1], usage)
    }

    pub fn new_tensor_3d(
        &mut self,
        ty: TensorType,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.new_tensor(ty, 3, &[ne0, ne1, ne2], usage)
    }

    pub fn new_tensor_4d(
        &mut self,
        ty: TensorType,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        ne3: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.new_tensor(ty, 4, &[ne0, ne1, ne2, ne3], usage)
    }

    pub fn dup_tensor(&mut self, src: TensorId) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let desc = TensorDesc::new(
            tensor.desc.ty,
            tensor.desc.layout.clone(),
            tensor.desc.usage,
        );
        self.push_tensor(Tensor::from_desc(self.tensors.len(), desc), true)
    }

    pub fn import_tensor_alias_from(
        &mut self,
        src_ctx: &Context,
        src: TensorId,
    ) -> Result<TensorId, String> {
        let source = src_ctx
            .tensor(src)
            .ok_or_else(|| format!("invalid source tensor id {}", src))?;
        let mut tensor = Tensor::from_desc(self.tensors.len(), source.desc.clone());
        tensor.ne = source.ne;
        tensor.nb = source.nb;
        tensor.buffer_id = source.buffer_id;
        tensor.data_offset = source.data_offset;
        tensor.extra = source.extra.clone();
        let id = self.push_tensor(tensor, false)?;
        if let Some(offset) = source.data_offset {
            let end = offset
                .checked_add(source.nbytes())
                .ok_or_else(|| format!("tensor {} byte range overflow", src))?;
            self.next_data_offset = self.next_data_offset.max(end);
        }
        Ok(id)
    }

    pub fn view_tensor(&mut self, src: TensorId) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let mut view = Tensor::from_desc(
            self.tensors.len(),
            TensorDesc::new(
                tensor.desc.ty,
                tensor.desc.layout.clone(),
                tensor.desc.usage,
            ),
        );
        view.view_src = Some(src);
        view.view_offs = 0;
        view.buffer_id = tensor.buffer_id;
        view.data_offset = tensor.data_offset;
        self.push_tensor(view, false)
    }

    pub fn set_tensor_name(&mut self, id: TensorId, name: impl Into<String>) -> Result<(), String> {
        let existing = self
            .tensor(id)
            .ok_or_else(|| format!("invalid tensor id {}", id))?
            .name()
            .map(str::to_owned);
        if let Some(existing) = existing {
            self.name_to_tensor.remove(&existing);
        }
        let new_name = {
            let tensor = self
                .tensor_mut(id)
                .ok_or_else(|| format!("invalid tensor id {}", id))?;
            tensor.set_name(name.into());
            tensor.name().map(str::to_owned)
        };
        if let Some(name) = new_name {
            self.name_to_tensor.insert(name, id);
        }
        Ok(())
    }

    pub fn set_tensor_layout(&mut self, id: TensorId, layout: TensorLayout) -> Result<(), String> {
        let tensor = self
            .tensor_mut(id)
            .ok_or_else(|| format!("invalid tensor id {}", id))?;
        tensor.ne = layout.extents4();
        tensor.nb = layout.strides_bytes();
        tensor.desc.layout = layout;
        Ok(())
    }

    /// Drops the process's pages of the device-resident read-only mapping in
    /// `[offset, offset + len)` (a backend that copied them to device memory);
    /// reads fault them back from the file. No-op above `ro_split()` and never
    /// touches `HostMmap` regions.
    pub fn release_ro_pages(&self, offset: usize, len: usize) {
        if len == 0 || offset >= self.ro_split {
            return;
        }
        let end = offset.saturating_add(len).min(self.ro_split);
        for region in self.device_ro_regions() {
            let Some(base) = region.logical_base else {
                continue;
            };
            let region_end = base.saturating_add(region.len());
            let lo = offset.max(base);
            let hi = end.min(region_end);
            if lo < hi {
                region.region.release(lo - base, hi - lo);
            }
        }
    }

    /// Bytes at a logical offset, served from whichever region holds it
    /// (device-resident read-only mapping below ro_split, owned arena above).
    pub fn data_at(&self, offset: usize, len: usize) -> Result<&[u8], String> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| format!("data range [{}..+{}) overflows", offset, len))?;
        let ro_split = self.ro_split();
        if offset < ro_split {
            if end > ro_split {
                return Err(format!(
                    "data range [{}..{}) straddles the read-only region split {}",
                    offset, end, ro_split
                ));
            }
            let region = self
                .device_ro_region_for_offset(offset)
                .ok_or_else(|| {
                    format!(
                        "data range [{}..{}) does not map to a device read-only region",
                        offset, end
                    )
                })?;
            let base = region.logical_base.expect("device ro region has logical_base");
            let region_end = base + region.len();
            if end > region_end {
                return Err(format!(
                    "data range [{}..{}) straddles read-only region boundary {}",
                    offset, end, region_end
                ));
            }
            return region
                .region
                .as_slice()
                .get(offset - base..end - base)
                .ok_or_else(|| {
                    format!(
                        "data range [{}..{}) is out of read-only region bounds",
                        offset, end
                    )
                });
        }
        self.mem_buffer
            .get(offset - ro_split..end - ro_split)
            .ok_or_else(|| format!("data range [{}..{}) is out of bounds", offset, end))
    }

    /// Mutable bytes at a logical offset. Errors for any offset inside the
    /// read-only region: nothing may write weights.
    pub fn data_at_mut(&mut self, offset: usize, len: usize) -> Result<&mut [u8], String> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| format!("data range [{}..+{}) overflows", offset, len))?;
        let ro_split = self.ro_split();
        if offset < ro_split {
            return Err(format!(
                "data range [{}..{}) is inside the read-only weight region (split {})",
                offset, end, ro_split
            ));
        }
        self.mem_buffer
            .get_mut(offset - ro_split..end - ro_split)
            .ok_or_else(|| format!("data range [{}..{}) is out of bounds", offset, end))
    }

    pub fn tensor_data(&self, id: TensorId) -> Result<&[u8], String> {
        let tensor = self
            .tensor(id)
            .ok_or_else(|| format!("invalid tensor id {}", id))?;
        let offset = tensor
            .data_offset
            .ok_or_else(|| format!("tensor {} has no allocated data offset", id))?;
        let nbytes = tensor.nbytes();
        self.data_at(offset, nbytes)
            .map_err(|err| format!("tensor {}: {}", id, err))
    }

    /// Decode flattened rows of a contiguous resident tensor. For stacked
    /// expert weights this lets the CPU oracle read only selected experts.
    pub fn tensor_rows_f32(
        &self,
        id: TensorId,
        rows: std::ops::Range<usize>,
    ) -> Result<Vec<f32>, String> {
        let tensor = self.tensor(id).ok_or_else(|| format!("invalid tensor id {id}"))?;
        if !tensor.is_contiguous() || rows.start > rows.end || rows.end > tensor.nrows() as usize {
            return Err(format!("invalid contiguous row range {rows:?} for tensor {id}"));
        }
        let ty = tensor.desc.ty;
        let row_bytes = ggml_row_size_for_type(ty, tensor.ne[0])?;
        let bytes = self.tensor_data(id)?
            .get(rows.start * row_bytes..rows.end * row_bytes)
            .ok_or_else(|| format!("tensor {id} row data out of bounds"))?;
        let len = rows.len().checked_mul(tensor.ne[0] as usize)
            .ok_or_else(|| format!("tensor {id} row length overflow"))?;
        let mut out = vec![0.0; len];
        dequantize_weights(ty, bytes, &mut out)
            .map_err(|err| format!("tensor {id}: {err}"))?;
        Ok(out)
    }

    pub fn tensor_data_mut(&mut self, id: TensorId) -> Result<&mut [u8], String> {
        let tensor = self
            .tensor(id)
            .ok_or_else(|| format!("invalid tensor id {}", id))?;
        let offset = tensor
            .data_offset
            .ok_or_else(|| format!("tensor {} has no allocated data offset", id))?;
        let nbytes = tensor.nbytes();
        self.data_at_mut(offset, nbytes)
            .map_err(|err| format!("tensor {}: {}", id, err))
    }

    pub fn write_tensor_data(&mut self, id: TensorId, bytes: &[u8]) -> Result<(), String> {
        let dst = self.tensor_data_mut(id)?;
        if dst.len() != bytes.len() {
            return Err(format!(
                "tensor {} byte length mismatch: dst={} src={}",
                id,
                dst.len(),
                bytes.len()
            ));
        }
        dst.copy_from_slice(bytes);
        Ok(())
    }

    pub fn view(
        &mut self,
        src: TensorId,
        ty: TensorType,
        extents: &[i64],
        strides_bytes: &[usize],
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        let usage = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .usage;
        let layout = TensorLayout::from_parts(extents.len(), extents, strides_bytes)?;
        let mut tensor = Tensor::from_desc(self.tensors.len(), TensorDesc::new(ty, layout, usage));
        tensor.op = Op::View;
        tensor.view_src = Some(src);
        tensor.view_offs = offset_bytes;
        tensor.src[0] = Some(src);
        self.push_tensor(tensor, false)
    }

    pub fn view_1d(
        &mut self,
        src: TensorId,
        ne0: i64,
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        let ty = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .ty;
        self.view(
            src,
            ty,
            &[ne0],
            &[ggml_type_size_for_type(ty)],
            offset_bytes,
        )
    }

    pub fn view_2d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        nb1: usize,
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        let ty = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .ty;
        self.view(
            src,
            ty,
            &[ne0, ne1],
            &[ggml_type_size_for_type(ty), nb1],
            offset_bytes,
        )
    }

    pub fn view_3d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        nb1: usize,
        nb2: usize,
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        let ty = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .ty;
        self.view(
            src,
            ty,
            &[ne0, ne1, ne2],
            &[ggml_type_size_for_type(ty), nb1, nb2],
            offset_bytes,
        )
    }

    pub fn view_4d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        ne3: i64,
        nb1: usize,
        nb2: usize,
        nb3: usize,
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        let ty = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .ty;
        self.view(
            src,
            ty,
            &[ne0, ne1, ne2, ne3],
            &[ggml_type_size_for_type(ty), nb1, nb2, nb3],
            offset_bytes,
        )
    }

    pub fn new_view_op_tensor(
        &mut self,
        desc: TensorDesc,
        op: Op,
        src: TensorId,
        offset_bytes: usize,
    ) -> Result<TensorId, String> {
        self.new_view_op_tensor_with_srcs(desc, op, src, offset_bytes, &[src])
    }

    pub fn new_view_op_tensor_with_srcs(
        &mut self,
        desc: TensorDesc,
        op: Op,
        view_src: TensorId,
        offset_bytes: usize,
        srcs: &[TensorId],
    ) -> Result<TensorId, String> {
        let source = self
            .tensor(view_src)
            .ok_or_else(|| format!("invalid tensor id {}", view_src))?;
        let mut tensor = Tensor::from_desc(self.tensors.len(), desc);
        tensor.op = op;
        tensor.view_src = Some(view_src);
        tensor.view_offs = offset_bytes;
        tensor.buffer_id = source.buffer_id;
        tensor.data_offset = source.data_offset;
        for (i, src) in srcs.iter().copied().enumerate() {
            if i >= tensor.src.len() {
                return Err(format!("too many op sources: {}", srcs.len()));
            }
            tensor.src[i] = Some(src);
        }
        self.push_tensor(tensor, false)
    }

    pub fn new_op_tensor(
        &mut self,
        desc: TensorDesc,
        op: Op,
        srcs: &[TensorId],
    ) -> Result<TensorId, String> {
        let mut tensor = Tensor::from_desc(self.tensors.len(), desc);
        tensor.op = op;
        for (i, src) in srcs.iter().copied().enumerate() {
            if i >= tensor.src.len() {
                return Err(format!("too many op sources: {}", srcs.len()));
            }
            tensor.src[i] = Some(src);
        }
        self.push_tensor(tensor, true)
    }

    pub fn unary(
        &mut self,
        a: TensorId,
        unary: UnaryOp,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let src = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let layout = TensorLayout::for_ggml(src.desc.ty, src.desc.layout.extents())?;
        let id =
            self.new_op_tensor(TensorDesc::new(src.desc.ty, layout, usage), Op::Unary, &[a])?;
        self.tensor_mut(id).unwrap().set_unary_op(unary);
        Ok(id)
    }

    pub fn clamp(
        &mut self,
        src: TensorId,
        min: f32,
        max: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, tensor.desc.layout.clone(), usage),
            Op::Clamp,
            &[src],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_f32(4, min);
        tensor.set_op_param_f32(5, max);
        Ok(id)
    }

    pub fn scale(
        &mut self,
        src: TensorId,
        scale: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::Scale,
            &[src],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(1, scale);
        Ok(id)
    }

    fn glu_impl(
        &mut self,
        a: TensorId,
        b: Option<TensorId>,
        glu: GluOp,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let src0 = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?
            .clone();
        let ne = if let Some(b) = b {
            let src1 = self
                .tensor(b)
                .ok_or_else(|| format!("invalid tensor id {}", b))?
                .clone();
            if !src0.are_same_shape(&src1) {
                return Err(format!(
                    "glu split requires matching shapes, got {:?} and {:?}",
                    src0.ne, src1.ne
                ));
            }
            if src0.desc.ty != src1.desc.ty {
                return Err(format!(
                    "glu split requires matching types, got {} and {}",
                    src0.desc.ty.name(),
                    src1.desc.ty.name()
                ));
            }
            src0.ne
        } else {
            if src0.ne[0] % 2 != 0 {
                return Err(format!(
                    "glu requires even dim0 for unsplit input, got {}",
                    src0.ne[0]
                ));
            }
            let mut ne = src0.ne;
            ne[0] /= 2;
            ne
        };
        let layout = TensorLayout::for_ggml(src0.desc.ty, &ne)?;
        let id = if let Some(b) = b {
            self.new_op_tensor(
                TensorDesc::new(src0.desc.ty, layout, usage),
                Op::Glu,
                &[a, b],
            )?
        } else {
            self.new_op_tensor(TensorDesc::new(src0.desc.ty, layout, usage), Op::Glu, &[a])?
        };
        self.tensor_mut(id).unwrap().set_glu_op(glu);
        Ok(id)
    }

    pub fn glu(&mut self, a: TensorId, glu: GluOp, usage: BufferUsage) -> Result<TensorId, String> {
        self.glu_impl(a, None, glu, usage)
    }

    pub fn glu_split(
        &mut self,
        a: TensorId,
        b: TensorId,
        glu: GluOp,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.glu_impl(a, Some(b), glu, usage)
    }

    pub fn binary_like_a(
        &mut self,
        op: Op,
        a: TensorId,
        b: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let src = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let layout = TensorLayout::for_ggml(src.desc.ty, src.desc.layout.extents())?;
        self.new_op_tensor(TensorDesc::new(src.desc.ty, layout, usage), op, &[a, b])
    }

    pub fn mul_mat(
        &mut self,
        a: TensorId,
        b: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let ta = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let tb = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        let ne = [ta.ne[1], tb.ne[1], tb.ne[2], tb.ne[3]];
        let layout = TensorLayout::for_ggml(TensorType::F32, &ne)?;
        self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::MulMat,
            &[a, b],
        )
    }

    pub fn mul_mat_id(
        &mut self,
        as_tensor: TensorId,
        b: TensorId,
        ids: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let as_ref = self
            .tensor(as_tensor)
            .ok_or_else(|| format!("invalid tensor id {}", as_tensor))?;
        let b_ref = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        let ids_ref = self
            .tensor(ids)
            .ok_or_else(|| format!("invalid tensor id {}", ids))?;

        if ids_ref.desc.ty != TensorType::I32 {
            return Err(format!(
                "mul_mat_id ids tensor must be I32, got {}",
                ids_ref.desc.ty.name()
            ));
        }
        if as_ref.is_transposed() {
            return Err("mul_mat_id expert tensor must not be transposed".to_string());
        }
        if b_ref.is_transposed() {
            return Err("mul_mat_id input tensor must not be transposed".to_string());
        }
        if as_ref.ne[3] != 1 {
            return Err(format!(
                "mul_mat_id expert tensor must be 3D, got ne3={}",
                as_ref.ne[3]
            ));
        }
        if b_ref.ne[3] != 1 {
            return Err(format!(
                "mul_mat_id input tensor must be 3D, got ne3={}",
                b_ref.ne[3]
            ));
        }
        if ids_ref.ne[2] != 1 || ids_ref.ne[3] != 1 {
            return Err(format!(
                "mul_mat_id ids tensor must be 2D, got ne2={} ne3={}",
                ids_ref.ne[2], ids_ref.ne[3]
            ));
        }
        if ids_ref.ne[1] != b_ref.ne[2] {
            return Err(format!(
                "mul_mat_id ids rows {} do not match input tokens {}",
                ids_ref.ne[1], b_ref.ne[2]
            ));
        }
        if as_ref.ne[0] != b_ref.ne[0] {
            return Err(format!(
                "mul_mat_id source width mismatch: experts={} input={}",
                as_ref.ne[0], b_ref.ne[0]
            ));
        }
        if ids_ref.ne[0] % b_ref.ne[1] != 0 {
            return Err(format!(
                "mul_mat_id ids expert count {} is not broadcast-compatible with input experts {}",
                ids_ref.ne[0], b_ref.ne[1]
            ));
        }

        let layout = TensorLayout::for_ggml(
            TensorType::F32,
            &[as_ref.ne[1], ids_ref.ne[0], b_ref.ne[2], 1],
        )?;
        self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::MulMatId,
            &[as_tensor, b, ids],
        )
    }

    pub fn add_id(
        &mut self,
        a: TensorId,
        b: TensorId,
        ids: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let a_ref = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let b_ref = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        let ids_ref = self
            .tensor(ids)
            .ok_or_else(|| format!("invalid tensor id {}", ids))?;

        if ids_ref.desc.ty != TensorType::I32 {
            return Err(format!(
                "add_id ids tensor must be I32, got {}",
                ids_ref.desc.ty.name()
            ));
        }
        if a_ref.ne[0] != b_ref.ne[0] {
            return Err(format!(
                "add_id width mismatch: lhs={} rhs={}",
                a_ref.ne[0], b_ref.ne[0]
            ));
        }
        if a_ref.ne[1] != ids_ref.ne[0] {
            return Err(format!(
                "add_id lhs dim1 {} does not match ids dim0 {}",
                a_ref.ne[1], ids_ref.ne[0]
            ));
        }
        if a_ref.ne[2] != ids_ref.ne[1] {
            return Err(format!(
                "add_id lhs dim2 {} does not match ids dim1 {}",
                a_ref.ne[2], ids_ref.ne[1]
            ));
        }

        self.new_op_tensor(
            TensorDesc::new(a_ref.desc.ty, a_ref.desc.layout.clone(), usage),
            Op::AddId,
            &[a, b, ids],
        )
    }

    pub fn concat(
        &mut self,
        a: TensorId,
        b: TensorId,
        dim: usize,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let ta = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let tb = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        let rank = ta.desc.layout.rank().max(tb.desc.layout.rank());
        if dim >= 4 {
            return Err(format!("concat dimension {} exceeds ggml rank 4", dim));
        }
        if dim >= rank {
            return Err(format!(
                "concat dimension {} exceeds tensor rank {}",
                dim, rank
            ));
        }
        if ta.desc.ty != tb.desc.ty {
            return Err(format!(
                "concat requires matching types, got {} and {}",
                ta.desc.ty.name(),
                tb.desc.ty.name()
            ));
        }
        let mut ne = ta.ne;
        for (idx, (&ea, &eb)) in ta.ne[..rank].iter().zip(tb.ne[..rank].iter()).enumerate() {
            if idx == dim {
                ne[idx] = ea
                    .checked_add(eb)
                    .ok_or_else(|| "concat extent overflow".to_string())?;
            } else if ea != eb {
                return Err(format!(
                    "concat requires matching extent at dim {}: {} vs {}",
                    idx, ea, eb
                ));
            }
        }
        let layout = TensorLayout::for_ggml(ta.desc.ty, &ne[..rank])?;
        let id = self.new_op_tensor(
            TensorDesc::new(ta.desc.ty, layout, usage),
            Op::Concat,
            &[a, b],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_i32(0, dim as i32);
        Ok(id)
    }

    pub fn reshape(&mut self, src: TensorId, extents: &[i64]) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, extents)?;
        self.new_view_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, tensor.desc.usage),
            Op::Reshape,
            src,
            0,
        )
    }

    pub fn cpy(
        &mut self,
        src: TensorId,
        dst: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let src_tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let dst_tensor = self
            .tensor(dst)
            .ok_or_else(|| format!("invalid tensor id {}", dst))?;
        if src_tensor.nelements() != dst_tensor.nelements() {
            return Err(format!(
                "cpy requires matching element counts, got {} and {}",
                src_tensor.nelements(),
                dst_tensor.nelements()
            ));
        }
        let desc = TensorDesc::new(dst_tensor.desc.ty, dst_tensor.desc.layout.clone(), usage);
        self.new_view_op_tensor_with_srcs(desc, Op::Cpy, dst, 0, &[src, dst])
    }

    pub fn cont(&mut self, src: TensorId) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.new_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?,
                tensor.desc.usage,
            ),
            Op::Cont,
            &[src],
        )
    }

    pub fn cont_2d(&mut self, src: TensorId, ne0: i64, ne1: i64) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.new_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                TensorLayout::for_ggml(tensor.desc.ty, &[ne0, ne1])?,
                tensor.desc.usage,
            ),
            Op::Cont,
            &[src],
        )
    }

    pub fn cont_3d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.new_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                TensorLayout::for_ggml(tensor.desc.ty, &[ne0, ne1, ne2])?,
                tensor.desc.usage,
            ),
            Op::Cont,
            &[src],
        )
    }

    pub fn cont_4d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        ne3: i64,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.new_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                TensorLayout::for_ggml(tensor.desc.ty, &[ne0, ne1, ne2, ne3])?,
                tensor.desc.usage,
            ),
            Op::Cont,
            &[src],
        )
    }

    pub fn permute(&mut self, src: TensorId, axes: [usize; 4]) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let mut extents = [0_i64; 4];
        let mut strides = [0_usize; 4];
        let mut seen = [false; 4];
        for (src_idx, &dst_idx) in axes.iter().enumerate() {
            if dst_idx >= 4 {
                return Err(format!(
                    "permute axis {} exceeds ggml rank for tensor '{}'",
                    dst_idx,
                    tensor.name().unwrap_or("<unnamed>"),
                ));
            }
            if seen[dst_idx] {
                return Err(format!(
                    "permute axis {} is duplicated for tensor '{}'",
                    dst_idx,
                    tensor.name().unwrap_or("<unnamed>"),
                ));
            }
            seen[dst_idx] = true;
            extents[dst_idx] = tensor.ne[src_idx];
            strides[dst_idx] = tensor.nb[src_idx];
        }
        let layout = TensorLayout::from_parts(4, &extents, &strides)?;
        self.new_view_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, tensor.desc.usage),
            Op::Permute,
            src,
            0,
        )
    }

    pub fn transpose(&mut self, src: TensorId) -> Result<TensorId, String> {
        self.permute(src, [1, 0, 2, 3]).map(|id| {
            let tensor = self.tensor_mut(id).unwrap();
            tensor.op = Op::Transpose;
            id
        })
    }

    pub fn repeat(
        &mut self,
        src: TensorId,
        shape_of: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let target = self
            .tensor(shape_of)
            .ok_or_else(|| format!("invalid tensor id {}", shape_of))?;
        self.new_op_tensor(
            TensorDesc::new(target.desc.ty, target.desc.layout.clone(), usage),
            Op::Repeat,
            &[src, shape_of],
        )
    }

    pub fn repeat_4d(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        ne3: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let ty = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?
            .desc
            .ty;
        let layout = TensorLayout::for_ggml(ty, &[ne0, ne1, ne2, ne3])?;
        self.new_op_tensor(TensorDesc::new(ty, layout, usage), Op::Repeat, &[src])
    }

    pub fn sum_rows(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let ne = [1, tensor.ne[1], tensor.ne[2], tensor.ne[3]];
        let layout = TensorLayout::for_ggml(tensor.desc.ty, &ne)?;
        self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::SumRows,
            &[src],
        )
    }

    pub fn cumsum(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, tensor.desc.layout.clone(), usage),
            Op::CumSum,
            &[src],
        )
    }

    pub fn diag(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        if tensor.ne[1] != 1 {
            return Err(format!(
                "diag requires dim1 == 1, got {} for tensor '{}'",
                tensor.ne[1],
                tensor.name().unwrap_or("<unnamed>")
            ));
        }
        let layout = TensorLayout::for_ggml(
            tensor.desc.ty,
            &[tensor.ne[0], tensor.ne[0], tensor.ne[2], tensor.ne[3]],
        )?;
        self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::Diag,
            &[src],
        )
    }

    pub fn fill(
        &mut self,
        src: TensorId,
        value: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, tensor.desc.layout.clone(), usage),
            Op::Fill,
            &[src],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(3, value);
        Ok(id)
    }

    pub fn tri(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        self.tri_with_type(src, TriType::UpperDiag, usage)
    }

    pub fn tri_with_type(
        &mut self,
        src: TensorId,
        tri_type: TriType,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, tensor.desc.layout.clone(), usage),
            Op::Tri,
            &[src],
        )?;
        self.tensor_mut(id)
            .unwrap()
            .set_op_param_i32(0, tri_type as i32);
        Ok(id)
    }

    pub fn solve_tri(
        &mut self,
        a: TensorId,
        b: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.binary_like_a(Op::SolveTri, a, b, usage)
    }

    pub fn get_rows(
        &mut self,
        src: TensorId,
        rows: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let rows_tensor = self
            .tensor(rows)
            .ok_or_else(|| format!("invalid tensor id {}", rows))?;
        let ne = [
            tensor.ne[0],
            rows_tensor.ne[0],
            rows_tensor.ne[1],
            rows_tensor.ne[2],
        ];
        let ty = if tensor.desc.ty == TensorType::I32 {
            TensorType::I32
        } else {
            TensorType::F32
        };
        let layout = TensorLayout::for_ggml(ty, &ne)?;
        self.new_op_tensor(
            TensorDesc::new(ty, layout, usage),
            Op::GetRows,
            &[src, rows],
        )
    }

    pub fn set_rows(
        &mut self,
        dst: TensorId,
        src: TensorId,
        rows: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let dst_tensor = self
            .tensor(dst)
            .ok_or_else(|| format!("invalid tensor id {}", dst))?;
        let src_tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let rows_tensor = self
            .tensor(rows)
            .ok_or_else(|| format!("invalid tensor id {}", rows))?;
        if dst_tensor.ne[0] != src_tensor.ne[0] {
            return Err(format!(
                "set_rows requires dst dim0 {} to match src dim0 {}",
                dst_tensor.ne[0], src_tensor.ne[0]
            ));
        }
        if dst_tensor.ne[2] != src_tensor.ne[2] || dst_tensor.ne[3] != src_tensor.ne[3] {
            return Err(format!(
                "set_rows requires dst dims2/3 [{}, {}] to match src dims2/3 [{}, {}]",
                dst_tensor.ne[2], dst_tensor.ne[3], src_tensor.ne[2], src_tensor.ne[3]
            ));
        }
        if src_tensor.ne[1] != rows_tensor.ne[0] {
            return Err(format!(
                "set_rows requires src dim1 {} to match rows dim0 {}",
                src_tensor.ne[1], rows_tensor.ne[0]
            ));
        }
        if rows_tensor.desc.ty != TensorType::I32 && rows_tensor.desc.ty != TensorType::I64 {
            return Err(format!(
                "set_rows rows tensor must be I32 or I64, got {}",
                rows_tensor.desc.ty.name()
            ));
        }
        if src_tensor.desc.ty != TensorType::F32 {
            return Err(format!(
                "set_rows currently requires F32 src rows, got {}",
                src_tensor.desc.ty.name()
            ));
        }
        let desc = TensorDesc::new(dst_tensor.desc.ty, dst_tensor.desc.layout.clone(), usage);
        self.new_view_op_tensor_with_srcs(desc, Op::SetRows, dst, 0, &[src, rows, dst])
    }

    pub fn soft_max(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::SoftMax,
            &[src],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_f32(0, 1.0);
        tensor.set_op_param_f32(1, 0.0);
        Ok(id)
    }

    pub fn soft_max_ext(
        &mut self,
        src: TensorId,
        mask: Option<TensorId>,
        scale: f32,
        max_bias: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let mut srcs = vec![src];
        if let Some(mask) = mask {
            self.tensor(mask)
                .ok_or_else(|| format!("invalid tensor id {}", mask))?;
            srcs.push(mask);
        }
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::SoftMax,
            &srcs,
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_f32(0, scale);
        tensor.set_op_param_f32(1, max_bias);
        Ok(id)
    }

    pub fn flash_attn_ext(
        &mut self,
        q: TensorId,
        k: TensorId,
        v: TensorId,
        mask: Option<TensorId>,
        scale: f32,
        max_bias: f32,
        logit_softcap: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let q_tensor = self
            .tensor(q)
            .ok_or_else(|| format!("invalid tensor id {}", q))?;
        let k_tensor = self
            .tensor(k)
            .ok_or_else(|| format!("invalid tensor id {}", k))?;
        let v_tensor = self
            .tensor(v)
            .ok_or_else(|| format!("invalid tensor id {}", v))?;

        if q_tensor.ne[3] != k_tensor.ne[3] || q_tensor.ne[3] != v_tensor.ne[3] {
            return Err("flash_attn_ext requires q/k/v to agree on dim3".to_string());
        }

        if let Some(mask) = mask {
            let mask_tensor = self
                .tensor(mask)
                .ok_or_else(|| format!("invalid tensor id {}", mask))?;
            if mask_tensor.desc.ty != TensorType::F16 {
                return Err(format!(
                    "flash_attn_ext mask must be F16, got {}",
                    mask_tensor.desc.ty.name()
                ));
            }
        }

        let ne = [
            v_tensor.ne[0],
            q_tensor.ne[2],
            q_tensor.ne[1],
            q_tensor.ne[3],
        ];
        let layout = TensorLayout::for_ggml(TensorType::F32, &ne)?;
        let mut srcs = vec![q, k, v];
        if let Some(mask) = mask {
            srcs.push(mask);
        }

        let id = self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::FlashAttnExt,
            &srcs,
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_f32(0, scale);
        tensor.set_op_param_f32(1, max_bias);
        tensor.set_op_param_f32(2, logit_softcap);
        tensor.set_op_param_i32(3, Prec::Default as i32);
        Ok(id)
    }

    pub fn flash_attn_ext_set_prec(
        &mut self,
        tensor_id: TensorId,
        prec: Prec,
    ) -> Result<(), String> {
        let tensor = self
            .tensor_mut(tensor_id)
            .ok_or_else(|| format!("invalid tensor id {}", tensor_id))?;
        if tensor.op != Op::FlashAttnExt {
            return Err(format!(
                "tensor '{}' is not a flash_attn_ext op",
                tensor.name().unwrap_or("<unnamed>")
            ));
        }
        tensor.set_op_param_i32(3, prec as i32);
        Ok(())
    }

    pub fn flash_attn_ext_add_sinks(
        &mut self,
        tensor_id: TensorId,
        sinks: Option<TensorId>,
    ) -> Result<(), String> {
        let tensor = self
            .tensor_mut(tensor_id)
            .ok_or_else(|| format!("invalid tensor id {}", tensor_id))?;
        if tensor.op != Op::FlashAttnExt {
            return Err(format!(
                "tensor '{}' is not a flash_attn_ext op",
                tensor.name().unwrap_or("<unnamed>")
            ));
        }
        tensor.src[4] = sinks;
        Ok(())
    }

    pub fn rms_norm(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        self.rms_norm_eps(src, 0.0, usage)
    }

    pub fn rms_norm_eps(
        &mut self,
        src: TensorId,
        eps: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::RmsNorm,
            &[src],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(0, eps);
        Ok(id)
    }

    pub fn l2_norm(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        self.l2_norm_eps(src, 0.0, usage)
    }

    pub fn l2_norm_eps(
        &mut self,
        src: TensorId,
        eps: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::L2Norm,
            &[src],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(0, eps);
        Ok(id)
    }

    pub fn norm(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        self.norm_eps(src, 0.0, usage)
    }

    pub fn norm_eps(
        &mut self,
        src: TensorId,
        eps: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::Norm,
            &[src],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(0, eps);
        Ok(id)
    }

    pub fn norm_inplace(&mut self, src: TensorId, eps: f32) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let id = self.new_view_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                tensor.desc.layout.clone(),
                tensor.desc.usage,
            ),
            Op::Norm,
            src,
            0,
        )?;
        self.tensor_mut(id).unwrap().set_op_param_f32(0, eps);
        Ok(id)
    }

    pub fn group_norm(
        &mut self,
        src: TensorId,
        n_groups: i32,
        eps: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, tensor.desc.layout.extents())?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::GroupNorm,
            &[src],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, n_groups);
        tensor.set_op_param_f32(1, eps);
        Ok(id)
    }

    pub fn group_norm_inplace(
        &mut self,
        src: TensorId,
        n_groups: i32,
        eps: f32,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let id = self.new_view_op_tensor(
            TensorDesc::new(
                tensor.desc.ty,
                tensor.desc.layout.clone(),
                tensor.desc.usage,
            ),
            Op::GroupNorm,
            src,
            0,
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, n_groups);
        tensor.set_op_param_f32(1, eps);
        Ok(id)
    }

    pub fn rope(
        &mut self,
        src: TensorId,
        positions: TensorId,
        n_dims: i32,
        mode: i32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.rope_ext(
            src, positions, None, n_dims, mode, 0, 10_000.0, 1.0, 0.0, 1.0, 0.0, 0.0, usage,
        )
    }

    pub fn rope_inplace(
        &mut self,
        src: TensorId,
        positions: TensorId,
        n_dims: i32,
        mode: i32,
    ) -> Result<TensorId, String> {
        self.rope_ext_inplace(
            src, positions, None, n_dims, mode, 0, 10_000.0, 1.0, 0.0, 1.0, 0.0, 0.0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rope_ext(
        &mut self,
        src: TensorId,
        positions: TensorId,
        freq_factors: Option<TensorId>,
        n_dims: i32,
        mode: i32,
        n_ctx_orig: i32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.rope_impl(
            src,
            positions,
            freq_factors,
            n_dims,
            None,
            mode,
            n_ctx_orig,
            freq_base,
            freq_scale,
            ext_factor,
            attn_factor,
            beta_fast,
            beta_slow,
            false,
            Some(usage),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rope_ext_inplace(
        &mut self,
        src: TensorId,
        positions: TensorId,
        freq_factors: Option<TensorId>,
        n_dims: i32,
        mode: i32,
        n_ctx_orig: i32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
    ) -> Result<TensorId, String> {
        self.rope_impl(
            src,
            positions,
            freq_factors,
            n_dims,
            None,
            mode,
            n_ctx_orig,
            freq_base,
            freq_scale,
            ext_factor,
            attn_factor,
            beta_fast,
            beta_slow,
            true,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rope_multi(
        &mut self,
        src: TensorId,
        positions: TensorId,
        freq_factors: Option<TensorId>,
        n_dims: i32,
        sections: [i32; GGML_MROPE_SECTIONS],
        mode: i32,
        n_ctx_orig: i32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.rope_impl(
            src,
            positions,
            freq_factors,
            n_dims,
            Some(sections),
            mode,
            n_ctx_orig,
            freq_base,
            freq_scale,
            ext_factor,
            attn_factor,
            beta_fast,
            beta_slow,
            false,
            Some(usage),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rope_multi_inplace(
        &mut self,
        src: TensorId,
        positions: TensorId,
        freq_factors: Option<TensorId>,
        n_dims: i32,
        sections: [i32; GGML_MROPE_SECTIONS],
        mode: i32,
        n_ctx_orig: i32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
    ) -> Result<TensorId, String> {
        self.rope_impl(
            src,
            positions,
            freq_factors,
            n_dims,
            Some(sections),
            mode,
            n_ctx_orig,
            freq_base,
            freq_scale,
            ext_factor,
            attn_factor,
            beta_fast,
            beta_slow,
            true,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn im2col(
        &mut self,
        a: TensorId,
        b: TensorId,
        s0: i32,
        s1: i32,
        p0: i32,
        p1: i32,
        d0: i32,
        d1: i32,
        is_2d: bool,
        dst_type: TensorType,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let a_tensor = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let b_tensor = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        if is_2d {
            if a_tensor.ne[2] != b_tensor.ne[2] {
                return Err(format!(
                    "im2col 2D requires kernel dim2 {} to match input dim2 {}",
                    a_tensor.ne[2], b_tensor.ne[2]
                ));
            }
        } else {
            if b_tensor.ne[1] != a_tensor.ne[1] {
                return Err(format!(
                    "im2col 1D requires input dim1 {} to match kernel dim1 {}",
                    b_tensor.ne[1], a_tensor.ne[1]
                ));
            }
            if b_tensor.ne[3] != 1 {
                return Err(format!(
                    "im2col 1D requires input dim3 == 1, got {}",
                    b_tensor.ne[3]
                ));
            }
        }

        let oh = if is_2d {
            calc_conv_output_size(b_tensor.ne[1], a_tensor.ne[1], s1, p1, d1)?
        } else {
            0
        };
        let ow = calc_conv_output_size(b_tensor.ne[0], a_tensor.ne[0], s0, p0, d0)?;
        if is_2d && oh <= 0 {
            return Err("im2col height output is non-positive".to_string());
        }
        if ow <= 0 {
            return Err("im2col width output is non-positive".to_string());
        }

        let ne = [
            if is_2d {
                a_tensor.ne[2] * a_tensor.ne[1] * a_tensor.ne[0]
            } else {
                a_tensor.ne[1] * a_tensor.ne[0]
            },
            ow,
            if is_2d { oh } else { b_tensor.ne[2] },
            if is_2d { b_tensor.ne[3] } else { 1 },
        ];
        let layout = TensorLayout::for_ggml(dst_type, &ne)?;
        let id = self.new_op_tensor(
            TensorDesc::new(dst_type, layout, usage),
            Op::Im2col,
            &[a, b],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, s0);
        tensor.set_op_param_i32(1, s1);
        tensor.set_op_param_i32(2, p0);
        tensor.set_op_param_i32(3, p1);
        tensor.set_op_param_i32(4, d0);
        tensor.set_op_param_i32(5, d1);
        tensor.set_op_param_i32(6, if is_2d { 1 } else { 0 });
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn conv_2d(
        &mut self,
        a: TensorId,
        b: TensorId,
        s0: i32,
        s1: i32,
        p0: i32,
        p1: i32,
        d0: i32,
        d1: i32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let a_tensor = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let b_tensor = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        if a_tensor.ne[2] != b_tensor.ne[2] {
            return Err(format!(
                "conv_2d requires kernel input channels {} to match input channels {}",
                a_tensor.ne[2], b_tensor.ne[2]
            ));
        }
        let ow = calc_conv_output_size(b_tensor.ne[0], a_tensor.ne[0], s0, p0, d0)?;
        let oh = calc_conv_output_size(b_tensor.ne[1], a_tensor.ne[1], s1, p1, d1)?;
        if ow <= 0 || oh <= 0 {
            return Err(format!(
                "conv_2d output shape is non-positive: ow={} oh={}",
                ow, oh
            ));
        }
        let layout =
            TensorLayout::for_ggml(TensorType::F32, &[ow, oh, a_tensor.ne[3], b_tensor.ne[3]])?;
        let id = self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::Conv2d,
            &[a, b],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, s0);
        tensor.set_op_param_i32(1, s1);
        tensor.set_op_param_i32(2, p0);
        tensor.set_op_param_i32(3, p1);
        tensor.set_op_param_i32(4, d0);
        tensor.set_op_param_i32(5, d1);
        Ok(id)
    }

    pub fn conv_transpose_2d_p0(
        &mut self,
        a: TensorId,
        b: TensorId,
        stride: i32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let a_tensor = self
            .tensor(a)
            .ok_or_else(|| format!("invalid tensor id {}", a))?;
        let b_tensor = self
            .tensor(b)
            .ok_or_else(|| format!("invalid tensor id {}", b))?;
        if a_tensor.ne[3] != b_tensor.ne[2] {
            return Err(format!(
                "conv_transpose_2d_p0 requires kernel dim3 {} to match input dim2 {}",
                a_tensor.ne[3], b_tensor.ne[2]
            ));
        }
        let ow = calc_conv_transpose_output_size(b_tensor.ne[0], a_tensor.ne[0], stride, 0)?;
        let oh = calc_conv_transpose_output_size(b_tensor.ne[1], a_tensor.ne[1], stride, 0)?;
        let layout =
            TensorLayout::for_ggml(TensorType::F32, &[ow, oh, a_tensor.ne[2], b_tensor.ne[3]])?;
        let id = self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::ConvTranspose2d,
            &[a, b],
        )?;
        self.tensor_mut(id).unwrap().set_op_param_i32(0, stride);
        Ok(id)
    }

    pub fn upscale(
        &mut self,
        src: TensorId,
        scale_factor: i64,
        mode: ScaleMode,
        align_corners: bool,
        antialias: bool,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        if scale_factor <= 1 {
            return Err(format!(
                "upscale requires scale_factor > 1, got {}",
                scale_factor
            ));
        }
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        self.upscale_ext(
            src,
            tensor.ne[0] * scale_factor,
            tensor.ne[1] * scale_factor,
            tensor.ne[2],
            tensor.ne[3],
            mode,
            align_corners,
            antialias,
            usage,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upscale_ext(
        &mut self,
        src: TensorId,
        ne0: i64,
        ne1: i64,
        ne2: i64,
        ne3: i64,
        mode: ScaleMode,
        align_corners: bool,
        antialias: bool,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, &[ne0, ne1, ne2, ne3])?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::Upscale,
            &[src],
        )?;
        let mut mode_flags = mode as i32;
        if align_corners {
            mode_flags |= crate::core::GGML_SCALE_FLAG_ALIGN_CORNERS;
        }
        if antialias {
            mode_flags |= crate::core::GGML_SCALE_FLAG_ANTIALIAS;
        }
        self.tensor_mut(id).unwrap().set_op_param_i32(0, mode_flags);
        Ok(id)
    }

    pub fn timestep_embedding(
        &mut self,
        timesteps: TensorId,
        dim: i32,
        max_period: i32,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let timesteps_tensor = self
            .tensor(timesteps)
            .ok_or_else(|| format!("invalid tensor id {}", timesteps))?;
        let layout =
            TensorLayout::for_ggml(TensorType::F32, &[i64::from(dim), timesteps_tensor.ne[0]])?;
        let id = self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::TimestepEmbedding,
            &[timesteps],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, dim);
        tensor.set_op_param_i32(1, max_period);
        Ok(id)
    }

    pub fn pad(
        &mut self,
        src: TensorId,
        left: i64,
        right: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.pad_ext(src, left, right, 0, 0, 0, 0, 0, 0, usage)
    }

    pub fn pad_4d(
        &mut self,
        src: TensorId,
        p0: i64,
        p1: i64,
        p2: i64,
        p3: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.pad_ext(src, 0, p0, 0, p1, 0, p2, 0, p3, usage)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pad_ext(
        &mut self,
        src: TensorId,
        lp0: i64,
        rp0: i64,
        lp1: i64,
        rp1: i64,
        lp2: i64,
        rp2: i64,
        lp3: i64,
        rp3: i64,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let mut ne = tensor.ne;
        ne[0] += lp0 + rp0;
        ne[1] += lp1 + rp1;
        ne[2] += lp2 + rp2;
        ne[3] += lp3 + rp3;
        let layout = TensorLayout::for_ggml(tensor.desc.ty, &ne)?;
        let id = self.new_op_tensor(
            TensorDesc::new(tensor.desc.ty, layout, usage),
            Op::Pad,
            &[src],
        )?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, i32::try_from(lp0).map_err(|_| "pad lp0 exceeds i32")?);
        tensor.set_op_param_i32(1, i32::try_from(rp0).map_err(|_| "pad rp0 exceeds i32")?);
        tensor.set_op_param_i32(2, i32::try_from(lp1).map_err(|_| "pad lp1 exceeds i32")?);
        tensor.set_op_param_i32(3, i32::try_from(rp1).map_err(|_| "pad rp1 exceeds i32")?);
        tensor.set_op_param_i32(4, i32::try_from(lp2).map_err(|_| "pad lp2 exceeds i32")?);
        tensor.set_op_param_i32(5, i32::try_from(rp2).map_err(|_| "pad rp2 exceeds i32")?);
        tensor.set_op_param_i32(6, i32::try_from(lp3).map_err(|_| "pad lp3 exceeds i32")?);
        tensor.set_op_param_i32(7, i32::try_from(rp3).map_err(|_| "pad rp3 exceeds i32")?);
        tensor.set_op_param_i32(8, 0);
        Ok(id)
    }

    pub fn set(
        &mut self,
        dst: TensorId,
        src: TensorId,
        nb1: usize,
        nb2: usize,
        nb3: usize,
        offset: usize,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.set_impl(dst, src, nb1, nb2, nb3, offset, false, usage)
    }

    pub fn set_inplace(
        &mut self,
        dst: TensorId,
        src: TensorId,
        nb1: usize,
        nb2: usize,
        nb3: usize,
        offset: usize,
    ) -> Result<TensorId, String> {
        let usage = self
            .tensor(dst)
            .ok_or_else(|| format!("invalid tensor id {}", dst))?
            .desc
            .usage;
        self.set_impl(dst, src, nb1, nb2, nb3, offset, true, usage)
    }

    fn set_impl(
        &mut self,
        dst: TensorId,
        src: TensorId,
        nb1: usize,
        nb2: usize,
        nb3: usize,
        offset: usize,
        inplace: bool,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let dst_tensor = self
            .tensor(dst)
            .ok_or_else(|| format!("invalid tensor id {}", dst))?;
        let src_tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        if dst_tensor.nelements() < src_tensor.nelements() {
            return Err(format!(
                "set requires dst element count {} to be at least src element count {}",
                dst_tensor.nelements(),
                src_tensor.nelements()
            ));
        }
        let desc = TensorDesc::new(dst_tensor.desc.ty, dst_tensor.desc.layout.clone(), usage);
        let id = self.new_view_op_tensor_with_srcs(desc, Op::Set, dst, 0, &[dst, src])?;
        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, i32::try_from(nb1).map_err(|_| "set nb1 exceeds i32")?);
        tensor.set_op_param_i32(1, i32::try_from(nb2).map_err(|_| "set nb2 exceeds i32")?);
        tensor.set_op_param_i32(2, i32::try_from(nb3).map_err(|_| "set nb3 exceeds i32")?);
        tensor.set_op_param_i32(
            3,
            i32::try_from(offset).map_err(|_| "set offset exceeds i32")?,
        );
        tensor.set_op_param_i32(4, if inplace { 1 } else { 0 });
        Ok(id)
    }

    pub fn argsort(&mut self, src: TensorId, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let layout = TensorLayout::for_ggml(TensorType::I32, &tensor.ne)?;
        self.new_op_tensor(
            TensorDesc::new(TensorType::I32, layout, usage),
            Op::Argsort,
            &[src],
        )
    }

    pub fn top_k(&mut self, src: TensorId, k: i64, usage: BufferUsage) -> Result<TensorId, String> {
        let tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let ne = [k, tensor.ne[1], tensor.ne[2], tensor.ne[3]];
        let layout = TensorLayout::for_ggml(TensorType::I32, &ne)?;
        self.new_op_tensor(
            TensorDesc::new(TensorType::I32, layout, usage),
            Op::TopK,
            &[src],
        )
    }

    pub fn ssm_conv(
        &mut self,
        sx: TensorId,
        c: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let sx_tensor = self
            .tensor(sx)
            .ok_or_else(|| format!("invalid tensor id {}", sx))?;
        let c_tensor = self
            .tensor(c)
            .ok_or_else(|| format!("invalid tensor id {}", c))?;
        if sx_tensor.desc.layout.rank() != 3
            && !(sx_tensor.desc.layout.rank() == 4 && sx_tensor.ne[3] == 1)
        {
            return Err(
                "ssm_conv requires a 3D source tensor or padded 4D source tensor".to_string(),
            );
        }
        if c_tensor.desc.layout.rank() != 2 {
            return Err("ssm_conv requires a 2D kernel tensor".to_string());
        }
        let d_conv = c_tensor.ne[0];
        let d_inner = c_tensor.ne[1];
        let n_t = sx_tensor.ne[0]
            .checked_sub(d_conv)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| "ssm_conv token extent underflow".to_string())?;
        if sx_tensor.ne[1] != d_inner {
            return Err(format!(
                "ssm_conv source dim1 {} does not match kernel dim1 {}",
                sx_tensor.ne[1], d_inner
            ));
        }
        let layout = TensorLayout::for_ggml(TensorType::F32, &[d_inner, n_t, sx_tensor.ne[2]])?;
        self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::SsmConv,
            &[sx, c],
        )
    }

    pub fn gated_delta_net(
        &mut self,
        q: TensorId,
        k: TensorId,
        v: TensorId,
        g: TensorId,
        beta: TensorId,
        state: TensorId,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        self.gated_delta_net_with_checkpoints(q, k, v, g, beta, state, false, usage)
    }

    /// `state_checkpoints` makes the op emit the recurrent state after EVERY
    /// token instead of only the last one — what speculative verification
    /// needs to undo a rejected draft by resuming from an earlier row. The
    /// output then carries `n_tokens` state planes instead of one.
    #[allow(clippy::too_many_arguments)]
    pub fn gated_delta_net_with_checkpoints(
        &mut self,
        q: TensorId,
        k: TensorId,
        v: TensorId,
        g: TensorId,
        beta: TensorId,
        state: TensorId,
        state_checkpoints: bool,
        usage: BufferUsage,
    ) -> Result<TensorId, String> {
        let v_tensor = self
            .tensor(v)
            .ok_or_else(|| format!("invalid tensor id {}", v))?;
        let state_tensor = self
            .tensor(state)
            .ok_or_else(|| format!("invalid tensor id {}", state))?;
        let sv = v_tensor.ne[0];
        let h = v_tensor.ne[1];
        let n_tokens = v_tensor.ne[2];
        let n_seqs = v_tensor.ne[3];
        let expected_state = sv
            .checked_mul(sv)
            .and_then(|x| x.checked_mul(h))
            .and_then(|x| x.checked_mul(n_seqs))
            .ok_or_else(|| "gated_delta_net state element overflow".to_string())?;
        if state_tensor.nelements() != expected_state {
            return Err(format!(
                "gated_delta_net state elements {} do not match expected {}",
                state_tensor.nelements(),
                expected_state
            ));
        }
        let state_planes = if state_checkpoints { n_tokens } else { 1 };
        let layout = TensorLayout::for_ggml(
            TensorType::F32,
            &[sv * h, n_tokens * n_seqs + sv * n_seqs * state_planes, 1, 1],
        )?;
        let id = self.new_op_tensor(
            TensorDesc::new(TensorType::F32, layout, usage),
            Op::GatedDeltaNet,
            &[q, k, v, g, beta, state],
        )?;
        if state_checkpoints {
            self.tensor_mut(id)
                .ok_or_else(|| "gated_delta_net tensor vanished".to_string())?
                .set_op_param_i32(0, 1);
        }
        Ok(id)
    }

    fn push_tensor(&mut self, mut tensor: Tensor, alloc_data: bool) -> Result<TensorId, String> {
        let nbytes = tensor.nbytes();
        self.max_tensor_size = self.max_tensor_size.max(nbytes);

        if alloc_data && !self.no_alloc && nbytes > 0 {
            let offset = ggml_pad(self.next_data_offset, GGML_MEM_ALIGN);
            let end = offset
                .checked_add(nbytes)
                .ok_or_else(|| "tensor allocation overflow".to_string())?;
            if end > self.mem_size {
                return Err(format!(
                    "context out of memory allocating {} bytes for tensor",
                    nbytes
                ));
            }
            tensor.data_offset = Some(offset);
            self.next_data_offset = end;
        }

        let id = tensor.id;
        if let Some(name) = tensor.name() {
            self.name_to_tensor.insert(name.to_string(), id);
        }

        self.tensors.push(tensor);
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn rope_impl(
        &mut self,
        src: TensorId,
        positions: TensorId,
        freq_factors: Option<TensorId>,
        n_dims: i32,
        sections: Option<[i32; GGML_MROPE_SECTIONS]>,
        mode: i32,
        n_ctx_orig: i32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
        inplace: bool,
        usage: Option<BufferUsage>,
    ) -> Result<TensorId, String> {
        let src_tensor = self
            .tensor(src)
            .ok_or_else(|| format!("invalid tensor id {}", src))?;
        let pos_tensor = self
            .tensor(positions)
            .ok_or_else(|| format!("invalid tensor id {}", positions))?;

        if pos_tensor.desc.ty != TensorType::I32 {
            return Err(format!(
                "rope positions tensor must be I32, got {}",
                pos_tensor.desc.ty.name()
            ));
        }

        if n_dims < 0 {
            return Err(format!("rope n_dims must be non-negative, got {}", n_dims));
        }

        if let Some(freq_factors) = freq_factors {
            let freq_tensor = self
                .tensor(freq_factors)
                .ok_or_else(|| format!("invalid tensor id {}", freq_factors))?;
            if freq_tensor.desc.ty != TensorType::F32 {
                return Err(format!(
                    "rope freq_factors tensor must be F32, got {}",
                    freq_tensor.desc.ty.name()
                ));
            }
            if freq_tensor.ne[0] < i64::from(n_dims / 2) {
                return Err(format!(
                    "rope freq_factors is too short: need at least {}, got {}",
                    n_dims / 2,
                    freq_tensor.ne[0]
                ));
            }
        }

        let layout = if inplace {
            src_tensor.desc.layout.clone()
        } else {
            TensorLayout::for_ggml(src_tensor.desc.ty, src_tensor.desc.layout.extents())?
        };
        let desc = TensorDesc::new(
            src_tensor.desc.ty,
            layout,
            usage.unwrap_or(src_tensor.desc.usage),
        );
        let mut srcs = Vec::with_capacity(3);
        srcs.push(src);
        srcs.push(positions);
        if let Some(freq_factors) = freq_factors {
            srcs.push(freq_factors);
        }

        let id = if inplace {
            self.new_view_op_tensor_with_srcs(desc, Op::Rope, src, 0, &srcs)?
        } else {
            self.new_op_tensor(desc, Op::Rope, &srcs)?
        };

        let tensor = self.tensor_mut(id).unwrap();
        tensor.set_op_param_i32(0, 0);
        tensor.set_op_param_i32(1, n_dims);
        tensor.set_op_param_i32(2, mode);
        tensor.set_op_param_i32(3, 0);
        tensor.set_op_param_i32(4, n_ctx_orig);
        tensor.set_op_param_f32(5, freq_base);
        tensor.set_op_param_f32(6, freq_scale);
        tensor.set_op_param_f32(7, ext_factor);
        tensor.set_op_param_f32(8, attn_factor);
        tensor.set_op_param_f32(9, beta_fast);
        tensor.set_op_param_f32(10, beta_slow);
        for (i, section) in sections
            .unwrap_or([0; GGML_MROPE_SECTIONS])
            .into_iter()
            .enumerate()
        {
            tensor.set_op_param_i32(11 + i, section);
        }

        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{GGML_ROPE_TYPE_IMROPE, GGML_ROPE_TYPE_MROPE};
    use crate::tensor::ggml_row_size_for_type;

    #[test]
    fn allocates_basic_tensor_metadata() {
        let mut ctx = Context::new(InitParams {
            mem_size: 4096,
            mem_buffer: None,
            no_alloc: false,
        });

        let tensor = ctx
            .new_tensor_2d(TensorType::F32, 16, 8, BufferUsage::Activations)
            .unwrap();

        let t = ctx.tensor(tensor).unwrap();
        assert_eq!(t.ne, [16, 8, 1, 1]);
        assert_eq!(t.nb[0], 4);
        assert!(t.data_offset.is_some());
    }

    #[test]
    fn mul_mat_uses_upstream_result_shape() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: true,
        });

        let a = ctx
            .new_tensor_2d(TensorType::F16, 128, 64, BufferUsage::Weights)
            .unwrap();
        let b = ctx
            .new_tensor_2d(TensorType::F16, 128, 32, BufferUsage::Activations)
            .unwrap();

        let out = ctx.mul_mat(a, b, BufferUsage::Activations).unwrap();
        let t = ctx.tensor(out).unwrap();
        assert_eq!(t.ne, [64, 32, 1, 1]);
        assert_eq!(t.desc.ty, TensorType::F32);
        assert_eq!(ggml_row_size_for_type(t.desc.ty, t.ne[0]).unwrap(), 256);
    }

    #[test]
    fn permute_uses_upstream_axis_placement_semantics() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 20,
            mem_buffer: None,
            no_alloc: true,
        });

        let src = ctx
            .new_tensor_3d(TensorType::F32, 2, 3, 5, BufferUsage::Activations)
            .unwrap();
        let out = ctx.permute(src, [2, 0, 1, 3]).unwrap();
        let t = ctx.tensor(out).unwrap();

        assert_eq!(t.ne, [3, 5, 2, 1]);
        assert_eq!(t.nb[0], ctx.tensor(src).unwrap().nb[1]);
        assert_eq!(t.nb[1], ctx.tensor(src).unwrap().nb[2]);
        assert_eq!(t.nb[2], ctx.tensor(src).unwrap().nb[0]);
        assert_eq!(t.nb[3], ctx.tensor(src).unwrap().nb[3]);
    }

    #[test]
    fn writes_named_tensor_bytes() {
        let mut ctx = Context::new(InitParams {
            mem_size: 4096,
            mem_buffer: None,
            no_alloc: false,
        });

        let tensor = ctx
            .new_named_tensor(
                "weights.test",
                TensorType::F32,
                2,
                &[4, 2],
                BufferUsage::Weights,
            )
            .unwrap();
        ctx.write_tensor_data(
            tensor,
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
                24, 25, 26, 27, 28, 29, 30, 31, 32,
            ],
        )
        .unwrap();

        assert_eq!(ctx.get_tensor("weights.test"), Some(tensor));
        assert_eq!(ctx.tensor_data(tensor).unwrap()[0], 1);
        assert_eq!(ctx.tensor_data(tensor).unwrap()[31], 32);
    }

    #[test]
    fn op_tensors_allocate_data_when_context_allocates() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: false,
        });

        let a = ctx
            .new_tensor_2d(TensorType::F32, 8, 4, BufferUsage::Weights)
            .unwrap();
        let b = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.mul_mat(a, b, BufferUsage::Activations).unwrap();

        assert!(ctx.tensor(out).unwrap().data_offset.is_some());
        assert_eq!(
            ctx.tensor_data(out).unwrap().len(),
            ctx.tensor(out).unwrap().nbytes()
        );
    }

    #[test]
    fn reshape_creates_view_tensor() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 8, 4, BufferUsage::Activations)
            .unwrap();
        let reshaped = ctx.reshape(src, &[4, 8]).unwrap();

        let src_tensor = ctx.tensor(src).unwrap();
        let reshaped_tensor = ctx.tensor(reshaped).unwrap();
        assert!(reshaped_tensor.is_view());
        assert_eq!(reshaped_tensor.view_src, Some(src));
        assert_eq!(reshaped_tensor.data_offset, src_tensor.data_offset);
    }

    #[test]
    fn cont_materializes_contiguous_layout() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 16, 2, BufferUsage::Activations)
            .unwrap();
        let view = ctx.view_3d(src, 4, 2, 2, 32, 64, 16).unwrap();
        let cont = ctx.cont_2d(view, 8, 2).unwrap();

        let view_tensor = ctx.tensor(view).unwrap();
        let cont_tensor = ctx.tensor(cont).unwrap();
        assert!(!view_tensor.is_contiguous());
        assert!(cont_tensor.is_contiguous());
        assert_eq!(cont_tensor.ne, [8, 2, 1, 1]);
        assert_eq!(cont_tensor.nb[0], 4);
        assert_eq!(cont_tensor.nb[1], 32);
    }

    #[test]
    fn get_rows_matches_upstream_output_type() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let src_q = ctx
            .new_tensor_2d(TensorType::Q5K, 256, 4, BufferUsage::Weights)
            .unwrap();
        let rows = ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let out_q = ctx.get_rows(src_q, rows, BufferUsage::Activations).unwrap();
        assert_eq!(ctx.tensor(out_q).unwrap().desc.ty, TensorType::F32);

        let src_i = ctx
            .new_tensor_2d(TensorType::I32, 8, 4, BufferUsage::Weights)
            .unwrap();
        let out_i = ctx.get_rows(src_i, rows, BufferUsage::Activations).unwrap();
        assert_eq!(ctx.tensor(out_i).unwrap().desc.ty, TensorType::I32);
    }

    #[test]
    fn set_rows_creates_inplace_view_op() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let dst = ctx
            .new_tensor_2d(TensorType::F16, 8, 4, BufferUsage::State)
            .unwrap();
        let src = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let rows = ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let out = ctx.set_rows(dst, src, rows, BufferUsage::State).unwrap();

        let tensor = ctx.tensor(out).unwrap();
        assert_eq!(tensor.op, Op::SetRows);
        assert!(tensor.is_view());
        assert_eq!(tensor.view_src, Some(dst));
        assert_eq!(tensor.src[0], Some(src));
        assert_eq!(tensor.src[1], Some(rows));
        assert_eq!(tensor.src[2], Some(dst));
        assert_eq!(tensor.desc.ty, TensorType::F16);
        assert_eq!(tensor.desc.usage, BufferUsage::State);
    }

    #[test]
    fn rope_multi_stores_upstream_params() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let src = ctx
            .new_tensor_3d(TensorType::F32, 128, 8, 2, BufferUsage::Activations)
            .unwrap();
        let pos = ctx
            .new_tensor_2d(TensorType::I32, 8, 4, BufferUsage::Activations)
            .unwrap();
        let freq = ctx
            .new_tensor_1d(TensorType::F32, 32, BufferUsage::Weights)
            .unwrap();

        let rope = ctx
            .rope_multi(
                src,
                pos,
                Some(freq),
                64,
                [11, 11, 10, 0],
                GGML_ROPE_TYPE_MROPE | GGML_ROPE_TYPE_IMROPE,
                262_144,
                1_000_000.0,
                0.5,
                0.25,
                1.5,
                32.0,
                1.0,
                BufferUsage::Activations,
            )
            .unwrap();

        let tensor = ctx.tensor(rope).unwrap();
        assert_eq!(tensor.op, Op::Rope);
        assert_eq!(tensor.src[0], Some(src));
        assert_eq!(tensor.src[1], Some(pos));
        assert_eq!(tensor.src[2], Some(freq));
        assert_eq!(tensor.op_param_i32(1), 64);
        assert_eq!(
            tensor.op_param_i32(2),
            GGML_ROPE_TYPE_MROPE | GGML_ROPE_TYPE_IMROPE
        );
        assert_eq!(tensor.op_param_i32(4), 262_144);
        assert_eq!(tensor.op_param_i32(11), 11);
        assert_eq!(tensor.op_param_i32(12), 11);
        assert_eq!(tensor.op_param_i32(13), 10);
        assert_eq!(tensor.op_param_i32(14), 0);
        assert_eq!(tensor.op_param_f32(5), 1_000_000.0);
        assert_eq!(tensor.op_param_f32(6), 0.5);
        assert_eq!(tensor.op_param_f32(7), 0.25);
        assert_eq!(tensor.op_param_f32(8), 1.5);
        assert_eq!(tensor.op_param_f32(9), 32.0);
        assert_eq!(tensor.op_param_f32(10), 1.0);
    }

    #[test]
    fn rope_inplace_creates_view_op() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: false,
        });

        let src = ctx
            .new_tensor_2d(TensorType::F32, 8, 2, BufferUsage::Activations)
            .unwrap();
        let pos = ctx
            .new_tensor_1d(TensorType::I32, 2, BufferUsage::Activations)
            .unwrap();
        let rope = ctx.rope_inplace(src, pos, 8, 0).unwrap();

        let tensor = ctx.tensor(rope).unwrap();
        assert_eq!(tensor.op, Op::Rope);
        assert_eq!(tensor.view_src, Some(src));
        assert_eq!(tensor.src[0], Some(src));
        assert_eq!(tensor.src[1], Some(pos));
        assert_eq!(tensor.data_offset, ctx.tensor(src).unwrap().data_offset);
    }

    #[test]
    fn norm_and_group_norm_store_expected_params() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let src = ctx
            .new_tensor_3d(TensorType::F32, 8, 4, 2, BufferUsage::Activations)
            .unwrap();
        let norm = ctx.norm_eps(src, 1e-5, BufferUsage::Activations).unwrap();
        let group = ctx
            .group_norm(src, 2, 1e-6, BufferUsage::Activations)
            .unwrap();

        let norm_tensor = ctx.tensor(norm).unwrap();
        assert_eq!(norm_tensor.op, Op::Norm);
        assert_eq!(norm_tensor.op_param_f32(0), 1e-5);

        let group_tensor = ctx.tensor(group).unwrap();
        assert_eq!(group_tensor.op, Op::GroupNorm);
        assert_eq!(group_tensor.op_param_i32(0), 2);
        assert_eq!(group_tensor.op_param_f32(1), 1e-6);
    }

    #[test]
    fn im2col_and_conv_2d_compute_expected_shapes() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let kernel = ctx
            .new_tensor_4d(TensorType::F16, 3, 3, 4, 8, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_4d(TensorType::F32, 16, 16, 4, 1, BufferUsage::Activations)
            .unwrap();

        let im2col = ctx
            .im2col(
                kernel,
                input,
                1,
                1,
                1,
                1,
                1,
                1,
                true,
                TensorType::F16,
                BufferUsage::Activations,
            )
            .unwrap();
        let conv = ctx
            .conv_2d(kernel, input, 1, 1, 1, 1, 1, 1, BufferUsage::Activations)
            .unwrap();

        let im2col_tensor = ctx.tensor(im2col).unwrap();
        assert_eq!(im2col_tensor.op, Op::Im2col);
        assert_eq!(im2col_tensor.ne, [36, 16, 16, 1]);

        let conv_tensor = ctx.tensor(conv).unwrap();
        assert_eq!(conv_tensor.op, Op::Conv2d);
        assert_eq!(conv_tensor.desc.ty, TensorType::F32);
        assert_eq!(conv_tensor.ne, [16, 16, 8, 1]);
    }

    #[test]
    fn conv_transpose_upscale_and_timestep_embedding_compute_expected_shapes() {
        let mut ctx = Context::new(InitParams {
            mem_size: 1 << 12,
            mem_buffer: None,
            no_alloc: true,
        });

        let kernel = ctx
            .new_tensor_4d(TensorType::F16, 3, 3, 4, 8, BufferUsage::Weights)
            .unwrap();
        let input = ctx
            .new_tensor_4d(TensorType::F32, 8, 8, 8, 1, BufferUsage::Activations)
            .unwrap();
        let steps = ctx
            .new_tensor_1d(TensorType::F32, 4, BufferUsage::Activations)
            .unwrap();

        let deconv = ctx
            .conv_transpose_2d_p0(kernel, input, 2, BufferUsage::Activations)
            .unwrap();
        let upscale = ctx
            .upscale(
                input,
                2,
                ScaleMode::Nearest,
                false,
                false,
                BufferUsage::Activations,
            )
            .unwrap();
        let temb = ctx
            .timestep_embedding(steps, 256, 10_000, BufferUsage::Activations)
            .unwrap();

        let deconv_tensor = ctx.tensor(deconv).unwrap();
        assert_eq!(deconv_tensor.op, Op::ConvTranspose2d);
        assert_eq!(deconv_tensor.ne, [17, 17, 4, 1]);

        let upscale_tensor = ctx.tensor(upscale).unwrap();
        assert_eq!(upscale_tensor.op, Op::Upscale);
        assert_eq!(upscale_tensor.ne, [16, 16, 8, 1]);

        let temb_tensor = ctx.tensor(temb).unwrap();
        assert_eq!(temb_tensor.op, Op::TimestepEmbedding);
        assert_eq!(temb_tensor.ne, [256, 4, 1, 1]);
    }
}

fn calc_conv_output_size(
    input_size: i64,
    kernel_size: i64,
    stride: i32,
    padding: i32,
    dilation: i32,
) -> Result<i64, String> {
    let stride = i64::from(stride);
    let padding = i64::from(padding);
    let dilation = i64::from(dilation);
    if stride <= 0 {
        return Err(format!("stride must be positive, got {}", stride));
    }
    if dilation <= 0 {
        return Err(format!("dilation must be positive, got {}", dilation));
    }
    Ok((input_size + 2 * padding - dilation * (kernel_size - 1) - 1) / stride + 1)
}

fn calc_conv_transpose_output_size(
    input_size: i64,
    kernel_size: i64,
    stride: i32,
    padding: i32,
) -> Result<i64, String> {
    let stride = i64::from(stride);
    let padding = i64::from(padding);
    if stride <= 0 {
        return Err(format!("stride must be positive, got {}", stride));
    }
    Ok((input_size - 1) * stride - 2 * padding + kernel_size)
}
