//! Süreç başlatma: yükseltilmiş yeniden başlatma, pencere süreci ve oturum açılış görevi.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, GetExitCodeProcess, INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
    SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, WM_CLOSE,
};
use windows_sys::core::BOOL;

use crate::sys::{self, wide};

const TASK_NAME: &str = "memrust";

/// Kendini UAC onayıyla yeniden başlatır. Kullanıcı reddederse `None`.
/// `wait` ise süreç bitene kadar bekleyip çıkış kodunu döner.
pub fn relaunch_elevated(args: &str, wait: bool) -> Option<u32> {
    run_elevated(&sys::exe_path(), args, wait)
}

/// Verilen exe'yi UAC onayıyla başlatır (ör. kurulumdan sonra kurulu kopya).
pub fn run_elevated(exe: &std::path::Path, args: &str, wait: bool) -> Option<u32> {
    let exe = wide(exe);
    let verb = wide("runas");
    let params = wide(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | if wait { SEE_MASK_NOCLOSEPROCESS } else { 0 },
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: params.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: Tüm dizeler çağrı süresince yaşıyor.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return None;
    }
    if !wait || info.hProcess.is_null() {
        return Some(0);
    }
    let mut code = 1u32;
    // SAFETY: SEE_MASK_NOCLOSEPROCESS ile dönen süreç tutamacı.
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Some(code)
}

/// Pencere süreci gibi bağımsız bir çocuk. Tutamaçlar miras bırakılmaz.
pub struct Child {
    process: HANDLE,
    pid: u32,
}

impl Child {
    pub fn spawn(args: &str) -> Option<Child> {
        let exe = sys::exe_path();
        let mut command_line = wide(format!("\"{}\" {args}", exe.display()));
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: Komut satırı yazılabilir tampon; bInheritHandles = 0.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut info,
            )
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: İş parçacığı tutamacına ihtiyaç yok.
        unsafe {
            CloseHandle(info.hThread);
            AllowSetForegroundWindow(info.dwProcessId);
        }
        Some(Child { process: info.hProcess, pid: info.dwProcessId })
    }

    pub fn alive(&self) -> bool {
        // SAFETY: Süreç tutamacı sahibinde.
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
    }

    /// Görünür penceresini öne getirir.
    pub fn focus(&self) {
        for hwnd in windows_of(self.pid) {
            // SAFETY: EnumWindows'tan gelen geçerli tutamaçlar.
            unsafe {
                if IsWindowVisible(hwnd) == 0 {
                    continue;
                }
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
            break;
        }
    }

    /// Önce pencerelerine kapan der, 2 sn içinde çıkmazsa sonlandırır.
    pub fn close(self) {
        for hwnd in windows_of(self.pid) {
            // SAFETY: Geçerli pencere tutamacı.
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
        // SAFETY: Süreç tutamacı sahibinde.
        unsafe {
            if WaitForSingleObject(self.process, 2000) != WAIT_OBJECT_0 {
                TerminateProcess(self.process, 0);
            }
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: Tutamaç bir kez kapatılır.
        unsafe { CloseHandle(self.process) };
    }
}

fn windows_of(pid: u32) -> Vec<windows_sys::Win32::Foundation::HWND> {
    struct Search {
        pid: u32,
        found: Vec<windows_sys::Win32::Foundation::HWND>,
    }
    unsafe extern "system" fn visit(hwnd: windows_sys::Win32::Foundation::HWND, lparam: isize) -> BOOL {
        // SAFETY: lparam aşağıdaki `Search`'e işaret ediyor ve EnumWindows süresince yaşıyor.
        let search = unsafe { &mut *(lparam as *mut Search) };
        let mut owner = 0u32;
        // SAFETY: Geçerli tutamaç, çıktı işaretçisi.
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if owner == search.pid {
            search.found.push(hwnd);
        }
        1
    }
    let mut search = Search { pid, found: Vec::new() };
    // SAFETY: Geri çağırma yalnız bu çağrı süresince `search`'e erişiyor.
    unsafe { EnumWindows(Some(visit), &mut search as *mut Search as isize) };
    search.found
}

fn schtasks(args: &[&str]) -> Option<std::process::Output> {
    Command::new("schtasks.exe").args(args).stdin(Stdio::null()).creation_flags(CREATE_NO_WINDOW).output().ok()
}

/// Oturum açılışında yükseltilmiş başlatan zamanlanmış görev var mı.
pub fn task_exists() -> bool {
    schtasks(&["/Query", "/TN", TASK_NAME]).is_some_and(|o| o.status.success())
}

/// Görevi (yeniden) kaydeder; yükseltilmiş süreç gerektirir. Var olanın üstüne yazar,
/// böylece exe taşındıysa yol da düzelir.
pub fn install_task() -> Result<(), String> {
    let xml = task_xml(&sys::exe_path().display().to_string(), &current_user());
    let path = std::env::temp_dir().join(format!("memrust-task-{}.xml", std::process::id()));
    // schtasks XML'i UTF-16 bekliyor.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let path_text = path.display().to_string();
    let result = schtasks(&["/Create", "/TN", TASK_NAME, "/XML", &path_text, "/F"]);
    let _ = std::fs::remove_file(&path);
    match result {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
        None => Err("schtasks could not be started".to_owned()),
    }
}

pub fn remove_task() -> Result<(), String> {
    match schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]) {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
        None => Err("schtasks could not be started".to_owned()),
    }
}

/// Görevi şimdi çalıştırır: UAC sormadan yükseltilmiş tepsi süreci başlatmanın yolu.
pub fn run_task() -> bool {
    schtasks(&["/Run", "/TN", TASK_NAME]).is_some_and(|o| o.status.success())
}

fn current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn task_xml(exe: &str, user: &str) -> String {
    let exe = xml_escape(exe);
    let user = xml_escape(user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts the memrust memory monitor with administrator rights at sign-in.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
      <Delay>PT3S</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>--tray</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_escapes_paths() {
        let xml = task_xml(r"C:\Users\a\Documents\Z&P\memrust.exe", r"PC\ş<x>");
        assert!(xml.contains(r#"<Command>"C:\Users\a\Documents\Z&amp;P\memrust.exe"</Command>"#));
        assert!(xml.contains("<UserId>PC\\ş&lt;x&gt;</UserId>"));
        assert!(!xml.contains("Z&P"));
    }
}
