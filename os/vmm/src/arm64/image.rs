//! Where the arm64 `Image` boot protocol puts a kernel and its boot data in RAM: the image
//! `text_offset` bytes past a 2 MiB boundary, the device tree in a 2 MiB block of its own (it
//! must not exceed one), and the initrd after it.

use makepad_os_core::arm64::{ImageHeader, BLOCK_2M};

/// The largest device tree the kernel maps.
pub const DTB_MAX: u64 = BLOCK_2M;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLayout {
    /// The kernel's first byte, its entry point.
    pub kernel: u64,
    /// The end of the kernel and its BSS.
    pub end: u64,
    /// The device tree, in the first 2 MiB block after the kernel.
    pub dtb: u64,
    /// The initrd, in the block after the device tree's.
    pub initrd: u64,
}

impl BootLayout {
    /// The layout for an `Image` of `file_len` bytes with `header`, in RAM from `ram_base`
    /// (2 MiB aligned). `None` when it overflows the address space.
    pub fn new(header: &ImageHeader, file_len: u64, ram_base: u64) -> Option<Self> {
        let kernel = ram_base.checked_add(header.text_offset)?;
        let end = kernel.checked_add(header.image_size.max(file_len))?;
        let dtb = end.checked_next_multiple_of(BLOCK_2M)?;
        Some(Self { kernel, end, dtb, initrd: dtb.checked_add(DTB_MAX)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::IMAGE_FLAGS_4K_ANYWHERE;

    #[test]
    fn image_layout_follows_bss_and_text_offset() {
        let header = |text_offset, image_size| ImageHeader { code0: 0, text_offset, image_size, flags: IMAGE_FLAGS_4K_ANYWHERE };
        let ram = 0x4000_0000;
        let layout = BootLayout::new(&header(0, 0x30_0000), 0x1000, ram).unwrap();
        assert_eq!(layout, BootLayout { kernel: ram, end: ram + 0x30_0000, dtb: ram + 0x40_0000, initrd: ram + 0x60_0000 });
        // A legacy text offset, and a signed file longer than its image size.
        let layout = BootLayout::new(&header(0x8_0000, 0x20_0000), 0x20_0100, ram).unwrap();
        assert_eq!((layout.kernel, layout.end, layout.dtb), (ram + 0x8_0000, ram + 0x28_0100, ram + 0x40_0000));
        // The device tree's block always follows the kernel's last byte.
        assert_eq!(BootLayout::new(&header(0, 0x40_0000), 0, ram).unwrap().dtb, ram + 0x40_0000);
        assert!(BootLayout::new(&header(u64::MAX - ram, 1), 1, ram).is_none());
        assert!(BootLayout::new(&header(0, u64::MAX - ram - 0x10_0000), 0, ram).is_none());
    }
}
