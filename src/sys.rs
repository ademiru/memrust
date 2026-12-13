//! Küçük Win32 yardımcıları: geniş dize, yetki, süreç bilgisi.

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::LazyLock;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, InitializeSecurityDescriptor, LUID_AND_ATTRIBUTES,
    LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES, SetSecurityDescriptorDacl,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
};

pub fn restricted_sa() -> Option<SecurityAttributes> {
    let mut sd_buf = vec![0u8; 1024];
    let sd_ptr = sd_buf.as_mut_ptr().cast::<c_void>();

    // SAFETY: Tampon boyutu yeterli.
    unsafe {
        if InitializeSecurityDescriptor(sd_ptr, 1) == 0 {
            return None;
        }
        if SetSecurityDescriptorDacl(sd_ptr, 1, std::ptr::null_mut(), 0) == 0 {
            return None;
        }
    }

    Some(SecurityAttributes {
        _buffer: sd_buf,
        sa: SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        },
    })
}

pub struct SecurityAttributes {
    _buffer: Vec<u8>,
    pub sa: SECURITY_ATTRIBUTES,
}
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// NUL ile biten UTF-16 dize.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Sabit boyutlu UTF-16 alanına (ör. `szTip`) kırparak kopyalar; her zaman NUL ile biter.
pub fn copy_wide(dst: &mut [u16], src: &str) {
    let mut n = 0;
    for unit in src.encode_utf16() {
        if n + 1 >= dst.len() {
            break;
        }
        dst[n] = unit;
        n += 1;
    }
    dst[n..].fill(0);
}

struct Token(HANDLE);

impl Token {
    fn current(access: u32) -> Option<Self> {
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: Geçerli süreç sözde tutamacı ve çıktı işaretçisi.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut handle) };
        (ok != 0).then_some(Self(handle))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: Tutamaç OpenProcessToken'dan geldi ve bir kez kapatılır.
        unsafe { CloseHandle(self.0) };
    }
}

/// Süreç yükseltilmiş (yönetici) belirteçle mi çalışıyor.
pub fn is_elevated() -> bool {
    static ELEVATED: LazyLock<bool> = LazyLock::new(|| {
        let Some(token) = Token::current(TOKEN_QUERY) else { return false };
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        // SAFETY: Çıktı tamponu TOKEN_ELEVATION boyutunda.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
        };
        ok != 0 && elevation.TokenIsElevated != 0
    });
    *ELEVATED
}

/// Belirtecin sahip olduğu ayrıcalıkları etkinleştirir. Hepsi etkinleştiyse `true`.
pub fn enable_privileges(names: &[&str]) -> bool {
    let Some(token) = Token::current(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY) else { return false };
    let mut all = true;
    for name in names {
        let mut luid = LUID { LowPart: 0, HighPart: 0 };
        let wname = wide(name);
        // SAFETY: Ad NUL ile bitiyor, LUID çıktısı geçerli.
        if unsafe { LookupPrivilegeValueW(std::ptr::null(), wname.as_ptr(), &mut luid) } == 0 {
            all = false;
            continue;
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        // SAFETY: Belirteç ayar hakkıyla açıldı, yapı tek öğe taşıyor.
        let ok =
            unsafe { AdjustTokenPrivileges(token.0, 0, &privileges, 0, std::ptr::null_mut(), std::ptr::null_mut()) };
        // AdjustTokenPrivileges, ayrıcalık yoksa bile başarı döner; asıl sonuç son hatada.
        // SAFETY: Hemen önceki çağrının hata kodu okunuyor.
        if ok == 0 || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            all = false;
        }
    }
    all
}

/// Çalışan exe'nin tam yolu.
pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("memrust.exe"))
}

/// Açılıştan beri geçen saniye (monoton; saat değişikliğinden etkilenmez).
pub fn uptime_secs() -> u64 {
    // SAFETY: Yan etkisiz sayaç okuması.
    unsafe { GetTickCount64() / 1000 }
}

/// Unix zamanı (saniye).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Çalışan süreçlerden en çok bellek (Working Set) tüketen 8 süreci döndürür.
/// Aynı isimli süreçler (büyük/küçük harf duyarsız) gruplanır, toplam Working Set MB cinsinden verilir.
pub fn top_memory_consumers() -> Vec<(String, u64)> {
    use std::collections::HashMap;

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() {
        return Vec::new();
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    let mut map: HashMap<String, u64> = HashMap::new();

    unsafe {
        let mut ok = Process32FirstW(snapshot, &mut entry);

        while ok != 0 {
            // Get process name
            let name = String::from_utf16_lossy(&entry.szExeFile).trim_end_matches('\0').to_lowercase();

            // Open process to get memory info
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
            if !handle.is_null() {
                let mut pmc = PROCESS_MEMORY_COUNTERS::default();
                let ok = GetProcessMemoryInfo(handle, &mut pmc, size_of::<PROCESS_MEMORY_COUNTERS>() as u32);
                if ok != 0 {
                    let ws = pmc.WorkingSetSize as u64;
                    *map.entry(name).or_insert(0) += ws;
                }
                CloseHandle(handle);
            }

            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }

    let mut vec: Vec<(String, u64)> = map.into_iter().collect();
    vec.sort_by_key(|a| std::cmp::Reverse(a.1));
    vec.truncate(8);
    // Convert to MB
    vec.iter_mut().for_each(|(_, v)| *v /= 1024 * 1024);
    vec
}

/// Tam ekran / D3D tam ekran durumu kontrolü.
/// QUNS_RUNNING_D3D_FULL_SCREEN (0x00000002) veya QUNS_BUSY (0x00000001) durumunda true döndürür.
pub fn is_fullscreen_active() -> bool {
    use windows_sys::Win32::UI::Shell::{
        QUERY_USER_NOTIFICATION_STATE, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
    };

    let mut state: QUERY_USER_NOTIFICATION_STATE = 0;
    unsafe {
        let hr = SHQueryUserNotificationState(&mut state);
        if hr >= 0 {
            return (state & (QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_BUSY)) != 0;
        }
    }
    false
}

#[repr(C)]
struct OsVersionInfoW {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    csd: [u16; 128],
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
}

/// Gerçek Windows yapı numarası (uyumluluk katmanından etkilenmez).
pub fn os_build() -> u32 {
    static BUILD: LazyLock<u32> = LazyLock::new(|| {
        let mut info = OsVersionInfoW {
            size: size_of::<OsVersionInfoW>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            csd: [0; 128],
        };
        // SAFETY: Yapı boyutu doğru doldurulmuş.
        unsafe { RtlGetVersion(&mut info) };
        info.build
    });
    *BUILD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_wide_truncates_and_terminates() {
        let mut buf = [0xFFFFu16; 4];
        copy_wide(&mut buf, "abcdef");
        assert_eq!(buf, [b'a' as u16, b'b' as u16, b'c' as u16, 0]);

        let mut buf = [0xFFFFu16; 6];
        copy_wide(&mut buf, "ş");
        assert_eq!(buf, [0x015F, 0, 0, 0, 0, 0]);
    }
}
