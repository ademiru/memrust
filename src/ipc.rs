//! Süreçler arası iletişim: tepsi sürecinin gizli penceresine mesajlar ve
//! kullanım örneklerini paylaşan küçük bir bellek eşlemesi.

use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_APP};

use crate::sys::{self, wide};

pub const DAEMON_CLASS: &str = "memrust.Daemon";

/// Pencereyi aç ya da öne getir. Düşük bütünlükten de kabul edilir.
pub const MSG_SHOW: u32 = WM_APP + 1;
/// `config.toml` değişti; yeniden oku.
pub const MSG_RELOAD: u32 = WM_APP + 2;
/// Başka bir süreç temizlik yaptı (bekleme süresi ve simge için).
pub const MSG_CLEANED: u32 = WM_APP + 3;
/// Yerine yeni (yükseltilmiş) bir örnek geçiyor; çık.
pub const MSG_QUIT: u32 = WM_APP + 4;

pub fn daemon_window() -> Option<HWND> {
    let class = wide(DAEMON_CLASS);
    // SAFETY: Sınıf adı NUL ile bitiyor.
    let hwnd = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
    (!hwnd.is_null()).then_some(hwnd)
}

/// Tepsi süreci varsa mesaj gönderir; yoksa sessizce `false`.
pub fn post(msg: u32) -> bool {
    daemon_window().is_some_and(|hwnd| {
        // SAFETY: Geçerli pencere tutamacına yan etkisiz bildirim.
        unsafe { PostMessageW(hwnd, msg, 0, 0) != 0 }
    })
}

/// Grafikteki örnek sayısı (saniyede bir, iki dakika).
pub const SAMPLES: usize = 120;
const SAMPLES_NAME: &str = "Local\\memrust.Samples";

/// Tepsi sürecinin tuttuğu son iki dakikalık kullanım halkası: pencere açılınca grafik
/// boş başlamaz. Sayfa dosyası destekli 484 baytlık paylaşım; disk yazımı yok.
/// Düzen: [0] yazılan toplam örnek sayısı, [1..] f32 bitleri olarak halka.
pub struct Samples {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Samples {
    const WORDS: usize = SAMPLES + 1;

    /// Tepsi süreci: oluşturur (yazma).
    pub fn create() -> Option<Samples> {
        Self::create_named(SAMPLES_NAME)
    }

    /// Pencere süreci: varsa açar (okuma).
    pub fn open() -> Option<Samples> {
        Self::open_named(SAMPLES_NAME)
    }

    fn create_named(name: &str) -> Option<Samples> {
        let name = wide(name);
        let sa_struct = sys::samples_sa();
        let sa_ptr = sa_struct.as_ref().map(|s| &s.sa as *const _).unwrap_or(std::ptr::null());
        // SAFETY: Sayfa dosyası destekli adlandırılmış eşleme; boyut sabit.
        let mapping = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, sa_ptr, PAGE_READWRITE, 0, (Self::WORDS * 4) as u32, name.as_ptr())
        };
        Self::map(mapping, FILE_MAP_READ | FILE_MAP_WRITE)
    }

    fn open_named(name: &str) -> Option<Samples> {
        let name = wide(name);
        // SAFETY: Ad NUL ile bitiyor; yoksa null döner.
        let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
        Self::map(mapping, FILE_MAP_READ)
    }

    fn map(mapping: HANDLE, access: u32) -> Option<Samples> {
        if mapping.is_null() {
            return None;
        }
        // SAFETY: Geçerli eşleme; görünüm Drop'ta kaldırılıyor.
        let view = unsafe { MapViewOfFile(mapping, access, 0, 0, Self::WORDS * 4) };
        if view.Value.is_null() {
            // SAFETY: Eşleme tutamacı bizim.
            unsafe { CloseHandle(mapping) };
            return None;
        }
        Some(Samples { mapping, view })
    }

    fn words(&self) -> &[AtomicU32] {
        // SAFETY: Görünüm WORDS×4 bayt, sayfa hizalı; AtomicU32 u32 ile aynı düzende.
        unsafe { std::slice::from_raw_parts(self.view.Value as *const AtomicU32, Self::WORDS) }
    }

    pub fn push(&self, load: f32) {
        let words = self.words();
        let count = words[0].load(Ordering::Relaxed);
        words[1 + count as usize % SAMPLES].store(load.to_bits(), Ordering::Relaxed);
        words[0].store(count.wrapping_add(1), Ordering::Release);
    }

    /// En eskiden en yeniye.
    pub fn read(&self) -> Vec<f32> {
        let words = self.words();
        let count = words[0].load(Ordering::Acquire) as usize;
        let n = count.min(SAMPLES);
        (count - n..count).map(|i| f32::from_bits(words[1 + i % SAMPLES].load(Ordering::Relaxed))).collect()
    }
}

impl Drop for Samples {
    fn drop(&mut self) {
        // SAFETY: Görünüm ve tutamaç bu yapıya ait, bir kez serbest bırakılıyor.
        unsafe {
            UnmapViewOfFile(self.view);
            CloseHandle(self.mapping);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_last_samples_in_order() {
        // Canlı tepsi sürecinin halkasına dokunmamak için sürece özel ad.
        let name = format!("Local\\memrust.Test.{}", std::process::id());
        let ring = Samples::create_named(&name).expect("eşleme");
        for i in 0..(SAMPLES + 5) {
            ring.push(i as f32);
        }
        let values = ring.read();
        assert_eq!(values.len(), SAMPLES);
        assert_eq!(values.first(), Some(&5.0));
        assert_eq!(values.last(), Some(&(SAMPLES as f32 + 4.0)));
        let reader = Samples::open_named(&name).expect("aynı ad açılabilmeli");
        assert_eq!(reader.read(), values);
    }
}
