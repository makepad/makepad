use std::collections::BTreeMap;
use std::sync::Arc;

pub use crate::context::{HostMmapTensor, RoRegion, TensorPlacement};
use crate::{
    ggml_pad, BufferUsage, Context, InitParams, MappedRegion, TensorId, GGML_MEM_ALIGN,
};

use makepad_ai_loader::{read_placed, Placement};

use crate::error::{LlamaError, Result};
use crate::gguf::{GgufFile, GgufTensorInfo};

fn layer_weight(name: &str) -> Option<(usize, &str)> {
    let tail = name.strip_prefix("blk.")
        .or_else(|| name.strip_prefix("model.layers."))
        .or_else(|| name.strip_prefix("layers."))?;
    let (index, suffix) = tail.split_once('.')?;
    Some((index.parse().ok()?, suffix))
}

fn engram_table_layer(name: &str) -> Option<usize> {
    if let Some(index) = name.strip_prefix("engram.layer_") {
        return index.strip_suffix(".weight")?.parse().ok();
    }
    let (index, suffix) = layer_weight(name)?;
    matches!(suffix, "engram.embd.weight" | "engram_table.weight").then_some(index)
}

/// Only the large lookup table is host-only. Engram projections and norms
/// follow the rest of their layer onto the device.
pub fn is_engram_table_tensor_name(name: &str) -> bool {
    engram_table_layer(name).is_some()
}

fn weight_placement(tensor: &GgufTensorInfo, requested: TensorPlacement) -> TensorPlacement {
    if requested == TensorPlacement::DeviceResident && is_engram_table_tensor_name(&tensor.name) {
        TensorPlacement::HostMmap
    } else {
        requested
    }
}

/// True when `name` identifies a large PLE n-gram lookup table kept in host
/// DDR5 (`TensorPlacement::HostMmap`) by default unless `--ple-vram` is set.
pub fn is_ple_ngram_table_tensor_name(name: &str) -> bool {
    matches!(
        name,
        "per_layer_token_embd.weight"
            | "ple_ngram_embd.weight"
            | "ple_table.weight"
            | "ple_embd.weight"
            | "ple_token_embd.weight"
    ) || (name.starts_with("ple_")
        && name.ends_with(".weight")
        && !name.contains("proj")
        && !name.contains("gate")
        && !name.contains("norm")
        && !name.contains("scale"))
}

/// Default placement for PLE n-gram tables (`HostMmap`, or `DeviceResident`
/// when `ple_in_vram` / `--ple-vram` is explicitly requested).
pub fn classify_ple_tensor_placement(
    tensor: &GgufTensorInfo,
    ple_in_vram: bool,
) -> TensorPlacement {
    if !ple_in_vram && is_ple_ngram_table_tensor_name(&tensor.name) {
        TensorPlacement::HostMmap
    } else {
        TensorPlacement::DeviceResident
    }
}

#[derive(Clone, Debug)]
pub struct GgufWeightLayout {
    pub tensors: Vec<GgufTensorInfo>,
    pub total_bytes: usize,
    placements: BTreeMap<String, TensorPlacement>,
}

#[derive(Clone, Debug)]
pub struct LoadedGgufWeights {
    pub ctx: Context,
    pub tensor_ids: BTreeMap<String, TensorId>,
}

impl LoadedGgufWeights {
    pub fn tensor_id(&self, name: &str) -> Option<TensorId> {
        self.tensor_ids.get(name).copied()
    }

    pub fn require_tensor_id(&self, name: &str) -> Result<TensorId> {
        self.tensor_id(name)
            .ok_or_else(|| LlamaError::format(format!("missing resident tensor '{}'", name)))
    }

    pub fn host_tensor(&self, name: &str) -> Option<&HostMmapTensor> {
        self.ctx.get_host_tensor(name)
    }

    pub fn host_tensor_row_bytes(&self, name: &str, row: usize) -> Result<&[u8]> {
        self.ctx
            .host_tensor_row_bytes(name, row)
            .map_err(LlamaError::format)
    }

    pub fn gather_host_rows_raw(
        &self,
        name: &str,
        row_indices: &[usize],
        dst: &mut [u8],
    ) -> Result<()> {
        self.ctx
            .gather_host_rows_raw(name, row_indices, dst)
            .map_err(LlamaError::format)
    }

    pub fn gather_host_rows_f32_into(
        &self,
        name: &str,
        row_indices: &[usize],
        out: &mut [f32],
    ) -> Result<()> {
        self.ctx
            .gather_host_rows_f32_into(name, row_indices, out)
            .map_err(LlamaError::format)
    }

    pub fn gather_host_rows_f32(&self, name: &str, row_indices: &[usize]) -> Result<Vec<f32>> {
        self.ctx
            .gather_host_rows_f32(name, row_indices)
            .map_err(LlamaError::format)
    }

    pub fn tensor_placement(&self, name: &str) -> TensorPlacement {
        self.ctx.tensor_placement(name)
    }

    pub fn host_mmap_total_bytes(&self) -> usize {
        self.ctx.host_mmap_total_bytes()
    }
}

impl GgufWeightLayout {
    /// Keep skipped entries visible to the mixed-shard loader so only local
    /// rows enter a stage's arena, even for a single-file checkpoint.
    pub fn nemochonk_stage(
        model: &crate::LlamaModel,
        layers: std::ops::Range<usize>,
    ) -> Result<Self> {
        let count = model.require_nemochonk()?.block_count;
        if layers.is_empty() || layers.end > count {
            return Err(LlamaError::format(format!("invalid NemoChonk stage {layers:?}")));
        }
        Self::from_tensors_with_placement(model.gguf.tensors.iter().cloned(), |tensor| {
            let local = match tensor.name.as_str() {
                "token_embd.weight" => layers.start == 0,
                "hc_head_read.weight" | "output_norm.weight" | "output.weight" => layers.end == count,
                name => layer_weight(name).is_some_and(|(i, _)| layers.contains(&i)),
            };
            if local { TensorPlacement::DeviceResident } else { TensorPlacement::Skip }
        })
    }

    /// Keep a full inventory so the mmap loader sees every skipped tensor in
    /// a mixed shard. The bridge norm belongs to the last encoder layer.
    pub fn deepseek_v41_stage(
        model: &crate::LlamaModel,
        layers: std::ops::Range<usize>,
    ) -> Result<Self> {
        let cfg = model.require_deepseek_v41()?;
        if layers.is_empty() || layers.end > cfg.n_layers() {
            return Err(LlamaError::format(format!("invalid DeepSeek stage {layers:?}")));
        }
        let head = layers.end == cfg.n_layers();
        let draft = head && model.load_mtp();
        Self::from_tensors_with_placement(model.gguf.tensors.iter().cloned(), |tensor| {
            let name = tensor.name.as_str();
            let local = match name {
                "token_embd.weight" | "model.embed_tokens.weight" => layers.start == 0,
                "enc_output_norm.weight" | "model.enc_output_norm.weight" => {
                    layers.contains(&(cfg.num_encoder_layers - 1))
                }
                "output_norm.weight" | "output.weight" | "model.norm.weight"
                    | "lm_head.weight" => head,
                _ if name.starts_with("mtp.") || name.starts_with("dspark.") => draft,
                _ => match layer_weight(name) {
                    Some((_, suffix)) if suffix.starts_with("nextn.") || suffix.starts_with("dspark.") => {
                        draft
                    }
                    Some((index, _)) => layers.contains(&index),
                    None => engram_table_layer(name).is_some_and(|index| layers.contains(&index)),
                },
            };
            if local {
                TensorPlacement::DeviceResident
            } else {
                TensorPlacement::Skip
            }
        })
    }

    pub fn from_tensors(tensors: impl IntoIterator<Item = GgufTensorInfo>) -> Result<Self> {
        Self::from_tensors_with_placement(tensors, |_| TensorPlacement::DeviceResident)
    }

    pub fn from_tensors_with_placement(
        tensors: impl IntoIterator<Item = GgufTensorInfo>,
        classify: impl FnMut(&GgufTensorInfo) -> TensorPlacement,
    ) -> Result<Self> {
        let mut dedup = BTreeMap::new();
        for tensor in tensors {
            dedup.entry(tensor.name.clone()).or_insert(tensor);
        }

        Self {
            tensors: dedup.into_values().collect(),
            total_bytes: 0,
            placements: BTreeMap::new(),
        }
        .with_placement(classify)
    }

    pub fn with_placement(
        mut self,
        mut classify: impl FnMut(&GgufTensorInfo) -> TensorPlacement,
    ) -> Result<Self> {
        let mut placements = BTreeMap::new();
        let mut device_tensors = Vec::with_capacity(self.tensors.len());
        for tensor in &self.tensors {
            let placement = weight_placement(tensor, classify(tensor));
            if placement != TensorPlacement::DeviceResident {
                placements.insert(tensor.name.clone(), placement);
            } else {
                device_tensors.push(tensor);
            }
        }
        self.total_bytes = padded_total_bytes_refs(&device_tensors)?;
        self.placements = placements;
        Ok(self)
    }

    /// Classify PLE n-gram tables as `HostMmap` by default (or `DeviceResident`
    /// when `ple_in_vram` is true), keeping all other tensors `DeviceResident`.
    pub fn with_ple_placement(self, ple_in_vram: bool) -> Result<Self> {
        self.with_placement(|tensor| classify_ple_tensor_placement(tensor, ple_in_vram))
    }

    pub fn placement(&self, name: &str) -> TensorPlacement {
        self.placements
            .get(name)
            .copied()
            .unwrap_or(TensorPlacement::DeviceResident)
    }

    pub fn host_mmap_bytes(&self) -> Result<usize> {
        let mut total = 0usize;
        for tensor in &self.tensors {
            if self.placement(&tensor.name) == TensorPlacement::HostMmap {
                let size_bytes = usize::try_from(tensor.size_bytes).map_err(|_| {
                    LlamaError::format(format!(
                        "tensor '{}' size {} does not fit in usize",
                        tensor.name, tensor.size_bytes
                    ))
                })?;
                total = total.checked_add(size_bytes).ok_or_else(|| {
                    LlamaError::format(format!(
                        "overflow computing host-mmap total bytes for tensor '{}'",
                        tensor.name
                    ))
                })?;
            }
        }
        Ok(total)
    }

    pub fn allocate_context(&self) -> Result<LoadedGgufWeights> {
        self.allocate_context_with_extra(0)
    }

    pub fn allocate_context_with_extra(&self, extra_bytes: usize) -> Result<LoadedGgufWeights> {
        let device_tensors: Vec<&GgufTensorInfo> = self
            .tensors
            .iter()
            .filter(|tensor| self.placement(&tensor.name) == TensorPlacement::DeviceResident)
            .collect();
        allocate_context_for_tensors(&device_tensors, extra_bytes)
    }

    pub fn allocate_and_load(&self, gguf: &GgufFile) -> Result<LoadedGgufWeights> {
        self.allocate_and_load_with_extra(gguf, 0)
    }

    pub fn allocate_and_load_with_extra(
        &self,
        gguf: &GgufFile,
        extra_bytes: usize,
    ) -> Result<LoadedGgufWeights> {
        self.allocate_and_load_with_placement(gguf, extra_bytes, |tensor| {
            self.placement(&tensor.name)
        })
    }

    pub fn allocate_and_load_with_placement(
        &self,
        gguf: &GgufFile,
        extra_bytes: usize,
        mut classify: impl FnMut(&GgufTensorInfo) -> TensorPlacement,
    ) -> Result<LoadedGgufWeights> {
        let mut device_tensors = Vec::with_capacity(self.tensors.len());
        let mut host_tensors = Vec::new();
        for tensor in &self.tensors {
            match weight_placement(tensor, classify(tensor)) {
                TensorPlacement::DeviceResident => device_tensors.push(tensor),
                TensorPlacement::HostMmap => host_tensors.push(tensor),
                TensorPlacement::Skip => {}
            }
        }

        let mut loaded = allocate_context_for_tensors(&device_tensors, extra_bytes)?;

        // One bulk read per shard for the device-resident arena instead of a
        // seek+read per tensor: keeps NVMe queues full and works across both
        // single-file and multi-shard split GGUFs.
        debug_assert_eq!(loaded.ctx.ro_split(), 0);
        load_device_tensors_into_arena(&mut loaded, gguf, &device_tensors)?;

        if !host_tensors.is_empty() {
            let mut host_regions: BTreeMap<u16, usize> = BTreeMap::new();
            for tensor in host_tensors {
                let loc = gguf.tensor_location(&tensor.name)?;
                let region_index = match host_regions.get(&loc.shard_index).copied() {
                    Some(idx) => idx,
                    None => {
                        let shard = gguf.shards().get(usize::from(loc.shard_index)).ok_or_else(|| {
                            LlamaError::format(format!(
                                "invalid shard index {} for tensor '{}'",
                                loc.shard_index, tensor.name
                            ))
                        })?;
                        let region = Arc::new(
                            MappedRegion::map_file(&shard.path).map_err(LlamaError::unsupported)?,
                        );
                        let idx = loaded.ctx.add_host_ro_region(region, Some(loc.shard_index));
                        host_regions.insert(loc.shard_index, idx);
                        idx
                    }
                };
                register_host_tensor_at_offset(&mut loaded.ctx, tensor, region_index, loc.absolute_offset)?;
            }
        }

        Ok(loaded)
    }

    /// Mapped path: weights served straight from read-only mmaps of the gguf
    /// shard files (clean file-backed pages, lazy page-in) at their file
    /// offsets; caches/activations get a separate owned dirty region of
    /// `extra_bytes`. Returns None when mapping is unavailable so callers
    /// fall back EXACTLY to the owned-arena path.
    pub fn map_and_load(&self, gguf: &GgufFile, extra_bytes: usize) -> Option<LoadedGgufWeights> {
        self.map_and_load_with_placement(gguf, extra_bytes, |tensor| self.placement(&tensor.name))
    }

    /// Placement-aware mapped load:
    /// - Pure `DeviceResident` shards map zero-copy into `Context::ro_regions`
    ///   below `ro_split()`.
    /// - Pure `HostMmap` shards map as `TensorPlacement::HostMmap` `RoRegion`s
    ///   outside `ro_split()` (zero GPU upload!).
    /// - Pure `Skip` shards are never mapped or read at all.
    /// - Mixed shards (combining `DeviceResident` with `HostMmap` or `Skip`)
    ///   keep `HostMmap` tensors in a host-only `RoRegion` and pack ONLY their
    ///   `DeviceResident` tensors into the owned arena so neither `HostMmap`
    ///   nor `Skip` bytes enter `ro_split()` or GPU uploads.
    pub fn map_and_load_with_placement(
        &self,
        gguf: &GgufFile,
        extra_bytes: usize,
        mut classify: impl FnMut(&GgufTensorInfo) -> TensorPlacement,
    ) -> Option<LoadedGgufWeights> {
        let shard_count = gguf.shard_count();
        let mut shard_has_device = vec![false; shard_count];
        let mut shard_has_host = vec![false; shard_count];
        let mut shard_has_skip = vec![false; shard_count];

        let mut device_entries: Vec<(&GgufTensorInfo, u16, u64)> = Vec::new();
        let mut host_entries: Vec<(&GgufTensorInfo, u16, u64)> = Vec::new();

        for tensor in &self.tensors {
            match weight_placement(tensor, classify(tensor)) {
                TensorPlacement::DeviceResident => {
                    let loc = match gguf.tensor_location(&tensor.name) {
                        Ok(loc) => loc,
                        Err(err) => {
                            eprintln!(
                                "llama: cannot locate tensor '{}' ({}) — using the owned-arena weight path",
                                tensor.name, err
                            );
                            return None;
                        }
                    };
                    shard_has_device[usize::from(loc.shard_index)] = true;
                    device_entries.push((tensor, loc.shard_index, loc.absolute_offset));
                }
                TensorPlacement::HostMmap => {
                    let loc = match gguf.tensor_location(&tensor.name) {
                        Ok(loc) => loc,
                        Err(err) => {
                            eprintln!(
                                "llama: cannot locate host-mmap tensor '{}' ({}) — using the owned-arena weight path",
                                tensor.name, err
                            );
                            return None;
                        }
                    };
                    shard_has_host[usize::from(loc.shard_index)] = true;
                    host_entries.push((tensor, loc.shard_index, loc.absolute_offset));
                }
                TensorPlacement::Skip => {
                    if let Some(shard_idx) = gguf.tensor_shard_index(&tensor.name) {
                        if let Some(slot) = shard_has_skip.get_mut(usize::from(shard_idx)) {
                            *slot = true;
                        }
                    }
                }
            }
        }

        // A partial inventory can omit a table sharing a device shard. A
        // whole-shard mapping would still upload every byte of that table.
        if self.tensors.len() < gguf.tensors.len() {
            for tensor in &gguf.tensors {
                if is_engram_table_tensor_name(&tensor.name) {
                    let shard = gguf.tensor_shard_index(&tensor.name)?;
                    shard_has_skip[usize::from(shard)] = true;
                }
            }
        }

        let prefault = matches!(
            std::env::var("MAKEPAD_LLAMA_PREFAULT").as_deref(),
            Ok("1") | Ok("on")
        );

        let mut ro_regions: Vec<RoRegion> = Vec::new();
        let mut device_shard_base: Vec<Option<usize>> = vec![None; shard_count];
        let mut host_shard_region_idx: Vec<Option<usize>> = vec![None; shard_count];
        let mut ro_cursor = 0usize;

        for (shard_idx, shard) in gguf.shards().iter().enumerate() {
            let has_dev = shard_has_device[shard_idx];
            let has_host = shard_has_host[shard_idx];
            let has_skip = shard_has_skip[shard_idx];
            let pure_device = has_dev && !has_host && !has_skip;

            if pure_device {
                let region = match MappedRegion::map_file(&shard.path) {
                    Ok(region) => Arc::new(region),
                    Err(err) => {
                        eprintln!("llama: {} — using the owned-arena weight path", err);
                        return None;
                    }
                };
                if prefault {
                    prefault_region(&region);
                }
                let next_cursor = match ro_cursor.checked_add(region.len()) {
                    Some(v) => v,
                    None => {
                        eprintln!("llama: mapped weight regions overflow usize — using the owned-arena weight path");
                        return None;
                    }
                };
                device_shard_base[shard_idx] = Some(ro_cursor);
                ro_regions.push(RoRegion::device(region, ro_cursor, Some(shard_idx as u16)));
                ro_cursor = next_cursor;
            } else if has_host {
                let region = match MappedRegion::map_file(&shard.path) {
                    Ok(region) => Arc::new(region),
                    Err(err) => {
                        eprintln!("llama: {} — using the owned-arena weight path", err);
                        return None;
                    }
                };
                let region_index = ro_regions.len();
                host_shard_region_idx[shard_idx] = Some(region_index);
                ro_regions.push(RoRegion::host_mmap(region, Some(shard_idx as u16)));
            }
        }

        let mut mapped_device = Vec::new();
        let mut arena_device = Vec::new();
        for (tensor, shard_idx, abs_offset) in device_entries {
            if let Some(base) = device_shard_base[usize::from(shard_idx)] {
                mapped_device.push((tensor, shard_idx, base, abs_offset));
            } else {
                arena_device.push(tensor);
            }
        }

        let arena_device_bytes = match padded_total_bytes_refs(&arena_device) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!(
                    "llama: cannot size mixed-shard device weights ({}) — using the owned-arena weight path",
                    err
                );
                return None;
            }
        };

        // Same padding rule as allocate_context_with_extra: page-multiple
        // dirty arena so the Metal no-copy buffer wraps it directly.
        let dirty_unpadded = arena_device_bytes.checked_add(extra_bytes)?;
        let dirty_size = ggml_pad(dirty_unpadded, GGML_MEM_ALIGN).next_multiple_of(16384);
        let mut ctx = match Context::new_with_ro_regions(ro_regions, dirty_size) {
            Ok(ctx) => ctx,
            Err(err) => {
                eprintln!("llama: {} — using the owned-arena weight path", err);
                return None;
            }
        };

        let mut tensor_ids = BTreeMap::new();
        for (tensor, shard_idx, logical_base, abs_offset) in mapped_device {
            let shard = &gguf.shards()[usize::from(shard_idx)];
            match map_tensor_at_file_offset(&mut ctx, shard.file_size, logical_base, abs_offset, tensor) {
                Ok(id) => {
                    tensor_ids.insert(tensor.name.clone(), id);
                }
                Err(err) => {
                    eprintln!(
                        "llama: cannot map tensor '{}' ({}) — using the owned-arena weight path",
                        tensor.name, err
                    );
                    return None;
                }
            }
        }

        if !arena_device.is_empty() {
            let arena_ids = match allocate_tensor_ids_refs(&mut ctx, &arena_device) {
                Ok(ids) => ids,
                Err(err) => {
                    eprintln!(
                        "llama: cannot allocate mixed-shard device tensors ({}) — using the owned-arena weight path",
                        err
                    );
                    return None;
                }
            };
            tensor_ids.extend(arena_ids);
        }

        for (tensor, shard_idx, abs_offset) in host_entries {
            let Some(region_index) = host_shard_region_idx[usize::from(shard_idx)] else {
                eprintln!(
                    "llama: missing host-mmap region for shard {} — using the owned-arena weight path",
                    shard_idx
                );
                return None;
            };
            if let Err(err) = register_host_tensor_at_offset(&mut ctx, tensor, region_index, abs_offset) {
                eprintln!(
                    "llama: cannot register host-mmap tensor '{}' ({}) — using the owned-arena weight path",
                    tensor.name, err
                );
                return None;
            }
        }

        let mut loaded = LoadedGgufWeights { ctx, tensor_ids };
        if !arena_device.is_empty() {
            if let Err(err) = load_device_tensors_into_arena(&mut loaded, gguf, &arena_device) {
                eprintln!(
                    "llama: cannot load mixed-shard device tensors ({}) — using the owned-arena weight path",
                    err
                );
                return None;
            }
        }

        Some(loaded)
    }
}

fn prefault_region(region: &MappedRegion) {
    // Lazy page-in makes the load look instant and hands the bill to
    // whoever touches the weights first — the first forward pass —
    // where it is paid at demand-fault speed. `prefault` pulls that work
    // forward into the load, where it is both faster and visible.
    let started = std::time::Instant::now();
    region.prefault();
    let seconds = started.elapsed().as_secs_f64();
    let gb = region.len() as f64 / (1u64 << 30) as f64;
    let (resident, pages) = region.residency();
    eprintln!(
        "llama: prefaulted {:.2} GB in {:.2} s ({:.2} GB/s, {:.1}% resident)",
        gb,
        seconds,
        gb / seconds,
        100.0 * resident as f64 / pages.max(1) as f64
    );
}

fn allocate_context_for_tensors(
    tensors: &[&GgufTensorInfo],
    extra_bytes: usize,
) -> Result<LoadedGgufWeights> {
    // Page-multiple arena: lets the Metal backend wrap it zero-copy
    // (newBufferWithBytesNoCopy needs page-aligned base + page-multiple
    // length; large mallocs are page-aligned on macOS). 16384 covers
    // both 4K and 16K page targets.
    let total_bytes = padded_total_bytes_refs(tensors)?;
    let mem_size = ggml_pad(
        total_bytes
            .checked_add(extra_bytes)
            .ok_or_else(|| LlamaError::format("overflow computing gguf context size"))?,
        GGML_MEM_ALIGN,
    )
    .next_multiple_of(16384);
    let mut ctx = Context::new(InitParams {
        mem_size,
        mem_buffer: None,
        no_alloc: false,
    });
    let tensor_ids = allocate_tensor_ids_refs(&mut ctx, tensors)?;
    Ok(LoadedGgufWeights { ctx, tensor_ids })
}

fn load_device_tensors_into_arena(
    loaded: &mut LoadedGgufWeights,
    gguf: &GgufFile,
    tensors: &[&GgufTensorInfo],
) -> Result<()> {
    if tensors.is_empty() {
        return Ok(());
    }
    let ro_split = loaded.ctx.ro_split();
    let mut by_shard: BTreeMap<u16, Vec<Placement>> = BTreeMap::new();
    for tensor in tensors {
        let tensor_id = loaded.tensor_id(&tensor.name).ok_or_else(|| {
            LlamaError::format(format!("missing loaded tensor '{}'", tensor.name))
        })?;
        let entry = loaded
            .ctx
            .tensor(tensor_id)
            .ok_or_else(|| LlamaError::format("loaded tensor id is invalid"))?;
        let logical_dst = entry.data_offset.ok_or_else(|| {
            LlamaError::format(format!("tensor '{}' has no arena offset", tensor.name))
        })?;
        let buf_dst = logical_dst.checked_sub(ro_split).ok_or_else(|| {
            LlamaError::format(format!(
                "tensor '{}' arena offset {} is inside read-only split {}",
                tensor.name, logical_dst, ro_split
            ))
        })?;
        let nbytes = entry.nbytes();
        let size_bytes = usize::try_from(tensor.size_bytes).map_err(|_| {
            LlamaError::format(format!(
                "tensor '{}' size {} does not fit in usize",
                tensor.name, tensor.size_bytes
            ))
        })?;
        if nbytes != size_bytes {
            return Err(LlamaError::format(format!(
                "tensor '{}' size {} does not match gguf size {}",
                tensor.name, nbytes, size_bytes
            )));
        }
        let loc = gguf.tensor_location(&tensor.name)?;
        by_shard.entry(loc.shard_index).or_default().push(Placement {
            file_offset: loc.absolute_offset,
            dst_offset: buf_dst as u64,
            len: tensor.size_bytes,
        });
    }

    for (shard_idx, placed) in by_shard {
        let shard = gguf.shards().get(usize::from(shard_idx)).ok_or_else(|| {
            LlamaError::format(format!("invalid gguf shard index {}", shard_idx))
        })?;
        read_placed(&shard.path, loaded.ctx.mem_buffer_mut(), &placed)
            .map_err(LlamaError::format)?;
    }
    Ok(())
}

fn map_tensor_at_file_offset(
    ctx: &mut Context,
    shard_file_size: u64,
    logical_base: usize,
    abs_offset: u64,
    tensor: &GgufTensorInfo,
) -> Result<TensorId> {
    let start = usize::try_from(abs_offset)
        .map_err(|_| LlamaError::format("tensor offset does not fit in usize"))?;
    let size_bytes = usize::try_from(tensor.size_bytes)
        .map_err(|_| LlamaError::format("tensor size does not fit in usize"))?;
    let end = start
        .checked_add(size_bytes)
        .ok_or_else(|| LlamaError::format("tensor byte range overflow"))?;
    let file_size = usize::try_from(shard_file_size)
        .map_err(|_| LlamaError::format("file size does not fit in usize"))?;
    if end > file_size {
        return Err(LlamaError::format(format!(
            "tensor range [{}..{}) exceeds file size {}",
            start, end, file_size
        )));
    }
    let logical_offset = logical_base
        .checked_add(start)
        .ok_or_else(|| LlamaError::format("logical tensor offset overflow"))?;
    let dims = tensor_extents_i64(tensor)?;
    let id = ctx
        .new_named_tensor_at_offset(
            tensor.name.clone(),
            tensor.tensor_type,
            dims.len(),
            &dims,
            BufferUsage::Weights,
            logical_offset,
        )
        .map_err(LlamaError::format)?;
    let nbytes = ctx
        .tensor(id)
        .ok_or_else(|| LlamaError::format("mapped tensor id is invalid"))?
        .nbytes();
    if nbytes != size_bytes {
        return Err(LlamaError::format(format!(
            "computed tensor size {} does not match gguf size {}",
            nbytes, size_bytes
        )));
    }
    Ok(id)
}

fn register_host_tensor_at_offset(
    ctx: &mut Context,
    tensor: &GgufTensorInfo,
    ro_region_index: usize,
    abs_offset: u64,
) -> Result<usize> {
    let start = usize::try_from(abs_offset)
        .map_err(|_| LlamaError::format("host tensor offset does not fit in usize"))?;
    let size_bytes = usize::try_from(tensor.size_bytes)
        .map_err(|_| LlamaError::format("host tensor size does not fit in usize"))?;
    let dims = tensor_extents_i64(tensor)?;
    let idx = ctx
        .register_host_mmap_tensor(
            tensor.name.clone(),
            tensor.tensor_type,
            dims.len(),
            &dims,
            ro_region_index,
            start,
        )
        .map_err(LlamaError::format)?;
    let registered_bytes = ctx
        .host_tensors()
        .get(idx)
        .ok_or_else(|| LlamaError::format("registered host tensor index is invalid"))?
        .size_bytes;
    if registered_bytes != size_bytes {
        return Err(LlamaError::format(format!(
            "computed host tensor size {} does not match gguf size {}",
            registered_bytes, size_bytes
        )));
    }
    #[cfg(unix)]
    if is_engram_table_tensor_name(&tensor.name) {
        use std::ffi::{c_int, c_void};
        extern "C" {
            fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
        }
        const MADV_RANDOM: c_int = 1;
        let page = MappedRegion::page_size()
            .ok_or_else(|| LlamaError::unsupported("cannot determine mmap page size"))?;
        let region = &ctx.ro_regions()[ro_region_index].region;
        let pages = &region.as_slice()[start - start % page..start + size_bytes];
        // SAFETY: registration checked the range in the live mapping. The
        // address is page-aligned and this hint only changes read-ahead.
        if unsafe { madvise(pages.as_ptr() as *mut c_void, pages.len(), MADV_RANDOM) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(idx)
}

fn allocate_tensor_ids_refs(
    ctx: &mut Context,
    tensors: &[&GgufTensorInfo],
) -> Result<BTreeMap<String, TensorId>> {
    let mut tensor_ids = BTreeMap::new();
    for tensor in tensors {
        let dims = tensor_extents_i64(tensor)?;
        let id = ctx
            .new_named_tensor(
                tensor.name.clone(),
                tensor.tensor_type,
                dims.len(),
                &dims,
                BufferUsage::Weights,
            )
            .map_err(LlamaError::format)?;
        tensor_ids.insert(tensor.name.clone(), id);
    }
    Ok(tensor_ids)
}

fn padded_total_bytes_refs(tensors: &[&GgufTensorInfo]) -> Result<usize> {
    let mut total = 0usize;
    for tensor in tensors {
        total = ggml_pad(total, GGML_MEM_ALIGN);
        let size_bytes = usize::try_from(tensor.size_bytes).map_err(|_| {
            LlamaError::format(format!(
                "tensor '{}' size {} does not fit in usize",
                tensor.name, tensor.size_bytes
            ))
        })?;
        total = total.checked_add(size_bytes).ok_or_else(|| {
            LlamaError::format(format!(
                "overflow computing total bytes for tensor '{}'",
                tensor.name
            ))
        })?;
    }
    Ok(ggml_pad(total, GGML_MEM_ALIGN))
}

fn tensor_extents_i64(tensor: &GgufTensorInfo) -> Result<Vec<i64>> {
    tensor
        .dimensions
        .iter()
        .map(|&dim| {
            i64::try_from(dim).map_err(|_| {
                LlamaError::format(format!(
                    "tensor '{}' dimension {} does not fit in i64",
                    tensor.name, dim
                ))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::{GgufKeyValue, GgufString, GgufValue};
    use crate::TensorType;
    use makepad_ai_loader::formats::gguf_write::{create, write_range, TensorSpec};
    use makepad_ai_loader::quant::quantize_f32_to_q8_0;
    use std::fs::OpenOptions;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "makepad-llm-weights-{}-{}-{}",
                prefix,
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn f32_bytes(values: &[f32]) -> Vec<u8> {
        values.iter().copied().flat_map(f32::to_le_bytes).collect()
    }

    fn write_shard(
        path: &Path,
        kv: &[GgufKeyValue],
        tensors: &[(&str, Vec<u64>, TensorType, Vec<u8>)],
    ) {
        let specs: Vec<TensorSpec> = tensors
            .iter()
            .map(|(name, dims, ty, _)| TensorSpec {
                name: (*name).to_owned(),
                dimensions: dims.clone(),
                tensor_type: *ty,
            })
            .collect();
        let layout = create(path, kv, &specs).expect("create gguf");
        let mut file = OpenOptions::new().write(true).open(path).expect("open gguf");
        for (idx, (_, _, _, bytes)) in tensors.iter().enumerate() {
            write_range(&mut file, &layout, idx, 0, bytes).expect("write tensor");
        }
    }

    fn split_kvs(no: u16, count: u16, total_tensors: u64) -> Vec<GgufKeyValue> {
        let mut kvs = vec![
            GgufKeyValue {
                key: "split.no".to_owned(),
                value: GgufValue::Uint16(no),
            },
            GgufKeyValue {
                key: "split.count".to_owned(),
                value: GgufValue::Uint16(count),
            },
            GgufKeyValue {
                key: "split.tensors.count".to_owned(),
                value: GgufValue::Uint64(total_tensors),
            },
        ];
        if no == 0 {
            kvs.insert(
                0,
                GgufKeyValue {
                    key: "general.architecture".to_owned(),
                    value: GgufValue::String(GgufString::new(b"toy".to_vec())),
                },
            );
        }
        kvs
    }

    #[test]
    fn deepseek_v41_stage_residency_and_iq_rows() {
        let fixture = crate::MiniDeepSeekV41::new().unwrap();
        let model = crate::LlamaModel::load(fixture.path()).unwrap();
        let gguf = &model.gguf;
        let table = "blk.1.engram.embd.weight";
        let other_table = "blk.3.engram.embd.weight";
        let table_bytes = model.tensor(table).unwrap().size_bytes as usize;
        assert!(table_bytes > 0);
        let layout = GgufWeightLayout::deepseek_v41_stage(&model, 0..2).unwrap();
        let mut device_bytes = 0;
        for tensor in &gguf.tensors {
            let name = tensor.name.as_str();
            let expected = if name == table {
                TensorPlacement::HostMmap
            } else if name == "token_embd.weight"
                || name.starts_with("blk.0.") || name.starts_with("blk.1.")
            {
                device_bytes += ggml_pad(tensor.size_bytes as usize, GGML_MEM_ALIGN);
                TensorPlacement::DeviceResident
            } else {
                TensorPlacement::Skip
            };
            assert_eq!(layout.placement(name), expected, "{name}");
        }
        assert_eq!(layout.total_bytes, device_bytes);
        assert_eq!(layout.host_mmap_bytes().unwrap(), table_bytes);
        for loaded in [
            layout.allocate_and_load(gguf).unwrap(),
            layout.map_and_load(gguf, 0).unwrap(),
        ] {
            let ctx = &loaded.ctx;
            assert_eq!(ctx.ro_split(), 0);
            assert_eq!(ctx.ro_regions().len(), 1);
            assert_eq!(ctx.ro_regions()[0].shard_index, Some(0));
            assert!(ctx.ro_regions()[0].logical_base.is_none());
            assert_eq!(ctx.host_mmap_total_bytes(), table_bytes);
            assert_eq!(ctx.tensor_placement(other_table), TensorPlacement::Skip);
            assert_eq!(ggml_pad(ctx.used_mem(), GGML_MEM_ALIGN), device_bytes);
            assert_eq!(ctx.mem_size(), device_bytes.next_multiple_of(16384));
            for tensor in &gguf.tensors {
                let name = tensor.name.as_str();
                assert_eq!(ctx.tensor_placement(name), layout.placement(name), "{name}");
                if layout.placement(name) != TensorPlacement::DeviceResident {
                    assert!(loaded.tensor_id(name).is_none());
                }
            }
            for ty in [TensorType::IQ3Xxs, TensorType::IQ2S, TensorType::IQ2Xs] {
                let t = ctx.tensors().iter().find(|t| t.desc.ty == ty).unwrap();
                let width = t.ne[0] as usize;
                let rows = ctx.tensor_rows_f32(t.id, 0..2).unwrap();
                assert_eq!(rows.len(), 2 * width);
                assert!(rows.iter().any(|&v| v != 0.0));
                assert_eq!(ctx.tensor_rows_f32(t.id, 1..2).unwrap(), rows[width..]);
                assert!(ctx.tensor_rows_f32(t.id, 0..t.nrows() as usize + 1).is_err());
            }
        }

        // Even a custom inventory requesting just the table must allocate
        // zero device bytes, including the page-rounded arena and RO split.
        let host_only = GgufWeightLayout::from_tensors([model.tensor(table).unwrap().clone()]).unwrap();
        assert_eq!(host_only.total_bytes, 0);
        for loaded in [
            host_only.allocate_and_load(gguf).unwrap(),
            host_only.map_and_load(gguf, 0).unwrap(),
        ] {
            assert_eq!(loaded.ctx.mem_size(), 0);
            assert_eq!(loaded.ctx.used_mem(), 0);
            assert!(loaded.tensor_ids.is_empty());
            assert_eq!(loaded.ctx.host_mmap_total_bytes(), table_bytes);
        }
        let embedding = model.tensor("token_embd.weight").unwrap();
        let partial = GgufWeightLayout::from_tensors([embedding.clone()]).unwrap();
        let loaded = partial.map_and_load(gguf, 0).unwrap();
        assert_eq!(loaded.ctx.ro_split(), 0);
        assert_eq!(loaded.ctx.used_mem(), embedding.size_bytes as usize);
        assert_eq!(loaded.ctx.host_mmap_total_bytes(), 0);
        let other = GgufWeightLayout::deepseek_v41_stage(&model, 3..4).unwrap();
        assert_eq!(other.placement(other_table), TensorPlacement::HostMmap);
        assert_eq!(other.placement(table), TensorPlacement::Skip);
        assert!(GgufWeightLayout::deepseek_v41_stage(&model, 2..2).is_err());
        assert!(GgufWeightLayout::deepseek_v41_stage(&model, 0..9).is_err());
    }

    #[test]
    fn deepseek_v41_engram_table_aliases() {
        for name in [
            "blk.14.engram.embd.weight", "blk.14.engram_table.weight", "engram.layer_14.weight",
            "model.layers.14.engram.embd.weight", "model.layers.14.engram_table.weight",
        ] {
            assert!(is_engram_table_tensor_name(name));
            assert_eq!(engram_table_layer(name), Some(14));
        }
        for name in [
            "blk.14.engram.k_proj.weight", "blk.14.engram.q_norm.weight", "token_embd.weight",
            "engram.layer_14.k_proj.weight", "blk.x.engram_table.weight",
        ] {
            assert!(!is_engram_table_tensor_name(name));
        }
    }

    #[test]
    fn two_shard_gguf_loads_via_owned_and_mapped_paths() {
        let dir = TempDir::new("two-shard");
        let shard0 = dir.0.join("weights-00001-of-00002.gguf");
        let shard1 = dir.0.join("weights-00002-of-00002.gguf");

        let t0 = f32_bytes(&[1.0, 2.0, 3.0, 4.0]);
        let t1 = f32_bytes(&[5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0]);
        write_shard(
            &shard0,
            &split_kvs(0, 2, 2),
            &[("blk.0.w", vec![4], TensorType::F32, t0.clone())],
        );
        write_shard(
            &shard1,
            &split_kvs(1, 2, 2),
            &[("blk.1.w", vec![4, 2], TensorType::F32, t1.clone())],
        );

        let gguf = GgufFile::open(&shard0).expect("open 2-shard gguf");
        let layout = GgufWeightLayout::from_tensors(gguf.tensors.clone()).unwrap();

        let owned = layout.allocate_and_load(&gguf).expect("owned 2-shard load");
        assert_eq!(owned.ctx.ro_split(), 0);
        assert_eq!(owned.ctx.tensor_data(owned.require_tensor_id("blk.0.w").unwrap()).unwrap(), t0);
        assert_eq!(owned.ctx.tensor_data(owned.require_tensor_id("blk.1.w").unwrap()).unwrap(), t1);

        if let Some(mapped) = layout.map_and_load(&gguf, 0) {
            assert_eq!(mapped.ctx.ro_regions().len(), 2);
            assert!(mapped.ctx.ro_region().is_none());
            let expected_split =
                mapped.ctx.ro_regions()[0].len() + mapped.ctx.ro_regions()[1].len();
            assert_eq!(mapped.ctx.ro_split(), expected_split);
            assert_eq!(
                mapped.ctx.tensor_data(mapped.require_tensor_id("blk.0.w").unwrap()).unwrap(),
                t0
            );
            assert_eq!(
                mapped.ctx.tensor_data(mapped.require_tensor_id("blk.1.w").unwrap()).unwrap(),
                t1
            );
            let first_chunk = mapped.ctx.ro_chunk_at(0, expected_split).unwrap();
            assert_eq!(first_chunk.len(), mapped.ctx.ro_regions()[0].len());
        }
    }

    #[test]
    fn host_mmap_placement_has_zero_gpu_upload_and_gathers_rows() {
        let dir = TempDir::new("host-mmap");
        let shard0 = dir.0.join("ple-00001-of-00002.gguf");
        let shard1 = dir.0.join("ple-00002-of-00002.gguf");

        let trunk_bytes = f32_bytes(&[1.25, -2.5, 3.75, 4.0]);
        let ple_f32_rows: Vec<f32> = (0..32).map(|i| i as f32 * 0.5).collect();
        let ple_f32_bytes = f32_bytes(&ple_f32_rows);

        // 4 rows x 32 cols quantized as Q8_0 (one 32-element block per row).
        let ple_q8_src: Vec<f32> = (0..4 * 32)
            .map(|i| ((i as i32 % 17) - 8) as f32 * 0.25)
            .collect();
        let ple_q8_bytes = quantize_f32_to_q8_0(&ple_q8_src);

        write_shard(
            &shard0,
            &split_kvs(0, 2, 3),
            &[("trunk.weight", vec![4], TensorType::F32, trunk_bytes.clone())],
        );
        write_shard(
            &shard1,
            &split_kvs(1, 2, 3),
            &[
                (
                    "ple_f32.weight",
                    vec![8, 4],
                    TensorType::F32,
                    ple_f32_bytes.clone(),
                ),
                (
                    "ple_q8.weight",
                    vec![32, 4],
                    TensorType::Q8_0,
                    ple_q8_bytes.clone(),
                ),
            ],
        );

        let gguf = GgufFile::open(&shard0).expect("open split ple gguf");
        let layout = GgufWeightLayout::from_tensors_with_placement(gguf.tensors.clone(), |t| {
            if t.name.starts_with("ple_") {
                TensorPlacement::HostMmap
            } else {
                TensorPlacement::DeviceResident
            }
        })
        .unwrap();

        assert_eq!(layout.total_bytes, ggml_pad(trunk_bytes.len(), GGML_MEM_ALIGN));
        assert_eq!(
            layout.host_mmap_bytes().unwrap(),
            ple_f32_bytes.len() + ple_q8_bytes.len()
        );

        let mapped = layout
            .map_and_load(&gguf, 0)
            .expect("unix mmap should load split host-mmap layout");
        assert_eq!(mapped.ctx.ro_regions().len(), 2);
        assert_eq!(mapped.ctx.ro_regions()[0].placement, TensorPlacement::DeviceResident);
        assert_eq!(mapped.ctx.ro_regions()[1].placement, TensorPlacement::HostMmap);
        assert!(mapped.ctx.ro_regions()[1].logical_base.is_none());
        // Only shard 0 contributes to ro_split() (zero GPU upload of shard 1).
        assert_eq!(mapped.ctx.ro_split(), mapped.ctx.ro_regions()[0].len());
        assert!(mapped.ctx.ro_region().is_some());
        assert_eq!(mapped.ctx.tensors().len(), 1);
        assert_eq!(mapped.ctx.host_tensors().len(), 2);
        assert_eq!(mapped.tensor_placement("trunk.weight"), TensorPlacement::DeviceResident);
        assert_eq!(mapped.tensor_placement("ple_f32.weight"), TensorPlacement::HostMmap);
        assert_eq!(mapped.tensor_placement("ple_q8.weight"), TensorPlacement::HostMmap);
        assert!(mapped.tensor_id("ple_f32.weight").is_none());
        assert!(mapped.tensor_id("ple_q8.weight").is_none());
        assert_eq!(
            mapped
                .ctx
                .tensor_data(mapped.require_tensor_id("trunk.weight").unwrap())
                .unwrap(),
            trunk_bytes
        );

        // Exact F32 row gather from host mmap.
        let gathered_f32 = mapped
            .gather_host_rows_f32("ple_f32.weight", &[3, 0, 2])
            .unwrap();
        let mut expected_f32 = Vec::new();
        for row in [3usize, 0, 2] {
            expected_f32.extend_from_slice(&ple_f32_rows[row * 8..(row + 1) * 8]);
        }
        assert_eq!(gathered_f32, expected_f32);

        // Zero-copy raw row slice & batch raw gather.
        assert_eq!(
            mapped.host_tensor_row_bytes("ple_f32.weight", 2).unwrap(),
            &ple_f32_bytes[2 * 32..3 * 32]
        );
        let mut raw_buf = vec![0u8; 2 * 32];
        mapped
            .gather_host_rows_raw("ple_f32.weight", &[1, 3], &mut raw_buf)
            .unwrap();
        assert_eq!(&raw_buf[..32], &ple_f32_bytes[32..64]);
        assert_eq!(&raw_buf[32..], &ple_f32_bytes[96..128]);

        // Quantized Q8_0 row gather + dequant directly from host mmap.
        let gathered_q8 = mapped.gather_host_rows_f32("ple_q8.weight", &[2, 0]).unwrap();
        assert_eq!(gathered_q8.len(), 64);
        for (i, &actual) in gathered_q8[..32].iter().enumerate() {
            let expected = ple_q8_src[2 * 32 + i];
            assert!((actual - expected).abs() < 0.03, "row 2 col {i}: {actual} vs {expected}");
        }
        for (i, &actual) in gathered_q8[32..].iter().enumerate() {
            let expected = ple_q8_src[i];
            assert!((actual - expected).abs() < 0.03, "row 0 col {i}: {actual} vs {expected}");
        }

        // Out-of-bounds row fails closed.
        assert!(mapped.gather_host_rows_f32("ple_f32.weight", &[4]).is_err());

        // Owned-arena path also keeps HostMmap strictly out of device memory.
        let owned = layout.allocate_and_load(&gguf).expect("owned + host mmap");
        assert_eq!(owned.ctx.ro_split(), 0);
        assert_eq!(owned.ctx.tensors().len(), 1);
        assert_eq!(owned.ctx.host_tensors().len(), 2);
        assert_eq!(owned.ctx.used_mem(), trunk_bytes.len());
        assert_eq!(
            owned
                .gather_host_rows_f32("ple_f32.weight", &[3, 0, 2])
                .unwrap(),
            expected_f32
        );
    }

    #[test]
    fn mixed_single_file_excludes_host_mmap_and_skip_from_device_space() {
        let dir = TempDir::new("mixed-single");
        let path = dir.0.join("single.gguf");

        let keep_bytes = f32_bytes(&[7.0, 8.0, 9.0, 10.0]);
        let host_rows: Vec<f32> = (0..16).map(|i| (i + 1) as f32).collect();
        let host_bytes = f32_bytes(&host_rows);
        let skip_bytes = vec![0xABu8; 4096];

        write_shard(
            &path,
            &[GgufKeyValue {
                key: "general.architecture".to_owned(),
                value: GgufValue::String(GgufString::new(b"toy".to_vec())),
            }],
            &[
                ("keep.weight", vec![4], TensorType::F32, keep_bytes.clone()),
                ("ple.weight", vec![4, 4], TensorType::F32, host_bytes),
                ("blk.99.skip", vec![1024], TensorType::F32, skip_bytes),
            ],
        );

        let gguf = GgufFile::open(&path).unwrap();
        let layout = GgufWeightLayout::from_tensors(gguf.tensors.clone()).unwrap();
        let loaded = layout
            .map_and_load_with_placement(&gguf, 0, |t| match t.name.as_str() {
                "ple.weight" => TensorPlacement::HostMmap,
                "blk.99.skip" => TensorPlacement::Skip,
                _ => TensorPlacement::DeviceResident,
            })
            .expect("mixed single-file load");

        // Mixed shard must NOT put host/skip bytes into ro_split() or mem_buffer.
        assert_eq!(loaded.ctx.ro_split(), 0);
        assert_eq!(loaded.ctx.tensors().len(), 1);
        assert_eq!(loaded.ctx.used_mem(), keep_bytes.len());
        assert_eq!(loaded.ctx.ro_regions().len(), 1);
        assert_eq!(loaded.ctx.ro_regions()[0].placement, TensorPlacement::HostMmap);
        assert_eq!(
            loaded
                .ctx
                .tensor_data(loaded.require_tensor_id("keep.weight").unwrap())
                .unwrap(),
            keep_bytes
        );
        assert_eq!(
            loaded.gather_host_rows_f32("ple.weight", &[2]).unwrap(),
            vec![9.0, 10.0, 11.0, 12.0]
        );
        assert_eq!(loaded.tensor_placement("blk.99.skip"), TensorPlacement::Skip);
        assert!(loaded.tensor_id("blk.99.skip").is_none());
        assert!(loaded.host_tensor("blk.99.skip").is_none());
    }

    #[test]
    fn skip_placement_never_maps_skipped_shards() {
        let dir = TempDir::new("skip-shard");
        let shard0 = dir.0.join("stage-00001-of-00002.gguf");
        let shard1 = dir.0.join("stage-00002-of-00002.gguf");

        let local_bytes = f32_bytes(&[1.0, 2.0, 3.0, 4.0]);
        let remote_bytes = f32_bytes(&[100.0, 200.0, 300.0, 400.0]);
        write_shard(
            &shard0,
            &split_kvs(0, 2, 2),
            &[("blk.0.weight", vec![4], TensorType::F32, local_bytes.clone())],
        );
        write_shard(
            &shard1,
            &split_kvs(1, 2, 2),
            &[("blk.50.weight", vec![4], TensorType::F32, remote_bytes)],
        );

        let gguf = GgufFile::open(&shard0).unwrap();
        let layout = GgufWeightLayout::from_tensors(gguf.tensors.clone()).unwrap();
        let loaded = layout
            .map_and_load_with_placement(&gguf, 0, |t| {
                if t.name.starts_with("blk.50.") {
                    TensorPlacement::Skip
                } else {
                    TensorPlacement::DeviceResident
                }
            })
            .expect("stage load");

        // Shard 1 is pure Skip -> only shard 0 is mapped.
        assert_eq!(loaded.ctx.ro_regions().len(), 1);
        assert_eq!(loaded.ctx.ro_regions()[0].shard_index, Some(0));
        assert_eq!(loaded.ctx.tensors().len(), 1);
        assert_eq!(
            loaded
                .ctx
                .tensor_data(loaded.require_tensor_id("blk.0.weight").unwrap())
                .unwrap(),
            local_bytes
        );
        assert!(loaded.tensor_id("blk.50.weight").is_none());
        assert_eq!(loaded.tensor_placement("blk.50.weight"), TensorPlacement::Skip);
    }
}
