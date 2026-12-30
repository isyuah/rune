//! Bindings extracted from `windows-sys` 0.61.2.

crate::link::link!("kernel32.dll" "system" {
    pub fn CreateFileMappingW(hfile: crate::Win32::Foundation::HANDLE, lpfilemappingattributes: *const crate::Win32::Security::SECURITY_ATTRIBUTES, flprotect: PAGE_PROTECTION_FLAGS, dwmaximumsizehigh: u32, dwmaximumsizelow: u32, lpname: crate::core::PCWSTR) -> crate::Win32::Foundation::HANDLE;
    pub fn CreateMemoryResourceNotification(notificationtype: MEMORY_RESOURCE_NOTIFICATION_TYPE) -> crate::Win32::Foundation::HANDLE;
    pub fn GetProcessHeap() -> crate::Win32::Foundation::HANDLE;
    pub fn GlobalAlloc(uflags: GLOBAL_ALLOC_FLAGS, dwbytes: usize) -> crate::Win32::Foundation::HGLOBAL;
    pub fn GlobalLock(hmem: crate::Win32::Foundation::HGLOBAL) -> *mut ::core::ffi::c_void;
    pub fn GlobalSize(hmem: crate::Win32::Foundation::HGLOBAL) -> usize;
    pub fn GlobalUnlock(hmem: crate::Win32::Foundation::HGLOBAL) -> crate::core::BOOL;
    pub fn HeapCompact(hheap: crate::Win32::Foundation::HANDLE, dwflags: u32) -> usize;
    pub fn HeapSetInformation(heaphandle: crate::Win32::Foundation::HANDLE, heapinformationclass: HEAP_INFORMATION_CLASS, heapinformation: *const ::core::ffi::c_void, heapinformationlength: usize) -> crate::core::BOOL;
    pub fn MapViewOfFile(hfilemappingobject: crate::Win32::Foundation::HANDLE, dwdesiredaccess: FILE_MAP, dwfileoffsethigh: u32, dwfileoffsetlow: u32, dwnumberofbytestomap: usize) -> MEMORY_MAPPED_VIEW_ADDRESS;
    pub fn PrefetchVirtualMemory(hprocess: crate::Win32::Foundation::HANDLE, numberofentries: usize, virtualaddresses: *const WIN32_MEMORY_RANGE_ENTRY, flags: u32) -> crate::core::BOOL;
    pub fn QueryMemoryResourceNotification(resourcenotificationhandle: crate::Win32::Foundation::HANDLE, resourcestate: *mut crate::core::BOOL) -> crate::core::BOOL;
    pub fn SetProcessWorkingSetSizeEx(hprocess: crate::Win32::Foundation::HANDLE, dwminimumworkingsetsize: usize, dwmaximumworkingsetsize: usize, flags: u32) -> crate::core::BOOL;
    pub fn UnmapViewOfFile(lpbaseaddress: MEMORY_MAPPED_VIEW_ADDRESS) -> crate::core::BOOL;
});

pub type FILE_MAP = u32;
pub type GLOBAL_ALLOC_FLAGS = u32;
pub type HEAP_INFORMATION_CLASS = i32;
pub type MEMORY_RESOURCE_NOTIFICATION_TYPE = i32;
pub type PAGE_PROTECTION_FLAGS = u32;

pub const FILE_MAP_READ: FILE_MAP = 4u32;
pub const GMEM_MOVEABLE: GLOBAL_ALLOC_FLAGS = 2u32;
pub const GMEM_ZEROINIT: GLOBAL_ALLOC_FLAGS = 64u32;
pub const HeapOptimizeResources: HEAP_INFORMATION_CLASS = 3i32;
pub const HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION: u32 = 1u32;
pub const LowMemoryResourceNotification: MEMORY_RESOURCE_NOTIFICATION_TYPE = 0i32;
pub const PAGE_READONLY: PAGE_PROTECTION_FLAGS = 2u32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HEAP_OPTIMIZE_RESOURCES_INFORMATION {
    pub Version: u32,
    pub Flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MEMORY_MAPPED_VIEW_ADDRESS {
    pub Value: *mut ::core::ffi::c_void,
}

impl Default for MEMORY_MAPPED_VIEW_ADDRESS {
    fn default() -> Self {
        unsafe { ::core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WIN32_MEMORY_RANGE_ENTRY {
    pub VirtualAddress: *mut ::core::ffi::c_void,
    pub NumberOfBytes: usize,
}

impl Default for WIN32_MEMORY_RANGE_ENTRY {
    fn default() -> Self {
        unsafe { ::core::mem::zeroed() }
    }
}
