#![forbid(unsafe_code)]

//! IndexedDB key ordering, structured storage, transactions and database connections.
mod cursor;
mod engine;
mod key;
mod schema;
mod tx;
mod wire_codec;

pub use cursor::*;
pub use engine::*;
pub use key::*;
pub use schema::*;
pub use tx::*;
pub use wire_codec::*;

use makepad_web_net::{DiskKvStore, KvStore, MemoryKvStore, NetError, Origin};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdbError {
    AbortError,
    ConstraintError,
    DataCloneError,
    DataError,
    InvalidAccessError,
    InvalidStateError,
    NotFoundError,
    QuotaExceededError,
    ReadOnlyError,
    SecurityError,
    SyntaxError,
    TransactionInactiveError,
    TypeError,
    UnknownError,
    VersionError,
}

impl IdbError {
    pub fn name(self) -> &'static str {
        match self {
            Self::AbortError => "AbortError",
            Self::ConstraintError => "ConstraintError",
            Self::DataCloneError => "DataCloneError",
            Self::DataError => "DataError",
            Self::InvalidAccessError => "InvalidAccessError",
            Self::InvalidStateError => "InvalidStateError",
            Self::NotFoundError => "NotFoundError",
            Self::QuotaExceededError => "QuotaExceededError",
            Self::ReadOnlyError => "ReadOnlyError",
            Self::SecurityError => "SecurityError",
            Self::SyntaxError => "SyntaxError",
            Self::TransactionInactiveError => "TransactionInactiveError",
            Self::TypeError => "TypeError",
            Self::UnknownError => "UnknownError",
            Self::VersionError => "VersionError",
        }
    }
}

impl fmt::Display for IdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}
impl std::error::Error for IdbError {}
impl From<NetError> for IdbError {
    fn from(_: NetError) -> Self {
        Self::UnknownError
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IdbLimits {
    pub quota_bytes: usize,
    pub max_databases: usize,
    pub max_stores: usize,
    pub max_indexes: usize,
    pub max_record_bytes: usize,
}

impl Default for IdbLimits {
    fn default() -> Self {
        Self {
            quota_bytes: 128 * 1024 * 1024,
            max_databases: 64,
            max_stores: 64,
            max_indexes: 32,
            max_record_bytes: 32 * 1024 * 1024,
        }
    }
}

type OriginStore = Mutex<Option<Arc<dyn KvStore>>>;

#[derive(Default)]
pub struct IdbStorageProvider {
    profile_dir: Option<PathBuf>,
    stores: Mutex<HashMap<Origin, Arc<OriginStore>>>,
}

impl IdbStorageProvider {
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn profile(profile_dir: PathBuf) -> Self {
        Self { profile_dir: Some(profile_dir), ..Self::default() }
    }

    pub fn store(&self, origin: &Origin) -> Result<Arc<dyn KvStore>, IdbError> {
        if matches!(origin, Origin::Opaque(_)) {
            return Err(IdbError::SecurityError);
        }
        let slot = self.stores.lock().map_err(|_| IdbError::UnknownError)?.entry(origin.clone()).or_default().clone();
        let mut opened = slot.lock().map_err(|_| IdbError::UnknownError)?;
        if let Some(store) = opened.as_ref() {
            return Ok(store.clone());
        }
        let store: Arc<dyn KvStore> = match &self.profile_dir {
            Some(dir) => Arc::new(DiskKvStore::open(dir, &origin.to_string())?),
            None => Arc::new(MemoryKvStore::default()),
        };
        *opened = Some(store.clone());
        Ok(store)
    }
}
