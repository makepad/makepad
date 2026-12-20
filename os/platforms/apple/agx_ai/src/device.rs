// SPDX-License-Identifier: MIT OR Apache-2.0
//! The HAL owns both UAT roots, publication and stamp-based reclamation.
use apple_agx::{apple9::isa::Apple9Program, ring::WorkClass, uat::UAT_PAGE_SIZE, AgxMemError,
    FwError, UatMemory};
use makepad_ai_accel::{AccelError, AccelResult, Launch};
use std::rc::Rc;

pub const COMPUTE_ASID: u64 = 3;

/// A synchronous handoff. Finish CPU or DART access and remove aliases before returning.
pub struct UnifiedMapping<'a> {
    pub agx_va: u64,
    pub phys_pages: &'a [u64],
    pub bytes: usize,
}

/// Only the board's trusted mapper may translate the frames inside a handoff.
pub trait PageIo {
    fn read(&self, pa: u64, bytes: &mut [u8]) -> Result<(), AgxMemError>;
    fn write(&mut self, pa: u64, bytes: &[u8]) -> Result<(), AgxMemError>;
}

impl<R: UatMemory> PageIo for R {
    fn read(&self, pa: u64, bytes: &mut [u8]) -> Result<(), AgxMemError> { self.read_bytes(pa, bytes) }
    fn write(&mut self, pa: u64, bytes: &[u8]) -> Result<(), AgxMemError> { self.write_bytes(pa, bytes) }
}

impl UnifiedMapping<'_> {
    pub(crate) fn transfer(&self, offset: usize, len: usize,
        mut visit: impl FnMut(u64, std::ops::Range<usize>) -> Result<(), AgxMemError>) -> AccelResult<()> {
        if offset > self.bytes || len > self.bytes - offset { return Err(AccelError::InvalidResource) }
        let page = UAT_PAGE_SIZE as usize;
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let base = self.phys_pages.get(at / page).ok_or(AccelError::InvalidResource)?;
            let end = done + (len - done).min(page - at % page);
            let pa = base.checked_add((at % page) as u64).ok_or(AccelError::Overflow)?;
            visit(pa, done..end).map_err(|e| firmware(e.into()))?;
            done = end;
        }
        Ok(())
    }
}

pub struct Dispatch<D: AgxComputeDevice> {
    pub kernel: Rc<D::Kernel>,
    pub buffers: Vec<D::Pages>,
    pub global: [u32; 3],
    pub local: [u32; 3],
    pub depends_on_prior: bool,
    pub estimated_ns: u64,
}

/// All methods run on the sole owner of CL_3. Dropping the last lease requests
/// deferred release. No error or zero count may follow a published tail.
pub trait AgxComputeDevice: Sized {
    type Pages: Clone;
    type Kernel;

    fn kernel(program: Apple9Program, resources: usize) -> Result<Self::Kernel, &'static str>;
    fn alloc_unified_pages(&mut self, bytes: u64) -> Result<Self::Pages, String>;
    fn agx_va(pages: &Self::Pages) -> u64;
    fn with_unified_pages<V>(&mut self, pages: &Self::Pages,
        access: impl FnOnce(UnifiedMapping<'_>) -> V) -> Result<V, FwError>;
    fn submit_compute_slice(&mut self, class: WorkClass, batch: &[Dispatch<Self>],
        recommended_ns: u64, slack_ns: u64) -> Result<usize, FwError>;
    fn compute_retired(&mut self, class: WorkClass) -> Result<bool, FwError>;
}

pub(crate) fn firmware(e: FwError) -> AccelError {
    match e {
        FwError::WorkStillPending | FwError::Memory(AgxMemError::Busy) => AccelError::WouldBlock,
        FwError::InvalidGpuVa(_) | FwError::Memory(AgxMemError::OutOfMemory) => AccelError::InvalidResource,
        _ => AccelError::DeviceLost,
    }
}

pub(crate) fn global(launch: Launch) -> AccelResult<[u32; 3]> {
    let mut size = launch.grid;
    for (groups, threads) in size.iter_mut().zip(launch.block) {
        *groups = groups.checked_mul(threads).ok_or(AccelError::Overflow)?;
    }
    Ok(size)
}

#[cfg(feature = "hal")]
mod hal {
    use super::*;
    use apple_agx::{AgxMmio, GfxRtkitTransport};
    use makepad_os_hal_agx::{AgxDevice, ComputeBudget, ComputeDispatch, ComputeKernel, UnifiedPages};

    impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport> AgxComputeDevice for AgxDevice<M, R, T> {
        type Pages = UnifiedPages;
        type Kernel = ComputeKernel;

        fn kernel(program: Apple9Program, resources: usize) -> Result<ComputeKernel, &'static str> {
            ComputeKernel::new(program, resources)
        }

        fn alloc_unified_pages(&mut self, bytes: u64) -> Result<UnifiedPages, String> {
            AgxDevice::alloc_unified_pages(self, bytes)
        }

        fn agx_va(pages: &UnifiedPages) -> u64 { pages.agx_va() }

        fn with_unified_pages<V>(&mut self, pages: &UnifiedPages,
            access: impl FnOnce(UnifiedMapping<'_>) -> V) -> Result<V, FwError> {
            AgxDevice::with_unified_pages(self, pages, |m| access(UnifiedMapping {
                agx_va: m.agx_va, phys_pages: m.phys_pages, bytes: m.bytes as usize,
            }))
        }

        fn submit_compute_slice(&mut self, class: WorkClass, batch: &[Dispatch<Self>],
            recommended_ns: u64, slack_ns: u64) -> Result<usize, FwError> {
            // W2-B builds one AgxCdmEncoder per accepted prefix, including
            // barriers, launch stubs and the single stream terminator.
            let roots: Vec<Vec<_>> = batch.iter().map(|d| d.buffers.iter().collect()).collect();
            let slice: Vec<_> = batch.iter().zip(&roots).map(|(d, buffers)| ComputeDispatch {
                kernel: &d.kernel, buffers, global: d.global, local: d.local,
                depends_on_prior: d.depends_on_prior, estimated_ns: d.estimated_ns,
            }).collect();
            AgxDevice::submit_compute_slice(self, class, &slice, ComputeBudget { recommended_ns, slack_ns })
        }

        fn compute_retired(&mut self, class: WorkClass) -> Result<bool, FwError> {
            AgxDevice::compute_retired(self, class)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_never_exposes_page_padding_or_wraps() {
        let map = UnifiedMapping { agx_va: 0, phys_pages: &[0], bytes: 17 };
        for (offset, len) in [(0, 18), (18, 0), (1, usize::MAX), (usize::MAX, 1)] {
            assert_eq!(map.transfer(offset, len, |_, _| panic!()), Err(AccelError::InvalidResource));
        }
        assert_eq!(map.transfer(17, 0, |_, _| panic!()), Ok(()));
    }

    #[test]
    fn dispatch_groups_convert_to_threads_in_all_dimensions() {
        let launch = Launch { grid: [7, 5, 3], block: [8, 4, 2], shared_mem: 0 };
        assert_eq!(global(launch), Ok([56, 20, 6]));
        assert_eq!(global(Launch { grid: [1, 1, u32::MAX], ..launch }), Err(AccelError::Overflow));
    }
}
