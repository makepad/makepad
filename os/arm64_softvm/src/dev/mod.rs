//! Board devices: GICv2, Generic Timer, PL011, PSCI, the FDT builder, and the
//! two VirtIO-MMIO slots (multiport `virtio-console`, `virtio-fs` over the
//! lazy copy-on-write workspace).
pub mod cow_fs;
pub mod cow_fs_base;
pub mod cow_fs_diff;
mod cow_fs_job;
mod cow_fs_refs;
pub mod cow_fs_ops;
pub mod cow_fs_vfs;
mod fallible_map;
pub mod fdt;
pub mod fuse_wire;
pub mod gicv2;
pub mod pl011;
pub mod psci;
pub mod timer;
pub mod virtio_console;
pub mod virtio_fs;
mod virtio_fs_ops;
mod virtio_fs_state;
mod virtio_chain;
pub mod virtio_mmio;
#[cfg(test)]
mod s4_fs_fix_tests;
#[cfg(test)]
mod s4_fs_tests;
#[cfg(test)]
mod s4_fs_harness;
#[cfg(test)]
mod s4_tests;
#[cfg(test)]
pub(crate) mod virtio_test_driver;

pub use cow_fs::{BaseContentProvider, BaseMetaEntry, BaseMetaTree, CowOverlayFs, FsAttr, OverlayDiffEntry, OverlayLimits, PreparedBase, Ts};
pub use cow_fs_base::{BaseProviderStats, EmptyBaseProvider, InMemoryBaseProvider};
pub use cow_fs_ops::SetAttr;
pub use cow_fs_vfs::MountedWorkspace;
pub use fdt::{build_fdt, exact_fdt_len, FdtParams};
pub use gicv2::{GicV2, GicV2State};
pub use pl011::{Pl011State, Pl011Uart};
pub use timer::{GenericTimer, GenericTimerState};
pub use virtio_console::{ConsoleControl, ConsolePortState, VirtioConsoleDevice, VirtioConsoleSnapshot};
pub use virtio_fs::{FuseServerState, OpenHandle, VirtioFsDevice};
pub use virtio_mmio::{
    chain_cost, ProcessOutcome, QueueError, VirtioDevice, VirtioMmio, VirtioTransportState, VirtqueueState,
    MAX_CHAINS_PER_POLL,
};
