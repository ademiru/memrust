//! Küçük Win32 yardımcıları: geniş dize, yetki, süreç bilgisi.

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::LazyLock;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    SECURITY_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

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
    uptime_ms() / 1000
}

/// Açılıştan beri geçen milisaniye; süreçler arasında ortak saat.
pub fn uptime_ms() -> u64 {
    // SAFETY: Yan etkisiz sayaç okuması.
    unsafe { GetTickCount64() }
}

/// Unix zamanı (saniye).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// SDDL kullanarak güvenlik özniteliklerini oluşturur.
/// D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;IU) - SYSTEM ve yöneticiler tam erişim, interaktif kullanıcı yalnız okuma.
pub fn samples_sa() -> Option<SecurityAttributes> {
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: SDDL stringi geçerli formatta, LocalFree sonrası serbest bırakılır.
    let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;IU)");
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) != 0
    };
    if !ok {
        return None;
    }
    Some(SecurityAttributes {
        _buffer: sd,
        sa: SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        },
    })
}

pub struct SecurityAttributes {
    _buffer: *mut c_void,
    pub sa: SECURITY_ATTRIBUTES,
}

impl Drop for SecurityAttributes {
    fn drop(&mut self) {
        // SAFETY: SecurityDescriptor ConvertStringSecurityDescriptorToSecurityDescriptorW ile oluşturulmuştur.
        unsafe {
            LocalFree(self._buffer);
        }
    }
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
