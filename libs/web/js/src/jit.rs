//! Optional baseline execution. Compiled code and weak shape caches belong to the
//! collecting heap, so reusing a function or shape index cannot reuse its old code.
use crate::bytecode::FunctionBytecode;
use crate::error::JsResult;
use crate::gc::GcHeap;
use crate::ic::{IcEntry, IcSite};
use crate::object::{JsObject, ObjectKind};
use crate::vm::Vm;
use crate::{JsContext, JsValue};
use std::mem::size_of;
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};

pub use crate::object_slots::{IC_OWN_MASK, INLINE_SLOTS};
pub use crate::value::{
    FuncId, CANON_NAN, TAG_BASE, TAG_BIGINT, TAG_CATCH, TAG_FULL, TAG_INT32, TAG_OBJ, TAG_SPECIAL, TAG_STR, TAG_SYM,
};
pub const SHAPE_FLAGS_OFFSET: usize = std::mem::offset_of!(JsObject, shape_flags);
pub const INLINE_SLOTS_OFFSET: usize = std::mem::offset_of!(JsObject, inline_slots);
/// High bit of the cached slot distinguishes a writable guard from a read guard.
pub const IC_WRITE: u32 = 1 << 31;
pub const PAGE_SHIFT: u32 = crate::paged_arena::PAGE_SHIFT;
pub const POLL_MASK: u64 = crate::vm::SAFEPOINT_POLL_MASK;

pub trait JsJitBackend: Send + Sync {
    fn hot_threshold(&self) -> u32;
    fn cached_func(&self, _func: FuncId, _code: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
        None
    }
    fn compile_func(&self, func: FuncId, code: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
        self.compile_func_with_budget(func, code, usize::MAX)
    }

    /// Check the full retained size against this allowance before mapping executable memory.
    fn compile_func_with_budget(
        &self,
        func: FuncId,
        code: &FunctionBytecode,
        remaining_bytes: usize,
    ) -> Option<Arc<dyn JsJitFunc>>;
}

impl std::fmt::Debug for dyn JsJitBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsJitBackend").field("hot_threshold", &self.hot_threshold()).finish()
    }
}

pub trait JsJitFunc: Send + Sync {
    /// Bytes retained by this compiled function, including executable mappings.
    fn estimated_bytes(&self) -> usize {
        0
    }

    /// Checked once at installation, including when a backend supplies cached code.
    fn matches_bytecode(&self, _code: &FunctionBytecode) -> bool {
        true
    }

    /// Some returns from the frame, None resumes dispatch at its published PC.
    fn call(&self, cx: &mut JsContext<'_>, fi: usize, entry_pc: u32) -> JsResult<Option<JsValue>>;
}

pub(crate) enum JitFuncSlot {
    Cold(u32),
    /// Native code, its bytecode identity and its mapping table key.
    Compiled(Arc<dyn JsJitFunc>, Weak<FunctionBytecode>, usize),
    Declined,
}

impl Default for JitFuncSlot {
    fn default() -> Self {
        Self::Cold(0)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JitMonoIc {
    pub shape: u32,
    pub slot: u32,
}

impl Default for JitMonoIc {
    fn default() -> Self {
        Self { shape: u32::MAX, slot: 0 }
    }
}

/// Stage capacity growth outside the VM tables until the entire candidate fits. A failed
/// compilation drops these buffers without changing the resident IC tables.
struct TableGrowth<T> {
    storage: Vec<T>,
    len: usize,
    added: usize,
}

impl<T: Default> TableGrowth<T> {
    fn prepare(old_cap: usize, len: usize, available: usize) -> Option<Self> {
        let mut storage = Vec::new();
        let mut added = 0;
        if len > old_cap {
            let size = std::mem::size_of::<T>();
            let max_cap = old_cap.saturating_add(available / size);
            if len > max_cap {
                return None;
            }
            storage.try_reserve_exact(old_cap.saturating_mul(2).max(len).min(max_cap)).ok()?;
            if storage.capacity() > max_cap {
                return None;
            }
            added = (storage.capacity() - old_cap) * size;
        }
        Some(Self { storage, len, added })
    }

    fn install(mut self, table: &mut Vec<T>) {
        if self.added != 0 {
            self.storage.append(table);
            *table = self.storage;
        }
        if table.len() < self.len {
            table.resize_with(self.len, T::default);
        }
    }
}

const EMPTY_BUCKET: u32 = u32::MAX;

fn mapping_ptr(f: &Arc<dyn JsJitFunc>) -> usize {
    Arc::as_ptr(f) as *const () as usize
}

struct JitMapping {
    ptr: usize,
    bytes: usize,
    slots: u32,
    active: u32,
}

/// Dense entries own the unique byte charges. Buckets contain entry indices;
/// the slot or executing frame owns the Arc for every pointer in the table.
#[derive(Default)]
pub(crate) struct JitMappingTable {
    entries: Vec<JitMapping>,
    buckets: Vec<u32>,
}

#[derive(Default)]
struct MappingGrowth {
    replacement: JitMappingTable,
    added: usize,
}

impl MappingGrowth {
    fn added_bytes(&self) -> usize {
        self.added
    }

    fn install(mut self, table: &mut JitMappingTable) {
        if self.replacement.buckets.is_empty() {
            return;
        }
        self.replacement.entries.append(&mut table.entries);
        self.replacement.reindex();
        *table = self.replacement;
    }
}

impl JitMappingTable {
    fn table_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<JitMapping>() + self.buckets.capacity() * size_of::<u32>()
    }

    fn bucket_count(cap: usize) -> Option<usize> {
        (cap <= EMPTY_BUCKET as usize).then_some(())?;
        cap.checked_mul(2)?.checked_next_power_of_two()
    }

    fn growth_for_capacity(&self, cap: usize, remaining: usize) -> Option<MappingGrowth> {
        let old_bytes = self.table_bytes();
        let limit = old_bytes.saturating_add(remaining);
        let affordable_buckets = |cap: usize| {
            let count = Self::bucket_count(cap)?;
            let available = limit.checked_sub(cap.checked_mul(size_of::<JitMapping>())?)?;
            (count <= available / size_of::<u32>()).then_some(count)
        };
        affordable_buckets(cap)?;
        let mut replacement = Self::default();
        replacement.entries.try_reserve_exact(cap).ok()?;
        let count = affordable_buckets(replacement.entries.capacity())?;
        replacement.buckets.try_reserve_exact(count).ok()?;
        let bytes = replacement.table_bytes();
        if bytes > limit {
            return None;
        }
        replacement.buckets.resize(count, EMPTY_BUCKET);
        Some(MappingGrowth { replacement, added: bytes.saturating_sub(old_bytes) })
    }

    fn prepare_doubled(&self, remaining: usize) -> Option<MappingGrowth> {
        let len = self.entries.len();
        if len < 2 || len != self.entries.capacity() {
            return None;
        }
        self.growth_for_capacity(len.checked_mul(2)?, remaining)
    }

    fn prepare_growth(&self, remaining: usize, prefer_doubled: bool) -> Option<MappingGrowth> {
        if self.entries.len() < self.entries.capacity() {
            return Some(MappingGrowth::default());
        }
        if prefer_doubled {
            if let Some(plan) = self.prepare_doubled(remaining) {
                return Some(plan);
            }
        }
        self.growth_for_capacity(self.entries.len().checked_add(1)?, remaining)
    }

    fn home(&self, ptr: usize) -> usize {
        // Fibonacci hashing uses the high product bits, including for aligned pointers.
        let hash = (ptr as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (hash >> (u64::BITS - self.buckets.len().trailing_zeros())) as usize
    }

    /// The matching bucket or the first empty bucket on its probe chain.
    fn bucket(&self, ptr: usize) -> usize {
        let mask = self.buckets.len() - 1;
        let mut b = self.home(ptr);
        loop {
            let i = self.buckets[b];
            if i == EMPTY_BUCKET || self.entries[i as usize].ptr == ptr {
                return b;
            }
            b = (b + 1) & mask;
        }
    }

    fn contains(&self, ptr: usize) -> bool {
        !self.entries.is_empty() && self.buckets[self.bucket(ptr)] != EMPTY_BUCKET
    }

    fn reindex(&mut self) {
        self.buckets.fill(EMPTY_BUCKET);
        for (i, entry) in self.entries.iter().enumerate() {
            let b = self.bucket(entry.ptr);
            self.buckets[b] = i as u32;
        }
    }

    fn inc_slot(&mut self, ptr: usize, bytes: usize) {
        let b = self.bucket(ptr);
        let i = self.buckets[b];
        if i == EMPTY_BUCKET {
            assert!(self.entries.len() < self.entries.capacity(), "mapping growth must be admitted first");
            self.buckets[b] = self.entries.len() as u32;
            self.entries.push(JitMapping { ptr, bytes, slots: 1, active: 0 });
        } else {
            let slots = &mut self.entries[i as usize].slots;
            *slots = slots.checked_add(1).expect("too many installed JIT slots");
        }
    }

    /// Remove an unreferenced entry and return the exact charge released.
    fn remove_if_unused(&mut self, mut hole: usize) -> usize {
        let i = self.buckets[hole] as usize;
        let entry = &self.entries[i];
        if entry.slots != 0 || entry.active != 0 {
            return 0;
        }
        let bytes = entry.bytes;
        if self.entries.len() == 1 {
            let released = bytes + self.table_bytes();
            *self = Self::default();
            return released;
        }
        let last = self.entries.len() - 1;
        if i != last {
            let swapped = self.bucket(self.entries[last].ptr);
            self.buckets[swapped] = i as u32;
        }
        self.entries.swap_remove(i);
        // Move only entries whose original probe crossed the hole. Other
        // entries stay in place while the scan continues to the first empty.
        let mask = self.buckets.len() - 1;
        let mut cur = (hole + 1) & mask;
        while self.buckets[cur] != EMPTY_BUCKET {
            let index = self.buckets[cur];
            let home = self.home(self.entries[index as usize].ptr);
            if (hole.wrapping_sub(home) & mask) < (cur.wrapping_sub(home) & mask) {
                self.buckets[hole] = index;
                hole = cur;
            }
            cur = (cur + 1) & mask;
        }
        self.buckets[hole] = EMPTY_BUCKET;
        bytes
    }

    fn release_slot(&mut self, slot: &JitFuncSlot) {
        if let JitFuncSlot::Compiled(_, _, ptr) = slot {
            let b = self.bucket(*ptr);
            self.entries[self.buckets[b] as usize].slots -= 1;
            self.remove_if_unused(b);
        }
    }

    fn shrink_to_fit(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.entries.shrink_to_fit();
        let count = Self::bucket_count(self.entries.capacity()).expect("admitted capacity");
        if count < self.buckets.len() {
            self.buckets.truncate(count);
            self.buckets.shrink_to_fit();
            self.reindex();
        }
    }
}

impl GcHeap {
    pub(crate) fn jit_table_bytes(&self) -> usize {
        self.jit_slots.capacity() * size_of::<JitFuncSlot>()
            + self.jit_ic_caches.capacity() * size_of::<Vec<JitMonoIc>>()
            + self.jit_ic_row_bytes
            + self.jit_mappings.table_bytes()
    }

    fn recompute_jit_bytes(&mut self) {
        self.jit_bytes = self.jit_table_bytes() + self.jit_mappings.entries.iter().map(|e| e.bytes).sum::<usize>();
    }

    pub(crate) fn push_active_jit(&mut self, func: &Arc<dyn JsJitFunc>) -> usize {
        let ptr = mapping_ptr(func);
        let maps = &mut self.jit_mappings;
        assert!(!maps.entries.is_empty(), "native entry requires an installed mapping");
        let b = maps.bucket(ptr);
        let entry = maps.entries.get_mut(maps.buckets[b] as usize).expect("native entry requires an installed mapping");
        debug_assert!(entry.slots > 0);
        entry.active = entry.active.checked_add(1).expect("too many active JIT frames");
        ptr
    }

    pub(crate) fn pop_active_jit(&mut self, ptr: usize) {
        let maps = &mut self.jit_mappings;
        let b = maps.bucket(ptr);
        maps.entries[maps.buckets[b] as usize].active -= 1;
        self.jit_bytes -= maps.remove_if_unused(b);
    }

    pub(crate) fn clear_jit_slots(&mut self) {
        let cleared = std::mem::take(&mut self.jit_slots);
        for slot in &cleared {
            self.jit_mappings.release_slot(slot);
        }
        self.jit_ic_caches = Vec::new();
        self.jit_ic_row_bytes = 0;
        self.jit_mappings.shrink_to_fit();
        self.recompute_jit_bytes();
        // A backend destructor can panic. Publish all accounting before dropping its Arc.
        drop(cleared);
    }

    fn charge_jit(&mut self, bytes: usize, limit: usize) {
        self.jit_bytes += bytes;
        // next_gc_threshold is expressed in ordinary heap bytes.
        self.next_gc_threshold = self.next_gc_threshold.min(limit.saturating_sub(self.jit_bytes));
    }

    pub(crate) fn sweep_jit(&mut self) {
        if self.jit_slots.is_empty() && self.jit_mappings.entries.is_empty() {
            return;
        }
        let mut swept = Vec::new();
        for (i, slot) in self.jit_slots.iter_mut().enumerate() {
            if !self.marks.funcs.get(i) {
                if matches!(slot, JitFuncSlot::Compiled(..)) {
                    self.jit_mappings.release_slot(slot);
                    swept.push(std::mem::take(slot));
                } else {
                    *slot = JitFuncSlot::default();
                }
            }
        }
        while matches!(self.jit_slots.last(), Some(JitFuncSlot::Cold(0))) {
            self.jit_slots.pop();
        }
        for (i, table) in self.jit_ic_caches.iter_mut().enumerate() {
            if self.marks.funcs.get(i) {
                table.fill(JitMonoIc::default());
            } else {
                self.jit_ic_row_bytes -= table.capacity() * size_of::<JitMonoIc>();
                *table = Vec::new();
            }
        }
        while self.jit_ic_caches.last().is_some_and(Vec::is_empty) {
            self.jit_ic_caches.pop();
        }
        self.jit_slots.shrink_to_fit();
        self.jit_ic_caches.shrink_to_fit();
        self.jit_mappings.shrink_to_fit();
        self.recompute_jit_bytes();
        drop(swept);
    }

    pub(crate) fn hot_function(
        &mut self,
        id: FuncId,
        code: &Rc<FunctionBytecode>,
        backend: &dyn JsJitBackend,
        limit: usize,
    ) -> Option<Arc<dyn JsJitFunc>> {
        let i = id.0 as usize;
        if self.jit_slots.len() <= i {
            let available = limit.checked_sub(self.total_allocated_bytes())?;
            let slots = TableGrowth::prepare(self.jit_slots.capacity(), i + 1, available)?;
            self.charge_jit(slots.added, limit);
            slots.install(&mut self.jit_slots);
        }
        match &mut self.jit_slots[i] {
            JitFuncSlot::Compiled(f, _, _) => return Some(f.clone()),
            JitFuncSlot::Declined => return None,
            JitFuncSlot::Cold(count) => {
                *count = count.saturating_add(1);
                if *count < backend.hot_threshold() {
                    return None;
                }
            }
        }
        self.jit_slots[i] = JitFuncSlot::Declined;
        let mut remaining = limit.checked_sub(self.total_allocated_bytes())?;
        use crate::bytecode::Op::{GetLocalPropIC, GetPropIC, SetPropIC};
        let ic_tables = if code.ops.iter().any(|op| matches!(op, GetPropIC(_) | GetLocalPropIC(..) | SetPropIC(_))) {
            let row = TableGrowth::prepare(0, code.ic_atoms.len(), remaining)?;
            remaining -= row.added;
            let outer = TableGrowth::prepare(self.jit_ic_caches.capacity(), i + 1, remaining)?;
            remaining -= outer.added;
            Some((row, outer))
        } else {
            None
        };
        let (compiled, min_plan) = match backend.cached_func(id, code) {
            Some(f) => (f, None),
            None => {
                // Reserve one entry first so spare table capacity cannot displace code.
                let plan = self.jit_mappings.prepare_growth(remaining, false)?;
                let allowance = remaining.checked_sub(plan.added_bytes())?;
                (backend.compile_func_with_budget(id, code, allowance)?, Some(plan))
            }
        };
        if !compiled.matches_bytecode(code) {
            return None;
        }
        let ptr = mapping_ptr(&compiled);
        let bytes = compiled.estimated_bytes();
        if !self.jit_mappings.contains(ptr) {
            let table_remaining = remaining.checked_sub(bytes)?;
            let growth = match min_plan {
                Some(plan) if plan.added_bytes() > table_remaining => return None,
                Some(plan) => self.jit_mappings.prepare_doubled(table_remaining).unwrap_or(plan),
                None => self.jit_mappings.prepare_growth(table_remaining, true)?,
            };
            growth.install(&mut self.jit_mappings);
        }
        if let Some((row, outer)) = ic_tables {
            self.jit_ic_row_bytes += row.added;
            outer.install(&mut self.jit_ic_caches);
            row.install(&mut self.jit_ic_caches[i]);
        }
        self.jit_mappings.inc_slot(ptr, bytes);
        self.jit_slots[i] = JitFuncSlot::Compiled(compiled.clone(), Rc::downgrade(code), ptr);
        self.recompute_jit_bytes();
        self.next_gc_threshold = self.next_gc_threshold.min(limit.saturating_sub(self.jit_bytes));
        Some(compiled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE_BYTES: usize = 4096;

    struct TestMapping {
        panic_on_drop: bool,
    }

    impl JsJitFunc for TestMapping {
        fn estimated_bytes(&self) -> usize {
            CODE_BYTES
        }

        fn call(&self, _: &mut JsContext<'_>, _: usize, _: u32) -> JsResult<Option<JsValue>> {
            unreachable!("these tests only install mappings")
        }
    }

    impl Drop for TestMapping {
        fn drop(&mut self) {
            if self.panic_on_drop && !std::thread::panicking() {
                panic!("test mapping destructor");
            }
        }
    }

    struct TestBackend {
        cached: Option<Arc<dyn JsJitFunc>>,
    }

    impl JsJitBackend for TestBackend {
        fn hot_threshold(&self) -> u32 {
            1
        }

        fn cached_func(&self, _: FuncId, _: &FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
            self.cached.clone()
        }

        fn compile_func_with_budget(
            &self,
            _: FuncId,
            _: &FunctionBytecode,
            remaining: usize,
        ) -> Option<Arc<dyn JsJitFunc>> {
            assert!(self.cached.is_none(), "cached code should bypass compilation");
            (remaining >= CODE_BYTES).then(|| Arc::new(TestMapping { panic_on_drop: false }) as Arc<dyn JsJitFunc>)
        }
    }

    fn scripts<const N: usize>(heap: &mut GcHeap, source: &str) -> [FuncId; N] {
        let mut atoms = crate::atom::AtomTable::new();
        let filename = heap.alloc_string("mapping.js".into());
        let (ast, root) = crate::parser::parse_script(source, &mut atoms).unwrap();
        std::array::from_fn(|_| crate::compiler::compile_script(&ast, root, &atoms, heap, filename).unwrap())
    }

    #[test]
    fn hot_function_accepts_exact_fit_for_fifth_cached_or_fresh_mapping() {
        for cached in [false, true] {
            let mut heap = GcHeap::new();
            let ids = scripts::<5>(&mut heap, "1;");
            let fresh = TestBackend { cached: None };
            // Install the highest ID first so the fifth slot already has storage.
            for &id in ids[1..].iter().rev() {
                let code = heap.func(id).clone();
                heap.hot_function(id, &code, &fresh, usize::MAX).expect("install initial mapping");
            }
            assert_eq!(heap.jit_mappings.entries.len(), 4);
            assert_eq!(heap.jit_mappings.entries.capacity(), 4);
            assert_eq!(heap.jit_mappings.buckets.len(), 8);

            // Both plans need sixteen buckets. Only the five-entry plan leaves
            // all CODE_BYTES available; the eight-entry plan consumes three more entries.
            let min_growth = size_of::<JitMapping>() + 8 * size_of::<u32>();
            let limit = heap.total_allocated_bytes() + min_growth + CODE_BYTES;
            let backend = TestBackend {
                cached: cached.then(|| Arc::new(TestMapping { panic_on_drop: false }) as Arc<dyn JsJitFunc>),
            };
            let id = ids[0];
            let code = heap.func(id).clone();
            assert!(heap.hot_function(id, &code, &backend, limit).is_some(), "exact fit, cached={cached}");
            assert_eq!(heap.jit_mappings.entries.len(), 5);
            assert_eq!(heap.jit_mappings.entries.capacity(), 5);
            assert_eq!(heap.total_allocated_bytes(), limit);
        }
    }

    #[test]
    fn clear_and_sweep_finish_accounting_before_a_backend_destructor_panics() {
        for cleanup in [GcHeap::clear_jit_slots as fn(&mut GcHeap), GcHeap::sweep_jit] {
            let mut heap = GcHeap::new();
            for (i, id) in scripts::<2>(&mut heap, "obj.x;").into_iter().enumerate() {
                let code = heap.func(id).clone();
                let backend = TestBackend { cached: Some(Arc::new(TestMapping { panic_on_drop: i == 0 })) };
                heap.hot_function(id, &code, &backend, usize::MAX).expect("install mapping with IC row");
            }
            assert_eq!(heap.jit_mappings.entries.len(), 2);
            assert!(heap.jit_ic_row_bytes > 0);

            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup(&mut heap))).unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"test mapping destructor"));
            assert!(heap.jit_slots.is_empty() && heap.jit_mappings.entries.is_empty());
            assert!(heap.jit_ic_caches.is_empty());
            assert_eq!(heap.jit_ic_row_bytes, 0);
            assert_eq!(heap.jit_table_bytes(), 0);
            assert_eq!(heap.jit_bytes, 0);
        }
    }

    #[test]
    fn mapping_deletion_preserves_wrapped_probe_chains() {
        let mut table = JitMappingTable {
            entries: Vec::with_capacity(4),
            buckets: vec![EMPTY_BUCKET; 8],
        };
        // The hole at 7 must skip the entry at home 0, move the other
        // home-7 entry, then move the dense entry swapped into index 0.
        let mut keys = 1usize..;
        let ptrs = [7, 0, 7, 1].map(|home| {
            let ptr = keys.find(|&p| table.home(p) == home).unwrap();
            table.inc_slot(ptr, 64);
            ptr
        });
        for i in [0, 2, 1, 3] {
            let b = table.bucket(ptrs[i]);
            let index = table.buckets[b] as usize;
            table.entries[index].slots -= 1;
            let last = table.entries.len() == 1;
            let freed = if last { 64 + table.table_bytes() } else { 64 };
            assert_eq!(table.remove_if_unused(b), freed);
            assert!(!table.contains(ptrs[i]));
            for entry in &table.entries {
                assert!(table.contains(entry.ptr));
            }
        }
        assert_eq!(table.table_bytes(), 0);
    }
}

impl Vm {
    /// Native entry requires the installed code, the original immutable bytecode
    /// allocation, and the innermost active frame.
    pub fn jit_attached(&self, id: FuncId, fi: usize, compiled: &dyn JsJitFunc) -> bool {
        self.jit_backend().is_some()
            && self.frames.len().checked_sub(1) == Some(fi)
            && self.frames[fi].func == id
            && matches!(self.heap.jit_slots.get(id.0 as usize), Some(JitFuncSlot::Compiled(f, source, _))
                if std::ptr::addr_eq(Arc::as_ptr(f), compiled) && source.as_ptr() == Rc::as_ptr(self.heap.func(id)))
    }

    pub fn jit_safepoint_threshold(&self) -> u32 {
        self.heap.safepoint_threshold.get()
    }

    pub fn jit_object_pages(&mut self) -> (*mut *mut Option<JsObject>, usize) {
        static PAYLOAD_AT_BASE: OnceLock<bool> = OnceLock::new();
        if *PAYLOAD_AT_BASE.get_or_init(|| {
            let slot = Some(JsObject::new(None, ObjectKind::Ordinary));
            let payload = slot.as_ref().unwrap();
            std::ptr::addr_eq(std::ptr::from_ref(payload), std::ptr::from_ref(&slot))
        }) {
            self.heap.objects.page_table()
        } else {
            (std::ptr::null_mut(), 0)
        }
    }

    pub fn jit_object_allocation_bits(&self) -> &[u64] {
        &self.heap.alloc_objects.words
    }

    pub fn jit_mono_ics(&self, func: FuncId) -> &[JitMonoIc] {
        if self.jit_backend().is_none() {
            return &[];
        }
        self.heap.jit_ic_caches.get(func.0 as usize).map_or(&[], Vec::as_slice)
    }

    pub fn jit_refresh_ic(&mut self, func: FuncId, ic: u16, write: bool) {
        if self.jit_mono_ics(func).get(ic as usize).is_none() {
            return;
        }
        let entry = match self.heap.ic_site(func, ic) {
            IcSite::Mono(IcEntry::OwnData { shape, slot }) if !write && (*slot as usize) < INLINE_SLOTS => {
                Some((shape, slot))
            }
            IcSite::Mono(IcEntry::SetOwnWritable { shape, slot }) if write && (*slot as usize) < INLINE_SLOTS => {
                Some((shape, slot))
            }
            _ => None,
        };
        let cached = entry.map_or_else(JitMonoIc::default, |(shape, slot)| JitMonoIc {
            shape: shape.0,
            slot: *slot as u32 | if write { IC_WRITE } else { 0 },
        });
        self.heap.jit_ic_caches[func.0 as usize][ic as usize] = cached;
    }
}
