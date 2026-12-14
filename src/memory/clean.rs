//! Temizleme işlemi: bölgeleri sırayla boşaltır, her adımın kazancını ve süresini ölçer.

use std::time::Instant;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose,
    FlushFileBuffers, GetDriveTypeW, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, ReleaseMutex, WaitForSingleObject,
};

use super::ntapi::{self, MemoryCombineInformationEx, SystemFileCacheInformation};
use super::{Mask, Region, Snapshot};
use crate::config::Config;
use crate::i18n::t;
use crate::sys;

const DRIVE_FIXED: u32 = 3;
const STATUS_PRIVILEGE_NOT_HELD: i32 = 0xC000_0061_u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Manual,
    Auto,
    Hotkey,
    Cli,
}

impl Source {
    pub const fn code(self) -> &'static str {
        match self {
            Source::Manual => "manual",
            Source::Auto => "auto",
            Source::Hotkey => "hotkey",
            Source::Cli => "cli",
        }
    }

    pub fn from_code(code: &str) -> Option<Source> {
        [Source::Manual, Source::Auto, Source::Hotkey, Source::Cli].into_iter().find(|s| s.code() == code)
    }

    pub fn label(self) -> &'static str {
        match self {
            Source::Manual => t("Manual", "Elle"),
            Source::Auto => t("Automatic", "Otomatik"),
            Source::Hotkey => t("Hotkey", "Kısayol"),
            Source::Cli => t("Command line", "Komut satırı"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Step {
    pub region: Region,
    pub error: Option<String>,
    /// Bu adımda kullanılabilir bellekteki değişim (bayt; ölçüm gürültüsüyle eksi olabilir).
    pub gained: i64,
    pub millis: u32,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub source: Source,
    pub mask: Mask,
    pub unix_time: u64,
    pub before: Snapshot,
    pub after: Snapshot,
    pub steps: Vec<Step>,
    pub millis: u32,
}

impl Report {
    /// Kullanımdan çıkan bellek: kullanılabilir bellekteki artış.
    pub fn released(&self) -> u64 {
        self.after.available.saturating_sub(self.before.available)
    }

    /// Önbellekten de atılan dahil, tamamen boş hale gelen bellekteki artış.
    pub fn free_gain(&self) -> Option<u64> {
        let (before, after) = (self.before.lists?, self.after.lists?);
        Some((after.free + after.zeroed).saturating_sub(before.free + before.zeroed))
    }

    pub fn failures(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.error.is_some())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CleanError {
    NotElevated,
    /// Başka bir temizlik sürüyor (aynı ya da başka bir süreçte).
    Busy,
    Empty,
}

impl std::fmt::Display for CleanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CleanError::NotElevated => {
                t("Cleaning needs administrator rights", "Temizlik için yönetici yetkisi gerekli")
            }
            CleanError::Busy => t("Another cleanup is running", "Başka bir temizlik sürüyor"),
            CleanError::Empty => t("No regions selected", "Temizlenecek bölge seçilmedi"),
        })
    }
}

/// Süreç başına bir kez: temizlik ve liste okuma ayrıcalıklarını açar.
pub fn prepare() -> bool {
    sys::is_elevated() && sys::enable_privileges(&["SeProfileSingleProcessPrivilege", "SeIncreaseQuotaPrivilege"])
}

/// Süreçler arası kilit: aynı anda tek temizlik.
struct CleanLock(HANDLE);

impl CleanLock {
    fn acquire() -> Option<Self> {
        let name = sys::wide("Local\\memrust.Clean");
        // SAFETY: Ad NUL ile bitiyor; varsayılan güvenlik.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: Geçerli mutex tutamacı; beklemeden dene.
        match unsafe { WaitForSingleObject(handle, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Some(Self(handle)),
            _ => {
                // SAFETY: Sahip olunmayan tutamaç kapatılıyor.
                unsafe { CloseHandle(handle) };
                None
            }
        }
    }
}

impl Drop for CleanLock {
    fn drop(&mut self) {
        // SAFETY: Mutex bu iş parçacığına ait.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

pub fn clean(mask: Mask, source: Source) -> Result<Report, CleanError> {
    if !sys::is_elevated() {
        return Err(CleanError::NotElevated);
    }
    let mask = Mask(mask.0 & Mask::ALL.0);
    if mask.is_empty() {
        return Err(CleanError::Empty);
    }
    let _lock = CleanLock::acquire().ok_or(CleanError::Busy)?;
    prepare();

    let config = Config::load();
    let started = Instant::now();
    let before = Snapshot::full();

    // Disk ve kayıt defteri aktarımı G/Ç bekler, belleği doğrudan boşaltmaz: bellek adımlarıyla
    // eşzamanlı koşar, toplam süre kısalır. Bellek adımları sıralı kalır, çünkü her biri
    // bir öncekinin bıraktığı sayfaları boşaltır ve kazancı tek tek ölçülür.
    let regions: Vec<Region> = mask.regions().filter(|r| r.supported()).collect();
    let mut steps = std::thread::scope(|scope| {
        let io = scope.spawn(|| {
            regions.iter().filter(|r| r.io_bound()).map(|&region| timed(region, &config, || 0)).collect::<Vec<_>>()
        });
        let mut available = before.available;
        let mut steps: Vec<Step> = regions
            .iter()
            .filter(|r| !r.io_bound())
            .map(|&region| {
                timed(region, &config, || {
                    let now = Snapshot::quick().available;
                    let gained = now as i64 - available as i64;
                    available = now;
                    gained
                })
            })
            .collect();
        steps.extend(io.join().unwrap_or_default());
        steps
    });
    steps.sort_by_key(|s| Region::ORDER.iter().position(|r| *r == s.region));

    Ok(Report {
        source,
        mask,
        unix_time: sys::unix_now(),
        before,
        after: Snapshot::full(),
        steps,
        millis: started.elapsed().as_millis() as u32,
    })
}

/// Adımı çalıştırır ve süresini ölçer; `gained` adım bittikten sonra hesaplanır.
fn timed(region: Region, config: &Config, gained: impl FnOnce() -> i64) -> Step {
    let t = Instant::now();
    let error = run(region, config).err();
    let millis = t.elapsed().as_millis() as u32;
    Step { region, error, gained: gained(), millis }
}

fn run(region: Region, config: &Config) -> Result<(), String> {
    let status = match region {
        Region::WorkingSets => empty_working_sets_excluding(config),
        Region::ModifiedList => list_command(ntapi::MEMORY_FLUSH_MODIFIED_LIST),
        Region::StandbyList => list_command(ntapi::MEMORY_PURGE_STANDBY_LIST),
        Region::StandbyLowPriority => list_command(ntapi::MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST),
        Region::SystemFileCache => {
            let mut info = SystemFileCacheInformation {
                minimum_working_set: usize::MAX,
                maximum_working_set: usize::MAX,
                ..Default::default()
            };
            ntapi::set(ntapi::SYSTEM_FILE_CACHE_INFORMATION_EX, &mut info)
        }
        Region::RegistryCache => ntapi::set_empty(ntapi::SYSTEM_REGISTRY_RECONCILIATION_INFORMATION),
        Region::CombinePages => {
            let mut info = MemoryCombineInformationEx { handle: std::ptr::null_mut(), pages_combined: 0, flags: 0 };
            ntapi::set(ntapi::SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION, &mut info)
        }
        Region::ModifiedFileCache => return flush_fixed_volumes(),
    };
    if ntapi::nt_success(status) { Ok(()) } else { Err(describe_status(status)) }
}

fn list_command(command: u32) -> ntapi::NtStatus {
    let mut command = command;
    ntapi::set(ntapi::SYSTEM_MEMORY_LIST_INFORMATION, &mut command)
}

/// Çalışan süreçlerin (PID, exe adı) listesi; alınamazsa `None`.
pub fn running_processes() -> Option<Vec<(u32, String)>> {
    // SAFETY: Yalnız süreç listesinin anlık görüntüsü alınıyor.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: Yapı yalnız sayı ve dizi içeriyor; sıfır geçerli bir değer.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut processes = Vec::new();
    // SAFETY: Geçerli snapshot, dwSize ayarlı.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        processes.push((entry.th32ProcessID, String::from_utf16_lossy(&entry.szExeFile[..len])));
        // SAFETY: Aynı snapshot ve yapı.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: Tutamaç bir kez kapatılıyor.
    unsafe { CloseHandle(snapshot) };
    Some(processes)
}

/// Süreç bazlı yol yalnız hariç tutulan bir süreç çalışıyorsa gerekir.
fn needs_per_process(config: &Config, processes: &[(u32, String)]) -> bool {
    processes.iter().any(|(_, name)| config.is_process_excluded(name))
}

/// Hariç tutulan süreçler dışındaki working set'leri boşaltır.
fn empty_working_sets_excluding(config: &Config) -> ntapi::NtStatus {
    let Some(processes) = running_processes() else {
        return -1; // STATUS_UNSUCCESSFUL
    };
    if !needs_per_process(config, &processes) {
        return list_command(ntapi::MEMORY_EMPTY_WORKING_SETS);
    }

    // Başka hesapların süreçlerini açabilmek için; verilmezse o süreçler atlanır.
    let _ = sys::enable_privileges(&["SeDebugPrivilege"]);
    let mut any_success = false;
    for (pid, name) in &processes {
        if *pid == 0 || *pid == 4 || config.is_process_excluded(name) {
            continue;
        }
        // SAFETY: Açılamayan süreç için null döner.
        let handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, 0, *pid) };
        if handle.is_null() {
            continue;
        }
        any_success |= empty_working_set(handle);
        // SAFETY: Tutamaç bize ait.
        unsafe { CloseHandle(handle) };
    }
    if any_success { 0 } else { -1 }
}

/// Sürecin working set'ini boşaltır. Tutamaç sorgu ve PROCESS_SET_QUOTA erişimi ister.
fn empty_working_set(process: HANDLE) -> bool {
    // SAFETY: Geçersiz tutamaçta çağrı yalnız 0 döndürür.
    unsafe { K32EmptyWorkingSet(process) != 0 }
}

fn describe_status(status: ntapi::NtStatus) -> String {
    match status {
        STATUS_PRIVILEGE_NOT_HELD => t("Privilege not held", "Ayrıcalık yok").to_owned(),
        STATUS_ACCESS_DENIED => t("Access denied", "Erişim reddedildi").to_owned(),
        _ => format!("NTSTATUS 0x{:08X}", status as u32),
    }
}

/// Sabit disk birimlerinin yazma önbelleğini diske aktarır. Çıkarılabilir sürücüleri uyandırmaz.
fn flush_fixed_volumes() -> Result<(), String> {
    let mut name = [0u16; 64];
    // SAFETY: Tampon uzunluğu doğru bildiriliyor.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return Err(t("Could not list volumes", "Birimler listelenemedi").to_owned());
    }
    let (mut flushed, mut failed) = (0u32, 0u32);
    loop {
        // Ad `\\?\Volume{...}\` biçiminde; GetDriveTypeW sondaki ters bölüyle ister.
        // SAFETY: `name` NUL ile biten geçerli dize.
        if unsafe { GetDriveTypeW(name.as_ptr()) } == DRIVE_FIXED {
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let mut device: Vec<u16> = name[..len.saturating_sub(1)].to_vec();
            device.push(0);
            // SAFETY: Aygıt yolu NUL ile bitiyor; tutamaç aşağıda kapatılıyor.
            let handle = unsafe {
                CreateFileW(
                    device.as_ptr(),
                    GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                failed += 1;
            } else {
                // SAFETY: Geçerli birim tutamacı.
                unsafe {
                    if FlushFileBuffers(handle) != 0 {
                        flushed += 1;
                    } else {
                        failed += 1;
                    }
                    CloseHandle(handle);
                }
            }
        }
        // SAFETY: Arama tutamacı geçerli, tampon uzunluğu doğru.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: FindFirstVolumeW tutamacı bir kez kapatılıyor.
    unsafe { FindVolumeClose(find) };
    if flushed == 0 && failed > 0 {
        Err(format!("{failed} {}", t("volume(s) not flushed", "birim aktarılamadı")))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_codes_round_trip() {
        for s in [Source::Manual, Source::Auto, Source::Hotkey, Source::Cli] {
            assert_eq!(Source::from_code(s.code()), Some(s));
        }
        assert_eq!(Source::from_code("x"), None);
    }

    #[test]
    fn released_never_underflows() {
        let mut report = Report {
            source: Source::Manual,
            mask: Mask::STANDARD,
            unix_time: 0,
            before: Snapshot { total: 100, available: 50, ..Default::default() },
            after: Snapshot { total: 100, available: 40, ..Default::default() },
            steps: Vec::new(),
            millis: 0,
        };
        assert_eq!(report.released(), 0);
        assert_eq!(report.free_gain(), None);
        report.after.available = 70;
        assert_eq!(report.released(), 20);
    }

    #[test]
    fn clean_without_elevation_is_refused() {
        if !sys::is_elevated() {
            assert_eq!(clean(Mask::STANDARD, Source::Cli).unwrap_err(), CleanError::NotElevated);
        }
    }

    #[test]
    fn per_process_path_only_when_excluded_is_running() {
        let running = [(10, "Game.exe".to_owned())];
        let mut config = Config::default();
        assert!(!needs_per_process(&config, &running));
        config.excluded_processes.push("other.exe".to_owned());
        assert!(!needs_per_process(&config, &running));
        config.excluded_processes.push("game.exe".to_owned());
        assert!(needs_per_process(&config, &running));
    }

    #[test]
    fn empties_own_working_set() {
        let own = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        // SAFETY: GetCurrentProcess returns a pseudo-handle for the current process.
        assert!(empty_working_set(own));
    }
}
