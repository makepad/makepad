#![forbid(unsafe_code)]
use crate::engine::TransactionLease;
use crate::{
    decode_key, decode_value, encode_key, encode_metadata, encode_value, CursorDirection, CursorRow, DbMetadata,
    IdbError, IdbKey, IdbKeyRange, IdbLimits, IdbValue, IndexMeta, KeyPath, StoreMeta,
};
use makepad_web_net::{KvOp, KvStore};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxMode {
    ReadOnly,
    ReadWrite,
    VersionChange,
}

pub struct TransactionState {
    pub origin: String,
    pub db_name: String,
    pub mode: TxMode,
    pub scope: Vec<String>,
    pub active: bool,
    pub finished: bool,
    pub aborted: bool,
    pub meta_snapshot: DbMetadata,
    pub overlay: BTreeMap<String, Option<Vec<u8>>>,
    pub delta_bytes: i64,
    pub(crate) revision: u64,
    limits: IdbLimits,
    lease: TransactionLease,
    namespace: String,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        result.push(DIGITS[(b >> 4) as usize] as char);
        result.push(DIGITS[(b & 15) as usize] as char);
    }
    result
}

fn read_key(encoded: &str) -> Result<IdbKey, IdbError> {
    fn nibble(c: u8) -> Result<u8, IdbError> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(IdbError::UnknownError),
        }
    }
    if encoded.len() % 2 != 0 {
        return Err(IdbError::UnknownError);
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        bytes.push(nibble(pair[0])? * 16 + nibble(pair[1])?);
    }
    decode_key(&bytes)
}

pub(crate) fn metadata_key(name: &str) -> String {
    format!("m/{}", hex(name.as_bytes()))
}

impl TransactionState {
    pub(crate) fn new(
        origin: String,
        meta: DbMetadata,
        mode: TxMode,
        scope: Vec<String>,
        limits: IdbLimits,
        lease: TransactionLease,
    ) -> Self {
        Self {
            origin,
            namespace: hex(meta.name.as_bytes()),
            db_name: meta.name.clone(),
            mode,
            scope,
            active: true,
            finished: false,
            aborted: false,
            meta_snapshot: meta,
            overlay: BTreeMap::new(),
            delta_bytes: 0,
            limits,
            lease,
            revision: 0,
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

    pub(crate) fn source(&self, name: &str) -> Result<&StoreMeta, IdbError> {
        self.check(false)?;
        if self.mode != TxMode::VersionChange && !self.scope.iter().any(|s| s == name) {
            return Err(IdbError::NotFoundError);
        }
        self.meta_snapshot.stores.get(name).ok_or(IdbError::NotFoundError)
    }

    fn data_prefix(&self, id: u64) -> String {
        format!("d/{}/{id}/", self.namespace)
    }
    fn indexes_prefix(&self, id: u64) -> String {
        format!("i/{}/{id}/", self.namespace)
    }
    fn index_prefix(&self, store: u64, index: u64) -> String {
        format!("{}{index}/", self.indexes_prefix(store))
    }

    fn read(&self, kv: &dyn KvStore, key: &str) -> Option<Vec<u8>> {
        match self.overlay.get(key) {
            Some(pending) => pending.clone(),
            None => kv.get(key),
        }
    }

    fn keys(&self, kv: &dyn KvStore, prefix: &str) -> BTreeSet<String> {
        let mut keys: BTreeSet<_> = kv.list_prefix(prefix).into_iter().collect();
        for (key, value) in self.overlay.range(prefix.to_owned()..) {
            if !key.starts_with(prefix) {
                break;
            }
            if value.is_some() {
                keys.insert(key.clone());
            } else {
                keys.remove(key);
            }
        }
        keys
    }

    fn stage(&mut self, kv: &dyn KvStore, key: String, value: Option<Vec<u8>>) {
        let size = |v: Option<&Vec<u8>>| v.map_or(0, |v| (key.len() + v.len()) as i64);
        let previous = match self.overlay.get(&key) {
            Some(previous) => size(previous.as_ref()),
            None => size(kv.get(&key).as_ref()),
        };
        self.delta_bytes += size(value.as_ref()) - previous;
        self.overlay.insert(key, value);
        self.revision += 1;
    }

    fn drop_prefix(&mut self, kv: &dyn KvStore, prefix: &str) {
        for key in self.keys(kv, prefix) {
            self.stage(kv, key, None);
        }
    }

    pub fn create_object_store(
        &mut self,
        name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<(), IdbError> {
        self.check_schema()?;
        if let Some(path) = &key_path {
            path.validate()?;
            if auto_increment && !matches!(path, KeyPath::Single(s) if !s.is_empty()) {
                return Err(IdbError::InvalidAccessError);
            }
        }
        if self.meta_snapshot.stores.contains_key(name) {
            return Err(IdbError::ConstraintError);
        }
        if self.meta_snapshot.stores.len() >= self.limits.max_stores {
            return Err(IdbError::QuotaExceededError);
        }
        let id = self.meta_snapshot.next_store_id;
        self.meta_snapshot.next_store_id = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
        self.meta_snapshot.stores.insert(name.into(), StoreMeta::new(id, key_path, auto_increment));
        self.scope.push(name.into());
        Ok(())
    }

    pub fn delete_object_store(&mut self, kv: &dyn KvStore, name: &str) -> Result<(), IdbError> {
        self.check_schema()?;
        let meta = self.meta_snapshot.stores.remove(name).ok_or(IdbError::NotFoundError)?;
        self.drop_prefix(kv, &self.data_prefix(meta.id));
        self.drop_prefix(kv, &self.indexes_prefix(meta.id));
        self.scope.retain(|n| n != name);
        Ok(())
    }

    pub fn create_index(
        &mut self,
        kv: &dyn KvStore,
        store_name: &str,
        name: &str,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<(), IdbError> {
        self.check_schema()?;
        key_path.validate()?;
        if multi_entry && matches!(key_path, KeyPath::Sequence(_)) {
            return Err(IdbError::InvalidAccessError);
        }
        let store = self.source(store_name)?;
        if store.indexes.contains_key(name) {
            return Err(IdbError::ConstraintError);
        }
        if store.indexes.len() >= self.limits.max_indexes {
            return Err(IdbError::QuotaExceededError);
        }
        let id = store.next_index_id;
        let next = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
        let index = IndexMeta { id, key_path, unique, multi_entry };
        let data = self.data_prefix(store.id);
        let prefix = self.index_prefix(store.id, id);
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for record in self.keys(kv, &data) {
            let value = decode_value(&self.read(kv, &record).ok_or(IdbError::UnknownError)?)?;
            for key in value.index_keys(&index.key_path, index.multi_entry) {
                if unique && !seen.insert(key.clone()) {
                    return Err(IdbError::ConstraintError);
                }
                entries.push(format!("{}{}/{}", prefix, hex(&encode_key(&key)), &record[data.len()..]));
            }
        }
        for entry in entries {
            self.stage(kv, entry, Some(Vec::new()));
        }
        let store = self.meta_snapshot.stores.get_mut(store_name).unwrap();
        store.next_index_id = next;
        store.indexes.insert(name.into(), index);
        Ok(())
    }

    pub fn delete_index(&mut self, kv: &dyn KvStore, store_name: &str, name: &str) -> Result<(), IdbError> {
        self.check_schema()?;
        let store = self.meta_snapshot.stores.get_mut(store_name).ok_or(IdbError::NotFoundError)?;
        let index = store.indexes.remove(name).ok_or(IdbError::NotFoundError)?;
        let store_id = store.id;
        self.drop_prefix(kv, &self.index_prefix(store_id, index.id));
        Ok(())
    }

    fn index_entries(
        &self,
        kv: &dyn KvStore,
        store: &StoreMeta,
        value: &IdbValue,
        pk: &str,
        check_unique: bool,
    ) -> Result<BTreeSet<String>, IdbError> {
        let mut entries = BTreeSet::new();
        for index in store.indexes.values() {
            let prefix = self.index_prefix(store.id, index.id);
            for key in value.index_keys(&index.key_path, index.multi_entry) {
                let group = format!("{}{}/", prefix, hex(&encode_key(&key)));
                let entry = format!("{group}{pk}");
                if check_unique && index.unique && self.keys(kv, &group).iter().any(|other| other != &entry) {
                    return Err(IdbError::ConstraintError);
                }
                entries.insert(entry);
            }
        }
        Ok(entries)
    }

    pub fn put(
        &mut self,
        kv: &dyn KvStore,
        store_name: &str,
        value: &mut IdbValue,
        explicit_key: Option<IdbKey>,
        no_overwrite: bool,
    ) -> Result<IdbKey, IdbError> {
        const LAST_GENERATED: u64 = 1 << 53;
        self.check(true)?;
        let store = self.source(store_name)?;
        let candidate = match &store.key_path {
            Some(_) if explicit_key.is_some() => return Err(IdbError::DataError),
            Some(path) => value.extract_key(path)?,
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
        let pk = hex(&encode_key(&key));
        let record = format!("{}{pk}", self.data_prefix(store.id));
        let old = self.read(kv, &record);
        if no_overwrite && old.is_some() {
            return Err(IdbError::ConstraintError);
        }
        let encoded = encode_value(new_value)?;
        if encoded.len() > self.limits.max_record_bytes {
            return Err(IdbError::QuotaExceededError);
        }
        let entries = self.index_entries(kv, store, new_value, &pk, true)?;
        let previous = match old {
            Some(bytes) => self.index_entries(kv, store, &decode_value(&bytes)?, &pk, false)?,
            None => BTreeSet::new(),
        };
        // All fallible work precedes staging. A handled request error preserves prior requests,
        // the key generator, and the original value including any missing inline key path.
        if store.auto_increment {
            if let IdbKey::Number(n) = &key {
                if *n >= store.key_generator as f64 && store.key_generator <= LAST_GENERATED {
                    let next = (n.min(LAST_GENERATED as f64) as u64) + 1;
                    self.meta_snapshot.stores.get_mut(store_name).unwrap().key_generator = next;
                }
            }
        }
        for removed in previous.difference(&entries) {
            self.stage(kv, removed.clone(), None);
        }
        for added in entries.difference(&previous) {
            self.stage(kv, added.clone(), Some(Vec::new()));
        }
        self.stage(kv, record, Some(encoded));
        if let Some(injected) = injected {
            *value = injected;
        }
        Ok(key)
    }

    pub fn add(
        &mut self,
        kv: &dyn KvStore,
        store_name: &str,
        value: &mut IdbValue,
        explicit_key: Option<IdbKey>,
    ) -> Result<IdbKey, IdbError> {
        self.put(kv, store_name, value, explicit_key, true)
    }

    pub fn rows(
        &self,
        kv: &dyn KvStore,
        store_name: &str,
        index_name: Option<&str>,
        range: Option<&IdbKeyRange>,
        direction: CursorDirection,
        count: Option<usize>,
    ) -> Result<Vec<CursorRow>, IdbError> {
        let store = self.source(store_name)?;
        let prefix = match index_name {
            Some(name) => self.index_prefix(store.id, store.indexes.get(name).ok_or(IdbError::NotFoundError)?.id),
            None => self.data_prefix(store.id),
        };
        let exact = range
            .and_then(|r| r.lower.as_ref().filter(|k| !r.lower_open && !r.upper_open && Some(*k) == r.upper.as_ref()));
        // An exact key lookup only visits its duplicates, even for a very large index. Looking
        // up a primary key also avoids copying its serialized value for a keys-only request.
        let scan = if let Some(key) = exact {
            let record = format!("{}{}", prefix, hex(&encode_key(key)));
            if index_name.is_none() {
                let present = self
                    .overlay
                    .get(&record)
                    .map_or_else(|| kv.list_prefix(&record).iter().any(|k| k == &record), Option::is_some);
                return Ok(if count != Some(0) && present {
                    vec![CursorRow { key: key.clone(), primary_key: key.clone() }]
                } else {
                    Vec::new()
                });
            }
            format!("{record}/")
        } else {
            prefix.clone()
        };
        let mut rows: Vec<CursorRow> = Vec::new();
        for entry in self.keys(kv, &scan) {
            let suffix = &entry[prefix.len()..];
            let (key, primary_key) = if index_name.is_some() {
                let (ik, pk) = suffix.split_once('/').ok_or(IdbError::UnknownError)?;
                (read_key(ik)?, read_key(pk)?)
            } else {
                let key = read_key(suffix)?;
                (key.clone(), key)
            };
            if range.is_some_and(|r| !r.includes(&key)) {
                continue;
            }
            // Both unique directions pick the lowest primary key for a duplicated index key.
            if direction.unique() && rows.last().is_some_and(|r| r.key == key) {
                continue;
            }
            rows.push(CursorRow { key, primary_key });
            if !direction.reverse() && count == Some(rows.len()) {
                break;
            }
        }
        if direction.reverse() {
            rows.reverse();
        }
        if let Some(count) = count {
            rows.truncate(count);
        }
        Ok(rows)
    }

    pub fn get_key(&self, kv: &dyn KvStore, store: &str, range: &IdbKeyRange) -> Result<Option<IdbKey>, IdbError> {
        Ok(self.get_all_keys(kv, store, Some(range), Some(1))?.pop())
    }

    pub fn get_all_keys(
        &self,
        kv: &dyn KvStore,
        store: &str,
        range: Option<&IdbKeyRange>,
        count: Option<usize>,
    ) -> Result<Vec<IdbKey>, IdbError> {
        Ok(self
            .rows(kv, store, None, range, CursorDirection::Next, count)?
            .into_iter()
            .map(|r| r.primary_key)
            .collect())
    }

    pub fn get(&self, kv: &dyn KvStore, store: &str, range: &IdbKeyRange) -> Result<Option<IdbValue>, IdbError> {
        if let Some(key) = &range.lower {
            if range.upper.as_ref() == Some(key) && !range.lower_open && !range.upper_open {
                let record = format!("{}{}", self.data_prefix(self.source(store)?.id), hex(&encode_key(key)));
                return self.read(kv, &record).map(|bytes| decode_value(&bytes)).transpose();
            }
        }
        Ok(self.get_all(kv, store, Some(range), Some(1))?.pop())
    }

    pub fn get_all(
        &self,
        kv: &dyn KvStore,
        store: &str,
        range: Option<&IdbKeyRange>,
        count: Option<usize>,
    ) -> Result<Vec<IdbValue>, IdbError> {
        let prefix = self.data_prefix(self.source(store)?.id);
        self.get_all_keys(kv, store, range, count)?
            .into_iter()
            .map(|key| {
                let record = format!("{}{}", prefix, hex(&encode_key(&key)));
                decode_value(&self.read(kv, &record).ok_or(IdbError::UnknownError)?)
            })
            .collect()
    }

    pub fn count(&self, kv: &dyn KvStore, store: &str, range: Option<&IdbKeyRange>) -> Result<u64, IdbError> {
        Ok(self.rows(kv, store, None, range, CursorDirection::Next, None)?.len() as u64)
    }

    pub fn delete(&mut self, kv: &dyn KvStore, store_name: &str, range: &IdbKeyRange) -> Result<(), IdbError> {
        self.check(true)?;
        let store = self.source(store_name)?;
        let prefix = self.data_prefix(store.id);
        let mut removed = Vec::new();
        for key in self.get_all_keys(kv, store_name, Some(range), None)? {
            let pk = hex(&encode_key(&key));
            let record = format!("{prefix}{pk}");
            if !store.indexes.is_empty() {
                let value = decode_value(&self.read(kv, &record).ok_or(IdbError::UnknownError)?)?;
                removed.extend(self.index_entries(kv, store, &value, &pk, false)?);
            }
            removed.push(record);
        }
        for key in removed {
            self.stage(kv, key, None);
        }
        Ok(())
    }

    pub fn clear(&mut self, kv: &dyn KvStore, name: &str) -> Result<(), IdbError> {
        self.check(true)?;
        let id = self.source(name)?.id;
        self.drop_prefix(kv, &self.data_prefix(id));
        self.drop_prefix(kv, &self.indexes_prefix(id));
        Ok(())
    }

    pub fn commit(mut self, kv: &dyn KvStore, quota_bytes: usize) -> Result<(), IdbError> {
        if self.aborted || self.finished {
            return Err(IdbError::InvalidStateError);
        }
        if self.mode != TxMode::ReadOnly {
            let key = metadata_key(&self.db_name);
            let bytes = encode_metadata(&self.meta_snapshot)?;
            if kv.get(&key).as_ref() != Some(&bytes) {
                self.stage(kv, key.clone(), Some(bytes));
            }
            if !self.overlay.is_empty() {
                let _guard = self.lease.write_gate.lock().unwrap();
                if kv.get(&key).is_none() && kv.list_prefix("m/").len() >= self.limits.max_databases {
                    return Err(IdbError::QuotaExceededError);
                }
                if self.delta_bytes > 0 {
                    let total = kv.approx_bytes() as u128 + self.delta_bytes as u128;
                    if total > quota_bytes.min(self.limits.quota_bytes) as u128 {
                        return Err(IdbError::QuotaExceededError);
                    }
                }
                let ops: Vec<_> = std::mem::take(&mut self.overlay)
                    .into_iter()
                    .map(|(key, value)| match value {
                        Some(bytes) => KvOp::Put(key, bytes),
                        None => KvOp::Delete(key),
                    })
                    .collect();
                kv.apply_batch(&ops).map_err(|_| IdbError::UnknownError)?;
            }
        }
        self.finished = true;
        self.lease.committed = true;
        Ok(())
    }

    pub fn abort(self) {
        drop(self);
    }
}
