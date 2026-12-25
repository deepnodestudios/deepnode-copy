//! The detailed window: the list of files, speed, verification, settings and earlier transfers.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use deepnode_core::engine::item::{FileItem, FileItemStatus};
use deepnode_core::hash::hasher::HashAlgorithm;
use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, ModelRc, VecModel};
use tauri::async_runtime::{block_on, spawn};
use tauri::AppHandle;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, IsIconic, MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONERROR, MB_ICONINFORMATION,
    MB_ICONWARNING, MB_OK, MESSAGEBOX_STYLE, SW_RESTORE,
};

use crate::about::About;
use crate::copy_window::{
    conflict_texts, failure_text, format_bytes, format_eta, format_percent, format_speed, labels, phase_text, skipped_text,
    stage_of,
};
use crate::desk::{last_part, target_of, Change, Desk, Row};
use crate::history_page::HistoryPage;
use crate::rows::Rows;
use crate::screens::{self, Screen};
use crate::settings::{self, Settings, Theme, TransferSettings, HASH_METHODS};
use crate::texts::{self, counted, either, error_text, font_for, listed, mono_font, Strings};
use crate::ui::{
    BarState, Choice, DetailsWindow, Dialog, FileFacts, FileKind, FileRow, MenuCommand, Page, RowKind, RowState, Say,
    Stage,
    TransferFacts,
};
use crate::{
    clipboard, dialog, jobs, log_engine, popup, signals, ui_thread, AppState, CurrentTransferState, TransferRequest,
};

/// Logical size the window opens with.
const SIZE: (f64, f64) = (980.0, 680.0);
const REFRESH: Duration = Duration::from_millis(100);
/// The speed curve has a value for every so much of the way.
const CURVE_STEP: f32 = 0.004;
/// Share of the box it uses at the highest speed, which is right below the texts, and the round
/// corners of the box.
const CURVE_HEIGHT: f32 = 0.6;
const CORNER: f32 = 14.0;

const VERIFY_MODES: [&str; 3] = ["always", "ondifference", "never"];
const CONFLICT_POLICIES: [&str; 5] = ["ask", "older", "rename", "skip", "overwrite"];
const FINISH_ACTIONS: [&str; 5] = ["do_nothing", "close_app", "sleep", "hibernate", "shutdown"];
const THEMES: [Option<Theme>; 3] = [None, Some(Theme::Dark), Some(Theme::Light)];

/// The Windows handle of the window, 0 before it was first shown.
static HANDLE: AtomicIsize = AtomicIsize::new(0);

pub fn handle() -> Option<isize> {
    Some(HANDLE.load(Ordering::Relaxed)).filter(|&handle| handle != 0)
}

pub fn bring_to_front() {
    post(|details| details.bring_to_front());
}

pub fn show_error(text: String) {
    post(move |details| details.message(&text, MB_ICONERROR));
}

/// Runs something on the window's thread, if there is a window.
pub fn post(action: impl FnOnce(&Details) + Send + 'static) {
    ui_thread::post(|windows| {
        if let Some(details) = windows.existing_details() {
            action(&details);
        }
    });
}

/// The same from the window's own thread.
fn with(action: impl FnOnce(&Details)) {
    ui_thread::with(|windows| {
        if let Some(details) = windows.existing_details() {
            action(&details);
        }
    });
}

/// What the rows of the file list need besides the files.
struct RowContext {
    language: Cell<&'static str>,
    /// Speed, or what is done with the current file instead.
    doing: RefCell<String>,
    /// How the files of this transfer are verified.
    method: Cell<&'static str>,
}

pub struct Details {
    pub window: DetailsWindow,
    pub app: AppHandle,
    pub state: AppState,
    timer: slint::Timer,
    language: Cell<(&'static str, &'static Strings)>,
    settings: RefCell<Settings>,

    desk: Rc<RefCell<Desk>>,
    rows: Rc<Rows<FileRow>>,
    context: Rc<RowContext>,
    /// Counts the searches for files; only the last one counts.
    search: Cell<u32>,
    /// Sources were added while a transfer ran. Their files are looked up when it is over.
    search_later: Cell<bool>,
    was_active: Cell<bool>,
    was_paused: Cell<bool>,
    /// Row of the open menu.
    menu_row: Cell<Option<Row>>,
    properties_of: RefCell<PathBuf>,

    curve: Rc<RefCell<Curve>>,
    asking_about: Cell<Option<u64>>,
    /// Dropped files come one by one.
    dropped: RefCell<Vec<String>>,
    /// Time and place of the last press on the title bar, to recognize a double click.
    last_press: Cell<Option<(Instant, POINT)>>,

    pub history: HistoryPage,
    about: About,
}

impl Details {
    pub fn new(app: AppHandle, state: AppState) -> Result<Rc<Self>, slint::PlatformError> {
        let window = DetailsWindow::new()?;
        window.set_mono_font(mono_font().into());
        window.global::<Say>().on_translate(|language, turkish, english| either(&language, &turkish, &english).into());
        let desk = Rc::new(RefCell::new(Desk::default()));
        let context = Rc::new(RowContext {
            language: Cell::new("tr"),
            doing: RefCell::default(),
            method: Cell::new(""),
        });
        let rows = Rows::new({
            let (desk, context) = (desk.clone(), context.clone());
            move |row| {
                let desk = desk.borrow();
                desk.rows().get(row).map(|&row| file_row(&desk, row, &context))
            }
        });
        window.set_files(ModelRc::from(rows.clone()));
        let curve = Rc::new(RefCell::new(Curve::default()));
        window.on_speed_curve({
            let curve = curve.clone();
            move |width, height, closed, mirrored, _| curve.borrow().outline(width, height, closed, mirrored).into()
        });
        connect(&window);
        let details = Rc::new(Self {
            history: HistoryPage::new(&window),
            about: About::new(&window),
            window,
            app,
            state,
            timer: slint::Timer::default(),
            language: Cell::new(texts::for_user(&Settings::default())),
            settings: RefCell::default(),
            desk,
            rows,
            context,
            search: Cell::new(0),
            search_later: Cell::new(false),
            was_active: Cell::new(false),
            was_paused: Cell::new(false),
            menu_row: Cell::new(None),
            properties_of: RefCell::default(),
            curve,
            asking_about: Cell::new(None),
            dropped: RefCell::default(),
            last_press: Cell::new(None),
        });
        details.load_settings();
        Ok(details)
    }

    /// Shows the window with its top-left corner at a physical screen point, by default in the
    /// middle of the screen.
    pub fn show(&self, at: Option<(i32, i32)>) {
        if self.state.screen() != Screen::Details {
            return; // replaced before it was drawn
        }
        self.load_settings();
        self.refresh();
        let window = self.window.window();
        let place = if at.is_some() { popup::target_rect(at, SIZE) } else { popup::centered_rect(SIZE) };
        if let Some(place) = place {
            window.set_position(slint::PhysicalPosition::new(place.left, place.top));
        }
        window.set_maximized(false);
        window.set_size(slint::LogicalSize::new(SIZE.0 as f32, SIZE.1 as f32));
        if let Err(e) = self.window.show() {
            log_engine(&format!("the detailed window could not be shown: {e}"));
            return ui_thread::give_up();
        }
        window.set_minimized(false);
        self.timer.start(slint::TimerMode::Repeated, REFRESH, || with(Details::tick));
        // The Windows window exists once the event loop has seen the request.
        slint::Timer::single_shot(Duration::ZERO, || {
            with(|details| {
                details.bring_to_front();
                signals::announce_takeover();
                log_engine("detailed window opened");
            });
            ui_thread::with(|windows| windows.copy.hide());
        });
        let (app, state) = (self.app.clone(), self.state.clone());
        spawn(async move {
            screens::carry_over_old_settings(&app, &state).await;
            post(Details::load_settings);
        });
        if self.window.get_page() == Page::History {
            self.load_history();
        }
    }

    pub fn hide(&self) {
        self.timer.stop();
        let _ = self.window.hide();
    }

    /// Whoever started or messaged this process has passed on its foreground rights.
    pub fn bring_to_front(&self) {
        let Some(hwnd) = self.hwnd() else { return };
        HANDLE.store(hwnd.0 as isize, Ordering::Relaxed);
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        self.window.set_own_outline(!popup::draw_outline(hwnd, self.window.get_dark()));
    }

    pub fn hwnd(&self) -> Option<HWND> {
        popup::handle_of(self.window.window())
    }

    pub fn code(&self) -> &'static str {
        self.language.get().0
    }

    pub fn strings(&self) -> &'static Strings {
        self.language.get().1
    }

    pub fn text(&self, turkish: &'static str, english: &'static str) -> &'static str {
        either(self.code(), turkish, english)
    }

    /// A message box of Windows in front of this window, which stays alive behind it.
    pub fn message(&self, text: &str, icon: MESSAGEBOX_STYLE) {
        let owner = self.hwnd().map(|hwnd| hwnd.0 as isize);
        let text = windows::core::HSTRING::from(error_text(self.code(), text));
        std::thread::spawn(move || unsafe {
            let owner = HWND(owner.unwrap_or_default() as *mut _);
            MessageBoxW(owner, &text, windows::core::w!("DeepNode Copy"), MB_OK | icon)
        });
    }

    fn tick(&self) {
        self.refresh();
        self.history.tick(self);
        if self.window.get_page() == Page::Settings {
            self.about.tick(self);
        }
    }

    // ---- What the transfer does ----

    fn refresh(&self) {
        // Held for longer only while a finished transfer is written to the history.
        let Ok(transfer) = self.state.transfer_state.try_lock() else { return };
        let (language, strings) = self.language.get();
        let t = |turkish, english| either(language, turkish, english);
        let (queue, canceling) = {
            let jobs = self.state.jobs();
            (jobs.view(), jobs.is_canceling())
        };
        let paused = self.state.pause_flag.load(Ordering::Relaxed);
        let stage = if canceling { Stage::Canceled } else { stage_of(&transfer, paused) };
        let active = matches!(stage, Stage::Running | Stage::Paused);

        let change = self.desk.borrow_mut().follow(&transfer);
        if change == Some(Change::Transfer) {
            self.search.set(self.search.get() + 1); // a search that still runs is for another list
            self.curve.replace(Curve::default());
            self.window.set_destination(transfer.destination.clone().unwrap_or_default().into());
        }
        let follows = self.desk.borrow().follows_transfer();
        let phase = transfer.phase.filter(|_| stage == Stage::Running);
        let speed = if follows && stage == Stage::Running { transfer.stats.current_speed_bps } else { 0 };
        let doing = phase.map_or_else(|| format_speed(speed), |phase| phase_text(phase, language));
        self.context.doing.replace(if stage == Stage::Paused { t("duraklatıldı", "paused").into() } else { doing.clone() });
        if let Ok(config) = self.state.last_config.try_lock() {
            self.context.method.set(config.as_ref().map_or("", |config| method_name(config.hash_algorithm)));
        }
        match change {
            Some(Change::Transfer | Change::List) => self.rows.reset(self.desk.borrow().rows().len()),
            _ if self.was_paused.replace(stage == Stage::Paused) != (stage == Stage::Paused) => self.rows.all_changed(),
            Some(Change::Rows(rows)) => rows.into_iter().for_each(|row| self.rows.changed(row)),
            None => {}
        }
        let desk = self.desk.borrow();
        let stats = if follows { transfer.stats.clone() } else { totals(desk.files()) };
        let share = stats.overall_percentage.clamp(0.0, 100.0) / 100.0;
        if follows && stage == Stage::Running && transfer.status == "transferring" {
            self.curve.borrow_mut().add(share, speed as f32);
            self.window.set_speed_version(self.window.get_speed_version() + 1);
        }
        let has_run = follows && matches!(stage, Stage::Completed | Stage::Failed | Stage::Canceled);
        if (has_run || (follows && stage == Stage::Paused)) && self.curve.borrow_mut().finish(share) {
            self.window.set_speed_version(self.window.get_speed_version() + 1);
        }
        let asking = transfer.active_conflict.is_some() && !canceling;
        let headline = if active || has_run {
            transfer_headline(&transfer, stage, asking, language)
        } else {
            list_headline(&desk, stats.total_bytes, language)
        };
        let destination = self.window.get_destination();
        let route = match desk.sources.as_slice() {
            [] => t("Dosyaları aşağıya sürükle ya da ekle.", "Drag files below or add them.").to_string(),
            _ if has_run => {
                let (done, all) = (format_bytes(stats.transferred_bytes), format_bytes(stats.total_bytes));
                let average = format!("{} {}", t("ortalama", "average"), format_speed(stats.average_speed_bps));
                // Unknown when the window was opened only afterwards.
                let peak = match self.curve.borrow().peak {
                    peak if peak > 0.0 => format!(", {} {}", t("en yüksek", "peak"), format_speed(peak as u64)),
                    _ => String::new(),
                };
                format!("{done} / {all}, {average}{peak}")
            }
            [first, others @ ..] => {
                let more = match others.len() {
                    0 => String::new(),
                    count => format!(" (+{count})"),
                };
                // Before the start the target is in its own box.
                let target = if active { format!(" → {destination}") } else { String::new() };
                format!("{first}{more}{target}")
            }
        };
        let direct_io = match self.state.last_config.try_lock() {
            Ok(config) if active => config.as_ref().is_some_and(|config| config.direct_io),
            _ => self.transfer_settings().direct_io,
        };
        let remaining = format_eta(if active { stats.eta_seconds } else { 0 }, strings);
        self.window.set_facts(TransferFacts {
            headline_font: font_for(&headline, language, "Segoe UI").into(),
            headline: headline.into(),
            route_font: font_for(&route, language, "Segoe UI").into(),
            route: route.into(),
            percent: if active || has_run { format_percent(share * 100.0, language) } else { String::new() }.into(),
            speed: doing.into(),
            average: format_speed(stats.average_speed_bps).into(),
            // Unknown at first when the window opens during a transfer.
            peak: match self.curve.borrow().peak {
                peak if peak > 0.0 => format_speed(peak as u64).into(),
                _ => "-".into(),
            },
            remaining_font: font_for(&remaining, language, "Segoe UI").into(),
            remaining: remaining.into(),
            transferred: format!("{} / {}", format_bytes(stats.transferred_bytes), format_bytes(stats.total_bytes)).into(),
            files: format!("{} / {}", stats.completed_files, stats.total_files).into(),
            reading: if direct_io { "Direct I/O" } else { "Overlapped" }.into(),
        });
        self.window.set_fraction(share);
        self.window.set_has_run(has_run);
        self.window.set_calculating(stage == Stage::Running && transfer.status == "scanning");
        self.window.set_bar_state(match stage {
            Stage::Paused if follows => BarState::Paused,
            Stage::Canceled if follows => BarState::Canceled,
            Stage::Failed if follows => BarState::Failed,
            _ => BarState::Normal,
        });
        let count = desk.count();
        self.window.set_list_title(
            match desk.selected_count() {
                0 => counted(language, count, "{n} dosya", "{n} file", "{n} files"),
                selected => format!("{selected} / {count} {}", t("seçili", "selected")),
            }
            .into(),
        );
        self.window.set_active(active);
        self.window.set_paused(stage == Stage::Paused);
        self.window.set_can_start(!active && !desk.sources.is_empty());
        self.window.set_can_retry(!active && desk.can_retry());
        self.window.set_any_selected(desk.selected_count() > 0);
        self.window.set_all_selected(desk.all_selected());
        drop(desk);

        let waiting = match (queue.count, &queue.next) {
            (0, _) => String::new(),
            (count, next) => counted(
                language,
                count,
                "Sırada {n} iş var. Sonraki: {next}",
                "{n} job is waiting. Next: {next}",
                "{n} jobs are waiting. Next: {next}",
            )
            .replace("{next}", next.as_deref().unwrap_or_default()),
        };
        let failures = match queue.failures {
            0 => String::new(),
            count => counted(
                language,
                count,
                "Önceki işlerde {n} hata var, Geçmiş'e bak",
                "{n} error in earlier jobs, see History",
                "{n} errors in earlier jobs, see History",
            ),
        };
        self.window.set_waiting(waiting.into());
        self.window.set_earlier_failures(failures.into());
        self.window.set_pinned(self.state.is_pinned());
        self.ask_about_conflict(&transfer, canceling, language);
        drop(transfer);

        if self.was_active.replace(active) && !active && self.search_later.take() && !self.desk.borrow().can_retry() {
            self.search_files();
        }
    }

    fn ask_about_conflict(&self, transfer: &CurrentTransferState, canceling: bool, language: &str) {
        let conflict = transfer.active_conflict.as_ref().filter(|_| !canceling);
        let asking_about = conflict.map(|conflict| conflict.file_id);
        if asking_about == self.asking_about.replace(asking_about) {
            return;
        }
        if let Some(conflict) = conflict {
            self.window.set_apply_to_all(false);
            self.window.set_conflict(conflict_texts(conflict, language));
            // The question is on the first page.
            self.window.set_page(Page::Queue);
        }
        self.window.set_asking(conflict.is_some());
    }

    // ---- The list ----

    fn is_active(&self) -> bool {
        self.window.get_active() || self.state.is_busy()
    }

    /// Redraws after something was selected.
    fn selection_changed(&self) {
        self.rows.all_changed();
        self.refresh();
    }

    fn list_changed(&self) {
        self.rows.reset(self.desk.borrow().rows().len());
        self.refresh();
    }

    pub fn add_sources(&self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        self.desk.borrow_mut().add_sources(paths);
        self.search_files();
    }

    /// Lists these sources instead of the present ones.
    pub fn put_on_list(&self, sources: Vec<String>, destination: &str) {
        self.desk.borrow_mut().set_sources(sources);
        if !destination.is_empty() {
            self.window.set_destination(destination.into());
        }
        self.list_changed();
        self.search_files();
    }

    /// Files from a command line that nobody listed yet.
    pub fn take_staged(&self) {
        let Some(staged) = self.state.take_staged() else { return };
        self.open_page(Page::Queue);
        let destination = staged.destination.unwrap_or_default();
        if self.is_active() {
            // The list belongs to the transfer; what was added appears when that is over.
            self.desk.borrow_mut().add_sources(staged.sources);
            self.search_later.set(true);
        } else {
            self.put_on_list(staged.sources, &destination);
        }
    }

    /// Looks up the files of the sources, which may take a while.
    fn search_files(&self) {
        if self.is_active() {
            self.search_later.set(true);
            return;
        }
        let search = self.search.get() + 1;
        self.search.set(search);
        let sources = self.desk.borrow().sources.clone();
        std::thread::spawn(move || {
            let found = crate::find_files(&sources);
            post(move |details| {
                if search != details.search.get() || details.is_active() {
                    return;
                }
                match found {
                    Ok(files) => {
                        details.desk.borrow_mut().set_preview(files);
                        details.list_changed();
                    }
                    Err(e) => log_engine(&format!("the files could not be looked up: {e}")),
                }
            });
        });
    }

    fn remove_selected(&self) {
        if !self.is_active() {
            self.search.set(self.search.get() + 1);
            self.desk.borrow_mut().remove_selected();
            if self.desk.borrow().files().is_empty() && !self.desk.borrow().sources.is_empty() {
                self.search_files();
            }
            return self.list_changed();
        }
        let (state, ids) = (self.state.clone(), self.desk.borrow().selected_ids());
        spawn(async move { crate::remove_queued_files(&state, ids).await });
    }

    fn clear_list(&self) {
        if self.is_active() {
            return;
        }
        self.search.set(self.search.get() + 1);
        self.search_later.set(false);
        self.desk.borrow_mut().clear();
        self.curve.replace(Curve::default());
        self.window.set_speed_version(self.window.get_speed_version() + 1);
        // Nothing of the last transfer is left to show, also not on the taskbar.
        if let Ok(mut transfer) = self.state.transfer_state.try_lock() {
            transfer.status = "idle".to_string();
        }
        self.list_changed();
    }

    fn open_menu(&self, row: i32, at: slint::LogicalPosition) {
        let row = usize::try_from(row).ok().and_then(|row| {
            let mut desk = self.desk.borrow_mut();
            desk.select_for_menu(row);
            desk.rows().get(row).copied()
        });
        self.menu_row.set(row);
        self.window.set_menu_on_row(row.is_some());
        self.window.set_menu_can_retry(!self.is_active() && self.desk.borrow().can_retry());
        self.window.set_menu_at(at);
        self.window.set_dialog(Dialog::Menu);
        self.selection_changed();
    }

    fn command(&self, command: MenuCommand) {
        match command {
            MenuCommand::Skip => self.skip(),
            MenuCommand::Remove => self.remove_selected(),
            MenuCommand::Retry => self.retry(),
            MenuCommand::AddFiles => self.pick_sources(true),
            MenuCommand::AddFolder => self.pick_sources(false),
            MenuCommand::ShowSource => self.show_in_folder(self.source_path(self.menu_row.get())),
            MenuCommand::ShowTarget => self.show_target(self.target_path(self.menu_row.get())),
            MenuCommand::CopyPath => self.copy_text(&self.source_path(self.menu_row.get()).to_string_lossy()),
            MenuCommand::SelectAll => {
                self.desk.borrow_mut().select_all();
                self.selection_changed();
            }
            MenuCommand::Properties => self.show_properties(),
            MenuCommand::Clear => self.clear_list(),
        }
    }

    fn skip(&self) {
        if !self.is_active() {
            return;
        }
        let ids = self.desk.borrow().selected_ids();
        if ids.is_empty() {
            crate::skip_current(&self.state);
        } else {
            let state = self.state.clone();
            spawn(async move { crate::skip_files(&state, ids).await });
        }
    }

    fn pick_sources(&self, files: bool) {
        let owner = self.hwnd().map(|hwnd| hwnd.0 as isize);
        std::thread::spawn(move || {
            let picked = if files {
                dialog::pick_files(owner)
            } else {
                dialog::pick_folder(owner).map(|folder| folder.into_iter().collect())
            };
            match picked {
                Ok(paths) => post(|details| details.add_sources(paths)),
                Err(e) => log_engine(&format!("nothing could be picked: {e}")),
            }
        });
    }

    /// Asks for the target folder and then does what needs it.
    fn pick_destination(&self, then: impl FnOnce(&Details) + Send + 'static) {
        let owner = self.hwnd().map(|hwnd| hwnd.0 as isize);
        std::thread::spawn(move || match dialog::pick_folder(owner) {
            Ok(Some(folder)) => post(move |details| {
                details.window.set_destination(folder.into());
                details.refresh();
                then(details);
            }),
            Ok(None) => {}
            Err(e) => log_engine(&format!("no folder could be picked: {e}")),
        });
    }

    /// The path a row stands for.
    fn source_path(&self, row: Option<Row>) -> PathBuf {
        let desk = self.desk.borrow();
        match row {
            Some(Row::Folder(folder)) => PathBuf::from(&desk.folder(folder).path),
            Some(Row::File(file)) => desk.files()[file].src_path.clone(),
            Some(Row::Source(source)) => PathBuf::from(&desk.sources[source]),
            None => PathBuf::new(),
        }
    }

    fn target_path(&self, row: Option<Row>) -> PathBuf {
        let destination = self.window.get_destination();
        let desk = self.desk.borrow();
        match row {
            Some(Row::File(file)) if desk.follows_transfer() => desk.files()[file].dst_path.clone(),
            Some(Row::File(file)) => target_of(&desk.files()[file], &destination),
            Some(Row::Folder(folder)) => Path::new(destination.as_str()).join(&desk.folder(folder).name),
            Some(Row::Source(source)) => Path::new(destination.as_str()).join(last_part(&desk.sources[source])),
            None => PathBuf::from(destination.as_str()),
        }
    }

    pub fn show_in_folder(&self, path: PathBuf) {
        std::thread::spawn(move || {
            if let Err(e) = crate::show_in_folder(&path.to_string_lossy()) {
                log_engine(&format!("could not be shown in its folder: {e}"));
            }
        });
    }

    /// The file in its folder, or as much of the way there as exists already.
    pub fn show_target(&self, path: PathBuf) {
        std::thread::spawn(move || {
            let Some(existing) = path.ancestors().find(|p| !p.as_os_str().is_empty() && p.exists()) else { return };
            let existing = existing.to_string_lossy();
            let shown = if existing == path.to_string_lossy() && path.is_file() {
                crate::show_in_folder(&existing)
            } else {
                crate::open_folder(&existing)
            };
            if let Err(e) = shown {
                log_engine(&format!("the target could not be opened: {e}"));
            }
        });
    }

    pub fn copy_text(&self, text: &str) {
        if let Some(Err(e)) = self.hwnd().map(|hwnd| clipboard::set_text(hwnd, text)) {
            log_engine(&format!("the clipboard could not be used: {e}"));
        }
    }

    fn show_properties(&self) {
        let row = self.menu_row.get();
        let (source, target) = (self.source_path(row), self.target_path(row));
        let (language, desk) = (self.code(), self.desk.borrow());
        let t = |turkish, english| either(language, turkish, english);
        let file = match row {
            Some(Row::File(file)) => Some(&desk.files()[file]),
            _ => None,
        };
        let size = match row {
            Some(Row::Folder(folder)) => Some(desk.folder_state(folder).size),
            _ => file.map(|file| file.size),
        };
        let name = file.map_or_else(
            || last_part(&source.to_string_lossy()).to_string(),
            |file| file.relative_path.to_string_lossy().to_string(),
        );
        let state = row.map_or(RowState::Waiting, |row| file_row(&desk, row, &self.context).state);
        let verifies = VERIFY_MODES[self.window.get_verify_mode() as usize] != "never";
        let (source_text, target_text) = (source.to_string_lossy(), target.to_string_lossy());
        let font = |text: &str, latin| font_for(text, language, latin).into();
        self.window.set_properties(FileFacts {
            name_font: font(&name, "Segoe UI"),
            name: name.into(),
            source_font: font(&source_text, "Segoe UI"),
            source: source_text.as_ref().into(),
            target_font: font(&target_text, "Segoe UI"),
            target: if self.window.get_destination().is_empty() { "-" } else { &target_text }.into(),
            size: size.map_or("-".to_string(), format_bytes).into(),
            bytes: size.map_or(String::new(), |size| format!("{} B", grouped(size, language))).into(),
            state,
            status: match state {
                RowState::Done => t("Tamamlandı", "Completed"),
                RowState::Current => t("Kopyalanıyor", "Copying"),
                RowState::Failed => t("Başarısız", "Failed"),
                RowState::Skipped => t("Atlandı", "Skipped"),
                RowState::Waiting => t("Bekliyor", "Waiting"),
            }
            .into(),
            attempts: match file.map_or(0, |file| file.retry_attempts) {
                0 => t("İlk deneme", "Initial pass").to_string(),
                attempts => counted(language, attempts as usize, "{n} tekrar", "{n} retry", "{n} retries"),
            }
            .into(),
            method: if verifies { self.window.get_hash_method() } else { "-".into() },
            verified: match file {
                Some(file) if file.dst_hash.is_some() => t("Doğrulandı", "Verified"),
                Some(file) if file.status == FileItemStatus::Completed => t("Tamamlandı", "Completed"),
                _ if !verifies => t("Doğrulama kapalı", "Verification off"),
                _ => t("Bekliyor", "Pending"),
            }
            .into(),
            error: error_text(language, file.and_then(|file| file.error_message.as_deref()).unwrap_or_default()).into(),
        });
        self.properties_of.replace(source);
        self.window.set_dialog(Dialog::Properties);
    }

    fn receive_drop(&self) {
        let paths = self.dropped.take();
        self.window.set_dropping(false);
        if paths.is_empty() {
            return;
        }
        if self.window.get_page() == Page::Queue && self.pointer_is_on_target() {
            self.window.set_destination(crate::destination_folder(&paths[0]).into());
            return self.refresh();
        }
        self.open_page(Page::Queue);
        self.add_sources(paths);
    }

    fn pointer_is_on_target(&self) -> bool {
        let Some(hwnd) = self.hwnd() else { return false };
        let mut pointer = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pointer);
            let _ = ScreenToClient(hwnd, &mut pointer);
        }
        let scale = self.window.window().scale_factor();
        let (x, y) = (pointer.x as f32 / scale, pointer.y as f32 / scale);
        let target = self.window.get_target_position();
        (target.x..target.x + self.window.get_target_width()).contains(&x)
            && (target.y..target.y + self.window.get_target_height()).contains(&y)
    }

    // ---- Transfers ----

    fn begin(&self, mode: String) {
        if self.is_active() {
            return;
        }
        if self.desk.borrow().sources.is_empty() {
            return self.message(self.text("Dosya bulunamadı.", "No files found."), MB_ICONWARNING);
        }
        let destination = crate::destination_folder(&self.window.get_destination());
        if destination.is_empty() {
            return self.pick_destination(move |details| details.begin(mode));
        }
        self.window.set_destination(destination.as_str().into());
        let request = {
            let desk = self.desk.borrow();
            TransferRequest {
                sources: desk.sources.clone(),
                destination,
                mode,
                settings: self.transfer_settings(),
                exclude_paths: desk.excluded().to_vec(),
            }
        };
        let (app, state, failed) = (self.app.clone(), self.state.clone(), self.strings().status_failed);
        spawn(async move {
            if let Err(reason) = crate::start_transfer(&app, &state, request).await {
                show_error(format!("{failed}: {reason}"));
            }
        });
    }

    fn retry(&self) {
        if self.is_active() {
            return;
        }
        let (app, state, failed) = (self.app.clone(), self.state.clone(), self.strings().retry_failed);
        spawn(async move {
            if let Err(reason) = crate::retry_failed(&app, &state).await {
                show_error(format!("{failed}: {reason}"));
            }
        });
    }

    // ---- Pages and settings ----

    pub fn open_page(&self, page: Page) {
        self.window.set_page(page);
        self.page_opened(page);
    }

    fn page_opened(&self, page: Page) {
        match page {
            Page::History => self.load_history(),
            Page::Settings => {
                self.load_settings();
                look_up_context_menu();
                self.about.opened(self);
            }
            Page::Queue => self.load_settings(),
        }
    }

    pub fn about(&self) -> &About {
        &self.about
    }

    pub fn load_history(&self) {
        self.history.load(self);
    }

    fn transfer_settings(&self) -> TransferSettings {
        self.settings.borrow().transfer.clone().unwrap_or_default()
    }

    /// The choice window changes some of them as well, in another process.
    fn load_settings(&self) {
        self.settings.replace(settings::load(&settings::path()).unwrap_or_default());
        self.show_settings();
    }

    fn change_settings(&self, change: impl FnOnce(&mut Settings)) {
        match settings::update(&settings::path(), change) {
            Ok(settings) => {
                self.settings.replace(settings);
            }
            Err(e) => self.message(&format!("settings.json: {e}"), MB_ICONERROR),
        }
        self.show_settings();
    }

    fn change_transfer_settings(&self, change: impl FnOnce(&mut TransferSettings)) {
        self.change_settings(|settings| change(settings.transfer.get_or_insert_default()));
    }

    fn show_settings(&self) {
        let transfer = self.transfer_settings();
        let index = |values: &[&str], value: &str| values.iter().position(|v| *v == value).unwrap_or(0) as i32;
        let window = &self.window;
        window.set_direct_io(transfer.direct_io);
        window.set_hash_index(transfer.hash_index() as i32);
        window.set_hash_method(HASH_METHODS[transfer.hash_index()].1.into());
        window.set_verify_mode(index(&VERIFY_MODES, &transfer.verify_mode));
        window.set_conflict_policy(index(&CONFLICT_POLICIES, &transfer.conflict_policy));
        window.set_on_finish(index(&FINISH_ACTIONS, &transfer.on_finish));
        window.set_remember(self.settings.borrow().remember);
        let theme = self.settings.borrow().theme;
        window.set_theme(THEMES.iter().position(|t| *t == theme).unwrap_or(0) as i32);
        let dark = self.settings.borrow().is_dark();
        if window.get_dark() != dark {
            window.set_dark(dark);
            if let Some(hwnd) = self.hwnd() {
                popup::draw_outline(hwnd, dark);
            }
        }

        let language = texts::for_user(&self.settings.borrow());
        if self.language.replace(language).0 != language.0 || window.get_copy_text().is_empty() {
            self.show_language();
        }
    }

    fn show_language(&self) {
        let (window, (language, strings)) = (&self.window, self.language.get());
        self.context.language.set(language);
        window.set_rtl(language == "ar");
        window.global::<Say>().set_language(language.into());
        window.set_text_font(font_for(&format!("{}{}", strings.pause, strings.about), language, "Segoe UI").into());
        window.set_copy_text(strings.copy.into());
        window.set_move_text(strings.move_files.into());
        window.set_close_text(strings.close.into());
        window.set_labels(labels(language, strings));
        let languages = texts::all();
        window.set_language(languages.iter().position(|l| l.code == language).unwrap_or(0) as i32);
        let names = languages.iter().map(|l| choice(l.native_name, l.code));
        window.set_languages(ModelRc::new(VecModel::from_iter(names)));
        let methods = [
            format!("xxHash3-64, {}", either(language, "en hızlı, önerilen", "fastest, recommended")),
            format!("xxHash3-128, {}", either(language, "hızlı, daha uzun", "fast, longer")),
            format!("BLAKE3, {}", either(language, "kriptografik", "cryptographic")),
            format!("SHA-256, {}", either(language, "yaygın standart", "common standard")),
            format!("MD5, {}", either(language, "eski programlar için", "for older programs")),
        ];
        window.set_hash_methods(ModelRc::new(VecModel::from_iter(methods.iter().map(|m| choice(m, language)))));
        self.about.show_texts(self);
        self.history.show_language(self);
        self.rows.all_changed();
    }

    /// Changes the entries in Explorer's context menu, which takes a few seconds.
    fn change_context_menu(&self, register: bool) {
        self.window.set_menu_busy(true);
        let language = self.code();
        std::thread::spawn(move || {
            let done = if register {
                crate::register_shell_context_menu(language)
            } else {
                Ok(crate::unregister_shell_context_menu(language))
            };
            post(move |details| {
                details.window.set_menu_busy(false);
                match done {
                    Ok(text) => details.message(&text, MB_ICONINFORMATION),
                    Err(e) => details.message(&e, MB_ICONERROR),
                }
            });
            look_up_context_menu();
        });
    }

    // ---- The window itself ----

    fn drag(&self) {
        let mut at = POINT::default();
        let _ = unsafe { GetCursorPos(&mut at) };
        let limit = Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }));
        let double = self.last_press.replace(Some((Instant::now(), at))).is_some_and(|(time, place)| {
            time.elapsed() <= limit && (place.x - at.x).abs() <= 4 && (place.y - at.y).abs() <= 4
        });
        if double {
            self.last_press.set(None);
            return self.toggle_maximized();
        }
        self.window.window().with_winit_window(|window| {
            let _ = window.drag_window();
        });
    }

    fn toggle_maximized(&self) {
        let window = self.window.window();
        window.set_maximized(!window.is_maximized());
    }

    fn shrink(&self) {
        let window = self.window.window();
        window.set_maximized(false);
        let position = window.position();
        screens::show_compact(&self.app, &self.state, Some((position.x, position.y)));
    }
}

fn look_up_context_menu() {
    std::thread::spawn(|| {
        let registered = crate::is_shell_context_menu_registered();
        post(move |details| details.window.set_menu_registered(registered));
    });
}

/// What the elements of the window do.
fn connect(window: &DetailsWindow) {
    window.on_drag(|| with(Details::drag));
    window.on_minimize(|| with(|d| d.window.window().set_minimized(true)));
    window.on_toggle_maximize(|| with(Details::toggle_maximized));
    window.on_shrink(|| with(Details::shrink));
    let close = || {
        with(|d| {
            spawn(crate::shut_down(d.app.clone(), d.state.clone()));
        })
    };
    window.on_close_app(close);
    // Alt+F4 and the taskbar. The window stays until the transfer has been wound up.
    window.window().on_close_requested(move || {
        close();
        slint::CloseRequestResponse::KeepWindowShown
    });
    window.on_page_opened(|page| with(|d| d.page_opened(page)));
    window.on_clear_waiting(|| with(|d| jobs::clear(&d.state)));

    window.on_destination_edited(|_| with(Details::refresh));
    window.on_browse(|| with(|d| d.pick_destination(|_| ())));
    window.on_begin(|mode| with(|d| d.begin(mode.to_string())));
    window.on_pause_or_resume(|| {
        with(|d| {
            block_on(crate::toggle_pause(&d.state));
            d.refresh();
        })
    });
    window.on_cancel(|| {
        with(|d| {
            let (app, state) = (d.app.clone(), d.state.clone());
            spawn(async move { jobs::cancel(&app, &state).await });
        })
    });
    window.on_answer(|action| {
        with(|d| block_on(crate::answer_conflict(&d.state, action.to_string(), d.window.get_apply_to_all())))
    });

    window.on_row_pressed(|row, ctrl, shift| {
        with(|d| {
            d.desk.borrow_mut().press(row as usize, ctrl, shift);
            d.selection_changed();
        })
    });
    window.on_row_ticked(|row| {
        with(|d| {
            d.desk.borrow_mut().tick(row as usize);
            d.selection_changed();
        })
    });
    window.on_row_folded(|row| {
        with(|d| {
            d.desk.borrow_mut().fold(row as usize);
            d.list_changed();
        })
    });
    window.on_toggle_all(|| {
        with(|d| {
            d.desk.borrow_mut().toggle_all();
            d.selection_changed();
        })
    });
    window.on_row_opened(|row| {
        with(|d| {
            let row = d.desk.borrow().rows().get(row as usize).copied();
            d.show_in_folder(d.source_path(row));
        })
    });
    window.on_row_menu(|row, at| with(|d| d.open_menu(row, at)));
    window.on_command(|command| with(|d| d.command(command)));
    window.on_show_properties_file(|| with(|d| d.show_in_folder(d.properties_of.borrow().clone())));

    window.on_hash_chosen(|i| with(|d| d.change_transfer_settings(|s| s.hash_algorithm = HASH_METHODS[i as usize].0.into())));
    window.on_verify_mode_chosen(|i| with(|d| d.change_transfer_settings(|s| s.verify_mode = VERIFY_MODES[i as usize].into())));
    window.on_conflict_policy_chosen(|i| {
        with(|d| d.change_transfer_settings(|s| s.conflict_policy = CONFLICT_POLICIES[i as usize].into()))
    });
    window.on_on_finish_chosen(|i| with(|d| d.change_transfer_settings(|s| s.on_finish = FINISH_ACTIONS[i as usize].into())));
    window.on_direct_io_toggled(|| with(|d| d.change_transfer_settings(|s| s.direct_io = !s.direct_io)));
    window.on_remember_toggled(|| with(|d| d.change_settings(|s| s.remember = !s.remember)));
    window.on_language_chosen(|i| {
        with(|d| d.change_settings(|s| s.language = Some(texts::all()[i as usize].code.to_string())))
    });
    window.on_theme_chosen(|i| with(|d| d.change_settings(|s| s.theme = THEMES[i as usize])));
    window.on_register_menu(|| with(|d| d.change_context_menu(true)));
    window.on_unregister_menu(|| with(|d| d.change_context_menu(false)));

    window.on_update_check(|| with(|d| d.about.check(d)));
    window.on_update_download(|| with(|d| d.about.download(d)));
    window.on_update_install_staged(|| with(|d| d.about.install_staged(d)));
    window.on_update_keep_for_later(|| with(|d| d.about.keep_for_later(d)));

    window.window().on_winit_window_event(|_, event| {
        match event {
            WindowEvent::HoveredFile(_) => with(|d| d.window.set_dropping(true)),
            WindowEvent::HoveredFileCancelled => with(|d| d.window.set_dropping(false)),
            WindowEvent::DroppedFile(path) => with(|d| {
                let mut dropped = d.dropped.borrow_mut();
                dropped.push(path.to_string_lossy().to_string());
                if dropped.len() == 1 {
                    slint::Timer::single_shot(Duration::ZERO, || with(Details::receive_drop));
                }
            }),
            _ => {}
        }
        EventResult::Propagate
    });
}

/// An entry of a selection list.
fn choice(text: &str, language: &str) -> Choice {
    Choice { text: text.into(), font: font_for(text, language, "Segoe UI").into() }
}

fn method_name(method: HashAlgorithm) -> &'static str {
    match method {
        HashAlgorithm::XxHash3_64 => "xxHash3",
        HashAlgorithm::XxHash3_128 => "xxHash3-128",
        HashAlgorithm::Blake3 => "BLAKE3",
        HashAlgorithm::Sha256 => "SHA-256",
        HashAlgorithm::Sha1 => "SHA-1",
        HashAlgorithm::Md5 => "MD5",
    }
}

/// What the running or finished transfer is about, in one line.
fn transfer_headline(transfer: &CurrentTransferState, stage: Stage, asking: bool, language: &str) -> String {
    let t = |turkish, english| either(language, turkish, english).to_string();
    let stats = &transfer.stats;
    match stage {
        _ if asking => t("Cevabını bekliyor", "Waiting for your answer"),
        Stage::Paused => t("Duraklatıldı", "Paused"),
        Stage::Completed if stats.skipped_files > 0 => {
            skipped_text(stats.skipped_files, language)
        }
        Stage::Completed => t("Bitti, hepsi yerinde", "Done, everything has arrived"),
        Stage::Canceled => t("İptal edildi", "Canceled"),
        Stage::Failed => failure_text(stats.failed_files, language),
        _ if transfer.status == "scanning" => t("Dosyalar hesaplanıyor…", "Looking up the files…"),
        _ if stats.current_file_name.is_empty() => t("Başlıyor…", "Starting…"),
        _ => last_part(&stats.current_file_name).to_string(),
    }
}

/// What waits on the list for a start.
fn list_headline(desk: &Desk, size: u64, language: &str) -> String {
    match (desk.files().len(), desk.sources.len()) {
        (0, 0) => either(language, "Ne kopyalayalım?", "What shall we copy?").to_string(),
        (0, sources) => counted(language, sources, "{n} öğe hazır", "{n} item ready", "{n} items ready"),
        (files, _) => {
            let ready = counted(language, files, "{n} dosya hazır", "{n} file ready", "{n} files ready");
            listed(language, &[ready, format_bytes(size)])
        }
    }
}

/// The numbers of a list that no transfer has touched yet.
fn totals(files: &[FileItem]) -> deepnode_core::engine::stats::TransferStats {
    deepnode_core::engine::stats::TransferStats {
        total_files: files.len(),
        total_bytes: files.iter().map(|file| file.size).sum(),
        ..Default::default()
    }
}

pub fn file_kind(name: &str) -> FileKind {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "bin" | "iso" => FileKind::Archive,
        "mp4" | "mkv" | "avi" | "mov" | "webm" => FileKind::Video,
        "js" | "ts" | "rs" | "cpp" | "py" | "html" | "css" | "json" => FileKind::Code,
        "csv" | "xlsx" | "xls" => FileKind::Table,
        _ => FileKind::Other,
    }
}

fn file_row(desk: &Desk, row: Row, context: &RowContext) -> FileRow {
    let language = context.language.get();
    let t = |turkish, english| either(language, turkish, english);
    let share = |part: u64, whole: u64| if whole > 0 { (part as f64 / whole as f64) as f32 } else { 0.0 };
    match row {
        Row::Folder(index) => {
            let (folder, files) = (desk.folder(index), desk.folder_state(index));
            let state = if files.completed == files.files {
                RowState::Done
            } else if files.running {
                RowState::Current
            } else if files.failed > 0 {
                RowState::Failed
            } else if files.skipped == files.files {
                RowState::Skipped
            } else {
                RowState::Waiting
            };
            FileRow {
                kind: RowKind::Folder,
                name_font: font_for(&folder.name, language, "Segoe UI").into(),
                name: folder.name.as_str().into(),
                path: folder.path.as_str().into(),
                size: format_bytes(files.size).into(),
                state,
                note: match state {
                    RowState::Done => t("Tamamlandı", "Completed").into(),
                    RowState::Current => context.doing.borrow().as_str().into(),
                    RowState::Failed => t("Hata", "Failed").into(),
                    RowState::Skipped => t("Atlandı", "Skipped").into(),
                    RowState::Waiting => t("Bekliyor", "Waiting").into(),
                },
                fraction: if state == RowState::Current { share(files.copied, files.size) } else { 0.0 },
                selected: files.selected == files.files,
                partly: files.selected > 0 && files.selected < files.files,
                count: format!("{}/{}", files.completed, files.files).into(),
                collapsed: desk.is_folded(index),
                ..Default::default()
            }
        }
        Row::File(index) => {
            let file = &desk.files()[index];
            let inside = desk.belongs_to_folder(index);
            let name = match file.relative_path.to_string_lossy() {
                name if name.is_empty() => last_part(&file.src_path.to_string_lossy()).to_string(),
                // The name of the folder is in the row above.
                name if inside => name.split_once(['\\', '/']).map_or(name.to_string(), |(_, rest)| rest.to_string()),
                name => name.to_string(),
            };
            let state = match file.status {
                FileItemStatus::Completed => RowState::Done,
                FileItemStatus::Failed => RowState::Failed,
                FileItemStatus::Skipped => RowState::Skipped,
                FileItemStatus::Copying | FileItemStatus::Verifying => RowState::Current,
                _ => RowState::Waiting,
            };
            FileRow {
                kind: RowKind::File,
                name_font: font_for(&name, language, "Segoe UI").into(),
                file_kind: file_kind(&name),
                name: name.into(),
                path: file.src_path.to_string_lossy().as_ref().into(),
                size: format_bytes(file.size).into(),
                state,
                note: match state {
                    RowState::Done if file.dst_hash.is_some() => {
                        format!("{} ({})", t("Doğrulandı", "Verified"), context.method.get()).into()
                    }
                    RowState::Done => t("Kopyalandı", "Copied").into(),
                    RowState::Current => context.doing.borrow().as_str().into(),
                    RowState::Failed => match &file.error_message {
                        Some(error) => error_text(language, error).into(),
                        None => t("Başarısız", "Failed").into(),
                    },
                    RowState::Skipped => t("Atlandı", "Skipped").into(),
                    RowState::Waiting if file.status == FileItemStatus::Canceled => t("İptal Edildi", "Canceled").into(),
                    RowState::Waiting => t("Bekliyor", "Waiting").into(),
                },
                fraction: if state == RowState::Current { share(file.bytes_transferred, file.size) } else { 0.0 },
                selected: desk.is_selected(row),
                inside,
                ..Default::default()
            }
        }
        Row::Source(index) => {
            let source = &desk.sources[index];
            let name = last_part(source);
            FileRow {
                kind: RowKind::Source,
                name: name.into(),
                name_font: font_for(name, language, "Segoe UI").into(),
                file_kind: file_kind(name),
                path: source.as_str().into(),
                size: "-".into(),
                state: RowState::Waiting,
                note: t("Hazır", "Ready").into(),
                selected: desk.is_selected(row),
                ..Default::default()
            }
        }
    }
}

/// The speed at every point of the way.
#[derive(Default)]
struct Curve {
    /// Share of the bytes from 0 to 1, and bytes per second there.
    points: Vec<(f32, f32)>,
    peak: f32,
}

impl Curve {
    fn add(&mut self, share: f32, speed: f32) {
        self.peak = self.peak.max(speed);
        let before = self.points.len().checked_sub(2).map(|i| self.points[i].0);
        match self.points.last_mut() {
            Some(last) if share < last.0 => {} // a retry begins earlier; its files are not in order
            // The last point moves along until it is far enough from the one before.
            Some(last) if before.is_some_and(|before| share - before < CURVE_STEP) => {
                *last = (share, last.1 * 0.7 + speed * 0.3);
            }
            _ => self.points.push((share, speed)),
        }
    }

    /// Goes on to where the transfer stands: the last files are quicker than the updates.
    fn finish(&mut self, share: f32) -> bool {
        let last = self.points.last().copied().filter(|last| last.0 < share);
        self.points.extend(last.map(|last| (share, last.1)));
        last.is_some()
    }

    /// In pixels, in the lower part of the box: the texts are above it. `mirrored` starts on the right.
    fn outline(&self, width: f32, height: f32, closed: bool, mirrored: bool) -> String {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else { return String::new() };
        if self.points.len() < 2 {
            return String::new();
        }
        let highest = self.points.iter().map(|point| point.1).fold(50.0 * 1_048_576.0, f32::max);
        let x = |share: f32| if mirrored { width - share * width } else { share * width };
        let rise = |speed: f32| speed / highest * height * CURVE_HEIGHT;
        let mut outline = String::new();
        for (i, &(share, speed)) in self.points.iter().enumerate() {
            let letter = if i == 0 { 'M' } else { 'L' };
            outline += &format!("{letter}{:.1} {:.1} ", x(share), height - rise(speed));
        }
        if closed {
            // Down, back along the lower edge and up again, around the corners of the box.
            let inwards = if mirrored { -1.0 } else { 1.0 };
            let corner = |share: f32, speed| (CORNER - share * width).min(rise(speed)).clamp(0.0, last.0 * width / 2.0);
            let (front, behind) = (corner(1.0 - last.0, last.1), corner(first.0, first.1));
            let (end, start) = (x(last.0), x(first.0));
            outline += &format!("L{end:.1} {:.1} Q{end:.1} {height:.1} {:.1} {height:.1} ", height - front, end - inwards * front);
            outline += &format!("L{:.1} {height:.1} Q{start:.1} {height:.1} {start:.1} {:.1} Z", start + inwards * behind, height - behind);
        }
        outline
    }
}

/// A number the way the language writes it: 1.234.567 or 1,234,567.
fn grouped(number: u64, language: &str) -> String {
    let digits = number.to_string();
    let separator = match language {
        "tr" | "de" | "es" | "it" | "pt" | "nl" | "id" | "vi" => '.',
        "fr" | "ru" | "uk" | "pl" | "sv" => '\u{a0}',
        _ => ',',
    };
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(separator);
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(language: &'static str) -> RowContext {
        RowContext {
            language: Cell::new(language),
            doing: RefCell::new("1.5 GB/s".into()),
            method: Cell::new("BLAKE3"),
        }
    }

    fn desk(files: Vec<FileItem>) -> Desk {
        let mut desk = Desk::default();
        desk.set_sources(vec![r"D:\Proje".into(), r"D:\film.mkv".into()]);
        desk.set_preview(files);
        desk
    }

    fn file(id: u64, path: &str, status: FileItemStatus) -> FileItem {
        let relative = PathBuf::from(path.trim_start_matches(r"D:\"));
        FileItem { status, bytes_transferred: 25, ..FileItem::new(id, path.into(), PathBuf::new(), relative, 100) }
    }

    #[test]
    fn rows_say_what_happens_to_their_file() {
        let verified = FileItem { dst_hash: Some("ab".into()), ..file(2, r"D:\Proje\b.zip", FileItemStatus::Completed) };
        let failed = FileItem { error_message: Some("dolu".into()), ..file(4, r"D:\film.mkv", FileItemStatus::Failed) };
        let desk = desk(vec![
            file(1, r"D:\Proje\a.txt", FileItemStatus::Copying),
            verified,
            file(3, r"D:\Proje\c.rs", FileItemStatus::Completed),
            failed,
        ]);
        let rows: Vec<FileRow> = desk.rows().iter().map(|&row| file_row(&desk, row, &context("tr"))).collect();
        let notes: Vec<&str> = rows.iter().map(|row| row.note.as_str()).collect();
        assert_eq!(notes, ["1.5 GB/s", "1.5 GB/s", "Doğrulandı (BLAKE3)", "Kopyalandı", "dolu"]);
        assert_eq!((rows[0].count.as_str(), rows[0].fraction), ("2/3", 0.75));
        assert_eq!((rows[1].name.as_str(), rows[1].fraction, rows[1].inside), ("a.txt", 0.25, true));
        assert_eq!((rows[4].file_kind, rows[4].state, rows[4].inside), (FileKind::Video, RowState::Failed, false));
    }

    #[test]
    fn a_list_without_known_files_shows_its_sources() {
        let desk = desk(vec![]);
        let row = file_row(&desk, desk.rows()[1], &context("en"));
        assert_eq!((row.kind, row.name.as_str(), row.size.as_str(), row.note.as_str()), (RowKind::Source, "film.mkv", "-", "Ready"));
    }

    #[test]
    fn the_headline_says_what_waits_or_runs() {
        assert_eq!(list_headline(&Desk::default(), 0, "tr"), "Ne kopyalayalım?");
        assert_eq!(list_headline(&desk(vec![]), 0, "en"), "2 items ready");
        let files = vec![file(1, r"D:\Proje\a.txt", FileItemStatus::Pending)];
        assert_eq!(list_headline(&desk(files), 100, "tr"), "1 dosya hazır, 100.0 B");

        let mut transfer = CurrentTransferState { status: "transferring".into(), ..Default::default() };
        transfer.stats.current_file_name = r"Proje\a.txt".into();
        assert_eq!(transfer_headline(&transfer, Stage::Running, false, "tr"), "a.txt");
        assert_eq!(transfer_headline(&transfer, Stage::Running, true, "tr"), "Cevabını bekliyor");
        transfer.stats.failed_files = 3;
        assert_eq!(transfer_headline(&transfer, Stage::Failed, false, "tr"), "3 dosya aktarılamadı");
    }

    #[test]
    fn the_speed_curve_goes_as_far_as_the_transfer() {
        let mut curve = Curve::default();
        assert_eq!(curve.outline(200.0, 100.0, true, false), "");
        curve.add(0.0, 0.0);
        curve.add(0.5, 100.0 * 1_048_576.0);
        assert_eq!(curve.outline(200.0, 100.0, false, false), "M0.0 100.0 L100.0 40.0 ");
        assert_eq!(curve.outline(200.0, 100.0, false, true), "M200.0 100.0 L100.0 40.0 ");
        let closed = curve.outline(200.0, 100.0, true, false);
        assert!(closed.ends_with("L100.0 100.0 Q100.0 100.0 100.0 100.0 L0.0 100.0 Q0.0 100.0 0.0 100.0 Z"), "{closed}");
        curve.add(1.0, 100.0 * 1_048_576.0);
        assert!(curve.outline(200.0, 100.0, true, false).contains("L200.0 86.0 Q200.0 100.0 186.0 100.0 "));
    }

    #[test]
    fn the_speed_curve_stays_small_during_long_transfers() {
        let mut curve = Curve::default();
        (0..=100_000).for_each(|i| curve.add(i as f32 / 100_000.0, i as f32));
        assert!(curve.points.len() < 300, "{} points", curve.points.len());
        assert_eq!((curve.points.last().unwrap().0, curve.peak), (1.0, 100_000.0));
        curve.add(0.2, 5.0);
        assert_eq!(curve.points.last().unwrap().0, 1.0);
        assert!(!curve.finish(1.0));
        let mut short = Curve::default();
        short.add(0.3, 7.0);
        assert!(short.finish(1.0) && short.points[1] == (1.0, 7.0));
    }

    #[test]
    fn large_numbers_are_grouped() {
        assert_eq!(grouped(1_234_567, "tr"), "1.234.567");
        assert_eq!(grouped(999, "en"), "999");
        assert_eq!(grouped(1000, "en"), "1,000");
    }
}
