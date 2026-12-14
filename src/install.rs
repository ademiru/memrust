//! Kurulum ve kaldırma. Ayrı bir kurulum aracı yok: aynı exe `memrust-setup.exe` adıyla
//! (ya da `--install`) çalışınca kendini kullanıcı klasörüne kopyalar.
//!
//! - Konum: `%LOCALAPPDATA%\Programs\memrust\memrust.exe` (yönetici gerekmez, güncelleyici yazabilir)
//! - Başlat menüsü ve isteğe bağlı masaüstü kısayolu
//! - "Uygulamalar ve özellikler" kaydı (HKCU); kaldırma iz bırakmaz: görev, kısayollar,
//!   kayıt, ayarlar ve geçmiş silinir.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteTreeW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::config;
use crate::i18n::t;
use crate::ipc;
use crate::launch;
use crate::sys::{self, wide};
use crate::update;

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\memrust";

pub fn install_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Programs")
        .join("memrust")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("memrust.exe")
}

/// Bu exe kurulum aracı olarak mı çağrıldı (dosya adında "setup").
pub fn launched_as_setup() -> bool {
    sys::exe_path().file_stem().is_some_and(|s| s.to_string_lossy().to_ascii_lowercase().contains("setup"))
}

/// Çalışan exe kurulu kopya mı.
pub fn is_installed_copy() -> bool {
    same_file(&sys::exe_path(), &installed_exe())
}

fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().to_lowercase();
    norm(a) == norm(b)
}

#[derive(Clone, Copy)]
pub struct Options {
    pub start_at_sign_in: bool,
    pub desktop_shortcut: bool,
}

/// Dosyaları kopyalar, kısayolları ve kaldırma kaydını oluşturur. Çalışan eski sürüm kapatılır.
pub fn install(options: Options) -> Result<PathBuf, String> {
    stop_running();
    let dir = install_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("{}: {e}", t("Could not create the folder", "Klasör oluşturulamadı")))?;
    let target = installed_exe();
    let source = sys::exe_path();
    if !same_file(&source, &target) {
        let bytes = std::fs::read(&source).map_err(|e| e.to_string())?;
        // Kurulu exe hâlâ kilitliyse (pencere kapanıyor) güncelleyicinin yöntemiyle yerine koy.
        if std::fs::write(&target, &bytes).is_err() {
            update::replace_exe(&target, &bytes)?;
        }
    }
    shortcuts(&target, true, options.desktop_shortcut)?;
    register_uninstall(&target)?;
    Ok(target)
}

/// Kurulu uygulamayı başlatır. Oturum açılışı seçildiyse yükseltilmiş süreç görevi kaydeder.
pub fn launch_installed(options: Options) -> bool {
    let args = if options.start_at_sign_in { "--replace --enable-startup" } else { "--replace" };
    launch::run_elevated(&installed_exe(), args, false).is_some()
}

/// Kaldırma kaydındaki sürümü tazeler (otomatik güncellemeden sonra "Uygulamalar"da doğru görünsün).
pub fn refresh_registration() {
    if is_installed_copy() {
        let _ = register_uninstall(&installed_exe());
    }
}

fn version_label() -> String {
    match update::current_build() {
        0 => env!("CARGO_PKG_VERSION").to_owned(),
        build => format!("{} (build {build})", env!("CARGO_PKG_VERSION")),
    }
}

fn register_uninstall(exe: &Path) -> Result<(), String> {
    let key = RegKey::create(UNINSTALL_KEY)?;
    let exe_text = exe.display().to_string();
    key.set_str("DisplayName", "memrust")?;
    key.set_str("DisplayVersion", &version_label())?;
    key.set_str("Publisher", "ademiru")?;
    key.set_str("DisplayIcon", &exe_text)?;
    key.set_str("InstallLocation", &install_dir().display().to_string())?;
    key.set_str("UninstallString", &format!("\"{exe_text}\" --uninstall"))?;
    key.set_str("URLInfoAbout", "https://github.com/ademiru/memrust")?;
    key.set_dword("NoModify", 1)?;
    key.set_dword("NoRepair", 1)?;
    let size_kb = std::fs::metadata(exe).map(|m| m.len() / 1024).unwrap_or(0) as u32;
    key.set_dword("EstimatedSize", size_kb)
}

/// Tepsi sürecine çıkmasını söyler ve kapanmasını bekler (en çok 5 sn).
fn stop_running() {
    if ipc::post(ipc::MSG_QUIT) {
        for _ in 0..50 {
            if ipc::daemon_window().is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Pencere süreci ve dosya kilitleri bırakılsın.
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Kısayolları PowerShell'in WScript.Shell'iyle oluşturur/siler. Masaüstü yolu OneDrive
/// yönlendirmesini de izlesin diye `GetFolderPath` kullanılır.
fn shortcuts(target: &Path, start_menu: bool, desktop: bool) -> Result<(), String> {
    let target = ps_quote(&target.display().to_string());
    let mut script = String::from(
        "$ErrorActionPreference='Stop';$w=New-Object -ComObject WScript.Shell;\
         $sm=Join-Path ([Environment]::GetFolderPath('Programs')) 'memrust.lnk';\
         $dt=Join-Path ([Environment]::GetFolderPath('Desktop')) 'memrust.lnk';",
    );
    let make = |var: &str| {
        format!(
            "$s=$w.CreateShortcut({var});$s.TargetPath='{target}';$s.WorkingDirectory=Split-Path '{target}';\
             $s.IconLocation='{target},0';$s.Description='memrust';$s.Save();"
        )
    };
    if start_menu {
        script.push_str(&make("$sm"));
    }
    if desktop {
        script.push_str(&make("$dt"));
    } else {
        script.push_str("Remove-Item -LiteralPath $dt -ErrorAction SilentlyContinue;");
    }
    powershell(&script)
}

/// Tek tırnaklı PowerShell dizesi için kaçış: eğik tırnaklar da dizeyi kapatır.
fn ps_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
    }
    out
}

fn remove_shortcuts() {
    let _ = powershell(
        "foreach($f in 'Programs','Desktop'){Remove-Item -LiteralPath \
         (Join-Path ([Environment]::GetFolderPath($f)) 'memrust.lnk') -ErrorAction SilentlyContinue}",
    );
}

fn powershell(script: &str) -> Result<(), String> {
    // -EncodedCommand: yol ve tırnaklar kabuk tarafından bozulmasın (UTF-16LE + base64).
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &base64(&utf16)])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("PowerShell").to_owned())
    }
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Her şeyi kaldırır. Oturum açılış görevi yönetici ister; gerekiyorsa kendini yükseltir.
/// Dönüş: kaldırma tamamlandıysa `true`.
pub fn uninstall() -> bool {
    if launch::task_exists() && !sys::is_elevated() {
        return launch::relaunch_elevated("--uninstall --confirmed", true) == Some(0);
    }
    stop_running();
    let _ = launch::remove_task();
    remove_shortcuts();
    // SAFETY: Ad NUL ile bitiyor; anahtar yoksa çağrı yalnız başarısız olur.
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(UNINSTALL_KEY).as_ptr()) };
    let data = config::data_dir();
    if !same_file(&data, &install_dir()) {
        remove_data(&data, &config::appdata_dir());
    }
    delete_install_dir_after_exit();
    true
}

/// memrust'ın ayar klasörüne yazdığı dosyalar.
const DATA_FILES: [&str; 5] = ["config.toml", "config.toml.bak", "config.toml.tmp", "history.tsv", "history.tsv.tmp"];

/// Verileri siler. Klasörün tamamı yalnız memrust'a aitse (`owned`) kaldırılır; taşınabilir
/// kipte klasör kullanıcınındır (Masaüstü, İndirilenler...) ve yalnız kendi dosyalarımız silinir.
fn remove_data(data: &Path, owned: &Path) {
    if same_file(data, owned) {
        let _ = std::fs::remove_dir_all(data);
        return;
    }
    for name in DATA_FILES {
        let _ = std::fs::remove_file(data.join(name));
    }
}

/// Çalışan exe kendi klasörünü silemez: kısa bir gecikmeyle silen gizli bir komut bırakır.
fn delete_install_dir_after_exit() {
    let dir = install_dir();
    if !dir.exists() {
        return;
    }
    let command = format!("ping 127.0.0.1 -n 3 > nul & rmdir /s /q \"{}\"", dir.display());
    let _ = Command::new("cmd.exe")
        .raw_arg(format!("/d /c \"{command}\""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

struct RegKey(HKEY);

impl RegKey {
    fn create(path: &str) -> Result<RegKey, String> {
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: Yol NUL ile bitiyor; anahtar Drop'ta kapatılıyor.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if status == 0 { Ok(RegKey(key)) } else { Err(format!("Registry error {status}")) }
    }

    fn set_str(&self, name: &str, value: &str) -> Result<(), String> {
        let data = wide(value);
        // SAFETY: Veri NUL dahil bayt uzunluğuyla veriliyor.
        let status = unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32)
        };
        if status == 0 { Ok(()) } else { Err(format!("Registry error {status}")) }
    }

    fn set_dword(&self, name: &str, value: u32) -> Result<(), String> {
        // SAFETY: DWORD değeri ve boyutu.
        let status =
            unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_DWORD, (&value as *const u32).cast(), 4) };
        if status == 0 { Ok(()) } else { Err(format!("Registry error {status}")) }
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: Anahtar bir kez kapatılıyor.
        unsafe { RegCloseKey(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_quotes_are_doubled() {
        assert_eq!(ps_quote("a'b"), "a''b");
        assert_eq!(ps_quote("O\u{2019}Brien"), "O\u{2019}\u{2019}Brien");
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, expected) in
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("foobar", "Zm9vYmFy")]
        {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn install_dir_is_per_user_programs() {
        let dir = install_dir();
        assert!(dir.ends_with(Path::new("Programs").join("memrust")));
        assert!(installed_exe().ends_with("memrust.exe"));
    }

    #[test]
    fn paths_compare_case_insensitively() {
        assert!(same_file(Path::new(r"C:\A\memrust.exe"), Path::new(r"c:\a\MEMRUST.EXE")));
        assert!(!same_file(Path::new(r"C:\A\memrust.exe"), Path::new(r"C:\B\memrust.exe")));
    }

    #[test]
    fn portable_uninstall_keeps_other_files() {
        let dir = std::env::temp_dir().join(format!("memrust-uninstall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["config.toml", "history.tsv", "important.txt"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        remove_data(&dir, &dir.join("not-this-one"));
        assert!(dir.join("important.txt").exists());
        assert!(!dir.join("config.toml").exists());
        assert!(!dir.join("history.tsv").exists());
        remove_data(&dir, &dir);
        assert!(!dir.exists());
    }
}
