// SPDX-License-Identifier: BSD-2-Clause
//! Raw UEFI table and protocol layouts (UEFI 2.10 §4, §7, §9, §12, §13,
//! §37).
//!
//! Only the services the loader calls have function-pointer types; the rest
//! are [`Slot`]s that keep the offsets right.

use core::ffi::c_void;
use core::mem::{offset_of, size_of};

use guid::Guid;

/// The oldest system table revision AbyssBSD boots from: EFI 1.10
/// (`EFI_1_10_SYSTEM_TABLE_REVISION`), which the Mac Pro (Late 2013) reports
/// (ADR-0023). Its boot and runtime services tables are shorter than UEFI
/// 2.x's: see [`BootServices::EFI_1_10_SIZE`] and
/// [`RuntimeServices::EFI_1_10_SIZE`].
pub const EFI_1_10_REVISION: u32 = (1 << 16) | 10;

/// An opaque firmware object handle.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle(pub *mut c_void);

/// A UEFI status code. The high bit marks errors.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Status(pub usize);

impl Status {
    const ERROR_BIT: usize = 1 << (usize::BITS - 1);

    /// Success.
    pub const SUCCESS: Self = Self(0);
    /// `EFI_LOAD_ERROR`.
    pub const LOAD_ERROR: Self = Self::error(1);
    /// `EFI_INVALID_PARAMETER`.
    pub const INVALID_PARAMETER: Self = Self::error(2);
    /// `EFI_UNSUPPORTED`.
    pub const UNSUPPORTED: Self = Self::error(3);
    /// `EFI_BUFFER_TOO_SMALL`.
    pub const BUFFER_TOO_SMALL: Self = Self::error(5);
    /// `EFI_NOT_READY`.
    pub const NOT_READY: Self = Self::error(6);
    /// `EFI_DEVICE_ERROR`.
    pub const DEVICE_ERROR: Self = Self::error(7);
    /// `EFI_OUT_OF_RESOURCES`.
    pub const OUT_OF_RESOURCES: Self = Self::error(9);
    /// `EFI_VOLUME_CORRUPTED`.
    pub const VOLUME_CORRUPTED: Self = Self::error(10);
    /// `EFI_NOT_FOUND`.
    pub const NOT_FOUND: Self = Self::error(14);
    /// `EFI_ABORTED`.
    pub const ABORTED: Self = Self::error(21);

    const fn error(code: usize) -> Self {
        Self(Self::ERROR_BIT | code)
    }

    /// Whether this status is an error rather than success or a warning.
    pub const fn is_error(self) -> bool {
        self.0 & Self::ERROR_BIT != 0
    }

    /// `Ok(())` for success and warnings, `Err(self)` for errors.
    pub const fn ok(self) -> Result<(), Self> {
        if self.is_error() { Err(self) } else { Ok(()) }
    }
}

impl core::fmt::Debug for Status {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match *self {
            Self::SUCCESS => "SUCCESS",
            Self::LOAD_ERROR => "LOAD_ERROR",
            Self::INVALID_PARAMETER => "INVALID_PARAMETER",
            Self::UNSUPPORTED => "UNSUPPORTED",
            Self::BUFFER_TOO_SMALL => "BUFFER_TOO_SMALL",
            Self::NOT_READY => "NOT_READY",
            Self::DEVICE_ERROR => "DEVICE_ERROR",
            Self::OUT_OF_RESOURCES => "OUT_OF_RESOURCES",
            Self::VOLUME_CORRUPTED => "VOLUME_CORRUPTED",
            Self::NOT_FOUND => "NOT_FOUND",
            Self::ABORTED => "ABORTED",
            _ => return write!(f, "Status({:#x})", self.0),
        };
        f.write_str(name)
    }
}

/// An unused service slot. Present only to keep table offsets right.
pub type Slot = usize;

/// Common header of every UEFI table.
#[repr(C)]
#[derive(Debug)]
pub struct TableHeader {
    /// Table-specific signature.
    pub signature: u64,
    /// UEFI specification revision the table conforms to.
    pub revision: u32,
    /// Size of the whole table in bytes.
    pub header_size: u32,
    /// CRC-32 of the table.
    pub crc32: u32,
    /// Must be zero.
    pub reserved: u32,
}

/// `EFI_SYSTEM_TABLE`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct SystemTable {
    pub hdr: TableHeader,
    pub firmware_vendor: *const u16,
    pub firmware_revision: u32,
    pub console_in_handle: Handle,
    pub con_in: *mut c_void,
    pub console_out_handle: Handle,
    pub con_out: *mut SimpleTextOutput,
    pub standard_error_handle: Handle,
    pub std_err: *mut SimpleTextOutput,
    pub runtime_services: *const RuntimeServices,
    pub boot_services: *const BootServices,
    pub number_of_table_entries: usize,
    pub configuration_table: *const ConfigurationTable,
}

impl TableHeader {
    /// Whether the table, `header_size` bytes long, includes the service
    /// pointer at byte `offset` (an `offset_of!` of the table's field). A
    /// service newer than EFI 1.10 is called only after this says yes, and
    /// has a fallback when it says no (ADR-0023).
    #[must_use]
    pub fn provides(&self, offset: usize) -> bool {
        offset
            .checked_add(size_of::<usize>())
            .is_some_and(|end| end <= self.header_size as usize)
    }
}

impl SystemTable {
    /// `"IBI SYST"` in little-endian.
    pub const SIGNATURE: u64 = 0x5453_5953_2049_4249;
}

/// `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct SimpleTextOutput {
    pub reset: Slot,
    pub output_string: unsafe extern "efiapi" fn(*mut SimpleTextOutput, *const u16) -> Status,
    pub test_string: Slot,
    pub query_mode: Slot,
    pub set_mode: Slot,
    pub set_attribute: Slot,
    pub clear_screen: Slot,
    pub set_cursor_position: Slot,
    pub enable_cursor: Slot,
    pub mode: *mut c_void,
}

/// `EFI_TIME` (UEFI 2.10 §8.3).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct Time {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub pad1: u8,
    pub nanosecond: u32,
    /// Minutes from UTC, or 2047 for local time.
    pub time_zone: i16,
    pub daylight: u8,
    pub pad2: u8,
}

/// `EFI_TIME_CAPABILITIES` (UEFI 2.10 §8.3).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct TimeCapabilities {
    pub resolution: u32,
    pub accuracy: u32,
    pub sets_to_zero: u8,
}

/// `EFI_RUNTIME_SERVICES` (UEFI 2.10 §4.5).
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct RuntimeServices {
    pub hdr: TableHeader,
    pub get_time: unsafe extern "efiapi" fn(*mut Time, *mut TimeCapabilities) -> Status,
    pub set_time: unsafe extern "efiapi" fn(*const Time) -> Status,
    pub get_wakeup_time: unsafe extern "efiapi" fn(*mut u8, *mut u8, *mut Time) -> Status,
    pub set_wakeup_time: unsafe extern "efiapi" fn(u8, *const Time) -> Status,
    pub set_virtual_address_map: Slot,
    pub convert_pointer: Slot,
    pub get_variable: unsafe extern "efiapi" fn(
        *const u16,
        *const RawGuid,
        *mut u32,
        *mut usize,
        *mut u8,
    ) -> Status,
    pub get_next_variable_name:
        unsafe extern "efiapi" fn(*mut usize, *mut u16, *mut RawGuid) -> Status,
    pub set_variable:
        unsafe extern "efiapi" fn(*const u16, *const RawGuid, u32, usize, *const u8) -> Status,
    pub get_next_high_monotonic_count: Slot,
    pub reset_system: unsafe extern "efiapi" fn(u32, Status, usize, *const c_void) -> !,
    pub update_capsule: Slot,
    pub query_capsule_capabilities: Slot,
    pub query_variable_info: Slot,
}

impl RuntimeServices {
    /// The table's size in EFI 1.10, which ends at `ResetSystem`; UEFI 2.0
    /// added the capsule services and `QueryVariableInfo`.
    pub const EFI_1_10_SIZE: usize = offset_of!(Self, update_capsule);
}

/// `EFI_BOOT_SERVICES`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct BootServices {
    pub hdr: TableHeader,
    pub raise_tpl: Slot,
    pub restore_tpl: Slot,
    pub allocate_pages: unsafe extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    pub free_pages: unsafe extern "efiapi" fn(u64, usize) -> Status,
    pub get_memory_map: unsafe extern "efiapi" fn(
        *mut usize,
        *mut MemoryDescriptor,
        *mut usize,
        *mut usize,
        *mut u32,
    ) -> Status,
    pub allocate_pool: unsafe extern "efiapi" fn(u32, usize, *mut *mut u8) -> Status,
    pub free_pool: unsafe extern "efiapi" fn(*mut u8) -> Status,
    pub create_event: Slot,
    pub set_timer: Slot,
    pub wait_for_event: Slot,
    pub signal_event: Slot,
    pub close_event: Slot,
    pub check_event: Slot,
    pub install_protocol_interface: Slot,
    pub reinstall_protocol_interface: Slot,
    pub uninstall_protocol_interface: Slot,
    pub handle_protocol:
        unsafe extern "efiapi" fn(Handle, *const RawGuid, *mut *mut c_void) -> Status,
    pub reserved: Slot,
    pub register_protocol_notify: Slot,
    pub locate_handle: Slot,
    pub locate_device_path: Slot,
    pub install_configuration_table: Slot,
    pub load_image: Slot,
    pub start_image: Slot,
    pub exit: Slot,
    pub unload_image: Slot,
    pub exit_boot_services: unsafe extern "efiapi" fn(Handle, usize) -> Status,
    pub get_next_monotonic_count: Slot,
    pub stall: unsafe extern "efiapi" fn(usize) -> Status,
    pub set_watchdog_timer: unsafe extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
    pub connect_controller: Slot,
    pub disconnect_controller: Slot,
    pub open_protocol: Slot,
    pub close_protocol: Slot,
    pub open_protocol_information: Slot,
    pub protocols_per_handle: Slot,
    pub locate_handle_buffer: unsafe extern "efiapi" fn(
        u32,
        *const RawGuid,
        *mut c_void,
        *mut usize,
        *mut *mut Handle,
    ) -> Status,
    pub locate_protocol:
        unsafe extern "efiapi" fn(*const RawGuid, *mut c_void, *mut *mut c_void) -> Status,
    pub install_multiple_protocol_interfaces: Slot,
    pub uninstall_multiple_protocol_interfaces: Slot,
    pub calculate_crc32: Slot,
    pub copy_mem: Slot,
    pub set_mem: Slot,
    pub create_event_ex: Slot,
}

impl BootServices {
    /// The table's size in EFI 1.10, which ends at `SetMem`; UEFI 2.0 added
    /// `CreateEventEx`.
    pub const EFI_1_10_SIZE: usize = offset_of!(Self, create_event_ex);
}

/// `EFI_MEMORY_DESCRIPTOR`. Firmware may use a larger stride than this
/// struct; always step by the descriptor size `GetMemoryMap` returns.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct MemoryDescriptor {
    pub kind: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub number_of_pages: u64,
    pub attribute: u64,
}

/// One `EFI_CONFIGURATION_TABLE` entry.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConfigurationTable {
    /// Identifies the table.
    pub vendor_guid: RawGuid,
    /// Address of the table.
    pub vendor_table: *const c_void,
}

/// A GUID in its in-memory UEFI encoding.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawGuid(pub [u8; 16]);

impl RawGuid {
    /// Decodes to a [`Guid`].
    pub const fn get(self) -> Guid {
        Guid::from_uefi_bytes(self.0)
    }

    /// Encodes a [`Guid`].
    pub const fn new(g: Guid) -> Self {
        Self(g.to_uefi_bytes())
    }
}

/// `EFI_DEVICE_PATH_PROTOCOL`: a path's first node header (UEFI 2.10
/// §10.2); [`crate::DevicePath`] reads the rest.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct DevicePathNode {
    pub kind: u8,
    pub sub_type: u8,
    pub length: [u8; 2],
}

/// `EFI_LOADED_IMAGE_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct LoadedImage {
    pub revision: u32,
    pub parent_handle: Handle,
    pub system_table: *const SystemTable,
    pub device_handle: Handle,
    pub file_path: *const c_void,
    pub reserved: *const c_void,
    pub load_options_size: u32,
    pub load_options: *const c_void,
    pub image_base: *const c_void,
    pub image_size: u64,
    pub image_code_type: u32,
    pub image_data_type: u32,
    pub unload: Slot,
}

/// `EFI_BLOCK_IO_PROTOCOL` (UEFI 2.10 §13.9).
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct BlockIo {
    pub revision: u64,
    pub media: *const BlockIoMedia,
    pub reset: Slot,
    pub read_blocks:
        unsafe extern "efiapi" fn(*mut BlockIo, u32, u64, usize, *mut c_void) -> Status,
    pub write_blocks: Slot,
    pub flush_blocks: Slot,
}

/// `EFI_BLOCK_IO_MEDIA`, the revision 1 fields.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct BlockIoMedia {
    pub media_id: u32,
    pub removable_media: u8,
    pub media_present: u8,
    pub logical_partition: u8,
    pub read_only: u8,
    pub write_caching: u8,
    pub block_size: u32,
    pub io_align: u32,
    pub last_block: u64,
}

/// `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct SimpleFileSystem {
    pub revision: u64,
    pub open_volume: unsafe extern "efiapi" fn(*mut SimpleFileSystem, *mut *mut File) -> Status,
}

/// `EFI_FILE_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct File {
    pub revision: u64,
    pub open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    pub close: unsafe extern "efiapi" fn(*mut File) -> Status,
    pub delete: unsafe extern "efiapi" fn(*mut File) -> Status,
    pub read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut c_void) -> Status,
    pub write: unsafe extern "efiapi" fn(*mut File, *mut usize, *const c_void) -> Status,
    pub get_position: Slot,
    pub set_position: Slot,
    pub get_info:
        unsafe extern "efiapi" fn(*mut File, *const RawGuid, *mut usize, *mut c_void) -> Status,
    pub set_info: Slot,
    pub flush: unsafe extern "efiapi" fn(*mut File) -> Status,
}

/// File open modes.
pub mod file_mode {
    /// `EFI_FILE_MODE_READ`.
    pub const READ: u64 = 1;
    /// `EFI_FILE_MODE_WRITE`.
    pub const WRITE: u64 = 2;
    /// `EFI_FILE_MODE_CREATE`.
    pub const CREATE: u64 = 1 << 63;
}

/// The fixed part of `EFI_FILE_INFO`; the name follows.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct FileInfo {
    pub size: u64,
    pub file_size: u64,
    pub physical_size: u64,
    pub create_time: [u8; 16],
    pub last_access_time: [u8; 16],
    pub modification_time: [u8; 16],
    pub attribute: u64,
}

/// `EFI_GRAPHICS_OUTPUT_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct GraphicsOutput {
    pub query_mode: Slot,
    pub set_mode: Slot,
    pub blt: Slot,
    pub mode: *const GraphicsMode,
}

/// `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct GraphicsMode {
    pub max_mode: u32,
    pub mode: u32,
    pub info: *const GraphicsModeInfo,
    pub size_of_info: usize,
    pub frame_buffer_base: u64,
    pub frame_buffer_size: usize,
}

/// `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[allow(missing_docs)]
pub struct GraphicsModeInfo {
    pub version: u32,
    pub horizontal_resolution: u32,
    pub vertical_resolution: u32,
    pub pixel_format: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub reserved_mask: u32,
    pub pixels_per_scan_line: u32,
}

/// `EFI_RNG_PROTOCOL`.
#[repr(C)]
#[derive(Debug)]
#[allow(missing_docs)]
pub struct Rng {
    pub get_info: Slot,
    pub get_rng: unsafe extern "efiapi" fn(*mut Rng, *const RawGuid, usize, *mut u8) -> Status,
}
