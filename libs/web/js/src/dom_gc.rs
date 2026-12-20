#![forbid(unsafe_code)]
//! Host edges live outside JS storage. An embedder can publish changed
//! wrappers at a minor collection. Without that contract we must still
//! trace its external edges, but never rescan the JS slots of clean owners.

use super::{BitSet, GcMarkItem, HostTraceHook, ObjId};

#[derive(Default)]
pub(super) struct Wrappers {
    live: Vec<ObjId>,
    new: Vec<ObjId>,
    queued: BitSet,
    pending: Vec<ObjId>,
}

impl Wrappers {
    pub(super) fn insert(&mut self, id: ObjId) {
        self.new.push(id);
    }

    pub(super) fn finish(&mut self, major: bool, marked: &BitSet) {
        if major { self.live.retain(|id| marked.get(id.0 as usize)); }
        self.live.extend(self.new.drain(..).filter(|id| marked.get(id.0 as usize)));
        for id in self.pending.drain(..) { self.queued.unset(id.0 as usize); }
    }

    pub(super) fn remember(&mut self, host: &mut dyn HostTraceHook, marked: &BitSet,
        work: &mut Vec<GcMarkItem>, dirty: impl Fn(ObjId) -> bool)
    {
        let mut enqueue = |id: ObjId| {
            let i = id.0 as usize;
            if marked.get(i) && !dirty(id) && !self.queued.get(i) {
                self.queued.set_grow(i);
                self.pending.push(id);
                work.push(GcMarkItem::Host(id));
            }
        };
        if !host.drain_remembered_wrappers(&mut enqueue) {
            for &id in &self.live { enqueue(id); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GcTracer, HostClassId};

    struct Host;
    impl HostTraceHook for Host {
        fn mark_host_roots(&mut self, _: &mut GcTracer<'_>) {}
        fn trace_host_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
        fn finalize_host_object(&mut self, _: HostClassId, _: u64) {}
        fn drain_remembered_wrappers(&mut self, visit: &mut dyn FnMut(ObjId)) -> bool {
            for id in [5, 5, 8, 99999] { visit(ObjId(id)); }
            true
        }
    }

    #[test]
    fn only_dirty_live_wrappers_are_queued_once() {
        let mut wrappers = Wrappers::default();
        let mut marked = BitSet::default();
        for i in 0..10_000 {
            wrappers.insert(ObjId(i));
            marked.set_grow(i as usize);
        }
        wrappers.finish(true, &marked);
        for _ in 0..2 {
            let mut work = Vec::new();
            wrappers.remember(&mut Host, &marked, &mut work, |id| id.0 == 8);
            assert!(matches!(work.as_slice(), [GcMarkItem::Host(ObjId(5))]));
            wrappers.finish(false, &marked);
        }
    }
}
