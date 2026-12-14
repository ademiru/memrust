#![cfg_attr(not(test), windows_subsystem = "windows")]

//! memrust — Windows için ölçülü bellek temizleyici.
//!
//! Tek exe, birkaç kip:
//! - varsayılan / `--tray`: tepsi süreci (simge, otomatik temizlik, kısayol)
//! - `--window`: arayüz süreci; kapatılınca tüm belleğini iade eder
//! - `--clean[=standard|full|0xMASK]`: tek seferlik temizlik (memreduct'ın `-clean[:full]` biçimi de geçerli)
//! - `memrust-setup.exe` adıyla ya da `--install`: kurulum; `--uninstall`: kaldırma

mod apps;
mod autoclean;
mod config;
mod daemon;
mod format;
mod history;
mod i18n;
mod install;
mod ipc;
mod launch;
mod memory;
mod sys;
mod ui;
mod update;

use std::process::ExitCode;
use std::time::Duration;

use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

use crate::history::Entry;
use crate::memory::{CleanError, Mask, Source};

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Daemon(daemon::Start),
    Window,
    Clean(Mask),
    Help,
    Update,
    Install,
    Uninstall { confirmed: bool },
}

const USAGE: &str = "memrust — memory cleaner for Windows

Usage:
  memrust.exe                 Start the tray icon and open the window
  memrust.exe --tray          Tray icon only (for sign-in)
  memrust.exe --clean         Clean the standard regions and exit
  memrust.exe --clean=full    Clean every region (standby list included)
  memrust.exe --clean=0x3F    Clean by hexadecimal region mask
  memrust.exe --update        Install the latest release now
  memrust.exe --install       Install for this user (same as running memrust-setup.exe)
  memrust.exe --uninstall     Remove memrust, its settings and history

Exit codes: 0 success, 2 not elevated, 3 another cleanup running, 4 no regions, 64 bad argument";

fn parse(args: impl IntoIterator<Item = String>, launched_as_setup: bool) -> Result<Mode, String> {
    let mut start = daemon::Start { show_window: true, ..Default::default() };
    let (mut window, mut clean, mut help, mut update) = (false, None, false, false);
    let (mut install, mut uninstall, mut confirmed, mut any) = (false, false, false, false);
    for arg in args {
        any = true;
        let lower = arg.to_ascii_lowercase();
        let clean_value = lower
            .strip_prefix("--clean")
            .or_else(|| lower.strip_prefix("-clean"))
            .or_else(|| lower.strip_prefix("/clean"));
        match (lower.as_str(), clean_value) {
            (_, Some(rest)) => {
                let value = rest.strip_prefix(['=', ':']).unwrap_or(rest);
                if !rest.is_empty() && !rest.starts_with(['=', ':']) {
                    return Err(format!("Unknown argument: {arg}"));
                }
                clean = Some(Mask::parse(value).ok_or_else(|| format!("Invalid region mask: {value}"))?);
            }
            ("--tray" | "-minimized" | "/minimized", _) => start.show_window = false,
            ("--replace", _) => start.replace = true,
            ("--updated", _) => start.updated = true,
            ("--enable-startup", _) => start.enable_startup = true,
            ("--window", _) => window = true,
            ("--update", _) => update = true,
            ("--install", _) => install = true,
            ("--uninstall", _) => uninstall = true,
            ("--confirmed", _) => confirmed = true,
            ("--help" | "-h" | "/?" | "-help", _) => help = true,
            _ => return Err(format!("Unknown argument: {arg}")),
        }
    }
    Ok(match (help, clean, window) {
        (true, _, _) => Mode::Help,
        _ if uninstall => Mode::Uninstall { confirmed },
        _ if install || (launched_as_setup && !any) => Mode::Install,
        _ if update => Mode::Update,
        (_, Some(mask), _) => Mode::Clean(mask),
        (_, None, true) => Mode::Window,
        _ => Mode::Daemon(start),
    })
}

fn main() -> ExitCode {
    // Komut satırı çıktısı ve bildirimler ayarlardaki dili izler.
    config::Config::load_applying_language();
    let mode = match parse(std::env::args().skip(1), install::launched_as_setup()) {
        Ok(mode) => mode,
        Err(message) => {
            attach_console();
            eprintln!("\n{message}\n\n{USAGE}");
            return ExitCode::from(64);
        }
    };
    match mode {
        Mode::Update => ExitCode::from(update_once()),
        Mode::Install => match ui::run_installer() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Mode::Uninstall { confirmed } => ExitCode::from(uninstall_once(confirmed)),
        Mode::Help => {
            attach_console();
            println!("\n{USAGE}");
            ExitCode::SUCCESS
        }
        Mode::Clean(mask) => ExitCode::from(clean_once(mask)),
        Mode::Window => match ui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Mode::Daemon(start) => {
            start_daemon(start);
            ExitCode::SUCCESS
        }
    }
}

/// GUI alt sistemindeki exe'nin komut satırından çağrıldığında çıktı verebilmesi için.
fn attach_console() {
    // SAFETY: Ebeveyn konsolu yoksa çağrı yalnız başarısız olur.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn start_daemon(start: daemon::Start) {
    let show_window = start.show_window;
    if !start.replace {
        if ipc::daemon_window().is_some() {
            if show_window {
                show_existing();
            }
            return;
        }
        if !sys::is_elevated() {
            // Önce zamanlanmış görev: UAC sormadan yükseltilmiş başlatır.
            if launch::task_exists() && launch::run_task() && wait_for_daemon() {
                if show_window {
                    show_existing();
                }
                return;
            }
            let args = if show_window { "--replace" } else { "--replace --tray" };
            if launch::relaunch_elevated(args, false).is_some() {
                return;
            }
            // UAC reddedildi: izleme kipinde devam (temizlik kapalı, menüde yükseltme seçeneği var).
        }
    }
    if !daemon::run(start) && show_window {
        show_existing();
    }
}

fn show_existing() {
    // SAFETY: Ön plana geçme hakkını tepsi sürecine devreder.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    ipc::post(ipc::MSG_SHOW);
}

/// "Uygulamalar ve özellikler"den çağrılır: onay ister, her şeyi kaldırır.
fn uninstall_once(confirmed: bool) -> u8 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO, MessageBoxW};
    if !confirmed {
        let text = sys::wide(i18n::t(
            "Remove memrust, its settings and its cleanup history?",
            "memrust, ayarları ve temizlik geçmişi kaldırılsın mı?",
        ));
        let title = sys::wide("memrust");
        // SAFETY: Sahipsiz ileti kutusu; dizeler NUL ile bitiyor.
        let answer =
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION) };
        if answer != IDYES {
            return 1;
        }
    }
    if install::uninstall() { 0 } else { 1 }
}

fn wait_for_daemon() -> bool {
    for _ in 0..50 {
        if ipc::daemon_window().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Tepsi sürecini beklemeden en son sürümü kurar (betikler ve elle güncelleme için).
fn update_once() -> u8 {
    attach_console();
    let current = update::current_build();
    match update::latest() {
        Ok(Some(release)) if release.build > current => match update::install(&release) {
            Ok(()) => {
                println!("\nInstalled build {} (was {current}). Restart memrust to use it.", release.build);
                0
            }
            Err(error) => {
                eprintln!("\nUpdate failed: {error}");
                1
            }
        },
        Ok(Some(release)) => {
            println!("\nUp to date (build {current}, latest {}).", release.build);
            0
        }
        Ok(None) => {
            println!("\nNo release published yet.");
            0
        }
        Err(error) => {
            eprintln!("\nCould not check for updates: {error}");
            1
        }
    }
}

fn clean_once(mask: Mask) -> u8 {
    attach_console();
    if !sys::is_elevated() {
        let Some(code) = launch::relaunch_elevated(&format!("--clean=0x{:x}", mask.0), true) else {
            eprintln!("\nAdministrator approval was not given.");
            return 2;
        };
        // Yükseltilmiş süreç sonucu geçmişe yazdı; buradan okuyup bu konsola basıyoruz.
        if code == 0
            && let Some(entry) = history::load().first()
        {
            println!("\n{}\n{}", entry.title(), entry.detail());
        }
        return u8::try_from(code).unwrap_or(1);
    }
    match memory::clean(mask, Source::Cli) {
        Ok(report) => {
            let entry = Entry::from(&report);
            // Tepsi süreci kaydın bir dakika sonrasını ölçsün: yazılan kaydın zamanı mesajla gider.
            let written = if history::append(&entry).is_ok() { entry.unix_time as usize } else { 0 };
            ipc::post_with(ipc::MSG_CLEANED, written);
            println!("\n{}\n{}", entry.title(), entry.detail());
            for step in &report.steps {
                let status = step.error.as_deref().unwrap_or("ok");
                println!(
                    "  {:<28} {:>9}  {:>7}  {status}",
                    step.region.name(),
                    signed_bytes(step.gained),
                    format::duration_ms(step.millis)
                );
            }
            0
        }
        Err(error) => {
            eprintln!("\n{error}");
            match error {
                CleanError::NotElevated => 2,
                CleanError::Busy => 3,
                CleanError::Empty => 4,
            }
        }
    }
}

fn signed_bytes(value: i64) -> String {
    let sign = if value < 0 { "−" } else { "+" };
    format!("{sign}{}", format::bytes(value.unsigned_abs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Mode, String> {
        parse(args.iter().map(|s| s.to_string()), false)
    }

    #[test]
    fn default_is_daemon_with_window() {
        assert_eq!(p(&[]), Ok(Mode::Daemon(daemon::Start { show_window: true, ..Default::default() })));
        assert_eq!(
            p(&["--tray", "--replace", "--updated", "--enable-startup"]),
            Ok(Mode::Daemon(daemon::Start { show_window: false, replace: true, updated: true, enable_startup: true }))
        );
    }

    #[test]
    fn setup_name_installs_only_without_arguments() {
        let setup = |args: &[&str]| parse(args.iter().map(|s| s.to_string()), true);
        assert_eq!(setup(&[]), Ok(Mode::Install));
        assert_eq!(setup(&["--clean"]), Ok(Mode::Clean(Mask::STANDARD)));
        assert_eq!(p(&["--install"]), Ok(Mode::Install));
        assert_eq!(p(&["--uninstall", "--confirmed"]), Ok(Mode::Uninstall { confirmed: true }));
    }

    #[test]
    fn clean_accepts_modern_and_memreduct_forms() {
        assert_eq!(p(&["--clean"]), Ok(Mode::Clean(Mask::STANDARD)));
        assert_eq!(p(&["--clean=full"]), Ok(Mode::Clean(Mask::ALL)));
        assert_eq!(p(&["-clean:full"]), Ok(Mode::Clean(Mask::ALL)));
        assert_eq!(p(&["/CLEAN"]), Ok(Mode::Clean(Mask::STANDARD)));
        assert_eq!(p(&["--clean=0x08"]), Ok(Mode::Clean(Mask(0x08))));
    }

    #[test]
    fn rejects_unknown_and_malformed() {
        assert!(p(&["--cleanup"]).is_err());
        assert!(p(&["--clean=hepsi"]).is_err());
        assert!(p(&["--bogus"]).is_err());
    }

    #[test]
    fn help_wins_over_other_modes() {
        assert_eq!(p(&["--clean", "--help"]), Ok(Mode::Help));
    }
}
