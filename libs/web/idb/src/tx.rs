#![forbid(unsafe_code)]
use crate::engine::TransactionLease;
use crate::key::append_key;
use crate::storage_iface::{Transaction, View};
use crate::schema::CodecResult;
use crate::wire_codec::{index_value, load_value, pinned_value, release_value, replace_value};
use crate::{
    decode_key, decode_key_prefix, CursorDirection, CursorRow, DbMetadata,
    IdbBlob, IdbError, IdbKey, IdbKeyRange, IdbKvBackend, IdbLimits, IdbName, IdbValue, IndexMeta, KeyPath, StoreMeta,
};
use makepad_web_paged_store::{prefix_successor, Cursor as TreeCursor, Direction, WriteTx};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxMode {
    ReadOnly,
    ReadWrite,
    VersionChange,
}

/// What `complete` promises about a write transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// The system has the changes: they survive a crash of the browser, and reach the device soon after.
    #[default]
    Relaxed,
    /// The device has the changes: they survive a power loss too.
    Strict,
}

pub struct TransactionState {
    pub origin: String,
    pub db_name: IdbName,
    pub mode: TxMode,
    pub scope: Vec<IdbName>,
    pub active: bool,
    pub finished: bool,
    pub aborted: bool,
    pub meta_snapshot: DbMetadata,
    pub durability: Durability,
    /// Names and key paths this transaction added to the schema.
    schema_bytes: usize,
    pub(crate) limits: IdbLimits,
    // Release the writer and its quota reservation before starting the next transaction.
    pub(crate) storage: Transaction,
    lease: TransactionLease,
}

const DATA_PREFIX_LEN: usize = 1 + 8;
pub(crate) const INDEX_PREFIX_LEN: usize = DATA_PREFIX_LEN + 8;

pub(crate) fn data_prefix(store: u64) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(DATA_PREFIX_LEN);
    prefix.push(2);
    prefix.extend(store.to_be_bytes());
    prefix
}

fn indexes_prefix(store: u64) -> Vec<u8> {
    let mut prefix = Vec::with_capacity(INDEX_PREFIX_LEN);
    prefix.push(3);
    prefix.extend(store.to_be_bytes());
    prefix
}

pub(crate) fn index_prefix(store: u64, index: u64) -> Vec<u8> {
    let mut prefix = indexes_prefix(store);
    prefix.extend(index.to_be_bytes());
    prefix
}

fn scan_prefix(tx: &WriteTx<'_>, prefix: &[u8]) -> Result<TreeCursor, IdbError> {
    // All public IDB prefixes begin below 0xff and have a successor.
    Ok(tx.scan(Included(prefix), Excluded(&prefix_successor(prefix).unwrap()), Direction::Next)?)
}

fn drop_prefix(tx: &mut WriteTx<'_>, prefix: &[u8]) -> Result<(), IdbError> {
    let rows = scan_prefix(tx, prefix)?;
    let records = prefix[0] == 2;
    let mut cursor = if records { rows } else { rows.keys_only() };
    while let Some((key, bytes)) = cursor.next_row(tx)? {
        if records { release_value(tx, &bytes)?; }
        tx.delete(&key)?;
    }
    Ok(())
}

fn add_entries(
    tx: &mut WriteTx<'_>, index: &IndexMeta, entry: &mut Vec<u8>, value: &IdbValue, pk: &[u8],
    budget: usize, remaining: &mut usize,
) -> Result<(), IdbError> {
    for key in value.index_keys(&index.key_path, index.multi_entry, budget)? {
        entry.truncate(INDEX_PREFIX_LEN);
        append_key(entry, &key);
        // Every multiEntry key repeats the full primary key. Charge it before copying.
        let size = entry.len().saturating_add(pk.len());
        *remaining = remaining.checked_sub(size).ok_or(IdbError::QuotaExceededError)?;
        if index.unique && tx.seek_ge(entry)?.is_some_and(|(other, _)| other.starts_with(entry)) {
            return Err(IdbError::ConstraintError);
        }
        entry.extend(pk);
        tx.put(entry, &[])?;
    }
    Ok(())
}

/// A reduced quota can make an old key impossible to extract. In that case the
/// caller removes the actual index entries with a single scan for the whole request.
fn remove_entries(
    tx: &mut WriteTx<'_>, store: &StoreMeta, bytes: &[u8], pk: &[u8], budget: usize,
) -> Result<bool, IdbError> {
    if store.indexes.is_empty() { return Ok(true); }
    let value = index_value(bytes)?;
    for index in store.indexes.values() {
        let keys = match value.index_keys(&index.key_path, index.multi_entry, budget) {
            Ok(keys) => keys,
            Err(IdbError::QuotaExceededError) => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut entry = index_prefix(store.id, index.id);
        for key in keys {
            entry.truncate(INDEX_PREFIX_LEN);
            append_key(&mut entry, &key);
            entry.extend(pk);
            tx.delete(&entry)?;
        }
    }
    Ok(true)
}

fn remove_index_range(tx: &mut WriteTx<'_>, store: u64, range: &IdbKeyRange) -> Result<(), IdbError> {
    let mut entries = scan_prefix(tx, &indexes_prefix(store))?.keys_only();
    while let Some((entry, _)) = entries.next_row(tx)? {
        let mut suffix = entry.get(INDEX_PREFIX_LEN..).ok_or(IdbError::UnknownError)?;
        decode_key_prefix(&mut suffix)?;
        if range.includes(&decode_key(suffix)?) {
            tx.delete(&entry)?;
        }
    }
    Ok(())
}

impl TransactionState {
    pub(crate) fn new(
        origin: String,
        meta: DbMetadata,
        mode: TxMode,
        scope: Vec<IdbName>,
        limits: IdbLimits,
        lease: TransactionLease,
        storage: Transaction,
    ) -> Self {
        Self {
            origin,
            db_name: meta.name.clone(),
            mode,
            scope,
            active: true,
            finished: false,
            aborted: false,
            meta_snapshot: meta,
            durability: Durability::default(),
            schema_bytes: 0,
            limits,
            storage,
            lease,
        }
    }

    fn check(&self, write: bool) -> Result<(), IdbError> {
        if !self.active || self.finished || self.aborted {
            return Err(IdbError::TransactionInactiveError);
        }
        if write && self.mode == TxMode::ReadOnly {
            return Err(IdbError::ReadOnlyError);
        }
        Ok(())
    }

    fn check_schema(&self) -> Result<(), IdbError> {
        if self.mode != TxMode::VersionChange {
            return Err(IdbError::InvalidStateError);
        }
        self.check(true)
    }

    pub(crate) fn schema(&self) -> Result<&DbMetadata, IdbError> {
        self.check(false)?;
        Ok(&self.meta_snapshot)
    }

    fn check_scope(&self, name: &IdbName, write: bool) -> Result<(), IdbError> {
        self.check(write)?;
        if self.mode != TxMode::VersionChange && self.scope.binary_search(name).is_err() {
            return Err(IdbError::NotFoundError);
        }
        Ok(())
    }

    pub(crate) fn source(&self, name: &IdbName) -> Result<&StoreMeta, IdbError> {
        self.check_scope(name, false)?;
        self.meta_snapshot.stores.get(name).ok_or(IdbError::NotFoundError)
    }

    /// Charges a new definition before it is made: the schema only joins the pending changes at commit.
    fn schema_charge(&self, name: &IdbName, key_path: Option<&KeyPath>) -> Result<usize, IdbError> {
        let path = match key_path {
            Some(KeyPath::Single(path)) => path.len(),
            Some(KeyPath::Sequence(paths)) => paths.iter().map(|path| path.len() + 4).sum(),
            None => 0,
        };
        let total = self.schema_bytes.saturating_add(name.as_utf16().len().saturating_mul(2)).saturating_add(path);
        if total > self.limits.quota_bytes {
            return Err(IdbError::QuotaExceededError);
        }
        Ok(total)
    }

    fn rename_charge<T>(
        &self, items: &BTreeMap<IdbName, T>, from: &IdbName, to: &IdbName,
    ) -> Result<Option<usize>, IdbError> {
        if !items.contains_key(from) {
            return Err(IdbError::NotFoundError);
        }
        if from == to {
            return Ok(None);
        }
        if items.contains_key(to) {
            return Err(IdbError::ConstraintError);
        }
        self.schema_charge(to, None).map(Some)
    }

    pub fn create_object_store(
        &mut self,
        name: impl Into<IdbName>,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<(), IdbError> {
        self.check_schema()?;
        let name = name.into();
        if let Some(path) = &key_path {
            path.validate()?;
            if auto_increment && !matches!(path, KeyPath::Single(s) if !s.is_empty()) {
                return Err(IdbError::InvalidAccessError);
            }
        }
        if self.meta_snapshot.stores.contains_key(&name) {
            return Err(IdbError::ConstraintError);
        }
        if self.meta_snapshot.stores.len() >= self.limits.max_stores {
            return Err(IdbError::QuotaExceededError);
        }
        let id = self.meta_snapshot.next_store_id;
        let next = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
        self.schema_bytes = self.schema_charge(&name, key_path.as_ref())?;
        self.meta_snapshot.next_store_id = next;
        self.meta_snapshot.stores.insert(name.clone(), StoreMeta::new(id, key_path, auto_increment));
        self.scope.push(name);
        Ok(())
    }

    pub fn delete_object_store(&mut self, kv: &dyn IdbKvBackend, name: impl Into<IdbName>) -> Result<(), IdbError> {
        self.check_schema()?;
        let name = name.into();
        self.clear(kv, &name)?;
        self.meta_snapshot.stores.remove(&name);
        self.scope.retain(|n| n != &name);
        Ok(())
    }

    /// Records, indexes and open cursors stay with the store. Aborting restores the name.
    pub fn rename_object_store(&mut self, name: impl Into<IdbName>, new_name: impl Into<IdbName>) -> Result<(), IdbError> {
        self.check_schema()?;
        let (name, new_name) = (name.into(), new_name.into());
        let stores = &self.meta_snapshot.stores;
        let Some(charge) = self.rename_charge(stores, &name, &new_name)? else { return Ok(()) };
        self.schema_bytes = charge;
        let store = self.meta_snapshot.stores.remove(&name).unwrap();
        self.meta_snapshot.stores.insert(new_name.clone(), store);
        self.scope.retain(|n| n != &name);
        self.scope.push(new_name);
        Ok(())
    }

    pub fn create_index(
        &mut self,
        kv: &dyn IdbKvBackend,
        store_name: impl Into<IdbName>,
        name: impl Into<IdbName>,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<(), IdbError> {
        self.check_schema()?;
        let (store_name, name) = (store_name.into(), name.into());
        key_path.validate()?;
        if multi_entry && matches!(key_path, KeyPath::Sequence(_)) {
            return Err(IdbError::InvalidAccessError);
        }
        let store = self.source(&store_name)?;
        if store.indexes.contains_key(&name) {
            return Err(IdbError::ConstraintError);
        }
        if store.indexes.len() >= self.limits.max_indexes {
            return Err(IdbError::QuotaExceededError);
        }
        let id = store.next_index_id;
        let next = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
        let index = IndexMeta { id, key_path, unique, multi_entry };
        let data = data_prefix(store.id);
        let mut entry = index_prefix(store.id, id);
        let charge = self.schema_charge(&name, Some(&index.key_path))?;
        let budget = self.limits.quota_bytes;
        self.storage.checked_view(kv)?;
        self.storage.statement(budget, |tx| {
            let mut records = scan_prefix(tx, &data)?;
            let mut remaining = budget;
            while let Some((record, bytes)) = records.next_row(tx)? {
                let value = index_value(&bytes)?;
                add_entries(tx, &index, &mut entry, &value, &record[DATA_PREFIX_LEN..], budget, &mut remaining)?;
            }
            Ok(())
        })?;
        self.schema_bytes = charge;
        let store = self.meta_snapshot.stores.get_mut(&store_name).unwrap();
        store.next_index_id = next;
        store.indexes.insert(name, index);
        Ok(())
    }

    pub fn delete_index(&mut self, kv: &dyn IdbKvBackend, store_name: impl Into<IdbName>, name: impl Into<IdbName>) -> Result<(), IdbError> {
        self.check_schema()?;
        let name = name.into();
        let store = self.meta_snapshot.stores.get_mut(&store_name.into()).ok_or(IdbError::NotFoundError)?;
        let index = store.indexes.get(&name).ok_or(IdbError::NotFoundError)?;
        let prefix = index_prefix(store.id, index.id);
        self.storage.checked_view(kv)?;
        self.storage.statement(self.limits.quota_bytes, |tx| drop_prefix(tx, &prefix))?;
        store.indexes.remove(&name);
        Ok(())
    }

    /// Entries and open cursors stay with the index. Aborting restores the name.
    pub fn rename_index(&mut self, store_name: impl Into<IdbName>, name: impl Into<IdbName>, new_name: impl Into<IdbName>) -> Result<(), IdbError> {
        self.check_schema()?;
        let (store_name, name, new_name) = (store_name.into(), name.into(), new_name.into());
        let indexes = &self.meta_snapshot.stores.get(&store_name).ok_or(IdbError::NotFoundError)?.indexes;
        let Some(charge) = self.rename_charge(indexes, &name, &new_name)? else { return Ok(()) };
        self.schema_bytes = charge;
        let indexes = &mut self.meta_snapshot.stores.get_mut(&store_name).unwrap().indexes;
        let index = indexes.remove(&name).unwrap();
        indexes.insert(new_name, index);
        Ok(())
    }

    pub fn put(
        &mut self,
        kv: &dyn IdbKvBackend,
        store_name: impl Into<IdbName>,
        value: &mut IdbValue,
        explicit_key: Option<IdbKey>,
        no_overwrite: bool,
    ) -> Result<IdbKey, IdbError> {
        const LAST_GENERATED: u64 = 1 << 53;
        let store_name = store_name.into();
        self.check_scope(&store_name, true)?;
        let store = self.meta_snapshot.stores.get_mut(&store_name).ok_or(IdbError::NotFoundError)?;
        let candidate = match &store.key_path {
            Some(_) if explicit_key.is_some() => return Err(IdbError::DataError),
            Some(path) => value.extract_key(path, self.limits.quota_bytes)?,
            None => explicit_key,
        };
        let mut injected = None;
        let key = match candidate {
            Some(key) => {
                key.validate()?;
                key
            }
            None if !store.auto_increment => return Err(IdbError::DataError),
            None if store.key_generator > LAST_GENERATED => return Err(IdbError::ConstraintError),
            None => {
                let key = IdbKey::Number(store.key_generator as f64);
                if let Some(path) = &store.key_path {
                    let mut clone = value.clone();
                    clone.inject_key(path, &key)?;
                    injected = Some(clone);
                }
                key
            }
        };
        let new_value = injected.as_ref().unwrap_or(value);
        let mut record = data_prefix(store.id);
        append_key(&mut record, &key);
        let pk = &record[DATA_PREFIX_LEN..];
        let limits = self.limits;
        self.storage.checked_view(kv)?;
        self.storage.statement(limits.quota_bytes, |tx| {
            let old = tx.get(&record)?;
            if let Some(bytes) = &old {
                if no_overwrite { return Err(IdbError::ConstraintError); }
                if !remove_entries(tx, store, bytes, pk, limits.quota_bytes)? {
                    remove_index_range(tx, store.id, &IdbKeyRange::only(key.clone()))?;
                }
            }
            let mut remaining = limits.quota_bytes;
            for index in store.indexes.values() {
                let mut entry = index_prefix(store.id, index.id);
                add_entries(tx, index, &mut entry, new_value, pk, limits.quota_bytes, &mut remaining)?;
            }
            let encoded = replace_value(tx, new_value, old.as_deref(), limits.max_record_bytes)?;
            tx.put(&record, &encoded)?;
            Ok(())
        })?;
        // All fallible work is done. A handled request error preserves prior requests,
        // the key generator, and the original value including any missing inline key path.
        if store.auto_increment {
            if let IdbKey::Number(n) = &key {
                if *n >= store.key_generator as f64 && store.key_generator <= LAST_GENERATED {
                    store.key_generator = (n.min(LAST_GENERATED as f64) as u64) + 1;
                }
            }
        }
        if let Some(injected) = injected {
            *value = injected;
        }
        Ok(key)
    }

    pub fn add(
        &mut self,
        kv: &dyn IdbKvBackend,
        store_name: impl Into<IdbName>,
        value: &mut IdbValue,
        explicit_key: Option<IdbKey>,
    ) -> Result<IdbKey, IdbError> {
        self.put(kv, store_name, value, explicit_key, true)
    }

    pub fn rows<N: Into<IdbName>>(
        &self,
        kv: &dyn IdbKvBackend,
        store_name: N,
        index_name: Option<N>,
        range: Option<&IdbKeyRange>,
        direction: CursorDirection,
        count: Option<usize>,
    ) -> Result<Vec<CursorRow>, IdbError> {
        let store = self.source(&store_name.into())?;
        self.storage.scan(kv, store, index_name.map(Into::into), range)?.rows(direction, count)
    }

    pub fn get_key(&self, kv: &dyn IdbKvBackend, store: impl Into<IdbName>, range: &IdbKeyRange) -> Result<Option<IdbKey>, IdbError> {
        Ok(self.get_all_keys(kv, store, Some(range), Some(1))?.pop())
    }

    pub fn get_all_keys(
        &self,
        kv: &dyn IdbKvBackend,
        store: impl Into<IdbName>,
        range: Option<&IdbKeyRange>,
        count: Option<usize>,
    ) -> Result<Vec<IdbKey>, IdbError> {
        let scan = self.storage.scan(kv, self.source(&store.into())?, None, range)?;
        scan.collect(CursorDirection::Next, true, count, |(key, _)| decode_key(&key[DATA_PREFIX_LEN..]))
    }

    pub fn get(&self, kv: &dyn IdbKvBackend, store: impl Into<IdbName>, range: &IdbKeyRange) -> Result<Option<IdbValue>, IdbError> {
        self.first(kv, store.into(), range, |bytes, view| load_value(bytes, |id| view.pin_blob(id)))
    }

    /// The first record in `range` with each sidecar pinned rather than read. A page that
    /// receives it reads the payload only when script asks for the bytes.
    pub fn get_pinned(&self, kv: &dyn IdbKvBackend, store: impl Into<IdbName>, range: &IdbKeyRange) -> Result<Option<IdbValue<IdbBlob>>, IdbError> {
        self.first(kv, store.into(), range, |bytes, view| pinned_value(bytes, |id| view.pin_blob(id)))
    }

    fn first<B>(
        &self, kv: &dyn IdbKvBackend, store: IdbName, range: &IdbKeyRange,
        decode: impl FnOnce(&[u8], &View) -> CodecResult<IdbValue<B>>,
    ) -> Result<Option<IdbValue<B>>, IdbError> {
        if let Some(key) = &range.lower {
            if range.upper.as_ref() == Some(key) && !range.lower_open && !range.upper_open {
                return self.record(kv, &store, key, decode);
            }
        }
        let scan = self.storage.scan(kv, self.source(&store)?, None, Some(range))?;
        let row = scan.cursor(CursorDirection::Next)?.next_row(scan.view)?;
        row.map(|(_, bytes)| decode(&bytes, scan.view)).transpose()
    }

    fn record<B>(
        &self, kv: &dyn IdbKvBackend, store: &IdbName, key: &IdbKey,
        decode: impl FnOnce(&[u8], &View) -> CodecResult<IdbValue<B>>,
    ) -> Result<Option<IdbValue<B>>, IdbError> {
        let mut record = data_prefix(self.source(store)?.id);
        key.validate()?;
        append_key(&mut record, key);
        let view = self.storage.checked_view(kv)?;
        view.get(&record)?.map(|bytes| decode(&bytes, view)).transpose()
    }

    pub(crate) fn pinned_row(
        &self, kv: &dyn IdbKvBackend, store: &IdbName, row: &CursorRow,
    ) -> Result<Option<IdbValue<IdbBlob>>, IdbError> {
        self.record(kv, store, &row.primary_key, |bytes, view| pinned_value(bytes, |id| view.pin_blob(id)))
    }

    pub fn get_all(
        &self,
        kv: &dyn IdbKvBackend,
        store: impl Into<IdbName>,
        range: Option<&IdbKeyRange>,
        count: Option<usize>,
    ) -> Result<Vec<IdbValue>, IdbError> {
        let scan = self.storage.scan(kv, self.source(&store.into())?, None, range)?;
        scan.collect(CursorDirection::Next, false, count, |(_, bytes)| load_value(&bytes, |id| scan.view.pin_blob(id)))
    }

    pub fn count<N: Into<IdbName>>(
        &self,
        kv: &dyn IdbKvBackend,
        store: N,
        index: Option<N>,
        range: Option<&IdbKeyRange>,
    ) -> Result<u64, IdbError> {
        let store = self.source(&store.into())?;
        self.storage.scan(kv, store, index.map(Into::into), range)?.count()
    }

    pub fn delete(&mut self, kv: &dyn IdbKvBackend, store_name: impl Into<IdbName>, range: &IdbKeyRange) -> Result<(), IdbError> {
        let name = store_name.into();
        self.check_scope(&name, true)?;
        let store = self.meta_snapshot.stores.get(&name).ok_or(IdbError::NotFoundError)?;
        let scan = self.storage.scan(kv, store, None, Some(range))?;
        let mut records = scan.cursor(CursorDirection::Next)?;
        let budget = self.limits.quota_bytes;
        self.storage.statement(budget, |tx| {
            let mut scan_indexes = false;
            while let Some((record, bytes)) = records.next_row(tx)? {
                if !scan_indexes {
                    scan_indexes = !remove_entries(tx, store, &bytes, &record[DATA_PREFIX_LEN..], budget)?;
                }
                release_value(tx, &bytes)?;
                tx.delete(&record)?;
            }
            if scan_indexes { remove_index_range(tx, store.id, range)?; }
            Ok(())
        })
    }

    pub fn clear(&mut self, kv: &dyn IdbKvBackend, name: impl Into<IdbName>) -> Result<(), IdbError> {
        self.check(true)?;
        let id = self.source(&name.into())?.id;
        self.storage.checked_view(kv)?;
        self.storage.statement(self.limits.quota_bytes, |tx| {
            drop_prefix(tx, &data_prefix(id))?;
            drop_prefix(tx, &indexes_prefix(id))
        })
    }

    /// The backend publishes the transaction only after satisfying its durability requirement.
    pub fn commit(self, kv: &dyn IdbKvBackend, quota_bytes: usize) -> Result<(), IdbError> {
        self.commit_and_hold(kv, quota_bytes).0
    }

    /// Commits, but transactions that wait for this one only start once the lease is dropped.
    pub(crate) fn commit_and_hold(mut self, kv: &dyn IdbKvBackend, quota_bytes: usize) -> (Result<(), IdbError>, TransactionLease) {
        let mut limits = self.limits;
        limits.quota_bytes = quota_bytes.min(limits.quota_bytes);
        let result = if self.aborted || self.finished {
            Err(IdbError::InvalidStateError)
        } else {
            self.storage.commit(kv, &self.meta_snapshot, self.durability, limits)
        };
        self.lease.committed = result.is_ok();
        (result, self.lease)
    }

    pub fn abort(self) {
        drop(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdbAtom, IdbEngine, IdbNode, OpenResult};
    use makepad_web_net::Origin;
    use makepad_web_paged_store::{Fault, FaultInjectingFs, Op, ProfileConfig, ProfilePageBudget, PAGE_SIZE};
    use std::sync::Arc;

    #[test]
    fn spill_failure_preserves_prior_rows_and_request_savepoints() {
        let fs = Arc::new(FaultInjectingFs::new());
        let page_budget = Arc::new(ProfilePageBudget::new(PAGE_SIZE, PAGE_SIZE));
        let config = ProfileConfig { page_budget: page_budget.clone() };
        let engine = IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), config).unwrap();
        let site = Origin::Tuple { scheme: "https".into(), host: "spill.example".into(), port: 443 };
        let storage = engine.store(&site).unwrap();
        let kv = storage.as_ref();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("expected upgrade") };
        tx.create_object_store("s", None, true).unwrap();
        let values = [1., 2., 3.].map(|n| IdbValue::from(IdbAtom::Number(n)));
        for value in &values {
            tx.add(kv, "s", &mut value.clone(), None).unwrap();
        }
        let index = |tx: &mut TransactionState| tx.create_index(kv, "s", "i", KeyPath::Single(String::new()), true, false);
        fs.clear_events();
        fs.inject(Op::Write, "/s.", 1, Fault::Short(13));
        assert_eq!(index(&mut tx), Err(IdbError::UnknownError));
        assert_eq!(fs.events().iter().filter(|e| e.op == Op::Write && e.path.contains("/s.")).count(), 2);
        assert_eq!(page_budget.peak_dirty_bytes(), PAGE_SIZE);
        assert_eq!(tx.storage.checked_view(kv).unwrap().count(Included(&[3]), Excluded(&[4])).unwrap(), 0);
        assert_eq!(tx.get_all(kv, "s", None, None).unwrap(), values);

        index(&mut tx).unwrap();
        let rows = |tx: &TransactionState| tx.rows(kv, "s", Some("i"), None, CursorDirection::Next, None).unwrap();
        let before = rows(&tx);
        assert_eq!(before.len(), values.len());
        let conflict = tx.put(kv, "s", &mut values[1].clone(), Some(IdbKey::Number(1.)), false);
        assert_eq!(conflict, Err(IdbError::ConstraintError));
        assert_eq!(rows(&tx), before);
        fs.inject(Op::Write, "/s.", 1, Fault::Eio);
        assert_eq!(tx.delete_object_store(kv, "s"), Err(IdbError::UnknownError));
        assert_eq!(rows(&tx), before);
        assert_eq!(tx.get_all(kv, "s", None, None).unwrap(), values);
        tx.commit(kv, engine.limits.quota_bytes).unwrap();
        assert_eq!(page_budget.dirty_bytes(), 0);
    }

    #[test]
    fn index_entry_expansion_is_charged_but_a_lower_quota_still_allows_removal() {
        let engine = IdbEngine::default();
        let site = Origin::Tuple { scheme: "https".into(), host: "quota.example".into(), port: 443 };
        let storage = engine.store(&site).unwrap();
        let kv = storage.as_ref();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Upgrade { connection, mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("expected upgrade") };
        tx.create_object_store("s", None, false).unwrap();
        let pk = IdbKey::Binary(vec![1; 100]);
        let mut value = IdbValue {
            root: IdbAtom::Ref(0),
            nodes: vec![IdbNode::Array {
                len: 8,
                entries: (0..8).map(|i| (i, IdbAtom::Number(i as f64))).collect(),
                props: vec![],
            }],
        };
        let path = KeyPath::Single(String::new());
        tx.limits.quota_bytes = 1024;
        tx.add(kv, "s", &mut value, Some(pk.clone())).unwrap();
        assert_eq!(value.index_keys(&path, true, tx.limits.quota_bytes).unwrap().len(), 8);
        assert_eq!(tx.create_index(kv, "s", "i", path.clone(), false, true), Err(IdbError::QuotaExceededError));
        assert_eq!(tx.count(kv, "s", Some("i"), None), Err(IdbError::NotFoundError));
        tx.limits = engine.limits;
        tx.create_index(kv, "s", "i", path, false, true).unwrap();
        tx.commit(kv, engine.limits.quota_bytes).unwrap();

        let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadWrite).unwrap();
        let mut tx = engine.poll_transaction(ticket).unwrap().unwrap();
        tx.limits.quota_bytes = 64;
        assert_eq!(tx.count(kv, "s", Some("i"), None), Ok(8));
        tx.delete(kv, "s", &IdbKeyRange::only(pk)).unwrap();
        assert_eq!(tx.count(kv, "s", Some("i"), None), Ok(0));
        assert_eq!(tx.count(kv, "s", None, None), Ok(0));
        tx.commit(kv, 64).unwrap();
    }
}
