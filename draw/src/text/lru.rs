/// The recency order of a cache's keys: a doubly linked list over a slab, oldest
/// first. Moving an entry to the back is a relink, so a cache hit never allocates.
#[derive(Debug)]
pub(crate) struct LruList<K> {
    nodes: Vec<LruNode<K>>,
    free: Vec<u32>,
    oldest: u32,
    newest: u32,
    len: usize,
}

#[derive(Debug)]
struct LruNode<K> {
    prev: u32,
    next: u32,
    key: Option<K>,
}

const LRU_NONE: u32 = u32::MAX;

impl<K> Default for LruList<K> {
    fn default() -> Self {
        Self { nodes: Vec::new(), free: Vec::new(), oldest: LRU_NONE, newest: LRU_NONE, len: 0 }
    }
}

impl<K> LruList<K> {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn clear(&mut self) {
        self.nodes.clear();
        self.free.clear();
        self.oldest = LRU_NONE;
        self.newest = LRU_NONE;
        self.len = 0;
    }

    pub(crate) fn front(&self) -> Option<&K> {
        if self.len == 0 {
            return None;
        }
        self.nodes[self.oldest as usize].key.as_ref()
    }

    pub(crate) fn push_back(&mut self, key: K) -> u32 {
        let node = LruNode { prev: LRU_NONE, next: LRU_NONE, key: Some(key) };
        let slot = match self.free.pop() {
            Some(slot) => {
                self.nodes[slot as usize] = node;
                slot
            }
            None => {
                self.nodes.push(node);
                (self.nodes.len() - 1) as u32
            }
        };
        self.link_back(slot);
        self.len += 1;
        slot
    }

    fn link_back(&mut self, slot: u32) {
        let last = if self.len == 0 { LRU_NONE } else { self.newest };
        self.nodes[slot as usize].prev = last;
        self.nodes[slot as usize].next = LRU_NONE;
        if last == LRU_NONE {
            self.oldest = slot;
        } else {
            self.nodes[last as usize].next = slot;
        }
        self.newest = slot;
    }

    fn unlink(&mut self, slot: u32) {
        let (prev, next) = (self.nodes[slot as usize].prev, self.nodes[slot as usize].next);
        if prev == LRU_NONE {
            self.oldest = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == LRU_NONE {
            self.newest = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
    }

    /// Make `slot` the newest.
    pub(crate) fn touch(&mut self, slot: u32) {
        if self.len > 1 && self.newest != slot {
            self.unlink(slot);
            self.link_back(slot);
        }
    }

    pub(crate) fn remove(&mut self, slot: u32) {
        self.unlink(slot);
        self.nodes[slot as usize].key = None;
        self.free.push(slot);
        self.len -= 1;
    }

    pub(crate) fn pop_front(&mut self) -> Option<K> {
        if self.len == 0 {
            return None;
        }
        let slot = self.oldest;
        let key = self.nodes[slot as usize].key.take();
        self.remove(slot);
        key
    }
}
