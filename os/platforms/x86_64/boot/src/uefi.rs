//! The part of UEFI 2.10 the loader calls, as `#[repr(C)]` tables. Entries the loader never
//! calls are kept as pointer-sized slots (names starting with `_`) so the offsets are right.

use core::ffi::c_void;

pub type Handle = *mut c_void;
pub type Status = usize;

const ERROR_BIT: usize = 1 << (usize::BITS - 1);
pub const LOAD_ERROR: Status = ERROR_BIT | 1;
pub const BUFFER_TOO_SMALL: Status = ERROR_BIT | 5;
pub const OUT_OF_RESOURCES: Status = ERROR_BIT | 9;
pub const NOT_FOUND: Status = ERROR_BIT | 14;

pub fn is_error(status: Status) -> bool {
    status & ERROR_BIT != 0
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

pub const GOP_GUID: Guid = Guid(0x9042_a9de, 0x23dc, 0x4a38, [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a]);
pub const ACPI_20_TABLE_GUID: Guid = Guid(0x8868_e871, 0xe4f1, 0x11d3, [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81]);
pub const DTB_TABLE_GUID: Guid = Guid(0xb1b6_21d5, 0xf19c, 0x41a5, [0x83, 0x0b, 0xd9, 0x15, 0x2c, 0x69, 0xaa, 0xe0]);
pub const LOADED_IMAGE_GUID: Guid = Guid(0x5b1b_31a1, 0x9562, 0x11d2, [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
pub const SIMPLE_FILE_SYSTEM_GUID: Guid = Guid(0x964e_5b22, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
pub const DEVICE_PATH_GUID: Guid = Guid(0x0957_6e91, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
pub const BLOCK_IO_GUID: Guid = Guid(0x964e_5b21, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
pub const DISK_IO_GUID: Guid = Guid(0xce34_5171, 0xba0b, 0x11d2, [0x8e, 0x4f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
pub const INPUT_EX_GUID: Guid = Guid(0xdd9e_7534, 0x7762, 0x4698, [0x8c, 0x14, 0xf5, 0x85, 0x17, 0xa6, 0x25, 0xaa]);
pub const USB_IO_GUID: Guid = Guid(0x2b2f_68d6, 0x0cd2, 0x44cf, [0x8e, 0x8b, 0xbb, 0xa2, 0x0b, 0x1b, 0x5b, 0x75]);

/// UEFI 2.10 sections 12.2, 13.7, 13.9 and 17.2. Only protocol prefixes are used.
#[repr(C)]
#[derive(Default)]
pub struct KeyData {
    pub scan: u16,
    pub unicode: u16,
    _shift: u32,
    _toggle: u8,
}

#[repr(C)]
pub struct InputEx {
    pub reset: extern "efiapi" fn(*mut InputEx, u8) -> Status,
    pub read: extern "efiapi" fn(*mut InputEx, *mut KeyData) -> Status,
    pub wait_for_key: Handle,
}

#[repr(C)]
pub struct UsbIo {
    pub control: extern "efiapi" fn(*mut UsbIo, *const [u8; 8], u32, u32, *mut u8, usize, *mut u32) -> Status,
    _transfers_and_descriptors: [usize; 7],
    pub interface: extern "efiapi" fn(*mut UsbIo, *mut [u8; 9]) -> Status,
}

#[repr(C)]
pub struct BlockIo {
    _revision: u64,
    pub media: *const BlockMedia,
}

#[repr(C)]
pub struct BlockMedia {
    pub id: u32,
    pub removable: u8,
    pub present: u8,
    pub partition: u8,
    _read_only: u8,
    _write_caching: u8,
    pub block_size: u32,
    _io_align: u32,
    pub last_block: u64,
}

#[repr(C)]
pub struct DiskIo {
    _revision: u64,
    pub read: extern "efiapi" fn(*mut DiskIo, u32, u64, usize, *mut u8) -> Status,
}

#[repr(C)]
pub struct TableHeader {
    _signature: u64,
    _revision: u32,
    _header_size: u32,
    _crc32: u32,
    _reserved: u32,
}

#[repr(C)]
pub struct SystemTable {
    _hdr: TableHeader,
    _firmware_vendor: *const u16,
    _firmware_revision: u32,
    _console_in_handle: Handle,
    _con_in: *mut c_void,
    _console_out_handle: Handle,
    pub con_out: *mut SimpleTextOutput,
    _standard_error_handle: Handle,
    _std_err: *mut c_void,
    pub runtime_services: *const RuntimeServices,
    pub boot_services: *const BootServices,
    pub number_of_table_entries: usize,
    pub configuration_table: *const ConfigurationTable,
}

#[repr(C)]
pub struct ConfigurationTable {
    pub vendor_guid: Guid,
    pub vendor_table: *mut c_void,
}

#[repr(C)]
pub struct SimpleTextOutput {
    _reset: usize,
    pub output_string: extern "efiapi" fn(this: *mut SimpleTextOutput, string: *const u16) -> Status,
}

/// `EFI_TIME`, as `GetTime` fills it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Time {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    _pad1: u8,
    _nanosecond: u32,
    /// Minutes the time lies behind UTC (UTC = time + zone), or `TIME_ZONE_UNSPECIFIED`.
    pub time_zone: i16,
    _daylight: u8,
    _pad2: u8,
}

pub const TIME_ZONE_UNSPECIFIED: i16 = 0x07FF;

#[repr(C)]
pub struct RuntimeServices {
    _hdr: TableHeader,
    pub get_time: extern "efiapi" fn(time: *mut Time, capabilities: *mut c_void) -> Status,
    _time_and_virtual_map: [usize; 5],
    pub get_variable: extern "efiapi" fn(*const u16, *const Guid, *mut u32, *mut usize, *mut u8) -> Status,
    _get_next_variable_name: usize,
    pub set_variable: extern "efiapi" fn(*const u16, *const Guid, u32, usize, *const u8) -> Status,
}

pub const ALLOCATE_ANY_PAGES: u32 = 0;
pub const ALLOCATE_MAX_ADDRESS: u32 = 1;
pub const ALLOCATE_ADDRESS: u32 = 2;

/// The memory type of everything the loader allocates. The types of the firmware's map are
/// `makepad_os_core::uefi_map`'s.
pub const MEMORY_LOADER_DATA: u32 = 2;

/// `EFI_MEMORY_DESCRIPTOR`. The firmware's entries may be larger: step by its `desc_size`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemoryDescriptor {
    pub memory_type: u32,
    pub physical_start: u64,
    _virtual_start: u64,
    pub number_of_pages: u64,
    _attribute: u64,
}

#[repr(C)]
pub struct BootServices {
    _hdr: TableHeader,
    _raise_tpl: usize,
    _restore_tpl: usize,
    pub allocate_pages: extern "efiapi" fn(alloc_type: u32, memory_type: u32, pages: usize, memory: *mut u64) -> Status,
    pub free_pages: extern "efiapi" fn(memory: u64, pages: usize) -> Status,
    pub get_memory_map:
        extern "efiapi" fn(map_size: *mut usize, map: *mut u8, map_key: *mut usize, desc_size: *mut usize, desc_version: *mut u32) -> Status,
    pub allocate_pool: extern "efiapi" fn(u32, usize, *mut *mut c_void) -> Status,
    pub free_pool: extern "efiapi" fn(buffer: *mut c_void) -> Status,
    _create_event: usize,
    _set_timer: usize,
    pub wait_for_event: extern "efiapi" fn(usize, *const Handle, *mut usize) -> Status,
    _signal_event: usize,
    _close_event: usize,
    _check_event: usize,
    _install_protocol_interface: usize,
    _reinstall_protocol_interface: usize,
    _uninstall_protocol_interface: usize,
    pub handle_protocol: extern "efiapi" fn(handle: Handle, protocol: *const Guid, interface: *mut *mut c_void) -> Status,
    _reserved: usize,
    _register_protocol_notify: usize,
    _locate_handle: usize,
    _locate_device_path: usize,
    _install_configuration_table: usize,
    _load_image: usize,
    _start_image: usize,
    _exit: usize,
    _unload_image: usize,
    pub exit_boot_services: extern "efiapi" fn(image: Handle, map_key: usize) -> Status,
    _get_next_monotonic_count: usize,
    pub stall: extern "efiapi" fn(microseconds: usize) -> Status,
    _set_watchdog_timer: usize,
    _connect_controller: usize,
    _disconnect_controller: usize,
    _open_protocol: usize,
    _close_protocol: usize,
    _open_protocol_information: usize,
    _protocols_per_handle: usize,
    pub locate_handle_buffer: extern "efiapi" fn(u32, *const Guid, *mut c_void, *mut usize, *mut *mut Handle) -> Status,
    pub locate_protocol: extern "efiapi" fn(protocol: *const Guid, registration: *mut c_void, interface: *mut *mut c_void) -> Status,
}

pub const DP_TYPE_MEDIA: u8 = 0x04;
pub const DP_SUBTYPE_FILEPATH: u8 = 0x04;
pub const DP_TYPE_END: u8 = 0x7F;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DevicePathHeader {
    pub kind: u8,
    pub sub_type: u8,
    pub length: [u8; 2],
}

impl DevicePathHeader {
    pub const fn byte_len(self) -> usize {
        u16::from_le_bytes(self.length) as usize
    }
}

#[repr(C)]
pub struct LoadedImage {
    _revision: u32,
    _parent_handle: Handle,
    _system_table: *const SystemTable,
    pub device_handle: Handle,
    pub file_path: *const DevicePathHeader,
}

#[repr(C)]
pub struct SimpleFileSystem {
    _revision: u64,
    pub open_volume: extern "efiapi" fn(this: *mut SimpleFileSystem, root: *mut *mut File) -> Status,
}

pub const FILE_MODE_READ: u64 = 1;
pub const FILE_MODE_WRITE: u64 = 2;

#[repr(C)]
pub struct File {
    _revision: u64,
    pub open: extern "efiapi" fn(this: *mut File, new: *mut *mut File, name: *const u16, mode: u64, attributes: u64) -> Status,
    pub close: extern "efiapi" fn(this: *mut File) -> Status,
    _delete: usize,
    pub read: extern "efiapi" fn(this: *mut File, size: *mut usize, buffer: *mut u8) -> Status,
    pub write: extern "efiapi" fn(this: *mut File, size: *mut usize, buffer: *const u8) -> Status,
    pub get_position: extern "efiapi" fn(this: *mut File, position: *mut u64) -> Status,
    pub set_position: extern "efiapi" fn(this: *mut File, position: u64) -> Status,
    _get_info: usize,
    _set_info: usize,
    pub flush: extern "efiapi" fn(this: *mut File) -> Status,
}

pub const PIXEL_RGBX: u32 = 0;
pub const PIXEL_BGRX: u32 = 1;
pub const PIXEL_BIT_MASK: u32 = 2;

#[repr(C)]
pub struct GraphicsOutput {
    /// The description of mode `mode`, in a pool buffer the caller frees.
    pub query_mode: extern "efiapi" fn(this: *const GraphicsOutput, mode: u32, size_of_info: *mut usize, info: *mut *const GraphicsModeInfo) -> Status,
    pub set_mode: extern "efiapi" fn(this: *const GraphicsOutput, mode: u32) -> Status,
    _blt: usize,
    pub mode: *const GraphicsMode,
}

#[repr(C)]
pub struct GraphicsMode {
    pub max_mode: u32,
    _mode: u32,
    pub info: *const GraphicsModeInfo,
    _size_of_info: usize,
    pub frame_buffer_base: u64,
    pub frame_buffer_size: usize,
}

#[repr(C)]
pub struct GraphicsModeInfo {
    _version: u32,
    pub horizontal_resolution: u32,
    pub vertical_resolution: u32,
    pub pixel_format: u32,
    _pixel_information: [u32; 4],
    pub pixels_per_scan_line: u32,
}
