//! Host adapters for the arm64 soft VM (`std`, no unsafe code, no external
//! crates):
//!
//! - [`host_base_fs`]: the lazy workspace base. [`HostBaseFs::scan`] walks a
//!   host directory for metadata only (no file body is read) into a
//!   [`BaseMetaTree`], and projects a sanitized virtual `.git/` (the current
//!   branch, tags and objects; no remotes, other branches, credentials,
//!   hooks or host paths) for plain repositories and linked worktrees alike.
//!   [`HostBaseContentProvider`] serves bodies on demand through
//!   symlink-safe opens and a byte-capped LRU chunk cache.
//! - [`host_entropy`]: [`OsEntropySource`], the host CSPRNG behind the guest's
//!   `RNDR` and the resume seed. It fails closed, never weak.
#![forbid(unsafe_code)]

mod git_index;
mod host_content;
mod host_git;

pub mod host_base_fs;
pub mod host_entropy;

#[cfg(all(test, unix))]
mod tests;

pub use host_base_fs::{GitProjection, HostBaseFs, ScanReport, DEFAULT_LRU_CAP_BYTES};
pub use host_content::{HostBaseContentProvider, HostCacheStats, CACHE_CHUNK_BYTES, CACHE_CHUNK_OVERHEAD};
pub use host_entropy::OsEntropySource;
pub use makepad_os_arm64_softvm::{BaseContentProvider, BaseMetaEntry, BaseMetaTree, EntropySource, SeededEntropy};
