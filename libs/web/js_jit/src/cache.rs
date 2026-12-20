//! One cache per backend, hence one immutable Options (including detected
//! CPU features), host ABI and helper table. Images never leave this process.
//! The pool owns executable memory. Evicting an image cannot unmap a frame.
use crate::verify::Layout;
use makepad_js::bytecode::FunctionBytecode;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// Bound the extra, non-executable copy independently of each VM's heap
/// budget. Oversized bodies can still execute without being cached.
const CACHE_BYTES: usize = 16 << 20;

pub(super) struct Image {
    pub layout: Arc<Layout>,
    pub bytes: Box<[u8]>,
    pub frame_bytes: u32,
    pub spec: Option<crate::lower::tier2::Spec>,
}

impl Image {
    fn size(&self) -> usize {
        self.spec.as_ref().map_or(0, |s| s.bytes()) + self.layout.retained_bytes() + self.bytes.len() + size_of::<Layout>() + size_of::<Self>()
    }
}

#[derive(Default)]
pub(super) struct Cache {
    clock: u64,
    entries: HashMap<u64, Entry>,
    by_age: BTreeSet<(u64, u64)>,
    pub bytes: usize,
}

struct Entry {
    image: Arc<Image>,
    age: u64,
    indexed: u64,
}

impl Cache {
    pub fn contains(&self, hash: u64, code: &FunctionBytecode) -> bool {
        self.entries.get(&hash).is_some_and(|e| e.image.spec.is_none() && e.image.layout.matches(code))
    }

    pub fn get(&mut self, hash: u64, code: &FunctionBytecode) -> Option<Arc<Image>> {
        self.get_specialized(hash, code, None)
    }

    pub fn get_specialized(&mut self, hash: u64, code: &FunctionBytecode,
        spec: Option<&crate::lower::tier2::Spec>) -> Option<Arc<Image>>
    {
        let entry = self.entries.get_mut(&hash)?;
        let image = &entry.image;
        if image.spec.as_ref() != spec { return None; }
        if !image.layout.matches(code) { return None; }
        // The index is a lower bound. Only eviction needs exact LRU order.
        self.clock += 1;
        entry.age = self.clock;
        Some(image.clone())
    }

    pub fn insert(&mut self, hash: u64, image: Arc<Image>) {
        self.insert_with_limit(hash, image, CACHE_BYTES);
    }

    fn insert_with_limit(&mut self, hash: u64, image: Arc<Image>, limit: usize) {
        let size = image.size();
        if size > limit { return; }
        if let Some(old) = self.entries.remove(&hash) {
            self.by_age.remove(&(old.indexed, hash));
            self.bytes -= old.image.size();
        }
        while self.bytes > limit - size {
            let (_, oldest) = self.by_age.pop_first().expect("nonempty code cache");
            let entry = self.entries.get_mut(&oldest).expect("LRU entry");
            if entry.age != entry.indexed {
                entry.indexed = entry.age;
                self.by_age.insert((entry.age, oldest));
                continue;
            }
            self.bytes -= self.entries.remove(&oldest).unwrap().image.size();
        }
        self.clock += 1;
        self.bytes += size;
        self.entries.insert(hash, Entry { image, age: self.clock, indexed: self.clock });
        self.by_age.insert((self.clock, hash));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_js::JsRuntime;

    #[test]
    fn collisions_require_exact_layout_and_eviction_respects_recent_hits() {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval("function a(o){return o.length} function b(o){return o.other}", "keys.js").unwrap();
        let [a, b] = ["a", "b"].map(|name| rt.get_global(name).as_obj().unwrap());
        rt.with_context(None, |cx| {
            let [a, b] = [a, b].map(|f| cx.vm.heap.func(cx.vm.closure_func(f).unwrap()).clone());
            assert_eq!(a.ops, b.ops);
            let image = Arc::new(Image {
                layout: Arc::new(Layout::verify(&a).unwrap().0),
                bytes: Box::default(),
                frame_bytes: 0,
                spec: None,
            });
            let limit = image.size() * 2;
            let mut cache = Cache::default();
            cache.insert_with_limit(1, image.clone(), limit);
            cache.insert_with_limit(2, image.clone(), limit);
            assert!(cache.get(1, &a).is_some());
            assert!(cache.get(2, &b).is_none());
            cache.insert_with_limit(3, image, limit);
            assert!(cache.get(2, &a).is_none());
            assert!(cache.get(1, &a).is_some() && cache.get(3, &a).is_some());
            assert_eq!(cache.bytes, limit);
            Ok(())
        }).unwrap();
    }
}
