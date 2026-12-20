use crate::{Val, ValType, V128};
use std::borrow::Cow;

const SCALAR: u8 = 0;
const VECTOR: u8 = 1;
const FUNC_REF: u8 = 2;
const EXTERN_REF: u8 = 3;

/// Words include caller operands, parameters and declared locals. Each vector
/// slot owns one payload in slot order. Trailing scalar tags are implicit, so a
/// scalar-only invocation touches only the word allocation in its hot loop.
#[derive(Default)]
pub(super) struct FlatStack {
    pub(super) words: Vec<u64>,
    pub(super) wide: Vec<V128>,
    tags: Vec<u8>,
}

impl FlatStack {
    pub(super) fn reserve(&mut self, slots: usize, tagged: bool, vectors: bool) -> crate::Result<()> {
        use crate::TrapKind::CallStackExhausted;
        self.words.try_reserve(slots.saturating_sub(self.words.len())).map_err(|_| CallStackExhausted)?;
        if tagged { self.tags.try_reserve(slots.saturating_sub(self.tags.len())).map_err(|_| CallStackExhausted)?; }
        if vectors { self.wide.try_reserve(slots.saturating_sub(self.wide.len())).map_err(|_| CallStackExhausted)?; }
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.words.clear();
        self.tags.clear();
        self.wide.clear();
    }

    fn tag(&self, slot: usize) -> u8 { self.tags.get(slot).copied().unwrap_or(SCALAR) }

    fn mark(&mut self, slot: usize, tag: u8) {
        if let Some(old) = self.tags.get_mut(slot) {
            *old = tag;
        } else {
            self.tags.resize(slot, SCALAR);
            self.tags.push(tag);
        }
    }

    pub(super) fn replace_address_with_vector(&mut self, value: V128) {
        let slot = self.words.len() - 1;
        self.mark(slot, VECTOR);
        self.words[slot] = self.wide.len() as u64;
        self.wide.push(value);
    }

    pub(super) fn push_vector(&mut self, value: V128) {
        self.mark(self.words.len(), VECTOR);
        self.words.push(self.wide.len() as u64);
        self.wide.push(value);
    }

    pub(super) fn push(&mut self, value: Val) {
        let w = match value {
            Val::I32(n) => n as u32 as u64,
            Val::I64(n) => n as u64,
            Val::F32(n) => n.to_bits() as u64,
            Val::F64(n) => n.to_bits(),
            Val::V128(v) => return self.push_vector(v),
            Val::FuncRef(Some(f)) => { self.mark(self.words.len(), FUNC_REF); f as u64 }
            Val::ExternRef(Some(r)) => { self.mark(self.words.len(), EXTERN_REF); u64::from(r) }
            // Null has no referent. Its declared type recovers the appropriate Val
            // at a host boundary, leaving every address representable as a live ref.
            Val::FuncRef(None) | Val::ExternRef(None) => 0,
        };
        self.words.push(w);
    }

    fn value(&self, slot: usize, ty: ValType) -> Val {
        let w = self.words[slot];
        match ty {
            ValType::I32 => Val::I32(w as i32), ValType::I64 => Val::I64(w as i64),
            ValType::F32 => Val::F32(f32::from_bits(w as u32)), ValType::F64 => Val::F64(f64::from_bits(w)),
            ValType::V128 => Val::V128(self.wide[w as usize]),
            ValType::FuncRef => Val::FuncRef((self.tag(slot) == FUNC_REF).then_some(w as usize)),
            ValType::ExternRef => Val::ExternRef((self.tag(slot) == EXTERN_REF).then_some(w as u32)),
        }
    }

    pub(super) fn pop_bits(&mut self) -> u64 {
        let w = self.words.pop().unwrap();
        // Retain zero-filled tag slots for the next trip round a vector loop.
        if let Some(tag) = self.tags.get_mut(self.words.len()) { *tag = SCALAR; }
        w
    }

    // The validator proves this slot is scalar. Only trailing zero tags can
    // outlive their word, and the next tagged push resets that suffix.
    #[inline]
    pub(super) fn pop_scalar(&mut self) -> u64 { self.words.pop().unwrap() }
    // i32 words are zero extended. An i64 that does not fit on a 32-bit host
    // must fail the subsequent bounds check, never wrap into an allocation.
    #[inline]
    pub(super) fn n(&mut self) -> usize { usize::try_from(self.pop_scalar()).unwrap_or(usize::MAX) }

    pub(super) fn ref_is_null(&self) -> bool { self.tag(self.words.len() - 1) == SCALAR }

    pub(super) fn pop_ref_is_null(&mut self) -> bool {
        let null = self.ref_is_null();
        self.pop_bits();
        null
    }

    pub(super) fn drop_slot(&mut self) {
        if self.tag(self.words.len() - 1) == VECTOR { self.wide.pop(); }
        self.pop_bits();
    }

    pub(super) fn pop(&mut self, ty: ValType) -> Val {
        let v = self.value(self.words.len() - 1, ty);
        self.drop_slot();
        v
    }

    fn values<'a>(&'a self, types: &'a [ValType]) -> impl Iterator<Item = Val> + 'a {
        let base = self.words.len() - types.len();
        types.iter().enumerate().map(move |(i, &ty)| self.value(base + i, ty))
    }

    pub(super) fn peek_values(&self, types: &[ValType]) -> Vec<Val> {
        self.values(types).collect()
    }

    pub(super) fn call_args<'a>(&self, types: &[ValType], scratch: &'a mut [Val]) -> Cow<'a, [Val]> {
        let Some(args) = scratch.get_mut(..types.len()) else { return Cow::Owned(self.peek_values(types)) };
        for (dst, val) in args.iter_mut().zip(self.values(types)) { *dst = val; }
        Cow::Borrowed(args)
    }

    pub(super) fn take_values(&mut self, types: &[ValType]) -> Vec<Val> {
        let base = self.words.len() - types.len();
        let values = self.peek_values(types);
        self.wide.truncate(self.wide_base(base));
        self.words.truncate(base);
        self.tags.truncate(base);
        values
    }

    /// The first vector at or above this word slot, or the end of the vector stack.
    pub(super) fn wide_base(&self, base: usize) -> usize {
        self.tags.get(base..).and_then(|tags| tags.iter().position(|&t| t == VECTOR))
            .map_or(self.wide.len(), |i| self.words[base + i] as usize)
    }

    pub(super) fn local_ref(&mut self, op: u8, slot: usize) {
        if op == 0x20 {
            let tag = self.tag(slot);
            if tag != SCALAR { self.mark(self.words.len(), tag); }
            self.words.push(self.words[slot]);
        } else {
            let tag = self.tag(self.words.len() - 1);
            if self.tag(slot) != tag { self.tags[slot] = tag; }
            self.words[slot] = *self.words.last().unwrap();
            if op == 0x21 { self.pop_bits(); }
        }
    }

    pub(super) fn local_vector(&mut self, op: u8, slot: usize) {
        let index = self.words[slot] as usize;
        match op {
            0x20 => self.push_vector(self.wide[index]),
            0x21 => { self.pop_bits(); self.wide[index] = self.wide.pop().unwrap(); }
            _ => self.wide[index] = *self.wide.last().unwrap(),
        }
    }

    /// The common single scalar return needs no tag scan or variable-size copy.
    #[inline]
    pub(super) fn return_word(&mut self, base: usize, wide_base: usize) {
        self.words[base] = *self.words.last().unwrap();
        self.words.truncate(base + 1);
        self.tags.truncate(base);
        self.wide.truncate(wide_base);
    }

    pub(super) fn keep(&mut self, base: usize, arity: usize, wide_base: Option<usize>) {
        self.tags.truncate(self.words.len());
        let first = self.words.len() - arity;
        if base == first { return; }
        if !self.wide.is_empty() {
            let from = self.wide_base(first);
            let to = wide_base.unwrap_or_else(|| self.wide_base(base));
            if to != from {
                self.wide.copy_within(from.., to);
                self.wide.truncate(self.wide.len() - (from - to));
                for (i, &tag) in self.tags.get(first..).unwrap_or_default().iter().enumerate() {
                    if tag == VECTOR { self.words[first + i] -= (from - to) as u64; }
                }
            }
        }
        match arity {
            0 => {}
            1 => self.words[base] = self.words[first],
            _ => self.words.copy_within(first.., base),
        }
        self.words.truncate(base + arity);
        if first < self.tags.len() {
            self.tags.copy_within(first.., base);
            self.tags.truncate(self.tags.len() - (first - base));
        } else {
            self.tags.truncate(base);
        }
    }

    pub(super) fn visit_references(&self, mut visit: impl FnMut(Val)) {
        for (&tag, &w) in self.tags.iter().zip(&self.words) {
            match tag {
                FUNC_REF => visit(Val::FuncRef(Some(w as usize))),
                EXTERN_REF => visit(Val::ExternRef(Some(w as u32))),
                _ => {}
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use crate::{compile, wast, ExternVal, FuncType, Invocation, Step, Val, WasmLimits, WasmStore};
    use std::sync::Arc;

    #[test]
    fn suspended_calls_own_their_buffers_until_drop() {
        let bytes = wast::wat_to_wasm(r#"(module (import "m" "host" (func $host))
            (func (param v128 externref) (result v128 externref)
                local.get 0 local.get 1 call $host))"#).unwrap();
        let mut store = WasmStore::new(WasmLimits { max_call_depth: 4, max_value_stack: 16, ..WasmLimits::default() });
        let host = store.add_host_func(FuncType::default(), 1);
        let module = compile(&bytes, store.limits).unwrap();
        let id = store.instantiate(Arc::new(module), &[ExternVal::Func(host)]).unwrap();
        let addr = store.instances[id].funcs[1];
        let args = [Val::V128([5; 16]), Val::ExternRef(Some(42))];
        let mut outer = Invocation::new(&store, addr, &args).unwrap();
        let mut inner = Invocation::new(&store, addr, &args).unwrap();
        let mut fuel = 50;
        for call in [&mut outer, &mut inner] {
            assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Ok(Step::Host { id: 1, .. })));
        }
        let buffers = |c: &Invocation| (c.frames.as_ptr(), c.stack.words.as_ptr(), c.stack.tags.as_ptr(), c.stack.wide.as_ptr());
        let reusable = buffers(&inner);
        drop(inner);
        let next = Invocation::new(&store, addr, &[Val::V128([0; 16]), Val::ExternRef(None)]).unwrap();
        assert_eq!(buffers(&next), reusable);
        assert!(next.frames.is_empty());
        assert_eq!(next.stack.wide.len(), 1);
        next.visit_references(|_| panic!("stale reference"));
        outer.resume(&[]).unwrap();
        assert!(matches!(outer.run(&mut store, &mut fuel, |_| true), Ok(Step::Done(v)) if v == args));
    }

    #[test]
    fn recursive_calls_reuse_all_four_stack_allocations() {
        // f(n, vector, ref) returns vector after passing all three parameters through n calls.
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        bytes.extend([1,8,1,0x60,3,0x7f,0x7b,0x6f,1,0x7b, 3,2,1,0]);
        let body = [0, 0x20,0, 0x45, 4,0x7b, 0x20,1, 5, 0x20,0, 0x41,1, 0x6b,
            0x20,1, 0x20,2, 0x10,0, 11,11];
        bytes.extend([10, body.len() as u8 + 2, 1, body.len() as u8]);
        bytes.extend(body);
        let mut store = WasmStore::default();
        let module = compile(&bytes, WasmLimits::default()).unwrap();
        let id = store.instantiate(Arc::new(module), &[]).unwrap();
        let vector = Val::V128([23; 16]);
        let args = [Val::I32(12), vector, Val::ExternRef(Some(17))];
        let mut call = Invocation::new(&store, store.instances[id].funcs[0], &args).unwrap();
        let capacities = |c: &Invocation| [c.frames.capacity(), c.stack.words.capacity(),
            c.stack.tags.capacity(), c.stack.wide.capacity()];
        let initial = capacities(&call);
        let mut fuel = 500;
        assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Ok(Step::Done(v)) if v == [vector]));
        assert_eq!(call.frames.len(), 13, "the entire depth of the call chain was exercised");
        assert_eq!(capacities(&call), initial);
    }
}
