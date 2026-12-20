#![forbid(unsafe_code)]
use crate::key::append_key;
use crate::storage_iface::{Transaction, View};
use crate::tx::{data_prefix, index_prefix, INDEX_PREFIX_LEN};
use crate::{
    decode_key, decode_key_prefix, IdbError, IdbKey, IdbKeyRange, IdbKvBackend,
    IdbName, IdbValue, StoreMeta, TransactionState, TxMode,
};
use makepad_web_paged_store::{prefix_successor, Cursor as TreeCursor, Direction, Row};
use std::cmp::Ordering;
use std::ops::Bound::{self, Excluded, Included};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorDirection {
    Next,
    NextUnique,
    Prev,
    PrevUnique,
}

impl CursorDirection {
    pub(crate) fn unique(self) -> bool {
        matches!(self, Self::NextUnique | Self::PrevUnique)
    }

    fn order(self, comparison: Ordering) -> Ordering {
        match self {
            Self::Prev | Self::PrevUnique => comparison.reverse(),
            Self::Next | Self::NextUnique => comparison,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorRow {
    pub key: IdbKey,
    pub primary_key: IdbKey,
}

struct Source {
    prefix: Vec<u8>,
    store_id: u64,
    index_id: Option<u64>,
}

impl Source {
    fn target(&self, key: &IdbKey) -> Vec<u8> {
        let mut entry = self.prefix.clone();
        append_key(&mut entry, key);
        entry
    }

    fn decode(&self, entry: &[u8]) -> Result<CursorRow, IdbError> {
        let mut suffix = entry.strip_prefix(self.prefix.as_slice()).ok_or(IdbError::UnknownError)?;
        if self.index_id.is_some() {
            Ok(CursorRow { key: decode_key_prefix(&mut suffix)?, primary_key: decode_key(suffix)? })
        } else {
            let key = decode_key(suffix)?;
            Ok(CursorRow { key: key.clone(), primary_key: key })
        }
    }

    fn bound(&self, range: Option<&IdbKeyRange>, lower: bool) -> Result<Bound<Vec<u8>>, IdbError> {
        let (key, open) = match range {
            Some(r) if lower => (r.lower.as_ref(), r.lower_open),
            Some(r) => (r.upper.as_ref(), r.upper_open),
            None => (None, false),
        };
        let Some(key) = key else {
            // Both IDB prefixes start below 0xff and always have a successor.
            if lower { return Ok(Included(self.prefix.clone())); }
            return Ok(Excluded(prefix_successor(&self.prefix).unwrap()));
        };
        key.validate()?;
        let entry = self.target(key);
        Ok(if self.index_id.is_some() {
            // A key-only bound brackets the entire group of primary keys.
            let edge = if lower == open { prefix_successor(&entry).unwrap() } else { entry };
            if lower { Included(edge) } else { Excluded(edge) }
        } else if open {
            Excluded(entry)
        } else {
            Included(entry)
        })
    }
}

/// The tree cursor rejects an out-of-range group length as an invalid key.
fn group_length(entry: &[u8]) -> usize {
    let Some(mut suffix) = entry.get(INDEX_PREFIX_LEN..) else { return usize::MAX };
    if decode_key_prefix(&mut suffix).is_err() { return usize::MAX }
    entry.len() - suffix.len()
}

pub(crate) struct Scan<'a> {
    pub(crate) view: &'a View,
    source: Source,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
}

impl Transaction {
    pub(crate) fn scan(
        &self, kv: &dyn IdbKvBackend, store: &StoreMeta,
        index: Option<IdbName>, range: Option<&IdbKeyRange>,
    ) -> Result<Scan<'_>, IdbError> {
        let index_id = match index {
            Some(name) => Some(store.indexes.get(&name).ok_or(IdbError::NotFoundError)?.id),
            None => None,
        };
        let prefix = index_id.map_or_else(|| data_prefix(store.id), |id| index_prefix(store.id, id));
        let source = Source { prefix, store_id: store.id, index_id };
        let lower = source.bound(range, true)?;
        let upper = source.bound(range, false)?;
        Ok(Scan { view: self.checked_view(kv)?, source, lower, upper })
    }
}

impl Scan<'_> {
    pub(crate) fn count(&self) -> Result<u64, IdbError> {
        Ok(self.view.count(self.lower.as_ref().map(Vec::as_slice), self.upper.as_ref().map(Vec::as_slice))?)
    }

    pub(crate) fn cursor(&self, direction: CursorDirection) -> Result<TreeCursor, IdbError> {
        let lower = self.lower.as_ref().map(Vec::as_slice);
        let upper = self.upper.as_ref().map(Vec::as_slice);
        let cursor = self.view.scan(lower, upper, match direction {
            CursorDirection::Next => Direction::Next,
            CursorDirection::NextUnique => Direction::NextUnique,
            CursorDirection::Prev => Direction::Prev,
            CursorDirection::PrevUnique => Direction::PrevUnique,
        })?;
        Ok(if self.source.index_id.is_some() && direction.unique() {
            cursor.with_group_prefix(group_length)
        } else {
            cursor
        })
    }

    pub(crate) fn collect<T>(
        &self, direction: CursorDirection, keys_only: bool, count: Option<usize>,
        decode: impl Fn(Row) -> Result<T, IdbError>,
    ) -> Result<Vec<T>, IdbError> {
        let cursor = self.cursor(direction)?;
        let mut cursor = if keys_only { cursor.keys_only() } else { cursor };
        let mut rows = Vec::new();
        while count.is_none_or(|limit| rows.len() < limit) {
            let Some(row) = cursor.next_row(self.view)? else { break };
            rows.push(decode(row)?);
        }
        Ok(rows)
    }

    pub(crate) fn rows(&self, direction: CursorDirection, count: Option<usize>) -> Result<Vec<CursorRow>, IdbError> {
        self.collect(direction, true, count, |(key, _)| self.source.decode(&key))
    }
}

pub struct Cursor {
    pub current: Option<CursorRow>,
    source: Source,
    tree: TreeCursor,
    direction: CursorDirection,
}

impl Cursor {
    pub fn open<N: Into<IdbName>>(
        kv: &dyn IdbKvBackend,
        tx: &TransactionState,
        store_name: N,
        index_name: Option<N>,
        range: Option<IdbKeyRange>,
        direction: CursorDirection,
    ) -> Result<Self, IdbError> {
        let store = tx.source(&store_name.into())?;
        let scan = tx.storage.scan(kv, store, index_name.map(Into::into), range.as_ref())?;
        let tree = scan.cursor(direction)?.keys_only();
        let mut cursor = Self { current: None, source: scan.source, tree, direction };
        cursor.seek(scan.view, None, 1)?;
        Ok(cursor)
    }

    /// The present names of the store and index, which a rename may have changed since `open`.
    pub fn source<'a>(&self, tx: &'a TransactionState) -> Result<(&'a IdbName, Option<&'a IdbName>), IdbError> {
        let store = tx.schema()?.stores.iter().find(|(_, store)| store.id == self.source.store_id);
        let (store_name, store) = store.ok_or(IdbError::InvalidStateError)?;
        let Some(id) = self.source.index_id else { return Ok((store_name, None)) };
        let index = store.indexes.iter().find(|(_, index)| index.id == id).ok_or(IdbError::InvalidStateError)?;
        Ok((store_name, Some(index.0)))
    }

    fn position<'a>(&self, tx: &'a TransactionState) -> Result<(&'a IdbName, &CursorRow), IdbError> {
        let (store, _) = self.source(tx)?;
        let row = self.current.as_ref().ok_or(IdbError::InvalidStateError)?;
        Ok((store, row))
    }

    fn seek(&mut self, view: &View, target: Option<&[u8]>, n: u32) -> Result<(), IdbError> {
        let mut row = match target {
            Some(key) => self.tree.continue_to(view, key)?,
            None => self.tree.next_row(view)?,
        };
        for _ in 1..n {
            if row.is_none() { break }
            row = self.tree.next_row(view)?;
        }
        self.current = row.map(|(entry, _)| self.source.decode(&entry)).transpose()?;
        Ok(())
    }

    pub fn advance(&mut self, kv: &dyn IdbKvBackend, tx: &TransactionState, n: u32) -> Result<(), IdbError> {
        if n == 0 {
            return Err(IdbError::TypeError);
        }
        self.position(tx)?;
        self.seek(tx.storage.checked_view(kv)?, None, n)
    }

    pub fn continue_to(
        &mut self,
        kv: &dyn IdbKvBackend,
        tx: &TransactionState,
        key: Option<&IdbKey>,
    ) -> Result<(), IdbError> {
        let Some(key) = key else {
            return self.advance(kv, tx, 1);
        };
        let (_, current) = self.position(tx)?;
        key.validate()?;
        if !self.direction.order(key.cmp(&current.key)).is_gt() {
            return Err(IdbError::DataError);
        }
        let view = tx.storage.checked_view(kv)?;
        let mut target = self.source.target(key);
        // Prev selects the highest primary key. PrevUnique uses the tree's group seek.
        if self.source.index_id.is_some() && self.direction == CursorDirection::Prev {
            target.push(0xff);
        }
        self.seek(view, Some(&target), 1)
    }

    pub fn continue_primary_key(
        &mut self,
        kv: &dyn IdbKvBackend,
        tx: &TransactionState,
        key: &IdbKey,
        pk: &IdbKey,
    ) -> Result<(), IdbError> {
        let (_, current) = self.position(tx)?;
        if self.source.index_id.is_none() || self.direction.unique() {
            return Err(IdbError::InvalidAccessError);
        }
        key.validate()?;
        pk.validate()?;
        let cmp = current.key.cmp(key).then_with(|| current.primary_key.cmp(pk));
        if !self.direction.order(cmp).is_lt() {
            return Err(IdbError::DataError);
        }
        let view = tx.storage.checked_view(kv)?;
        let mut target = self.source.target(key);
        append_key(&mut target, pk);
        self.seek(view, Some(&target), 1)
    }

    pub fn update(
        &self,
        kv: &dyn IdbKvBackend,
        tx: &mut TransactionState,
        value: &mut IdbValue,
    ) -> Result<IdbKey, IdbError> {
        let (store, row) = self.position(tx)?;
        if tx.mode == TxMode::ReadOnly {
            return Err(IdbError::ReadOnlyError);
        }
        let explicit = match &tx.source(store)?.key_path {
            Some(path) if value.extract_key(path, tx.limits.quota_bytes)?.as_ref() != Some(&row.primary_key) => return Err(IdbError::DataError),
            Some(_) => None,
            None => Some(row.primary_key.clone()),
        };
        tx.put(kv, store.clone(), value, explicit, false)
    }

    pub fn delete(&self, kv: &dyn IdbKvBackend, tx: &mut TransactionState) -> Result<(), IdbError> {
        let (store, row) = self.position(tx)?;
        tx.delete(kv, store.clone(), &IdbKeyRange::only(row.primary_key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdbAtom, IdbEngine, KeyPath, OpenResult};
    use makepad_web_net::Origin;

    #[test]
    fn binary_group_seek_brackets_every_primary_key() {
        use CursorDirection::{NextUnique, Prev, PrevUnique};
        use IdbKey::{Array, Binary, Number};

        assert_eq!(prefix_successor(&data_prefix(u64::MAX)), Some(vec![3]));
        assert_eq!(prefix_successor(&index_prefix(u64::MAX, u64::MAX)), Some(vec![4]));
        let engine = IdbEngine::default();
        let site = Origin::Tuple { scheme: "https".into(), host: "binary.example".into(), port: 443 };
        let storage = engine.store(&site).unwrap();
        let kv = storage.as_ref();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("expected upgrade") };
        tx.create_object_store("s", None, false).unwrap();
        tx.create_index(kv, "s", "i", KeyPath::Single(String::new()), false, false).unwrap();
        let group = Binary(vec![0, 0xff]);
        let pk = |n| Array(vec![Binary(vec![0xff, 0]), Number(n)]);
        for (i, key) in [Binary(vec![0]), group.clone(), group.clone(), Binary(vec![0, 0xff, 0])].iter().enumerate() {
            tx.add(kv, "s", &mut IdbValue::from_key(key), Some(pk(i as f64))).unwrap();
        }
        let range = IdbKeyRange::only(group.clone());
        assert_eq!(tx.count(kv, "s", Some("i"), Some(&range)), Ok(2));
        for (direction, expected) in [(NextUnique, 1.), (PrevUnique, 1.), (Prev, 2.)] {
            let mut cursor = Cursor::open(kv, &tx, "s", Some("i"), None, direction).unwrap();
            cursor.continue_to(kv, &tx, Some(&group)).unwrap();
            assert_eq!(cursor.current, Some(CursorRow { key: group.clone(), primary_key: pk(expected) }));
        }
    }

    #[test]
    fn continuation_clamps_to_the_original_range_and_keeps_source_identity() {
        use CursorDirection::{Next, Prev, PrevUnique};
        use IdbKey::Number;

        let engine = IdbEngine::default();
        let site = Origin::Tuple { scheme: "https".into(), host: "cursor.example".into(), port: 443 };
        let storage = engine.store(&site).unwrap();
        let kv = storage.as_ref();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("expected upgrade") };
        tx.create_object_store("s", None, true).unwrap();
        let index = |tx: &mut TransactionState| tx.create_index(kv, "s", "i", KeyPath::Single(String::new()), false, false).unwrap();
        index(&mut tx);
        for n in [1., 1., 2., 2., 3., 3., 4., 4.] {
            tx.add(kv, "s", &mut IdbAtom::Number(n).into(), None).unwrap();
        }
        let range = IdbKeyRange::bound(Number(1.), Number(4.), true, true).unwrap();
        assert_eq!(tx.count(kv, "s", Some("i"), Some(&range)), Ok(4));
        assert!(tx.get_all_keys(kv, "s", None, Some(0)).unwrap().is_empty());
        let rows = tx.rows(kv, "s", Some("i"), Some(&range), Next, Some(1)).unwrap();
        assert_eq!(rows, [CursorRow { key: Number(2.), primary_key: Number(3.) }]);
        let store = IdbName::from("s");
        assert_eq!(tx.pinned_row(kv, &store, &rows[0]).unwrap().unwrap().root, IdbAtom::Number(2.));
        let other = Origin::Tuple { scheme: "https".into(), host: "other.example".into(), port: 443 };
        let other = engine.store(&other).unwrap();
        assert!(matches!(tx.pinned_row(other.as_ref(), &store, &rows[0]), Err(IdbError::SecurityError)));
        assert_eq!(tx.count(other.as_ref(), "s", None, None), Err(IdbError::SecurityError));
        let invalid = IdbKeyRange::only(Number(f64::NAN));
        assert_eq!(tx.count(other.as_ref(), "s", None, Some(&invalid)), Err(IdbError::DataError));

        for (dir, key, pk) in [(Next, Number(4.), Number(7.)), (Prev, Number(1.), Number(2.))] {
            let open = || Cursor::open(kv, &tx, "s", Some("i"), Some(range.clone()), dir).unwrap();
            let mut cursor = open();
            cursor.continue_to(kv, &tx, Some(&key)).unwrap();
            assert!(cursor.current.is_none());
            let mut cursor = open();
            cursor.continue_primary_key(kv, &tx, &key, &pk).unwrap();
            assert!(cursor.current.is_none());
        }
        let mut unique = Cursor::open(kv, &tx, "s", Some("i"), None, PrevUnique).unwrap();
        unique.delete(kv, &mut tx).unwrap();
        assert_eq!(unique.current, Some(CursorRow { key: Number(4.), primary_key: Number(7.) }));
        unique.advance(kv, &tx, 2).unwrap();
        assert_eq!(unique.current, Some(CursorRow { key: Number(2.), primary_key: Number(3.) }));
        tx.delete_index(kv, "s", "i").unwrap();
        index(&mut tx);
        assert_eq!(unique.advance(kv, &tx, 1), Err(IdbError::InvalidStateError));

        // A malformed later key must not be decoded by open or a one-row read.
        let mut invalid = data_prefix(tx.source(&"s".into()).unwrap().id);
        invalid.push(0xff);
        tx.storage.statement(tx.limits.quota_bytes, |writer| {
            writer.put(&invalid, &crate::encode_value(&IdbAtom::Null.into())?)?;
            Ok(())
        }).unwrap();
        let mut cursor = Cursor::open(kv, &tx, "s", None, None, Next).unwrap();
        assert_eq!(tx.rows(kv, "s", None, None, Next, Some(1)), Ok(vec![cursor.current.clone().unwrap()]));
        assert_eq!(cursor.advance(kv, &tx, 7), Err(IdbError::DataError));
        tx.delete_object_store(kv, "s").unwrap();
        tx.create_object_store("s", None, true).unwrap();
        assert_eq!(cursor.advance(kv, &tx, 1), Err(IdbError::InvalidStateError));
    }
}
