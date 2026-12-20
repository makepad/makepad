#![forbid(unsafe_code)]

//! Per-origin VRAM, object count, and active-context LRU eviction tracker.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use makepad_web_types::{
    GpuDeviceId, GpuError, GpuLimits, GpuServiceStats, OriginGpuStats,
};

struct ActiveContext {
    id: GpuDeviceId,
    origin: String,
    last_used_seq: u64,
    lost_reason: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct OriginUsage {
    vram_bytes: u64,
    buffers: u32,
    textures: u32,
    pipelines: u32,
}

struct QuotaInner {
    next_device_id: u64,
    use_seq: u64,
    device_lost_count: u64,
    contexts: HashMap<GpuDeviceId, ActiveContext>,
    origins: BTreeMap<String, OriginUsage>,
}

/// Process-wide per-origin GPU resource quota & context-loss coordinator.
#[derive(Clone)]
pub struct QuotaTracker {
    inner: Arc<Mutex<QuotaInner>>,
}

impl Default for QuotaTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaTracker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(QuotaInner {
                next_device_id: 1,
                use_seq: 1,
                device_lost_count: 0,
                contexts: HashMap::new(),
                origins: BTreeMap::new(),
            })),
        }
    }

    /// Registers a new logical context for `origin`, evicting the oldest (LRU) active context
    /// of that origin when `limits.max_contexts_per_origin` is reached.
    pub fn register_device(
        &self,
        origin: &str,
        limits: GpuLimits,
    ) -> (GpuDeviceId, Arc<Mutex<Option<String>>>) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cap = limits.max_contexts_per_origin.max(1) as usize;
        let mut active: Vec<(u64, GpuDeviceId)> = s
            .contexts
            .values()
            .filter_map(|ctx| {
                let is_lost = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                if ctx.origin == origin && !is_lost {
                    Some((ctx.last_used_seq, ctx.id))
                } else {
                    None
                }
            })
            .collect();
        if active.len() >= cap {
            active.sort_by_key(|(seq, id)| (*seq, id.0));
            let to_evict = active.len() - cap + 1;
            for (_, victim_id) in active.into_iter().take(to_evict) {
                let newly_lost = s.contexts.get(&victim_id).is_some_and(|ctx| {
                    let mut reason = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner());
                    if reason.is_none() {
                        *reason = Some("Too many active WebGL/WebGPU contexts".to_string());
                        true
                    } else {
                        false
                    }
                });
                if newly_lost {
                    s.device_lost_count += 1;
                }
            }
        }
        let id = GpuDeviceId(s.next_device_id);
        s.next_device_id += 1;
        let seq = s.use_seq;
        s.use_seq += 1;
        let lost_reason = Arc::new(Mutex::new(None));
        s.contexts.insert(
            id,
            ActiveContext {
                id,
                origin: origin.to_string(),
                last_used_seq: seq,
                lost_reason: Arc::clone(&lost_reason),
            },
        );
        s.origins.entry(origin.to_string()).or_default();
        (id, lost_reason)
    }

    pub fn touch_device(&self, id: GpuDeviceId) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = s.use_seq;
        s.use_seq += 1;
        if let Some(ctx) = s.contexts.get_mut(&id) {
            ctx.last_used_seq = seq;
        }
    }

    pub fn unregister_device(
        &self,
        origin: &str,
        id: GpuDeviceId,
        vram_bytes: u64,
        buffers: u32,
        textures: u32,
        pipelines: u32,
    ) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.contexts.remove(&id).is_none() { return; }
        if let Some(u) = s.origins.get_mut(origin) {
            u.vram_bytes = u.vram_bytes.saturating_sub(vram_bytes);
            u.buffers = u.buffers.saturating_sub(buffers);
            u.textures = u.textures.saturating_sub(textures);
            u.pipelines = u.pipelines.saturating_sub(pipelines);
        }
        let has_ctx = s.contexts.values().any(|c| c.origin == origin);
        if !has_ctx {
            if let Some(u) = s.origins.get(origin) {
                if u.vram_bytes == 0 && u.buffers == 0 && u.textures == 0 && u.pipelines == 0 {
                    s.origins.remove(origin);
                }
            }
        }
    }

    pub fn reserve_buffer(
        &self,
        origin: &str,
        bytes: u64,
        limits: GpuLimits,
    ) -> Result<(), GpuError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let u = s.origins.entry(origin.to_string()).or_default();
        if u.buffers >= limits.max_buffers_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin buffer limit {} exceeded",
                limits.max_buffers_per_origin
            )));
        }
        let next = u.vram_bytes.checked_add(bytes).unwrap_or(u64::MAX);
        if next > limits.max_vram_bytes_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin VRAM limit {} exceeded (requested +{bytes}, current {})",
                limits.max_vram_bytes_per_origin, u.vram_bytes
            )));
        }
        u.vram_bytes = next;
        u.buffers += 1;
        Ok(())
    }

    pub fn release_buffer(&self, origin: &str, bytes: u64) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = s.origins.get_mut(origin) {
            u.vram_bytes = u.vram_bytes.saturating_sub(bytes);
            u.buffers = u.buffers.saturating_sub(1);
        }
    }

    pub fn reserve_texture(
        &self,
        origin: &str,
        bytes: u64,
        limits: GpuLimits,
    ) -> Result<(), GpuError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let u = s.origins.entry(origin.to_string()).or_default();
        if u.textures >= limits.max_textures_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin texture limit {} exceeded",
                limits.max_textures_per_origin
            )));
        }
        let next = u.vram_bytes.checked_add(bytes).unwrap_or(u64::MAX);
        if next > limits.max_vram_bytes_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin VRAM limit {} exceeded (requested +{bytes}, current {})",
                limits.max_vram_bytes_per_origin, u.vram_bytes
            )));
        }
        u.vram_bytes = next;
        u.textures += 1;
        Ok(())
    }

    pub fn release_texture(&self, origin: &str, bytes: u64) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = s.origins.get_mut(origin) {
            u.vram_bytes = u.vram_bytes.saturating_sub(bytes);
            u.textures = u.textures.saturating_sub(1);
        }
    }

    pub fn reserve_vram_only(
        &self,
        origin: &str,
        bytes: u64,
        limits: GpuLimits,
    ) -> Result<(), GpuError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let u = s.origins.entry(origin.to_string()).or_default();
        let next = u.vram_bytes.checked_add(bytes).unwrap_or(u64::MAX);
        if next > limits.max_vram_bytes_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin VRAM limit {} exceeded (requested +{bytes}, current {})",
                limits.max_vram_bytes_per_origin, u.vram_bytes
            )));
        }
        u.vram_bytes = next;
        Ok(())
    }

    pub fn release_vram_only(&self, origin: &str, bytes: u64) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = s.origins.get_mut(origin) {
            u.vram_bytes = u.vram_bytes.saturating_sub(bytes);
        }
    }

    pub fn reserve_pipeline(&self, origin: &str, limits: GpuLimits) -> Result<(), GpuError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let u = s.origins.entry(origin.to_string()).or_default();
        if u.pipelines >= limits.max_pipelines_per_origin {
            return Err(GpuError::QuotaExceeded(format!(
                "origin pipeline limit {} exceeded",
                limits.max_pipelines_per_origin
            )));
        }
        u.pipelines += 1;
        Ok(())
    }

    pub fn release_pipeline(&self, origin: &str) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = s.origins.get_mut(origin) {
            u.pipelines = u.pipelines.saturating_sub(1);
        }
    }

    pub fn record_device_lost(&self, id: GpuDeviceId, reason: &str) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let newly_lost = s.contexts.get(&id).is_some_and(|ctx| {
            let mut slot = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason.to_string());
                true
            } else {
                false
            }
        });
        if newly_lost {
            s.device_lost_count += 1;
        }
    }

    pub fn lose_all_devices(&self, reason: &str) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut newly_lost = 0u64;
        for ctx in s.contexts.values() {
            let mut slot = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason.to_string());
                newly_lost += 1;
            }
        }
        s.device_lost_count += newly_lost;
    }

    pub fn destroy_origin(&self, origin: &str) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut newly_lost = 0u64;
        for ctx in s.contexts.values() {
            if ctx.origin == origin {
                let mut slot = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some("Origin 3D permission revoked".to_string());
                    newly_lost += 1;
                }
            }
        }
        s.device_lost_count += newly_lost;
        s.origins.remove(origin);
    }

    pub fn stats_snapshot(&self, backend_name: &str) -> GpuServiceStats {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut per_origin: BTreeMap<String, OriginGpuStats> = BTreeMap::new();
        for (origin, usage) in &s.origins {
            per_origin.insert(
                origin.clone(),
                OriginGpuStats {
                    origin: origin.clone(),
                    active_contexts: 0,
                    vram_bytes: usage.vram_bytes,
                    buffers: usage.buffers,
                    textures: usage.textures,
                    pipelines: usage.pipelines,
                },
            );
        }
        for ctx in s.contexts.values() {
            let is_lost = ctx.lost_reason.lock().unwrap_or_else(|e| e.into_inner()).is_some();
            if !is_lost {
                let entry = per_origin.entry(ctx.origin.clone()).or_insert_with(|| OriginGpuStats {
                    origin: ctx.origin.clone(),
                    ..OriginGpuStats::default()
                });
                entry.active_contexts += 1;
            }
        }
        let origins: Vec<OriginGpuStats> = per_origin.into_values().collect();
        GpuServiceStats {
            backend_name: backend_name.to_string(),
            total_contexts: origins.iter().map(|o| o.active_contexts).sum(),
            total_vram_bytes: origins.iter().map(|o| o.vram_bytes).sum(),
            device_lost_count: s.device_lost_count,
            origins,
        }
    }
}
