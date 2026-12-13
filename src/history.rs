//! Temizlik geçmişi: satır başına bir kayıt, sekmeyle ayrılmış (`history.tsv`).
//!
//! Hem tepsi süreci hem pencere ekler; satırlar tek `write` çağrısıyla eklendiği için karışmaz.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::config::data_dir;
use crate::format;
use crate::i18n::{t, turkish};
use crate::memory::{Mask, Report, Source};

const VERSION: &str = "1";
const KEEP: usize = 500;
const TRIM_AT_BYTES: u64 = 96 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub unix_time: u64,
    pub source: Source,
    pub mask: Mask,
    pub released: u64,
    pub free_gain: Option<u64>,
    pub millis: u32,
    pub load_before: f32,
    pub load_after: f32,
}

impl From<&Report> for Entry {
    fn from(r: &Report) -> Self {
        Entry {
            unix_time: r.unix_time,
            source: r.source,
            mask: r.mask,
            released: r.released(),
            free_gain: r.free_gain(),
            millis: r.millis,
            load_before: r.before.load(),
            load_after: r.after.load(),
        }
    }
}

impl Entry {
    pub fn depth_label(&self) -> &'static str {
        if self.mask == Mask::ALL {
            t("Deep clean", "Derin temizlik")
        } else {
            t("Standard clean", "Standart temizlik")
        }
    }

    pub fn title(&self) -> String {
        if turkish() {
            format!("{} serbest bırakıldı", format::bytes(self.released))
        } else {
            format!("{} released", format::bytes(self.released))
        }
    }

    /// "91% → 74% · free +3.4 GB · 830 ms". Boş bellek yalnız önbellek de atıldıysa anlamlı.
    pub fn detail(&self) -> String {
        let mut parts = vec![format!("{} → {}", format::percent(self.load_before), format::percent(self.load_after))];
        if let Some(free) = self.free_gain
            && free > self.released + (64 << 20)
        {
            parts.push(format!("{} +{}", t("free", "boş bellek"), format::bytes(free)));
        }
        parts.push(format::duration_ms(self.millis));
        parts.join(" · ")
    }

    fn to_line(&self) -> String {
        let free = self.free_gain.map_or_else(|| "-".to_owned(), |v| v.to_string());
        format!(
            "{VERSION}\t{}\t{}\t{:#x}\t{}\t{free}\t{}\t{:.1}\t{:.1}\n",
            self.unix_time,
            self.source.code(),
            self.mask.0,
            self.released,
            self.millis,
            self.load_before,
            self.load_after,
        )
    }

    fn parse(line: &str) -> Option<Entry> {
        let mut f = line.trim_end().split('\t');
        if f.next()? != VERSION {
            return None;
        }
        let entry = Entry {
            unix_time: f.next()?.parse().ok()?,
            source: Source::from_code(f.next()?)?,
            mask: Mask(u32::from_str_radix(f.next()?.strip_prefix("0x")?, 16).ok()?),
            released: f.next()?.parse().ok()?,
            free_gain: match f.next()? {
                "-" => None,
                v => Some(v.parse().ok()?),
            },
            millis: f.next()?.parse().ok()?,
            load_before: f.next()?.parse().ok()?,
            load_after: f.next()?.parse().ok()?,
        };
        f.next().is_none().then_some(entry)
    }
}

pub fn path() -> &'static Path {
    static PATH: LazyLock<PathBuf> = LazyLock::new(|| data_dir().join("history.tsv"));
    &PATH
}

pub fn append(entry: &Entry) -> std::io::Result<()> {
    append_to(path(), entry)
}

/// En yeni kayıt başta.
pub fn load() -> Vec<Entry> {
    load_from(path())
}

fn append_to(path: &Path, entry: &Entry) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(entry.to_line().as_bytes())?;
    if file.metadata()?.len() > TRIM_AT_BYTES {
        drop(file);
        trim(path)?;
    }
    Ok(())
}

fn trim(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().filter(|l| Entry::parse(l).is_some()).collect();
    let kept = &lines[lines.len().saturating_sub(KEEP)..];
    let tmp = path.with_extension("tsv.tmp");
    std::fs::write(&tmp, kept.iter().flat_map(|l| [*l, "\n"]).collect::<String>())?;
    std::fs::rename(tmp, path)
}

fn load_from(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut entries: Vec<Entry> = text.lines().filter_map(Entry::parse).collect();
    entries.reverse();
    entries
}

/// Son 15 geçmiş girdisini döndürür (en yenisi baştadır).
#[allow(dead_code)]
pub fn recent_entries(limit: usize) -> Vec<Entry> {
    let entries = load();
    entries.into_iter().take(limit).collect()
}

/// Toplam kazanılan kümülatif bellek (bayt).
pub fn total_released() -> u64 {
    load().iter().map(|e| e.released).sum()
}

/// Geçmiş dosyasını temizler.
pub fn clear() -> std::io::Result<()> {
    let path = path();
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: u64) -> Entry {
        Entry {
            unix_time: t,
            source: Source::Auto,
            mask: Mask::STANDARD,
            released: 1_234_567,
            free_gain: Some(42),
            millis: 830,
            load_before: 91.2,
            load_after: 74.5,
        }
    }

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("memrust-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.tsv");
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn line_round_trips() {
        let e = sample(1_700_000_000);
        assert_eq!(Entry::parse(&e.to_line()), Some(e.clone()));
        let none = Entry { free_gain: None, ..e };
        assert_eq!(Entry::parse(&none.to_line()), Some(none));
    }

    #[test]
    fn garbage_and_foreign_versions_are_skipped() {
        let path = temp_file("garbage");
        std::fs::write(&path, format!("çöp satır\n2\tgelecek\n{}\t\t\n{}", sample(1).to_line(), sample(2).to_line()))
            .unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.iter().map(|e| e.unix_time).collect::<Vec<_>>(), [2, 1]);
    }

    #[test]
    fn trim_keeps_newest_entries() {
        let path = temp_file("trim");
        let per_line = sample(0).to_line().len() as u64;
        let count = (TRIM_AT_BYTES / per_line) as usize + 10;
        for t in 0..count as u64 {
            append_to(&path, &sample(t)).unwrap();
        }
        let loaded = load_from(&path);
        assert!(loaded.len() <= count && loaded.len() >= KEEP.min(count) - 10);
        assert_eq!(loaded[0].unix_time, count as u64 - 1, "en yeni kayıt korunur");
        assert!(std::fs::metadata(&path).unwrap().len() <= TRIM_AT_BYTES + per_line);
    }
}
