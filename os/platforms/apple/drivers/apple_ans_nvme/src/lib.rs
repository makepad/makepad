//! Apple ANS2 NVMe (`apple,nvme-ans2`): the internal SSD of M1..M5 Macs.
//!
//! ANS2 is an NVMe controller behind an RTKit coprocessor with Apple's own queueing: commands
//! go into a *linear* submission queue (slot = tag, the doorbell takes the tag) and each one
//! also gets a transfer control block (TCB) in the NVMMU, which does the DMA. Completions are
//! standard NVMe completion queue entries.
//!
//! The disk is shared with macOS: [`AnsNvme`] examines the GPT at start-up and allows writes
//! only inside the one verified MakepadOS store partition (`gpt::examine_namespace`, the same
//! proof the x86_64 NVMe driver uses). Any other disk (APFS containers, other GPTs, no GPT) is
//! read-only: `write_blocks` refuses, and no NVMe Write is ever built for it.
//!
//! [`sart`] keeps ANS2's DMA allowlist (iBoot's entries untouched, one of the kernel's own);
//! [`store_gate`] decides whether the store partition is mounted, formatted (only on an
//! explicit `MKPFMT01` request) or left alone.
//!
//! Cost: up to 24 I/O commands in flight, each with 256 KiB of pages of its own (less is used
//! under a smaller MDTS): 6 MiB, all of the driver's DMA memory but 208 KiB. One command and one
//! copy per 256 KiB; nothing is allocated after start-up. See [`io`].
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod ans;
pub mod io;
pub mod apfs;
pub mod mmio;
pub mod regs;
pub mod sart;
pub mod store_gate;
#[cfg(test)]
mod tests;

pub use ans::{validate_exec_command, Access, AnsConfig, AnsGen, AnsNvme, Coprocessor, WritePolicy, MIN_STORE_FIRST_LBA};
pub use io::{Io, IoPort, Op, Partition, Shared, Volume};
pub use mmio::MmioBus;
pub use sart::{AppleSart, SartGen, SART_CANARY_MAGIC};
pub use store_gate::{store_plan, StorePlan};
