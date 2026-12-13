//! ntdll'deki belgelenmemiş bellek yönetimi çağrıları.
//!
//! Yapı düzenleri Process Hacker / System Informer `phnt` başlıklarıyla birebirdir.
//! Hepsi yalnız x64 için doğrulanmıştır.

use std::ffi::c_void;

pub type NtStatus = i32;

pub const fn nt_success(status: NtStatus) -> bool {
    status >= 0
}

// SYSTEM_INFORMATION_CLASS
pub const SYSTEM_FILE_CACHE_INFORMATION_EX: u32 = 81;
pub const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
pub const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;
pub const SYSTEM_REGISTRY_RECONCILIATION_INFORMATION: u32 = 155;

// PROCESS_INFORMATION_CLASS
pub const PROCESS_WORKING_SET_INFORMATION: u32 = 1;

// SYSTEM_MEMORY_LIST_COMMAND
#[allow(dead_code)]
pub const MEMORY_EMPTY_WORKING_SETS: u32 = 2;
pub const MEMORY_FLUSH_MODIFIED_LIST: u32 = 3;
pub const MEMORY_PURGE_STANDBY_LIST: u32 = 4;
pub const MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST: u32 = 5;

#[repr(C)]
#[derive(Default)]
pub struct SystemMemoryListInformation {
    pub zero_page_count: usize,
    pub free_page_count: usize,
    pub modified_page_count: usize,
    pub modified_no_write_page_count: usize,
    pub bad_page_count: usize,
    pub page_count_by_priority: [usize; 8],
    pub repurposed_pages_by_priority: [usize; 8],
    pub modified_page_count_page_file: usize,
}

#[repr(C)]
#[derive(Default)]
pub struct SystemFileCacheInformation {
    pub current_size: usize,
    pub peak_size: usize,
    pub page_fault_count: u32,
    pub minimum_working_set: usize,
    pub maximum_working_set: usize,
    pub current_size_including_transition_in_pages: usize,
    pub peak_size_including_transition_in_pages: usize,
    pub transition_re_purpose_count: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct MemoryCombineInformationEx {
    pub handle: *mut c_void,
    pub pages_combined: usize,
    pub flags: u32,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    pub fn NtSetSystemInformation(class: u32, info: *mut c_void, length: u32) -> NtStatus;
    pub fn NtQuerySystemInformation(class: u32, info: *mut c_void, length: u32, return_length: *mut u32) -> NtStatus;
}

/// `NtSetSystemInformation`'ı tipli bir değerle çağırır.
pub fn set<T>(class: u32, value: &mut T) -> NtStatus {
    if std::mem::size_of::<T>() == 0 {
        return -1; // STATUS_UNSUCCESSFUL
    }
    // SAFETY: `value` çağrı süresince geçerli, uzunluk tipin boyutu.
    unsafe { NtSetSystemInformation(class, (value as *mut T).cast(), size_of::<T>() as u32) }
}

/// Veri taşımayan sınıflar için (ör. kayıt defteri uzlaştırma).
pub fn set_empty(class: u32) -> NtStatus {
    // SAFETY: Bu sınıflar tampon beklemez.
    unsafe { NtSetSystemInformation(class, std::ptr::null_mut(), 0) }
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    pub fn NtSetInformationProcess(
        process_handle: *mut c_void,
        process_information_class: u32,
        process_information: *mut c_void,
        process_information_length: u32,
    ) -> NtStatus;
}

/// Tek bir sürecin working set'ini boşaltır.
/// `PROCESS_SET_QUOTA` erişimi gerektirir.
pub fn empty_single_working_set(process_handle: *mut c_void) -> NtStatus {
    // SAFETY: Process handle geçerli ve erişim yetkisi verilmiş varsayılıyor.
    unsafe { NtSetInformationProcess(process_handle, PROCESS_WORKING_SET_INFORMATION, std::ptr::null_mut(), 0) }
}

pub fn query<T: Default>(class: u32) -> Result<T, NtStatus> {
    if std::mem::size_of::<T>() == 0 {
        return Err(-1);
    }
    let mut value = T::default();
    let mut return_len = 0u32;
    // SAFETY: Tampon `T` boyutunda ve yazılabilir.
    let status = unsafe {
        NtQuerySystemInformation(class, (&mut value as *mut T).cast(), size_of::<T>() as u32, &mut return_len)
    };
    if nt_success(status) { Ok(value) } else { Err(status) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_phnt_x64() {
        assert_eq!(size_of::<SystemMemoryListInformation>(), 22 * 8);
        assert_eq!(size_of::<SystemFileCacheInformation>(), 64);
        assert_eq!(size_of::<MemoryCombineInformationEx>(), 24);
    }
}
