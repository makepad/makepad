//! Store-local managed references. The public reference slot stays one u32.
//! A high bit tags an immediate i31. Live arena addresses never move.
//! A host reference enters the any hierarchy only through any.convert_extern.
use super::{charge, FlatStack};
use crate::store::region;
use crate::types::{Field, Heap, Signature, Type};
use crate::{CompiledModule, Result, TrapKind::*, Val, ValType, WasmInstance, WasmLimits, WasmStore, WasmTag};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub const I31_TAG: u32 = 1 << 31;
const FIRST_OBJECT: u32 = 1 << 30;

enum Object {
    Aggregate { types: Arc<[Signature]>, index: u32, values: Vec<Val> },
    Exception { tag: Arc<WasmTag>, payload: Vec<Val> },
    Host(u32),
    External(u32),
}

impl Object {
    fn bytes(&self) -> usize {
        let n = match self {
            Self::Aggregate { values, .. } => values.capacity(),
            Self::Exception { payload, .. } => payload.capacity(),
            _ => 0,
        };
        std::mem::size_of::<Self>() + n * std::mem::size_of::<Val>()
    }

    fn fields(&mut self) -> Result<&mut [Val]> {
        match self {
            Self::Aggregate { values, .. } => Ok(values),
            _ => Err(HostException.into()),
        }
    }
}

#[derive(Default)]
pub(crate) struct GcHeap {
    objects: HashMap<u32, Object>,
    next: u32,
    // Keep consumed entries until sweep so failed links can put them back
    // without an allocation log. Only the free prefix is available for reuse.
    free: Vec<u32>,
    bytes: usize,
    next_collection: usize,
    collected: u64,
}

/// The JS object namespace and the two Wasm reference tags must never overlap.
pub const HOST_REF_LIMIT: u32 = FIRST_OBJECT;

#[derive(Clone, Copy, Debug, Default)]
pub struct GcStats {
    pub live: usize,
    pub bytes: usize,
    pub collected: u64,
}

impl GcHeap {
    pub(super) fn due(&self) -> bool {
        self.bytes >= self.next_collection && self.bytes != 0
    }

    /// Follow both ordinary fields and the invisible edges created by reference
    /// conversions. Share the visited set across all roots in a JS mark phase.
    fn walk(&self, roots: impl IntoIterator<Item=Val>, seen: &mut HashSet<u32>, mut visit: impl FnMut(Val)) {
        let mut pending = Vec::new();
        let mut mark = |v, pending: &mut Vec<u32>| match v {
            Val::ExternRef(Some(i @ FIRST_OBJECT..I31_TAG)) => {
                if seen.insert(i) {
                    visit(v);
                    pending.push(i);
                }
            }
            Val::ExternRef(Some(i)) if i < FIRST_OBJECT => visit(v),
            Val::FuncRef(Some(_)) => visit(v),
            _ => {}
        };
        for root in roots { mark(root, &mut pending); }
        while let Some(i) = pending.pop() {
            match self.objects.get(&i) {
                Some(Object::Aggregate { values, .. } | Object::Exception { payload: values, .. }) => {
                    for &v in values { mark(v, &mut pending); }
                }
                Some(Object::Host(id) | Object::External(id)) => mark(Val::ExternRef(Some(*id)), &mut pending),
                None => {}
            }
        }
    }

    fn available(&self) -> usize { self.next as usize - self.objects.len() }

    fn insert(&mut self, obj: Object, limits: WasmLimits) -> Result<Val> {
        let size = obj.bytes();
        if size > limits.max_gc_bytes.saturating_sub(self.bytes) { return Err(BudgetExceeded.into()); }
        self.objects.try_reserve(1).map_err(|_| BudgetExceeded)?;
        let id = match self.available() {
            0 => {
                let id = FIRST_OBJECT + self.next;
                if id >= I31_TAG { return Err(BudgetExceeded.into()); }
                // Sweeping must be able to return every slot without allocating.
                self.free.try_reserve(self.next as usize + 1 - self.free.len()).map_err(|_| BudgetExceeded)?;
                self.next += 1;
                id
            }
            n => self.free[n - 1],
        };
        self.objects.insert(id, obj);
        self.bytes += size;
        Ok(Val::ExternRef(Some(id)))
    }

    pub(crate) fn checkpoint(&self) -> (u32, usize) { (self.next, self.objects.len()) }

    pub(crate) fn rollback(&mut self, (next, count): (u32, usize)) {
        while self.objects.len() > count {
            let id = if self.next > next {
                self.next -= 1;
                FIRST_OBJECT + self.next
            } else {
                self.free[self.available()]
            };
            let obj = self.objects.remove(&id).expect("allocation after checkpoint");
            self.bytes -= obj.bytes();
        }
    }

    pub(crate) fn exception(&mut self, tag: Arc<WasmTag>, payload: Vec<Val>, limits: WasmLimits) -> Result<Val> {
        self.insert(Object::Exception { tag, payload }, limits)
    }

    pub(crate) fn thrown(&self, value: Val) -> Result<(&Arc<WasmTag>, &[Val])> {
        let Val::ExternRef(Some(id)) = value else { return Err(NullReference.into()) };
        match self.objects.get(&id) {
            Some(Object::Exception { tag, payload }) => Ok((tag, payload)),
            _ => Err(HostException.into()),
        }
    }

    pub(crate) fn matches(&self, id: u32, types: &[Signature], expected: Type) -> bool {
        let (heap, origin) = if id & I31_TAG != 0 { (Heap::I31, &[][..]) } else {
            match self.objects.get(&id) {
                Some(Object::Aggregate { types, index, .. }) => (Heap::Index(*index), types.as_ref()),
                Some(Object::Exception { .. }) => (Heap::Exn, &[][..]),
                Some(Object::Host(_)) => (Heap::Any, &[][..]),
                _ => return false,
            }
        };
        Type::Ref { nullable: false, heap }.matches(origin, expected, types)
    }

    pub(crate) fn host(&self, id: u32) -> Option<u32> {
        if let Some(Object::Host(n)) = self.objects.get(&id) { Some(*n) } else { None }
    }

    pub(crate) fn internalize(&mut self, id: u32, limits: WasmLimits) -> Result<Val> {
        if let Some(Object::External(inner)) = self.objects.get(&id) {
            return Ok(Val::ExternRef(Some(*inner)));
        }
        if id >= FIRST_OBJECT { return Ok(Val::ExternRef(Some(id))); }
        self.insert(Object::Host(id), limits)
    }

    fn externalize(&mut self, id: u32, limits: WasmLimits) -> Result<Val> {
        if let Some(n) = self.host(id) { return Ok(Val::ExternRef(Some(n))); }
        self.insert(Object::External(id), limits)
    }

    fn allocate(&self, len: usize, limits: WasmLimits, fuel: &mut u64) -> Result<Vec<Val>> {
        if len > limits.max_gc_bytes.saturating_sub(self.bytes) / std::mem::size_of::<Val>() {
            return Err(BudgetExceeded.into());
        }
        charge(fuel, len as u64)?;
        let mut values = Vec::new();
        values.try_reserve_exact(len).map_err(|_| BudgetExceeded)?;
        Ok(values)
    }

    fn aggregate(&mut self, m: &CompiledModule, index: u32, values: Vec<Val>, limits: WasmLimits) -> Result<Val> {
        self.insert(Object::Aggregate { types: m.types.clone(), index, values }, limits)
    }

    /// The decoder and function validator admit the same set of constructors.
    pub(crate) fn construct(&mut self, m: &CompiledModule, mut pop: impl FnMut(ValType) -> Val, op: u8, index: u32,
        count: u32, limits: WasmLimits, fuel: &mut u64) -> Result<Val> {
        let values = match op {
            0 | 1 => {
                let fields = m.struct_fields(index)?;
                let mut values = self.allocate(fields.len(), limits, fuel)?;
                for &f in fields.iter().rev() {
                    let ty = f.ty.storage(&m.types);
                    values.push(if op == 0 { f.pack(pop(ty)) } else { ty.zero() });
                }
                values.reverse();
                values
            }
            6..=8 => {
                let field = m.array_field(index)?;
                let ty = field.ty.storage(&m.types);
                let len = if op == 8 { count as usize } else { super::as_i32(pop(ValType::I32)) as u32 as usize };
                let mut values = self.allocate(len, limits, fuel)?;
                if op == 8 {
                    for _ in 0..len { values.push(field.pack(pop(ty))); }
                    values.reverse();
                } else {
                    values.resize(len, if op == 6 { field.pack(pop(ty)) } else { ty.zero() });
                }
                values
            }
            26 | 27 => {
                let Val::ExternRef(Some(id)) = pop(ValType::ExternRef) else { return Ok(Val::ExternRef(None)) };
                return if op == 26 { self.internalize(id, limits) } else { self.externalize(id, limits) };
            }
            28 => return Ok(Val::ExternRef(Some(I31_TAG | super::as_i32(pop(ValType::I32)) as u32))),
            _ => unreachable!(),
        };
        self.aggregate(m, index, values, limits)
    }

    fn fields(&mut self, id: u32) -> Result<&mut [Val]> {
        self.objects.get_mut(&id).ok_or(HostException)?.fields()
    }

    fn copy(&mut self, to: u32, dst: usize, from: u32, src: usize, len: usize, fuel: &mut u64) -> Result<()> {
        if to == from {
            let array = self.fields(to)?;
            let source = region(src, len, array.len(), ArrayOutOfBounds)?;
            region(dst, len, array.len(), ArrayOutOfBounds)?;
            charge(fuel, len as u64)?;
            array.copy_within(source, dst);
        } else {
            let [a, b] = self.objects.get_disjoint_mut([&to, &from]);
            let (out, input) = (a.ok_or(HostException)?.fields()?, b.ok_or(HostException)?.fields()?);
            let dest = region(dst, len, out.len(), ArrayOutOfBounds)?;
            let source = region(src, len, input.len(), ArrayOutOfBounds)?;
            charge(fuel, len as u64)?;
            out[dest].copy_from_slice(&input[source]);
        }
        Ok(())
    }
}

impl Field {
    fn pack(self, value: Val) -> Val {
        match (self.packed, value) {
            (Some(8), Val::I32(n)) => Val::I32(n & 255),
            (Some(16), Val::I32(n)) => Val::I32(n & 65535),
            _ => value,
        }
    }

    fn read(self, value: Val, signed: bool) -> Val {
        match (signed, self.packed, value) {
            (true, Some(8), Val::I32(n)) => Val::I32(n as i8 as i32),
            (true, Some(16), Val::I32(n)) => Val::I32(n as i16 as i32),
            _ => value,
        }
    }

    fn data_width(self) -> usize {
        match (self.packed, self.ty) {
            (Some(n), _) => n as usize / 8,
            (_, Type::I32 | Type::F32) => 4,
            (_, Type::I64 | Type::F64) => 8,
            (_, Type::V128) => 16,
            _ => unreachable!(),
        }
    }

    fn decode(self, bytes: &[u8]) -> Val {
        match (self.packed, self.ty) {
            (Some(8), _) => Val::I32(i32::from(bytes[0])),
            (Some(16), _) => Val::I32(i32::from(u16::from_le_bytes(bytes.try_into().unwrap()))),
            (_, Type::I32) => Val::I32(i32::from_le_bytes(bytes.try_into().unwrap())),
            (_, Type::I64) => Val::I64(i64::from_le_bytes(bytes.try_into().unwrap())),
            (_, Type::F32) => Val::F32(f32::from_le_bytes(bytes.try_into().unwrap())),
            (_, Type::F64) => Val::F64(f64::from_le_bytes(bytes.try_into().unwrap())),
            (_, Type::V128) => Val::V128(bytes.try_into().unwrap()),
            _ => unreachable!(),
        }
    }
}

fn array_ref(s: &mut FlatStack) -> Result<u32> {
    let Val::ExternRef(Some(id)) = s.pop(ValType::ExternRef) else { return Err(NullArray.into()) };
    Ok(id)
}

pub(super) fn execute(s: &mut FlatStack, inst: &WasmInstance, heap: &mut GcHeap, limits: WasmLimits,
    fuel: &mut u64, op: u8, a: u32, b: u32) -> Result<()> {
    let m = &inst.module;
    match op {
        0 | 1 | 6..=8 | 26..=28 => {
            let v = heap.construct(m, |ty| s.pop(ty), op, a, b, limits, fuel)?;
            s.push(v);
        }
        2..=5 => {
            let field = m.struct_fields(a)?[b as usize];
            let value = (op == 5).then(|| field.pack(s.pop(field.ty.storage(&m.types))));
            let Val::ExternRef(Some(id)) = s.pop(ValType::ExternRef) else { return Err(NullStruct.into()) };
            let slot = heap.fields(id)?.get_mut(b as usize).ok_or(HostException)?;
            if let Some(v) = value { *slot = v; } else { s.push(field.read(*slot, op == 3)); }
        }
        11..=14 => {
            let field = m.array_field(a)?;
            let value = (op == 14).then(|| field.pack(s.pop(field.ty.storage(&m.types))));
            let idx = s.n();
            let slot = heap.fields(array_ref(s)?)?.get_mut(idx).ok_or(ArrayOutOfBounds)?;
            if let Some(v) = value { *slot = v; } else { s.push(field.read(*slot, op == 12)); }
        }
        15 => {
            let len = heap.fields(array_ref(s)?)?.len();
            s.words.push(len as u64);
        }
        16 => {
            let field = m.array_field(a)?;
            let len = s.n();
            let value = field.pack(s.pop(field.ty.storage(&m.types)));
            let dst = s.n();
            let array = heap.fields(array_ref(s)?)?;
            let dest = region(dst, len, array.len(), ArrayOutOfBounds)?;
            charge(fuel, len as u64)?;
            array[dest].fill(value);
        }
        17 => {
            let (len, src, from) = (s.n(), s.n(), array_ref(s)?);
            let (dst, to) = (s.n(), array_ref(s)?);
            heap.copy(to, dst, from, src, len, fuel)?;
        }
        9 | 10 | 18 | 19 => {
            let field = m.array_field(a)?;
            let (len, src) = (s.n(), s.n());
            let dest = if op >= 18 {
                let (dst, id) = (s.n(), array_ref(s)?);
                Some((id, region(dst, len, heap.fields(id)?.len(), ArrayOutOfBounds)?))
            } else { None };
            let (data, elems) = if op == 9 || op == 18 {
                let bytes = inst.data_segment(b as usize);
                let size = len.checked_mul(field.data_width()).ok_or(MemoryOutOfBounds)?;
                (Some(&bytes[region(src, size, bytes.len(), MemoryOutOfBounds)?]), None)
            } else {
                let vals = inst.elements[b as usize].as_deref().unwrap_or_default();
                (None, Some(&vals[region(src, len, vals.len(), TableOutOfBounds)?]))
            };
            let mut values = Vec::new();
            let out = if let Some((id, range)) = dest {
                charge(fuel, len as u64)?;
                &mut heap.fields(id)?[range]
            } else {
                values = heap.allocate(len, limits, fuel)?;
                values.resize(len, Val::I32(0));
                &mut values[..]
            };
            if let Some(data) = data {
                for (v, chunk) in out.iter_mut().zip(data.chunks_exact(field.data_width())) { *v = field.decode(chunk); }
            } else if let Some(elems) = elems {
                out.copy_from_slice(elems);
            }
            if op < 18 { s.push(heap.aggregate(m, a, values, limits)?); }
        }
        29 | 30 => {
            let Val::ExternRef(Some(id)) = s.pop(ValType::ExternRef) else { return Err(NullI31.into()) };
            let bits = id << 1;
            s.words.push(u64::from(if op == 29 { (bits as i32 >> 1) as u32 } else { bits >> 1 }));
        }
        _ => unreachable!(),
    }
    Ok(())
}

impl WasmStore {
    pub fn gc_stats(&self) -> GcStats {
        GcStats { live: self.gc.objects.len(), bytes: self.gc.bytes, collected: self.gc.collected }
    }

    /// Undo Wasm conversion wrappers at the JS boundary without exposing arena
    /// addresses as JS object IDs.
    pub fn host_reference(&self, id: u32) -> Val {
        match self.gc.objects.get(&id) {
            Some(Object::External(inner) | Object::Host(inner)) => Val::ExternRef(Some(*inner)),
            _ => Val::ExternRef(Some(id)),
        }
    }

    pub fn trace_host_references(&self, roots: impl IntoIterator<Item=Val>, seen: &mut HashSet<u32>,
        visit: impl FnMut(Val)) {
        self.gc.walk(roots, seen, visit);
    }

    /// Include every reference held by the embedder and suspended invocations.
    /// Globals, tables and passive element segments are implicit store roots.
    pub fn collect_garbage(&mut self, roots: &[Val]) {
        if self.gc.objects.is_empty() { return; }
        let mut live = HashSet::new();
        let roots = roots.iter().copied()
            .chain(self.globals.values_mut().map(|g| g.value))
            .chain(self.tables.values_mut().flat_map(|t| t.elements.iter().copied()))
            .chain(self.instances.values_mut().flat_map(|i| i.element_references()));
        self.gc.walk(roots, &mut live, |_| {});
        self.sweep_traced(&live);
    }

    /// During host sweep the mark phase is complete. Use the transitive set
    /// accumulated by trace_host_references for *all* live roots, including
    /// live globals, tables, instances, suspended calls and JS wrappers.
    pub fn sweep_traced(&mut self, live: &HashSet<u32>) {
        self.gc.free.truncate(self.gc.available());
        self.gc.objects.retain(|id, obj| {
            if live.contains(id) { return true; }
            self.gc.free.push(*id);
            self.gc.bytes -= obj.bytes();
            self.gc.collected += 1;
            false
        });
        // Amortize scans over allocation proportional to the retained heap.
        let remaining = self.limits.max_gc_bytes.saturating_sub(self.gc.bytes);
        self.gc.next_collection = self.gc.bytes.saturating_add(self.gc.bytes.max(256 << 10).min(remaining / 2));
    }
}
