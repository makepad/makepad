//! Locality-zero TPM CRB transport. Firmware and the conventional fallback both
//! go through the core driver's interface, locality and buffer bounds checks.
use crate::arch::x86_64::{acpi_reader, time::monotonic_ns, KLock};
use crate::{mm::vmm, sched::mutex::KMutex};
use alloc::boxed::Box;
use makepad_os_core::{
    abi::BootInfo, acpi::find_sdt, aead::wipe_bytes, drv::Clock, hal::{HalError, PageFlags},
    phys_mmio::PhysMmio, tpm2::*,
};

// Only publishing and looking up the boot-lifetime device disables interrupts.
static DEVICE: KLock<Option<&'static KMutex<Tpm2Crb<PhysMmio>, { makepad_os_core::lockdep::rank::KMUTEX_BLK_DEV }>>> = KLock::new(None);

struct CrbClock;
impl Clock for CrbClock {
    fn now_ns(&self) -> u64 { monotonic_ns() }
    fn wait(&self, ns: u64) {
        let start = monotonic_ns();
        while monotonic_ns().wrapping_sub(start) < ns {
            core::hint::spin_loop();
        }
    }
}

pub(super) fn init(bi: &BootInfo) -> Result<(), HalError> {
    let base = if bi.acpi_rsdp_phys == 0 {
        TPM_CRB_DEFAULT_BASE
    } else {
        match find_sdt(bi.acpi_rsdp_phys, &acpi_reader(), b"TPM2") {
            Ok(table) => {
                let info = parse_tpm2_acpi_table(table).ok_or(HalError::Corrupt)?;
                // Method 8 needs a firmware start callback. A CRB doorbell alone cannot start it.
                if info.start_method != TPM_START_METHOD_CRB { return Err(HalError::Unsupported); }
                let base = info.control_area_phys.checked_sub(TPM_CRB_CTRL_AREA_OFF).ok_or(HalError::Corrupt)?;
                if base == 0 || base % TPM_CRB_WINDOW_LEN != 0 { return Err(HalError::Corrupt); }
                base
            }
            Err(HalError::NotMapped) => TPM_CRB_DEFAULT_BASE,
            Err(e) => return Err(e),
        }
    };
    let len = TPM_CRB_WINDOW_LEN as usize;
    let va = vmm::map_mmio(base, len, PageFlags::CACHE_UC)?;
    // The device exclusively owns this uncached mapping for the kernel's lifetime.
    let mut device = Tpm2Crb::probe(unsafe { PhysMmio::new(va as usize, len) }, base)?;
    let mut tx = |cmd: &[u8], rsp: &mut [u8]| device.transceive(cmd, rsp, &CrbClock);
    tpm2_startup_and_selftest(&mut tx)?;
    let mut seed = [0; 32];
    if tpm2_get_random(&mut tx, &mut seed) == Ok(seed.len()) {
        crate::pal::mix_tpm_entropy(&seed);
    }
    wipe_bytes(&mut seed);
    let device = Box::leak(Box::new(KMutex::new(device)));
    *DEVICE.lock() = Some(device);
    Ok(())
}

pub(crate) fn transceive(cmd: *const u8, len: usize, rsp: *mut u8, cap: usize) -> Result<usize, HalError> {
    let device = DEVICE.lock().ok_or(HalError::NotFound)?;
    const MAX_FRAME: usize = (TPM_CRB_WINDOW_LEN - TPM_CRB_DATA_MIN_OFF) as usize;
    if cmd.is_null() || rsp.is_null() || !(10..=MAX_FRAME).contains(&len) || cap < 10 {
        return Err(HalError::InvalidArg);
    }
    // Stage both buffers outside the device mutex. The PAL buffers may overlap or demand-fault.
    let mut command = [0; MAX_FRAME];
    let mut reply = [0; MAX_FRAME];
    unsafe { core::ptr::copy_nonoverlapping(cmd, command.as_mut_ptr(), len) };
    let result = device.lock().transceive(&command[..len], &mut reply[..cap.min(MAX_FRAME)], &CrbClock);
    if let Ok(n) = result {
        unsafe { core::ptr::copy_nonoverlapping(reply.as_ptr(), rsp, n) };
    }
    wipe_bytes(&mut command[..len]);
    wipe_bytes(&mut reply);
    result
}
