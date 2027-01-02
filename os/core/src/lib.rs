//! MakepadOS micro-HAL core.
//!
//! The core is `no_std`, allocation-free and architecture-neutral, so the same code runs in
//! the UEFI loader, the kernel, the KVM VMM and the host unit tests. Optional modules such as the block cache and driver manifests use the `alloc` feature.
#![no_std]

#[cfg(test)]
extern crate std;
#[cfg(any(test, feature = "alloc"))]
extern crate alloc;

pub use makepad_os_abi as abi;
/// The Relax code pool's wire contract (selector, file headers, launch verdicts), for the kernel,
/// the boot loader, the JIT host and the image tools through this crate.
pub use relax_pool_wire as pool_wire;
pub mod acpi;
pub mod acpi_aml;
pub mod aead;
pub mod arm64;
#[cfg(any(test, feature = "alloc"))]
pub mod block_cache;
#[cfg(any(test, feature = "alloc"))]
pub mod boot_picker;
pub mod boot_identity;
pub mod boot_splash;
pub mod buddy;
pub mod console_ring;
pub mod cpu_power_math;
pub mod crash_slot;
pub use makepad_os_abi::crash_report;
pub use makepad_os_abi::crc32;
pub mod csprng;
pub mod ddc_ci;
pub mod display_layout;
#[cfg(any(test, feature = "alloc"))]
pub mod driver;
pub mod drv;
pub mod dtb;
pub mod ed25519;
pub mod edid;
pub mod elf;
#[cfg(any(test, feature = "alloc"))]
pub mod extent_blk;
pub mod flight_format;
pub mod flight_ring;
pub mod font8x16;
pub mod gpt;
pub mod gpu_types;
pub mod hal;
pub mod handoff;
pub mod hv;
pub mod hv_decode;
pub mod jit_hud;
#[cfg(any(test, feature = "alloc"))]
pub mod jit_cache_pack;
#[cfg(any(test, feature = "alloc"))]
pub mod jit_identity;
#[cfg(any(test, feature = "alloc"))]
pub mod jit_manifest;
#[cfg(any(test, feature = "alloc"))]
pub use makepad_os_abi::jit_prewarm;
pub mod kdf;
pub mod kernel_verify;
pub mod keymap;
pub mod keymap_tables;
pub mod linux_x86;
pub mod lockdep;
pub mod lz4_boot;
#[cfg(any(test, feature = "alloc"))]
pub mod mkpos_img;
pub mod net_proto;
pub mod nvme;
pub mod ota;
pub mod ota_phrase;
#[cfg(any(test, feature = "alloc"))]
pub mod ota_patch;
#[cfg(any(test, feature = "alloc"))]
pub mod overlay;
pub mod paging;
pub mod pci;
#[cfg(feature = "phys-mmio")]
pub mod phys_mmio;
pub mod policy;
pub mod r8125;
pub mod reclaim;
#[cfg(any(test, feature = "alloc"))]
pub mod resident_pal;
pub mod rk3566_ota;
pub mod rt;
pub mod safe_hw;
pub mod self_update;
pub mod sha512;

#[cfg(any(test, feature = "alloc"))]
pub mod services;
#[cfg(any(test, feature = "alloc"))]
pub mod service_dispatch;
pub mod slab;
pub mod store;
pub mod store_crypto;
#[cfg(any(test, feature = "alloc"))]
pub mod store_update;
pub mod sync;
pub mod timer;
pub mod touchpad_gesture;
pub mod tpm2;
pub mod uboot_env;
pub mod uefi_map;
pub mod usb;
pub mod virtio;
pub mod wall_clock;
#[cfg(any(test, feature = "alloc"))]
pub mod xhci;

/// Allocation and initialization shared by AArch64 regular and hard-RT threads.
/// TP addresses the two-word ELF Variant I header, with our control block below it.
pub mod arm64_tls {
    use crate::{abi::*, elf::ElfTlsInfo};

    pub struct Layout {
        align: usize,
        data_offset: usize,
        memsz: usize,
        filesz: usize,
        pub bytes: usize,
    }

    impl Layout {
        pub fn new(info: &ElfTlsInfo) -> Option<Self> {
            let align = usize::try_from(info.align.max(1)).ok()?;
            if !align.is_power_of_two() || info.filesz > info.memsz { return None; }
            let memsz = usize::try_from(info.memsz).ok()?;
            let filesz = usize::try_from(info.filesz).ok()?;
            let data_offset = 16usize.checked_next_multiple_of(align)?;
            let align = align.max(16);
            let bytes = JIT_TCB_SIZE.checked_add(align - 1)?.checked_add(data_offset)?.checked_add(memsz)?;
            Some(Self { align, data_offset, memsz, filesz, bytes })
        }

        pub fn initialize(&self, storage: &mut [u8], template: &[u8], tid: u64,
            stack: core::ops::Range<u64>, canary: u64, rt_stop: u64) -> Option<u64> {
            if template.len() != self.filesz { return None; }
            let base = storage.as_ptr() as usize;
            let tp = base.checked_add(JIT_TCB_SIZE)?.checked_next_multiple_of(self.align)?;
            let tcb = tp - base - JIT_TCB_SIZE;
            let data = (tp - base).checked_add(self.data_offset)?;
            storage.get_mut(tcb..data.checked_add(self.memsz)?)?.fill(0);
            const _: () = assert!(JIT_TCB_RT_STOP + 8 <= JIT_TCB_SIZE);
            for (off, value) in [(JIT_TCB_SELF, tp as u64), (JIT_TCB_TID, tid),
                (JIT_TCB_STACK_LO, stack.start), (JIT_TCB_STACK_HI, stack.end),
                (JIT_TCB_CANARY, canary), (JIT_TCB_RT_STOP, rt_stop)] {
                storage[tcb + off..tcb + off + 8].copy_from_slice(&value.to_le_bytes());
            }
            storage[data..data + self.filesz].copy_from_slice(template);
            Some(tp as u64)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn variant_i_tcb_header_and_static_tls_are_disjoint() {
            for align in [1, 16, 128, 4096] {
                let info = ElfTlsInfo { vaddr: 0, align, filesz: 3, memsz: 31 };
                let layout = Layout::new(&info).unwrap();
                // Deliberately misalign and poison both ends of the supplied storage.
                let mut block = std::vec![0xa5; layout.bytes + 2];
                let storage = &mut block[1..=layout.bytes];
                let tp = layout.initialize(storage, b"tls", 37, 0x1000..0x4000, 0x1234, 0x8000).unwrap();
                let off = (tp as usize) - storage.as_ptr() as usize;
                assert_eq!(tp % align.max(16), 0);
                assert_eq!(&storage[off..off+16], &[0; 16]);
                for (field, expected) in [(JIT_TCB_SELF,tp),(JIT_TCB_TID,37),(JIT_TCB_STACK_LO,0x1000),
                    (JIT_TCB_STACK_HI,0x4000),(JIT_TCB_CANARY,0x1234),(JIT_TCB_RT_STOP,0x8000),
                    (JIT_TCB_USER,0),(JIT_TCB_ERRNO,0)] {
                    let i = off - JIT_TCB_SIZE + field;
                    assert_eq!(u64::from_le_bytes(storage[i..i+8].try_into().unwrap()), expected);
                }
                let data = off + 16usize.next_multiple_of(align as usize);
                assert_eq!(&storage[data..data+3], b"tls");
                assert_eq!(&storage[data+3..data+31], &[0; 28]);
                assert_eq!((block[0], block[layout.bytes + 1]), (0xa5,0xa5));
            }
            assert!(Layout::new(&ElfTlsInfo { align: 17, ..ElfTlsInfo::NONE }).is_none());
            assert!(Layout::new(&ElfTlsInfo { memsz: u64::MAX, ..ElfTlsInfo::NONE }).is_none());
        }
    }
}
