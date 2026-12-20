//! Locality-zero TPM CRB transport. Only the firmware's TPM2 table establishes
//! ownership of the MMIO window. A conventional address can be unmapped.
use crate::arch::x86_64::{acpi_reader, time::SpinClock, uaccess, RankedKLock};
use crate::{mm::vmm, sched::mutex::KMutex};
use alloc::boxed::Box;
use makepad_os_core::{
    abi::BootInfo, acpi::find_sdt, aead::wipe_bytes, hal::{HalError, PageFlags},
    lockdep::rank, phys_mmio::PhysMmio, tpm2::*,
};

// Only publishing and looking up the boot-lifetime device disables interrupts.
type Device = KMutex<Tpm2Crb<PhysMmio>, { rank::KMUTEX_BLK_DEV }>;
static DEVICE: RankedKLock<Option<&'static Device>, { rank::IRQ_DEV }> = RankedKLock::new(None);

pub(super) fn init(bi: &BootInfo) -> Result<(), HalError> {
    if !crate::mm::dma::usable() { return Err(HalError::Unsupported); }
    if bi.acpi_rsdp_phys == 0 { return Err(HalError::NotFound); }
    let table = match find_sdt(bi.acpi_rsdp_phys, &acpi_reader(), b"TPM2") {
        Ok(table) => table,
        Err(HalError::NotMapped) => return Err(HalError::NotFound),
        Err(e) => return Err(e),
    };
    let info = parse_tpm2_acpi_table(table).ok_or(HalError::Corrupt)?;
    // Method 8 needs a firmware start callback. A CRB doorbell alone cannot start it.
    if info.start_method != TPM_START_METHOD_CRB { return Err(HalError::Unsupported); }
    let base = info.control_area_phys.checked_sub(TPM_CRB_CTRL_AREA_OFF).ok_or(HalError::Corrupt)?;
    if base == 0 || base % TPM_CRB_WINDOW_LEN != 0 { return Err(HalError::Corrupt); }
    let len = TPM_CRB_WINDOW_LEN as usize;
    let va = vmm::map_mmio(base, len, PageFlags::CACHE_UC)?;
    // The device exclusively owns this uncached mapping for the kernel's lifetime.
    let mut device = Tpm2Crb::probe(unsafe { PhysMmio::new(va as usize, len) }, base)?;
    let mut tx = |cmd: &[u8], rsp: &mut [u8]| device.transceive(cmd, rsp, &SpinClock::default());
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
    if !uaccess::user_range_ok(rsp as usize, cap.min(MAX_FRAME)) { return Err(HalError::NotMapped); }
    // SAFETY: private stack buffers and no device mutex across either faultable copy.
    if unsafe { uaccess::try_copy_from_user(&mut command[..len], cmd as usize) }.is_err() {
        wipe_bytes(&mut command[..len]);
        return Err(HalError::NotMapped);
    }
    let result = device.lock().transceive(&command[..len], &mut reply[..cap.min(MAX_FRAME)], &SpinClock::default());
    let result = result.and_then(|n| {
        unsafe { uaccess::try_copy_to_user(rsp as usize, &reply[..n]) }.map_err(|_| HalError::NotMapped)?;
        Ok(n)
    });
    wipe_bytes(&mut command[..len]);
    wipe_bytes(&mut reply);
    result
}
