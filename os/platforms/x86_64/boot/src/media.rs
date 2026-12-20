//! Firmware services used only during discovery. No firmware pointers cross the handoff.
use super::{uefi, BootServices, Guid, Handle, Loader};
use alloc::vec::Vec;
use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::null_mut,
    sync::atomic::{AtomicPtr, Ordering},
};
use makepad_os_core::{hal::HalError, store::{BlockDevice, STORE_BLOCK_SIZE}};

struct FirmwarePool;

#[global_allocator]
static POOL: FirmwarePool = FirmwarePool;
static SERVICES: AtomicPtr<BootServices> = AtomicPtr::new(null_mut());

pub fn init_allocator(bs: &'static BootServices) {
    SERVICES.store(core::ptr::from_ref(bs).cast_mut(), Ordering::Release);
}

// SAFETY: all alloc users (the picker and volume probe) run on the BSP and
// drop their objects before boot() takes the final memory map. UEFI 2.10
// section 7.2.4 guarantees eight-byte alignment. Keep the original allocation
// in the preceding word to handle Rust layouts with stricter alignment.
unsafe impl GlobalAlloc for FirmwarePool {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(bs) = SERVICES.load(Ordering::Acquire).as_ref() else { return null_mut() };
        let word = core::mem::size_of::<usize>();
        let align = layout.align().max(word);
        let Some(len) = layout.size().checked_add(align - 1 + word) else { return null_mut() };
        let mut raw = null_mut();
        if uefi::is_error((bs.allocate_pool)(uefi::MEMORY_LOADER_DATA, len, &mut raw)) || raw.is_null() {
            return null_mut();
        }
        let start = raw.cast::<u8>().add(word);
        let data = start.add(start.align_offset(align));
        data.cast::<*mut core::ffi::c_void>().sub(1).write(raw);
        data
    }

    unsafe fn dealloc(&self, data: *mut u8, _: Layout) {
        let bs = &*SERVICES.load(Ordering::Acquire);
        (bs.free_pool)(data.cast::<*mut core::ffi::c_void>().sub(1).read());
    }
}

impl Loader {
    pub fn handles(&self, guid: &Guid) -> Vec<Handle> {
        let mut handles = null_mut();
        let mut count = 0;
        // LocateHandleBuffer(ByProtocol) returns a caller-owned pool allocation.
        if uefi::is_error((self.bs.locate_handle_buffer)(2, guid, null_mut(), &mut count, &mut handles)) || handles.is_null() {
            return Vec::new();
        }
        // SAFETY: successful firmware call above returned count handles.
        let result = unsafe { core::slice::from_raw_parts(handles, count) }.to_vec();
        (self.bs.free_pool)(handles.cast());
        result
    }

    /// UEFI 2.10 section 10.3. Keep the physical path up to, but excluding,
    /// the GPT/MBR partition node so we can match the ESP to its parent disk.
    pub fn route(&self, handle: Handle) -> Option<Route> {
        let mut cursor = self.protocol::<u8>(handle, &uefi::DEVICE_PATH_GUID)?;
        let mut path = Vec::new();
        let mut usb = false;
        let mut ps2 = false;
        let mut storage = false;
        loop {
            // SAFETY: EFI_DEVICE_PATH_PROTOCOL is a sequence of potentially
            // unaligned nodes, each covering Length bytes, terminated by End.
            let header = unsafe { cursor.cast::<uefi::DevicePathHeader>().read_unaligned() };
            let size = header.byte_len();
            if size < 4 { return None; }
            let node = unsafe { core::slice::from_raw_parts(cursor, size) };
            match (header.kind, header.sub_type) {
                (uefi::DP_TYPE_END, 0xff) if size == 4 => break,
                (1, 1) if size == 6 => storage = true, // PCI (including VirtIO)
                (2, 1 | 2) if size >= 12 => {
                    // ACPI PNP0303, the standard PC keyboard.
                    ps2 |= node[4..8] == 0x0303_41d0u32.to_le_bytes();
                }
                (3, 5 | 15 | 16) => usb = true, // USB, USB Class, USB WWID
                (3, 1 | 2 | 18 | 23 | 29) => storage = true, // ATA/SCSI/SATA/NVMe/eMMC
                (uefi::DP_TYPE_MEDIA, 1) if size == 42 => {
                    // A nonterminal partition node could hide another transport.
                    let end = unsafe { cursor.add(size).cast::<uefi::DevicePathHeader>().read_unaligned() };
                    if (end.kind, end.sub_type, end.byte_len()) != (uefi::DP_TYPE_END, 0xff, 4) {
                        return None;
                    }
                    break;
                }
                _ => return None, // includes serial, network, Bluetooth and multi-instance paths
            }
            path.extend_from_slice(node);
            cursor = unsafe { cursor.add(size) };
        }
        match (usb, ps2, storage) {
            (true, _, _) => Some(Route::Usb),
            (_, true, _) => Some(Route::Keyboard),
            (_, _, true) => Some(Route::Fixed(path)),
            _ => None,
        }
    }

    pub fn internal_disk(&self) -> Option<Disk<'_>> {
        let loaded = self.protocol::<uefi::LoadedImage>(self.image, &uefi::LOADED_IMAGE_GUID)?;
        // SAFETY: the firmware owns this loaded-image protocol until we exit.
        let parent = self.route(unsafe { (*loaded).device_handle })?;
        let Route::Fixed(_) = parent else { return None };
        self.handles(&uefi::BLOCK_IO_GUID).into_iter().find_map(|handle| {
            if self.route(handle).as_ref() != Some(&parent) { return None; }
            self.disk(handle, false)
        })
    }

    pub fn usb_disks(&self) -> impl Iterator<Item = Disk<'_>> {
        self.handles(&uefi::BLOCK_IO_GUID).into_iter().filter_map(|handle| {
            if self.route(handle) != Some(Route::Usb) { return None; }
            self.disk(handle, true)
        })
    }

    fn disk(&self, handle: Handle, usb: bool) -> Option<Disk<'_>> {
        let io = self.protocol::<uefi::BlockIo>(handle, &uefi::BLOCK_IO_GUID)?;
        // SAFETY: HandleProtocol returned the firmware-owned Block I/O interface.
        let media = unsafe { (*io).media.as_ref()? };
        if media.partition != 0 || media.present == 0 || (!usb && media.removable != 0) {
            return None;
        }
        let bytes = media.last_block.checked_add(1)?.checked_mul(u64::from(media.block_size))?;
        Some(Disk { loader: self, handle, id: media.id, blocks: bytes / STORE_BLOCK_SIZE as u64 })
    }
}

#[derive(PartialEq)]
pub enum Route {
    Fixed(Vec<u8>),
    Keyboard,
    Usb,
}

/// The firmware's Disk I/O protocol handles any Block I/O alignment
/// requirements. Freeze MediaId at discovery and never write the boot volume.
#[derive(Clone, Copy)]
pub struct Disk<'l> {
    loader: &'l Loader,
    handle: Handle,
    id: u32,
    blocks: u64,
}

impl BlockDevice for Disk<'_> {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 || start > self.blocks || (buf.len() / STORE_BLOCK_SIZE) as u64 > self.blocks - start {
            return Err(HalError::InvalidArg);
        }
        let mut offset = start * STORE_BLOCK_SIZE as u64;
        for chunk in buf.chunks_mut(super::READ_CHUNK) {
            let io = self.loader.protocol::<uefi::DiskIo>(self.handle, &uefi::DISK_IO_GUID).ok_or(HalError::Io)?;
            // SAFETY: the current handle provides this synchronous interface.
            let read = unsafe { (*io).read };
            if uefi::is_error(read(io, self.id, offset, chunk.len(), chunk.as_mut_ptr())) {
                return Err(HalError::Io);
            }
            offset += chunk.len() as u64;
        }
        Ok(())
    }

    fn write_blocks(&mut self, _: u64, _: &[u8]) -> Result<(), HalError> { Err(HalError::Unsupported) }
    fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
}
