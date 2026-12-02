#[cfg(target_arch = "wasm32")]
use crate::os::web::{CxOsDrawCall, CxOsDrawList};
use crate::recording_buffer::{CpuReservation, RecordingBudget, RecordingBuffer};
use crate::{
    cx::Cx,
    draw_pass::DrawPassId,
    draw_shader::{CxDrawShader, CxDrawShaderMapping, CxDrawShaderOptions, DrawShaderBlendOp, DrawShaderId},
    draw_vars::{
        DrawVars, DRAW_CALL_TEXTURE_SLOTS, DRAW_CALL_UNIFORM_BUFFER_SLOTS,
    },
    geometry::GeometryId,
    id_pool::*,
    makepad_error_log::*,
    makepad_live_id::LiveId,
    makepad_math::*,
    makepad_script::*,
    script::vm::*,
    texture::{Texture, TextureFormat, TextureId, TextureUpdated},
    uniform_buffer::UniformBuffer,
};
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::{
    atomic::Ordering,
    Arc,
};

fn texture_slots_neq(a: &Option<Texture>, b: &Option<Texture>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.texture_id() != b.texture_id(),
        (None, None) => false,
        _ => true,
    }
}

#[derive(Debug)]
pub struct DrawList(PoolId);

// Only uninitialized allocation storage crosses threads. T is constructed
// after handoff; a dropped spare never runs T's destructor on a worker.
struct PreparedDrawBox<T>(Box<std::mem::MaybeUninit<T>>);
unsafe impl<T> Send for PreparedDrawBox<T> {}
impl<T> PreparedDrawBox<T> {
    fn new() -> Self {
        let mut value = Box::<T>::new_uninit();
        // Touch every page on the allocating worker without constructing T.
        unsafe {
            value
                .as_mut_ptr()
                .cast::<u8>()
                .write_bytes(0, std::mem::size_of::<T>());
        }
        std::hint::black_box(&value);
        Self(value)
    }
    fn initialize(mut self, value: T) -> Box<T> {
        self.0.write(value);
        // Exactly one fully initialized T was written above; ownership now
        // belongs to the UI's ordinary typed Box.
        unsafe { self.0.assume_init() }
    }
}

/// Worker-prepared allocation for a retained child and its parent link.
/// Live drawing resources never enter this package. Return unused storage
/// to a worker when the caller no longer needs it.
pub struct DrawListRecordingStorage {
    list: Option<PreparedDrawBox<CxDrawList>>,
    items: Vec<(PreparedDrawBox<CxDrawItem>, RecordingBuffer)>,
    pointers: Vec<Box<CxDrawItem>>,
    shader_checks: Vec<u64>,
    child_ids: Vec<DrawListId>,
    count: usize,
    instance_floats: usize,
    metadata: Option<Arc<CpuReservation>>,
    refused: bool,
}
// `pointers` is always empty outside new_prepared's exclusive borrow. Its
// capacity may be exchanged with an emptied UI inventory, never live items.
// All other fields contain scalars, float storage or uninitialized boxes.
unsafe impl Send for DrawListRecordingStorage {}
impl DrawListRecordingStorage {
    pub fn new(draw_items: usize) -> Self {
        Self::with_instance_capacity(draw_items, 256)
    }
    pub fn with_instance_capacity(draw_items: usize, floats: usize) -> Self {
        Self::with_instance_capacity_in(draw_items, floats, &RecordingBudget::default())
    }
    pub fn refused(&self) -> bool {
        self.refused
    }
    pub fn with_instance_capacity_in(
        draw_items: usize,
        floats: usize,
        budget: &RecordingBudget,
    ) -> Self {
        let mut storage = Self {
            list: None,
            items: Vec::new(),
            pointers: Vec::new(),
            shader_checks: Vec::new(),
            child_ids: Vec::new(),
            count: draw_items,
            instance_floats: floats,
            metadata: None,
            refused: false,
        };
        let bytes = std::mem::size_of::<CxDrawList>()
            .saturating_add(256)
            .saturating_add(draw_items.saturating_add(1).saturating_mul(
                std::mem::size_of::<CxDrawItem>()
                    + std::mem::size_of::<RecordingBuffer>()
                    + std::mem::size_of::<DrawListId>()
                    + std::mem::size_of::<u64>()
                    + 128,
            ));
        let Some(credit) = budget.reserve(bytes) else {
            storage.refused = true;
            return storage;
        };
        storage.metadata = Some(Arc::new(credit));
        storage.items.reserve_exact(draw_items + 1);
        storage
            .items
            .push((PreparedDrawBox::new(), RecordingBuffer::new(budget.clone())));
        for _ in 0..draw_items {
            let mut instances = RecordingBuffer::new(budget.clone());
            instances.resize(floats, 1.0);
            if instances.refused() {
                storage.refused = true;
                storage.items.clear();
                return storage;
            }
            std::hint::black_box(instances.as_slice());
            instances.clear();
            storage.items.push((PreparedDrawBox::new(), instances));
        }
        storage.shader_checks = vec![u64::MAX; draw_items];
        std::hint::black_box(storage.shader_checks.as_slice());
        storage.shader_checks.clear();
        storage.child_ids = vec![DrawListId(usize::MAX, u64::MAX); draw_items];
        std::hint::black_box(storage.child_ids.as_slice());
        storage.child_ids.clear();
        storage.pointers.reserve_exact(draw_items);
        storage.list = Some(PreparedDrawBox::new());
        storage
    }

    fn restore_instance_capacity(&mut self, items: &mut CxDrawItems) {
        if self.instance_floats == 0 {
            return;
        }
        items.instance_counters.set(None);
        let mut spares = self.items.iter_mut().rev();
        for item in &mut items.buffer[..self.count] {
            let instances = item.instances.as_mut().unwrap();
            if instances.capacity() >= self.instance_floats {
                continue;
            }
            let Some((_, spare)) =
                spares.find(|(_, buffer)| buffer.capacity() >= self.instance_floats)
            else {
                break;
            };
            // The old allocation travels back in the worker package. No
            // allocation or final disposal occurs while reviving a warm slot.
            std::mem::swap(instances, spare);
        }
    }

    fn install_pointer_capacity(&mut self, items: &mut CxDrawItems) {
        if items.buffer.capacity() < self.pointers.capacity() {
            self.pointers.extend(items.buffer.drain(..));
            std::mem::swap(&mut items.buffer, &mut self.pointers);
            if let Some(credit) = &self.metadata {
                items.inventory_credits.push(credit.clone());
            }
        }
    }

    fn install_inventory_capacity(&mut self, list: &mut CxDrawList) {
        if list.find_appendable_draw_shader_check.capacity() < self.shader_checks.capacity()
            || list.draw_items.child_inventory.capacity() < self.child_ids.capacity()
        {
            if let Some(credit) = &self.metadata {
                list.draw_items.inventory_credits.push(credit.clone());
            }
        }
        self.install_pointer_capacity(&mut list.draw_items);
        if list.find_appendable_draw_shader_check.capacity() < self.shader_checks.capacity() {
            self.shader_checks
                .extend(list.find_appendable_draw_shader_check.drain(..));
            std::mem::swap(
                &mut self.shader_checks,
                &mut list.find_appendable_draw_shader_check,
            );
        }
        if list.draw_items.child_inventory.capacity() < self.child_ids.capacity() {
            self.child_ids
                .extend(list.draw_items.child_inventory.drain(..));
            std::mem::swap(&mut self.child_ids, &mut list.draw_items.child_inventory);
        }
    }

    /// Supplies only the next recording slot. A parent's inventory can be
    /// prepared on a worker without initializing all its items on one frame.
    pub fn prepare_next_item(&mut self, list: &mut CxDrawList) -> bool {
        let count = list.draw_items.used + 1;
        self.prepare_items(list, count)
    }
    /// Install an already allocated small recording inventory before a host
    /// emits its retained streams and nested sub-list links.
    pub fn prepare_items(&mut self, list: &mut CxDrawList, count: usize) -> bool {
        if list.draw_items.buffer.len() >= count {
            return true;
        }
        if self.refused {
            return false;
        }
        self.install_inventory_capacity(list);
        if list.draw_items.buffer.capacity() < count
            || self.items.len() < count.saturating_sub(list.draw_items.buffer.len())
        {
            return false;
        }
        list.draw_items.install_prepared_items(count, self);
        true
    }
}

impl DrawList {
    /// The caller reserves the parent's known pointer inventory once. No
    /// allocation waits occur here; an unavailable package leaves it untouched.
    pub fn new_prepared(
        cx: &mut Cx,
        parent: DrawListId,
        storage: &mut DrawListRecordingStorage,
    ) -> Option<Self> {
        let parent_items = &cx.draw_lists[parent].draw_items;
        let parent_count = parent_items.used + 1;
        let extra_parent = parent_count.saturating_sub(parent_items.buffer.len());
        if parent_items.buffer.capacity() < parent_count
            || (storage.items.len() < storage.count + extra_parent
                && (!storage.refused || extra_parent != 0))
            || (cx.draw_lists.0.free_count() == 0 && storage.list.is_none())
        {
            return None;
        }
        let draw_list = Self::new_detached_prepared(cx, storage)?;
        cx.draw_lists[parent]
            .draw_items
            .install_prepared_items(parent_count, storage);
        Some(draw_list)
    }

    /// Creates a retained list before its future painter parent is known.
    pub fn new_detached_prepared(
        cx: &mut Cx,
        storage: &mut DrawListRecordingStorage,
    ) -> Option<Self> {
        let warm = cx.draw_lists.0.try_alloc_reusing(32, |list| {
            list.draw_items.buffer.len() >= storage.count
                && list.draw_items.child_inventory.capacity() >= storage.count
                && list.find_appendable_draw_shader_check.capacity() >= storage.count
                && (!storage.refused
                    || storage.instance_floats == 0
                    || list.draw_items.buffer[..storage.count].iter().all(|item| {
                        item.instances
                            .as_ref()
                            .is_some_and(|b| b.capacity() >= storage.instance_floats)
                    }))
        });
        let draw_list = if let Some(id) = warm {
            let list = DrawList(id);
            cx.draw_lists.reset_allocated(list.id());
            list
        } else {
            if storage.refused
                || storage.items.len() < storage.count
                || (cx.draw_lists.0.free_count() == 0 && storage.list.is_none())
            {
                return None;
            }
            if cx.draw_lists.0.free_count() != 0 {
                cx.draw_lists.alloc()
            } else {
                let list = storage.list.take().unwrap().initialize(CxDrawList {
                    recording_metadata: storage.metadata.clone(),
                    ..CxDrawList::default()
                });
                let list = DrawList(cx.draw_lists.0.alloc_new(Some(list)));
                cx.draw_lists.reset_allocated(list.id());
                list
            }
        };
        let list = &mut cx.draw_lists[draw_list.id()];
        storage.install_inventory_capacity(list);
        list.draw_items
            .install_prepared_items(storage.count, storage);
        storage.restore_instance_capacity(&mut list.draw_items);
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        let list = &mut cx.draw_lists[draw_list.id()];
        list.recording_gen = recording_gen;
        list.uniforms_gen = uniforms_gen;
        Some(draw_list)
    }
    pub fn new(cx: &mut Cx) -> Self {
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        let draw_list = cx.draw_lists.alloc();
        let cx_draw_list = &mut cx.draw_lists[draw_list.id()];
        cx_draw_list.recording_gen = recording_gen;
        cx_draw_list.uniforms_gen = uniforms_gen;
        draw_list
    }

    pub fn set_reset_zbias(&self, cx: &mut Cx, reset_zbias: bool) {
        cx.draw_lists[self.id()].reset_zbias = reset_zbias;
    }

    pub fn reset_zbias(&self, cx: &Cx) -> bool {
        cx.draw_lists[self.id()].reset_zbias
    }
}

impl ScriptHook for DrawList {}
impl ScriptApply for DrawList {}
impl ScriptNew for DrawList {
    fn script_type_id_static() -> ScriptTypeId {
        const ID: ScriptTypeId = ScriptTypeId::of_path(concat!(module_path!(), "::DrawList"));
        ID
    }
    fn script_new(vm: &mut ScriptVm) -> Self {
        Self::new(vm.cx_mut())
    }
}

#[derive(Clone, Debug, PartialEq, Copy, Hash, Ord, PartialOrd, Eq)]
pub struct DrawListId(usize, u64);

#[derive(Clone, Copy, Debug, Default)]
pub struct GpuPassMetrics {
    pub draw_calls: u64,
    pub instances: u64,
    pub vertices: u64,
    pub instance_bytes: u64,
    pub uniform_bytes: u64,
    pub vertex_buffer_bytes: u64,
    pub texture_bytes: u64,
}

impl Cx {
    /// The reset writes transparent black. That preserves colour only where *every*
    /// backend honours premultiplied-over: data targets such as R8 can write it raw.
    pub(crate) fn depth_reset_for_pass(&self, pass_id: DrawPassId, window_color: bool, has_depth: bool) -> Option<DrawListId> {
        use crate::texture::TexturePixel;
        let reset = self.depth_reset_list.as_ref()?;
        if !has_depth { return None }
        if !window_color && !self.passes[pass_id].color_textures.iter().all(|attachment| {
            let tex = &self.textures[attachment.texture.texture_id()];
            let recipe = tex.format.as_render_alloc(1, 1);
            recipe.as_ref().or(tex.alloc.as_ref()).is_some_and(|a|
                matches!(a.pixel, TexturePixel::BGRAu8 | TexturePixel::RGBAu8 | TexturePixel::RGBAf16))
        }) { return None }
        Some(reset.id())
    }

    /// A backend that copies instance data inline while drawing (the GL
    /// family, D3D11) sums bytes and microseconds into the retained upload
    /// stats; at the pass's end the sum becomes the frame's
    /// `UploadObservation` (contract §8) and the counters clear. Recorded
    /// only on a frame that copied.
    #[allow(dead_code)]
    pub(crate) fn record_publication_copies(&mut self) {
        let stats = &mut self.draw_lists.1.stats;
        if stats.bytes != 0 && stats.install_us != 0 {
            self.publications.record_observation(crate::shared_instances::UploadObservation {
                bytes: stats.bytes,
                copy_ns: stats.install_us.saturating_mul(1000),
            });
        }
        stats.bytes = 0;
        stats.install_us = 0;
    }
}

impl Cx {
    /// A single inventory traversal feeds three bounded priority buckets.
    /// Only one frame's byte allowance and at most256 requests leave here.
    /// Every draw item that owes a copy this frame, in service order: frame
    /// ink first (a draw item's own recording, copied whole in the frame that
    /// recorded it), then present-blocking publications (a first or a
    /// GPU-evicted one), then the rest. No allowance, no rotation, no cap: a
    /// copy owed is a copy made (contract §7); pacing is the producer's (§8).
    pub fn pending_instance_uploads(&self, root: DrawListId) -> Vec<InstanceUploadRequest> {
        let mut scan = self.draw_lists[root].upload_collection.borrow_mut();
        scan.reached.resize(self.draw_lists.0.slot_count(), false);
        scan.reached.fill(false);
        scan.requests.clear();
        scan.immediate.clear();
        scan.critical.clear();
        scan.rest.clear();
        scan.examined = 0;
        self.collect_instance_uploads(root, &mut scan);
        let critical = scan.critical.len();
        let mut requests = std::mem::take(&mut scan.requests);
        requests.extend(scan.immediate.iter().copied());
        requests.extend(scan.critical.iter().copied());
        requests.extend(scan.rest.iter().copied());
        scan.critical_eligible = critical;
        scan.served = requests.len();
        requests
    }

    /// The upload collector's view of one draw item after its last run (the
    /// `gpu.hole` line names it).
    pub fn instance_upload_verdict(&self, root: DrawListId, list: DrawListId, item: usize) -> InstanceUploadVerdict {
        let scan = self.draw_lists[root].upload_collection.borrow();
        let target = &self.draw_lists[list];
        let counters = target.draw_items.instance_counters.get();
        InstanceUploadVerdict {
            served: scan.served,
            critical_eligible: scan.critical_eligible,
            examined: scan.examined,
            list_reached: scan.reached.get(list.index()).copied().unwrap_or(false),
            clean_leaf: target.draw_items.clean_leaf.get(),
            counters_proof: counters.map(|c| c.map(|c| c.upload_pending).unwrap_or(true)),
            upload_needed: item < target.draw_items.len() && target.draw_items[item].retained_upload_needed(),
        }
    }

    pub fn recycle_instance_uploads(
        &self,
        root: DrawListId,
        mut requests: Vec<InstanceUploadRequest>,
    ) {
        requests.clear();
        self.draw_lists[root]
            .upload_collection
            .borrow_mut()
            .requests = requests;
    }

    fn collect_instance_uploads(&self, id: DrawListId, scan: &mut InstanceUploadCollection) {
        if self.draw_lists.is_id_freed(id) || scan.reached[id.index()] {
            return;
        }
        scan.reached[id.index()] = true;
        let list = &self.draw_lists[id];
        if list.draw_items.clean_leaf.get() {
            return;
        }
        if list
            .draw_items
            .instance_counters
            .get()
            .is_some_and(|counts| counts.is_ok_and(|counts| !counts.upload_pending))
        {
            // The exact counters just consumed this leaf during drawing. A
            // clean publication proof avoids rereading its cold item payloads.
            list.draw_items.clean_leaf.set(true);
            return;
        }
        if list.draw_items.child_inventory_valid {
            // Pure parent inventories are contiguous IDs. Avoid a cache miss
            // through each large boxed draw item just to retrieve its child.
            scan.examined += list.draw_items.len();
            for &child in &list.draw_items.child_inventory {
                self.collect_instance_uploads(child, scan);
            }
            return;
        }
        let mut clean_leaf = true;
        for item_id in 0..list.draw_items.len() {
            scan.examined += 1;
            let item = &list.draw_items[item_id];
            if let Some(child) = item.sub_list() {
                clean_leaf = false;
                self.collect_instance_uploads(child, scan);
                continue;
            }
            let Some(call) = item.draw_call() else {
                continue;
            };
            if !item.retained_upload_needed() || call.total_instance_slots == 0 {
                continue;
            }
            clean_leaf = false;
            let request = InstanceUploadRequest { list: id, item: item_id };
            if item.retained_instances.is_none() {
                scan.immediate.push(request);
                continue;
            }
            // A payload the next paint cannot present without: a first
            // publication or a GPU-evicted one (mirrors blocks_present without
            // backend residency); served before the rest, never deferred.
            let critical = item.retained_instance_count != 0
                && !item.retained_progressive
                && (item.retained_gpu_evicted || item.retained_instance_id == 0);
            if critical {
                scan.critical.push(request);
            } else {
                scan.rest.push(request);
            }
        }
        list.draw_items.clean_leaf.set(clean_leaf);
    }

    pub fn collect_gpu_pass_metrics(&self, draw_pass_id: DrawPassId) -> GpuPassMetrics {
        let mut metrics = GpuPassMetrics::default();
        let mut uploaded_geometries = HashSet::new();
        let mut uploaded_textures = Vec::<TextureId>::new();
        let Some(draw_list_id) = self.passes[draw_pass_id].main_draw_list_id else {
            return metrics;
        };
        self.collect_gpu_metrics_for_draw_list(
            draw_list_id,
            draw_pass_id,
            &mut metrics,
            &mut uploaded_geometries,
            &mut uploaded_textures,
        );
        metrics
    }

    fn estimate_texture_upload_bytes(&self, texture_id: TextureId) -> u64 {
        let cx_texture = &self.textures[texture_id];
        match &cx_texture.format {
            TextureFormat::VecBGRAu8_32 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64)
                        .saturating_mul(*height as u64)
                        .saturating_mul(4)
                }
            }
            TextureFormat::VecCubeBGRAu8_32 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64)
                        .saturating_mul(*height as u64)
                        .saturating_mul(4)
                        .saturating_mul(6)
                }
            }
            TextureFormat::VecMipBGRAu8_32 {
                width,
                height,
                data,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    // The data buffer holds the full mip chain (~4/3 of level 0), so use its
                    // actual length when present rather than just level-0 (width*height*4).
                    data.as_ref()
                        .map(|d| (d.len() as u64).saturating_mul(4))
                        .unwrap_or_else(|| {
                            (*width as u64)
                                .saturating_mul(*height as u64)
                                .saturating_mul(4)
                        })
                }
            }
            TextureFormat::VecMipRGBAf32 {
                width,
                height,
                data,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    data.as_ref()
                        .map(|d| (d.len() as u64).saturating_mul(16))
                        .unwrap_or_else(|| {
                            (*width as u64)
                                .saturating_mul(*height as u64)
                                .saturating_mul(16)
                        })
                }
            }
            TextureFormat::VecRGBAf32 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64)
                        .saturating_mul(*height as u64)
                        .saturating_mul(16)
                }
            }
            TextureFormat::VecRu8 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64).saturating_mul(*height as u64)
                }
            }
            TextureFormat::VecRGu8 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64)
                        .saturating_mul(*height as u64)
                        .saturating_mul(2)
                }
            }
            TextureFormat::VecRf32 {
                width,
                height,
                updated,
                ..
            } => {
                if let TextureUpdated::Empty = updated {
                    0
                } else {
                    (*width as u64)
                        .saturating_mul(*height as u64)
                        .saturating_mul(4)
                }
            }
            _ => 0,
        }
    }

    /// The instances a draw call draws this frame: 0 for one that is not drawn (no instance
    /// slots, no instances or no geometry).
    pub(crate) fn drawn_instances(&self, draw_item: &CxDrawItem, draw_call: &CxDrawCall) -> usize {
        let instance_slots = self.draw_shaders[draw_call.draw_shader_id.index].mapping.instances.total_slots;
        if instance_slots == 0 || draw_call.geometry_id.is_none() {
            return 0;
        }
        draw_item.retained_instances.as_ref().map_or_else(
            || draw_item.instances.as_ref().map_or(0, |instances| instances.len() / instance_slots),
            |_| draw_item.retained_instance_count,
        )
    }

    fn collect_gpu_metrics_for_draw_list(
        &self,
        draw_list_id: DrawListId,
        draw_pass_id: DrawPassId,
        metrics: &mut GpuPassMetrics,
        uploaded_geometries: &mut HashSet<GeometryId>,
        uploaded_textures: &mut Vec<TextureId>,
    ) {
        let draw_list = &self.draw_lists[draw_list_id];
        for order_index in 0..draw_list.draw_item_order_len() {
            let Some(draw_item_id) = draw_list.draw_item_id_at_order_index(order_index) else {
                continue;
            };
            let draw_item = &draw_list.draw_items[draw_item_id];
            if let Some(sub_list_id) = draw_item.kind.sub_list() {
                if self.draw_lists.is_id_freed(sub_list_id) {
                    continue;
                }
                self.collect_gpu_metrics_for_draw_list(
                    sub_list_id,
                    draw_pass_id,
                    metrics,
                    uploaded_geometries,
                    uploaded_textures,
                );
                continue;
            }
            let Some(draw_call) = draw_item.kind.draw_call() else {
                continue;
            };
            let instance_count = self.drawn_instances(draw_item, draw_call);
            if instance_count == 0 {
                continue;
            }
            let Some(geometry_id) = draw_call.geometry_id else {
                continue;
            };
            let sh = &self.draw_shaders[draw_call.draw_shader_id.index];
            let geometry = &self.geometries[geometry_id];
            let index_count = geometry.index_count as u64;

            metrics.draw_calls = metrics.draw_calls.saturating_add(1);
            metrics.instances = metrics.instances.saturating_add(instance_count as u64);
            metrics.vertices = metrics
                .vertices
                .saturating_add(index_count.saturating_mul(instance_count as u64));

            if draw_call.instance_dirty {
                metrics.instance_bytes = metrics.instance_bytes.saturating_add(
                    (draw_item.retained_instances.as_ref().map_or_else(
                        || draw_item.instances.as_ref().map_or(0usize, |v| v.len()),
                        |_| draw_item.retained_upload_range.len(),
                    ) * 4) as u64,
                );
            }

            // OpenGL/Android fallback estimate: count per-draw uniform uploads for VS+FS.
            let uniform_f32s = draw_call.draw_call_uniforms.as_slice().len()
                + self.passes[draw_pass_id].pass_uniforms.as_slice().len()
                + draw_list.draw_list_uniforms.as_slice().len()
                + draw_call.dyn_uniforms.len()
                + sh.mapping.scope_uniforms_buf.len();
            metrics.uniform_bytes = metrics
                .uniform_bytes
                .saturating_add((uniform_f32s as u64).saturating_mul(4).saturating_mul(2));

            if uploaded_geometries.insert(geometry_id) {
                if geometry.dirty_vertices {
                    metrics.vertex_buffer_bytes = metrics
                        .vertex_buffer_bytes
                        .saturating_add(geometry.vertices.byte_len() as u64);
                }
                if geometry.dirty_indices {
                    metrics.vertex_buffer_bytes = metrics
                        .vertex_buffer_bytes
                        .saturating_add((geometry.index_count * geometry.index_width) as u64);
                }
            }

            for texture in draw_call.texture_slots.iter().flatten() {
                let texture_id = texture.texture_id();
                if uploaded_textures
                    .iter()
                    .any(|existing| *existing == texture_id)
                {
                    continue;
                }
                uploaded_textures.push(texture_id);
                metrics.texture_bytes = metrics
                    .texture_bytes
                    .saturating_add(self.estimate_texture_upload_bytes(texture_id));
            }
        }
    }
}

#[derive(Default)]
struct InstanceUploadCollection {
    /// Lists the walk from the root reached (a list reachable through two
    /// parents is walked once).
    reached: Vec<bool>,
    requests: Vec<InstanceUploadRequest>,
    /// Frame ink owed this frame: a draw item's own recording, served first.
    immediate: Vec<InstanceUploadRequest>,
    /// Publications whose absence would block the present (a first or a
    /// GPU-evicted one), served next.
    critical: Vec<InstanceUploadRequest>,
    /// Every other owed publication copy, served after.
    rest: Vec<InstanceUploadRequest>,
    examined: usize,
    critical_eligible: usize,
    /// Requests handed to the backend by the last collection (the hole
    /// line's "served N").
    served: usize,
}

/// The upload collector's view of one draw item after its last run.
#[derive(Clone, Copy, Debug, Default)]
pub struct InstanceUploadVerdict {
    pub served: usize,
    pub critical_eligible: usize,
    pub examined: usize,
    /// The collector's walk from the root reached this list at all.
    pub list_reached: bool,
    /// The list's cached "nothing to upload here" proof — a stale one hides
    /// an item from every collection until the list re-records.
    pub clean_leaf: bool,
    /// The exact counters' `upload_pending` (None: no counters cached).
    pub counters_proof: Option<bool>,
    pub upload_needed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct InstanceUploadRequest {
    pub list: DrawListId,
    pub item: usize,
}

impl DrawListId {
    pub fn index(&self) -> usize {
        self.0
    }
    pub fn generation(&self) -> u64 {
        self.1
    }
}

impl DrawList {
    pub fn id(&self) -> DrawListId {
        DrawListId(self.0.id, self.0.generation)
    }
}

type RetiredItem<P> = (
    Option<P>,
    Option<crate::retained_instances::RetainedInstances>,
    Option<RecordingBuffer>,
    Option<Arc<crate::retained_instances::RetainedAllocationRecord>>,
);
struct RetirementBatch<P> {
    items: [Option<RetiredItem<P>>; 64],
}
struct RetirementBatches<P: Send + 'static> {
    available: Vec<Box<RetirementBatch<P>>>,
    preparing: Option<crate::thread::TaskHandle<Vec<Box<RetirementBatch<P>>>>>,
    initialized: bool,
    returned_tx: crate::makepad_network::mpsc::SyncSender<Box<RetirementBatch<P>>>,
    returned_rx: crate::makepad_network::mpsc::Receiver<Box<RetirementBatch<P>>>,
    /// The disposal jobs on workers, each carrying one of the sixteen envelopes: kept, not
    /// detached, so whoever must see the disposal done can join them. Finished ones go at the
    /// next poll.
    in_flight: Vec<crate::thread::TaskHandle<()>>,
}
impl<P: Send + 'static> RetirementBatches<P> {
    fn new() -> Self {
        let (returned_tx, returned_rx) = crate::makepad_network::mpsc::sync_channel(16);
        Self {
            available: Vec::new(),
            preparing: None,
            initialized: false,
            returned_tx,
            returned_rx,
            in_flight: Vec::new(),
        }
    }
    /// Waits for the workers this owner gave work to: the envelopes being prepared and every
    /// disposal job. A join blocks only off the UI thread, so a helper thread joins.
    #[cfg(test)]
    fn join_workers(&mut self) {
        fn joined<T: Send + 'static>(job: crate::thread::TaskHandle<T>) -> Result<T, crate::thread::TaskError> {
            std::thread::spawn(move || job.join()).join().unwrap()
        }
        if let Some(job) = self.preparing.take() {
            if let Ok(available) = joined(job) {
                self.available = available;
                self.initialized = true;
            }
        }
        for job in std::mem::take(&mut self.in_flight) {
            joined(job).unwrap();
        }
    }
    fn poll(&mut self, pool: &crate::thread::TaskPool) -> bool {
        self.in_flight.retain(|job| !job.is_finished());
        if let Some(result) = self
            .preparing
            .as_mut()
            .and_then(crate::thread::TaskHandle::try_take)
        {
            self.preparing = None;
            if let Ok(available) = result {
                self.available = available;
                self.initialized = true;
            }
        }
        if !self.initialized {
            if self.preparing.is_none() {
                    self.preparing = pool.submit_internal(crate::thread::Class::Background, || {
                        (0..16)
                            .map(|_| {
                                PreparedDrawBox::new().initialize(RetirementBatch {
                                    items: std::array::from_fn(|_| None),
                                })
                            })
                            .collect()
                    }).ok();
            }
            return false;
        }
        for _ in 0..16 {
            let Ok(batch) = self.returned_rx.try_recv() else {
                break;
            };
            // Exactly sixteen envelopes circulate among this vector, workers,
            // and the bounded return channel. Returned envelopes are empty.
            debug_assert!(self.available.len() < 16);
            self.available.push(batch);
        }
        true
    }
}

struct RetiredDrawInstances {
    // UI-owned staging, consumed only after the bounded worker queue accepts
    // a batch. The payloads contain no UI handles and travel as Arc leases.
    values: std::cell::RefCell<Vec<crate::retained_instances::RetainedInstances>>,
    recording_releases: std::cell::RefCell<std::collections::VecDeque<(DrawListId, usize)>>,
    regions: std::cell::RefCell<Vec<crate::instance_store::RegionRef>>,
    pending: Arc<std::sync::atomic::AtomicBool>,
}
pub struct CxDrawListPool(
    // Keep uniforms, backend state and inventory scratch at stable addresses.
    // Growing the pool then moves only handles, not every live draw list.
    pub(crate) IdPool<Box<CxDrawList>>,
    pub crate::retained_instances::RetainedUploadBudget,
    Option<(DrawListId, usize)>,
    std::rc::Rc<RetiredDrawInstances>,
    std::collections::HashMap<std::any::TypeId, Box<dyn std::any::Any>>,
    /// The last stale (index, generation) `Index` reported under the
    /// `drawlist` trace topic, so a holder spinning on one dead id is named
    /// once with its backtrace, not per access.
    std::cell::Cell<Option<(usize, u64)>>,
);
impl Default for CxDrawListPool {
    fn default() -> Self {
        let budget = crate::retained_instances::RetainedUploadBudget::default();
        let retired = std::rc::Rc::new(RetiredDrawInstances {
            values: std::cell::RefCell::new(Vec::with_capacity(4096)),
            recording_releases: std::cell::RefCell::new(std::collections::VecDeque::with_capacity(4096)),
            regions: Default::default(),
            pending: budget.retirement_queued.clone(),
        });
        Self(
            Default::default(),
            budget,
            None,
            retired,
            Default::default(),
            std::cell::Cell::new(None),
        )
    }
}
impl CxDrawListPool {
    pub(crate) fn release_retired_regions(&self, store: &mut crate::instance_store::InstanceStore) {
        for region in self.3.regions.borrow_mut().drain(..) {
            store.release(region);
        }
    }

    pub fn prepared_metadata_leases(&self) -> usize {
        self.0
            .pool
            .iter()
            .filter(|s| s.recording_metadata.is_some())
            .count()
    }
    /// Free slots keep reusable metadata, but their old backing allocations
    /// are not residents. Reserve worker service before detaching storage, so
    /// a full queue preserves both the payload and this bounded retry cursor.
    pub fn retire_free_items<P: Send + 'static>(
        &mut self,
        pool: &crate::thread::TaskPool,
        frame: u64,
        mut take_backend: impl FnMut(&mut CxDrawItem) -> P,
    ) -> bool {
        self.retire_free_items_with_ids(pool, frame, |_, _, os| take_backend(os))
    }
    /// Waits for the workers that retirement with backend payload `P` gave work to.
    #[cfg(test)]
    fn join_retirement_workers<P: Send + 'static>(&mut self) {
        if let Some(batches) = self.4.get_mut(&std::any::TypeId::of::<P>()).and_then(|b| b.downcast_mut::<RetirementBatches<P>>()) {
            batches.join_workers();
        }
    }
    /// The HAL keeps backend allocations outside each draw item.
    /// Give it the exact physical item being retired, under the same reserved
    /// worker service and generation checks as a native backend.
    pub fn retire_free_items_with_ids<P: Send + 'static>(
        &mut self,
        pool: &crate::thread::TaskPool,
        frame: u64,
        mut take_backend: impl FnMut(DrawListId, usize, &mut CxDrawItem) -> P,
    ) -> bool {
        self.publish_instance_retirement_pending();
        if self.1.retirement_frame == Some(frame) {
            return self.has_pending_instance_retirements();
        }
        self.1.retirement_frame = Some(frame);
        if !self.has_pending_instance_retirements() {
            self.1.retirement_queued.store(false, Ordering::Release);
            return false;
        }
        let batches = self
            .4
            .entry(std::any::TypeId::of::<P>())
            .or_insert_with(|| Box::new(RetirementBatches::<P>::new()))
            .downcast_mut::<RetirementBatches<P>>()
            .unwrap();
        if !batches.poll(pool) {
            self.1.retirement_queued.store(true, Ordering::Release);
            return true;
        }
        let started = crate::monotonic_seconds();
        let mut examined = 0;
        // At most 256 payloads / 512 metadata visits / 200 us, with four
        // bounded worker jobs. Larger prepared envelopes drain retired scene
        // inventories without increasing UI time or flooding completion queues.
        for _ in 0..4 {
            if !pool.is_open() { break; }
            let Some(mut batch) = batches.available.pop() else {
                break;
            };
            let mut count = 0;
            while count < batch.items.len() && examined < 512 && (crate::monotonic_seconds() - started) < 200e-6
            {
                examined += 1;
                // Alternate account metadata and payloads while both are
                // pending. All envelopes were allocated on the worker.
                let payloads_pending = self.2.is_some()
                    || self.0.has_pending_retirements()
                    || !self.3.values.borrow().is_empty();
                if examined % 2 == 0 || !payloads_pending {
                    if let Some(record) = self.1.allocations.take_metadata_disposal() {
                        batch.items[count] = Some((None, None, None, Some(record)));
                        count += 1;
                        continue;
                    }
                }
                let retired = self.3.values.borrow_mut().pop();
                if let Some(retired) = retired {
                    batch.items[count] = Some((None, Some(retired), None, None));
                    count += 1;
                    continue;
                }
                let release = self.3.recording_releases.borrow_mut().pop_front();
                if let Some((id, index)) = release {
                    if self.0.is_live_generation(id.0, id.1) {
                        let items = &mut self.0.pool[id.0].draw_items;
                        if let Some(item) = items.buffer.get_mut(index) {
                            item.recording_release_owner = None;
                            if item.uploaded_recording_scratch() {
                                let storage = item.instances.replace(RecordingBuffer::new(items.recording_budget.clone()));
                                batch.items[count] = Some((None, None, storage, None));
                                count += 1;
                            }
                        }
                    }
                    // An unfinished copy is not retirement debt. A later
                    // backend mutation queues its next check; a paused/evicted
                    // owner cannot keep the event loop alive through this queue.
                    continue;
                }
                let (id, index) = match self.2 {
                    Some((id, index))
                        if !self.0.is_live_generation(id.0, id.1)
                            && self.0.pool[id.0].generation == id.1
                            && index < self.0.pool[id.0].draw_items.buffer.len() =>
                    {
                        (id, index)
                    }
                    _ => {
                        self.2 = None;
                        let Some(index) = self.0.take_free_retirement() else {
                            if self.0.has_pending_retirements() {
                                continue;
                            }
                            break;
                        };
                        self.2 = Some((DrawListId(index, self.0.pool[index].generation), 0));
                        continue;
                    }
                };
                let item = &mut self.0.pool[id.0].draw_items.buffer[index];
                batch.items[count] = Some((
                    Some(take_backend(id, index, item)),
                    item.retained_instances.take(),
                    item.instances.take(),
                    None,
                ));
                count += 1;
                item.instances = Some(RecordingBuffer::default());
                item.kind = CxDrawKind::Empty;
                item.instance_upload_pending = false;
                self.2 = Some((id, index + 1));
            }
            if count == 0 {
                batches.available.push(batch);
                break;
            }
            let returned = batches.returned_tx.clone();
            let counter = self.1.retirements.clone();
            counter.fetch_add(1, Ordering::AcqRel);
            if let Ok(handle) = pool.submit_internal(crate::thread::Class::Background, move || {
                for item in &mut batch.items {
                    drop(item.take());
                }
                // On context shutdown the receiver can disappear; disposal of
                // that empty envelope still occurs here on the worker.
                let _ = returned.try_send(batch);
                counter.fetch_sub(1, Ordering::AcqRel);
                crate::thread::SignalToUI::set_internal_signal();
            }) { batches.in_flight.push(handle); }
        }
        // Settlement includes rotating scans and completion/metadata debt,
        // not just the queue of freed CPU publications. Otherwise a view can
        // announce rest while the backend still evicts on later paint beats.
        self.publish_instance_retirement_pending();
        self.has_pending_instance_retirements()
    }
    pub fn attach_shared(
        &mut self,
        id: DrawListId,
        index: usize,
        block: &crate::shared_instances::SharedInstances,
        first: usize,
        count: usize,
    ) -> Result<(), AttachError> {
        if self.is_id_freed(id) || index >= self[id].draw_items.len() {
            return Err(AttachError::NoDrawCall);
        }
        let receipt = block.receipt();
        if receipt.released() { return Err(AttachError::Released); }
        if receipt.failed() { return Err(AttachError::Failed); }
        if !receipt.upload_ready() { return Err(AttachError::NotReady); }
        let Some(range) = block.slice(first, count) else { return Err(AttachError::RangeOutOfBounds); };
        let slots = self[id].draw_items[index]
            .kind
            .draw_call()
            .map(|call| call.total_instance_slots)
            .ok_or(AttachError::NoDrawCall)?;
        if slots == 0 || block.slots() != slots { return Err(AttachError::StrideMismatch); }
        let publication = block.retained();
        self.set_retained_publication(id, index, &publication);
        let item = &mut self[id].draw_items[index];
        item.retained_instance_count = count;
        item.retained_prefetched = true;
        item.instance_ranges = if first == 0 && count == block.count() {
            Vec::new()
        } else {
            vec![range.start as u32..range.end as u32]
        };
        item.shared = Some((block.clone(), range));
        let items = &self[id].draw_items;
        items.clean_leaf.set(false);
        items.instance_counters.set(None);
        Ok(())
    }

    /// Release a draw item's lease: the item draws nothing until the next
    /// attach; the block's backing is retired by the backend once its last
    /// reader completes (`retire_complete`).
    pub fn detach_shared(&mut self, id: DrawListId, index: usize) -> bool {
        if self.is_id_freed(id) || index >= self[id].draw_items.len() { return false; }
        let item = &mut self[id].draw_items[index];
        if item.shared.take().is_none() { return false; }
        // The backing lease goes now, not at the next collection: a detached
        // item may never be collected again (a suspended stream), and it
        // must not pin the block's buffer until its list retires.
        // The lease goes with the adapter publication: the item becomes an
        // immediate with zero bytes, the collector serves it, and the backend
        // retires its buffer through the completed-reader path (contract §3.4).
        item.retained_instances = None;
        item.retained_instance_count = 0;
        item.retained_prefetched = false;
        item.instance_ranges.clear();
        item.instance_upload_pending = true;
        if let Some(call) = item.kind.draw_call_mut() {
            call.instance_dirty = true;
        }
        item.reset_retained_content_receipt();
        let items = &self[id].draw_items;
        items.clean_leaf.set(false);
        items.instance_counters.set(None);
        true
    }

    /// Replace a draw item's retained publication (a re-recorded or
    /// detached list among them); true when the publication changed.
    pub fn set_retained_publication(&mut self, id: DrawListId, index: usize, publication: &crate::retained_instances::RetainedInstances) -> bool {
        self[id].draw_items.set_retained_publication(index, publication)
    }

    /// Detach a completed cached backend publication. Keep the CPU recording
    /// and invalidate all upload/consumption proofs so re-entry retries it.
    pub fn evict_retained_item(&mut self, id: DrawListId, index: usize) {
        self.1.evictions += 1;
        // The list's cached "nothing to upload" proofs no longer hold: an
        // evicted item in a leaf whose proof said clean was never collected
        // again until the list re-recorded (the reclaim path resets both).
        self[id].draw_items.clean_leaf.set(false);
        self[id].draw_items.instance_counters.set(None);
        let item = &mut self[id].draw_items[index];
        item.retained_gpu_evicted = true;
        item.retained_instance_id = 0;
        item.resident_schema = 0;
        item.consumed_instance_id = 0;
        item.consumed_serial = 0;
        item.consumed_uniforms_gen = 0;
        item.reset_retained_content_receipt();
        item.instance_upload_pending = true;
        if let Some(publication) = &item.retained_instances {
            item.retained_upload_range = 0..publication.float_len();
        }
        if let Some(call) = item.kind.draw_call_mut() {
            call.instance_dirty = true;
        }
    }

    /// Publish a current receipt, including after the last bounded backend
    /// service or on a frame with no dirty passes. The previous publication
    /// is never itself evidence of outstanding work.
    pub fn publish_instance_retirement_pending(&self) -> bool {
        let pending = self.has_pending_instance_retirements();
        self.1.retirement_queued.store(pending, Ordering::Release);
        pending
    }

    /// The terms of `has_pending_instance_retirements`, named (diagnostics:
    /// which maintenance a rest is still waiting for).
    pub fn instance_retirement_terms(&self) -> String {
        let terms = [
            ("allocations", self.1.allocations.has_pending_retirements()),
            ("batch", self.2.is_some()),
            ("pool", self.0.has_pending_retirements()),
            ("values", !self.3.values.borrow().is_empty()),
            ("releases", !self.3.recording_releases.borrow().is_empty()),
            ("retirements", self.1.retirements.load(Ordering::Acquire) != 0),
        ];
        terms.iter().filter(|(_, on)| *on).map(|(name, _)| *name).collect::<Vec<_>>().join(",")
    }

    pub fn has_pending_instance_retirements(&self) -> bool {
        // The rotating working-set scan is a paint-time census of unused
        // tail items: it advances with paints and finds nothing an idle app
        // needs, so it never holds the app's maintenance wake (it held it
        // forever at rest: 25 frames/s asking for a paint nothing wanted).
        self.1.allocations.has_pending_retirements()
            || self.2.is_some()
            || self.0.has_pending_retirements()
            || !self.3.values.borrow().is_empty()
            || !self.3.recording_releases.borrow().is_empty()
            || self.1.retirements.load(Ordering::Acquire) != 0
    }
    pub fn list_and_upload_budget(
        &mut self,
        id: DrawListId,
    ) -> (
        &mut CxDrawList,
        &mut crate::retained_instances::RetainedUploadBudget,
    ) {
        let slot = &mut self.0.pool[id.0];
        assert_eq!(slot.generation, id.1, "stale draw-list generation");
        (&mut slot.item, &mut self.1)
    }
    pub fn alloc(&mut self) -> DrawList {
        let draw_list = DrawList(self.0.alloc());
        self.reset_allocated(draw_list.id());
        draw_list
    }

    fn reset_allocated(&mut self, id: DrawListId) {
        // A stale view_clip from a dropped list would clip the new owner's instances.
        let recording_budget = self.1.recordings.clone();
        {
            // The pool can return a freed list before its retirement cursor reaches it.
            let items = &mut self[id].draw_items;
            let top = std::mem::take(&mut items.region_top);
            for item in &mut items.buffer[..top] {
                retire_region(&items.retired_instances, item);
            }
        }
        self[id].draw_items.recording_budget = recording_budget;
        self[id].draw_items.list_id = Some(id);
        self[id].draw_items.retired_instances = Some(self.3.clone());
        self[id].draw_items.clean_leaf.set(false);
        self[id].draw_items.instance_counters.set(None);
        self[id].draw_list_uniforms = Default::default();
        self[id].hard_clip = None;
        self[id].recorded = false;
        self[id].record_when_reached = false;
        self[id].retain_empty = false;
        self[id].zbias_hold = None;
        self[id].reset_zbias = false;
        self[id].input_transparent = false;
        self[id].upload_priority = 2;
        self[id].owner = crate::gpu_ledger::innermost_owner();
        self[id].gpu_eviction_distance = f64::INFINITY;
        self[id].glyph_uses.clear();
    }

    /// Every live draw list.
    pub fn iter_live(&self) -> impl Iterator<Item = &CxDrawList> + '_ {
        self.id_iter().map(|id| &self[id])
    }

    /// Every live draw list id (the tweaker's colour pulse walks all
    /// draw calls in place).
    pub fn id_iter(&self) -> impl Iterator<Item = DrawListId> + '_ {
        self.0.pool.iter().enumerate().filter_map(|(i, d)| {
            let id = DrawListId(i, d.generation);
            if self.is_id_freed(id) {
                None
            } else {
                Some(id)
            }
        })
    }

    pub fn checked_index(&self, index: DrawListId) -> Option<&CxDrawList> {
        let slot = self.0.pool.get(index.0)?;
        (slot.generation == index.1).then_some(&slot.item)
    }

    pub fn checked_index_mut(&mut self, index: DrawListId) -> Option<&mut CxDrawList> {
        let slot = self.0.pool.get_mut(index.0)?;
        (slot.generation == index.1).then_some(&mut slot.item)
    }

    /// True if this draw list's slot has been handed back to the free pool (its owning widget
    /// was dropped) but not yet reused. A freed slot keeps its generation until realloc, so
    /// `checked_index` still returns it — this distinguishes "dropped, awaiting reuse" so callers
    /// (e.g. the overlay flush) can drop a stale sub-list whose widget no longer exists.
    pub fn is_id_freed(&self, index: DrawListId) -> bool {
        !self.0.is_live_generation(index.0, index.1)
    }
    /// Physical backend storage may outlive a handle generation. Query the
    /// current slot without allocating an inventory of all live handles.
    pub fn is_slot_freed(&self, index: usize) -> bool {
        self.0.is_free(index)
    }
}

impl CxDrawListPool {
    /// Clear every retained draw call's binding of the given textures and
    /// uniform buffers, wherever it lives. A hidden retained slot keeps its
    /// bindings until it activates again, so a resource its owner released
    /// can only be freed once those slots let go. No pass is marked for
    /// repaint: a call binding a released resource draws nothing until its
    /// owner rebinds it. Returns the number of bindings cleared.
    pub fn release_bindings(
        &mut self,
        textures: &[crate::texture::TextureId],
        uniform_buffers: &[crate::uniform_buffer::UniformBufferId],
    ) -> usize {
        let mut cleared = 0;
        for list in 0..self.0.pool.len() {
            let generation = self.0.pool[list].generation;
            if !self.0.is_live_generation(list, generation) {
                continue;
            }
            let items = &mut self.0.pool[list].item.draw_items;
            for item in items.buffer.iter_mut() {
                let Some(call) = item.kind.draw_call_mut() else {
                    continue;
                };
                for slot in call.texture_slots.iter_mut() {
                    if slot.as_ref().is_some_and(|t| textures.contains(&t.texture_id())) {
                        *slot = None;
                        cleared += 1;
                    }
                }
                for slot in call.uniform_buffer_slots.iter_mut() {
                    if slot.as_ref().is_some_and(|u| uniform_buffers.contains(&u.uniform_buffer_id())) {
                        *slot = None;
                        cleared += 1;
                    }
                }
            }
        }
        cleared
    }

    /// The geometries the draw calls of every live draw list name: what the
    /// backend can still paint, since a list that was not redrawn is painted
    /// as it stands. Only each list's active items count (`draw_items.len()`;
    /// slots past it are recording spares). A dropped `Geometry` is freed
    /// only when it is not in this set (`CxGeometryPool::release_unreferenced`).
    pub fn referenced_geometries(&self) -> HashSet<GeometryId> {
        let mut referenced = HashSet::new();
        self.referenced_geometries_into(&mut referenced);
        referenced
    }

    /// Refill an existing set with all geometries named by active draw calls.
    pub fn referenced_geometries_into(&self, referenced: &mut HashSet<GeometryId>) {
        referenced.clear();
        for list in 0..self.0.pool.len() {
            let generation = self.0.pool[list].generation;
            if !self.0.is_live_generation(list, generation) {
                continue;
            }
            let items = &self.0.pool[list].item.draw_items;
            for index in 0..items.len() {
                if let Some(geometry_id) = items[index].kind.draw_call().and_then(|call| call.geometry_id) {
                    referenced.insert(geometry_id);
                }
            }
        }
    }
}
impl std::ops::Index<DrawListId> for CxDrawListPool {
    type Output = CxDrawList;
    fn index(&self, index: DrawListId) -> &Self::Output {
        let d = &self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Drawlist id generation wrong index: {} current gen:{} in pointer:{}",
                index.0, d.generation, index.1
            );
            // The holder of a dead id is what matters, and the error line
            // above cannot name it (a stale id indexed per frame logged
            // 35 000 lines a second in a user's window without once saying
            // who held it). Under the `drawlist` trace topic the first
            // access of each stale (index, generation) carries a backtrace.
            if crate::makepad_error_log::trace_enabled("drawlist")
                && self.5.get() != Some((index.0, index.1))
            {
                self.5.set(Some((index.0, index.1)));
                error!(
                    "Drawlist stale id index: {} gen:{} (current gen:{}) first access from:\n{}",
                    index.0,
                    index.1,
                    d.generation,
                    std::backtrace::Backtrace::force_capture()
                );
            }
        }
        &d.item
    }
}

impl std::ops::IndexMut<DrawListId> for CxDrawListPool {
    fn index_mut(&mut self, index: DrawListId) -> &mut Self::Output {
        let d = &mut self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Drawlist id generation wrong {} {} {}",
                index.0, d.generation, index.1
            )
        }
        &mut d.item
    }
}

#[derive(Default, Clone, Script, ScriptHook, Copy)]
#[repr(C)]
pub struct DrawCallUniforms {
    #[live]
    pub zbias: f32,
    /// 1: the call writes premultiplied colour (it blends over, `alpha_blend`); 0: its colour as
    /// it is (no blending, a raw or max-blend shader; in an MSAA pass its alpha is coverage).
    /// What a linear-light pass's output epilogue undoes before it decodes
    /// (`DrawPassUniforms::linear_light`).
    #[live]
    pub premultiplied: f32,
    #[live]
    pub pad2: f32,
    #[live]
    pub pad3: f32,
}

crate::makepad_math::impl_gpu_pod!(DrawCallUniforms,
    zbias: f32,
    premultiplied: f32,
    pad2: f32,
    pad3: f32,
);

impl DrawCallUniforms {
    /// A call's block: its zbias comes with its paint order; `premultiplied` from how it blends.
    pub fn for_call(mapping: &CxDrawShaderMapping, options: &CxDrawShaderOptions) -> Self {
        // The declared rule every backend applies: only a BGRA8-declared shader blends.
        let over = options.alpha_blend && mapping.color_format.blends() && mapping.blend_op == DrawShaderBlendOp::Over;
        Self { premultiplied: if over { 1.0 } else { 0.0 }, ..Self::default() }
    }

    // The array length is in f32 elements, not bytes, hence the >> 2.
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<DrawCallUniforms>() >> 2] {
        crate::makepad_math::bytemuck::cast_ref(self)
    }
    /*
    pub fn get_local_scroll(&self) -> Vec4f {
        self.draw_scroll
    }*/

    /// Sets the zbias, returning `true` if it actually changed.
    ///
    /// The zbias is recomputed from the global draw order on every frame, so it shifts whenever
    /// a sibling draw list grows or shrinks -- including for a cached draw call that was not
    /// redrawn and therefore has `uniforms_dirty` unset. Backends that only upload
    /// `DrawCallUniforms` when `uniforms_dirty` is set must also upload when this returns `true`,
    /// or the GPU keeps a stale depth for that draw call and the depth test rejects it.
    pub fn set_zbias(&mut self, zbias: f32) -> bool {
        let changed = self.zbias != zbias;
        self.zbias = zbias;
        changed
    }
    /*
    pub fn set_clip(&mut self, clip: (Vec2f, Vec2f)) {
        self.draw_clip_x1 = clip.0.x;
        self.draw_clip_y1 = clip.0.y;
        self.draw_clip_x2 = clip.1.x;
        self.draw_clip_y2 = clip.1.y;
    }

    pub fn set_local_scroll(&mut self, scroll: Vec2f, local_scroll: Vec2f, options: &CxDrawShaderOptions) {
        self.draw_scroll.x = scroll.x;
        if !options.no_h_scroll {
            self.draw_scroll.x += local_scroll.x;
        }
        self.draw_scroll.y = scroll.y;
        if !options.no_v_scroll {
            self.draw_scroll.y += local_scroll.y;
        }
        self.draw_scroll.z = local_scroll.x;
        self.draw_scroll.w = local_scroll.y;
    }*/
}

#[repr(C)]
pub enum CxDrawKind {
    NativeLayer {
        id: crate::native_layer::NativeLayerId,
        rect: Rect,
        /// Turtle clipping in list-local coordinates, before `view_shift`.
        clip: (Vec2d, Vec2d),
        style: crate::native_layer::NativeLayerStyle,
    },
    SubList(DrawListId),
    DrawCall(CxDrawCall),
    Empty,
}

#[derive(Clone, Copy)]
pub(crate) struct ItemRegion {
    pub(crate) region: crate::instance_store::RegionRef,
    pub(crate) slab: u32,
    pub(crate) first_row: u32,
    pub(crate) rows: u32,
    pub(crate) stride: u32,
}

// Collection reads only this header for clean calls/child links. Keep it
// together instead of faulting pages containing the large uniform payload.
#[repr(C)]
pub struct CxDrawItem {
    /// A partial backend copy owes another frame even after recording stops.
    pub instance_upload_pending: bool,
    /// An intentionally hidden retained stream whose physical backing was reclaimed.
    pub retained_gpu_evicted: bool,
    /// Explicitly prefetched LOD backing stays resident while this list is demanded.
    /// Off-demand and unused recording slots remain eligible for reclamation.
    pub retained_prefetched: bool,
    /// Optional detail over an already painted surface. Missing backing may
    /// defer this item, but must never hold the containing window's present.
    pub retained_progressive: bool,
    pub redraw_id: u64,
    pub kind: CxDrawKind,
    // these values stick around to reduce buffer churn
    pub draw_item_id: usize,
    pub instances: Option<RecordingBuffer>,
    pub(crate) instance_region: Option<ItemRegion>,
    recording_release_owner: Option<DrawListId>,
    recording_metadata: Option<Arc<CpuReservation>>,
    /// Immutable worker payload; old callers continue using `instances`.
    pub retained_instances: Option<crate::retained_instances::RetainedInstances>,
    pub retained_instance_id: u64,
    /// Immutable layout/font interpretation of the wanted and resident bytes.
    /// Zero preserves the ordinary immediate/retained API contract.
    pub retained_schema: u64,
    pub resident_schema: u64,
    /// Backend consumption, distinct from recording and upload admission.
    pub consumed_instance_id: u64,
    pub consumed_schema: u64,
    pub consumed_serial: u64,
    pub consumed_uniforms_gen: u64,
    /// First matching retained-content receipt for this item's current
    /// immutable publication/schema/recording cycle. Backend `consumed_serial`
    /// stays the latest encode; this memo is observational only.
    content_receipt: Cell<RetainedContentReceipt>,
    /// Bounds of immutable rows in a publication or a plain recording's region.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) retained_bounds: Cell<Option<(crate::frame_build::RetainedBoundsKey, [f32; 4])>>,
    /// Recording may vary draw count without changing the immutable publication.
    pub retained_instance_count: usize,
    pub retained_upload_range: std::ops::Range<usize>,
    /// The instances submitted when non-empty: absolute instance indices,
    /// each range clamped to what is resident. An owner whose one recording
    /// holds a spatially sorted inventory (the map's scene lists) or a
    /// row-ordered publication (a code view) presents the part a camera or
    /// a tile sheet needs without re-recording or re-uploading anything;
    /// the backends draw one call per range. Empty: every instance.
    /// Per backend: Metal draws one `drawIndexedPrimitives … baseInstance`
    /// per range; other backends consume ranges from the frame packet.
    pub instance_ranges: Vec<std::ops::Range<u32>>,
    /// The residency lease of the DL-1 contract: a ready shared-instance
    /// block and the instance range this item draws from it (`attach_shared`
    /// refuses an unready block, so a draw of one is impossible by
    /// construction). Until DL-5 deletes the retained path, the attached
    /// block also drives the old fields through its adapter publication.
    pub shared: Option<(crate::shared_instances::SharedInstances, std::ops::Range<usize>)>,
    #[cfg(target_arch = "wasm32")]
    pub os: CxOsDrawCall,
}

/// Why `CxDrawListPool::attach_shared` refused a block.
/// Observational first-submit of one immutable retained content cycle.
/// Zero `first_serial` is empty. Keyed by publication, schema, and recording
/// identity so slot reuse and siblings cannot inherit a wait.
#[derive(Clone, Copy, Default)]
struct RetainedContentReceipt {
    instance_id: u64,
    schema: u64,
    redraw_id: u64,
    first_serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachError {
    /// The block's upload has not completed (`receipt().upload_ready()` is
    /// false): draw the previous ready block, or nothing, and attach later.
    NotReady,
    /// The block's upload failed; the producer republishes.
    Failed,
    /// The block was released; a new publication is needed.
    Released,
    /// `first + count` exceeds the block's instance count.
    RangeOutOfBounds,
    /// The block's stride is not the draw call's instance stride.
    StrideMismatch,
    /// The list is dead, the item index is out of range, or the item is not a draw call.
    NoDrawCall,
}

impl CxDrawItem {
    /// Fill `out` with (first, count) pairs for the resident rows this item draws.
    /// Shared slices use absolute block indices. An ordinary publication draws at
    /// most its requested count, and an empty range list selects all drawable rows.
    pub(crate) fn draw_ranges<T: From<[u32; 2]>>(&self, resident_rows: u32, out: &mut Vec<T>) {
        out.clear();
        // Suspending a retained item leaves any shared slice attached.
        if self.retained_zero_ink() {
            return;
        }
        let count = if let Some((block, _)) = &self.shared {
            block.count()
        } else if self.retained_instances.is_some() {
            self.retained_instance_count
        } else {
            resident_rows as usize
        };
        let rows = count.min(resident_rows as usize) as u32;
        if rows == 0 {
            return;
        }
        out.reserve_exact(self.instance_ranges.len().max(1));
        if self.instance_ranges.is_empty() {
            out.push([0, rows].into());
        } else {
            for range in &self.instance_ranges {
                let end = range.end.min(rows);
                if range.start < end {
                    out.push([range.start, end - range.start].into());
                }
            }
        }
    }

    fn uploaded_recording_scratch(&self) -> bool {
        !self.instance_upload_pending && !self.retained_gpu_evicted
            && self.kind.draw_call().is_some_and(|call| !call.instance_dirty)
            && self.retained_instances.as_ref().is_some_and(|p| p.id() == self.retained_instance_id)
            && self.instances.as_ref().is_some_and(|v| v.is_empty() && v.capacity() != 0)
    }
    /// Shared presentation policy, also used by the software recorder. Only
    /// hosts that supply a stable underlying surface opt into progressive ink.
    /// Ordinary surfaces/texture producers keep their complete-frame contract.
    /// Only an item with NO resident backing holds the present. A replacement
    /// still copying keeps its previous complete payload on screen (both the
    /// Metal and the software copy paths replace out of place or whole), which
    /// is exactly what a skipped present would have shown anyway — only later.
    pub fn blocks_present(&self, resident_instances: usize) -> bool {
        let Some(call) = self.kind.draw_call() else { return false; };
        let slots = call.total_instance_slots;
        if slots == 0 { return false; }
        let wanted = self.retained_instances.as_ref().map_or_else(
            || self.instances.as_ref().map_or(0, |v| v.len() / slots),
            |_| self.retained_instance_count);
        wanted != 0 && !(self.retained_progressive && self.retained_instances.is_some())
            && resident_instances == 0
    }
    pub fn retained_zero_ink(&self) -> bool {
        self.retained_instance_count == 0 && self.retained_instances.is_some()
    }
    pub fn retained_upload_suspended(&self) -> bool {
        self.retained_zero_ink() && !self.retained_prefetched
    }
    pub fn retained_upload_needed(&self) -> bool {
        !self.retained_upload_suspended()
            && (self.retained_gpu_evicted
                || self.instance_upload_pending
                || self
                    .kind
                    .draw_call()
                    .is_some_and(|call| call.instance_dirty))
    }

    /// Exact ordinary/retained draw delivery. A binding change cannot inherit a
    /// previous command's receipt; camera matrices in the parent stay separate.
    pub fn draw_consumption_complete(&self, completed: u64) -> bool {
        self.kind.draw_call().is_some_and(|call| {
            !call.instance_dirty && call.uniforms_gen == self.consumed_uniforms_gen
        }) && !self.instance_upload_pending
            && self.retained_consumption_complete(completed)
    }
    pub fn retained_consumption_complete(&self, completed: u64) -> bool {
        self.retained_binding_ready()
            && self.consumed_instance_id == self.retained_instance_id
            && self.consumed_schema == self.retained_schema
            && self.consumed_serial != 0
            && self.consumed_serial <= completed
    }
    /// First GPU serial that consumed this item's current immutable retained
    /// publication and schema, once that serial's fence has completed.
    /// Returns that first serial, never the latest encode. Ordinary items
    /// without a retained publication keep latest-completed semantics.
    /// Camera/uniform/range presentation of the same content does not move
    /// the wait. An invalid observation clears the memo.
    pub fn retained_content_serial(&self, completed: u64) -> Option<u64> {
        if self.retained_instances.is_none() {
            return self
                .retained_consumption_complete(completed)
                .then_some(self.consumed_serial)
                .filter(|serial| *serial != 0);
        }
        if !self.retained_content_observation_valid() {
            self.reset_retained_content_receipt();
            return None;
        }
        let mut stamp = self.content_receipt.get();
        if stamp.instance_id != self.retained_instance_id
            || stamp.schema != self.retained_schema
            || stamp.redraw_id != self.redraw_id
            || stamp.first_serial == 0
        {
            stamp = RetainedContentReceipt {
                instance_id: self.retained_instance_id,
                schema: self.retained_schema,
                redraw_id: self.redraw_id,
                first_serial: self.consumed_serial,
            };
            self.content_receipt.set(stamp);
        }
        (stamp.first_serial != 0 && stamp.first_serial <= completed).then_some(stamp.first_serial)
    }
    fn retained_content_observation_valid(&self) -> bool {
        self.retained_instances.is_some()
            && self.retained_instance_id != 0
            && self.retained_binding_ready()
            && !self.instance_upload_pending
            && self.kind.draw_call().is_some_and(|call| !call.instance_dirty)
            && self.consumed_instance_id == self.retained_instance_id
            && self.consumed_schema == self.retained_schema
            && self.consumed_serial != 0
    }
    pub(crate) fn reset_retained_content_receipt(&self) {
        self.content_receipt.set(RetainedContentReceipt::default());
    }
    /// A progressive replacement may keep drawing its previous complete
    /// backing under the same instance/uniform schema. This is presentation
    /// only: upload and consumption receipts still require the new identity.
    pub fn retained_presentable(&self, resident_instances: usize) -> bool {
        self.retained_binding_ready()
            || (self.retained_progressive
                && self.instance_upload_pending
                && !self.retained_gpu_evicted
                && self.retained_instances.is_some()
                && self.retained_instance_id != 0
                && self.retained_schema == self.resident_schema
                && resident_instances != 0)
    }

    pub fn retained_binding_ready(&self) -> bool {
        if self.retained_gpu_evicted && !self.retained_zero_ink() {
            return false;
        }
        if self.retained_instances.is_none()
            && self
                .instances
                .as_ref()
                .is_some_and(RecordingBuffer::refused)
        {
            return false;
        }
        (self.retained_schema == 0 || self.retained_schema == self.resident_schema)
            && self
                .retained_instances
                .as_ref()
                .is_none_or(|p| p.id() == self.retained_instance_id)
    }
}

impl std::ops::Deref for CxDrawItem {
    type Target = CxDrawKind;
    fn deref(&self) -> &Self::Target {
        &self.kind
    }
}

impl CxDrawKind {
    pub fn is_empty(&self) -> bool {
        match self {
            CxDrawKind::Empty => true,
            _ => false,
        }
    }

    pub fn sub_list(&self) -> Option<DrawListId> {
        match self {
            CxDrawKind::SubList(id) => Some(*id),
            _ => None,
        }
    }
    pub fn draw_call(&self) -> Option<&CxDrawCall> {
        match self {
            CxDrawKind::DrawCall(call) => Some(call),
            _ => None,
        }
    }
    pub fn draw_call_mut(&mut self) -> Option<&mut CxDrawCall> {
        match self {
            CxDrawKind::DrawCall(call) => Some(call),
            _ => None,
        }
    }
}

#[repr(C)]
pub struct CxDrawCall {
    pub instance_dirty: bool,
    pub uniforms_dirty: bool,
    pub total_instance_slots: usize,
    pub draw_shader_id: DrawShaderId, // if shader_id changed, delete gl vao
    pub options: CxDrawShaderOptions,
    pub append_group_id: u64,
    pub draw_call_uniforms: DrawCallUniforms, // draw uniforms
    pub geometry_id: Option<GeometryId>,
    /// The shader's dyn-uniform block (`mapping.dyn_uniforms.total_slots`).
    pub dyn_uniforms: Vec<f32>,
    pub texture_slots: [Option<Texture>; DRAW_CALL_TEXTURE_SLOTS],
    pub uniform_buffer_slots: [Option<UniformBuffer>; DRAW_CALL_UNIFORM_BUFFER_SLOTS],
    #[cfg(not(target_arch = "wasm32"))]
    pub storage_buffers: Vec<(LiveId, crate::GpuBuffer)>,
    /// Replaced with a process-wide unique generation (`Cx::next_uniform_gen()`) whenever either
    /// uniform block owned by this draw call changes; `UniformStream::put_dyn` relies on distinct
    /// `dyn_uniforms` blocks never sharing a generation.
    pub uniforms_gen: u64,
    /// Component nesting depth (`Cx::nesting_depth`) at the moment this call
    /// was created. The exploded z-layer view hands this to the shader in
    /// place of the paint-order zbias, so one plane = one nesting level.
    /// Stamped always (one f32 write per call creation); read only while the
    /// mode is up.
    pub turtle_depth: f32,
    /// The pick id (`Cx::set_pick_id`) current when this call was made: a
    /// pick variant writes it where the call covers.
    pub pick_id: u32,
}

/// `dst` = `src` at exactly `floats` lanes (cut or padded with zeros): a
/// draw call's block is its shader's size whatever the vars hold.
fn sized_dyn_uniforms(dst: &mut Vec<f32>, src: &[f32], floats: usize) {
    dst.clear();
    dst.extend_from_slice(&src[..src.len().min(floats)]);
    dst.resize(floats, 0.0);
}

/// `dst` takes `src`'s values, keeping at least its own length (a call's
/// block stays its shader's size).
pub(crate) fn copy_dyn_uniforms(dst: &mut Vec<f32>, src: &[f32]) {
    let n = dst.len().max(src.len());
    dst.clear();
    dst.extend_from_slice(src);
    dst.resize(n, 0.0);
}

/// Whether a call's block differs from the vars' (missing lanes read 0).
fn dyn_uniforms_differ(call: &[f32], vars: &[f32]) -> bool {
    let n = call.len().max(vars.len());
    (0..n).any(|i| call.get(i).copied().unwrap_or(0.0).to_bits() != vars.get(i).copied().unwrap_or(0.0).to_bits())
}

impl CxDrawCall {
    fn update_from(
        &mut self,
        mapping: &CxDrawShaderMapping,
        draw_vars: &DrawVars,
        turtle_depth: f32,
        uniforms_gen: u64,
    ) {
        debug_assert_ne!(uniforms_gen, 0);
        self.geometry_id = draw_vars.geometry_id;
        self.options.clone_from(&draw_vars.options);
        self.append_group_id = draw_vars.append_group_id;
        self.draw_shader_id = draw_vars.draw_shader_id.unwrap();
        self.total_instance_slots = mapping.instances.total_slots;
        self.draw_call_uniforms = DrawCallUniforms::for_call(mapping, &draw_vars.options);
        sized_dyn_uniforms(&mut self.dyn_uniforms, &draw_vars.dyn_uniforms, mapping.dyn_uniforms.total_slots);
        self.texture_slots.clone_from(&draw_vars.texture_slots);
        #[cfg(not(target_arch = "wasm32"))]
        self.storage_buffers.clone_from(&draw_vars.storage_buffers);
        self.uniform_buffer_slots
            .clone_from(&draw_vars.uniform_buffer_slots);
        self.instance_dirty = true;
        self.uniforms_dirty = true;
        self.uniforms_gen = uniforms_gen;
        self.turtle_depth = turtle_depth;
    }

    pub fn new(
        mapping: &CxDrawShaderMapping,
        draw_vars: &DrawVars,
        turtle_depth: f32,
        uniforms_gen: u64,
    ) -> Self {
        debug_assert_ne!(uniforms_gen, 0);
        CxDrawCall {
            geometry_id: draw_vars.geometry_id,
            options: draw_vars.options.clone(),
            append_group_id: draw_vars.append_group_id,
            draw_shader_id: draw_vars.draw_shader_id.unwrap(),
            total_instance_slots: mapping.instances.total_slots,
            draw_call_uniforms: DrawCallUniforms::for_call(mapping, &draw_vars.options),
            dyn_uniforms: {
                let mut u = Vec::new();
                sized_dyn_uniforms(&mut u, &draw_vars.dyn_uniforms, mapping.dyn_uniforms.total_slots);
                u
            },
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: draw_vars.storage_buffers.clone(),
            texture_slots: draw_vars.texture_slots.clone(),
            uniform_buffer_slots: draw_vars.uniform_buffer_slots.clone(),
            instance_dirty: true,
            uniforms_dirty: true,
            uniforms_gen,
            turtle_depth,
            pick_id: 0,
        }
    }

    #[inline]
    pub fn mark_uniforms_dirty(&mut self, uniforms_gen: u64) {
        debug_assert_ne!(uniforms_gen, 0);
        self.uniforms_dirty = true;
        self.uniforms_gen = uniforms_gen;
    }

    /// The z the shader sees in `world.z`. Paint order normally; the emitting
    /// component's nesting depth while the pass is exploded — deeper nesting
    /// is a larger z, and the ortho maps larger z nearer the viewer, so
    /// children lift toward you and parents stay at the bottom of the stack.
    pub fn resolve_zbias(&mut self, paint_order: f32, sploded: bool, uniforms_gen: u64) -> bool {
        let z = if sploded {
            // One level is worth far more than any widget's own `draw_depth`,
            // so those stay an in-plane tie-break instead of whole planes of
            // separation. See `sploded::SPLODED_DEPTH_UNIT`.
            self.turtle_depth * crate::sploded::SPLODED_DEPTH_UNIT
        } else {
            paint_order
        };
        let changed = self.draw_call_uniforms.set_zbias(z);
        if changed {
            debug_assert_ne!(uniforms_gen, 0);
            self.uniforms_gen = uniforms_gen;
        }
        changed
    }
}

#[derive(Clone, Script, ScriptHook, Copy)]
#[repr(C)]
pub struct DrawListUniforms {
    #[live]
    pub view_transform: Mat4f,
    #[live]
    pub view_clip: Vec4f,
    #[live]
    pub view_shift: Vec2f,
    /// 1: `xr_clip` is on for this list (0, the default: off).
    #[live]
    pub xr_clip_on: f32,
    #[live]
    pub pad2: f32,
    /// An XR clip volume for this list's 3D draws: the matrix that maps a fragment's world
    /// position (`view_transform * position`, the room in a headset) into the unit box
    /// [-1, 1]^3. While `xr_clip_on` is 1 `depth_clip` discards the fragments outside it (one
    /// uniform compare while it is off).
    #[live]
    pub xr_clip: Mat4f,
}

crate::makepad_math::impl_gpu_pod!(DrawListUniforms,
    view_transform: Mat4f,
    view_clip: Vec4f,
    view_shift: Vec2f,
    xr_clip_on: f32,
    pad2: f32,
    xr_clip: Mat4f,
);

impl Default for DrawListUniforms {
    fn default() -> Self {
        Self {
            view_transform: Mat4f::identity(),
            // No clip until a caller sets one: a list under a view transform (a zoomed canvas)
            // can draw at any local coordinate. Finite, so the shaders' clamps never meet an inf.
            view_clip: vec4(-f32::MAX, -f32::MAX, f32::MAX, f32::MAX),
            view_shift: vec2(0.0, 0.0),
            xr_clip_on: 0.0,
            pad2: 0.0,
            xr_clip: Mat4f::identity(),
        }
    }
}

impl DrawListUniforms {
    // The array length is in f32 elements, not bytes, hence the >> 2.
    pub fn as_slice(&self) -> &[f32; std::mem::size_of::<DrawListUniforms>() >> 2] {
        crate::makepad_math::bytemuck::cast_ref(self)
    }
}

/// Counts of the current instance recording; uniforms and backend receipts
/// alone do not change them. Retained zero-count draws can still upload bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawItemInstanceCounters {
    pub calls: usize,
    pub instances: usize,
    pub dirty_instances: usize,
    pub dirty_bytes: usize,
    pub upload_pending: bool,
    pub recording_refused: bool,
}

/// A publication leaves a draw slot. Another reader (its producer, or the
/// same publication recorded again) keeps it alive, so this lease is only a
/// count and drops here. The last lease of a superseded publication goes to
/// worker retirement, so freeing its storage never runs on the UI thread.
/// Queueing shared leases too pinned every re-recorded publication in the
/// queue (millions at rest in a retained-heavy app, faster than retirement
/// drains it), and with them the superseded ones that only the queue held.
fn retire_publication(
    queue: &Option<std::rc::Rc<RetiredDrawInstances>>,
    publication: crate::retained_instances::RetainedInstances,
) {
    if publication.readers() > 1 {
        return;
    }
    if let Some(queue) = queue {
        queue.values.borrow_mut().push(publication);
        queue.pending.store(true, Ordering::Release);
    }
}

fn retire_region(queue: &Option<std::rc::Rc<RetiredDrawInstances>>, item: &mut CxDrawItem) {
    if let Some(old) = item.instance_region.take() {
        queue.as_ref().expect("a painted list has a retirement queue").regions.borrow_mut().push(old.region);
    }
}

#[derive(Default)]
pub struct CxDrawItems {
    list_id: Option<DrawListId>,
    retired_instances: Option<std::rc::Rc<RetiredDrawInstances>>,
    // A leaf proven clean by the collector needs no draw-call metadata walk.
    // Every mutable public item access invalidates this proof, including
    // patches that bypass ordinary recording. Parent lists always recurse.
    clean_leaf: std::cell::Cell<bool>,
    instance_counters: std::cell::Cell<Option<Result<DrawItemInstanceCounters, ()>>>,
    // Stable records: growing a parent's inventory moves only pointers, never
    // the large uniform/texture/backend payload of every preceding child.
    pub(crate) buffer: Vec<Box<CxDrawItem>>,
    used: usize,
    bindings_used: usize,
    /// One past the last slot that may still hold a plain instance region.
    region_top: usize,
    instance_capacity_hint: usize,
    first_instance_spare: RecordingBuffer,
    recording_budget: RecordingBudget,
    inventory_credits: Vec<Arc<CpuReservation>>,
    child_inventory: Vec<DrawListId>,
    child_inventory_valid: bool,
}

impl std::ops::Index<usize> for CxDrawItems {
    type Output = CxDrawItem;
    fn index(&self, index: usize) -> &Self::Output {
        &self.buffer[index]
    }
}

impl std::ops::IndexMut<usize> for CxDrawItems {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.queue_recording_release(index);
        self.clean_leaf.set(false);
        self.instance_counters.set(None);
        self.child_inventory_valid = false;
        &mut self.buffer[index]
    }
}

impl CxDrawItems {
    /// Upload and binding mutations announce only their own spare storage.
    /// The worker service checks the resulting receipt after this borrow ends;
    /// no full-corpus scan follows an unrelated widget's upload.
    fn queue_recording_release(&mut self, index: usize) {
        let Some(id) = self.list_id else { return; };
        let Some(retired) = &self.retired_instances else { return; };
        let item = &mut self.buffer[index];
        if item.recording_release_owner == Some(id)
            || item.retained_instances.is_none()
            || !item.instances.as_ref().is_some_and(|v| v.is_empty() && v.capacity() != 0)
        { return; }
        let mut queue = retired.recording_releases.borrow_mut();
        if queue.len() == queue.capacity() { return; }
        queue.push_back((id, index));
        item.recording_release_owner = Some(id);
        retired.pending.store(true, Ordering::Release);
    }
    /// Replace a screen-derived immutable view without recording its parent.
    /// The producer still owns the complete CPU publication; backend storage
    /// follows its ordinary asynchronous replacement/retirement path.
    pub fn set_retained_publication(&mut self, index: usize, publication: &crate::retained_instances::RetainedInstances) -> bool {
        retire_region(&self.retired_instances, &mut self.buffer[index]);
        let item = &mut self[index];
        if item.retained_instances.as_ref().is_some_and(|p|p.id()==publication.id()) {return false;}
        item.reset_retained_content_receipt();
        item.retained_upload_range = publication.upload_since(item.retained_instance_id);
        item.retained_instances = Some(publication.clone());
        item.retained_gpu_evicted = false;
        item.instance_upload_pending = true;
        item.kind.draw_call_mut().unwrap().instance_dirty = true;
        true
    }

    /// Hide a retained stage without discarding its backing or real receipts.
    /// A cold/pending publication pauses copying until it can submit ink again.
    pub fn suspend_retained(&mut self, index: usize) -> bool {
        let item = &self.buffer[index];
        if item.retained_instances.is_none()
            || (item.retained_instance_count == 0 && !item.retained_prefetched) { return false; }
        let item = &mut self[index];
        let changed = item.retained_instance_count != 0;
        item.retained_instance_count = 0;
        item.retained_prefetched = false;
        changed
    }
    /// Presentation bindings do not change instance counts or upload ranges.
    /// Preserve those cached proofs unless the actual retained count changes.
    pub fn update_retained_presentation(
        &mut self,
        index: usize,
        count: usize,
        vars: &DrawVars,
        generation: u64,
    ) {
        let item = &mut self.buffer[index];
        if item.retained_instance_count != count {
            self.clean_leaf.set(false);
            self.instance_counters.set(None);
            item.retained_instance_count = count;
        }
        let call = item
            .kind
            .draw_call_mut()
            .expect("retained presentation requires a draw call");
        assert_eq!(Some(call.draw_shader_id), vars.draw_shader_id);
        #[cfg(not(target_arch = "wasm32"))]
        if call.storage_buffers != vars.storage_buffers {
            call.storage_buffers.clone_from(&vars.storage_buffers);
            call.mark_uniforms_dirty(generation);
        }
        if dyn_uniforms_differ(&call.dyn_uniforms, &vars.dyn_uniforms)
            || call.texture_slots != vars.texture_slots
            || call.uniform_buffer_slots != vars.uniform_buffer_slots
        {
            copy_dyn_uniforms(&mut call.dyn_uniforms, &vars.dyn_uniforms);
            call.texture_slots = vars.texture_slots.clone();
            call.uniform_buffer_slots = vars.uniform_buffer_slots.clone();
            call.mark_uniforms_dirty(generation);
        }
    }
    /// Reinterpret the same resident publication without inventing copy or
    /// consumption receipts. This changes no instance-count/upload predicate.
    pub fn stamp_retained_schema(&mut self, index: usize, schema: u64, prefetched: bool) {
        let item = &mut self.buffer[index];
        if item.retained_schema != schema {
            item.reset_retained_content_receipt();
        }
        item.retained_schema = schema;
        if prefetched && !item.retained_prefetched {
            self.clean_leaf.set(false);
            item.retained_prefetched = true;
        }
        if item
            .retained_instances
            .as_ref()
            .is_some_and(|p| p.id() == item.retained_instance_id)
        {
            item.resident_schema = schema;
        }
    }
    /// Exact leaf counts, cached until any mutable item access, recording, or
    /// buffer replacement. Parents return None and keep their ordered walk.
    pub fn leaf_instance_counters(&self) -> Option<DrawItemInstanceCounters> {
        if let Some(cached) = self.instance_counters.get() {
            return cached.ok();
        }
        let mut counts = DrawItemInstanceCounters::default();
        for item in &self.buffer[..self.used] {
            counts.recording_refused |= item.retained_instances.is_none()
                && item
                    .instances
                    .as_ref()
                    .is_some_and(RecordingBuffer::refused);
            if item.sub_list().is_some() {
                self.instance_counters.set(Some(Err(())));
                return None;
            }
            let Some(call) = item.draw_call() else {
                continue;
            };
            let slots = call.total_instance_slots;
            if slots == 0 {
                continue;
            }
            counts.upload_pending |= item.retained_upload_needed();
            let instances = item.retained_instances.as_ref().map_or_else(
                || item.instances.as_ref().map_or(0, |v| v.len() / slots),
                |_| item.retained_instance_count,
            );
            counts.calls += usize::from(instances != 0);
            counts.instances += instances;
            if (call.instance_dirty && !item.retained_upload_suspended())
                || (item.retained_gpu_evicted && !item.retained_zero_ink())
            {
                let floats = item.retained_instances.as_ref().map_or_else(
                    || item.instances.as_ref().map_or(0, |v| v.len()),
                    |_| item.retained_upload_range.len(),
                );
                counts.dirty_bytes += floats * 4;
                counts.dirty_instances += floats / slots;
            }
        }
        self.instance_counters.set(Some(Ok(counts)));
        Some(counts)
    }
    /// Read a retained recording's backend receipt while the parent has begun
    /// its next recording. Reusing this slot invalidates the old redraw id.
    pub fn item_at_redraw(&self, index: usize, redraw_id: u64) -> Option<&CxDrawItem> {
        self.buffer
            .get(index)
            .map(Box::as_ref)
            .filter(|item| item.redraw_id == redraw_id)
    }
    fn install_prepared_items(&mut self, count: usize, storage: &mut DrawListRecordingStorage) {
        assert!(self.buffer.capacity() >= count);
        while self.buffer.len() < count {
            let (allocation, mut instances) = storage.items.pop().unwrap();
            instances.bind_budget(&self.recording_budget);
            self.buffer.push(allocation.initialize(CxDrawItem {
                instance_upload_pending: false,
                shared: None,
                redraw_id: 0,
                kind: CxDrawKind::Empty,
                draw_item_id: self.buffer.len(),
                instances: Some(instances),
                instance_region: None,
                recording_metadata: storage.metadata.clone(),
                retained_instances: None,
                retained_instance_id: 0,
                retained_gpu_evicted: false,
                retained_prefetched: false,
                retained_progressive: false,
                recording_release_owner: None,
                retained_schema: 0,
                resident_schema: 0,
                consumed_instance_id: 0,
                consumed_schema: 0,
                consumed_serial: 0,
                consumed_uniforms_gen: 0,
                content_receipt: Cell::default(),
                #[cfg(not(target_arch = "wasm32"))]
                retained_bounds: Cell::default(),
                retained_instance_count: 0,
                retained_upload_range: 0..0,
                instance_ranges: Vec::new(),
                #[cfg(target_arch = "wasm32")]
                os: CxOsDrawCall::default(),
            }));
        }
    }
    /// Storage may be prepared by a worker before this list records its first
    /// draw. These helpers are for single-stream retained lists; the caller
    /// re-records immediately after swapping and owns retirement of the spare.
    pub fn prepared_metadata_bytes(&self) -> usize {
        self.inventory_credits
            .iter()
            .map(|c| c.bytes())
            .sum::<usize>()
            + self
                .buffer
                .iter()
                .filter_map(|i| i.recording_metadata.as_ref())
                .map(|c| c.bytes())
                .sum::<usize>()
    }
    pub fn recording_refused(&self) -> bool {
        if let Some(Ok(counts)) = self.instance_counters.get() {
            return counts.recording_refused;
        }
        self.buffer[..self.used].iter().any(|item| {
            item.retained_instances.is_none()
                && item
                    .instances
                    .as_ref()
                    .is_some_and(RecordingBuffer::refused)
        })
    }
    pub fn first_instance_buffer_capacity(&self) -> usize {
        self.buffer
            .first()
            .and_then(|item| item.instances.as_ref())
            .map_or(
                self.first_instance_spare.capacity(),
                RecordingBuffer::capacity,
            )
    }
    pub fn len(&self) -> usize {
        self.used
    }
    /// Dense child-only recording inventory. Transform walks are independent
    /// of painter order, including temporarily hidden retained children.
    pub fn child_inventory(&self) -> Option<&[DrawListId]> {
        self.child_inventory_valid.then_some(&self.child_inventory)
    }
    /// Pipeline options do not mutate instance data or child topology.
    pub fn set_depth_write(&mut self, index: usize, enabled: bool) {
        if let Some(call) = self.buffer[index].kind.draw_call_mut() {
            call.options.depth_write = enabled;
        }
    }
    /// The submitted instance ranges of an item (see
    /// `CxDrawItem::instance_ranges`); presentation only, never a
    /// recording or upload change. Returns whether they changed.
    pub fn set_instance_ranges(&mut self, index: usize, ranges: &[std::ops::Range<u32>]) -> bool {
        let item = &mut self.buffer[index];
        if item.instance_ranges.as_slice() == ranges {
            return false;
        }
        item.instance_ranges.clear();
        item.instance_ranges.extend_from_slice(ranges);
        true
    }
    /// Presentation-only dyn-uniform write through the raw item buffer.
    /// A matching shader with bitwise-identical stored slots leaves the call
    /// untouched. A real change issues a new uniform generation. Instance
    /// counters, clean-leaf, and child inventory stay valid.
    pub fn set_dyn_uniform(
        &mut self,
        index: usize,
        draw_shader_id: DrawShaderId,
        offset: usize,
        value: &[f32],
        uniform_gen: &mut u64,
    ) -> bool {
        let Some(call) = self.buffer[index].kind.draw_call_mut() else {
            return false;
        };
        if call.draw_shader_id != draw_shader_id {
            return false;
        }
        // A stale mapping (shader re-bound since the caller looked it up) must
        // not panic the UI thread; it is simply not applied.
        let Some(dest) = call.dyn_uniforms.get(offset..offset + value.len()) else {
            return false;
        };
        let unchanged = dest
            .iter()
            .zip(value.iter())
            .all(|(stored, new)| stored.to_bits() == new.to_bits());
        if unchanged {
            return false;
        }
        call.dyn_uniforms[offset..offset + value.len()].copy_from_slice(value);
        call.mark_uniforms_dirty(Cx::next_uniform_gen_from(uniform_gen));
        true
    }
    /// Record backend consumption without changing the recording's topology
    /// or instance upload state.
    pub fn record_consumption(&mut self, index: usize, serial: u64) {
        self.queue_recording_release(index);
        let item = &mut self.buffer[index];
        if item.retained_binding_ready() && !item.instance_upload_pending {
            item.consumed_instance_id = item.retained_instance_id;
            item.consumed_schema = item.resident_schema;
            item.consumed_serial = serial;
            item.consumed_uniforms_gen = item.kind.draw_call().map_or(0, |call| call.uniforms_gen);
        }
    }
    pub fn clear(&mut self) {
        self.clean_leaf.set(false);
        self.instance_counters.set(None);
        self.child_inventory.clear();
        self.child_inventory_valid = true;
        self.bindings_used = self.bindings_used.max(self.used);
        self.used = 0
    }
    /// Discard bindings from calls omitted by this recording. Keep their
    /// reusable instance/backend storage, but never keep a shared framebuffer
    /// or a CPU publication leased through a spare slot that the renderer no
    /// longer visits (the backend keys its buffer by publication id, so the
    /// same publication drawn here again uploads nothing).
    pub fn finish_recording(&mut self) {
        if self.used < self.bindings_used {
            for item in &mut self.buffer[self.used..self.bindings_used] {
                retire_region(&self.retired_instances, item);
                if let Some(call) = item.kind.draw_call_mut() {
                    call.texture_slots = Default::default();
                    call.uniform_buffer_slots = Default::default();
                    // A spare must not pin a geometry (`referenced_geometries`).
                    call.geometry_id = None;
                }
                item.shared = None;
                if let Some(old) = item.retained_instances.take() {
                    retire_publication(&self.retired_instances, old);
                }
            }
        }
        // Only newly discarded slots need cleanup on the next recording.
        self.bindings_used = self.used;
        self.region_top = self.region_top.min(self.used);
    }
    /// Binding changes backend residency/uniform stamps, never instance
    /// dirtiness or child topology. Upload/recording mutations use IndexMut.
    pub(crate) fn binding_mut(&mut self, index: usize) -> &mut CxDrawItem {
        self.queue_recording_release(index);
        &mut self.buffer[index]
    }
    pub(crate) fn set_instance_region(&mut self, index: usize, region: ItemRegion) {
        self.buffer[index].instance_region = Some(region);
        self.region_top = self.region_top.max(index + 1);
    }
    pub(crate) fn spare_region_slots(&mut self) -> &mut [Box<CxDrawItem>] {
        let top = self.region_top;
        self.region_top = top.min(self.used);
        &mut self.buffer[self.region_top..top]
    }
    pub fn push_item(&mut self, redraw_id: u64, kind: CxDrawKind) -> &mut CxDrawItem {
        let slots = kind.draw_call().map_or(0, |call| call.total_instance_slots);
        let item = self.push_slot(redraw_id, slots);
        item.kind = kind;
        item
    }

    // A child link must not pass a draw-call-sized enum through the stack.
    // Keep each existing call in its stable box so re-recording can update
    // its fields directly, without moving its uniform/resource payload twice.
    fn push_slot(&mut self, redraw_id: u64, slots: usize) -> &mut CxDrawItem {
        self.clean_leaf.set(false);
        self.instance_counters.set(None);
        // The returned mutable item may have its kind replaced by the caller.
        self.child_inventory_valid = false;
        let draw_item_id = self.used;
        if self.used >= self.buffer.len() {
            let capacity = slots.saturating_mul(self.instance_capacity_hint);
            let mut instances = if draw_item_id == 0 {
                std::mem::take(&mut self.first_instance_spare)
            } else {
                RecordingBuffer::new(self.recording_budget.clone())
            };
            instances.bind_budget(&self.recording_budget);
            instances.reserve(capacity);
            self.buffer.push(Box::new(CxDrawItem {
                draw_item_id,
                redraw_id,
                instances: Some(instances),
                instance_region: None,
                recording_metadata: None,
                retained_instances: None,
                retained_instance_id: 0,
                retained_gpu_evicted: false,
                retained_prefetched: false,
                retained_progressive: false,
                recording_release_owner: None,
                retained_schema: 0,
                resident_schema: 0,
                consumed_instance_id: 0,
                consumed_schema: 0,
                consumed_serial: 0,
                consumed_uniforms_gen: 0,
                content_receipt: Cell::default(),
                #[cfg(not(target_arch = "wasm32"))]
                retained_bounds: Cell::default(),
                retained_instance_count: 0,
                retained_upload_range: 0..0,
                instance_ranges: Vec::new(),
                instance_upload_pending: false,
                shared: None,
                #[cfg(target_arch = "wasm32")]
                os: CxOsDrawCall::default(),
                kind: CxDrawKind::Empty,
            }));
        } else {
            let draw_item = &mut self.buffer[draw_item_id];
            retire_region(&self.retired_instances, draw_item);
            draw_item.retained_gpu_evicted = false;
            draw_item.retained_prefetched = false;
            draw_item.retained_progressive = false;
            draw_item.instances.as_mut().unwrap().clear();
            draw_item
                .instances
                .as_mut()
                .unwrap()
                .bind_budget(&self.recording_budget);
            if draw_item.retained_instances.is_none() {
                draw_item.retained_instance_id = 0;
            }
            if let Some(old) = draw_item.retained_instances.take() {
                retire_publication(&self.retired_instances, old);
            }
            draw_item.retained_schema = 0;
            draw_item.consumed_serial = 0;
            draw_item.consumed_uniforms_gen = 0;
            draw_item.reset_retained_content_receipt();
            draw_item.instance_ranges.clear();
            // A reused slot never keeps a previous record's lease.
            draw_item.shared = None;
            draw_item.redraw_id = redraw_id;
        }
        self.used += 1;
        &mut self.buffer[draw_item_id]
    }
}

#[derive(Default)]
pub struct CxDrawList {
    recording_metadata: Option<Arc<CpuReservation>>,
    upload_collection: std::cell::RefCell<InstanceUploadCollection>,
    pub debug_id: LiveId,
    /// The innermost `gpu_owner` scope open when the list was made: the owner its draws carry to
    /// the HAL's ledger and profiler.
    pub owner: Option<&'static str>,
    pub debug_dump: bool,
    pub debug_dump_count: u32,
    /// Copy admission order, independent of painter order: pointer, visible,
    /// then background. Zero is the pointer owner's highest priority.
    pub upload_priority: u8,
    /// Squared distance from the owner's current bounds to the demand viewport.
    /// Owners with a custom projection update this with their demand census.
    pub gpu_eviction_distance: f64,
    pub reset_zbias: bool,
    /// This list's draws do not occlude input to native content below them.
    pub input_transparent: bool,
    /// The glyphs this list's instances draw (session font, glyph, request kind), as the text
    /// drawn into it looked them up; cleared when the list is recorded again. Under the HAL a
    /// glyph's curves or pixels live in the host's store: while this list is alive (painted
    /// again from its kept instances or not) its glyphs stay in use.
    pub glyph_uses: Vec<[u32; 3]>,

    /// Depth floor for this draw list and everything drawn under it, in
    /// `world.z` units. `0.0` — every ordinary list — costs one compare and
    /// changes nothing.
    ///
    /// A 2D pass has ONE depth buffer shared by every draw list in it, and a
    /// 2D vertex lands at `world.z = draw_depth + draw_call.zbias`. The
    /// `zbias` half is the paint-order counter the backend walk accumulates
    /// (`zbias_step`, 0.001), so "drawn later" only outranks "drawn earlier"
    /// by a thousandth — nothing at all against a widget that spends whole
    /// units of `draw_depth` to order its own ink. That is why an overlay,
    /// which by construction paints after the body, could still be rejected by
    /// the depth test and disappear behind it.
    ///
    /// A list with a floor raises the running counter to it on entry
    /// (`raise_zbias_to_floor`), so every draw call beneath it — including
    /// nested plain draw lists, which inherit the same counter — starts above
    /// the band the body was using. Set by `DrawList2d::begin_overlay_reuse / begin_popup_overlay`;
    /// see the constants there for the scheme and its headroom.
    pub overlay_z_lift: f32,

    pub codeflow_parent_id: Option<DrawListId>, // the id of the parent we nest in, codeflow wise

    pub redraw_id: u64,
    /// The list was recorded since it was allocated.
    pub recorded: bool,
    /// Set by `Cx::record_list_when_reached` until the next recording begins.
    pub(crate) record_when_reached: bool,
    /// Opt-in: a list recorded empty (its owner drew nothing) keeps that
    /// recording like one that drew, and is not recorded again until
    /// something asks. Off by default: a widget that drew nothing has no area
    /// a later `redraw()` could reach, and would never draw again (a cached
    /// HUD part sets it; its widgets always record an area).
    pub retain_empty: bool,
    /// Replaced on every recording, including repeated recordings in one redraw.
    pub recording_gen: u64,
    pub draw_pass_id: Option<DrawPassId>,

    pub draw_items: CxDrawItems,
    pub draw_item_reorder: Option<Vec<usize>>,
    draw_item_reorder_spare: Vec<usize>,

    /// For a draw list registered as a sub-list of the window Overlay: the
    /// position in which it was BEGUN this frame. Overlay slots are handed out
    /// first-come and kept for the life of the process, so without this the
    /// paint order of every glass surface is the order they were first
    /// created rather than the order they are drawn. `Overlay::end` turns
    /// these into `draw_item_reorder`.
    pub overlay_order: u64,
    /// The overlay tier it was begun in (0 content, 1 popup, 2 cursor);
    /// `Overlay::end` sorts by (tier, `overlay_order`).
    pub overlay_tier: u8,

    pub draw_list_uniforms: DrawListUniforms,
    /// Host-enforced scissor for this list and its descendants, in this list's logical
    /// coordinates before view_shift and view_transform. Retained across recordings.
    pub hard_clip: Option<Rect>,
    /// Replaced when this list is recorded or its uniform block is changed.
    pub uniforms_gen: u64,
    pub draw_list_has_clip: bool,

    /// Paint order for a RETAINED sub-list. `None` — every ordinary list —
    /// lets the backend walk hand each draw call its own step of the
    /// running paint-order counter, as always. `Some(steps)` makes the list
    /// one unit of that counter: every draw call in it resolves its zbias
    /// to the counter value at entry, the list's internal layering is
    /// authored by its owner in the instances' `draw_depth` (in units of
    /// `zbias_step`), and the counter advances by `steps` on exit.
    ///
    /// A list recorded once and re-attached on later frames cannot know
    /// how many calls precede it, so its baked depths must be relative to
    /// its entry; the map's tile lists bake the same layering the
    /// immediate path produced (one layer per stream, faces with their
    /// casing) and report the layers used. Every backend's `render_view`
    /// honours this in exactly one place — the sub-list branch, beside
    /// `reset_zbias` — by walking the child with a zero step and a copy of
    /// the counter.
    pub zbias_hold: Option<u32>,

    #[cfg(target_arch = "wasm32")]
    pub os: CxOsDrawList,
    /// The rect areas this list has recorded, kept across a re-record the
    /// way instance buffers are: a new record overwrites from the front and
    /// leaves the tail in place, so an area handed out last frame still
    /// reads while this frame is being drawn (the overlay reads mid-frame).
    /// `rect_area_count` is how many belong to the current record.
    pub rect_areas: Vec<CxRectArea>,
    pub rect_area_count: usize,
    pub find_appendable_draw_shader_check: Vec<u64>,
}

pub struct CxRectArea {
    pub rect: Rect,
    pub draw_clip: (Vec2d, Vec2d),
}

fn intersect_scissor(rect: [f32; 4], inherited: Option<[f32; 4]>) -> [f32; 4] {
    let Some(clip) = inherited else { return rect };
    let x = rect[0].max(clip[0]);
    let y = rect[1].max(clip[1]);
    let w = ((rect[0] + rect[2]).min(clip[0] + clip[2]) - x).max(0.0);
    let h = ((rect[1] + rect[3]).min(clip[1] + clip[3]) - y).max(0.0);
    [x, y, w, h]
}

pub(crate) fn draw_scissor(own: Option<[u32; 4]>, inherited: Option<[f32; 4]>) -> Option<[f32; 4]> {
    match own {
        Some(rect) => Some(intersect_scissor(rect.map(|v| v as f32), inherited)),
        None => inherited,
    }
}

impl CxDrawList {
    /// Whether the next draw that reaches this list must record it again.
    pub fn record_when_reached(&self) -> bool {
        self.record_when_reached
    }

    /// Map the host clip once at list entry. The inherited rectangle is already in pixels
    /// relative to the pass viewport (relative to each view's origin in a side-by-side pass).
    pub(crate) fn list_scissor(&self, inherited: Option<[f32; 4]>, (ox, oy, dpi): (f32, f32, f32), viewport: [f32; 2]) -> Option<[f32; 4]> {
        let Some(rect) = self.hard_clip else { return inherited };
        if !(rect.size.x > 0.0 && rect.size.y > 0.0) {
            return Some([0.0; 4]);
        }
        let uniforms = &self.draw_list_uniforms;
        let end = rect.pos + rect.size;
        let (mut left, mut top, mut right, mut bottom) = (viewport[0], viewport[1], 0f32, 0f32);
        for (x, y) in [(rect.pos.x, rect.pos.y), (end.x, rect.pos.y), (end.x, end.y), (rect.pos.x, end.y)] {
            let p = uniforms.view_transform.transform_vec4(vec4(
                x as f32 + uniforms.view_shift.x, y as f32 + uniforms.view_shift.y, 0.0, 1.0,
            ));
            let x = (p.x / p.w - ox) * dpi;
            let y = (p.y / p.w - oy) * dpi;
            if !(p.w > 0.0 && p.w.is_finite() && x.is_finite() && y.is_finite()) {
                return Some([0.0; 4]);
            }
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        }
        // A hardware scissor has integer edges. Round toward the inside of the host clip.
        let x = left.max(0.0).ceil();
        let y = top.max(0.0).ceil();
        let w = (right.min(viewport[0]).floor() - x).max(0.0);
        let h = (bottom.min(viewport[1]).floor() - y).max(0.0);
        Some(intersect_scissor([x, y, w, h], inherited))
    }

    #[inline]
    pub fn set_uniform_view_transform(&mut self, transform: &Mat4f, uniforms_gen: u64) {
        debug_assert_ne!(uniforms_gen, 0);
        self.draw_list_uniforms.view_transform = *transform;
        self.uniforms_gen = uniforms_gen;
    }

    /// Raise a backend walk's running paint-order depth counter to this
    /// sub-list's floor, on the way into it. See [`CxDrawList::overlay_z_lift`].
    ///
    /// It raises and never lowers, so the counter stays monotone across the
    /// whole pass: two overlays sharing a floor still order by draw position,
    /// and a nested overlay's higher floor is not undone by a sibling drawn
    /// after it. Every backend's `render_view` calls this at exactly one
    /// place — the sub-list branch, beside the `reset_zbias` check — and for
    /// an ordinary list (`overlay_z_lift == 0.0`) it is one compare that
    /// changes nothing.
    #[inline]
    pub fn raise_zbias_to_floor(&self, zbias: &mut f32) {
        if *zbias < self.overlay_z_lift {
            *zbias = self.overlay_z_lift;
        }
    }

    fn append_trace_enabled() -> bool {
        crate::makepad_error_log::trace_enabled("draw.append")
    }

    /// `MAKEPAD_TRACE=draw.append`: why draws did not batch. Tallied by
    /// reason and shader (the message up to its `at_draw_item`/`items`
    /// detail) and printed every two seconds, most frequent first.
    fn append_trace_log(message: impl FnOnce() -> String) {
        use std::collections::HashMap;
        use std::sync::Mutex;
        static TALLY: Mutex<Option<(std::time::Instant, HashMap<String, u64>)>> = Mutex::new(None);
        if !Self::append_trace_enabled() {
            return;
        }
        let message = message();
        let key = message.split(" at_draw_item").next().unwrap_or(&message);
        let key = key.split(" items_before").next().unwrap_or(key).to_string();
        let Ok(mut guard) = TALLY.lock() else { return };
        let (since, rows) = guard.get_or_insert_with(|| (std::time::Instant::now(), HashMap::new()));
        *rows.entry(key).or_default() += 1;
        if since.elapsed().as_secs_f64() >= 2.0 {
            let mut sorted: Vec<_> = rows.drain().collect();
            sorted.sort_by(|a, b| b.1.cmp(&a.1));
            let lines: Vec<String> = sorted.iter().take(12).map(|(k, n)| format!("  {n:>7} {k}")).collect();
            log!("append_trace (2 s):\n{}", lines.join("\n"));
            *since = std::time::Instant::now();
        }
    }

    #[inline]
    fn group_base(group: u64) -> u64 {
        group >> 8
    }

    #[inline]
    fn group_lane(group: u64) -> u8 {
        (group & 0xff) as u8
    }

    #[inline]
    fn can_cross_group_barrier(
        target_group: u64,
        target_draw_call_group: u64,
        barrier_group: u64,
        barrier_draw_call_group: u64,
    ) -> bool {
        let target_base = Self::group_base(target_group);
        let barrier_base = Self::group_base(barrier_group);
        if target_base != barrier_base {
            return false;
        }
        let target_lane = Self::group_lane(target_group);
        let barrier_lane = Self::group_lane(barrier_group);
        // Only background lane draws may cross content lane barriers.
        // Letting content lane cross background barriers can reorder text under
        // newly-created background drawcalls when background batching splits.
        if target_lane == 0 && barrier_lane == 1 {
            return true;
        }
        // Explicit non-default draw_call_group layers (seeded via new_draw_call)
        // may cross other background-lane groups to find their own anchor call.
        // This preserves explicit layer lock-in without re-enabling broad
        // background/content reordering.
        target_lane == 0
            && barrier_lane == 0
            && target_draw_call_group != 0
            && target_draw_call_group != barrier_draw_call_group
    }

    /// `depth_target` is `Some` only while the exploded z-layer view is up:
    /// batches must then stay depth-homogeneous, because the whole call shares
    /// one z. `None` — the ordinary case — leaves batching exactly as it was.
    pub fn find_appendable_drawcall(
        &mut self,
        sh: &CxDrawShader,
        draw_vars: &DrawVars,
        depth_target: Option<f32>,
        pick_target: Option<u32>,
    ) -> Option<usize> {
        // find our drawcall to append to the current layer
        if draw_vars.draw_shader_id.is_none() {
            return None;
        }
        let draw_shader_check = draw_vars
            .draw_shader_id
            .as_ref()
            .unwrap()
            .false_compare_check();
        let target_group = draw_vars.append_group_id;
        let target_draw_call_group = draw_vars.options.draw_call_group.0;

        // Walk backward in draw order and stop at hard barriers.
        // Only sibling parent lanes (background <-> content) may be crossed.
        for i in (0..self.draw_items.len()).rev() {
            let draw_item = &mut self.draw_items[i];
            let Some(draw_call) = &draw_item.draw_call() else {
                break;
            };
            let can_cross = Self::can_cross_group_barrier(
                target_group,
                target_draw_call_group,
                draw_call.append_group_id,
                draw_call.options.draw_call_group.0,
            );

            // Exploded view: a call carries ONE z, so it may only hold
            // instances from one nesting level. A depth mismatch is treated
            // like any other uniform difference.
            if let Some(depth) = depth_target {
                if draw_call.turtle_depth != depth {
                    if can_cross {
                        continue;
                    }
                    break;
                }
            }
            // Pick ids on: a call names one draw (`Cx::set_pick_id`).
            if let Some(pick) = pick_target {
                if draw_call.pick_id != pick {
                    if can_cross {
                        continue;
                    }
                    break;
                }
            }

            if self.find_appendable_draw_shader_check[i] == draw_shader_check {
                // TODO! figure out why this can happen
                if draw_call.draw_shader_id != draw_vars.draw_shader_id.unwrap() {
                    Self::append_trace_log(|| {
                        format!(
                            "append_miss shader_mismatch call_shader={} vars_shader={}",
                            draw_call.draw_shader_id.index,
                            draw_vars.draw_shader_id.unwrap().index
                        )
                    });
                } else if draw_call.append_group_id == target_group {
                    #[cfg(not(target_arch = "wasm32"))]
                    if draw_call.storage_buffers != draw_vars.storage_buffers {
                        if can_cross { continue; } else { break; }
                    }
                    // lets compare uniforms and textures..
                    if !sh.mapping.flags.draw_call_nocompare {
                        if draw_call.geometry_id != draw_vars.geometry_id {
                            Self::append_trace_log(|| {
                                format!(
                                    "append_miss geom_mismatch shader={} at_draw_item={}",
                                    draw_call.draw_shader_id.index, i
                                )
                            });
                            if can_cross {
                                continue;
                            }
                            break;
                        }
                        let mut diff = false;
                        for i in 0..sh.mapping.dyn_uniforms.total_slots {
                            let lane = |u: &[f32]| u.get(i).copied().unwrap_or(0.0);
                            if lane(&draw_call.dyn_uniforms) != lane(&draw_vars.dyn_uniforms) {
                                diff = true;
                                break;
                            }
                        }
                        if diff {
                            Self::append_trace_log(|| {
                                format!(
                                    "append_barrier uniform_diff shader={} at_draw_item={}",
                                    draw_call.draw_shader_id.index, i
                                )
                            });
                            if can_cross {
                                continue;
                            }
                            break;
                        }

                        for i in 0..sh.mapping.textures.len() {
                            if texture_slots_neq(
                                &draw_call.texture_slots[i],
                                &draw_vars.texture_slots[i],
                            ) {
                                diff = true;
                                break;
                            }
                        }
                        if diff {
                            Self::append_trace_log(|| {
                                format!(
                                    "append_barrier texture_diff shader={} at_draw_item={}",
                                    draw_call.draw_shader_id.index, i
                                )
                            });
                            if can_cross {
                                continue;
                            }
                            break;
                        }

                        for i in 0..sh.mapping.uniform_buffers.len() {
                            fn neq(a: &Option<UniformBuffer>, b: &Option<UniformBuffer>) -> bool {
                                if let Some(a) = a {
                                    if let Some(b) = b {
                                        return a.uniform_buffer_id() != b.uniform_buffer_id();
                                    }
                                    return true;
                                }
                                b.is_some()
                            }
                            if neq(
                                &draw_call.uniform_buffer_slots[i],
                                &draw_vars.uniform_buffer_slots[i],
                            ) {
                                diff = true;
                                break;
                            }
                        }
                        if diff {
                            Self::append_trace_log(|| {
                                format!(
                                    "append_barrier uniform_buffer_diff shader={} at_draw_item={}",
                                    draw_call.draw_shader_id.index, i
                                )
                            });
                            if can_cross {
                                continue;
                            }
                            break;
                        }
                    }
                    if !draw_call.options._appendable_drawcall(&draw_vars.options) {
                        Self::append_trace_log(|| {
                            format!(
                                "append_barrier options_diff shader={} at_draw_item={}",
                                draw_call.draw_shader_id.index, i
                            )
                        });
                        if can_cross {
                            continue;
                        }
                        break;
                    }
                    Self::append_trace_log(|| {
                        format!(
                            "append_hit shader={} draw_item={} group={} draw_call_group={}",
                            draw_call.draw_shader_id.index,
                            i,
                            draw_call.append_group_id,
                            draw_call.options.draw_call_group.0
                        )
                    });
                    return Some(i);
                }
            }

            if !can_cross {
                Self::append_trace_log(|| {
                    format!(
                    "append_barrier group target={} target_draw_call_group={} barrier={} barrier_draw_call_group={} at_draw_item={}",
                    target_group,
                    target_draw_call_group,
                    draw_call.append_group_id,
                    draw_call.options.draw_call_group.0,
                    i
                )
                });
                break;
            }
        }
        None
    }

    pub fn append_draw_call(
        &mut self,
        redraw_id: u64,
        sh: &CxDrawShader,
        draw_vars: &DrawVars,
        turtle_depth: f32,
        uniforms_gen: u64,
    ) -> &mut CxDrawItem {
        Self::append_trace_log(|| {
            format!(
                "append_new shader={} group={} draw_call_group={} items_before={}",
                draw_vars
                    .draw_shader_id
                    .map(|v| v.index)
                    .unwrap_or(usize::MAX),
                draw_vars.append_group_id,
                draw_vars.options.draw_call_group.0,
                self.draw_items.len()
            )
        });
        if let Some(ds) = &draw_vars.draw_shader_id {
            self.find_appendable_draw_shader_check
                .push(ds.false_compare_check());
        } else {
            self.find_appendable_draw_shader_check.push(0);
        }
        let item = self
            .draw_items
            .push_slot(redraw_id, sh.mapping.instances.total_slots);
        if let Some(call) = item.kind.draw_call_mut() {
            call.update_from(&sh.mapping, draw_vars, turtle_depth, uniforms_gen);
        } else {
            item.kind = CxDrawKind::DrawCall(CxDrawCall::new(
                &sh.mapping,
                draw_vars,
                turtle_depth,
                uniforms_gen,
            ));
        }
        item
    }

    pub fn draw_item_order_len(&self) -> usize {
        self.draw_item_reorder
            .as_ref()
            .map(|reorder| reorder.len())
            .unwrap_or_else(|| self.draw_items.len())
    }

    pub fn draw_item_id_at_order_index(&self, order_index: usize) -> Option<usize> {
        let draw_item_id = if let Some(reorder) = self.draw_item_reorder.as_ref() {
            *reorder.get(order_index)?
        } else if order_index < self.draw_items.len() {
            order_index
        } else {
            return None;
        };
        (draw_item_id < self.draw_items.len()).then_some(draw_item_id)
    }

    pub fn clear_draw_items(&mut self, redraw_id: u64, recording_gen: u64, uniforms_gen: u64) {
        self.record_when_reached = false;
        debug_assert_ne!(recording_gen, 0);
        debug_assert_ne!(uniforms_gen, 0);
        self.redraw_id = redraw_id;
        self.recorded = true;
        self.recording_gen = recording_gen;
        self.uniforms_gen = uniforms_gen;
        self.draw_items.clear();
        if let Some(mut order) = self.draw_item_reorder.take() {
            order.clear();
            self.draw_item_reorder_spare = order;
        }
        self.rect_area_count = 0;
        self.find_appendable_draw_shader_check.clear();
        self.glyph_uses.clear();
    }

    /// Record a rect area for the current record and return its id: the
    /// slot from the previous record is overwritten, or a new one is added.
    pub fn push_rect_area(&mut self, area: CxRectArea) -> usize {
        let rect_id = self.rect_area_count;
        if rect_id < self.rect_areas.len() {
            self.rect_areas[rect_id] = area;
        } else {
            self.rect_areas.push(area);
        }
        self.rect_area_count = rect_id + 1;
        rect_id
    }

    pub fn append_native_layer(&mut self, redraw_id: u64, id: crate::native_layer::NativeLayerId, rect: Rect, style: crate::native_layer::NativeLayerStyle) {
        let extent = f32::MAX as f64;
        self.draw_items.push_item(redraw_id, CxDrawKind::NativeLayer {
            id,
            rect,
            clip: (dvec2(-extent, -extent), dvec2(extent, extent)),
            style,
        });
        self.find_appendable_draw_shader_check.push(0);
    }

    pub fn append_sub_list(&mut self, redraw_id: u64, sub_list_id: DrawListId) {
        // see if we need to add a new one
        let children_only = self.draw_items.child_inventory_valid;
        self.draw_items.push_slot(redraw_id, 0).kind = CxDrawKind::SubList(sub_list_id);
        if children_only {
            self.draw_items.child_inventory.push(sub_list_id);
            self.draw_items.child_inventory_valid = true;
        }
        self.find_appendable_draw_shader_check.push(0);
    }

    pub fn store_sub_list_last(&mut self, redraw_id: u64, sub_list_id: DrawListId) {
        // use an empty slot if we have them to insert our subview
        let len = self.draw_items.len();
        for i in 0..len {
            let item = &mut self.draw_items[i];
            if let Some(id) = item.kind.sub_list() {
                if id == sub_list_id {
                    item.kind = CxDrawKind::Empty;
                    break;
                }
            }
        }
        if len > 0 {
            let item = &mut self.draw_items[len - 1];
            if item.kind.is_empty() {
                item.redraw_id = redraw_id;
                item.kind = CxDrawKind::SubList(sub_list_id);
                return;
            }
            if let CxDrawKind::SubList(id) = item.kind {
                if id == sub_list_id {
                    item.redraw_id = redraw_id;
                    return;
                }
            }
        }
        self.append_sub_list(redraw_id, sub_list_id);
    }

    pub fn store_sub_list(&mut self, redraw_id: u64, sub_list_id: DrawListId) {
        // use an empty slot if we have them to insert our subview
        for i in 0..self.draw_items.len() {
            let item = &mut self.draw_items[i];
            if let Some(id) = item.kind.sub_list() {
                if id == sub_list_id {
                    return;
                }
            }
        }
        for i in 0..self.draw_items.len() {
            let item = &mut self.draw_items[i];
            if item.kind.is_empty() {
                item.redraw_id = redraw_id;
                item.kind = CxDrawKind::SubList(sub_list_id);
                return;
            }
        }
        self.append_sub_list(redraw_id, sub_list_id);
    }

    pub fn clear_sub_list(&mut self, sub_list_id: DrawListId) {
        // set our subview to empty
        for i in 0..self.draw_items.len() {
            let item = &mut self.draw_items[i];
            if let Some(check_id) = item.kind.sub_list() {
                if check_id == sub_list_id {
                    item.kind = CxDrawKind::Empty;
                }
            }
        }
    }
    /*
    pub fn get_local_scroll(&self) -> Vec2f {
        let xs = if self.no_v_scroll {0.} else {self.snapped_scroll.x};
        let ys = if self.no_h_scroll {0.} else {self.snapped_scroll.y};
        Vec2f {x: xs, y: ys}
    }*/
    /*
    pub fn uniform_view_transform(&mut self, v: &Mat4f) {
        //dump in uniforms
        self.draw_list_uniforms.view_transform = *v;
    }

    pub fn get_view_transform(&self) -> Mat4f {
        self.draw_list_uniforms.view_transform
    }*/
}

impl Cx {
    /// Every draw list reachable from `pass_id`'s main list through SubList
    /// items — the lists that are actually on screen this frame. Retained
    /// lists a container has stopped referencing (a Dock's hidden pages, a
    /// closed StackNavigation view) keep their items but are not here.
    pub fn attached_draw_lists(
        &self,
        pass_id: DrawPassId,
    ) -> std::collections::HashSet<DrawListId> {
        self.attached_draw_lists_from(self.passes[pass_id].main_draw_list_id)
    }

    /// Same walk from any set of roots. A list links into its parent only
    /// when it ENDS, so mid-draw (an overlay drawing while its ancestors
    /// are still open) the pass root does not yet reach the open chain —
    /// seed the walk with the open lists too (`Cx2d::open_draw_lists`).
    pub fn attached_draw_lists_from(
        &self,
        roots: impl IntoIterator<Item = DrawListId>,
    ) -> std::collections::HashSet<DrawListId> {
        let mut out = std::collections::HashSet::new();
        let mut stack: Vec<DrawListId> = roots.into_iter().collect();
        while let Some(list_id) = stack.pop() {
            if self.draw_lists.is_id_freed(list_id) || !out.insert(list_id) {
                continue;
            }
            let draw_list = &self.draw_lists[list_id];
            for order_index in 0..draw_list.draw_item_order_len() {
                let Some(item_id) = draw_list.draw_item_id_at_order_index(order_index) else {
                    continue;
                };
                if let CxDrawKind::SubList(sub) = &draw_list.draw_items[item_id].kind {
                    stack.push(*sub);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::CxTexturePool;

    #[test]
    fn texture_slot_batching_comparison_is_symmetric() {
        let mut textures = CxTexturePool::default();
        let none: Option<Texture> = None;
        let texture_t = Some(textures.alloc(TextureFormat::Unknown));
        let texture_u = Some(textures.alloc(TextureFormat::Unknown));
        let merges =
            |existing: &Option<Texture>, new: &Option<Texture>| !texture_slots_neq(existing, new);

        assert!(merges(&none, &none));
        assert!(merges(&texture_t, &texture_t));
        assert!(!merges(&none, &texture_t));
        assert!(!merges(&texture_t, &none));
        assert!(!merges(&texture_t, &texture_u));
    }
}

#[cfg(test)]
mod retained_sub_list_tests {
    use super::*;

    /// A pressure eviction detaches an item's GPU backing; the list's cached
    /// "nothing to upload here" proofs (`clean_leaf`, the exact counters) must
    /// fall with it, or the collector skips the leaf and the item is never
    /// uploaded again until the list happens to re-record (a hole that only a
    /// re-record could end — the Source Library wall, 2026-09-11).
    #[test]
    fn a_pressure_eviction_drops_the_leafs_clean_proofs() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let retained =
            crate::retained_instances::RetainedInstances::new(4, vec![1.0; 64].into()).unwrap();
        let item = cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::Empty);
        item.retained_instances = Some(retained);
        item.retained_instance_count = 16;
        let items = &cx.draw_lists[list.id()].draw_items;
        items.clean_leaf.set(true);
        items.instance_counters.set(Some(Ok(DrawItemInstanceCounters {
            calls: 1, instances: 16, dirty_instances: 0, dirty_bytes: 0,
            upload_pending: false, recording_refused: false,
        })));
        cx.draw_lists.evict_retained_item(list.id(), 0);
        let items = &cx.draw_lists[list.id()].draw_items;
        assert!(!items.clean_leaf.get(), "an evicted item is collectable again");
        assert!(items.instance_counters.get().is_none(), "the exact counters no longer prove anything");
        assert!(items[0].retained_gpu_evicted && items[0].instance_upload_pending);
        assert!(items[0].retained_upload_needed());
    }

    /// Re-recording a slot with the publication its producer still holds
    /// queues nothing for retirement. Only the last lease of a superseded
    /// publication, or of one left in a spare slot, is queued (every
    /// re-recorded lease was, which pinned superseded ones behind them).
    #[test]
    fn re_recorded_publications_queue_only_their_last_lease() {
        use crate::retained_instances::RetainedInstances;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let kept = RetainedInstances::new(4, vec![1.0; 16].into()).unwrap();
        for _ in 0..8 {
            let items = &mut cx.draw_lists[list.id()].draw_items;
            items.clear();
            items.push_item(1, CxDrawKind::Empty).retained_instances = Some(kept.clone());
            items.push_item(1, CxDrawKind::Empty).retained_instances =
                Some(RetainedInstances::new(4, vec![2.0; 16].into()).unwrap());
            items.finish_recording();
        }
        let queued = |cx: &Cx| cx.draw_lists.3.values.borrow().iter().map(|p| p.data()[0]).collect::<Vec<_>>();
        assert_eq!(queued(&cx), vec![2.0; 7], "seven superseded publications, never the kept one");
        assert_eq!(kept.readers(), 2, "the producer and the slot");
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.clear();
        items.push_item(1, CxDrawKind::Empty).retained_instances = Some(kept.clone());
        items.finish_recording();
        assert!(cx.draw_lists[list.id()].draw_items.buffer[1].retained_instances.is_none());
        assert_eq!(queued(&cx), vec![2.0; 8], "the spare slot's publication is queued too");
        assert_eq!(kept.readers(), 2);
    }

    /// The retained-sub-list contract: a parent list may keep naming a child
    /// list that its owner dropped (a map tile evicted at event time, a hidden
    /// page). The dropped id stays dead — before AND after the pool hands its
    /// slot to a new list, whose id differs by generation — and every tree
    /// walk skips it rather than landing on whatever list now holds the slot.
    #[test]
    fn a_dropped_sub_list_stays_dead_across_slot_reuse() {
        let accounting = RecordingBudget::new(32);
        let refused = DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
        assert!(
            refused.refused(),
            "admission precedes recording-package allocation"
        );
        assert_eq!(accounting.bytes(), 0);
        accounting.configure(1024 * 1024);
        let prepared = DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
        assert!(!prepared.refused());
        assert!(
            accounting.bytes() > 2 * 256 * 4,
            "metadata and float capacities share the credit account"
        );
        drop(prepared);
        assert_eq!(accounting.bytes(), 0);
        {
            let mut warm = Cx::new(Box::new(|_, _| {}));
            warm.draw_lists.1.recordings = accounting.clone();
            let mut storage =
                DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
            let first = DrawList::new_detached_prepared(&mut warm, &mut storage).unwrap();
            let id = first.id();
            drop(first);
            drop(storage);
            let charged = accounting.bytes();
            accounting.configure(charged);
            let mut refused =
                DrawListRecordingStorage::with_instance_capacity_in(2, 256, &accounting);
            assert!(refused.refused());
            let reused = DrawList::new_detached_prepared(&mut warm, &mut refused)
                .expect("capacity refusal still permits already-charged warm recording slots");
            assert_eq!(reused.id().index(), id.index());
            assert_ne!(reused.id().generation(), id.generation());
            assert_eq!(
                accounting.bytes(),
                charged,
                "warm reuse requires no replacement package"
            );
        }
        assert_eq!(accounting.bytes(), 0);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let parent = DrawList::new(&mut cx);
        let child = DrawList::new(&mut cx);
        let child_id = child.id();
        cx.draw_lists[parent.id()].draw_items.clear();
        cx.draw_lists[parent.id()].append_sub_list(1, child_id);
        assert_eq!(
            cx.draw_lists[parent.id()].draw_items.child_inventory(),
            Some([child_id].as_slice())
        );
        cx.draw_lists[parent.id()]
            .draw_items
            .record_consumption(0, 1);
        assert_eq!(
            cx.draw_lists[parent.id()].draw_items.child_inventory(),
            Some([child_id].as_slice()),
            "backend consumption must preserve the retained child inventory"
        );
        assert!(!cx.draw_lists.is_id_freed(child_id));
        assert!(cx
            .attached_draw_lists_from([parent.id()])
            .contains(&child_id));

        drop(child);
        assert!(cx.draw_lists.is_id_freed(child_id));
        assert!(
            cx.draw_lists.checked_index(child_id).is_some(),
            "slot kept until reuse"
        );
        assert!(!cx
            .attached_draw_lists_from([parent.id()])
            .contains(&child_id));

        let reused = DrawList::new(&mut cx);
        assert_eq!(
            reused.id().index(),
            child_id.index(),
            "the freed slot is reused"
        );
        assert_ne!(reused.id().generation(), child_id.generation());
        assert!(cx.draw_lists.is_id_freed(child_id));
        assert!(cx.draw_lists.checked_index(child_id).is_none());
        assert!(!cx.draw_lists.is_id_freed(reused.id()));
        let attached = cx.attached_draw_lists_from([parent.id()]);
        assert!(attached.contains(&parent.id()));
        assert!(!attached.contains(&child_id));
        assert!(
            !attached.contains(&reused.id()),
            "the stale entry must not reach the new list"
        );
        let retained =
            crate::retained_instances::RetainedInstances::new(4, vec![1.0; 4096].into()).unwrap();
        let weak = retained.downgrade();
        cx.draw_lists[reused.id()]
            .draw_items
            .push_item(1, CxDrawKind::Empty)
            .retained_instances = Some(retained);
        // Two multi-slot hosts can disappear on each atlas frame. Retirement
        // drains this backlog in bounded per-frame slices.
        for _ in 1..8192 {
            cx.draw_lists[reused.id()]
                .draw_items
                .push_item(1, CxDrawKind::Empty);
        }
        let retired_id = reused.id();
        let backend =
            crate::retained_instances::RetainedInstances::new(4, vec![2.0; 4096].into()).unwrap();
        let backend_weak = backend.downgrade();
        let mut backend_slots = std::collections::HashMap::from([((retired_id, 0), backend)]);
        drop(reused);
        let pool = cx.task_pool();
        // How many frames this takes is not checked: a frame's slice is cut at
        // 200 us of work and waits on the pool's workers, so the count follows
        // the machine's speed and load. The bound only catches a backlog that
        // never drains (every working frame retires at least one item).
        for frame in 0..16_384 {
            let pending = cx
                .draw_lists
                .retire_free_items_with_ids(&pool, frame, |id, item, _| {
                    backend_slots.remove(&(id, item))
                });
            if !pending {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            weak.live_bytes(),
            0,
            "free slots release independent CPU recordings through retirement"
        );
        assert!(
            !cx.draw_lists.has_pending_instance_retirements(),
            "the retirement backlog must drain: workers={} allocations={} freed={} pool={}",
            cx.draw_lists.1.retirements.load(Ordering::Acquire),
            cx.draw_lists.1.allocations.has_pending_retirements(), cx.draw_lists.0.has_pending_retirements(), pool.summary()
        );
        assert!(
            backend_slots.is_empty(),
            "the exact freed backend item is detached"
        );
        assert_eq!(
            backend_weak.live_bytes(),
            0,
            "backend copies retire with their CPU recordings"
        );
        assert!(
            !cx.draw_lists.is_id_freed(parent.id()),
            "live demand is never retired"
        );
        let mut restored_storage = DrawListRecordingStorage::with_instance_capacity_in(
            1,
            1024,
            &cx.draw_lists.1.recordings,
        );
        let restored = DrawList::new_detached_prepared(&mut cx, &mut restored_storage).unwrap();
        assert_eq!(restored.id().index(), retired_id.index());
        assert!(
            cx.draw_lists[restored.id()]
                .draw_items
                .first_instance_buffer_capacity()
                >= 1024,
            "warm metadata must adopt worker-prepared instance capacity after retirement"
        );
        let old_publication =
            crate::retained_instances::RetainedInstances::new(4, vec![3.0; 4096].into()).unwrap();
        let old_weak = old_publication.downgrade();
        cx.draw_lists[restored.id()].draw_items.clear();
        cx.draw_lists[restored.id()]
            .draw_items
            .push_item(1, CxDrawKind::Empty)
            .retained_instances = Some(old_publication);
        cx.draw_lists[restored.id()].draw_items.clear();
        cx.draw_lists[restored.id()]
            .draw_items
            .push_item(2, CxDrawKind::Empty);
        assert_ne!(
            old_weak.live_bytes(),
            0,
            "re-recording must hand off the last old publication before disposing it"
        );
        for frame in 100..200 {
            if !cx.draw_lists.retire_free_items(&pool, frame, |_| ()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            old_weak.live_bytes(),
            0,
            "old live-list publications also retire on worker service"
        );
    }
}

#[cfg(test)]
mod uniform_generation_tests {
    use super::*;
    use std::sync::Arc;

    fn test_draw_call(uniforms_gen: u64) -> CxDrawCall {
        CxDrawCall {
            draw_shader_id: DrawShaderId { index: 0 },
            options: CxDrawShaderOptions::default(),
            append_group_id: 0,
            total_instance_slots: 0,
            draw_call_uniforms: DrawCallUniforms::default(),
            geometry_id: None,
            dyn_uniforms: vec![0.0; 4],
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: Vec::new(),
            texture_slots: Default::default(),
            uniform_buffer_slots: Default::default(),
            instance_dirty: true,
            uniforms_dirty: true,
            uniforms_gen,
            turtle_depth: 0.0,
            pick_id: 0,
        }
    }

    #[test]
    fn inactive_retained_slots_preserve_real_upload_receipts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let publication = crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0,2.0,3.0])).unwrap();
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.push_item(1, CxDrawKind::DrawCall(test_draw_call(1)));
        let item = &mut items[0];
        item.retained_instances = Some(publication.clone());
        item.retained_instance_id = publication.id();
        item.retained_instance_count = 1;
        item.retained_schema = 7;
        item.resident_schema = 7;
        item.consumed_instance_id = publication.id();
        item.consumed_schema = 7;
        item.consumed_serial = 12;
        item.instance_upload_pending = false;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        assert!(items.suspend_retained(0));
        assert!(!items[0].retained_gpu_evicted);
        assert_eq!(items[0].retained_instance_id, publication.id());
        assert_eq!(items[0].consumed_serial,12);
        assert!(!items[0].retained_upload_needed());
        items[0].retained_instance_count = 1;
        assert!(!items[0].retained_upload_needed(), "returning to a resident stage needs no copy");
        assert!(items[0].retained_consumption_complete(12));
        items[0].retained_gpu_evicted = true;
        items[0].instance_upload_pending = true;
        items.suspend_retained(0);
        assert!(!items[0].retained_upload_needed(), "cold hidden content pauses admission");
        items[0].retained_instance_count = 1;
        assert!(items[0].retained_upload_needed(), "pressure-evicted visible content must retry");
        assert!(!items[0].retained_consumption_complete(12), "never forge a resident receipt");
    }

    #[test]
    fn uploaded_retained_scratch_retires_without_losing_residency() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.draw_lists.1.recordings.configure(1 << 20);
        let list = DrawList::new(&mut cx);
        let publication = crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0])).unwrap();
        let mut call = test_draw_call(1);
        call.total_instance_slots = 3;
        let item = cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::DrawCall(call));
        item.instances.as_mut().unwrap().reserve(16 << 10);
        item.retained_instances = Some(publication.clone());
        item.retained_instance_count = 1;
        // A partial copy does not release its staging storage.
        item.instance_upload_pending = true;
        let bytes = cx.draw_lists.1.recordings.bytes();
        let pool = cx.task_pool();
        cx.draw_lists.1.copied(12, 12, std::time::Duration::ZERO);
        for frame in 0..20 {
            cx.draw_lists.retire_free_items(&pool, frame, |_| ());
            cx.draw_lists.join_retirement_workers::<()>();
        }
        assert_eq!(cx.draw_lists.1.recordings.bytes(), bytes);
        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        item.instance_upload_pending = false;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        item.retained_instance_id = publication.id();
        cx.draw_lists[list.id()].draw_items.record_consumption(0, 12);
        cx.draw_lists.1.copied(12, 12, std::time::Duration::ZERO);
        // Each frame that leaves work pending gave it to workers: join them, then the next frame.
        // (Bounded frames of sleep lost to a loaded box: the disposal job had not run yet.)
        let mut frame = 20;
        while cx.draw_lists.retire_free_items(&pool, frame, |_| ()) {
            cx.draw_lists.join_retirement_workers::<()>();
            frame += 1;
        }
        assert!(!cx.draw_lists.has_pending_instance_retirements());
        assert_eq!(cx.draw_lists.1.recordings.bytes(), 0, "storage actually freed, not just uncharged");
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert_eq!(item.instances.as_ref().unwrap().capacity(), 0);
        assert!(item.retained_consumption_complete(12));
        assert_eq!(item.retained_instances.as_ref().unwrap().data(), publication.data());
        cx.draw_lists.evict_retained_item(list.id(), 0);
        assert!(cx.draw_lists[list.id()].draw_items[0].retained_upload_needed());
        assert_eq!(cx.draw_lists[list.id()].draw_items[0].retained_instances.as_ref().unwrap().data(), publication.data());
    }

    #[test]
    fn retained_binding_waits_for_matching_bytes_and_backend_consumption() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let mut call = test_draw_call(1);
        call.total_instance_slots = 3;
        let resource =
            crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0]))
                .unwrap();
        let item = cx.draw_lists[list.id()]
            .draw_items
            .push_item(1, CxDrawKind::DrawCall(call));
        item.retained_instances = Some(resource.clone());
        item.retained_schema = 7;
        item.retained_instance_count = 1;
        assert!(item.blocks_present(0), "ordinary surface must wait for its first backing");
        item.retained_progressive = true;
        assert!(!item.blocks_present(0), "optional detail must not hold the window");
        assert!(!item.retained_binding_ready());
        item.retained_instance_id = resource.id();
        item.resident_schema = 7;
        assert!(item.retained_binding_ready());
        assert_ne!(
            item.consumed_instance_id,
            resource.id(),
            "upload is not presentation"
        );
        item.consumed_instance_id = resource.id();
        item.consumed_schema = 7;
        item.consumed_serial = 12;
        assert!(
            !item.retained_consumption_complete(11),
            "a delayed fence keeps presentation outstanding"
        );
        assert!(item.retained_consumption_complete(12));
        item.retained_schema = 8;
        item.resident_schema = 8;
        assert!(
            !item.retained_consumption_complete(12),
            "the same bytes with new bindings require a new consumption receipt"
        );
        let next = crate::retained_instances::RetainedInstances::new(3, Arc::from([4.0, 5.0, 6.0]))
            .unwrap();
        item.retained_instances = Some(next);
        item.retained_schema = 8;
        item.instance_upload_pending = true;
        assert!(item.retained_presentable(1), "progressive replacement keeps same-schema resident ink");
        assert!(!item.retained_presentable(0), "no fabricated backing");
        item.retained_schema = 9;
        assert!(!item.retained_presentable(1), "layout/stage change cannot reuse stale structure bindings");
        item.retained_schema = 8;
        item.retained_gpu_evicted = true;
        assert!(!item.retained_presentable(1), "an evicted allocation is not resident ink");
        item.retained_gpu_evicted = false;
        assert!(!item.draw_consumption_complete(100), "kept ink does not acknowledge the new publication");
        item.instance_upload_pending = false;
        assert!(
            !item.retained_binding_ready(),
            "old bytes cannot use new layout/font metadata"
        );
        assert!(
            !item.retained_consumption_complete(100),
            "a later fence cannot validate a different generation"
        );
        cx.draw_lists[list.id()].draw_items.clear();
        assert!(
            cx.draw_lists[list.id()]
                .draw_items
                .item_at_redraw(0, 1)
                .is_some(),
            "beginning the next list does not erase a backend receipt"
        );
        cx.draw_lists[list.id()]
            .draw_items
            .push_item(2, CxDrawKind::DrawCall(test_draw_call(2)));
        assert!(
            cx.draw_lists[list.id()]
                .draw_items
                .item_at_redraw(0, 1)
                .is_none(),
            "a reused slot is a different recording"
        );
        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        assert!(!item.retained_progressive, "slot reuse must reset the optional-detail policy");
        assert!(
            !item.draw_consumption_complete(100),
            "ordinary replacement cannot inherit the previous receipt"
        );
        item.retained_instance_id = 0;
        item.consumed_instance_id = 0;
        item.consumed_schema = 0;
        item.consumed_serial = 13;
        item.consumed_uniforms_gen = 2;
        item.kind.draw_call_mut().unwrap().instance_dirty = false;
        assert!(!item.draw_consumption_complete(12));
        assert!(item.draw_consumption_complete(13));
        item.kind.draw_call_mut().unwrap().uniforms_gen = 3;
        assert!(
            !item.draw_consumption_complete(100),
            "a changed structure mask needs actual consumption"
        );
        item.retained_schema = 9;
        assert!(
            !item.retained_binding_ready(),
            "a replacement structure cannot interpret old instance bytes"
        );
        item.resident_schema = 9;
        assert!(
            item.retained_binding_ready(),
            "ordinary structure bytes also have a recording schema"
        );
    }

    /// The DL-1 lease: attaching a shared block is refused while its upload
    /// is pending and accepted once ready; the range must fit, the stride
    /// must match, and the item then draws exactly the attached slice.
    #[test]
    fn attach_shared_refuses_unready_blocks_and_leases_ready_ones() {
        use crate::draw_list::AttachError;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList::new(&mut cx);
        let mut call = test_draw_call(1);
        call.total_instance_slots = 4;
        cx.draw_lists[list.id()].draw_items.push_item(1, CxDrawKind::DrawCall(call));
        let block = cx
            .publish_instances(4, vec![1.0; 64].into(), crate::shared_instances::PublishHints::default())
            .expect("a 64-float block publishes");
        assert_eq!(
            cx.draw_lists.attach_shared(list.id(), 0, &block, 0, 16),
            Err(AttachError::NotReady),
            "an unready block is refused; the item keeps what it had"
        );
        assert!(cx.draw_lists[list.id()].draw_items[0].shared.is_none());
        block.receipt().mark_ready();
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &block, 0, 17), Err(AttachError::RangeOutOfBounds));
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &block, 4, 8), Ok(()));
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert_eq!(item.shared.as_ref().map(|(_, r)| r.clone()), Some(4..12));
        assert_eq!(item.instance_ranges, vec![4..12]);
        assert_eq!(item.retained_instance_count, 8);
        assert!(item.retained_instances.is_some(), "the adapter publication drives the old draw path");
        let mut ranges = Vec::<[u32; 2]>::new();
        item.draw_ranges(16, &mut ranges);
        assert_eq!(ranges, [[4, 8]], "a shared slice indexes the whole block from its first row");
        item.draw_ranges(10, &mut ranges);
        assert_eq!(ranges, [[4, 6]], "a shared slice ends at the last resident row");
        let stride_mismatch = cx
            .publish_instances(3, vec![1.0; 9].into(), crate::shared_instances::PublishHints::default())
            .unwrap();
        stride_mismatch.receipt().mark_ready();
        assert_eq!(cx.draw_lists.attach_shared(list.id(), 0, &stride_mismatch, 0, 3), Err(AttachError::StrideMismatch));
        assert!(cx.draw_lists.detach_shared(list.id(), 0));
        let item = &cx.draw_lists[list.id()].draw_items[0];
        assert!(item.shared.is_none() && item.retained_instance_count == 0 && item.instance_ranges.is_empty());
        assert!(item.retained_instances.is_none(), "detach releases the adapter publication");
        assert!(item.retained_upload_needed(), "the zero-byte immediate is collected, so the backend retires the buffer");
        assert!(!cx.draw_lists.detach_shared(list.id(), 0), "detaching twice is a no-op");

        let item = &mut cx.draw_lists[list.id()].draw_items[0];
        item.draw_ranges(0, &mut ranges);
        assert!(ranges.is_empty(), "zero resident rows clear the previous draw");
        item.instances = Some(vec![1.0; 64].into());
        let recorded_rows = item.instances.as_ref().unwrap().len() / 4;
        item.draw_ranges(recorded_rows as u32, &mut ranges);
        assert_eq!(ranges, [[0, 16]], "no ranges selects every recorded row");

        item.retained_instances = Some(block.retained());
        let resident_rows = block.count() as u32;
        item.retained_instance_count = 20;
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 16]], "a default range cannot exceed the publication's resident rows");
        item.retained_instance_count = 5;
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 5]], "a short count selects only the publication's prefix");
        item.instance_ranges = vec![0..1, 7..9, 2..2, 3..12];
        item.draw_ranges(resident_rows, &mut ranges);
        assert_eq!(ranges, [[0, 1], [3, 2]], "explicit ranges clamp to the count and drop empty spans");
        item.instance_ranges = vec![5..8];
        item.draw_ranges(resident_rows, &mut ranges);
        assert!(ranges.is_empty(), "a draw with every range past its count has no rows");

        cx.draw_lists.attach_shared(list.id(), 0, &block, 4, 8).unwrap();
        let items = &mut cx.draw_lists[list.id()].draw_items;
        items.suspend_retained(0);
        items[0].draw_ranges(resident_rows, &mut ranges);
        assert!(ranges.is_empty(), "suspension hides an attached slice even while its block is resident");
    }

    #[test]
    fn upload_collector_services_beyond_256_and_lower_priorities() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let root = DrawList::new(&mut cx);
        let mut children = Vec::new();
        for index in 0..900 {
            let child = DrawList::new(&mut cx);
            let list = &mut cx.draw_lists[child.id()];
            list.debug_id = crate::id!(atlas_code_file);
            list.upload_priority = (index % 3) as u8;
            let mut call = test_draw_call(1);
            call.total_instance_slots = 3;
            call.instance_dirty = true;
            list.draw_items.push_item(1, CxDrawKind::DrawCall(call));
            list.draw_items[0].instances = Some(vec![1.0; 3].into());
            cx.draw_lists[root.id()].append_sub_list(1, child.id());
            children.push(child);
        }
        // Frame ink is served whole every frame: all 900 dirty recordings
        // are requested in the first collection, no cap, no rotation.
        let requests = cx.pending_instance_uploads(root.id());
        assert_eq!(requests.len(), children.len(), "every owed immediate item is served in its frame");
        let seen: std::collections::HashSet<_> = requests.iter().map(|r| r.list).collect();
        cx.recycle_instance_uploads(root.id(), requests);
        assert_eq!(
            seen.len(),
            children.len(),
            "continuous higher-priority work must not strand later requests"
        );
        // A publication larger than the old frame cap is served in its frame:
        // the collector has no allowance, the copy is whole (contract §7).
        {
            use crate::retained_instances::{RetainedInstances, RetainedUploadBudget};
            let large = DrawList::new(&mut cx);
            cx.draw_lists[large.id()].debug_id = crate::id!(atlas_code_file);
            let mut call = test_draw_call(1);
            call.total_instance_slots = 16;
            let publication =
                RetainedInstances::new(16, vec![0.25; 6 * 1024 * 1024 / 4].into()).unwrap();
            let item = cx.draw_lists[large.id()]
                .draw_items
                .push_item(1, CxDrawKind::DrawCall(call));
            item.retained_instances = Some(publication.clone());
            item.retained_instance_count = publication.count();
            item.retained_upload_range = 0..publication.data().len();
            item.retained_schema = 7;
            cx.draw_lists.1.begin_frame(0);
            let requests = cx.pending_instance_uploads(large.id());
            assert_eq!(requests.len(), 1, "the oversized publication is served whole");
            let bytes = publication.byte_len();
            cx.draw_lists.1.copied(bytes, 64, std::time::Duration::ZERO);
            assert_eq!(cx.draw_lists.1.stats.bytes, bytes);
            let item = &mut cx.draw_lists[large.id()].draw_items[0];
            item.kind.draw_call_mut().unwrap().instance_dirty = false;
            item.instance_upload_pending = false;
            item.retained_instance_id = publication.id();
            item.resident_schema = 7;
            item.consumed_instance_id = publication.id();
            item.consumed_schema = 7;
            item.consumed_serial = 2;
            assert!(item.retained_consumption_complete(2));
            cx.recycle_instance_uploads(large.id(), requests);
            assert!(cx.pending_instance_uploads(large.id()).is_empty());
            cx.draw_lists.1 = RetainedUploadBudget::default();
        }
        let items = &mut cx.draw_lists[children[0].id()].draw_items;
        let counts = items.leaf_instance_counters().unwrap();
        assert_eq!(
            (counts.calls, counts.instances, counts.dirty_bytes),
            (1, 1, 12)
        );
        assert_eq!(items.leaf_instance_counters(), Some(counts));
        items[0].kind.draw_call_mut().unwrap().instance_dirty = false;
        assert_eq!(items.leaf_instance_counters().unwrap().dirty_bytes, 0);
        assert!(!items.leaf_instance_counters().unwrap().upload_pending);
        items[0].instance_upload_pending = true;
        assert!(
            items.leaf_instance_counters().unwrap().upload_pending,
            "a clean instance can still owe a backend copy"
        );
        items[0].instance_upload_pending = false;
        items[0].retained_instances = Some(
            crate::retained_instances::RetainedInstances::new(3, Arc::from([1.0, 2.0, 3.0]))
                .unwrap(),
        );
        items[0].retained_instance_count = 0;
        // Explicit prefetch remains schedulable with zero draw calls. Ordinary
        // hidden cache slots are covered by the no-upload regression above.
        items[0].retained_prefetched = true;
        items[0].retained_upload_range = 0..3;
        items[0].kind.draw_call_mut().unwrap().instance_dirty = true;
        let zero = items.leaf_instance_counters().unwrap();
        assert_eq!((zero.calls, zero.instances, zero.dirty_bytes), (0, 0, 12));
        let call = items[0].draw_call().unwrap();
        let mut vars = DrawVars {
            area: crate::area::Area::Empty,
            dyn_instance_start: 0,
            dyn_instance_slots: 0,
            options: Default::default(),
            append_group_id: 0,
            draw_shader_id: Some(call.draw_shader_id),
            own_shader_id: None,
            geometry_id: None,
            shader_gen: 0,
            shader_default: None,
            dyn_uniforms: call.dyn_uniforms.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            storage_buffers: call.storage_buffers.clone(),
            texture_slots: call.texture_slots.clone(),
            uniform_buffer_slots: call.uniform_buffer_slots.clone(),
            dyn_instances_pad: Default::default(),
            dyn_instances: [0.0; crate::draw_vars::DRAW_CALL_DYN_INSTANCES],
        };
        vars.dyn_uniforms[0] += 1.0;
        items.update_retained_presentation(0, 0, &vars, 701);
        items.stamp_retained_schema(0, 701, false);
        assert_eq!(
            items.instance_counters.get(),
            Some(Ok(zero)),
            "uniform/schema changes must retain exact instance counters"
        );
        assert_eq!(items[0].draw_call().unwrap().uniforms_gen, 701);
        assert_ne!(
            items[0].consumed_uniforms_gen, 701,
            "a presentation update cannot fabricate backend consumption"
        );
        items.update_retained_presentation(0, 1, &vars, 702);
        assert!(
            items.instance_counters.get().is_none(),
            "a real retained-count change invalidates cached accounting"
        );
        let active = items.leaf_instance_counters().unwrap();
        assert_eq!(
            (active.calls, active.instances, active.dirty_bytes),
            (1, 1, 12)
        );
        items.clear();
        assert_eq!(
            items.leaf_instance_counters(),
            Some(DrawItemInstanceCounters::default())
        );
        items.push_item(2, CxDrawKind::SubList(root.id()));
        assert_eq!(items.leaf_instance_counters(), None);
        items[0].kind = CxDrawKind::Empty;
        assert_eq!(
            items.leaf_instance_counters(),
            Some(DrawItemInstanceCounters::default())
        );
        items[0].instances = Some(RecordingBuffer::new(RecordingBudget::new(0)));
        items[0].instances.as_mut().unwrap().reserve(4);
        assert!(items.leaf_instance_counters().unwrap().recording_refused);
        assert!(
            items.recording_refused(),
            "cached leaf proof retains ordinary refusal"
        );
        items[0].instances.as_mut().unwrap().clear();
        assert!(!items.leaf_instance_counters().unwrap().recording_refused);
        assert!(
            !items.recording_refused(),
            "real buffer mutation refreshes refusal proof"
        );
    }

    #[test]
    fn pooled_draw_call_gets_a_globally_unique_generation() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let first_list = DrawList::new(&mut cx);
        let first_id = first_list.id();
        let first_gen = cx.next_uniform_gen();
        cx.draw_lists[first_id]
            .draw_items
            .push_item(1, CxDrawKind::DrawCall(test_draw_call(first_gen)));

        drop(first_list);
        let reused_list = DrawList::new(&mut cx);
        let reused_id = reused_list.id();
        assert_eq!(first_id.index(), reused_id.index());
        assert_ne!(first_id.generation(), reused_id.generation());

        let recording_gen = cx.next_uniform_gen();
        let list_uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[reused_id].clear_draw_items(2, recording_gen, list_uniforms_gen);
        let second_gen = cx.next_uniform_gen();
        cx.draw_lists[reused_id]
            .draw_items
            .push_item(2, CxDrawKind::DrawCall(test_draw_call(second_gen)));

        let issued = [first_gen, recording_gen, list_uniforms_gen, second_gen];
        assert!(issued.iter().all(|gen| *gen != 0));
        let unique: HashSet<_> = issued.into_iter().collect();
        assert_eq!(unique.len(), issued.len());
        assert_eq!(
            cx.draw_lists[reused_id].draw_items[0]
                .kind
                .draw_call()
                .unwrap()
                .uniforms_gen,
            second_gen
        );
    }

    #[test]
    fn clear_draw_items_resets_uniform_upload_generations() {
        let mut draw_list = CxDrawList::default();
        draw_list.draw_items.push_item(1, CxDrawKind::DrawCall(test_draw_call(1)));
        draw_list.clear_draw_items(2, 5, 6);
        assert_eq!(draw_list.recording_gen, 5);
        assert_eq!(draw_list.uniforms_gen, 6);
    }
}
