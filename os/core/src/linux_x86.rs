//! Linux x86-64 direct boot layout shared by the VM loader and the offline packer.
//! See Linux Documentation/arch/x86/boot.rst, "64-bit Boot Protocol".
#![forbid(unsafe_code)]

/// Where a bzImage payload goes unless it prefers higher.
pub const KERNEL_DEFAULT_LOAD: u64 = 0x100_0000;
/// Low RAM ends at most here, at the beginning of the PCI hole.
pub const LOW_RAM_END_MAX: u64 = 0xB000_0000;

/// Offsets in the Linux setup header and the corresponding boot_params page.
pub mod setup {
    pub const SETUP_SECTS: usize = 0x1F1;
    pub const BOOT_FLAG: usize = 0x1FE;
    pub const JUMP: usize = 0x200;
    pub const HEADER: usize = 0x202;
    pub const VERSION: usize = 0x206;
    pub const LOADFLAGS: usize = 0x211;
    pub const INITRD_ADDR_MAX: usize = 0x22C;
    pub const XLOADFLAGS: usize = 0x236;
    pub const CMDLINE_SIZE: usize = 0x238;
    pub const PREF_ADDRESS: usize = 0x258;
    pub const INIT_SIZE: usize = 0x260;
    pub const LOADED_HIGH: u8 = 1 << 0;
    pub const XLF_KERNEL_64: u16 = 1 << 0;
}

use setup::*;

/// Prefix needed for header validation even when the kernel is a large file.
pub const HEADER_LEN: usize = INIT_SIZE + 4;
const ENTRY_OFFSET: u64 = 0x200;

pub struct KernelPlacement {
    pub entry: u64,
    pub load_gpa: u64,
    pub end_gpa: u64,
    /// Exclusive upper bound including the kernel's initrd_addr_max limit.
    pub initrd_top: u64,
}

pub struct BzImage {
    pub setup_bytes: usize,
    pub header_end: usize,
    cmdline_size: u32,
    load_gpa: u64,
    needed: u64,
    initrd_top: u64,
}

impl BzImage {
    /// Parse only the prefix. The file length determines the payload copied into RAM.
    pub fn parse(prefix: &[u8], file_len: u64) -> Result<Self, &'static str> {
        let h = prefix.get(..HEADER_LEN).ok_or("truncated bzImage header")?;
        let le16 = |at: usize| u16::from_le_bytes(h[at..at + 2].try_into().unwrap());
        let le32 = |at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        if le16(BOOT_FLAG) != 0xAA55 || &h[HEADER..HEADER + 4] != b"HdrS" || h[LOADFLAGS] & LOADED_HIGH == 0 {
            return Err("not a bzImage (boot_flag / HdrS / LOADED_HIGH)");
        }
        // The short jump skips the whole header, including the fields used below.
        let header_end = HEADER + usize::from(h[JUMP + 1]);
        if h[JUMP] != 0xEB || h[JUMP + 1] > 0x7F || header_end < HEADER_LEN {
            return Err("invalid bzImage setup header length");
        }
        if le16(VERSION) < 0x020C || le16(XLOADFLAGS) & XLF_KERNEL_64 == 0 {
            return Err("bzImage has no 64-bit entry (protocol 2.12 and XLF_KERNEL_64 required)");
        }
        let setup_sects = match h[SETUP_SECTS] {
            0 => 4,
            n => usize::from(n),
        };
        let setup_bytes = (setup_sects + 1) * 512;
        let payload = file_len.checked_sub(setup_bytes as u64).filter(|&n| n > ENTRY_OFFSET)
            .ok_or("truncated bzImage: missing 64-bit entry in protected-mode payload")?;
        let preferred = u64::from_le_bytes(h[PREF_ADDRESS..PREF_ADDRESS + 8].try_into().unwrap());
        let load_gpa = preferred.max(KERNEL_DEFAULT_LOAD).checked_next_multiple_of(2 << 20).ok_or("pref_address wraps")?;
        Ok(Self {
            setup_bytes, header_end, load_gpa,
            // The decompressor works in place and needs init_size bytes from the load address.
            needed: payload.max(u64::from(le32(INIT_SIZE))),
            cmdline_size: le32(CMDLINE_SIZE),
            initrd_top: u64::from(le32(INITRD_ADDR_MAX)) + 1,
        })
    }

    pub fn place(&self, low_end: u64, cmdline_len: usize) -> Result<KernelPlacement, &'static str> {
        if cmdline_len > self.cmdline_size as usize {
            return Err("command line longer than the kernel accepts");
        }
        let low_end = low_end.min(LOW_RAM_END_MAX);
        let end_gpa = self.load_gpa.checked_add(self.needed).filter(|&end| end <= low_end)
            .ok_or("kernel does not fit in low RAM")?;
        Ok(KernelPlacement {
            entry: self.load_gpa + ENTRY_OFFSET, load_gpa: self.load_gpa, end_gpa,
            initrd_top: self.initrd_top.min(low_end),
        })
    }
}

/// The initrd starts on a page boundary above all kernel and decompressor bytes.
pub fn initrd_start(kernel_end: u64, top: u64, len: u64) -> Result<u64, &'static str> {
    let start = top.checked_sub(len).ok_or("initrd larger than RAM")? & !4095;
    if start < kernel_end {
        return Err("initrd does not fit between the kernel and the top of RAM");
    }
    Ok(start)
}
