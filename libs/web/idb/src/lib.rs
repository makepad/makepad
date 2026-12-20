#![forbid(unsafe_code)]

//! IndexedDB key ordering, structured storage, transactions and database connections.
// Stable broker tags. The same list declares the error and its DOM name.
macro_rules! idb_errors {
    ($emit:ident) => {
        $emit!(IdbError,
            0 => AbortError, 1 => ConstraintError, 2 => DataCloneError, 3 => DataError,
            4 => InvalidAccessError, 5 => InvalidStateError, 6 => NotFoundError, 7 => QuotaExceededError,
            8 => ReadOnlyError, 9 => SecurityError, 10 => StrictUnavailable, 11 => SyntaxError,
            12 => TransactionInactiveError, 13 => TypeError, 14 => UnknownError, 15 => VersionError,
        );
    };
}

mod broker;
mod cursor;
mod migrate;
mod engine;
mod key;
mod schema;
mod storage_iface;
mod verify;
mod tx;
mod wire_codec;
mod worker;

pub use broker::*;
pub use cursor::*;
pub use engine::*;
pub use key::*;
/// Storage types for hosts supplying an IndexedDB filesystem or reading a snapshot.
pub use makepad_web_paged_store as paged_store;
pub use paged_store::{BlobId, BlobInfo, BlobPin};
pub use schema::*;
pub use storage_iface::{IdbCommit, IdbDatabase, IdbKvBackend, IdbSnapshot};
pub(crate) use storage_iface::app_header;
pub use verify::verify_database;
pub use makepad_web_net::origin::StorageKey;
pub use tx::*;
pub use wire_codec::*;
pub use worker::*;

use std::fmt;
use std::path::PathBuf;

macro_rules! declare_errors {
    (IdbError, $($tag:literal => $kind:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum IdbError { $($kind,)+ }

        impl IdbError {
            pub fn name(self) -> &'static str {
                // A missing strict-durability backend is an internal distinction.
                let error = if self == Self::StrictUnavailable { Self::UnknownError } else { self };
                match error { $(Self::$kind => stringify!($kind),)+ }
            }
        }
    };
}
idb_errors!(declare_errors);

impl fmt::Display for IdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}
impl std::error::Error for IdbError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdbLimits {
    pub quota_bytes: usize,
    /// The counts bound what opening, listing and committing must read and rewrite, which the byte
    /// quota alone would leave at millions of empty definitions. Passing one is a
    /// `QuotaExceededError`, as for bytes.
    pub max_databases: usize,
    /// For each database.
    pub max_stores: usize,
    /// For each object store.
    pub max_indexes: usize,
    pub max_record_bytes: usize,
}

impl Default for IdbLimits {
    fn default() -> Self {
        Self {
            // Configurable origin policy for logical data, excluding WAL and spill files.
            quota_bytes: 2 << 30,
            max_databases: 10_000,
            max_stores: 10_000,
            max_indexes: 1_000,
            max_record_bytes: 2 << 30,
        }
    }
}

impl IdbLimits {
    pub(crate) fn at_database_limit(&self, snapshot: &IdbSnapshot) -> bool {
        snapshot.database_count() >= self.max_databases
    }
}

#[derive(Default)]
pub struct IdbStorageProvider {
    profile_dir: Option<PathBuf>,
}

impl IdbStorageProvider {
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn profile(profile_dir: PathBuf) -> Self {
        Self { profile_dir: Some(profile_dir) }
    }
}
