#![forbid(unsafe_code)]
//! One physical tree per database. Only the directory and quota are shared
//! across an origin. Readers register directly with the tree they use.
use crate::{decode_metadata, encode_metadata, DbMetadata, Durability, IdbError, IdbLimits, IdbName, IdbProfileOwner, TxMode};
use makepad_web_paged_store::{
    self as paged, AppMetaHeader, BlobId, BlobPin, Config, Cursor, Direction, PagedBTree,
    PagedDb, Profile, ReadSnapshot, Row, StagedDb, StoreError, WriteTx,
};
use std::collections::BTreeMap;
use std::io;
use std::ops::Bound;
use std::sync::{Arc, Mutex, RwLock, Weak};

impl From<io::Error> for IdbError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull => Self::QuotaExceededError,
            _ => Self::UnknownError,
        }
    }
}

impl From<StoreError> for IdbError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Io(error) => error.into(),
            StoreError::StrictUnavailable => Self::StrictUnavailable,
            StoreError::Overflow => Self::QuotaExceededError,
            _ => Self::UnknownError,
        }
    }
}

pub(crate) fn app_header(meta: &DbMetadata) -> AppMetaHeader {
    AppMetaHeader {
        app_version: meta.version,
        app_tag: meta.name.as_utf16().iter().flat_map(|u| u.to_le_bytes()).collect(),
    }
}

fn metadata(snapshot: &ReadSnapshot) -> paged::Result<DbMetadata> {
    let bad = StoreError::Corrupt("invalid database metadata");
    let bytes = snapshot.get(&[1])?.filter(|b| b.starts_with(b"IDBM02")).ok_or(bad)?;
    let meta = decode_metadata(&bytes).map_err(|_| StoreError::Corrupt("invalid schema"))?;
    if meta.version == 0 || snapshot.app_header() != &app_header(&meta) {
        return Err(StoreError::Corrupt("metadata projection"))
    }
    Ok(meta)
}

#[derive(Default)]
struct State {
    databases: BTreeMap<IdbName, PagedDb>,
    used: i128,
    reserved: i128,
    reserved_databases: usize,
    fenced: bool,
}

impl State {
    fn available(&self) -> Result<(), IdbError> {
        if self.fenced { Err(IdbError::UnknownError) } else { Ok(()) }
    }
}

struct Origin {
    profile: Arc<Profile>,
    owner: Weak<IdbProfileOwner>,
    path: String,
    state: Mutex<State>,
    snapshot_gate: Arc<RwLock<()>>,
}

impl Origin {
    fn result<T>(&self, result: paged::Result<T>) -> Result<T, IdbError> {
        if matches!(result, Err(StoreError::Fenced)) { self.state.lock().unwrap().fenced = true; }
        Ok(result?)
    }

    fn watch(self: &Arc<Self>, db: &PagedDb) {
        let weak = Arc::downgrade(self);
        let uuid = db.uuid();
        db.on_reclaim(move |db| {
            if let Some(origin) = weak.upgrade() { origin.maintain(uuid, db); }
        });
    }

    fn maintain(self: &Arc<Self>, uuid: paged::Uuid, db: Option<PagedDb>) {
        let Some(owner) = self.owner.upgrade() else { return };
        let Some(pool) = owner.workers.get() else { return };
        let origin = self.clone();
        pool.maintain(uuid, move || {
            let result = if let Some(db) = db {
                let checkpoint = if db.wal_pressure().checkpoint_lag_bytes > 0 {
                    db.try_checkpoint()
                } else { Ok(()) };
                checkpoint.and_then(|_| db.collect_blobs().map(|_| ()))
            } else {
                origin.profile.reap()
            };
            match result {
                Ok(()) | Err(StoreError::Busy | StoreError::Deleted) => {}
                Err(err) => {
                    eprintln!("IndexedDB maintenance: {err}");
                    let _ = origin.result::<()>(Err(err));
                }
            }
        });
    }
}

pub(crate) struct OriginStore(Arc<Origin>);

impl OriginStore {
    pub(crate) fn open(profile: Arc<Profile>, key: &[u8], owner: Weak<IdbProfileOwner>,
        snapshot_gate: Arc<RwLock<()>>) -> Result<Self, IdbError> {
        let mut state = State::default();
        for db in profile.open_origin(key, Config::default(), &|_, snapshot| metadata(snapshot).map(drop))? {
            let snapshot = db.snapshot()?;
            let name = metadata(&snapshot)?.name;
            state.used += usage(&snapshot);
            if state.databases.insert(name, db).is_some() { return Err(IdbError::UnknownError); }
        }
        let origin = Arc::new(Origin {
            profile, owner, path: Profile::origin_path(key), state: Mutex::new(state), snapshot_gate,
        });
        for db in origin.state.lock().unwrap().databases.values() {
            origin.watch(db);
            if db.wal_pressure().checkpoint_lag_bytes > 0 { origin.maintain(db.uuid(), Some(db.clone())); }
        }
        Ok(Self(origin))
    }
}

fn usage(s: &ReadSnapshot) -> i128 {
    i128::from(s.live_kv_bytes()) + i128::from(s.live_blob_bytes())
}

/// Read and maintenance access to a single incarnation. All mutations of
/// logical records go through the scheduler and the origin quota authority.
#[derive(Clone)]
pub struct IdbDatabase {
    db: PagedDb,
    origin: Arc<Origin>,
}

impl IdbDatabase {
    pub fn snapshot(&self) -> Result<ReadSnapshot, IdbError> {
        self.origin.state.lock().unwrap().available()?;
        self.origin.result(self.db.snapshot())
    }

    pub fn verify(&self) -> Result<(), IdbError> {
        self.origin.state.lock().unwrap().available()?;
        crate::verify_database(&self.db)
    }

    pub fn wal_pressure(&self) -> paged::WalPressure { self.db.wal_pressure() }

    pub fn frontiers(&self) -> Result<paged::Frontiers, IdbError> { self.origin.result(self.db.frontiers()) }

    pub fn checkpoint(&self) -> Result<(), IdbError> {
        self.origin.state.lock().unwrap().available()?;
        self.origin.result(self.db.checkpoint())?;
        self.origin.result(self.db.collect_blobs())?;
        Ok(())
    }

    pub fn trim(&self) -> Result<(), IdbError> {
        self.origin.state.lock().unwrap().available()?;
        self.origin.result(self.db.trim())
    }
}

/// A short-lived handle to the origin and its published usage. A transaction
/// captures just one registered read view, independent of other databases.
pub struct IdbSnapshot {
    origin: Arc<Origin>,
    bytes: usize,
    count: usize,
}

impl IdbSnapshot {
    pub fn bytes(&self) -> usize { self.bytes }
    pub(crate) fn database_count(&self) -> usize { self.count }

    pub fn database(&self, name: &IdbName) -> Result<Option<IdbDatabase>, IdbError> {
        Ok(self.tree(name)?.map(|db| IdbDatabase { db, origin: self.origin.clone() }))
    }

    fn tree(&self, name: &IdbName) -> Result<Option<PagedDb>, IdbError> {
        let state = self.origin.state.lock().unwrap();
        state.available()?;
        Ok(state.databases.get(name).cloned())
    }

    pub(crate) fn metadata(&self, name: &IdbName) -> Result<Option<DbMetadata>, IdbError> {
        let Some(db) = self.tree(name)? else { return Ok(None) };
        self.origin.result(metadata(&self.origin.result(db.snapshot())?)).map(Some)
    }

    pub(crate) fn databases(&self) -> Result<Vec<(IdbName, u64)>, IdbError> {
        let state = self.origin.state.lock().unwrap();
        state.available()?;
        state.databases.iter().map(|(name, db)| {
            Ok((name.clone(), db.snapshot()?.app_header().app_version))
        }).collect()
    }

    pub fn reap(&self) -> Result<(), IdbError> { self.origin.result(self.origin.profile.reap()) }

    pub(crate) fn erase(&self, name: &IdbName) -> Result<(), IdbError> {
        let origin = &self.origin;
        // The open FIFO holds this name until removal and the quota update finish.
        let _gate = origin.snapshot_gate.read().unwrap();
        let db = self.tree(name)?.ok_or(IdbError::InvalidStateError)?;
        let bytes = usage(&origin.result(db.snapshot())?);
        if let Err(e) = db.delete_database() {
            // A barrier may have failed after the namespace change.
            if matches!(db.frontiers(), Err(StoreError::Deleted | StoreError::Fenced)) {
                origin.state.lock().unwrap().fenced = true;
            }
            return Err(e.into())
        }
        let mut state = origin.state.lock().unwrap();
        state.databases.remove(name);
        state.used -= bytes;
        drop(state);
        origin.maintain(db.uuid(), None);
        Ok(())
    }

    pub(crate) fn begin(&self, meta: &DbMetadata, mode: TxMode) -> Result<Transaction, IdbError> {
        let origin = self.origin.clone();
        let mut stage = None;
        let database = self.tree(&meta.name)?;
        let view = match &database {
            Some(db) if mode == TxMode::ReadOnly => View::Read(origin.result(db.snapshot())?),
            Some(db) => View::Write(origin.result(db.write())?),
            None if mode == TxMode::VersionChange => {
                let pending = origin.profile.stage_in(&origin.path, &app_header(meta).app_tag, Config::default())?;
                let writer = pending.database().write()?;
                stage = Some(pending);
                View::Write(writer)
            }
            None => return Err(IdbError::InvalidStateError),
        };
        let staged = stage.as_ref().map(|s| s.database().uuid());
        Ok(Transaction { view, stage, reservation: Reservation { origin, bytes: 0, slot: false, database, staged } })
    }
}

/// A failed durability barrier must never expose the candidate to a reader.
pub trait IdbKvBackend: Send + Sync {
    fn snapshot(&self) -> Result<IdbSnapshot, IdbError>;
    fn commit(&self, commit: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError>;
}

/// Opaque, single-use transaction handed to the backend for publication.
pub struct IdbCommit<'a> {
    transaction: Transaction,
    meta: &'a DbMetadata,
    limits: IdbLimits,
}

impl IdbKvBackend for OriginStore {
    fn snapshot(&self) -> Result<IdbSnapshot, IdbError> {
        let state = self.0.state.lock().unwrap();
        state.available()?;
        Ok(IdbSnapshot {
            origin: self.0.clone(), count: state.databases.len(),
            bytes: usize::try_from(state.used).map_err(|_| IdbError::UnknownError)?,
        })
    }

    fn commit(&self, commit: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError> {
        let IdbCommit { transaction, meta, limits } = commit;
        let mut reservation = transaction.reservation;
        let stage = transaction.stage;
        let view = transaction.view;
        let origin = &self.0;
        if !Arc::ptr_eq(origin, &reservation.origin) { return Err(IdbError::SecurityError); }
        let View::Write(tx) = view else { return Err(IdbError::ReadOnlyError) };
        // The transaction lease already excludes other writers to this database.
        let _gate = origin.snapshot_gate.read().unwrap();
        let delta = tx.byte_delta();
        let total = delta.kv + delta.blobs;
        reservation.update(total, limits.quota_bytes, stage.is_some().then_some(limits.max_databases))?;
        let barrier = match durability {
            Durability::Relaxed => paged::Durability::Relaxed,
            Durability::Strict => paged::Durability::Strict,
        };
        origin.result(tx.commit(barrier))?;
        let created = if let Some(stage) = stage {
            // Once rename has been attempted, a failed promotion can leave a
            // complete database on disk. Force fresh recovery before reuse.
            Some(stage.promote().map_err(|e| {
                origin.state.lock().unwrap().fenced = true;
                IdbError::from(e)
            })?)
        } else { None };
        let mut state = origin.state.lock().unwrap();
        if let Some(db) = created {
            origin.watch(&db);
            state.reserved_databases -= 1;
            reservation.slot = false;
            reservation.staged = None;
            reservation.database = Some(db.clone());
            state.databases.insert(meta.name.clone(), db);
        }
        state.used += total;
        state.reserved -= reservation.bytes;
        reservation.bytes = 0;
        Ok(())
    }
}

struct Reservation {
    origin: Arc<Origin>,
    bytes: i128,
    slot: bool,
    database: Option<PagedDb>,
    staged: Option<paged::Uuid>,
}

impl Reservation {
    fn update(&mut self, delta: i128, limit: usize, new_database_limit: Option<usize>) -> Result<(), IdbError> {
        let mut state = self.origin.state.lock().unwrap();
        state.available()?;
        let next = delta.max(0);
        let reserved = state.reserved - self.bytes + next;
        if next > 0 && state.used + reserved > limit as i128 {
            return Err(IdbError::QuotaExceededError)
        }
        // A staged database consumes a slot from commit admission until promotion or rollback.
        if let Some(max) = new_database_limit {
            if state.databases.len() + state.reserved_databases >= max {
                return Err(IdbError::QuotaExceededError)
            }
            state.reserved_databases += 1;
            self.slot = true;
        }
        state.reserved = reserved;
        self.bytes = next;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes != 0 || self.slot {
            let mut state = self.origin.state.lock().unwrap();
            state.reserved -= self.bytes;
            state.reserved_databases -= usize::from(self.slot);
        }
        // A busy writer or an older reader may have deferred collection.
        // Retry only after releasing the transaction's own permit or view.
        if let Some(db) = self.database.take() {
            if db.blob_gc_pending() || db.wal_pressure().checkpoint_lag_bytes > 0 {
                self.origin.maintain(db.uuid(), Some(db));
            }
        } else if let Some(uuid) = self.staged {
            self.origin.maintain(uuid, None);
        }
    }
}

pub(crate) struct Transaction {
    view: View,
    stage: Option<StagedDb>,
    reservation: Reservation,
}

impl Transaction {
    pub(crate) fn checked_view(&self, kv: &dyn IdbKvBackend) -> Result<&View, IdbError> {
        if !Arc::ptr_eq(&kv.snapshot()?.origin, &self.reservation.origin) { return Err(IdbError::SecurityError); }
        Ok(&self.view)
    }

    pub(crate) fn statement<T>(&mut self, limit: usize,
        f: impl FnOnce(&mut WriteTx<'_>) -> Result<T, IdbError>) -> Result<T, IdbError> {
        let View::Write(tx) = &mut self.view else { return Err(IdbError::ReadOnlyError) };
        let mut failure = None;
        let result = tx.statement(|tx| {
            f(tx).and_then(|value| {
                let delta = tx.byte_delta();
                self.reservation.update(delta.kv + delta.blobs, limit, None)?;
                Ok(value)
            }).map_err(|e| {
                failure = Some(e);
                StoreError::Invalid("statement aborted")
            })
        });
        result.map_err(|e| failure.unwrap_or_else(|| e.into()))
    }

    pub(crate) fn commit(mut self, kv: &dyn IdbKvBackend, meta: &DbMetadata, durability: Durability,
        limits: IdbLimits) -> Result<(), IdbError> {
        self.checked_view(kv)?;
        let View::Write(tx) = &mut self.view else { return Ok(()) };
        let bytes = encode_metadata(meta)?;
        if tx.get(&[1])?.as_deref() != Some(&bytes) {
            tx.put(&[1], &bytes)?;
            let header = app_header(meta);
            if tx.app_header() != &header { tx.set_app_header(header)?; }
        }
        kv.commit(IdbCommit { transaction: self, meta, limits }, durability)
    }
}

pub(crate) enum View {
    Read(ReadSnapshot),
    Write(WriteTx<'static>),
}

impl PagedBTree for View {
    fn read_cursor(&self, cursor: &mut Cursor, target: Option<&[u8]>) -> paged::Result<Option<Row>> {
        match self {
            Self::Read(s) => s.read_cursor(cursor, target),
            Self::Write(s) => s.read_cursor(cursor, target),
        }
    }
}

impl View {
    pub(crate) fn get(&self, key: &[u8]) -> paged::Result<Option<Vec<u8>>> {
        match self { Self::Read(s) => s.get(key), Self::Write(s) => s.get(key) }
    }
    pub(crate) fn pin_blob(&self, id: BlobId) -> paged::Result<BlobPin> {
        match self { Self::Read(s) => s.pin_blob(id), Self::Write(s) => s.pin_blob(id) }
    }
    pub(crate) fn scan(&self, start: Bound<&[u8]>, end: Bound<&[u8]>, direction: Direction) -> paged::Result<Cursor> {
        match self { Self::Read(s) => s.scan(start, end, direction), Self::Write(s) => s.scan(start, end, direction) }
    }
    pub(crate) fn count(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> paged::Result<u64> {
        match self { Self::Read(s) => s.count(start, end), Self::Write(s) => s.count(start, end) }
    }
}
