//! Temizlik geçmişi: satır başına bir kayıt, sekmeyle ayrılmış (`history.tsv`).
//!
//! Hem tepsi süreci hem pencere ekler; satırlar tek `write` çağrısıyla eklendiği için karışmaz.
//! Temizlikten bir dakika sonra ölçülen yük, kaydın hemen ardına ayrı bir satır olarak eklenir:
//! dosya hiç yeniden yazılmaz, araya başka temizlik girdiyse ölçüm atılır.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::config::data_dir;
use crate::format;
use crate::i18n::{t, turkish};
use crate::memory::{Mask, Report, Source};

const VERSION: &str = "1";
/// Bir dakika sonraki ölçüm satırının etiketi; eski sürümler bu satırları atlar.
const LATER: &str = "1+";
const KEEP: usize = 500;
const TRIM_AT_BYTES: u64 = 96 * 1024;
/// Temizlikten sonra yükün yeniden ölçüldüğü an.
pub const FOLLOW_UP_MS: u64 = 60_000;
/// Bundan geç kalan ölçüm (uyku, donma) bir dakika sonrasını anlatmaz; atılır.
pub const FOLLOW_UP_GRACE_MS: u64 = 5_000;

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
    /// Temizlikten bir dakika sonraki yük; ölçülmediyse `None`.
    pub load_later: Option<f32>,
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
            load_later: None,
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

    /// "91% → 74% → 80% (1 min later) · free +3.4 GB · 830 ms".
    /// Boş bellek yalnız önbellek de atıldıysa anlamlı.
    pub fn detail(&self) -> String {
        let mut loads = format!("{} → {}", format::percent(self.load_before), format::percent(self.load_after));
        if let Some(later) = self.load_later {
            loads.push_str(&format!(" → {} ({})", format::percent(later), t("1 min later", "1 dk sonra")));
        }
        let mut parts = vec![loads];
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
}

/// Dosyadaki bir satır: temizlik kaydı ya da son kaydın bir dakika sonraki yükü.
enum Line {
    Entry(Entry),
    Later { unix_time: u64, load: f32 },
}

impl Line {
    fn parse(line: &str) -> Option<Line> {
        let mut f = line.trim_end().split('\t');
        let line = match f.next()? {
            VERSION => Line::Entry(Entry {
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
                load_later: None,
            }),
            LATER => Line::Later { unix_time: f.next()?.parse().ok()?, load: f.next()?.parse().ok()? },
            _ => return None,
        };
        f.next().is_none().then_some(line)
    }
}

/// Bir temizliğin bir dakika sonraki ölçümü: hangi kayda ait ve ne zaman (açılıştan beri ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowUp {
    unix_time: u64,
    pub due_ms: u64,
}

impl FollowUp {
    pub fn after(entry: &Entry, now_ms: u64) -> FollowUp {
        FollowUp::for_time(entry.unix_time, now_ms)
    }

    /// Başka süreçte yazılmış kayıt için (kaydın Unix zamanıyla).
    pub fn for_time(unix_time: u64, now_ms: u64) -> FollowUp {
        FollowUp { unix_time, due_ms: now_ms + FOLLOW_UP_MS }
    }
}

pub fn path() -> &'static Path {
    static PATH: LazyLock<PathBuf> = LazyLock::new(|| data_dir().join("history.tsv"));
    &PATH
}

pub fn append(entry: &Entry) -> std::io::Result<()> {
    append_to(path(), entry)
}

/// Ölçümü kaydın ardına ekler. Zamanı gelmediyse, geç kalındıysa ya da araya başka kayıt
/// girdiyse hiçbir şey yazmaz ve `false` döner.
pub fn record_follow_up(follow_up: FollowUp, now_ms: u64, load: f32) -> std::io::Result<bool> {
    record_follow_up_to(path(), follow_up, now_ms, load)
}

/// En yeni kayıt başta.
pub fn load() -> Vec<Entry> {
    load_from(path())
}

fn append_to(path: &Path, entry: &Entry) -> std::io::Result<()> {
    append_line(path, &entry.to_line())
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    if file.metadata()?.len() > TRIM_AT_BYTES {
        drop(file);
        trim(path)?;
    }
    Ok(())
}

fn record_follow_up_to(path: &Path, follow_up: FollowUp, now_ms: u64, load: f32) -> std::io::Result<bool> {
    if now_ms < follow_up.due_ms || now_ms > follow_up.due_ms + FOLLOW_UP_GRACE_MS {
        return Ok(false);
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Son geçerli satır bu kayıt olmalı: ölçüm zaten yazıldıysa ya da araya başka temizlik
    // girdiyse bu yük artık "o temizlikten bir dakika sonrası" değildir.
    match text.lines().rev().find_map(Line::parse) {
        Some(Line::Entry(last)) if last.unix_time == follow_up.unix_time => {
            append_line(path, &format!("{LATER}\t{}\t{load:.1}\n", follow_up.unix_time))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn trim(path: &Path) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().filter(|l| Line::parse(l).is_some()).collect();
    let kept = &lines[lines.len().saturating_sub(KEEP)..];
    let tmp = path.with_extension("tsv.tmp");
    std::fs::write(&tmp, kept.iter().flat_map(|l| [*l, "\n"]).collect::<String>())?;
    std::fs::rename(tmp, path)
}

fn load_from(path: &Path) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut entries: Vec<Entry> = Vec::new();
    for line in text.lines().filter_map(Line::parse) {
        match line {
            Line::Entry(entry) => entries.push(entry),
            Line::Later { unix_time, load } => {
                if let Some(last) = entries.last_mut()
                    && last.unix_time == unix_time
                    && last.load_later.is_none()
                {
                    last.load_later = Some(load);
                }
            }
        }
    }
    entries.reverse();
    entries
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
            load_later: None,
        }
    }

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("memrust-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.tsv");
        let _ = std::fs::remove_file(&path);
        path
    }

    fn parse_entry(line: &str) -> Option<Entry> {
        match Line::parse(line)? {
            Line::Entry(entry) => Some(entry),
            Line::Later { .. } => None,
        }
    }

    #[test]
    fn line_round_trips() {
        let e = sample(1_700_000_000);
        assert_eq!(parse_entry(&e.to_line()), Some(e.clone()));
        let none = Entry { free_gain: None, ..e };
        assert_eq!(parse_entry(&none.to_line()), Some(none));
    }

    #[test]
    fn follow_up_is_recorded_on_the_same_row_after_sixty_seconds() {
        let path = temp_file("follow-up");
        append_to(&path, &sample(1)).unwrap();
        append_to(&path, &sample(2)).unwrap();
        let follow_up = FollowUp::after(&sample(2), 2_000);
        assert_eq!(follow_up.due_ms, 62_000);
        assert!(!record_follow_up_to(&path, follow_up, 61_999, 80.1).unwrap());
        assert_eq!(load_from(&path)[0].load_later, None);
        assert!(record_follow_up_to(&path, follow_up, 62_000, 80.1).unwrap());
        assert!(!record_follow_up_to(&path, follow_up, 62_001, 81.0).unwrap(), "ikinci ölçüm yazılmaz");
        let entries = load_from(&path);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].load_later, Some(80.1));
        assert!(entries[0].detail().contains(" → 80% (1 min later) · "));
    }

    #[test]
    fn follow_up_discards_stale_or_superseded_measurements() {
        let path = temp_file("stale-follow-up");
        append_to(&path, &sample(1)).unwrap();
        let first = FollowUp::after(&sample(1), 1_000);
        append_to(&path, &sample(2)).unwrap();
        let second = FollowUp::after(&sample(2), 2_000);
        assert!(!record_follow_up_to(&path, first, 61_000, 80.1).unwrap(), "araya temizlik girdi");
        assert!(!record_follow_up_to(&path, second, 67_001, 81.0).unwrap(), "geç kalındı");
        assert!(load_from(&path).iter().all(|entry| entry.load_later.is_none()));
        assert!(!record_follow_up_to(&temp_file("missing"), second, 62_000, 81.0).unwrap());
    }

    #[test]
    fn garbage_and_foreign_versions_are_skipped() {
        let path = temp_file("garbage");
        std::fs::write(
            &path,
            format!("çöp satır\n2\tgelecek\n1+\t1\n{}\t\t\n{}", sample(1).to_line(), sample(2).to_line()),
        )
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
