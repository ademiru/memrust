//! Kalıcı ayarlar (`config.toml`).
//!
//! Konum: exe'nin yanında `config.toml` varsa taşınabilir kip, yoksa `%APPDATA%\memrust`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::i18n::{self, Language};
use crate::memory::Mask;
use crate::sys;

pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;
const VK_F1: u32 = 0x70;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Kullanıcının seçtiği bölgeler (varsayılan: takılma yaratmayanlar).
    #[default]
    Standard,
    /// Her bölge; bekleme ve değiştirilmiş listeler dahil.
    Deep,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub profile: Profile,
    /// Standart profilin bölge maskesi (memreduct `ReductMask2` ile aynı bitler).
    pub regions: u32,
    pub notify: bool,
    /// Pencere her zaman üstte.
    pub always_on_top: bool,
    /// Yeni sürümü GitHub'dan arka planda kur.
    pub auto_update: bool,
    pub language: Language,
    pub auto: Auto,
    pub hotkey: Hotkey,
    pub tray: Tray,
    /// Temizlik yaparken hariç tutulacak `.exe` isimleri, küçük harf duyarsız.
    pub excluded_processes: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Auto {
    /// Ana anahtar; kapalıyken iki kural da çalışmaz ama değerleri korunur.
    pub enabled: bool,
    pub threshold_enabled: bool,
    pub threshold: u8,
    pub interval_enabled: bool,
    pub interval_minutes: u32,
    /// Otomatik temizlikte bekleme/değiştirilmiş listeleri de boşalt.
    pub include_disruptive: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Hotkey {
    pub enabled: bool,
    /// `RegisterHotKey` değiştiricileri (MOD_*).
    pub modifiers: u32,
    /// Sanal tuş kodu.
    pub key: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Tray {
    pub warning: u8,
    pub danger: u8,
    pub middle_click: ClickAction,
}

/// Tepsi simgesine orta tıklama.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClickAction {
    #[default]
    Clean,
    Window,
    Nothing,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            profile: Profile::Standard,
            regions: Mask::STANDARD.0,
            notify: true,
            always_on_top: false,
            auto_update: true,
            language: Language::En,
            auto: Auto::default(),
            hotkey: Hotkey::default(),
            tray: Tray::default(),
            excluded_processes: Vec::new(),
        }
    }
}

impl Default for Auto {
    fn default() -> Self {
        // Eşik açık, aralık kapalı: dolu bellekte kurtarır, boşuna önbellek atmaz.
        Auto {
            enabled: true,
            threshold_enabled: true,
            threshold: 90,
            interval_enabled: false,
            interval_minutes: 30,
            include_disruptive: false,
        }
    }
}

impl Default for Hotkey {
    fn default() -> Self {
        Hotkey { enabled: true, modifiers: MOD_CONTROL | MOD_SHIFT, key: VK_F1 }
    }
}

impl Default for Tray {
    fn default() -> Self {
        Tray { warning: 75, danger: 90, middle_click: ClickAction::Clean }
    }
}

impl Config {
    pub fn path() -> &'static Path {
        static PATH: LazyLock<PathBuf> = LazyLock::new(|| data_dir().join("config.toml"));
        &PATH
    }

    /// Yükler ve süreç dilini ayara göre seçer.
    pub fn load_applying_language() -> Config {
        let config = Config::load();
        i18n::set(config.language);
        config
    }

    /// Okunamayan ya da bozuk dosyada varsayılanlara döner; bozuk dosya `.bak` olarak saklanır.
    pub fn load() -> Config {
        let path = Config::path();
        let Ok(text) = std::fs::read_to_string(path) else { return Config::default() };
        match toml::from_str::<Config>(&text) {
            Ok(config) => config.normalized(),
            Err(_) => {
                let _ = std::fs::rename(path, path.with_extension("toml.bak"));
                Config::default()
            }
        }
    }

    /// Verilen yoldaki dosyayı okur; başarısız olursa `None` döner, dosyayı yeniden adlandırmaz.
    /// Sonuç `normalized()` ile döner.
    pub fn load_if_valid(path: &Path) -> Option<Config> {
        let Ok(text) = std::fs::read_to_string(path) else { return None };
        toml::from_str::<Config>(&text).ok().map(|c| c.normalized())
    }

    /// Geçici dosyaya yazıp yerine taşır: yarım yazılmış ayar dosyası oluşmaz.
    pub fn save(&self) -> std::io::Result<()> {
        let path = Config::path();
        let text = toml::to_string_pretty(&self.clone().normalized()).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }

    pub fn normalized(mut self) -> Config {
        self.regions &= Mask::ALL.0;
        self.auto.threshold = self.auto.threshold.clamp(50, 98);
        self.auto.interval_minutes = self.auto.interval_minutes.clamp(5, 240);
        self.tray.danger = self.tray.danger.clamp(55, 99);
        self.tray.warning = self.tray.warning.clamp(50, self.tray.danger - 1);
        self.hotkey.modifiers &= MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;
        if self.hotkey.modifiers == 0 || hotkey_key_label(self.hotkey.key).is_none() {
            self.hotkey = Hotkey { enabled: self.hotkey.enabled, ..Hotkey::default() };
        }
        self
    }

    pub fn standard_mask(&self) -> Mask {
        Mask(self.regions)
    }

    /// Elle temizlikte kullanılan maske.
    pub fn manual_mask(&self) -> Mask {
        match self.profile {
            Profile::Standard => self.standard_mask(),
            Profile::Deep => Mask::ALL,
        }
    }

    /// Otomatik temizlik: standart bölgeler; izin yoksa takılma yaratanlar çıkarılır.
    /// Bir sürecin adının hariç tutulup tutulmadığını kontrol eder (büyük/küçük harf duyarsız).
    pub fn is_process_excluded(&self, process_name: &str) -> bool {
        let name_lower = process_name.to_lowercase();
        self.excluded_processes.iter().any(|p| p.to_lowercase() == name_lower)
    }

    pub fn auto_mask(&self) -> Mask {
        let mask = self.standard_mask();
        if self.auto.include_disruptive { mask } else { mask.without(Mask::DISRUPTIVE) }
    }
}

impl Hotkey {
    /// "Ctrl + Shift + F1" biçimi.
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        for (bit, name) in [(MOD_CONTROL, "Ctrl"), (MOD_ALT, "Alt"), (MOD_SHIFT, "Shift"), (MOD_WIN, "Win")] {
            if self.modifiers & bit != 0 {
                parts.push(name.to_owned());
            }
        }
        parts.push(hotkey_key_label(self.key).unwrap_or_else(|| "?".to_owned()));
        parts.join(" + ")
    }
}

/// Kısayolda izin verilen tuşlar: A–Z, 0–9, F1–F24.
pub fn hotkey_key_label(vk: u32) -> Option<String> {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).map(String::from),
        0x70..=0x87 => Some(format!("F{}", vk - 0x6F)),
        _ => None,
    }
}

/// Yalnız memrust'a ait ayar klasörü (taşınabilir kip dışında kullanılan).
pub fn appdata_dir() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("memrust")
}

/// Uygulama verisinin klasörü; yoksa oluşturulur.
pub fn data_dir() -> PathBuf {
    let exe_dir = sys::exe_path().parent().map(Path::to_path_buf);
    let dir = match exe_dir {
        Some(dir) if dir.join("config.toml").is_file() => dir,
        _ => appdata_dir(),
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn partial_file_keeps_defaults_for_missing_keys() {
        let config: Config = toml::from_str("profile = \"deep\"\n[auto]\nthreshold = 80\n").unwrap();
        assert_eq!(config.profile, Profile::Deep);
        assert_eq!(config.auto.threshold, 80);
        assert!(config.auto.threshold_enabled);
        assert_eq!(config.hotkey, Hotkey::default());
    }

    #[test]
    fn normalize_clamps_out_of_range_values() {
        let mut config = Config::default();
        config.auto.threshold = 120;
        config.auto.interval_minutes = 0;
        config.tray = Tray { warning: 95, danger: 90, ..Tray::default() };
        config.hotkey = Hotkey { enabled: true, modifiers: 0, key: 0x41 };
        let n = config.normalized();
        assert_eq!(n.auto.threshold, 98);
        assert_eq!(n.auto.interval_minutes, 5);
        assert!(n.tray.warning < n.tray.danger);
        assert_eq!(n.hotkey, Hotkey::default(), "değiştiricisiz kısayol varsayılana döner");
    }

    #[test]
    fn masks_follow_profile_and_auto_policy() {
        let mut config = Config { regions: Mask::ALL.0, ..Config::default() };
        assert_eq!(config.auto_mask(), Mask::ALL.without(Mask::DISRUPTIVE));
        config.auto.include_disruptive = true;
        assert_eq!(config.auto_mask(), Mask::ALL);
        config.regions = 0x01;
        config.profile = Profile::Deep;
        assert_eq!(config.manual_mask(), Mask::ALL);
    }

    #[test]
    fn hotkey_label_reads_naturally() {
        assert_eq!(Hotkey::default().label(), "Ctrl + Shift + F1");
        let hk = Hotkey { enabled: true, modifiers: MOD_ALT | MOD_WIN, key: 0x4D };
        assert_eq!(hk.label(), "Alt + Win + M");
        assert_eq!(hotkey_key_label(0x87).as_deref(), Some("F24"));
        assert_eq!(hotkey_key_label(0x20), None);
    }

    #[test]
    fn load_if_valid_never_renames() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("memrust-test-{}.toml", std::process::id()));
        assert_eq!(Config::load_if_valid(&path), None);
        std::fs::write(&path, "=bozuk").unwrap();
        assert_eq!(Config::load_if_valid(&path), None);
        assert!(path.exists());
        std::fs::write(&path, "").unwrap();
        assert!(Config::load_if_valid(&path).is_some());
        let _ = std::fs::remove_file(path);
    }
}
