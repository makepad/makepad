//! Whether the kernel may open the MakepadOS store on ANS2, decided with reads only:
//!
//! - a disk without a verified store partition (macOS / APFS, another GPT, no GPT) is
//!   read-only in [`AnsNvme`] itself and is refused here: nothing is mounted, nothing written;
//! - a store partition holding a store is mounted;
//! - an empty one is formatted only when its first block holds a valid `MKPFMT01` format
//!   request naming exactly this disk and partition (`gpt::decode_format_request`); otherwise
//!   it is left alone.
//!
//! Cost: one block read for the request and the two superblock reads of a mount probe.
#![forbid(unsafe_code)]

use makepad_os_core::drv::{Clock, DmaAlloc};
use makepad_os_core::gpt;
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{BlockDevice, Store, STORE_BLOCK_SIZE};

use crate::ans::{Access, AnsNvme, Coprocessor};
use crate::mmio::MmioBus;

/// What the kernel does with the store partition.
#[derive(Debug, PartialEq, Eq)]
pub enum StorePlan {
    Mount,
    /// Empty, with a valid format request for exactly this partition.
    Format,
    /// Empty, no format request: refused, the partition stays as it is.
    LeaveUnformatted,
    /// Not a MakepadOS disk: read-only, never mounted. `AnsNvme::access` says why.
    Refused,
}

/// Decides, reading the request block and the superblocks only.
pub fn store_plan<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor>(ans: &mut AnsNvme<M, A, C, P>) -> Result<StorePlan, HalError> {
    if let Access::ReadOnly(_) = ans.access() {
        return Ok(StorePlan::Refused);
    }
    let mut block = [0u8; STORE_BLOCK_SIZE];
    ans.read_blocks(0, &mut block)?;
    let requested = matches!(ans.access(), Access::Store(w) if gpt::decode_format_request(&block, w));
    let writable = ans.is_writable();
    // A one-block workspace finds the superblocks without the bitmap: `NotFound` means none.
    match Store::mount(&mut *ans, &mut block) {
        Err(HalError::NotFound) if requested && writable => Ok(StorePlan::Format),
        Err(HalError::NotFound) => Ok(StorePlan::LeaveUnformatted),
        Err(HalError::InvalidArg) | Ok(_) => Ok(StorePlan::Mount),
        Err(e) => Err(e),
    }
}
