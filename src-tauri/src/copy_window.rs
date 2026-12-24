//! The small window that follows a transfer. Slint draws it on a thread of its own next to
//! Tauri's event loop, so a copy needs no WebView2.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::ComponentHandle;
use tauri::AppHandle;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetCursorPos, SetForegroundWindow, WindowFromPoint, GA_ROOTOWNER,
};

use crate::jobs::{self, QueueView};
use crate::screens::{self, Screen};
use crate::texts::{self, font_for, mono_font, Strings};
use crate::ui::{ConflictTexts, CopyWindow, Labels, Stage, TransferTexts};
use crate::{log_engine, popup, settings, signals, AppState, CurrentTransferState, FilePhase};

/// Logical size, as laid out in `ui/copy.slint`: following the transfer and asking about a file.
const SIZE: (f64, f64) = (580.0, 190.0);
const ASKING_SIZE: (f64, f64) = (580.0, 420.0);

/// How long a finished transfer stays on screen.
const CLOSES_AFTER: Duration = Duration::from_millis(2500);
const REFRESH: Duration = Duration::from_millis(100);

type Task = Box<dyn FnOnce(&Follower) + Send>;

#[derive(Default)]
struct WindowThread {
    started: bool,
    /// The window could not be drawn here; the detailed screen has to do.
    failed: bool,
    tasks: Vec<Task>,
}
static THREAD: Mutex<WindowThread> = Mutex::new(WindowThread { started: false, failed: false, tasks: Vec::new() });

/// The Windows handle of the window, 0 before it was first shown.
static HANDLE: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static FOLLOWER: RefCell<Option<Follower>> = const { RefCell::new(None) };
}

fn thread_state() -> std::sync::MutexGuard<'static, WindowThread> {
    THREAD.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn has_failed() -> bool {
    thread_state().failed
}

pub fn handle() -> Option<isize> {
    Some(HANDLE.load(Ordering::Relaxed)).filter(|&handle| handle != 0)
}

/// Shows the window with its top-left corner at a physical screen point, by default the pointer.
pub fn show(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    let start = {
        let mut thread = thread_state();
        thread.tasks.push(Box::new(move |follower| follower.show(at)));
        !std::mem::replace(&mut thread.started, true)
    };
    if start {
        let (app, state) = (app.clone(), state.clone());
        std::thread::spawn(move || run_window_thread(app, state));
    } else {
        // Fails only while the thread is still starting; it looks for tasks itself then.
        let _ = slint::invoke_from_event_loop(run_tasks);
    }
}

pub fn hide() {
    add_task(|follower| follower.hide());
}

pub fn bring_to_front() {
    add_task(|follower| {
        follower.window.window().set_minimized(false);
        follower.take_foreground();
    });
}

/// Reports an error once the window is open: opening later, it would take the focus from it.
pub fn show_error(strings: &'static Strings, reason: String) {
    let report = move || {
        std::thread::spawn(move || popup::show_error(strings, &reason));
    };
    let usable = {
        let thread = thread_state();
        thread.started && !thread.failed
    };
    if usable {
        add_task(|_| slint::Timer::single_shot(Duration::ZERO, report));
    } else {
        report();
    }
}

/// For a window that exists; without one there is nothing to do.
fn add_task(task: impl FnOnce(&Follower) + Send + 'static) {
    let mut thread = thread_state();
    if thread.started && !thread.failed {
        thread.tasks.push(Box::new(task));
        drop(thread);
        let _ = slint::invoke_from_event_loop(run_tasks);
    }
}

fn run_tasks() {
    FOLLOWER.with_borrow(|follower| {
        let Some(follower) = follower else { return };
        loop {
            let tasks = std::mem::take(&mut thread_state().tasks);
            if tasks.is_empty() {
                return;
            }
            tasks.into_iter().for_each(|task| task(follower));
        }
    });
}

fn run_window_thread(app: AppHandle, state: AppState) {
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), slint::PlatformError> {
        let follower = Follower::new(app.clone(), state.clone())?;
        FOLLOWER.set(Some(follower));
        slint::invoke_from_event_loop(run_tasks).map_err(|e| e.to_string())?;
        slint::run_event_loop_until_quit()
    }));
    let reason = match ended {
        Ok(Ok(())) => "its event loop ended".to_string(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "panic".to_string(),
    };
    log_engine(&format!("copy window failed: {reason}"));
    thread_state().failed = true;
    if state.screen() == Screen::Compact {
        screens::show_details(&app, &state, None);
    }
}

struct Follower {
    window: CopyWindow,
    app: AppHandle,
    state: AppState,
    timer: slint::Timer,
    language: Cell<(&'static str, &'static Strings)>,
    /// What is left of `CLOSES_AFTER`, and when that was last updated.
    closes_in: Cell<Option<Duration>>,
    last_refresh: Cell<Instant>,
    /// The file the window asks about.
    asking_about: Cell<Option<u64>>,
    /// Where the pointer was when the window opened. The window opens around it after a click in
    /// the choice window, so only moving it shows that the user is busy here.
    resting_at: Cell<Option<(i32, i32)>>,
}

impl Follower {
    fn new(app: AppHandle, state: AppState) -> Result<Self, slint::PlatformError> {
        use winit::platform::windows::{CornerPreference, EventLoopBuilderExtWindows, WindowAttributesExtWindows};
        let mut event_loop = winit::event_loop::EventLoop::with_user_event();
        event_loop.with_any_thread(true); // the main one belongs to Tauri
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .with_winit_event_loop_builder(event_loop)
            .with_winit_window_attributes_hook(|attributes| attributes.with_corner_preference(CornerPreference::Round))
            .select()?;

        let window = CopyWindow::new()?;
        window.set_mono_font(mono_font().into());
        connect(&window, &app, &state);
        Ok(Self {
            window,
            app,
            state,
            timer: slint::Timer::default(),
            language: Cell::new(texts::for_user(&settings::Settings::default())),
            closes_in: Cell::new(None),
            last_refresh: Cell::new(Instant::now()),
            asking_about: Cell::new(None),
            resting_at: Cell::new(None),
        })
    }

    fn show(&self, at: Option<(i32, i32)>) {
        if self.state.screen() != Screen::Compact {
            return; // replaced before it was drawn
        }
        // Both may have been changed on the detailed screen.
        let settings = settings::load(&settings::path()).unwrap_or_default();
        let (language, strings) = texts::for_user(&settings);
        self.language.set((language, strings));
        let labels = labels(language, strings);
        self.window.set_text_font(font_for(&format!("{}{}", labels.pause, labels.pin), language, "Segoe UI").into());
        self.window.set_labels(labels);
        self.window.set_rtl(language == "ar");
        self.window.set_direct_io(settings.transfer.is_some_and(|transfer| transfer.direct_io));
        self.window.set_opening_details(false);

        self.closes_in.set(None);
        self.resting_at.set(pointer());
        self.refresh(&self.state.transfer_state.blocking_lock());

        let size = if self.window.get_asking() { ASKING_SIZE } else { SIZE };
        if let Some(target) = popup::target_rect(at, size) {
            self.window.window().set_position(slint::PhysicalPosition::new(target.left, target.top));
        }
        if let Err(e) = self.window.show() {
            log_engine(&format!("copy window could not be shown: {e}"));
            thread_state().failed = true;
            return screens::show_details(&self.app, &self.state, at);
        }
        self.window.window().set_minimized(false);
        self.timer.start(slint::TimerMode::Repeated, REFRESH, || {
            FOLLOWER.with_borrow(|follower| follower.iter().for_each(Follower::tick));
        });
        // The Windows window exists once the event loop has seen the request.
        slint::Timer::single_shot(Duration::ZERO, || {
            FOLLOWER.with_borrow(|follower| {
                let Some(follower) = follower else { return };
                follower.take_foreground();
                signals::announce_takeover();
                screens::hide_details(&follower.app, &follower.state);
                log_engine("copy window opened");
            });
        });
    }

    fn hide(&self) {
        self.timer.stop();
        let _ = self.window.hide();
        self.window.set_opening_details(false);
    }

    /// Whoever started or messaged this process has passed on its foreground rights.
    fn take_foreground(&self) {
        if let Some(hwnd) = popup::handle_of(self.window.window()) {
            HANDLE.store(hwnd.0 as isize, Ordering::Relaxed);
            let _ = unsafe { SetForegroundWindow(hwnd) };
            self.window.set_own_outline(!popup::draw_outline(hwnd, 0x003b_291e));
        }
    }

    fn tick(&self) {
        // Held for longer only while a finished transfer is written to the history.
        if let Ok(transfer) = self.state.transfer_state.try_lock() {
            self.refresh(&transfer);
        }
        if self.closes_in.get() == Some(Duration::ZERO) {
            jobs::close_if_idle(&self.app, &self.state);
        }
    }

    fn refresh(&self, transfer: &CurrentTransferState) {
        let (language, strings) = self.language.get();
        let (queue, canceling) = {
            let jobs = self.state.jobs();
            (jobs.view(), jobs.is_canceling())
        };
        let paused = self.state.pause_flag.load(Ordering::Relaxed);
        let stage = if canceling { Stage::Canceled } else { stage_of(transfer, paused) };

        let pointer = pointer();
        if self.resting_at.get() != pointer {
            self.resting_at.set(None);
        }
        let held = self.resting_at.get().is_none()
            && popup::handle_of(self.window.window()).zip(pointer).is_some_and(|(window, at)| is_over(window, at));
        self.window.set_held(held);

        // Failures and waiting jobs keep the window open: there is something left to see.
        let elapsed = self.last_refresh.replace(Instant::now()).elapsed();
        let closes_in = (stage == Stage::Completed && queue.count == 0 && queue.failures == 0).then(|| {
            match self.closes_in.get() {
                Some(left) if held => left,
                Some(left) => left.saturating_sub(elapsed),
                None => CLOSES_AFTER,
            }
        });
        self.closes_in.set(closes_in);

        self.window.set_pinned(self.state.is_pinned());
        self.window.set_transfer(transfer_texts(transfer, stage, &queue, closes_in, language, strings));

        let conflict = transfer.active_conflict.as_ref().filter(|_| !canceling);
        let asking_about = conflict.map(|conflict| conflict.file_id);
        if asking_about == self.asking_about.replace(asking_about) {
            return;
        }
        if let Some(conflict) = conflict {
            self.window.set_apply_to_all(false);
            self.window.set_conflict(ConflictTexts {
                name: conflict.filename.as_str().into(),
                name_font: font_for(&conflict.filename, language, "Segoe UI").into(),
                source_size: format_bytes(conflict.src_size).into(),
                source_date: format_date(conflict.src_modified, language).into(),
                target_size: format_bytes(conflict.dst_size).into(),
                target_date: format_date(conflict.dst_modified, language).into(),
                source_is_newer: conflict.src_modified >= conflict.dst_modified,
            });
        }
        self.window.set_asking(conflict.is_some());
        if conflict.is_some() && self.window.window().is_visible() {
            // The question is taller; at the bottom of the screen its answers would be cut off.
            let position = self.window.window().position();
            if let Some(target) = popup::target_rect(Some((position.x, position.y)), ASKING_SIZE) {
                self.window.window().set_position(slint::PhysicalPosition::new(target.left, target.top));
            }
            self.window.window().set_minimized(false);
            self.take_foreground();
        }
    }
}

/// Asked from Windows: a pointer that left while a button was held is not always reported.
fn pointer() -> Option<(i32, i32)> {
    let mut pointer = POINT::default();
    unsafe { GetCursorPos(&mut pointer) }.ok().map(|_| (pointer.x, pointer.y))
}

fn is_over(window: HWND, (x, y): (i32, i32)) -> bool {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOTOWNER) == window }
}

/// What the buttons do. None of it may block the window's thread for long.
fn connect(window: &CopyWindow, app: &AppHandle, state: &AppState) {
    use tauri::async_runtime::{block_on, spawn};

    window.on_pause_or_resume({
        let (app, state) = (app.clone(), state.clone());
        move || block_on(crate::toggle_pause(&app, &state))
    });
    window.on_skip({
        let state = state.clone();
        move || crate::skip_current(&state)
    });
    window.on_cancel({
        let (app, state) = (app.clone(), state.clone());
        move || {
            let (app, state) = (app.clone(), state.clone());
            spawn(async move { jobs::cancel(&app, &state).await });
        }
    });
    window.on_retry({
        let (app, state) = (app.clone(), state.clone());
        move || {
            let (app, state) = (app.clone(), state.clone());
            spawn(async move {
                if let Err(reason) = crate::retry_failed(&app, &state).await {
                    screens::show_failure(&app, &state, reason);
                }
            });
        }
    });
    window.on_answer({
        let (window, state) = (window.as_weak(), state.clone());
        move |action| {
            let to_all = window.upgrade().is_some_and(|window| window.get_apply_to_all());
            block_on(crate::answer_conflict(&state, action.to_string(), to_all));
        }
    });
    window.on_clear_queue({
        let (app, state) = (app.clone(), state.clone());
        move || jobs::clear(&app, &state)
    });
    window.on_details({
        let (window, app, state) = (window.as_weak(), app.clone(), state.clone());
        move || {
            let Some(window) = window.upgrade() else { return };
            window.set_opening_details(true);
            let position = window.window().position();
            screens::show_details(&app, &state, Some((position.x, position.y)));
        }
    });
    window.on_toggle_pin({
        let (app, state) = (app.clone(), state.clone());
        move || screens::set_pinned(&app, &state, !state.is_pinned())
    });
    window.on_minimize({
        let window = window.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                window.window().set_minimized(true);
            }
        }
    });
    window.on_drag({
        let window = window.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                window.window().with_winit_window(|window| {
                    let _ = window.drag_window();
                });
            }
        }
    });
    let close = {
        let (app, state) = (app.clone(), state.clone());
        move || {
            spawn(crate::shut_down(app.clone(), state.clone()));
        }
    };
    window.on_close_app(close.clone());
    // Alt+F4 and the taskbar. The window stays until the transfer has been wound up.
    window.window().on_close_requested(move || {
        close();
        slint::CloseRequestResponse::KeepWindowShown
    });
}

fn stage_of(transfer: &CurrentTransferState, paused: bool) -> Stage {
    match transfer.status.as_str() {
        "paused" => Stage::Paused,
        "scanning" if paused => Stage::Paused,
        "scanning" | "transferring" => Stage::Running,
        "completed" if transfer.stats.failed_files == 0 => Stage::Completed,
        "completed" | "failed" => Stage::Failed,
        "canceled" => Stage::Canceled,
        _ => Stage::Idle,
    }
}

/// Texts that exist in two languages only.
fn in_language(language: &str, turkish: &'static str, english: &'static str) -> &'static str {
    if language == "tr" {
        turkish
    } else {
        english
    }
}

fn labels(language: &str, strings: &Strings) -> Labels {
    let t = |turkish, english| in_language(language, turkish, english).into();
    Labels {
        pause: strings.pause.into(),
        resume: strings.resume.into(),
        cancel: strings.cancel.into(),
        pin: strings.always_on_top.into(),
        close: strings.close.into(),
        skip: t("Atla", "Skip"),
        skip_tip: t("Bu Dosyayı Atla ve Sonrakine Geç", "Skip this file and proceed to next"),
        retry: t("Tekrar Dene", "Retry"),
        details: t("Ayrıntılar", "Details"),
        opening: t("Açılıyor…", "Opening…"),
        minimize: t("Simge Durumuna Küçült", "Minimize"),
        expand: t("Pencereyi Genişlet", "Expand Window"),
        clear_queue: t("Sırayı temizlemek için tıklayın", "Click to clear the queue"),
        held: t("Duraklatıldı", "Paused"),
        transferred: t("Aktarılan", "Transferred"),
        remaining: t("Kalan", "ETA"),
        conflict_title: t(
            "Çakışma Tespit Edildi — Hedef Dosya Zaten Mevcut",
            "Conflict Detected — Target File Already Exists",
        ),
        conflict_hint: t(
            "Hedef konumda aynı ada sahip bir dosya zaten bulunuyor. DeepNode Copy bu dosyayı nasıl işlesin:",
            "A file with the same name already exists at the destination. Select how DeepNode Copy should handle this file:",
        ),
        source_file: t("KAYNAK DOSYA", "SOURCE FILE"),
        target_file: t("HEDEF DOSYA (MEVCUT)", "TARGET FILE (EXISTING)"),
        newer: t("DAHA YENİ", "NEWER"),
        older: t("DAHA ESKİ", "OLDER"),
        only_older: t("Yalnızca Eskileri Değiştir (Önerilen)", "Overwrite Older (Recommended)"),
        overwrite: t("Tümünün Üzerine Yaz", "Overwrite All"),
        rename: t("Yeniden Adlandır (İkisini de Tut)", "Auto-Rename (Keep Both)"),
        skip_file: t("Bu Dosyayı Atla", "Skip This File"),
        apply_to_all: t(
            "Bu oturumdaki kalan tüm çakışmalara uygula",
            "Apply to all remaining conflicts in this session",
        ),
        cancel_transfer: t("Aktarımı İptal Et", "Cancel Transfer"),
    }
}

fn transfer_texts(
    transfer: &CurrentTransferState,
    stage: Stage,
    queue: &QueueView,
    closes_in: Option<Duration>,
    language: &str,
    strings: &Strings,
) -> TransferTexts {
    let t = |turkish, english| in_language(language, turkish, english);
    let (stats, mono) = (&transfer.stats, mono_font());
    let name = match stats.current_file_name.as_str() {
        "" if stage == Stage::Idle => t("Kuyruk Boş / Beklemede", "Idle / Queue Empty"),
        "" => strings.status_ready,
        name => name,
    };
    let route = match (transfer.sources.first(), &transfer.destination) {
        (Some(source), Some(destination)) => format!("{source} → {destination}"),
        _ => t("Aktarım kuyruğu boş — Dosya bekleniyor", "Transfer queue empty — Ready for files").to_string(),
    };
    let phase = transfer.phase.filter(|_| stage == Stage::Running).map(|phase| match phase {
        FilePhase::Writing => t("Diske yazılıyor…", "Writing to disk…").to_string(),
        FilePhase::Verifying { percent } => format!("{} {percent}%", t("Doğrulanıyor", "Verifying")),
    });
    let percentage = stats.overall_percentage.clamp(0.0, 100.0);
    let remaining = format_eta(if stage == Stage::Canceled { 0 } else { stats.eta_seconds }, strings);
    let result = match stage {
        Stage::Completed if stats.skipped_files > 0 => format!(
            "{} ({} {})",
            t("Aktarım Tamamlandı", "Transfer Completed"),
            stats.skipped_files,
            t("atlandı", "skipped")
        ),
        Stage::Completed => t("Aktarım Tamamlandı", "Transfer Completed").to_string(),
        Stage::Canceled => t("Aktarım İptal Edildi", "Transfer Canceled").to_string(),
        Stage::Failed => {
            let text = t("Aktarım Hatalarla Bitti", "Transfer Finished with Errors");
            match stats.failed_files {
                0 => text.to_string(),
                failed => format!("{text} ({failed})"),
            }
        }
        _ => t("Kuyruk Boş — Beklemede", "Idle — Ready for transfer").to_string(),
    };
    let countdown = closes_in.filter(|left| !left.is_zero()).map(|left| {
        format!("({}s {}...)", left.as_secs_f32().ceil(), t("kapanıyor", "closing"))
    });
    let queue_text = match (queue.count, queue.failures) {
        (0, 0) => String::new(),
        (0, failures) if language == "tr" => format!("Önceki işlerde {failures} hata"),
        (0, failures) => format!("{failures} earlier error(s)"),
        (count, _) if language == "tr" => format!("Sırada {count} iş"),
        (count, _) => format!("{count} queued"),
    };
    TransferTexts {
        stage,
        name: name.into(),
        name_font: font_for(name, language, "Segoe UI").into(),
        route_font: font_for(&route, language, mono).into(),
        route: route.into(),
        speed_is_phase: phase.is_some(),
        speed: phase
            .unwrap_or_else(|| format_speed(if stage == Stage::Canceled { 0 } else { stats.current_speed_bps }))
            .into(),
        fraction: percentage / 100.0,
        transferred: format_bytes(stats.transferred_bytes).into(),
        total: format!("/ {} ({percentage:.0}%)", format_bytes(stats.total_bytes)).into(),
        remaining_font: font_for(&remaining, language, mono).into(),
        remaining: remaining.into(),
        files: format!("({} {} / {})", t("Dosya", "File"), stats.completed_files, stats.total_files).into(),
        result: result.into(),
        countdown: countdown.unwrap_or_default().into(),
        queue: queue_text.into(),
        queue_waits: queue.count > 0,
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let (mut value, mut unit) = (bytes as f64, 0);
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn format_speed(bytes_per_second: u64) -> String {
    const GB: f64 = 1_073_741_824.0;
    let speed = bytes_per_second as f64;
    if speed >= GB {
        format!("{:.2} GB/s", speed / GB)
    } else {
        format!("{:.1} MB/s", speed / 1_048_576.0)
    }
}

fn format_eta(seconds: u64, strings: &Strings) -> String {
    let Strings { seconds: s, minutes: m, hours: h, .. } = strings;
    match seconds {
        0..=59 => format!("{seconds} {s}"),
        60..=3599 => format!("{} {m} {} {s}", seconds / 60, seconds % 60),
        _ => format!("{} {h} {} {m}", seconds / 3600, seconds / 60 % 60),
    }
}

/// A file time the way the language writes it; seconds since 1970, 0 when unknown.
fn format_date(modified: u64, language: &str) -> String {
    use chrono::TimeZone;
    let time = i64::try_from(modified).ok().filter(|&t| t > 0).and_then(|t| chrono::Local.timestamp_opt(t, 0).single());
    let Some(time) = time else { return "-".to_string() };
    let format = match language {
        "tr" => "%d.%m.%Y %H:%M:%S",
        "de" => "%-d.%-m.%Y, %H:%M:%S",
        "ru" => "%d.%m.%Y, %H:%M:%S",
        "fr" => "%d/%m/%Y %H:%M:%S",
        _ => "%-m/%-d/%Y, %-I:%M:%S %p",
    };
    time.format(format).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use deepnode_core::engine::stats::TransferStats;

    fn texts(status: &str, stats: TransferStats, queue: (usize, usize), language: &str) -> TransferTexts {
        let settings = settings::Settings { language: Some(language.into()), ..Default::default() };
        let (language, strings) = texts::for_user(&settings);
        let transfer = CurrentTransferState {
            status: status.into(),
            stats,
            sources: vec![r"C:\a.txt".into()],
            destination: Some(r"D:\Yedek".into()),
            ..Default::default()
        };
        let queue = QueueView { count: queue.0, next: None, failures: queue.1 };
        transfer_texts(&transfer, stage_of(&transfer, false), &queue, None, language, strings)
    }

    #[test]
    fn sizes_and_speeds_read_like_in_the_web_ui() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(8), "8.0 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(6 * 1024 * 1024 * 1024), "6.0 GB");
        assert_eq!(format_bytes(5000 * (1 << 40)), "5000.0 TB");
        assert_eq!(format_speed(0), "0.0 MB/s");
        assert_eq!(format_speed(1_234_803_098), "1.15 GB/s");
    }

    #[test]
    fn remaining_time_uses_the_two_largest_units() {
        let (_, turkish) = texts::for_user(&settings::Settings { language: Some("tr".into()), ..Default::default() });
        assert_eq!(format_eta(0, turkish), "0 sn");
        assert_eq!(format_eta(61, turkish), "1 dk 1 sn");
        assert_eq!(format_eta(3 * 3600 + 125, turkish), "3 sa 2 dk");
    }

    #[test]
    fn a_transfer_with_failed_files_ends_as_failed() {
        let stats = TransferStats { failed_files: 2, ..Default::default() };
        let shown = texts("completed", stats, (0, 0), "tr");
        assert_eq!((shown.stage, shown.result.as_str()), (Stage::Failed, "Aktarım Hatalarla Bitti (2)"));
        let stats = TransferStats { skipped_files: 1, ..Default::default() };
        let shown = texts("completed", stats, (0, 0), "de");
        assert_eq!((shown.stage, shown.result.as_str()), (Stage::Completed, "Transfer Completed (1 skipped)"));
    }

    #[test]
    fn waiting_jobs_come_before_failures_of_earlier_ones() {
        assert_eq!(texts("transferring", Default::default(), (0, 0), "tr").queue, "");
        let shown = texts("transferring", Default::default(), (2, 1), "tr");
        assert_eq!((shown.queue.as_str(), shown.queue_waits), ("Sırada 2 iş", true));
        let shown = texts("transferring", Default::default(), (0, 1), "tr");
        assert_eq!((shown.queue.as_str(), shown.queue_waits), ("Önceki işlerde 1 hata", false));
    }

    #[test]
    fn a_pause_during_the_scan_is_visible() {
        let transfer = CurrentTransferState { status: "scanning".into(), ..Default::default() };
        assert_eq!(stage_of(&transfer, false), Stage::Running);
        assert_eq!(stage_of(&transfer, true), Stage::Paused);
    }
}
