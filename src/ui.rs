//! Pencere süreci: Slint arayüzü. Kapatıldığında süreç biter ve belleğinin tamamı iade edilir.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};

use crate::apps;
use crate::config::{self, ClickAction, Config, Hotkey, Profile};
use crate::format;
use crate::history::{self, Entry};
use crate::i18n::{self, Language, t};
use crate::install;
use crate::ipc::{self, SAMPLES};
use crate::launch;
use crate::memory::{self, Mask, Region, Snapshot, Source};
use crate::sys;
use crate::update;

slint::include_modules!();

const HISTORY_REFRESH: Duration = Duration::from_secs(30);
const SAVE_DELAY: Duration = Duration::from_millis(350);

struct State {
    config: Config,
    samples: VecDeque<f32>,
    entries: Vec<Entry>,
    history_stamp: Option<SystemTime>,
    config_stamp: Option<SystemTime>,
    rows_built: Option<Instant>,
    save_timer: Timer,
    /// Süren elle temizlik; pencere kapanırken bitmesi beklenir.
    cleaner: Option<std::thread::JoinHandle<()>>,
    /// Tepsi sürecinin paylaşılan eşlemesi: grafik geçmişi ve duraklatmanın bitişi.
    shared: Option<ipc::Samples>,
    /// Uygulama seçicisi açılınca okunan çalışan uygulamalar ve arama metni.
    apps: Vec<apps::App>,
    app_filter: String,
}

type Shared = Rc<RefCell<State>>;

pub fn run() -> Result<(), slint::PlatformError> {
    memory::prepare();
    let app = AppWindow::new()?;
    let shared = ipc::Samples::open();
    let state: Shared = Rc::new(RefCell::new(State {
        config: Config::load_applying_language(),
        // Tepsi süreci son iki dakikayı tutuyor: grafik dolu başlasın.
        samples: shared.as_ref().map(|s| s.read().into()).unwrap_or_else(|| VecDeque::with_capacity(SAMPLES)),
        entries: Vec::new(),
        history_stamp: None,
        config_stamp: None,
        rows_built: None,
        save_timer: Timer::default(),
        cleaner: None,
        shared,
        apps: Vec::new(),
        app_filter: String::new(),
    }));

    {
        let bridge = app.global::<Bridge>();
        bridge.set_updatable(update::current_build() > 0);
        bridge.set_elevated(sys::is_elevated());
    }
    apply_language(&app, &state);
    load_startup_state(&app);
    wire(&app, &state);

    let timer = Timer::default();
    {
        let weak = app.as_weak();
        let state = state.clone();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(app) = weak.upgrade() else { return };
            let mut s = state.borrow_mut();
            refresh_live(&app, &mut s);
            refresh_history(&app, &mut s);
            // If save timer not running, refresh from file on mtime change
            let stamp = std::fs::metadata(Config::path()).and_then(|m| m.modified()).ok();
            if !s.save_timer.running()
                && stamp != s.config_stamp
                && let Some(loaded) = Config::load_if_valid(Config::path())
            {
                s.config_stamp = stamp;
                if loaded != s.config {
                    s.config = loaded;
                    push_settings(&app, &s.config);
                    push_apps(&app, &s);
                }
            }
            // Tepsi süreci pencereden sonra başladıysa eşlemesi şimdi açılabilir.
            if s.shared.is_none() {
                s.shared = ipc::Samples::open();
            }
            refresh_auto(&app, &s);
        });
    }

    app.show()?;
    style_title_bar(app.window());
    slint::run_event_loop()?;
    let _ = app.hide();
    // Süreç çıkınca temizlik yarıda kalır ve geçmişe yazılmaz: bitmesini bekle.
    let cleaner = state.borrow_mut().cleaner.take();
    if let Some(cleaner) = cleaner {
        let _ = cleaner.join();
    }
    // Save timer running → save settings on exit to prevent loss
    if state.borrow().save_timer.running() {
        state.borrow_mut().save_timer.stop();
        if state.borrow().config.save().is_ok() {
            let _ = ipc::post(ipc::MSG_RELOAD);
        }
    }
    Ok(())
}

/// Başlık çubuğunu OLED zeminle birleştirir (Windows 11; eski sürümlerde sessizce atlanır).
fn style_title_bar(window: &slint::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle();
    let Ok(handle) = handle.window_handle() else { return };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else { return };
    let hwnd = win32.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let dark: i32 = 1;
    let caption: u32 = 0x0000_0000;
    let border: u32 = 0x001E_1A1A;
    // SAFETY: Geçerli pencere ve doğru boyutlu öznitelik değerleri.
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&dark as *const i32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR as u32, (&caption as *const u32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR as u32, (&border as *const u32).cast(), 4);
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn refresh_live(app: &AppWindow, state: &mut State) {
    let bridge = app.global::<Bridge>();
    let theme = app.global::<Theme>();
    let snapshot = Snapshot::full();
    let load = snapshot.load();

    bridge.set_load(load);
    bridge.set_load_text(format!("{load:.0}").into());
    bridge.set_used_text(format::bytes(snapshot.used()).into());
    bridge.set_total_text(format::bytes(snapshot.total).into());
    bridge.set_commit_text(format::percent(snapshot.commit_load()).into());
    bridge.set_commit_detail(
        format!("{} / {}", format::bytes(snapshot.commit_total), format::bytes(snapshot.commit_limit)).into(),
    );

    let c = snapshot.composition();
    let total = snapshot.total.max(1) as f32;
    let segment = |label: &str, value: u64, tone: slint::Color| Segment {
        label: label.into(),
        value: format::bytes(value).into(),
        fraction: value as f32 / total,
        tone,
    };
    let segments = if snapshot.lists.is_some() {
        vec![
            segment(t("Active", "Aktif"), c.active, theme.get_active()),
            segment(t("Modified", "Değiştirilmiş"), c.modified, theme.get_modified()),
            segment(t("Cached", "Önbellek"), c.standby, theme.get_standby()),
            segment(t("Free", "Boş"), c.free, theme.get_free()),
        ]
    } else {
        vec![
            segment(t("In use", "Kullanımda"), c.active, theme.get_active()),
            segment(t("Available", "Kullanılabilir"), c.free, theme.get_free()),
        ]
    };
    let bar: Vec<Segment> = segments.iter().filter(|s| s.fraction >= 0.002).cloned().collect();
    bridge.set_segments(model(segments));
    bridge.set_bar(model(bar));

    if state.samples.len() == SAMPLES {
        state.samples.pop_front();
    }
    state.samples.push_back(load);
    let (line, fill) = spark_paths(&state.samples, bridge.get_chart_aspect());
    bridge.set_spark_line(line.into());
    bridge.set_spark_fill(fill.into());
}

/// Eğri ve altındaki alan; viewbox `100·aspect × 100`, en yeni örnek sağ kenarda.
fn spark_paths(samples: &VecDeque<f32>, aspect: f32) -> (String, String) {
    let n = samples.len();
    // Tek nokta çizgi oluşturmaz; ikinci örneğe kadar boş kalsın.
    if n < 2 {
        return (String::new(), String::new());
    }
    let step = 100.0 * aspect.max(0.1) / (SAMPLES - 1) as f32;
    let first_x = (SAMPLES - n) as f32 * step;
    let mut line = String::with_capacity(n * 16);
    for (i, load) in samples.iter().enumerate() {
        let y = 100.0 - load.clamp(1.5, 98.5);
        let _ = write!(line, "{}{:.1} {:.2} ", if i == 0 { "M " } else { "L " }, first_x + i as f32 * step, y);
    }
    let fill = format!("{line}L {:.1} 100 L {first_x:.1} 100 Z", (SAMPLES - 1) as f32 * step);
    (line, fill)
}

fn refresh_history(app: &AppWindow, state: &mut State) {
    let stamp = std::fs::metadata(history::path()).and_then(|m| m.modified()).ok();
    let changed = stamp != state.history_stamp;
    if changed {
        state.history_stamp = stamp;
        state.entries = history::load();
    }
    // "12 min ago" gibi metinler eskir; değişiklik yoksa da arada bir yeniden kur.
    if !changed && state.rows_built.is_some_and(|t| t.elapsed() < HISTORY_REFRESH) {
        return;
    }
    state.rows_built = Some(Instant::now());

    let bridge = app.global::<Bridge>();
    let now = sys::unix_now();
    let rows: Vec<HistoryRow> = state
        .entries
        .iter()
        .map(|e| HistoryRow {
            title: format::bytes(e.released).into(),
            detail: e.detail().into(),
            when: format::ago(e.unix_time, now).into(),
            source: source_label(e).into(),
        })
        .collect();
    bridge.set_history(model(rows));

    let week: Vec<&Entry> = state.entries.iter().filter(|e| now.saturating_sub(e.unix_time) < 7 * 86_400).collect();
    let week_total = format::bytes(week.iter().map(|e| e.released).sum());
    let summary = match (week.len(), i18n::turkish()) {
        (0, false) if state.entries.is_empty() => {
            "Cleanups appear here, with how much memory each one released and how long it took.".to_owned()
        }
        (0, true) if state.entries.is_empty() => {
            "Temizlikler burada listelenir; her birinin ne kadar bellek kazandırdığı ve süresi kaydedilir.".to_owned()
        }
        (0, false) => "No cleanups in the last 7 days.".to_owned(),
        (0, true) => "Son 7 günde temizlik yapılmadı.".to_owned(),
        (n, false) => format!("{n} cleanups in the last 7 days, {week_total} released in total."),
        (n, true) => format!("Son 7 günde {n} temizlik, toplam {week_total} serbest bırakıldı."),
    };
    bridge.set_history_summary(summary.into());

    // Bu oturumda yapılmış taze sonuç varsa onu ezme.
    if bridge.get_result_tone() == 0 && !bridge.get_busy() {
        match state.entries.first() {
            Some(last) => {
                let last_when = format::ago(last.unix_time, now);
                bridge.set_result_title(format!("{} {last_when}", t("Last cleanup", "Son temizlik")).into());
                bridge.set_result_detail(
                    format!("{} · {} · {}", format::bytes(last.released), source_label(last), last.detail()).into(),
                );
            }
            None => {
                bridge.set_result_title(t("No cleanup yet", "Henüz temizlik yapılmadı").into());
                let standard = state.config.standard_mask().count();
                let detail = if i18n::turkish() {
                    format!("Standart {standard} bölge · Derin tüm bölgeler")
                } else {
                    format!("Standard: {standard} regions · Deep: all regions")
                };
                bridge.set_result_detail(detail.into());
            }
        }
    }
}

fn source_label(e: &Entry) -> &'static str {
    match e.source {
        Source::Manual if e.mask == Mask::ALL => t("Deep", "Derin"),
        Source::Manual => t("Standard", "Standart"),
        other => other.label(),
    }
}

/// Kurulum penceresi (`memrust-setup.exe` ya da `--install`).
pub fn run_installer() -> Result<(), slint::PlatformError> {
    let config = Config::load_applying_language();
    if config.language == Language::Tr {
        let _ = slint::select_bundled_translation("tr");
    }
    let window = InstallerWindow::new()?;
    window.set_location(install::install_dir().display().to_string().into());
    let build = update::current_build();
    window.set_version(
        if build > 0 {
            format!("{} · {} {build}", env!("CARGO_PKG_VERSION"), t("build", "yapı"))
        } else {
            env!("CARGO_PKG_VERSION").to_owned()
        }
        .into(),
    );
    window.on_dismiss(|| {
        let _ = slint::quit_event_loop();
    });
    window.on_install({
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let options = install::Options {
                start_at_sign_in: window.get_start_at_sign_in(),
                desktop_shortcut: window.get_desktop_shortcut(),
            };
            window.set_busy(true);
            window.set_failed(false);
            window.set_status(t("Copying files…", "Dosyalar kopyalanıyor…").into());
            let weak = weak.clone();
            std::thread::spawn(move || {
                let result = install::install(options);
                // Kurulu kopyayı yönetici yetkisiyle başlat (tek UAC onayı); reddedilirse kurulum yine tamam.
                let launched = result.is_ok() && install::launch_installed(options);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(window) = weak.upgrade() else { return };
                    window.set_busy(false);
                    match result {
                        Ok(_) if launched => {
                            let _ = slint::quit_event_loop();
                        }
                        Ok(_) => {
                            window.set_done(true);
                            window.set_status(
                                t(
                                    "Installed. Open memrust from the Start menu.",
                                    "Kuruldu. memrust'ı Başlat menüsünden açabilirsiniz.",
                                )
                                .into(),
                            );
                        }
                        Err(error) => {
                            window.set_failed(true);
                            window.set_status(format!("{} {error}", t("Install failed:", "Kurulum başarısız:")).into());
                        }
                    }
                });
            });
        }
    });
    window.show()?;
    style_title_bar(window.window());
    slint::run_event_loop()?;
    window.hide()
}

/// Arayüz dilini ayara göre seçer ve Rust'ın ürettiği tüm metinleri yeniler.
fn apply_language(app: &AppWindow, state: &Shared) {
    let language = state.borrow().config.language;
    i18n::set(language);
    let _ = slint::select_bundled_translation(match language {
        Language::En => "",
        Language::Tr => "tr",
    });
    let mut s = state.borrow_mut();
    push_settings(app, &s.config);
    push_apps(app, &s);
    refresh_auto(app, &s);
    s.rows_built = None;
    refresh_history(app, &mut s);
    refresh_live(app, &mut s);
}

fn push_settings(app: &AppWindow, config: &Config) {
    let bridge = app.global::<Bridge>();
    let build = update::current_build();
    let version = if build > 0 {
        format!("{} · {} {build}", env!("CARGO_PKG_VERSION"), t("build", "yapı"))
    } else {
        format!("{} · {}", env!("CARGO_PKG_VERSION"), t("development", "geliştirme"))
    };
    bridge.set_version(version.into());
    bridge.set_profile(match config.profile {
        Profile::Standard => 0,
        Profile::Deep => 1,
    });
    let mask = config.standard_mask();
    let regions: Vec<RegionRow> = Region::ORDER
        .iter()
        .map(|&r| RegionRow {
            bit: r.bit() as i32,
            name: r.name().into(),
            hint: r.hint().into(),
            enabled: mask.contains(r),
            disruptive: r.disruptive(),
            supported: r.supported(),
        })
        .collect();
    bridge.set_regions(model(regions));

    let auto = &config.auto;
    bridge.set_auto_enabled(auto.enabled);
    bridge.set_threshold_enabled(auto.threshold_enabled);
    bridge.set_threshold(i32::from(auto.threshold));
    bridge.set_interval_enabled(auto.interval_enabled);
    bridge.set_interval(auto.interval_minutes as i32);
    bridge.set_include_disruptive(auto.include_disruptive);
    bridge.set_notify(config.notify);
    bridge.set_always_on_top(config.always_on_top);
    bridge.set_auto_update(config.auto_update);
    bridge.set_middle_click(match config.tray.middle_click {
        ClickAction::Clean => 0,
        ClickAction::Window => 1,
        ClickAction::Nothing => 2,
    });
    bridge.set_hotkey_enabled(config.hotkey.enabled);
    bridge.set_hotkey_text(config.hotkey.label().into());
    bridge.set_warning_level(i32::from(config.tray.warning));
    bridge.set_danger_level(i32::from(config.tray.danger));
    bridge.set_language(match config.language {
        Language::En => 0,
        Language::Tr => 1,
    });
    bridge
        .set_excluded_processes(model(config.excluded_processes.iter().map(|s| s.as_str().into()).collect::<Vec<_>>()));
}

/// Otomatik temizlik özeti ve duraklatma durumu. Duraklatma tepsi sürecinde yaşar; bitişini
/// paylaşılan eşlemeden okuyup her saniye yeniler.
fn refresh_auto(app: &AppWindow, state: &State) {
    let bridge = app.global::<Bridge>();
    let paused_left = state
        .shared
        .as_ref()
        .map(|shared| shared.paused_until().saturating_sub(sys::unix_now()))
        .filter(|&left| left > 0 && state.config.auto.enabled);
    let (summary, detail) = auto_summary(&state.config, sys::is_elevated(), paused_left);
    bridge.set_auto_summary(summary.into());
    bridge.set_auto_detail(detail.into());
    bridge.set_auto_paused(paused_left.is_some());
    bridge.set_pause_hint(
        match paused_left {
            Some(left) => resumes_in(left),
            None => {
                t("For games and streams; manual cleaning still works", "Oyun ve yayın için; elle temizlik çalışır")
                    .to_owned()
            }
        }
        .into(),
    );
}

/// "Resumes in 24 min"; kalan süre yukarı yuvarlanır.
fn resumes_in(secs: u64) -> String {
    let minutes = secs.div_ceil(60);
    if i18n::turkish() { format!("{minutes} dk sonra yeniden başlar") } else { format!("Resumes in {minutes} min") }
}

fn auto_summary(config: &Config, elevated: bool, paused_left: Option<u64>) -> (String, String) {
    let auto = &config.auto;
    let interval = format!("{} {} {}", t("every", "her"), auto.interval_minutes, t("min", "dk"));
    let threshold = format!("{} {}", t("Threshold", "Eşik"), format::percent(f32::from(auto.threshold)));
    let text = |en: &'static str, tr: &'static str| t(en, tr).to_owned();
    if elevated
        && auto.enabled
        && let Some(left) = paused_left
    {
        return (text("Paused", "Duraklatıldı"), resumes_in(left));
    }
    match (elevated, auto.enabled, auto.threshold_enabled, auto.interval_enabled) {
        (false, ..) => (
            text("Needs admin", "Yetki gerekli"),
            text("Runs with administrator rights", "Yönetici yetkisiyle çalışır"),
        ),
        (_, false, ..) => (text("Off", "Kapalı"), text("Turn it on in Settings", "Ayarlardan açılabilir")),
        (_, true, true, true) => (threshold, format!("{} {interval}", t("and", "ve"))),
        (_, true, true, false) => (threshold, text("Interval off", "Aralık kapalı")),
        (_, true, false, true) => (capitalize(&interval), text("Threshold off", "Eşik kapalı")),
        (_, true, false, false) => {
            (text("No rules", "Kural yok"), text("Pick a threshold or interval", "Eşik ya da aralık seçin"))
        }
    }
}

/// Seçicideki satırlar: arama metnine uyan ve henüz hariç tutulmamış uygulamalar.
fn push_apps(app: &AppWindow, state: &State) {
    let filter = state.app_filter.trim().to_lowercase();
    let rows: Vec<AppRow> = state
        .apps
        .iter()
        .filter(|a| !state.config.is_process_excluded(&a.name) && a.name.to_lowercase().contains(&filter))
        .map(|a| AppRow {
            name: a.name.as_str().into(),
            memory: if a.working_set > 0 { format::bytes(a.working_set) } else { "–".to_owned() }.into(),
            detail: match (a.processes, i18n::turkish()) {
                (n, true) => format!("{n} süreç"),
                (1, false) => "1 process".to_owned(),
                (n, false) => format!("{n} processes"),
            }
            .into(),
        })
        .collect();
    app.global::<Bridge>().set_apps(model(rows));
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Ayar değişikliği: bellekte hemen uygula, diske kısa gecikmeyle yaz (kaydırıcı sürüklenirken
/// her adımda dosya yazılmasın), sonra tepsi sürecine yeniden okumasını söyle.
fn update(app: &AppWindow, state: &Shared, change: impl FnOnce(&mut Config)) {
    let mut s = state.borrow_mut();
    // Save timer not running → refresh from file first (external changes)
    if !s.save_timer.running()
        && let Some(loaded) = Config::load_if_valid(Config::path())
    {
        s.config = loaded;
    }
    change(&mut s.config);
    s.config = s.config.clone().normalized();
    push_settings(app, &s.config);
    refresh_auto(app, &s);
    let state_for_save = state.clone();
    s.save_timer.start(TimerMode::SingleShot, SAVE_DELAY, move || {
        if state_for_save.borrow().config.save().is_ok() {
            ipc::post(ipc::MSG_RELOAD);
        }
    });
}

fn wire(app: &AppWindow, state: &Shared) {
    let bridge = app.global::<Bridge>();

    bridge.on_clean({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(app) = weak.upgrade() else { return };
            let bridge = app.global::<Bridge>();
            if bridge.get_busy() {
                return;
            }
            bridge.set_busy(true);
            let mask = state.borrow().config.manual_mask();
            let weak = weak.clone();
            let cleaner = std::thread::spawn(move || {
                let outcome = match memory::clean(mask, Source::Manual) {
                    Ok(report) => {
                        let entry = Entry::from(&report);
                        // Tepsi süreci kaydın bir dakika sonrasını ölçer; pencere kapansa da.
                        let written = if history::append(&entry).is_ok() { entry.unix_time as usize } else { 0 };
                        ipc::post_with(ipc::MSG_CLEANED, written);
                        let mut detail = entry.detail();
                        let failed = report.failures().count();
                        if failed > 0 {
                            let _ = write!(detail, " · {failed} {}", t("region(s) failed", "bölge başarısız"));
                        }
                        Ok((entry.title(), detail))
                    }
                    Err(error) => Err(error.to_string()),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(app) = weak.upgrade() else { return };
                    let bridge = app.global::<Bridge>();
                    bridge.set_busy(false);
                    let (title, detail, tone) = match outcome {
                        Ok((title, detail)) => (title, detail, 1),
                        Err(error) => (t("Nothing was cleaned", "Temizlik yapılmadı").to_owned(), error, 2),
                    };
                    bridge.set_result_title(title.into());
                    bridge.set_result_detail(detail.into());
                    bridge.set_result_tone(tone);
                });
            });
            state.borrow_mut().cleaner = Some(cleaner);
        }
    });

    bridge.on_request_elevation(|| {
        // Yeni örnek eski tepsi sürecini kapatıp kendi penceresini açar.
        if launch::relaunch_elevated("--replace", false).is_some() {
            let _ = slint::quit_event_loop();
        }
    });

    bridge.on_set_profile({
        let weak = app.as_weak();
        let state = state.clone();
        move |index| {
            let Some(app) = weak.upgrade() else { return };
            update(&app, &state, |c| c.profile = if index == 1 { Profile::Deep } else { Profile::Standard });
        }
    });

    bridge.on_set_region({
        let weak = app.as_weak();
        let state = state.clone();
        move |bit, on| {
            let Some(app) = weak.upgrade() else { return };
            let Some(region) = Region::ORDER.into_iter().find(|r| r.bit() == bit as u32) else { return };
            let next = state.borrow().config.standard_mask().with(region, on);
            if next.is_empty() {
                // Son bölge kapatılamaz; anahtarı eski hâline döndür.
                push_settings(&app, &state.borrow().config);
                return;
            }
            update(&app, &state, |c| c.regions = next.0);
        }
    });

    bridge.on_set_flag({
        let weak = app.as_weak();
        let state = state.clone();
        move |key, on| {
            let Some(app) = weak.upgrade() else { return };
            match key.as_str() {
                "auto" => update(&app, &state, |c| c.auto.enabled = on),
                "threshold" => update(&app, &state, |c| c.auto.threshold_enabled = on),
                "interval" => update(&app, &state, |c| c.auto.interval_enabled = on),
                "disruptive" => update(&app, &state, |c| c.auto.include_disruptive = on),
                "notify" => update(&app, &state, |c| c.notify = on),
                "on-top" => update(&app, &state, |c| c.always_on_top = on),
                "auto-update" => update(&app, &state, |c| c.auto_update = on),
                "hotkey" => {
                    app.global::<Bridge>().set_hotkey_error(SharedString::new());
                    update(&app, &state, |c| c.hotkey.enabled = on);
                }
                "startup" => set_startup(&app, on),
                _ => {}
            }
        }
    });

    bridge.on_set_number({
        let weak = app.as_weak();
        let state = state.clone();
        move |key, value| {
            let Some(app) = weak.upgrade() else { return };
            let value = value.max(0) as u32;
            match key.as_str() {
                "threshold" => update(&app, &state, |c| c.auto.threshold = value.min(100) as u8),
                "interval" => update(&app, &state, |c| c.auto.interval_minutes = value),
                "warning" => update(&app, &state, |c| c.tray.warning = value.min(100) as u8),
                "danger" => update(&app, &state, |c| c.tray.danger = value.min(100) as u8),
                "middle-click" => {
                    let action = match value {
                        0 => ClickAction::Clean,
                        1 => ClickAction::Window,
                        _ => ClickAction::Nothing,
                    };
                    update(&app, &state, |c| c.tray.middle_click = action);
                }
                "language" => {
                    let language = if value == 1 { Language::Tr } else { Language::En };
                    update(&app, &state, |c| c.language = language);
                    apply_language(&app, &state);
                }
                _ => {}
            }
        }
    });

    bridge.on_hotkey_captured({
        let weak = app.as_weak();
        let state = state.clone();
        move |text, ctrl, alt, shift, win| {
            let Some(app) = weak.upgrade() else { return false };
            let bridge = app.global::<Bridge>();
            let Some(key) = virtual_key(&text) else { return false };
            let modifiers = [
                (ctrl, config::MOD_CONTROL),
                (alt, config::MOD_ALT),
                (shift, config::MOD_SHIFT),
                (win, config::MOD_WIN),
            ]
            .iter()
            .filter(|(on, _)| *on)
            .fold(0, |acc, (_, bit)| acc | bit);
            if modifiers == 0 {
                bridge.set_hotkey_error(
                    t(
                        "Add a modifier: Ctrl, Alt, Shift or Win",
                        "En az bir değiştirici gerekli: Ctrl, Alt, Shift ya da Win",
                    )
                    .into(),
                );
                return false;
            }
            let hotkey = Hotkey { enabled: true, modifiers, key };
            let current = state.borrow().config.hotkey;
            if (hotkey.modifiers, hotkey.key) != (current.modifiers, current.key) && !hotkey_available(hotkey) {
                let message = if i18n::turkish() {
                    format!("{} başka bir uygulamada kullanılıyor", hotkey.label())
                } else {
                    format!("{} is used by another app", hotkey.label())
                };
                bridge.set_hotkey_error(message.into());
                return true;
            }
            bridge.set_hotkey_error(SharedString::new());
            update(&app, &state, |c| c.hotkey = hotkey);
            true
        }
    });

    bridge.on_open_data_folder(|| {
        let _ = std::process::Command::new("explorer.exe").arg(config::data_dir()).spawn();
    });

    bridge.on_add_excluded_process({
        let weak = app.as_weak();
        let state = state.clone();
        move |name| {
            let Some(app) = weak.upgrade() else { return };
            let name = name.trim();
            if name.is_empty() {
                return;
            }
            let name_lower = name.to_lowercase();
            update(&app, &state, |c| {
                if !c.excluded_processes.iter().any(|p| p.to_lowercase() == name_lower) {
                    c.excluded_processes.push(name.to_string());
                }
            });
            push_apps(&app, &state.borrow());
        }
    });

    bridge.on_remove_excluded_process({
        let weak = app.as_weak();
        let state = state.clone();
        move |index| {
            let Some(app) = weak.upgrade() else { return };
            update(&app, &state, |c| {
                if (index as usize) < c.excluded_processes.len() {
                    c.excluded_processes.remove(index as usize);
                }
            });
            push_apps(&app, &state.borrow());
        }
    });

    bridge.on_refresh_apps({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(app) = weak.upgrade() else { return };
            let mut s = state.borrow_mut();
            s.apps = apps::running();
            s.app_filter.clear();
            push_apps(&app, &s);
        }
    });

    bridge.on_filter_apps({
        let weak = app.as_weak();
        let state = state.clone();
        move |text| {
            let Some(app) = weak.upgrade() else { return };
            let mut s = state.borrow_mut();
            text.as_str().clone_into(&mut s.app_filter);
            push_apps(&app, &s);
        }
    });

    bridge.on_set_paused({
        let weak = app.as_weak();
        let state = state.clone();
        move |on| {
            if !ipc::post_with(ipc::MSG_PAUSE, usize::from(on)) {
                return;
            }
            // Tepsi süreci mesajı birazdan işler; düğme bir saniyelik zamanlayıcıyı beklemesin.
            let weak = weak.clone();
            let state = state.clone();
            Timer::single_shot(Duration::from_millis(120), move || {
                if let Some(app) = weak.upgrade() {
                    refresh_auto(&app, &state.borrow());
                }
            });
        }
    });
}

/// Slint tuş metnini sanal tuş koduna çevirir: A–Z, 0–9, F1–F24.
fn virtual_key(text: &str) -> Option<u32> {
    use slint::platform::Key;
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if c.is_ascii_alphanumeric() {
        return Some(c.to_ascii_uppercase() as u32);
    }
    const F_KEYS: [Key; 24] = [
        Key::F1,
        Key::F2,
        Key::F3,
        Key::F4,
        Key::F5,
        Key::F6,
        Key::F7,
        Key::F8,
        Key::F9,
        Key::F10,
        Key::F11,
        Key::F12,
        Key::F13,
        Key::F14,
        Key::F15,
        Key::F16,
        Key::F17,
        Key::F18,
        Key::F19,
        Key::F20,
        Key::F21,
        Key::F22,
        Key::F23,
        Key::F24,
    ];
    F_KEYS.iter().position(|k| char::from(*k) == c).map(|i| 0x70 + i as u32)
}

/// Kısayolu kısa süreliğine kaydedip bırakarak boşta olup olmadığını sınar.
fn hotkey_available(hotkey: Hotkey) -> bool {
    const PROBE_ID: i32 = 0x5EC1;
    // SAFETY: İş parçacığına bağlı (pencere yok) geçici kayıt; hemen geri alınıyor.
    unsafe {
        let ok = RegisterHotKey(std::ptr::null_mut(), PROBE_ID, hotkey.modifiers | MOD_NOREPEAT, hotkey.key) != 0;
        if ok {
            UnregisterHotKey(std::ptr::null_mut(), PROBE_ID);
        }
        ok
    }
}

fn load_startup_state(app: &AppWindow) {
    let bridge = app.global::<Bridge>();
    bridge.set_startup_busy(true);
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let exists = launch::task_exists();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            let bridge = app.global::<Bridge>();
            bridge.set_startup(exists);
            bridge.set_startup_busy(false);
        });
    });
}

fn set_startup(app: &AppWindow, on: bool) {
    let bridge = app.global::<Bridge>();
    bridge.set_startup_busy(true);
    bridge.set_startup(on);
    bridge.set_startup_error(SharedString::new());
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let result = if on { launch::install_task() } else { launch::remove_task() };
        let exists = launch::task_exists();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            let bridge = app.global::<Bridge>();
            bridge.set_startup(exists);
            bridge.set_startup_busy(false);
            if let Err(error) = result {
                let error = if error.is_empty() {
                    t("Could not register the task", "Görev kaydedilemedi").to_owned()
                } else {
                    error
                };
                bridge.set_startup_error(error.into());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spark_paths_anchor_newest_sample_at_right_edge() {
        let samples: VecDeque<f32> = [50.0, 60.0].into_iter().collect();
        // aspect 1,19 → viewbox 119 birim, örnek başına 1 birim.
        let (line, fill) = spark_paths(&samples, 1.19);
        assert!(line.starts_with("M 118.0 50.00 L 119.0 40.00"));
        assert!(fill.ends_with("L 119.0 100 L 118.0 100 Z"));
        assert_eq!(spark_paths(&VecDeque::new(), 1.19).0, "");
        let single: VecDeque<f32> = [30.0].into_iter().collect();
        assert_eq!(spark_paths(&single, 1.19), (String::new(), String::new()));
    }

    #[test]
    fn virtual_keys_cover_letters_digits_and_function_keys() {
        use slint::platform::Key;
        assert_eq!(virtual_key("m"), Some(0x4D));
        assert_eq!(virtual_key("7"), Some(0x37));
        assert_eq!(virtual_key(&String::from(char::from(Key::F1))), Some(0x70));
        assert_eq!(virtual_key(&String::from(char::from(Key::F24))), Some(0x87));
        assert_eq!(virtual_key(&String::from(char::from(Key::Control))), None);
        assert_eq!(virtual_key("ab"), None);
    }

    #[test]
    fn auto_summary_describes_each_rule_combination() {
        let mut config = Config::default();
        assert_eq!(auto_summary(&config, true, None), ("Threshold 90%".into(), "Interval off".into()));
        assert_eq!(auto_summary(&config, true, Some(61)), ("Paused".into(), "Resumes in 2 min".into()));
        assert_eq!(auto_summary(&config, false, Some(61)).0, "Needs admin");
        config.auto.threshold_enabled = false;
        config.auto.interval_enabled = true;
        assert_eq!(auto_summary(&config, true, None).0, "Every 30 min");
        config.auto.enabled = false;
        assert_eq!(auto_summary(&config, true, None).0, "Off");
        assert_eq!(auto_summary(&config, true, Some(61)).0, "Off", "kapalıyken duraklatma gösterilmez");
        assert_eq!(auto_summary(&config, false, None).0, "Needs admin");
    }
}
