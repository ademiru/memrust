//! Çalışan uygulamalar: hariç tutma listesine seçmek için, aynı exe'nin süreçleri tek satırda
//! ve kullandıkları belleğe göre sıralı.

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use crate::memory;
use crate::sys;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// Exe adı, ilk görüldüğü yazımla (ör. `chrome.exe`).
    pub name: String,
    /// Tüm süreçlerinin çalışma kümesi toplamı; açılamayan süreçler sayılmaz.
    pub working_set: u64,
    pub processes: u32,
}

/// En çok bellek kullanan başta. memrust'ın kendisi ve exe olmayan sistem girdileri
/// (System, Registry, Memory Compression) listelenmez.
pub fn running() -> Vec<App> {
    let Some(processes) = memory::running_processes() else { return Vec::new() };
    let exe = sys::exe_path();
    let own = exe.file_name().and_then(|n| n.to_str()).unwrap_or("memrust.exe");
    group(processes.into_iter().filter(|(pid, _)| *pid > 4).map(|(pid, name)| (name, working_set(pid))), own)
}

fn group(processes: impl IntoIterator<Item = (String, u64)>, own: &str) -> Vec<App> {
    let mut apps: Vec<App> = Vec::new();
    for (name, bytes) in processes {
        let is_exe = name.len() > 4 && name.get(name.len() - 4..).is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"));
        if !is_exe || name.eq_ignore_ascii_case(own) {
            continue;
        }
        match apps.iter_mut().find(|app| app.name.eq_ignore_ascii_case(&name)) {
            Some(app) => {
                app.working_set += bytes;
                app.processes += 1;
            }
            None => apps.push(App { name, working_set: bytes, processes: 1 }),
        }
    }
    apps.sort_by(|a, b| {
        b.working_set.cmp(&a.working_set).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    apps
}

/// Sürecin çalışma kümesi; korumalı ya da başka oturumdaki süreçlerde 0.
fn working_set(pid: u32) -> u64 {
    // SAFETY: Açılamayan süreç için null döner; tutamaç aşağıda kapatılıyor.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return 0;
    }
    let mut counters =
        PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: Geçerli tutamaç, yapı boyutu `cb` ile bildiriliyor.
    let ok = unsafe { K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) } != 0;
    // SAFETY: Tutamaç bize ait, bir kez kapatılıyor.
    unsafe { CloseHandle(handle) };
    if ok { counters.WorkingSetSize as u64 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_by_exe_name_and_sorts_by_memory() {
        let processes = [
            ("chrome.exe", 100),
            ("System", 999),
            ("Chrome.exe", 50),
            ("Registry", 1),
            ("memrust.exe", 500),
            ("Code.exe", 150),
            ("audiodg.exe", 0),
            ("zed.exe", 150),
        ];
        let apps = group(processes.map(|(n, b)| (n.to_owned(), b)), "memrust.exe");
        let summary: Vec<(&str, u64, u32)> =
            apps.iter().map(|a| (a.name.as_str(), a.working_set, a.processes)).collect();
        assert_eq!(summary, [("chrome.exe", 150, 2), ("Code.exe", 150, 1), ("zed.exe", 150, 1), ("audiodg.exe", 0, 1)]);
    }

    #[test]
    fn measures_own_process() {
        assert!(working_set(std::process::id()) > 0);
        assert!(running().iter().all(|app| app.name.to_lowercase().ends_with(".exe")));
    }
}
