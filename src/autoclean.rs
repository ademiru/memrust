//! Otomatik temizlik kararı. Saf mantık: zaman ve yük dışarıdan verilir.

use crate::config::Auto;

/// Eşik temizlikleri arasında en az bu kadar beklenir.
pub const COOLDOWN_SECS: u64 = 120;
/// Sonuçsuz kalan bir eşik temizliğinden sonra eşik tetiklemesi bu kadar susar.
pub const BACKOFF_SECS: u64 = 600;
/// Toplam belleğin bu yüzdesinden azını geri kazanan temizlik sonuçsuz sayılır.
pub const FUTILE_PERCENT: f32 = 2.0;
/// Tepsiden "duraklat" seçilince otomatik temizlik bu kadar susar (oyun, yayın).
pub const PAUSE_SECS: u64 = 30 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Threshold,
    Interval,
}

#[derive(Clone, Copy, Debug)]
pub struct State {
    started: u64,
    last_clean: Option<u64>,
    backoff_until: u64,
    /// Bu ana kadar iki kural da çalışmaz; 0 duraklatılmamış demek.
    paused_until: u64,
}

impl State {
    pub fn new(now: u64) -> State {
        State { started: now, last_clean: None, backoff_until: 0, paused_until: 0 }
    }

    pub fn decide(&self, cfg: &Auto, now: u64, load: f32) -> Option<Trigger> {
        if !cfg.enabled || self.pause_left(now).is_some() {
            return None;
        }
        let since_clean = now.saturating_sub(self.last_clean.unwrap_or(self.started));
        if cfg.threshold_enabled
            && load >= f32::from(cfg.threshold)
            && now >= self.backoff_until
            && self.last_clean.is_none_or(|_| since_clean >= COOLDOWN_SECS)
        {
            return Some(Trigger::Threshold);
        }
        if cfg.interval_enabled && since_clean >= u64::from(cfg.interval_minutes) * 60 {
            return Some(Trigger::Interval);
        }
        None
    }

    /// Her temizlikten sonra (elle, kısayol, otomatik).
    pub fn record_clean(&mut self, now: u64) {
        self.last_clean = Some(now);
    }

    /// Eşik temizliğinin sonucu: neredeyse hiçbir şey kazanılmadıysa tekrar denemeyi ertele.
    /// Aksi hâlde yük eşiğin üstünde kaldıkça her iki dakikada bir boşuna önbellek atılırdı.
    pub fn record_threshold_result(&mut self, now: u64, released_percent: f32) {
        if released_percent < FUTILE_PERCENT {
            self.backoff_until = now + BACKOFF_SECS;
        }
    }

    /// Otomatik temizliği `PAUSE_SECS` boyunca durdurur; elle temizlik etkilenmez.
    pub fn pause(&mut self, now: u64) {
        self.paused_until = now + PAUSE_SECS;
    }

    pub fn resume(&mut self) {
        self.paused_until = 0;
    }

    /// Duraklatmanın kalan saniyesi; duraklatılmamışsa ya da süre dolduysa `None`.
    pub fn pause_left(&self, now: u64) -> Option<u64> {
        (now < self.paused_until).then(|| self.paused_until - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Auto {
        Auto { threshold_enabled: true, threshold: 90, interval_enabled: false, ..Auto::default() }
    }

    #[test]
    fn threshold_fires_only_at_or_above_limit() {
        let s = State::new(0);
        assert_eq!(s.decide(&cfg(), 10, 89.9), None);
        assert_eq!(s.decide(&cfg(), 10, 90.0), Some(Trigger::Threshold));
    }

    #[test]
    fn threshold_respects_cooldown_after_any_clean() {
        let mut s = State::new(0);
        s.record_clean(1000);
        assert_eq!(s.decide(&cfg(), 1000 + COOLDOWN_SECS - 1, 95.0), None);
        assert_eq!(s.decide(&cfg(), 1000 + COOLDOWN_SECS, 95.0), Some(Trigger::Threshold));
    }

    #[test]
    fn futile_threshold_clean_backs_off() {
        let mut s = State::new(0);
        s.record_clean(1000);
        s.record_threshold_result(1000, 0.5);
        let after_cooldown = 1000 + COOLDOWN_SECS;
        assert_eq!(s.decide(&cfg(), after_cooldown, 95.0), None);
        assert_eq!(s.decide(&cfg(), 1000 + BACKOFF_SECS, 95.0), Some(Trigger::Threshold));

        let mut useful = State::new(0);
        useful.record_clean(1000);
        useful.record_threshold_result(1000, 10.0);
        assert_eq!(useful.decide(&cfg(), after_cooldown, 95.0), Some(Trigger::Threshold));
    }

    #[test]
    fn interval_counts_from_start_then_last_clean() {
        let c = Auto { threshold_enabled: false, interval_enabled: true, interval_minutes: 30, ..Auto::default() };
        let mut s = State::new(100);
        assert_eq!(s.decide(&c, 100 + 30 * 60 - 1, 10.0), None);
        assert_eq!(s.decide(&c, 100 + 30 * 60, 10.0), Some(Trigger::Interval));
        s.record_clean(5000);
        assert_eq!(s.decide(&c, 5000 + 30 * 60 - 1, 10.0), None);
    }

    #[test]
    fn disabled_rules_never_fire() {
        let c = Auto { threshold_enabled: false, interval_enabled: false, ..Auto::default() };
        assert_eq!(State::new(0).decide(&c, u64::MAX / 2, 100.0), None);
        let off = Auto { enabled: false, ..cfg() };
        assert_eq!(State::new(0).decide(&off, 10, 100.0), None, "ana anahtar kuralları ezer");
    }

    #[test]
    fn pause_blocks_both_rules_until_thirty_minutes_have_elapsed() {
        let auto = Auto { interval_enabled: true, interval_minutes: 1, ..cfg() };
        let mut state = State::new(0);
        state.pause(100);
        assert_eq!(state.decide(&auto, 1899, 95.0), None);
        assert_eq!(state.decide(&auto, 1899, 10.0), None);
        assert_eq!(state.decide(&auto, 1900, 95.0), Some(Trigger::Threshold));
        assert_eq!(state.decide(&auto, 1900, 10.0), Some(Trigger::Interval));
    }

    #[test]
    fn resume_unpauses_without_forgetting_the_last_cleanup() {
        let mut state = State::new(0);
        state.pause(100);
        state.record_clean(200);
        state.resume();
        assert_eq!(state.decide(&cfg(), 319, 95.0), None);
        assert_eq!(state.decide(&cfg(), 320, 95.0), Some(Trigger::Threshold));
    }
}
