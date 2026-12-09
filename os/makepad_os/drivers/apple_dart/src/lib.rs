//! Apple Silicon DART: the IOMMU in front of every DMA master on M1..M5 SoCs.
//!
//! Three register generations share one driver: T8020 (M1), T6000 (M1 Pro/Max/Ultra) and
//! T8110 (M2, M3, M4, M5). Each stream id (SID) is disabled, in bypass, or translating through a
//! page-table tree of 16 KiB tables of 2048 eight-byte entries (11 index bits per level, 14
//! offset bits per page): 2 levels on T8020, 3 on T6000, and on T8110 2 or 3 levels as its
//! `PARAMS3` IOVA width needs (4 levels only as the fallback when `PARAMS3` reads 0).
//!
//! The logic is written against [`MmioBus`] and core's `DmaAlloc`/`Clock`, so the host tests
//! run it on a mock register file and walk the page tables in mock DMA memory exactly as the
//! hardware would.
//!
//! Costs: `map_iova`/`unmap_iova` of n pages touch `levels` entries per page plus one table
//! allocation per new 32 MiB (L-1) region, then one TLB invalidation per call; `translate` is a
//! `levels`-entry software walk.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dart;
pub mod layout;
pub mod locked;
pub mod mmio;

pub use dart::{Dart, DartFault, FaultKind, IoProt, StreamMode};
pub use layout::{DartGen, PteFormat, DART_PAGE_SHIFT, DART_PAGE_SIZE, PTES_PER_TABLE};
pub use locked::{AttachError, LockedStream, Owner, PtWindow};
pub use mmio::MmioBus;
