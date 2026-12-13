//! Otomatik temizlik kararı. Saf mantık: zaman ve yük dışarıdan verilir.

use crate::config::Auto;
use crate::sys;

/// Eşik temizlikleri arasında en az bu kadar beklenir.
pub const COOLDOWN_SECS: u64 = 120;
/// Sonuçsuz kalan bir eşik temizliğinden sonra eşik tetiklemesi bu kadar susar.
pub const BACKOFF_SECS: u64 = 600;
/// Toplam belleğin bu yüzdesinden azını geri kazanan temizlik sonuçsuz sayılır.
pub const FUTILE_PERCENT: f32 = 2.0;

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
}

impl State {
    pub fn new(now: u64) -> State {
        State { started: now, last_clean: None, backoff_until: 0 }
    }

    pub fn decide(&self, cfg: &Auto, now: u64, load: f32, is_fullscreen: Option<bool>) -> Option<Trigger> {
        if !cfg.enabled {
            return None;
        }
        // Skip if fullscreen guard is active
        let fullscreen_active = is_fullscreen.unwrap_or_else(sys::is_fullscreen_active);
        if cfg.skip_when_fullscreen && fullscreen_active {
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
        assert_eq!(s.decide(&cfg(), 10, 89.9, Some(false)), None);
        assert_eq!(s.decide(&cfg(), 10, 90.0, Some(false)), Some(Trigger::Threshold));
    }

    #[test]
    fn threshold_respects_cooldown_after_any_clean() {
        let mut s = State::new(0);
        s.record_clean(1000);
        assert_eq!(s.decide(&cfg(), 1000 + COOLDOWN_SECS - 1, 95.0, Some(false)), None);
        assert_eq!(s.decide(&cfg(), 1000 + COOLDOWN_SECS, 95.0, Some(false)), Some(Trigger::Threshold));
    }

    #[test]
    fn futile_threshold_clean_backs_off() {
        let mut s = State::new(0);
        s.record_clean(1000);
        s.record_threshold_result(1000, 0.5);
        let after_cooldown = 1000 + COOLDOWN_SECS;
        assert_eq!(s.decide(&cfg(), after_cooldown, 95.0, Some(false)), None);
        assert_eq!(s.decide(&cfg(), 1000 + BACKOFF_SECS, 95.0, Some(false)), Some(Trigger::Threshold));

        let mut useful = State::new(0);
        useful.record_clean(1000);
        useful.record_threshold_result(1000, 10.0);
        assert_eq!(useful.decide(&cfg(), after_cooldown, 95.0, Some(false)), Some(Trigger::Threshold));
    }

    #[test]
    fn interval_counts_from_start_then_last_clean() {
        let c = Auto { threshold_enabled: false, interval_enabled: true, interval_minutes: 30, ..Auto::default() };
        let mut s = State::new(100);
        assert_eq!(s.decide(&c, 100 + 30 * 60 - 1, 10.0, Some(false)), None);
        assert_eq!(s.decide(&c, 100 + 30 * 60, 10.0, Some(false)), Some(Trigger::Interval));
        s.record_clean(5000);
        assert_eq!(s.decide(&c, 5000 + 30 * 60 - 1, 10.0, Some(false)), None);
    }

    #[test]
    fn disabled_rules_never_fire() {
        let c = Auto { threshold_enabled: false, interval_enabled: false, ..Auto::default() };
        assert_eq!(State::new(0).decide(&c, u64::MAX / 2, 100.0, Some(false)), None);
        let off = Auto { enabled: false, ..cfg() };
        assert_eq!(State::new(0).decide(&off, 10, 100.0, Some(false)), None, "ana anahtar kuralları ezer");
    }

    #[test]
    fn fullscreen_guard_skips_when_active() {
        let c = Auto { skip_when_fullscreen: true, threshold_enabled: true, threshold: 90, ..Auto::default() };
        let s = State::new(0);
        // Fullscreen active - should skip (deterministic via Some(true))
        assert_eq!(s.decide(&c, 10, 95.0, Some(true)), None, "tam ekran aktifken atlanmalı");
        // Fullscreen inactive - should fire (deterministic via Some(false))
        assert_eq!(s.decide(&c, 10, 95.0, Some(false)), Some(Trigger::Threshold), "tam ekran kapalıyken tetiklenmeli");
        // Note: None uses real system check (SHQueryUserNotificationState) which can vary in CI environments
        // So we only test with explicit Some(true) and Some(false) for determinism
    }

    #[test]
    fn fullscreen_guard_disabled_when_config_off() {
        let c = Auto { skip_when_fullscreen: false, threshold_enabled: true, threshold: 90, ..Auto::default() };
        let s = State::new(0);
        // Even with fullscreen active, should fire because guard is disabled
        assert_eq!(s.decide(&c, 10, 95.0, Some(true)), Some(Trigger::Threshold));
    }
}
