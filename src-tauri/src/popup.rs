//! The small window that asks, after a paste or drop, whether Explorer or DeepNode Copy does the
//! work. It runs in a process of its own without WebView2, so it opens at once and closing it
//! cannot touch a running transfer. On unix there is no choice window: jobs go to the list at once.
//! Message boxes, the hand-over command line and the window placement are shared.

#[cfg(windows)]
use std::cell::{Cell, RefCell};
#[cfg(windows)]
use std::process::{Child, Command};
#[cfg(windows)]
use std::rc::Rc;
#[cfg(windows)]
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
#[cfg(windows)]
use slint::ComponentHandle;
#[cfg(windows)]
use windows::core::{HSTRING, PCWSTR};
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, POINT, RECT};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
#[cfg(windows)]
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, GetCursorPos, MessageBoxW, SetForegroundWindow, IDCANCEL, IDNO, IDYES, MB_ICONERROR,
    MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNOCANCEL,
};

#[cfg(windows)]
use crate::desk::last_part;
#[cfg(windows)]
use crate::{jobs, log_engine};
#[cfg(windows)]
use crate::settings::{self, Choice, Settings};
#[cfg(windows)]
use crate::signals::{self, Signal, Takeover};
use crate::texts::{error_text, Strings};
#[cfg(windows)]
use crate::texts::{self, either, font_for};
#[cfg(windows)]
use crate::ui::ChoicePopup;

/// Logical size of the window, as laid out in `ui/popup.slint`.
#[cfg(windows)]
const POPUP_SIZE: (f64, f64) = (480.0, 220.0);

/// How long the answered window waits for the main window before it closes anyway.
#[cfg(windows)]
const TAKEOVER_LIMIT: Duration = Duration::from_secs(20);

/// The copy or move to ask about.
#[cfg(windows)]
pub struct Request {
    pub sources: Vec<String>,
    pub destination: String,
    pub move_files: bool,
    /// Physical screen point for the window's top-left corner; the mouse pointer when missing.
    pub anchor: Option<(i32, i32)>,
    /// DeepNode Copy was picked by name in a menu.
    pub named: bool,
}

/// Asks the user and carries out the answer. Returns when this process has nothing left to do.
#[cfg(windows)]
pub fn run(request: Request) {
    let _work = Signal::raise(signals::POPUP_WORK);
    // Before anything asks for coordinates: `anchor` is in physical pixels.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    std::panic::set_hook(Box::new(|info| log_engine(&format!("choice window: PANIC: {info}"))));

    let settings = settings::load(&settings::path()).unwrap_or_default();
    let (language, strings) = texts::for_user(&settings);

    match settings.settled(request.named) {
        Some(Choice::Explorer) => {
            log_engine("remembered choice: Explorer");
            return leave_to_explorer(&request, strings);
        }
        Some(Choice::DeepnodeCopy) => match hand_over_unseen(&request) {
            Ok(()) => return log_engine("remembered choice: DeepNode Copy"),
            // Better to ask than to lose the job.
            Err(e) => log_engine(&format!("the remembered choice failed, asking instead: {e}")),
        },
        None => {}
    }

    let request = Rc::new(request);
    let answer = Rc::new(Cell::new(None));
    let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        show(&request, &settings, language, strings, &answer)
    }));
    let failure = match shown {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some("panic".to_string()),
    };
    if let Some(reason) = failure {
        log_engine(&format!("choice window failed: {reason}"));
        if answer.get().is_none() {
            answer.set(ask_with_message_box(&request, language));
            if answer.get() == Some(Choice::DeepnodeCopy) {
                if let Err(e) = HandOver::start(&request, request.anchor) {
                    show_error(strings, &e.to_string());
                }
            }
        }
    }

    log_engine(&format!("choice window closed: answer={:?}", answer.get()));
    if answer.get() == Some(Choice::Explorer) {
        leave_to_explorer(&request, strings);
    }
}

#[cfg(windows)]
fn leave_to_explorer(request: &Request, strings: &Strings) {
    if let Err(e) = explorer_copy(request) {
        log_engine(&format!("Explorer copy failed: {e}"));
        show_error(strings, &e);
    }
}

/// Passes the job on without a window, and waits until the main app has it.
#[cfg(windows)]
fn hand_over_unseen(request: &Request) -> std::io::Result<()> {
    let mut hand_over = HandOver::start(request, request.anchor)?;
    loop {
        match hand_over.progress() {
            Progress::Waiting => std::thread::sleep(Duration::from_millis(30)),
            Progress::Done => return Ok(()),
            Progress::Failed => return Err(std::io::Error::other("the main app ended")),
        }
    }
}

/// Everything on the window that stays as it is while it is open.
#[cfg(windows)]
fn fill_texts(popup: &ChoicePopup, request: &Request, settings: &Settings, language: &str, strings: &Strings) {
    let latin = "Segoe UI";
    let source = match request.sources.as_slice() {
        [first, rest @ ..] if !rest.is_empty() => format!("{first} (+{} {})", rest.len(), strings.selected_items),
        [first, ..] => first.clone(),
        [] => String::new(),
    };
    let name = last_part(request.sources.first().map_or("", String::as_str));
    let heading = match request.sources.len() {
        0 | 1 => format!("{}: {name}", if request.move_files { strings.move_files } else { strings.copy }),
        count => format!("{}: {name} (+{})", if request.move_files { strings.move_files } else { strings.copy }, count - 1),
    };
    let hint = format!("1, 2, Enter. Esc: {}", strings.cancel);
    popup.set_dark(settings.is_dark());
    popup.set_text_font(font_for(strings.copy, language, "Segoe UI").into());
    popup.set_heading_font(font_for(&heading, language, "Segoe UI").into());
    popup.set_heading(heading.into());
    popup.set_close_label(strings.close.into());
    popup.set_app_title(strings.app_title.into());
    popup.set_source_font(font_for(&source, language, latin).into());
    popup.set_source(source.into());
    popup.set_destination_font(font_for(&request.destination, language, latin).into());
    popup.set_destination(request.destination.as_str().into());
    popup.set_cancel_hint_font(font_for(&hint, language, latin).into());
    popup.set_cancel_hint(hint.into());
    popup.set_version(env!("CARGO_PKG_VERSION").into());
    popup.set_rtl(language == "ar");
    popup.set_remember(settings.remember);
    popup.set_selected(if settings.preselected() == Choice::Explorer { 0 } else { 1 });
    let t = |turkish, english| either(language, turkish, english);
    popup.set_settings_label(t("Bu pencerenin ayarları", "Settings of this window").into());
    popup.set_remember_label(t("Son seçimi hatırla", "Remember the last choice").into());
    popup.set_remember_description(
        t(
            "Bir daha bu pencere açılmaz, iş son seçtiğin programla hemen başlar. Pencereyi Ayarlar'dan geri getirebilirsin.",
            "This window won't open again. Jobs start right away with the program you chose last. You can turn this off in the settings.",
        )
        .into(),
    );
}

/// How this program would do it with the present settings.
#[cfg(windows)]
fn way_of_working(settings: &Settings, language: &str) -> String {
    let transfer = settings.transfer.clone().unwrap_or_default();
    let verified = match transfer.verified_by() {
        Some(method) => format!("{} ({method})", either(language, "Kopyayı doğrular", "Verifies the copy")),
        None => either(language, "Doğrulama kapalı", "Verification off").to_string(),
    };
    if transfer.direct_io { format!("{verified}, Direct I/O") } else { verified }
}

#[cfg(windows)]
fn show(
    request: &Rc<Request>,
    settings: &Settings,
    language: &'static str,
    strings: &'static Strings,
    answer: &Rc<Cell<Option<Choice>>>,
) -> Result<(), slint::PlatformError> {
    use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
    // The software renderer keeps the process at a few megabytes; a GPU context costs over 100 MB.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(|attributes| attributes.with_corner_preference(CornerPreference::Round))
        .select()?;

    let popup = ChoicePopup::new()?;
    fill_texts(&popup, request, settings, language, strings);

    // Says whether the job would start now or wait, and follows a transfer that ends meanwhile.
    let describe_deepnode = {
        let popup = popup.as_weak();
        let direct = way_of_working(settings, language);
        let queued = either(
            language,
            "Sıraya eklenir, şu anki aktarım bitince başlar",
            "Added to the queue, starts after the current transfer",
        );
        let needed = jobs::disks_of(&request.sources, &request.destination);
        move || {
            let text = if signals::has_to_wait(&needed) { queued } else { direct.as_str() };
            if let Some(popup) = popup.upgrade() {
                popup.set_deepnode_subtitle_font(font_for(text, language, "Segoe UI").into());
                popup.set_deepnode_subtitle(text.into());
            }
        }
    };
    describe_deepnode();
    let queue_timer = slint::Timer::default();
    queue_timer.start(slint::TimerMode::Repeated, Duration::from_millis(300), describe_deepnode);

    popup.on_remember_toggled(|remember| store(|s| s.remember = remember));
    popup.on_dismiss({
        let popup = popup.as_weak();
        move || {
            let _ = popup.unwrap().hide();
        }
    });
    popup.on_drag({
        let popup = popup.as_weak();
        move || {
            popup.unwrap().window().with_winit_window(|window| {
                let _ = window.drag_window();
            });
        }
    });

    let takeover_timer = Rc::new(slint::Timer::default());
    popup.on_choose({
        let (popup, request, answer) = (popup.as_weak(), Rc::clone(request), Rc::clone(answer));
        move |index| {
            let window = popup.unwrap();
            if index == 0 {
                store(|s| s.last_choice = Some(Choice::Explorer));
                answer.set(Some(Choice::Explorer));
                let _ = window.hide();
                return;
            }
            store(|s| s.last_choice = Some(Choice::DeepnodeCopy));
            let position = window.window().position();
            let hand_over = match HandOver::start(&request, Some((position.x, position.y))) {
                Ok(hand_over) => RefCell::new(hand_over),
                Err(e) => return show_error_beside_window(strings, e.to_string()),
            };
            answer.set(Some(Choice::DeepnodeCopy));
            window.set_submitted(true);
            // Stay on screen until the main window is there, instead of leaving a gap.
            let (popup, answer) = (popup.clone(), Rc::clone(&answer));
            let timer = Rc::downgrade(&takeover_timer);
            takeover_timer.start(slint::TimerMode::Repeated, Duration::from_millis(30), move || {
                let progress = hand_over.borrow_mut().progress();
                if progress == Progress::Waiting {
                    return;
                }
                if let Some(timer) = timer.upgrade() {
                    timer.stop();
                }
                let Some(window) = popup.upgrade() else { return };
                if progress == Progress::Failed {
                    // The request is still here: let the user answer again.
                    answer.set(None);
                    window.set_submitted(false);
                    show_error_beside_window(strings, "DeepNode Copy".to_string());
                } else {
                    let _ = window.hide();
                }
            });
        }
    });

    if let Some(target) = target_rect(request.anchor, POPUP_SIZE) {
        popup.window().set_position(slint::PhysicalPosition::new(target.left, target.top));
    }
    popup.show()?;
    popup.invoke_focus_selected();
    slint::Timer::single_shot(Duration::ZERO, {
        let popup = popup.as_weak();
        move || {
            if let Some(popup) = popup.upgrade() {
                bring_to_front(&popup);
            }
        }
    });
    log_engine(&format!("choice window opened (PID: {})", std::process::id()));
    slint::run_event_loop()?;
    popup.hide()
}

/// The Windows handle of a window that is on screen.
#[cfg(windows)]
pub fn handle_of(window: &slint::Window) -> Option<HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.with_winit_window(|window| match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    });
    handle.flatten()
}

/// Lets Windows 11 draw an outline along its rounded corners. False where it cannot.
#[cfg(windows)]
pub fn draw_outline(hwnd: HWND, dark: bool) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR};
    let color: u32 = if dark { 0x0053_4941 } else { 0x00ba_bfb3 }; // `Look.edge` as 0xBBGGRR
    unsafe { DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &color as *const u32 as *const _, 4) }.is_ok()
}

/// Foreground rights come from the shell extension that started this process.
#[cfg(windows)]
fn bring_to_front(popup: &ChoicePopup) {
    let Some(hwnd) = handle_of(popup.window()) else { return };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    popup.set_own_outline(!draw_outline(hwnd, popup.get_dark()));
}

#[cfg(windows)]
fn store(change: impl FnOnce(&mut Settings)) {
    if let Err(e) = settings::update(&settings::path(), change) {
        log_engine(&format!("settings.json could not be written: {e}"));
    }
}

#[cfg(windows)]
#[derive(PartialEq)]
enum Progress {
    Waiting,
    Done,
    Failed,
}

/// Passes an answered job to the main app: the new process hands it to a running instance or
/// becomes the main app itself.
#[cfg(windows)]
struct HandOver {
    child: Child,
    takeover: Option<Takeover>,
    since: Instant,
}

#[cfg(windows)]
impl HandOver {
    fn start(request: &Request, position: Option<(i32, i32)>) -> std::io::Result<Self> {
        let mode = if request.move_files { "move" } else { "copy" };
        let mut command = Command::new(std::env::current_exe()?);
        command.args(chosen_args(&request.sources, &request.destination, mode, position)?);
        let takeover = Takeover::new();
        if let Some(takeover) = &takeover {
            takeover.pass_to(&mut command);
        }
        let child = command.spawn()?;
        let _ = unsafe { AllowSetForegroundWindow(child.id()) };
        Ok(Self { child, takeover, since: Instant::now() })
    }

    fn progress(&mut self) -> Progress {
        match self.child.try_wait() {
            Ok(Some(status)) if !status.success() => Progress::Failed,
            Ok(Some(_)) => Progress::Done,
            _ if self.takeover.as_ref().is_some_and(Takeover::happened) => Progress::Done,
            _ if self.since.elapsed() > TAKEOVER_LIMIT => Progress::Done,
            _ => Progress::Waiting,
        }
    }
}

/// Command line that hands an answered job to the main app. The sources travel in a list file,
/// which whoever runs the job deletes.
pub fn chosen_args(
    sources: &[String],
    destination: &str,
    mode: &str,
    position: Option<(i32, i32)>,
) -> std::io::Result<Vec<String>> {
    let list = std::env::temp_dir().join(format!("deepnode_list_{}.tmp", uuid::Uuid::new_v4()));
    // The list is read line by line; Windows writes its usual two characters.
    let separator = if cfg!(windows) { "\r\n" } else { "\n" };
    std::fs::write(&list, sources.join(separator))?;
    let mut args = vec!["--chosen".to_string()];
    if let Some((x, y)) = position {
        args.extend(["--pos".to_string(), format!("{x},{y}")]);
    }
    args.extend(["--mode".to_string(), mode.to_string()]);
    args.push(format!("*{}", list.display()));
    args.extend(["--target".to_string(), destination.to_string()]);
    Ok(args)
}

/// Lets Windows itself do the copy, with its own progress window and conflict questions.
#[cfg(windows)]
fn explorer_copy(request: &Request) -> Result<(), String> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMMKDIR, FO_COPY, FO_MOVE, SHFILEOPSTRUCTW,
    };

    if request.sources.is_empty() || request.destination.is_empty() {
        return Err("Kaynak dosya veya klasör belirtilmedi".to_string());
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok());

    // Selected explicitly by the user: keep the CopyHook extension from intercepting this
    // operation again and reopening the choice window.
    let _suppression = deepnode_core::shell_suppress::CopyHookSuppression::activate();

    // Both lists end with an additional null character.
    let mut from: Vec<u16> = request.sources.iter().flat_map(|s| s.encode_utf16().chain([0])).collect();
    from.push(0);
    let to: Vec<u16> = request.destination.encode_utf16().chain([0, 0]).collect();

    let mut operation = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: if request.move_files { FO_MOVE } else { FO_COPY },
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR(to.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR).0 as u16,
        fAnyOperationsAborted: BOOL(0),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result != 0 {
        return Err(format!("Windows Gezgini hatası: {result}"));
    }
    if operation.fAnyOperationsAborted.as_bool() {
        return Err("Windows Gezgini işlemi iptal edildi".to_string());
    }
    Ok(())
}

/// The buttons of a message box, without the flags of Windows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MessageButtons {
    Ok,
    YesNoCancel,
}

/// What a message box is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Error,
    Question,
    Information,
    Warning,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MessageAnswer {
    Ok,
    Yes,
    No,
    Cancel,
}

#[cfg(windows)]
pub fn message_box(text: &str, buttons: MessageButtons, kind: MessageKind) -> MessageAnswer {
    let style = match buttons {
        MessageButtons::Ok => MB_OK,
        MessageButtons::YesNoCancel => MB_YESNOCANCEL,
    } | match kind {
        MessageKind::Error => MB_ICONERROR,
        MessageKind::Question => MB_ICONQUESTION,
        MessageKind::Information => MB_ICONINFORMATION,
        MessageKind::Warning => MB_ICONWARNING,
    };
    let (text, title) = (HSTRING::from(text), HSTRING::from("DeepNode Copy"));
    match unsafe { MessageBoxW(None, &text, &title, style | MB_TOPMOST | MB_SETFOREGROUND) } {
        IDYES => MessageAnswer::Yes,
        IDNO => MessageAnswer::No,
        IDCANCEL => MessageAnswer::Cancel,
        _ => MessageAnswer::Ok,
    }
}

#[cfg(unix)]
pub fn message_box(text: &str, buttons: MessageButtons, kind: MessageKind) -> MessageAnswer {
    let dialog = rfd::MessageDialog::new()
        .set_title("DeepNode Copy")
        .set_description(text)
        .set_level(match kind {
            MessageKind::Error => rfd::MessageLevel::Error,
            MessageKind::Warning => rfd::MessageLevel::Warning,
            _ => rfd::MessageLevel::Info,
        })
        .set_buttons(match buttons {
            MessageButtons::Ok => rfd::MessageButtons::Ok,
            MessageButtons::YesNoCancel => rfd::MessageButtons::YesNoCancel,
        });
    match dialog.show() {
        rfd::MessageDialogResult::Yes => MessageAnswer::Yes,
        rfd::MessageDialogResult::No => MessageAnswer::No,
        rfd::MessageDialogResult::Cancel => MessageAnswer::Cancel,
        _ => MessageAnswer::Ok,
    }
}

pub fn show_error(strings: &Strings, reason: &str) {
    message_box(
        &format!("{}: {}", strings.status_failed, error_text(strings.code, reason)),
        MessageButtons::Ok,
        MessageKind::Error,
    );
}

/// Reports a failure while the window stays usable. On a thread of its own, because a message
/// box would run a second event loop inside the window callback that opened it.
#[cfg(windows)]
fn show_error_beside_window(strings: &'static Strings, reason: String) {
    std::thread::spawn(move || show_error(strings, &reason));
}

/// The same question without our own window, for when that one cannot be drawn.
#[cfg(windows)]
fn ask_with_message_box(request: &Request, language: &str) -> Option<Choice> {
    let answers = either(
        language,
        "Evet: DeepNode Copy\nHayır: Windows Gezgini",
        "Yes: DeepNode Copy\nNo: Windows Explorer",
    );
    let source = request.sources.first().map(String::as_str).unwrap_or_default();
    let text = format!("{source}\n→ {}\n\n{answers}", request.destination);
    match message_box(&text, MessageButtons::YesNoCancel, MessageKind::Question) {
        MessageAnswer::Yes => Some(Choice::DeepnodeCopy),
        MessageAnswer::No => Some(Choice::Explorer),
        _ => None,
    }
}

/// Where a window of the given logical size goes, in physical pixels: its top-left corner at
/// `anchor` or at the mouse pointer, moved as far as needed to stay on that monitor.
#[cfg(windows)]
pub fn target_rect(anchor: Option<(i32, i32)>, logical: (f64, f64)) -> Option<RECT> {
    let at = match anchor {
        Some((x, y)) => POINT { x, y },
        None => {
            let mut pointer = POINT::default();
            unsafe { GetCursorPos(&mut pointer) }.ok()?;
            pointer
        }
    };
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    let scale = dpi.max(96) as f64 / 96.0;
    let size = ((logical.0 * scale).round() as i32, (logical.1 * scale).round() as i32);
    Some(fit(info.rcWork, at, size))
}

/// The same in the middle of the screen the mouse pointer is on.
#[cfg(windows)]
pub fn centered_rect(logical: (f64, f64)) -> Option<RECT> {
    let mut pointer = POINT::default();
    unsafe { GetCursorPos(&mut pointer) }.ok()?;
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetMonitorInfoW(MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST), &mut info) };
    let work = info.rcWork;
    let size = target_rect(Some((work.left, work.top)), logical)?;
    let left = (work.left + work.right - (size.right - size.left)) / 2;
    let top = (work.top + work.bottom - (size.bottom - size.top)) / 2;
    target_rect(Some((left, top)), logical)
}

/// The top-left corner of a window. On unix only its existence is asked for; `Placement` handles
/// positioning after the window is shown.
#[cfg(unix)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
}

#[cfg(unix)]
pub fn target_rect(_anchor: Option<(i32, i32)>, _logical: (f64, f64)) -> Option<Rect> {
    None
}

#[cfg(unix)]
pub fn centered_rect(_logical: (f64, f64)) -> Option<Rect> {
    None
}

/// Places a frameless window in the middle of the monitor on unix when it is first shown, and puts
/// it back where the user moved it if it is hidden and shown again during the same run.
#[cfg(unix)]
#[derive(Default)]
pub struct Placement {
    placed_at: std::cell::Cell<Option<(i32, i32)>>,
    moved_to: std::cell::Cell<Option<(i32, i32)>>,
    dragged: std::cell::Cell<bool>,
}

#[cfg(unix)]
impl Placement {
    /// Call right after `show()` when the window was not on screen before. Returns `false` if the
    /// native window does not exist yet (or has no size yet) so the caller can try once more.
    pub fn apply(&self, window: &slint::Window) -> bool {
        enum Outcome {
            Retry,
            Skip,
            Placed((i32, i32)),
        }
        let moved_to = self.moved_to.get();
        let outcome = window.with_winit_window(|window| {
            let target = match moved_to {
                Some((x, y)) => winit::dpi::PhysicalPosition::new(x, y),
                None => {
                    let Some(monitor) = window.current_monitor().or_else(|| window.primary_monitor()) else {
                        return Outcome::Skip;
                    };
                    let size = window.outer_size();
                    if size.width == 0 || size.height == 0 {
                        return Outcome::Retry;
                    }
                    let screen = monitor.size();
                    if screen.width == 0 || screen.height == 0 {
                        return Outcome::Skip;
                    }
                    center_position(monitor.position(), screen, size)
                }
            };
            window.set_outer_position(target);
            Outcome::Placed((target.x, target.y))
        });
        match outcome {
            Some(Outcome::Placed(at)) => {
                self.placed_at.set(Some(at));
                true
            }
            Some(Outcome::Skip) => {
                self.placed_at.set(None);
                true
            }
            Some(Outcome::Retry) | None => false,
        }
    }

    /// Notes that the user dragged the window, in case no monitor was known when it first opened.
    pub fn note_drag(&self) {
        self.dragged.set(true);
    }

    /// Call right before `hide()`, while the native window still knows where it sits.
    pub fn remember(&self, window: &slint::Window) {
        if !window.is_visible() {
            return;
        }
        let pos = window
            .with_winit_window(|window| {
                let normal = !window.is_minimized().unwrap_or(false) && !window.is_maximized();
                normal.then(|| window.outer_position().ok()).flatten()
            })
            .flatten();
        let Some(pos) = pos else { return };
        let at = (pos.x, pos.y);
        if self.placed_at.get().is_some_and(|placed| placed != at)
            || (self.placed_at.get().is_none() && self.dragged.get())
        {
            self.moved_to.set(Some(at));
        }
    }
}

#[cfg(unix)]
fn center_position(
    origin: winit::dpi::PhysicalPosition<i32>,
    screen: winit::dpi::PhysicalSize<u32>,
    window: winit::dpi::PhysicalSize<u32>,
) -> winit::dpi::PhysicalPosition<i32> {
    let x = origin.x.saturating_add((screen.width.saturating_sub(window.width) / 2) as i32);
    let y = origin.y.saturating_add((screen.height.saturating_sub(window.height) / 2) as i32);
    winit::dpi::PhysicalPosition::new(x, y)
}

/// Shifts, never flips, a window that would leave the work area (the screen without taskbar).
#[cfg(windows)]
fn fit(work: RECT, at: POINT, (width, height): (i32, i32)) -> RECT {
    let left = at.x.min(work.right - width).max(work.left);
    let top = at.y.min(work.bottom - height).max(work.top);
    RECT { left, top, right: left + width, bottom: top + height }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn window_opens_at_the_pointer_and_stays_on_screen() {
        let work = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        let at = |x, y| {
            let r = fit(work, POINT { x, y }, (600, 275));
            assert_eq!((r.right - r.left, r.bottom - r.top), (600, 275));
            (r.left, r.top)
        };
        assert_eq!(at(-1000, 300), (-1000, 300));
        assert_eq!(at(-10, 1030), (-600, 765), "bottom right corner");
        assert_eq!(at(-1930, -5), (-1920, 0), "top left corner");
    }

    #[test]
    fn window_larger_than_the_screen_keeps_its_top_left_corner_visible() {
        let work = RECT { left: 0, top: 0, right: 500, bottom: 200 };
        let r = fit(work, POINT { x: 100, y: 100 }, (600, 275));
        assert_eq!((r.left, r.top), (0, 0));
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use winit::dpi::{PhysicalPosition, PhysicalSize};

    #[test]
    fn window_centers_on_its_monitor_and_stays_inside_small_ones() {
        let pos = |ox, oy, sw, sh, ww, wh| {
            let p = center_position(PhysicalPosition::new(ox, oy), PhysicalSize::new(sw, sh), PhysicalSize::new(ww, wh));
            (p.x, p.y)
        };
        assert_eq!(pos(0, 0, 1920, 1080, 560, 150), (680, 465));
        assert_eq!(pos(-1920, 0, 1920, 1080, 1120, 300), (-1520, 390));
        assert_eq!(pos(100, 50, 400, 200, 560, 300), (100, 50));
    }
}
