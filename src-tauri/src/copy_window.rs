//! The small window that follows a transfer.

use std::cell::{Cell, RefCell};
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;
use deepnode_core::engine::events::ConflictInfo;
use crate::platform::AppHandle;
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, POINT};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetCursorPos, SetForegroundWindow, WindowFromPoint, GA_ROOTOWNER,
};

use crate::curve;
use crate::jobs::{self, Others, Phase};
use crate::screens::{self, Screen};
use crate::texts::{self, counted, day_format, either as in_language, font_for, Strings};
use crate::ui::{ConflictTexts, CopyWindow, Labels, Stage, TransferTexts};
use crate::{log_engine, popup, settings, signals, ui_thread, AppState, CurrentTransferState, FilePhase, Transfer};

/// Logical size, as laid out in `ui/copy.slint`: following the transfer and asking about a file.
const SIZE: (f64, f64) = (560.0, 150.0);
const ASKING_SIZE: (f64, f64) = (560.0, 212.0);

/// How long a finished transfer stays on screen.
const CLOSES_AFTER: Duration = Duration::from_millis(2500);
const REFRESH: Duration = Duration::from_millis(100);

/// The Windows handle of the window, 0 before it was first shown.
#[cfg(windows)]
static HANDLE: AtomicIsize = AtomicIsize::new(0);

#[cfg(windows)]
pub fn handle() -> Option<isize> {
    Some(HANDLE.load(Ordering::Relaxed)).filter(|&handle| handle != 0)
}

/// Shows the window with its top-left corner at a physical screen point, by default the pointer.
pub fn show(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    ui_thread::run(app, state, move |windows| windows.copy.show(at));
}

pub fn hide() {
    ui_thread::post(|windows| windows.copy.hide());
}

pub fn bring_to_front() {
    ui_thread::post(|windows| {
        windows.copy.window.window().set_minimized(false);
        windows.copy.take_foreground();
    });
}

/// Reports an error once the window is open: opening later, it would take the focus from it.
pub fn show_error(strings: &'static Strings, reason: String) {
    let report = move || {
        std::thread::spawn(move || popup::show_error(strings, &reason));
    };
    if ui_thread::is_running() {
        ui_thread::post(|_| slint::Timer::single_shot(Duration::ZERO, report));
    } else {
        report();
    }
}

pub struct Follower {
    window: CopyWindow,
    app: AppHandle,
    state: AppState,
    timer: slint::Timer,
    language: Cell<(&'static str, &'static Strings)>,
    /// The one the window shows, of those that run side by side.
    followed: RefCell<Transfer>,
    focus_seen: Cell<u64>,
    /// What is left of `CLOSES_AFTER`, and when that was last updated.
    closes_in: Cell<Option<Duration>>,
    last_refresh: Cell<Instant>,
    /// The file the window asks about.
    asking_about: Cell<Option<(u64, u64)>>,
    /// Where the pointer was when the window opened. The window opens around it after a click in
    /// the choice window, so only moving it shows that the user is busy here.
    resting_at: Cell<Option<(i32, i32)>>,
    /// Where the pointer is on the window, as the window itself is told.
    #[cfg(unix)]
    pointer_at: Cell<Option<(i32, i32)>>,
    #[cfg(unix)]
    placement: popup::Placement,
}

impl Follower {
    pub fn new(app: AppHandle, state: AppState) -> Result<Self, slint::PlatformError> {
        let window = CopyWindow::new()?;
        connect(&window, &app, &state);
        Ok(Self {
            window,
            app,
            state,
            timer: slint::Timer::default(),
            language: Cell::new(texts::for_user(&settings::Settings::default())),
            followed: RefCell::default(),
            focus_seen: Cell::new(0),
            closes_in: Cell::new(None),
            last_refresh: Cell::new(Instant::now()),
            asking_about: Cell::new(None),
            resting_at: Cell::new(None),
            #[cfg(unix)]
            pointer_at: Cell::new(None),
            #[cfg(unix)]
            placement: popup::Placement::default(),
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
        #[cfg(unix)]
        settings::observe_color_scheme(self.window.window());
        self.window.set_dark(settings.is_dark());
        self.window.set_direct_io(settings.transfer.is_some_and(|transfer| transfer.direct_io));
        self.window.set_opening_details(false);

        self.closes_in.set(None);
        #[cfg(windows)]
        self.resting_at.set(pointer());
        #[cfg(unix)]
        self.resting_at.set(None);
        self.choose();
        let followed = self.followed.borrow().clone();
        self.refresh(&followed, &followed.state.blocking_lock());

        let size = if self.window.get_asking() { ASKING_SIZE } else { SIZE };
        if let Some(target) = popup::target_rect(at, size) {
            self.window.window().set_position(slint::PhysicalPosition::new(target.left, target.top));
        }
        #[cfg(unix)]
        let appears = !self.window.window().is_visible();
        if let Err(e) = self.window.show() {
            log_engine(&format!("copy window could not be shown: {e}"));
            return ui_thread::give_up();
        }
        #[cfg(unix)]
        if appears {
            self.placement.apply(self.window.window());
            // A window manager on X11 chooses a place of its own when it takes the window over.
            slint::Timer::single_shot(Duration::from_millis(120), || {
                ui_thread::with(|windows| windows.copy.placement.apply_if_shown(windows.copy.window.window()))
            });
        }
        self.window.window().set_minimized(false);
        self.timer.start(slint::TimerMode::Repeated, REFRESH, || {
            ui_thread::with(|windows| windows.copy.tick());
        });
        // The Windows window exists once the event loop has seen the request.
        slint::Timer::single_shot(Duration::ZERO, || {
            ui_thread::with(|windows| {
                windows.copy.take_foreground();
                signals::announce_takeover();
                windows.hide_details();
                log_engine("copy window opened");
            });
        });
    }

    pub fn hide(&self) {
        #[cfg(unix)]
        self.placement.remember(self.window.window());
        self.timer.stop();
        let _ = self.window.hide();
        self.window.set_opening_details(false);
    }

    /// Whoever started or messaged this process has passed on its foreground rights.
    #[cfg(windows)]
    fn take_foreground(&self) {
        if let Some(hwnd) = popup::handle_of(self.window.window()) {
            HANDLE.store(hwnd.0 as isize, Ordering::Relaxed);
            let _ = unsafe { SetForegroundWindow(hwnd) };
            self.window.set_own_outline(!popup::draw_outline(hwnd, self.window.get_dark()));
        }
    }

    #[cfg(unix)]
    fn take_foreground(&self) {
        self.window.window().with_winit_window(|window| window.focus_window());
        // No system outline here: the window draws its own.
        self.window.set_own_outline(true);
    }

    /// The first place the pointer is seen at after the window opened counts as resting.
    #[cfg(unix)]
    fn pointer_moved(&self, at: Option<(i32, i32)>) {
        self.pointer_at.set(at);
        if self.resting_at.get().is_none() {
            self.resting_at.set(at);
        }
    }

    /// Known only once the window is there, and it can change while it is.
    #[cfg(unix)]
    fn follow_system_colors(&self) {
        if settings::observe_color_scheme(self.window.window()) {
            self.window.set_dark(settings::load(&settings::path()).unwrap_or_default().is_dark());
        }
    }

    fn tick(&self) {
        #[cfg(unix)]
        self.follow_system_colors();
        // Held for longer only while a finished transfer is written to the history.
        self.choose();
        let followed = self.followed.borrow().clone();
        if let Ok(now) = followed.state.try_lock() {
            self.refresh(&followed, &now);
        }
        if self.closes_in.get() == Some(Duration::ZERO) {
            jobs::close_if_idle(&self.app, &self.state);
        }
    }

    /// Decides which transfer to show: one that asks something, else the present one for as long as
    /// it runs, else another one that does.
    fn choose(&self) {
        let (focus, list) = {
            let jobs = self.state.jobs();
            (jobs.focus(), jobs.list())
        };
        let mut present = self.followed.borrow().id;
        if self.focus_seen.replace(focus.0) != focus.0 && list.iter().any(|l| l.transfer.id == focus.1 && l.phase == Phase::Running) {
            present = focus.1;
        }
        let running: Vec<&Transfer> =
            list.iter().filter(|line| matches!(line.phase, Phase::Running | Phase::Canceling)).map(|line| &line.transfer).collect();
        let asks = |transfer: &&&Transfer| transfer.state.try_lock().is_ok_and(|now| now.active_conflict.is_some());
        let known = |id: u64| running.iter().find(|transfer| transfer.id == id);
        let next = match known(present) {
            Some(transfer) if asks(&transfer) => Some(*transfer),
            Some(transfer) => running.iter().find(asks).or(Some(transfer)).copied(),
            None => running.iter().find(asks).or(running.first()).copied(),
        };
        // With nothing running the one that ended stays.
        let over = || list.iter().find(|line| line.transfer.id == present).or(list.last()).map(|line| &line.transfer);
        if let Some(next) = next.or_else(over).filter(|next| next.id != self.followed.borrow().id) {
            self.closes_in.set(None);
            self.followed.replace(next.clone());
        }
        let place = running.iter().position(|transfer| transfer.id == self.followed.borrow().id);
        self.window.set_speed_version(self.window.get_speed_version() + 1);
        self.window.set_place(match place {
            Some(place) if running.len() > 1 => format!("{} / {}", place + 1, running.len()).into(),
            _ => Default::default(),
        });
    }

    /// The next one of those that run.
    fn turn(&self) {
        let list = self.state.jobs().list();
        let running: Vec<_> = list.into_iter().filter(|line| line.phase == Phase::Running).map(|line| line.transfer).collect();
        let place = running.iter().position(|transfer| transfer.id == self.followed.borrow().id).map_or(0, |place| place + 1);
        if let Some(next) = running.get(place).or(running.first()) {
            self.followed.replace(next.clone());
        }
        self.tick();
    }

    fn refresh(&self, followed: &Transfer, transfer: &CurrentTransferState) {
        let (language, strings) = self.language.get();
        let (others, phase) = {
            let jobs = self.state.jobs();
            (jobs.others(Some(followed.id)), jobs.phase(followed.id))
        };
        let canceling = phase == Some(Phase::Canceling);
        let paused = followed.pause_flag.load(Ordering::Relaxed);
        let stage = if canceling { Stage::Canceled } else { stage_of(transfer, paused) };

        #[cfg(windows)]
        let held = {
            let pointer = pointer();
            if self.resting_at.get() != pointer {
                self.resting_at.set(None);
            }
            self.resting_at.get().is_none()
                && popup::handle_of(self.window.window()).zip(pointer).is_some_and(|(window, at)| is_over(window, at))
        };
        #[cfg(unix)]
        let held = self.pointer_at.get().is_some_and(|at| self.resting_at.get().is_some_and(|resting| resting != at));
        self.window.set_held(held);

        // Failures and waiting jobs keep the window open: there is something left to see.
        let elapsed = self.last_refresh.replace(Instant::now()).elapsed();
        let closes_in = (stage == Stage::Completed && phase == Some(Phase::Over) && others == Others::default()).then(|| {
            match self.closes_in.get() {
                Some(left) if held => left,
                Some(left) => left.saturating_sub(elapsed),
                None => CLOSES_AFTER,
            }
        });
        self.closes_in.set(closes_in);

        self.window.set_pinned(self.state.is_pinned());
        self.window.set_transfer(transfer_texts(transfer, stage, &others, closes_in, language, strings));

        let conflict = transfer.active_conflict.as_ref().filter(|_| !canceling);
        let asking_about = conflict.map(|conflict| (followed.id, conflict.file_id));
        if asking_about == self.asking_about.replace(asking_about) {
            return;
        }
        if let Some(conflict) = conflict {
            self.window.set_apply_to_all(false);
            self.window.set_conflict(conflict_texts(conflict, language));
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
#[cfg(windows)]
fn pointer() -> Option<(i32, i32)> {
    let mut pointer = POINT::default();
    unsafe { GetCursorPos(&mut pointer) }.ok().map(|_| (pointer.x, pointer.y))
}

#[cfg(windows)]
fn is_over(window: HWND, (x, y): (i32, i32)) -> bool {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOTOWNER) == window }
}

/// What the buttons do. None of it may block the window's thread for long.
fn connect(window: &CopyWindow, app: &AppHandle, state: &AppState) {
    use crate::platform::{block_on, spawn};

    fn with_followed(action: impl FnOnce(Transfer)) {
        ui_thread::with(|windows| {
            let followed = windows.copy.followed.borrow().clone();
            action(followed);
        });
    }

    #[cfg(unix)]
    window.window().on_winit_window_event(|_, event| {
        use slint::winit_030::winit::event::WindowEvent;
        let at = match event {
            WindowEvent::CursorMoved { position, .. } => Some((position.x as i32, position.y as i32)),
            WindowEvent::CursorLeft { .. } => None,
            _ => return slint::winit_030::EventResult::Propagate,
        };
        ui_thread::with(|windows| windows.copy.pointer_moved(at));
        slint::winit_030::EventResult::Propagate
    });
    window.on_pause_or_resume(|| with_followed(|transfer| block_on(crate::toggle_pause(&transfer))));
    window.on_skip(|| with_followed(|transfer| crate::skip_current(&transfer)));
    // Asked while the window is drawn.
    window.on_speed_curve(|width, height, closed, mirrored, _| {
        let mut outline = slint::SharedString::default();
        with_followed(|transfer| {
            outline = curve::read(&transfer.curve).outline((width, height), closed, mirrored, 0.0).into();
        });
        outline
    });
    window.on_turn(|| ui_thread::with(|windows| windows.copy.turn()));
    window.on_cancel({
        let (app, state) = (app.clone(), state.clone());
        move || {
            let (app, state) = (app.clone(), state.clone());
            with_followed(|transfer| {
                spawn(async move { jobs::cancel(&app, &state, transfer.id).await });
            });
        }
    });
    window.on_retry({
        let (app, state) = (app.clone(), state.clone());
        move || with_followed(|transfer| jobs::retry(&app, &state, transfer.id))
    });
    window.on_answer({
        let window = window.as_weak();
        move |action| {
            let to_all = window.upgrade().is_some_and(|window| window.get_apply_to_all());
            with_followed(|transfer| block_on(crate::answer_conflict(&transfer, action.to_string(), to_all)));
        }
    });
    window.on_clear_queue({
        let state = state.clone();
        move || jobs::clear_waiting(&state)
    });
    window.on_details({
        let (window, app, state) = (window.as_weak(), app.clone(), state.clone());
        move || {
            let Some(window) = window.upgrade() else { return };
            window.set_opening_details(true);
            let position = window.window().position();
            // It goes on with the same transfer.
            with_followed(|transfer| state.jobs().focus_on(transfer.id));
            screens::show_details(&app, &state, Some((position.x, position.y)));
        }
    });
    window.on_toggle_pin({
        let state = state.clone();
        move || state.set_pinned(!state.is_pinned())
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
            #[cfg(unix)]
            ui_thread::with(|windows| windows.copy.placement.note_drag());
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

pub fn stage_of(transfer: &CurrentTransferState, paused: bool) -> Stage {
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

pub fn labels(language: &str, strings: &Strings) -> Labels {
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
        turn: t("Süren diğer aktarımı göster", "Show the other running transfer"),
        clear_queue: t("Sırayı temizlemek için tıkla", "Click to clear the queue"),
        held: t("Fare üstündeyken açık kalır", "Stays open under the pointer"),
        transferred: t("Aktarılan", "Transferred"),
        remaining: t("Kalan", "ETA"),
        conflict_hint: t("Hedefte bu adda bir dosya zaten var. Ne yapayım?", "The target already has a file of this name. What now?"),
        source_file: t("Gelen dosya", "New file"),
        target_file: t("Hedefteki dosya", "File at the target"),
        newer: t("daha yeni", "newer"),
        older: t("daha eski", "older"),
        only_older: t("Eskiyse değiştir", "Replace if older"),
        overwrite: t("Üzerine yaz", "Overwrite"),
        rename: t("İkisini de tut", "Keep both"),
        skip_file: t("Bu dosyayı atla", "Skip this file"),
        apply_to_all: t("Kalanların hepsine uygula", "Do this for all that follow"),
    }
}

pub fn conflict_texts(conflict: &ConflictInfo, language: &str) -> ConflictTexts {
    ConflictTexts {
        name: conflict.filename.as_str().into(),
        name_font: font_for(&conflict.filename, language, "Segoe UI").into(),
        source_size: format_bytes(conflict.src_size).into(),
        source_date: format_date(conflict.src_modified, language).into(),
        target_size: format_bytes(conflict.dst_size).into(),
        target_date: format_date(conflict.dst_modified, language).into(),
        source_is_newer: conflict.src_modified >= conflict.dst_modified,
    }
}

/// What is done with the current file once its bytes are copied.
pub fn phase_text(phase: FilePhase, language: &str) -> String {
    match phase {
        FilePhase::Writing => in_language(language, "Diske yazılıyor…", "Writing to disk…").to_string(),
        FilePhase::Verifying { percent } => format!("{} {percent}%", in_language(language, "Doğrulanıyor", "Verifying")),
    }
}

fn transfer_texts(
    transfer: &CurrentTransferState,
    stage: Stage,
    others: &Others,
    closes_in: Option<Duration>,
    language: &str,
    strings: &Strings,
) -> TransferTexts {
    let t = |turkish, english| in_language(language, turkish, english);
    let stats = &transfer.stats;
    let name = match stats.current_file_name.as_str() {
        "" if stage == Stage::Idle => t("Beklemede", "Idle"),
        "" => strings.status_ready,
        name => name,
    };
    let route = match (transfer.sources.first(), &transfer.destination) {
        (Some(source), Some(destination)) => format!("{source} → {destination}"),
        _ => t("Kopyalanacak dosya yok", "There is nothing to copy").to_string(),
    };
    let phase = transfer.phase.filter(|_| stage == Stage::Running).map(|phase| phase_text(phase, language));
    let percentage = stats.overall_percentage.clamp(0.0, 100.0);
    let remaining = format_eta(if stage == Stage::Canceled { 0 } else { stats.eta_seconds }, strings);
    let result = match stage {
        Stage::Completed if stats.skipped_files > 0 => skipped_text(stats.skipped_files, language),
        Stage::Completed => t("Bitti, hepsi yerinde", "Done, everything has arrived").to_string(),
        Stage::Canceled => t("İptal edildi", "Canceled").to_string(),
        Stage::Failed => failure_text(stats.failed_files, language),
        _ => t("Beklemede", "Idle").to_string(),
    };
    let countdown = closes_in.filter(|left| !left.is_zero()).map(|left| {
        t("{n} sn sonra kapanır", "closes in {n} s").replace("{n}", &left.as_secs_f32().ceil().to_string())
    });
    let queue_text = match (others.waiting, others.failures) {
        (0, 0) => String::new(),
        (0, failures) => {
            counted(language, failures, "Önceki işlerde {n} hata", "{n} earlier error", "{n} earlier errors")
        }
        (count, _) => counted(language, count, "Sırada {n} iş", "{n} queued", "{n} queued"),
    };
    TransferTexts {
        stage,
        name: name.into(),
        name_font: font_for(name, language, "Segoe UI").into(),
        route_font: font_for(&route, language, "Segoe UI").into(),
        route: route.into(),
        speed_is_phase: phase.is_some(),
        speed: phase
            .unwrap_or_else(|| format_speed(if stage == Stage::Canceled { 0 } else { stats.current_speed_bps }))
            .into(),
        fraction: percentage / 100.0,
        percent: if stage == Stage::Idle { String::new() } else { format_percent(percentage, language) }.into(),
        amount: format!("{} / {}", format_bytes(stats.transferred_bytes), format_bytes(stats.total_bytes)).into(),
        remaining_font: font_for(&remaining, language, "Segoe UI").into(),
        remaining: remaining.into(),
        files: format!("{} {} / {}", t("Dosya", "Files"), stats.completed_files, stats.total_files).into(),
        result: result.into(),
        countdown: countdown.unwrap_or_default().into(),
        queue: queue_text.into(),
        queue_waits: others.waiting > 0,
    }
}

pub fn failure_text(failed_files: usize, language: &str) -> String {
    match failed_files {
        0 => in_language(language, "Aktarım yapılamadı", "The transfer failed").to_string(),
        failed => counted(
            language,
            failed,
            "{n} dosya aktarılamadı",
            "{n} file could not be transferred",
            "{n} files could not be transferred",
        ),
    }
}

/// How a transfer ended that left files out.
pub fn skipped_text(files: usize, language: &str) -> String {
    counted(language, files, "Bitti, {n} dosya atlandı", "Done, {n} file skipped", "Done, {n} files skipped")
}

/// Rounded down: 100 % are reached only at the end.
pub fn format_percent(percentage: f32, language: &str) -> String {
    let percentage = percentage.floor();
    if language == "tr" { format!("%{percentage}") } else { format!("{percentage}%") }
}

pub fn format_bytes(bytes: u64) -> String {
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

pub fn format_speed(bytes_per_second: u64) -> String {
    const GB: f64 = 1_073_741_824.0;
    let speed = bytes_per_second as f64;
    if speed >= GB {
        format!("{:.2} GB/s", speed / GB)
    } else {
        format!("{:.1} MB/s", speed / 1_048_576.0)
    }
}

pub fn format_eta(seconds: u64, strings: &Strings) -> String {
    let Strings { seconds: s, minutes: m, hours: h, .. } = strings;
    match seconds {
        0..=59 => format!("{seconds} {s}"),
        60..=3599 => format!("{} {m} {} {s}", seconds / 60, seconds % 60),
        _ => format!("{} {h} {} {m}", seconds / 3600, seconds / 60 % 60),
    }
}

/// A file time the way the language writes it; seconds since 1970, 0 when unknown.
pub fn format_date(modified: u64, language: &str) -> String {
    use chrono::TimeZone;
    let time = i64::try_from(modified).ok().filter(|&t| t > 0).and_then(|t| chrono::Local.timestamp_opt(t, 0).single());
    let Some(time) = time else { return "-".to_string() };
    let clock = if language == "en" { "%-I:%M:%S %p" } else { "%H:%M:%S" };
    time.format(&format!("{} {clock}", day_format(language))).to_string()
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
        let others = Others { waiting: queue.0, running: 0, failures: queue.1 };
        transfer_texts(&transfer, stage_of(&transfer, false), &others, None, language, strings)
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
    fn a_share_is_complete_only_at_the_end() {
        assert_eq!((format_percent(99.96, "tr"), format_percent(100.0, "de")), ("%99".to_string(), "100%".to_string()));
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
        assert_eq!((shown.stage, shown.result.as_str()), (Stage::Failed, "2 dosya aktarılamadı"));
        let stats = TransferStats { skipped_files: 1, ..Default::default() };
        let shown = texts("completed", stats, (0, 0), "de");
        assert_eq!((shown.stage, shown.result.as_str()), (Stage::Completed, "Fertig, 1 Datei übersprungen"));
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
