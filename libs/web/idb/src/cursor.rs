#![forbid(unsafe_code)]
use crate::{IdbError, IdbKey, IdbKeyRange, IdbValue, TransactionState, TxMode};
use makepad_web_net::KvStore;
use std::cmp::Ordering;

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

    pub(crate) fn reverse(self) -> bool {
        matches!(self, Self::Prev | Self::PrevUnique)
    }

    fn order(self, comparison: Ordering) -> Ordering {
        if self.reverse() {
            comparison.reverse()
        } else {
            comparison
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorRow {
    pub key: IdbKey,
    pub primary_key: IdbKey,
}

pub struct Cursor {
    pub current: Option<CursorRow>,
    store: String,
    store_id: u64,
    index: Option<String>,
    index_id: Option<u64>,
    direction: CursorDirection,
    range: Option<IdbKeyRange>,
    rows: Vec<CursorRow>,
    position: usize,
    revision: u64,
}

impl Cursor {
    pub fn open(
        kv: &dyn KvStore,
        tx: &TransactionState,
        store_name: &str,
        index_name: Option<&str>,
        range: Option<IdbKeyRange>,
        direction: CursorDirection,
    ) -> Result<Self, IdbError> {
        let rows = tx.rows(kv, store_name, index_name, range.as_ref(), direction, None)?;
        let store = tx.source(store_name)?;
        Ok(Self {
            current: rows.first().cloned(),
            store: store_name.to_owned(),
            store_id: store.id,
            index: index_name.map(str::to_owned),
            index_id: index_name.map(|name| store.indexes[name].id),
            direction,
            range,
            rows,
            position: 0,
            revision: tx.revision,
        })
    }

    fn check(&self, tx: &TransactionState) -> Result<&CursorRow, IdbError> {
        let store = tx.source(&self.store).map_err(|error| {
            if error == IdbError::NotFoundError {
                IdbError::InvalidStateError
            } else {
                error
            }
        })?;
        if store.id != self.store_id
            || self.index.as_ref().and_then(|name| store.indexes.get(name).map(|i| i.id)) != self.index_id
        {
            return Err(IdbError::InvalidStateError);
        }
        self.current.as_ref().ok_or(IdbError::InvalidStateError)
    }

    fn refresh(&mut self, kv: &dyn KvStore, tx: &TransactionState) -> Result<bool, IdbError> {
        if self.revision == tx.revision {
            return Ok(false);
        }
        self.rows = tx.rows(kv, &self.store, self.index.as_deref(), self.range.as_ref(), self.direction, None)?;
        self.revision = tx.revision;
        Ok(true)
    }

    fn set_position(&mut self, position: usize) {
        self.position = position.min(self.rows.len());
        self.current = self.rows.get(self.position).cloned();
    }

    pub fn advance(&mut self, kv: &dyn KvStore, tx: &TransactionState, n: u32) -> Result<(), IdbError> {
        if n == 0 {
            return Err(IdbError::TypeError);
        }
        self.check(tx)?;
        let next = if self.refresh(kv, tx)? {
            // Mutation may have removed or moved the current record. Seek by its recorded keys.
            let current = self.current.as_ref().unwrap();
            self.rows.partition_point(|row| {
                let mut ord = row.key.cmp(&current.key);
                if !self.direction.unique() {
                    ord = ord.then_with(|| row.primary_key.cmp(&current.primary_key));
                }
                self.direction.order(ord).is_le()
            })
        } else {
            self.position + 1
        };
        self.set_position(next.saturating_add(n as usize - 1));
        Ok(())
    }

    pub fn continue_to(
        &mut self,
        kv: &dyn KvStore,
        tx: &TransactionState,
        key: Option<&IdbKey>,
    ) -> Result<(), IdbError> {
        let Some(key) = key else {
            return self.advance(kv, tx, 1);
        };
        let current = self.check(tx)?;
        key.validate()?;
        if !self.direction.order(key.cmp(&current.key)).is_gt() {
            return Err(IdbError::DataError);
        }
        self.refresh(kv, tx)?;
        let position = self.rows.partition_point(|row| self.direction.order(row.key.cmp(key)).is_lt());
        self.set_position(position);
        Ok(())
    }

    pub fn continue_primary_key(
        &mut self,
        kv: &dyn KvStore,
        tx: &TransactionState,
        key: &IdbKey,
        pk: &IdbKey,
    ) -> Result<(), IdbError> {
        let current = self.check(tx)?;
        if self.index.is_none() || self.direction.unique() {
            return Err(IdbError::InvalidAccessError);
        }
        key.validate()?;
        pk.validate()?;
        let cmp = |row: &CursorRow| row.key.cmp(key).then_with(|| row.primary_key.cmp(pk));
        if !self.direction.order(cmp(current)).is_lt() {
            return Err(IdbError::DataError);
        }
        self.refresh(kv, tx)?;
        let position = self.rows.partition_point(|row| self.direction.order(cmp(row)).is_lt());
        self.set_position(position);
        Ok(())
    }

    pub fn update(
        &self,
        kv: &dyn KvStore,
        tx: &mut TransactionState,
        value: &mut IdbValue,
    ) -> Result<IdbKey, IdbError> {
        let pk = self.check(tx)?.primary_key.clone();
        if tx.mode == TxMode::ReadOnly {
            return Err(IdbError::ReadOnlyError);
        }
        let explicit = match &tx.source(&self.store)?.key_path {
            Some(path) if value.extract_key(path)?.as_ref() != Some(&pk) => return Err(IdbError::DataError),
            Some(_) => None,
            None => Some(pk),
        };
        tx.put(kv, &self.store, value, explicit, false)
    }

    pub fn delete(&self, kv: &dyn KvStore, tx: &mut TransactionState) -> Result<(), IdbError> {
        let range = IdbKeyRange::only(self.check(tx)?.primary_key.clone());
        tx.delete(kv, &self.store, &range)
    }
}
