//! Loads an uncompressed arm64 Linux `Image` (text_offset 0, little-endian,
//! 4 KiB pages) with an optional initramfs and a generated FDT, then resets
//! the CPU to the boot protocol's entry state. Compressed and foreign images
//! are refused. The payload is staged in fresh sparse RAM, so the kernel's BSS
//! is untouched zero pages, and published only once every write succeeded.
use crate::{
    dev::{build_fdt, exact_fdt_len, FdtParams},
    CodeCache, GuestRam, SoftVm, SoftVmError, RAM_BASE,
};
use makepad_os_core::arm64::{ImageHeader, SCTLR_EL1_MMU_OFF};

pub const DEFAULT_CMDLINE: &str =
    "console=ttyAMA0 earlycon=pl011,0x09000000 nokaslr kpti=off mitigations=off init_on_free=1 quiet panic=-1";
pub const DTB_PA: u64 = RAM_BASE;
pub const DTB_MAX_BYTES: u64 = 0x0020_0000;
pub const KERNEL_PA: u64 = RAM_BASE + 0x0020_0000;
pub const ALIGN_2M: u64 = 2 << 20;
const RNG_SEED_BYTES: usize = 64;

/// Versioned identity of the board contract exported in the device tree.
const DEVICE_SCHEMA_V2: &[u8] = b"DEVICE_SCHEMA_V2";

/// Binds the input bytes and effective boot arguments to this board schema.
/// Pass `DEFAULT_CMDLINE` when the loader used the default arguments.
pub fn compute_image_binding_hash(kernel: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> [u8; 32] {
    let mut hash = makepad_os_core::ota::Sha256::new();
    hash.update(b"MKPSVM-IMG-V2");
    for field in [kernel, initrd.unwrap_or_default(), cmdline.as_bytes()] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    hash.update(DEVICE_SCHEMA_V2);
    hash.finalize()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLayout {
    pub dtb_pa: u64,
    pub dtb_len: u64,
    pub kernel_pa: u64,
    /// End of the kernel's footprint (image or `image_size`, whichever is larger).
    pub kernel_end: u64,
    /// `(start, end)` of the initramfs.
    pub initrd: Option<(u64, u64)>,
}

fn invalid(reason: &'static str) -> SoftVmError {
    SoftVmError::InvalidImage(reason)
}

/// Checks the header and returns the kernel's footprint in bytes.
pub fn validate_image(kernel: &[u8]) -> Result<u64, SoftVmError> {
    if kernel.len() < 64 {
        return Err(invalid("image shorter than its header"));
    }
    if kernel.starts_with(&[0x1f, 0x8b]) {
        return Err(invalid("gzip image; decompress it first"));
    }
    if kernel.starts_with(b"\x7fELF") {
        return Err(invalid("ELF image; use the raw Image"));
    }
    if kernel.starts_with(b"MZ") && &kernel[4..8] == b"zimg" {
        return Err(invalid("EFI zboot image; use the raw Image"));
    }
    let header = ImageHeader::parse(kernel).map_err(|_| invalid("missing arm64 Image magic"))?;
    if header.text_offset != 0 {
        return Err(invalid("nonzero text_offset"));
    }
    if header.flags & 1 != 0 {
        return Err(invalid("big-endian kernel"));
    }
    if (header.flags >> 1) & 3 >= 2 {
        return Err(invalid("kernel needs 16K or 64K pages"));
    }
    Ok(header.image_size.max(kernel.len() as u64))
}

impl SoftVm {
    /// Places the DTB at `DTB_PA`, the kernel at `KERNEL_PA` and the initramfs
    /// at the next 2 MiB boundary after the kernel's footprint, then points the
    /// CPU at the kernel with X0 = DTB, EL1h, DAIF masked and the MMU off.
    pub fn load_linux_image(&mut self, kernel: &[u8], initrd: Option<&[u8]>) -> Result<BootLayout, SoftVmError> {
        self.load_linux_image_with(kernel, initrd, |_| Ok(()))
    }

    /// The loader, with `after_dtb` run on the staged RAM once the DTB is in
    /// it; tests use it to fail staging midway. Production passes a no-op.
    pub(crate) fn load_linux_image_with(
        &mut self,
        kernel: &[u8],
        initrd: Option<&[u8]>,
        after_dtb: impl FnOnce(&GuestRam) -> Result<(), SoftVmError>,
    ) -> Result<BootLayout, SoftVmError> {
        let footprint = validate_image(kernel)?;
        let ram_end = RAM_BASE + self.ram.size_bytes();
        let kernel_end = KERNEL_PA.checked_add(footprint).filter(|&end| end <= ram_end);
        let kernel_end = kernel_end.ok_or(invalid("kernel does not fit in guest RAM"))?;
        let initrd = initrd.filter(|bytes| !bytes.is_empty());
        let initrd_range = match initrd {
            Some(bytes) => {
                let start = kernel_end.checked_next_multiple_of(ALIGN_2M);
                let end = start.and_then(|s| s.checked_add(bytes.len() as u64)).filter(|&end| end <= ram_end);
                Some((start.unwrap_or(0), end.ok_or(invalid("initrd does not fit in guest RAM"))?))
            }
            None => None,
        };

        let mut seed = [0u8; RNG_SEED_BYTES];
        let seeded = self.entropy.fill_bytes(&mut seed);
        let bootargs = if self.config.cmdline.is_empty() { DEFAULT_CMDLINE } else { self.config.cmdline.as_str() };
        let params = FdtParams {
            ram_base: RAM_BASE,
            ram_size: self.ram.size_bytes(),
            bootargs,
            initrd: initrd_range,
            rng_seed: seeded.then_some(&seed[..]),
        };
        // Measured before anything input-sized is allocated or copied.
        if !exact_fdt_len(&params).is_some_and(|len| len as u64 <= DTB_MAX_BYTES) {
            return Err(invalid("device tree larger than its 2 MiB slot"));
        }
        let dtb = build_fdt(&params)?;

        let mut ram = GuestRam::new(RAM_BASE, self.ram.size_bytes())?;
        let cache = CodeCache::new(ram.valid_pages(), self.config.code_cache_pages)?;
        ram.write_bytes(DTB_PA, &dtb)?;
        after_dtb(&ram)?;
        ram.write_bytes(KERNEL_PA, kernel)?;
        if let (Some(bytes), Some((start, _))) = (initrd, initrd_range) {
            ram.write_bytes(start, bytes)?;
        }
        self.image_binding_hash = compute_image_binding_hash(kernel, initrd, bootargs);
        self.ram = ram;
        self.cache = cache;

        let cpu = &mut self.cpu;
        cpu.switch_el_sp(1, 1);
        cpu.pc = KERNEL_PA;
        for (reg, value) in [(0, DTB_PA), (1, 0), (2, 0), (3, 0)] {
            cpu.set_x(reg, value);
        }
        cpu.daif = 0x3c0;
        cpu.sctlr_el1 = SCTLR_EL1_MMU_OFF;
        cpu.halted = false;
        cpu.wfi = false;
        cpu.pstate_il = false;
        cpu.exclusive.active = false;
        self.mmu.flush_all(&mut self.cpu);
        Ok(BootLayout { dtb_pa: DTB_PA, dtb_len: dtb.len() as u64, kernel_pa: KERNEL_PA, kernel_end, initrd: initrd_range })
    }
}
