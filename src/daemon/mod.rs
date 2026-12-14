//! Tepsi süreci: canlı simge, otomatik temizlik, kısayol, menü ve pencere sürecinin sahibi.
//!
//! Tek iş parçacıklı Win32 mesaj döngüsü; temizlik ayrı iş parçacığında koşar ve sonucu
//! `MSG_CLEAN_DONE` ile geri gönderir, böylece simge ve menü hiç donmaz.

mod tray;

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetMessageW, KillTimer, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetCoalescableTimer,
    SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    TranslateMessage, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_HOTKEY,
    WM_MBUTTONUP, WM_NULL, WM_SETTINGCHANGE, WM_THEMECHANGED, WM_TIMER, WNDCLASSEXW,
};

use crate::autoclean::{self, Trigger};
use crate::config::{ClickAction, Config, Profile};
use crate::format;
use crate::history::{self, Entry, FollowUp};
use crate::i18n::t;
use crate::install;
use crate::ipc;
use crate::launch::{self, Child};
use crate::memory::{self, CleanError, Mask, Report, Snapshot, Source};
use crate::sys::{self, wide};
use crate::update;

use tray::Tray;

const TIMER_ID: usize = 1;
const HOTKEY_ID: i32 = 1;
const MSG_TRAY: u32 = WM_APP + 10;
const MSG_CLEAN_DONE: u32 = WM_APP + 11;
/// wparam: kurulan yapı numarası (0: güncelleme yok ya da başarısız).
const MSG_UPDATE_DONE: u32 = WM_APP + 12;
/// İlk güncelleme denetimi açılıştan sonra (ağ ve oturum otursun), sonra altı saatte bir.
const UPDATE_FIRST_SECS: u64 = 60;
const UPDATE_EVERY_SECS: u64 = 6 * 3600;
const NIN_SELECT: u32 = 0x400;
const NIN_KEYSELECT: u32 = 0x401;

const CMD_OPEN: u32 = 1;
const CMD_CLEAN_STANDARD: u32 = 2;
const CMD_CLEAN_DEEP: u32 = 3;
const CMD_AUTO: u32 = 4;
const CMD_ELEVATE: u32 = 5;
const CMD_EXIT: u32 = 6;
const CMD_PAUSE: u32 = 7;

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct Daemon {
    hwnd: HWND,
    elevated: bool,
    config: Config,
    tray: Tray,
    auto: autoclean::State,
    cleaning: bool,
    window: Option<Child>,
    /// Pencerenin grafiği boş başlamasın diye paylaşılan son iki dakika.
    samples: Option<ipc::Samples>,
    updating: bool,
    next_update_check: u64,
    /// Kısayol kaydı başarısız; aynı uyarı her ayar kaydında yinelenmesin.
    hotkey_failed: bool,
    /// Son temizlikten bir dakika sonra yük ölçülüp geçmişe eklenecek.
    follow_up: Option<FollowUp>,
}

struct Done {
    result: Result<Report, CleanError>,
    trigger: Option<Trigger>,
}

thread_local! {
    static DAEMON: RefCell<Option<Daemon>> = const { RefCell::new(None) };
}

/// Durum ödünç alınmışsa (modal menü döngüsünde yeniden giriş) çağrıyı atlar.
fn with<R>(f: impl FnOnce(&mut Daemon) -> R) -> Option<R> {
    DAEMON.with(|cell| cell.try_borrow_mut().ok().and_then(|mut d| d.as_mut().map(f)))
}

/// Tek örnek kilidi. `replace` ise mevcut örneğe çıkmasını söyler ve yerini alır.
struct InstanceLock(HANDLE);

impl InstanceLock {
    fn acquire(replace: bool) -> Option<Self> {
        let name = wide("Local\\memrust.Daemon");
        // SAFETY: Ad NUL ile bitiyor.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: Geçerli mutex tutamacı.
        let mut wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_TIMEOUT && replace {
            ipc::post(ipc::MSG_QUIT);
            // SAFETY: Aynı tutamaç; eski örnek çıkınca mutex terk edilmiş olur.
            wait = unsafe { WaitForSingleObject(handle, 5000) };
        }
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(Self(handle))
        } else {
            // SAFETY: Sahip olunmayan tutamaç kapatılıyor.
            unsafe { CloseHandle(handle) };
            None
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // SAFETY: Mutex bu iş parçacığına ait.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// Tepsi sürecinin başlangıç seçenekleri (komut satırından).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Start {
    pub show_window: bool,
    /// Çalışan örneğe çıkmasını söyle ve yerini al.
    pub replace: bool,
    /// Otomatik güncellemeden sonra açıldı: bildirim göster.
    pub updated: bool,
    /// Kurulumda "oturum açılınca başlat" seçildi: görevi kaydet.
    pub enable_startup: bool,
}

/// Tepsi sürecini çalıştırır. Başka bir örnek zaten çalışıyorsa `false` döner.
pub fn run(start: Start) -> bool {
    let Some(_lock) = InstanceLock::acquire(start.replace) else { return false };
    memory::prepare();
    allow_dark_menus();

    let hwnd = create_window();
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: Kayıtlı mesaj adı NUL ile bitiyor.
    let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
    TASKBAR_CREATED.store(taskbar_created, Ordering::Relaxed);
    // Yükseltilmiş süreç, düşük bütünlüklü Gezgin, başlatıcı ve kurulumdan gelen mesajları da almalı.
    // SAFETY: Geçerli pencere; filtre yalnız bu mesajlar için açılıyor.
    unsafe {
        ChangeWindowMessageFilterEx(hwnd, ipc::MSG_SHOW, MSGFLT_ALLOW, std::ptr::null_mut());
        // Kurulum/kaldırma ve yükseltilmiş yeniden başlatma eski örneği kapatabilsin.
        ChangeWindowMessageFilterEx(hwnd, ipc::MSG_QUIT, MSGFLT_ALLOW, std::ptr::null_mut());
        ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, std::ptr::null_mut());
    }

    let elevated = sys::is_elevated();
    let mut daemon = Daemon {
        hwnd,
        elevated,
        config: Config::load_applying_language(),
        tray: Tray::new(hwnd, MSG_TRAY),
        auto: autoclean::State::new(sys::uptime_secs()),
        cleaning: false,
        window: None,
        samples: ipc::Samples::create(),
        updating: false,
        next_update_check: sys::uptime_secs() + UPDATE_FIRST_SECS,
        hotkey_failed: false,
        follow_up: None,
    };
    let hotkey_ok = daemon.register_hotkey();
    // Pencere eşlemeyi açık tutmuşsa önceki örneğin duraklatması kalmış olabilir.
    if let Some(samples) = &daemon.samples {
        samples.set_paused_until(0);
    }
    daemon.tray.add();
    if start.updated {
        let body = format!("{} {}", t("Now running build", "Çalışan yapı:"), update::current_build());
        daemon.tray.notify(t("memrust updated", "memrust güncellendi"), &body);
    }
    // Bildirim ancak simge eklendikten sonra gösterilebilir.
    daemon.report_hotkey(hotkey_ok);
    daemon.tick();
    if start.show_window {
        daemon.show_window();
    }
    DAEMON.with(|cell| *cell.borrow_mut() = Some(daemon));

    update::cleanup();
    install::refresh_registration();
    if elevated {
        let enable_startup = start.enable_startup;
        // Görevi kurulumda seçildiyse kaydet; varsa exe taşınmış olabilir diye yolunu tazele.
        // Açılışı geciktirmesin diye arka planda.
        std::thread::spawn(move || {
            if enable_startup || launch::task_exists() {
                let _ = launch::install_task();
            }
        });
    }

    // SAFETY: Geçerli pencere için saniyelik zamanlayıcı ve standart mesaj döngüsü.
    unsafe {
        // Gecikme toleransı: sistem uyanmaları birleştirebilir, boşta güç tüketimi düşer.
        SetCoalescableTimer(hwnd, TIMER_ID, 1000, None, 250);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    DAEMON.with(|cell| cell.borrow_mut().take());
    true
}

fn create_window() -> HWND {
    let class = wide(ipc::DAEMON_CLASS);
    // SAFETY: Sınıf ve pencere bu modülün yordamıyla kaydediliyor; adlar NUL ile bitiyor.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            0,
            class.as_ptr(),
            wide("memrust").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    }
}

/// Bağlam menüsünü sistem koyu temasına uydurur (uxtheme sıra numaralı API'leri).
fn allow_dark_menus() {
    // SAFETY: Sıra numaraları Windows 10 1903+ uxtheme'de sabit; yoksa çağrı atlanır.
    unsafe {
        let lib = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if lib.is_null() {
            return;
        }
        if let Some(set_mode) = GetProcAddress(lib, 135usize as *const u8) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
            set_mode(1); // AllowDark: sistem uygulama temasını izle
        }
        if let Some(flush) = GetProcAddress(lib, 136usize as *const u8) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
            flush();
        }
    }
}

impl Daemon {
    fn tick(&mut self) {
        let snapshot = if self.elevated { Snapshot::full() } else { Snapshot::quick() };
        let load = snapshot.load();
        let tip = self.tooltip(&snapshot);
        self.tray.update(load, &self.config.tray, &tip);
        if let Some(samples) = &self.samples {
            samples.push(load);
        }
        if !self.cleaning
            && let Some(follow_up) = self.follow_up
        {
            let now_ms = sys::uptime_ms();
            if now_ms >= follow_up.due_ms {
                self.follow_up = None;
                let _ = history::record_follow_up(follow_up, now_ms, load);
            }
        }

        if self.elevated
            && !self.cleaning
            && let Some(trigger) = self.auto.decide(&self.config.auto, sys::uptime_secs(), load)
        {
            let mask = self.config.auto_mask();
            if !mask.is_empty() {
                self.start_clean(mask, Source::Auto, Some(trigger));
            }
        }

        let now = sys::uptime_secs();
        if self.config.auto_update && !self.updating && update::current_build() > 0 && now >= self.next_update_check {
            self.check_update(now);
        }
    }

    /// Arka planda yeni sürümü denetler ve kurar; sonuç MSG_UPDATE_DONE ile gelir.
    fn check_update(&mut self, now: u64) {
        self.updating = true;
        self.next_update_check = now + UPDATE_EVERY_SECS;
        // Önceki güncellemenin `.old` dosyası açılışta hâlâ kilitli olabilir; burada tekrar dene.
        update::cleanup();
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || {
            let current = update::current_build();
            let installed = match update::latest() {
                Ok(Some(release)) if release.build > current => {
                    update::install(&release).map(|()| release.build).unwrap_or(0)
                }
                _ => 0,
            };
            // SAFETY: Pencere ana iş parçacığında yaşıyor; yalnız sayı taşınıyor.
            unsafe { PostMessageW(hwnd as HWND, MSG_UPDATE_DONE, installed as WPARAM, 0) };
        });
    }

    fn finish_update(&mut self, build: u32) {
        self.updating = false;
        if build == 0 {
            return;
        }
        // Yeni exe yerinde: onu başlat; o `--replace` ile bu örneğe çıkmasını söyler ve
        // bildirimi kendi simgesinden gösterir (bu simge birazdan kalkacak).
        let _ = Child::spawn("--replace --tray --updated");
    }

    fn tooltip(&self, s: &Snapshot) -> String {
        let mut tip = format!(
            "memrust · {}\n{} / {} {}",
            format::percent(s.load()),
            format::bytes(s.used()),
            format::bytes(s.total),
            t("in use", "kullanımda")
        );
        if let Some(lists) = s.lists {
            tip.push_str(&format!("\n{} {}", t("Cache", "Önbellek"), format::bytes(lists.standby)));
        }
        tip.push_str(&format!(" · {} {}", t("Virtual", "Sanal"), format::percent(s.commit_load())));
        if self.config.auto.enabled
            && let Some(left) = self.auto.pause_left(sys::uptime_secs())
        {
            tip.push_str(&format!(
                "\n{} · {}",
                t("Auto clean paused", "Otomatik temizlik duraklatıldı"),
                minutes_left(left)
            ));
        }
        if self.cleaning {
            tip.push_str(t("\nCleaning…", "\nTemizleniyor…"));
        }
        tip
    }

    fn start_clean(&mut self, mask: Mask, source: Source, trigger: Option<Trigger>) {
        if self.cleaning {
            return;
        }
        self.cleaning = true;
        let hwnd = self.hwnd as isize;
        std::thread::spawn(move || {
            let done = Box::new(Done { result: memory::clean(mask, source), trigger });
            // SAFETY: Pencere ana iş parçacığında yaşıyor; kutu MSG_CLEAN_DONE'da geri alınıyor.
            let posted = unsafe { PostMessageW(hwnd as HWND, MSG_CLEAN_DONE, 0, Box::into_raw(done) as LPARAM) };
            debug_assert!(posted != 0);
        });
    }

    fn finish(&mut self, done: Done) {
        self.cleaning = false;
        match done.result {
            Ok(report) => {
                let entry = Entry::from(&report);
                if history::append(&entry).is_ok() {
                    self.follow_up = Some(FollowUp::after(&entry, sys::uptime_ms()));
                }
                let now = sys::uptime_secs();
                self.auto.record_clean(now);
                let released_percent = report.released() as f32 * 100.0 / report.before.total.max(1) as f32;
                if done.trigger == Some(Trigger::Threshold) {
                    self.auto.record_threshold_result(now, released_percent);
                }
                let futile_auto = report.source == Source::Auto && released_percent < autoclean::FUTILE_PERCENT;
                if self.config.notify && !futile_auto {
                    let label = match done.trigger {
                        Some(trigger) => self.trigger_label(trigger),
                        None => entry.depth_label().to_owned(),
                    };
                    let mut body = format!("{label} · {}", entry.detail());
                    let failed = report.failures().count();
                    if failed > 0 {
                        body.push_str(&format!(" · {failed} {}", t("region(s) failed", "bölge başarısız")));
                    }
                    self.tray.notify(&entry.title(), &body);
                }
            }
            Err(CleanError::Busy) => {}
            Err(error) => self.tray.notify(t("Nothing was cleaned", "Temizlik yapılmadı"), &error.to_string()),
        }
        self.tray.invalidate();
        self.tick();
    }

    fn trigger_label(&self, trigger: Trigger) -> String {
        match trigger {
            Trigger::Threshold => {
                format!("{} {}", t("Threshold", "Eşik"), format::percent(f32::from(self.config.auto.threshold)))
            }
            Trigger::Interval => {
                format!("{} {} {}", t("Every", "Her"), self.config.auto.interval_minutes, t("min", "dk"))
            }
        }
    }

    fn show_window(&mut self) {
        if let Some(child) = &self.window
            && child.alive()
        {
            child.focus();
            return;
        }
        self.window = Child::spawn("--window");
    }

    fn reload(&mut self) {
        self.config = Config::load_applying_language();
        if !self.config.auto.enabled && self.auto.pause_left(sys::uptime_secs()).is_some() {
            self.set_paused(false);
        }
        let hotkey_ok = self.register_hotkey();
        self.report_hotkey(hotkey_ok);
        self.tray.invalidate();
        self.tick();
    }

    /// Kısayol kapalıysa ya da kaydedildiyse `true`.
    fn register_hotkey(&mut self) -> bool {
        let hotkey = self.config.hotkey;
        // SAFETY: Bu pencereye ait kısayol kimliği.
        unsafe {
            UnregisterHotKey(self.hwnd, HOTKEY_ID);
            !hotkey.enabled || RegisterHotKey(self.hwnd, HOTKEY_ID, hotkey.modifiers | MOD_NOREPEAT, hotkey.key) != 0
        }
    }

    fn report_hotkey(&mut self, ok: bool) {
        if !ok && !self.hotkey_failed {
            self.tray.notify(
                t("Hotkey unavailable", "Kısayol kullanılamıyor"),
                t(
                    "Another app is using it. Pick another in settings.",
                    "Başka bir uygulama kullanıyor. Ayarlardan değiştirin.",
                ),
            );
        }
        self.hotkey_failed = !ok;
    }

    fn toggle_auto(&mut self) {
        self.config.auto.enabled = !self.config.auto.enabled;
        let _ = self.config.save();
        // Yeniden açılan otomatik temizlik eski duraklatmayı taşımasın.
        self.set_paused(false);
    }

    /// Otomatik temizliği `PAUSE_SECS` boyunca durdurur ya da hemen sürdürür.
    /// Bitiş zamanı pencere de görsün diye paylaşılan eşlemeye yazılır.
    fn set_paused(&mut self, on: bool) {
        let now = sys::uptime_secs();
        // Otomatik temizlik yalnız yönetici yetkisiyle ve açıkken çalışır; başka durumda duraklatılacak bir şey yok.
        if on && self.elevated && self.config.auto.enabled {
            self.auto.pause(now);
        } else {
            self.auto.resume();
        }
        if let Some(samples) = &self.samples {
            samples.set_paused_until(self.auto.pause_left(now).map_or(0, |left| sys::unix_now() + left));
        }
        self.tick();
    }

    fn shutdown(&mut self) {
        self.tray.remove();
        if let Some(window) = self.window.take() {
            window.close();
        }
    }
}

struct MenuModel {
    elevated: bool,
    cleaning: bool,
    auto: bool,
    paused_left: Option<u64>,
    profile: Profile,
    hotkey: Option<String>,
}

fn show_menu(hwnd: HWND, x: i32, y: i32) {
    let Some(model) = with(|d| MenuModel {
        elevated: d.elevated,
        cleaning: d.cleaning,
        auto: d.config.auto.enabled,
        paused_left: d.auto.pause_left(sys::uptime_secs()),
        profile: d.config.profile,
        hotkey: d.config.hotkey.enabled.then(|| d.config.hotkey.label()),
    }) else {
        return;
    };
    let clean_flags = if model.elevated && !model.cleaning { MF_STRING } else { MF_STRING | MF_GRAYED };
    let shortcut = |profile: Profile| match (&model.hotkey, model.profile == profile) {
        (Some(label), true) => format!("\t{label}"),
        _ => String::new(),
    };
    let (standard, deep) = if model.cleaning {
        (t("Cleaning…", "Temizleniyor…").to_owned(), t("Deep clean", "Derin temizlik").to_owned())
    } else {
        (
            format!("{}{}", t("Standard clean", "Standart temizlik"), shortcut(Profile::Standard)),
            format!("{}{}", t("Deep clean", "Derin temizlik"), shortcut(Profile::Deep)),
        )
    };

    // SAFETY: Menü burada oluşturulup aynı işlevde yok ediliyor; dizeler çağrı boyunca yaşıyor.
    let command = unsafe {
        let menu = CreatePopupMenu();
        let item = |flags: u32, id: u32, text: &str| {
            AppendMenuW(menu, flags, id as usize, wide(text).as_ptr());
        };
        item(MF_STRING, CMD_OPEN, t("Open memrust", "memrust'ı aç"));
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        item(clean_flags, CMD_CLEAN_STANDARD, &standard);
        item(clean_flags, CMD_CLEAN_DEEP, &deep);
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        item(
            MF_STRING | if model.auto { MF_CHECKED } else { 0 },
            CMD_AUTO,
            t("Automatic cleaning", "Otomatik temizlik"),
        );
        // Otomatik temizlik yalnız yönetici yetkisiyle çalışır; kapalıyken duraklatılacak bir şey yok.
        let pause_flags = if model.auto && model.elevated { MF_STRING } else { MF_STRING | MF_GRAYED };
        match model.paused_left.filter(|_| model.auto) {
            Some(left) => item(
                pause_flags,
                CMD_PAUSE,
                &format!("{} · {}", t("Resume automatic cleaning", "Otomatik temizliği sürdür"), minutes_left(left)),
            ),
            None => item(pause_flags, CMD_PAUSE, t("Pause for 30 minutes", "30 dakika duraklat")),
        }
        if !model.elevated {
            item(MF_STRING, CMD_ELEVATE, t("Restart as administrator", "Yönetici olarak yeniden başlat"));
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        item(MF_STRING, CMD_EXIT, t("Exit", "Çıkış"));
        SetMenuDefaultItem(menu, CMD_OPEN, 0);

        // Menünün dışına tıklanınca kapanması için pencere ön planda olmalı.
        SetForegroundWindow(hwnd);
        let command =
            TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, x, y, hwnd, std::ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        command as u32
    };
    run_command(hwnd, command);
}

fn run_command(hwnd: HWND, command: u32) {
    match command {
        CMD_OPEN => {
            with(Daemon::show_window);
        }
        CMD_CLEAN_STANDARD => {
            with(|d| d.start_clean(d.config.standard_mask(), Source::Manual, None));
        }
        CMD_CLEAN_DEEP => {
            with(|d| d.start_clean(Mask::ALL, Source::Manual, None));
        }
        CMD_AUTO => {
            with(Daemon::toggle_auto);
        }
        CMD_PAUSE => {
            with(|d| d.set_paused(d.auto.pause_left(sys::uptime_secs()).is_none()));
        }
        CMD_ELEVATE => {
            // Yeni örnek `--replace` ile gelip bu örneğe çıkmasını söyler; reddedilirse bir şey değişmez.
            launch::relaunch_elevated("--replace", false);
        }
        CMD_EXIT => {
            // SAFETY: Kendi penceremiz.
            unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

/// "24 min left": kalan süre yukarı yuvarlanır, son dakikada da 1 görünür.
fn minutes_left(secs: u64) -> String {
    format!("{} {}", secs.div_ceil(60), t("min left", "dk kaldı"))
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wparam == TIMER_ID => {
            with(Daemon::tick);
        }
        MSG_TRAY => match (lparam & 0xFFFF) as u32 {
            NIN_SELECT | NIN_KEYSELECT => {
                with(Daemon::show_window);
            }
            WM_MBUTTONUP => {
                with(|d| match d.config.tray.middle_click {
                    ClickAction::Clean => d.start_clean(d.config.manual_mask(), Source::Manual, None),
                    ClickAction::Window => d.show_window(),
                    ClickAction::Nothing => {}
                });
            }
            WM_CONTEXTMENU => {
                let x = (wparam & 0xFFFF) as i16 as i32;
                let y = ((wparam >> 16) & 0xFFFF) as i16 as i32;
                show_menu(hwnd, x, y);
            }
            _ => {}
        },
        MSG_UPDATE_DONE => {
            with(|d| d.finish_update(wparam as u32));
        }
        MSG_CLEAN_DONE => {
            // SAFETY: İşaretçi start_clean'de Box::into_raw ile üretildi ve bir kez geri alınıyor.
            let done = unsafe { Box::from_raw(lparam as *mut Done) };
            with(|d| d.finish(*done));
        }
        WM_HOTKEY if wparam == HOTKEY_ID as usize => {
            with(|d| d.start_clean(d.config.manual_mask(), Source::Hotkey, None));
        }
        WM_COMMAND => run_command(hwnd, (wparam & 0xFFFF) as u32),
        ipc::MSG_SHOW => {
            with(Daemon::show_window);
        }
        ipc::MSG_RELOAD => {
            with(Daemon::reload);
        }
        ipc::MSG_CLEANED => {
            with(|d| {
                d.auto.record_clean(sys::uptime_secs());
                // wparam: başka sürecin geçmişe yazdığı kaydın Unix zamanı; bir dakika sonrasını
                // pencere kapanmış olsa da bu süreç ölçer.
                if wparam != 0 {
                    d.follow_up = Some(FollowUp::for_time(wparam as u64, sys::uptime_ms()));
                }
                d.tray.invalidate();
                d.tick();
            });
        }
        ipc::MSG_PAUSE => {
            with(|d| d.set_paused(wparam != 0));
        }
        ipc::MSG_QUIT => {
            // SAFETY: Kendi penceremiz.
            unsafe { DestroyWindow(hwnd) };
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DISPLAYCHANGE => {
            with(|d| d.tray.invalidate());
        }
        WM_ENDSESSION if wparam != 0 => {
            with(Daemon::shutdown);
        }
        WM_DESTROY => {
            with(Daemon::shutdown);
            // SAFETY: Kendi zamanlayıcımız; döngüyü bitir.
            unsafe {
                KillTimer(hwnd, TIMER_ID);
                PostQuitMessage(0);
            }
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            with(|d| {
                d.tray.invalidate();
                d.tray.add();
                d.tick();
            });
        }
        // SAFETY: İşlenmeyen mesajlar varsayılan yordama.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    0
}
