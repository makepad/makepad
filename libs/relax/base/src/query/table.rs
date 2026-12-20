use super::{next_id, DepNodeIndex, Fingerprint, QueryEngine, QueryError, QueryId};
use super::dep_graph::{hash, IndexTable};
use crate::CachePadded;
use std::hash::Hash;
use std::sync::{OnceLock, RwLock};

const SHARDS: usize = 32;

/// Values dropped by `retire` and recomputed by a later `get` (a green node whose value was retired).
pub static RETIRED_VALUES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static RECOMPUTED_VALUES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Slot<K, V> {
    key: K,
    value: Option<V>,
    verified_at: u64,
    // Offline reads all share the empty dependency.
    node: DepNodeIndex,
}

struct Shard<K, V> {
    keys: IndexTable,
    slots: Vec<Slot<K, V>>,
}

/// A per-kind key interner, value cache and handle to in-progress state. Hits need
/// only a shared shard lock. Values should be cheap to clone (ids or Arc handles).
/// rustc_middle/src/query/caches.rs:16,42 separates typed values from dep-node indices;
/// rustc_middle/src/query/plumbing.rs:79 associates each query with its cache/state.
///
/// A table binds permanently to its first engine and exclusively owns its kind.
/// `new` is const so concrete queries can own static tables without generated code.
/// Key/value hashing functions must encode stable semantic identities with Sip128;
/// ordinary Hash is used only for the in-memory shard and interner.
/// Every call for a kind must use the same provider semantics and force dispatcher.
pub struct QueryTable<K, V> {
    kind: u16,
    key_fingerprint: fn(&K) -> Fingerprint,
    value_fingerprint: fn(&V) -> Fingerprint,
    owner: OnceLock<Result<u64, QueryError>>,
    shards: OnceLock<Vec<CachePadded<RwLock<Shard<K, V>>>>>,
}

impl<K: Hash + Eq + Clone, V: Clone> QueryTable<K, V> {
    pub const fn new(kind: u16, key_fingerprint: fn(&K) -> Fingerprint, value_fingerprint: fn(&V) -> Fingerprint) -> Self {
        Self { kind, key_fingerprint, value_fingerprint, owner: OnceLock::new(), shards: OnceLock::new() }
    }

    fn bind(&self, engine: &QueryEngine) -> Result<(), QueryError> {
        let owner = self.owner.get_or_init(|| {
            engine.claim_kind(self.kind, next_id())?;
            Ok(engine.id)
        });
        match owner {
            Ok(id) if *id == engine.id => Ok(()),
            Ok(_) => Err(QueryError::WrongEngine),
            Err(error) => Err(error.clone()),
        }
    }

    fn shards(&self) -> &[CachePadded<RwLock<Shard<K, V>>>] {
        self.shards.get_or_init(|| {
            let mut shards = Vec::with_capacity(SHARDS);
            for _ in 0..SHARDS {
                shards.push(CachePadded::new(RwLock::new(Shard { keys: IndexTable::default(), slots: Vec::new() })));
            }
            shards
        })
    }

    fn shard(hash: u64) -> usize { (hash >> 40) as usize % SHARDS }

    /// rustc_middle/src/query/caches.rs:31: inspect completed query entries.
    /// The callback must not enter this table while its shard is read-locked.
    pub fn for_each(&self, f: &mut dyn FnMut(&K, &V, DepNodeIndex)) {
        for shard in self.shards() {
            let shard = shard.read().unwrap_or_else(|e| e.into_inner());
            for slot in &shard.slots {
                if let Some(value) = &slot.value { f(&slot.key, value, slot.node); }
            }
        }
    }

    /// memory report: (slots, bytes) with `deep` per completed value
    pub fn mem_stats(&self, deep: &dyn Fn(&K, &V) -> usize) -> (usize, usize) {
        let (mut n, mut b) = (0usize, 0usize);
        for shard in self.shards() {
            let shard = shard.read().unwrap_or_else(|e| e.into_inner());
            n += shard.slots.len();
            b += shard.slots.capacity() * std::mem::size_of::<Slot<K, V>>() + shard.keys.bytes();
            for s in &shard.slots { b += s.value.as_ref().map_or(0, |v| deep(&s.key, v)); }
        }
        (n, b)
    }

    /// Recover an interned key for the context's kind-dispatching force function.
    pub fn key(&self, index: u32) -> Option<K> {
        let shard = &self.shards()[index as usize % SHARDS];
        let shard = shard.read().unwrap_or_else(|e| e.into_inner());
        Some(shard.slots.get(index as usize / SHARDS)?.key.clone())
    }

    /// The completed value of `key` at the engine's current revision, if one is held; nothing is
    /// computed and no read is recorded (a caller outside any query asking only whether the work
    /// is done already).
    pub fn peek(&self, engine: &QueryEngine, key: &K) -> Option<V> {
        let h = hash(key);
        let shard = self.shards()[Self::shard(h)].read().unwrap_or_else(|e| e.into_inner());
        let slot = &shard.slots[shard.find(h, key).ok()? as usize];
        if slot.verified_at != engine.revision() { return None; }
        slot.value.clone()
    }

    pub fn query_id(&self, key: &K) -> Option<QueryId> {
        let h = hash(key);
        let shard_index = Self::shard(h);
        let shard = self.shards()[shard_index].read().unwrap_or_else(|e| e.into_inner());
        let slot = shard.find(h, key).ok()?;
        Some(QueryId { kind: self.kind, key: slot * SHARDS as u32 + shard_index as u32 })
    }

    pub fn get(
        &self,
        engine: &QueryEngine,
        key: K,
        compute: &mut dyn FnMut(K) -> Result<V, QueryError>,
        force: &dyn Fn(QueryId) -> Result<(), QueryError>,
    ) -> Result<V, QueryError> {
        self.bind(engine)?;
        let h = hash(&key);
        let shard_index = Self::shard(h);
        let id = |index: u32| {
            let key = index.checked_mul(SHARDS as u32).and_then(|v| v.checked_add(shard_index as u32)).expect("query key limit");
            QueryId { kind: self.kind, key }
        };
        let shard_lock = &self.shards()[shard_index];
        let found = {
            let shard = shard_lock.read().unwrap_or_else(|e| e.into_inner());
            match shard.find(h, &key) {
                Ok(slot_index) => {
                    let slot = &shard.slots[slot_index as usize];
                    if slot.verified_at == engine.revision() {
                        if let Some(value) = slot.value.as_ref() {
                            let value = value.clone();
                            engine.read_index(slot.node);
                            return Ok(value);
                        }
                    }
                    Some((slot_index, slot.node))
                }
                Err(_) => None,
            }
        };
        let (slot_index, node) = match found {
            Some(found) => found,
            None => {
                let fingerprint = engine.incremental.then(|| (self.key_fingerprint)(&key));
                let mut shard = shard_lock.write().unwrap_or_else(|e| e.into_inner());
                match shard.find(h, &key) {
                    Ok(index) => (index, shard.slots[index as usize].node),
                    Err(bucket) => {
                        let index = u32::try_from(shard.slots.len()).expect("query key limit");
                        let node = match fingerprint {
                            Some(fp) => engine.intern(id(index), fp, false)?,
                            None => engine.empty_anon(),
                        };
                        shard.slots.push(Slot { key: key.clone(), value: None, verified_at: 0, node });
                        shard.index(bucket, index, h);
                        (index, node)
                    }
                }
            }
        };
        engine.with_task(
            id(slot_index), node,
            &mut || {
                // A competing provider may have completed between our shard
                // miss and winning this job. Offline the slot alone records it.
                if !engine.incremental {
                    let shard = shard_lock.read().unwrap_or_else(|e| e.into_inner());
                    let slot = &shard.slots[slot_index as usize];
                    if slot.verified_at == engine.revision() && slot.value.is_some() { return Ok(Fingerprint::default()); }
                }
                let value = compute(key.clone())?;
                let fingerprint = if engine.incremental { (self.value_fingerprint)(&value) } else { Fingerprint::default() };
                let mut shard = shard_lock.write().unwrap_or_else(|e| e.into_inner());
                let slot = &mut shard.slots[slot_index as usize];
                slot.value = Some(value);
                if !engine.incremental { slot.verified_at = engine.revision(); }
                Ok(fingerprint)
            },
            force,
        )?;
        let value = if !engine.incremental {
            shard_lock.read().unwrap_or_else(|e| e.into_inner()).slots[slot_index as usize].value.clone()
        } else {
            let mut shard = shard_lock.write().unwrap_or_else(|e| e.into_inner());
            let slot = &mut shard.slots[slot_index as usize];
            slot.verified_at = engine.revision();
            slot.value.clone()
        };
        // A retired value (`retire`) on a green node: the node's fingerprint stands, the value is
        // derived again from the same provider (its reads join the caller's, a superset).
        let value = match value {
            Some(value) => value,
            None => {
                let value = compute(key.clone())?;
                RECOMPUTED_VALUES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                shard_lock.write().unwrap_or_else(|e| e.into_inner()).slots[slot_index as usize].value = Some(value.clone());
                value
            }
        };
        engine.read_index(node);
        Ok(value)
    }

    /// Drop the completed values `keep` does not want; the nodes stay green and `get` derives a
    /// dropped value again on demand. Returns how many were dropped.
    pub fn retire(&self, keep: &dyn Fn(&K, &V) -> bool) -> usize {
        self.retire_values(keep, |_| {})
    }

    /// Between offline waves an evicted value must go back through the job
    /// table. Otherwise every worker that hits the green node with no value
    /// can independently re-run the same provider.
    pub fn retire_between_waves(&self, engine: &mut QueryEngine, keep: &dyn Fn(&K, &V) -> bool) -> usize {
        if engine.incremental { return self.retire(keep); }
        self.bind(engine).expect("retiring a table in its owning engine");
        let state = engine.state.get_mut().unwrap_or_else(|e| e.into_inner());
        self.retire_values(keep, |index| {
            if Some(&index) != engine.empty_anon.get() { state.graph.set_revision(index, false, 0); }
        })
    }

    fn retire_values(&self, keep: &dyn Fn(&K, &V) -> bool, mut retired: impl FnMut(DepNodeIndex)) -> usize {
        let mut n = 0;
        for shard in self.shards() {
            let mut shard = shard.write().unwrap_or_else(|e| e.into_inner());
            for slot in &mut shard.slots {
                if slot.value.as_ref().is_some_and(|v| !keep(&slot.key, v)) {
                    retired(slot.node);
                    slot.verified_at = 0;
                    slot.value = None;
                    n += 1;
                }
            }
        }
        RETIRED_VALUES.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        n
    }

    /// Reclaim the keys as well for private caches whose callers hold no
    /// QueryIds across offline waves. Preserve IDs referenced by errors or
    /// by nodes created before the engine switched to one-shot compilation.
    pub fn compact_between_waves(&mut self, engine: &mut QueryEngine, keep: &dyn Fn(&K, &V) -> bool) -> usize {
        let n = self.retire_between_waves(engine, keep);
        if engine.incremental { return n; }
        let state = engine.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if !state.graph.errors.is_empty() { return n; }
        let Some(shards) = self.shards.get_mut() else { return n };
        for shard in shards {
            let shard = shard.get_mut().unwrap_or_else(|e| e.into_inner());
            if shard.slots.iter().any(|s| Some(&s.node) != engine.empty_anon.get()) { continue; }
            let len = shard.slots.len();
            shard.slots.retain(|s| s.value.is_some());
            if shard.slots.len() == len { continue; }
            shard.slots.shrink_to_fit();
            shard.keys = IndexTable::default();
            for i in 0..shard.slots.len() {
                let key = &shard.slots[i].key;
                let h = hash(key);
                let bucket = shard.find(h, key).unwrap_err();
                shard.index(bucket, i as u32, h);
            }
        }
        n
    }
}

impl<K: Hash + Eq, V> Shard<K, V> {
    fn find(&self, h: u64, key: &K) -> Result<u32, usize> {
        self.keys.probe(h, |i| self.slots[i as usize].key == *key)
    }

    fn index(&mut self, bucket: usize, i: u32, h: u64) {
        self.keys.insert(bucket, i, h, |j| hash(&self.slots[j as usize].key));
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&RETIRED_VALUES, std::sync::atomic::AtomicU64::new(0));
    reset(&RECOMPUTED_VALUES, std::sync::atomic::AtomicU64::new(0));
}
