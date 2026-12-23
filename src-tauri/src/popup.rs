//! The small window that asks, after a paste or drop, whether Explorer or DeepNode Copy does the
//! work. It runs in a process of its own without WebView2, so it opens at once and closing it
//! cannot touch a running transfer.

use std::cell::{Cell, RefCell};
use std::process::{Child, Command};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::ComponentHandle;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, GetCursorPos, MessageBoxW, SetForegroundWindow, IDNO, IDYES, MB_ICONERROR,
    MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNOCANCEL, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE,
};

use crate::log_engine;
use crate::popup_settings::{self, Choice, PopupSettings};
use crate::signals::{self, Signal, Takeover};

mod window {
    slint::include_modules!();
}
use window::ChoicePopup;

/// The texts shown, taken from `src/i18n.ts` at build time.
struct PopupStrings {
    app_title: &'static str,
    copy: &'static str,
    move_: &'static str,
    direct_io: &'static str,
    selected_items: &'static str,
    cancel: &'static str,
    status_failed: &'static str,
}
include!(concat!(env!("OUT_DIR"), "/popup_strings.rs"));

/// Logical size of the window, as laid out in `ui/popup.slint`.
const POPUP_SIZE: (f64, f64) = (480.0, 220.0);

/// How long the answered window waits for the main window before it closes anyway.
const TAKEOVER_LIMIT: Duration = Duration::from_secs(20);

/// The copy or move to ask about.
pub struct Request {
    pub sources: Vec<String>,
    pub destination: String,
    pub move_files: bool,
    /// Physical screen point for the window's top-left corner; the mouse pointer when missing.
    pub anchor: Option<(i32, i32)>,
}

/// Asks the user and carries out the answer. Returns when this process has nothing left to do.
pub fn run(request: Request) {
    let _work = Signal::raise(signals::POPUP_WORK);
    // Before anything asks for coordinates: `anchor` is in physical pixels.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    std::panic::set_hook(Box::new(|info| log_engine(&format!("choice window: PANIC: {info}"))));

    let settings = popup_settings::load(&popup_settings::path()).unwrap_or_default();
    let (language, strings) = texts_for(settings.language.clone().or_else(windows_language).as_deref());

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
        if let Err(e) = explorer_copy(&request) {
            log_engine(&format!("Explorer copy failed: {e}"));
            show_error(strings, &e);
        }
    }
}

/// Everything on the window that stays as it is while it is open.
fn fill_texts(popup: &ChoicePopup, request: &Request, settings: &PopupSettings, language: &str, strings: &PopupStrings) {
    let mono = mono_font();
    let source = match request.sources.as_slice() {
        [first, rest @ ..] if !rest.is_empty() => format!("{first} (+{} {})", rest.len(), strings.selected_items),
        [first, ..] => first.clone(),
        [] => String::new(),
    };
    let hint = format!("1-2 / Enter | Esc: {}", strings.cancel);
    popup.set_app_title(strings.app_title.into());
    popup.set_mono_font(mono.into());
    popup.set_source_font(font_for(&source, language, mono).into());
    popup.set_source(source.into());
    popup.set_destination_font(font_for(&request.destination, language, mono).into());
    popup.set_destination(request.destination.as_str().into());
    popup.set_cancel_hint_font(font_for(&hint, language, mono).into());
    popup.set_cancel_hint(hint.into());
    popup.set_version(env!("CARGO_PKG_VERSION").into());
    popup.set_move_files(request.move_files);
    popup.set_rtl(language == "ar");
    popup.set_remember(settings.remember);
    popup.set_selected(if settings.preselected() == Choice::Explorer { 0 } else { 1 });
    let turkish = language == "tr"; // the settings texts exist in two languages only
    popup.set_settings_label(if turkish { "Seçim penceresi ayarları" } else { "Selection popup settings" }.into());
    popup.set_remember_label(if turkish { "Son seçimi hatırla" } else { "Remember last choice" }.into());
    popup.set_remember_description(
        if turkish {
            "Pencere, son kullandığın işlemi bir sonraki açılışta varsayılan olarak seçili gösterir."
        } else {
            "The popup preselects the action you used last time."
        }
        .into(),
    );
}

fn show(
    request: &Rc<Request>,
    settings: &PopupSettings,
    language: &'static str,
    strings: &'static PopupStrings,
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
        let (popup, mono) = (popup.as_weak(), mono_font());
        let direct = format!(
            "{} ({} & xxHash3)",
            if request.move_files { strings.move_ } else { strings.copy },
            strings.direct_io
        );
        let queued = if language == "tr" {
            "Sıraya eklenir, şu anki aktarım bitince başlar"
        } else {
            "Added to the queue, starts after the current transfer"
        };
        move || {
            let text = if signals::is_raised(signals::TRANSFER_ACTIVE) { queued } else { direct.as_str() };
            if let Some(popup) = popup.upgrade() {
                popup.set_deepnode_subtitle_font(font_for(text, language, mono).into());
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

/// Foreground rights come from the shell extension that started this process.
fn bring_to_front(popup: &ChoicePopup) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = popup.window().with_winit_window(|window| match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    });
    let Some(hwnd) = handle.flatten() else { return };
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        // Windows 11 draws the outline along its rounded corners; elsewhere the window draws it.
        const OUTLINE: u32 = 0x0040_4040;
        let drawn = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &OUTLINE as *const u32 as *const _, 4);
        popup.set_own_outline(drawn.is_err());
    }
}

fn store(change: impl FnOnce(&mut PopupSettings)) {
    if let Err(e) = popup_settings::update(&popup_settings::path(), change) {
        log_engine(&format!("popup.json could not be written: {e}"));
    }
}

#[derive(PartialEq)]
enum Progress {
    Waiting,
    Done,
    Failed,
}

/// Passes an answered job to the main app: the new process hands it to a running instance or
/// becomes the main app itself.
struct HandOver {
    child: Child,
    takeover: Option<Takeover>,
    since: Instant,
}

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
    std::fs::write(&list, sources.join("\r\n"))?;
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
fn explorer_copy(request: &Request) -> Result<(), String> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMMKDIR, FO_COPY, FO_MOVE, SHFILEOPSTRUCTW,
    };

    if request.sources.is_empty() || request.destination.is_empty() {
        return Err("Kaynak dosyalar veya hedef klasör belirtilmedi.".to_string());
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
        let action = if request.move_files { "taşıma" } else { "kopyalama" };
        return Err(format!("Windows Gezgini {action} hatası kodu: {result}"));
    }
    if operation.fAnyOperationsAborted.as_bool() {
        return Err("Windows Gezgini işlemi iptal edildi".to_string());
    }
    Ok(())
}

fn message_box(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let (text, title) = (HSTRING::from(text), HSTRING::from("DeepNode Copy"));
    unsafe { MessageBoxW(None, &text, &title, style | MB_TOPMOST | MB_SETFOREGROUND) }
}

fn show_error(strings: &PopupStrings, reason: &str) {
    message_box(&format!("{}: {reason}", strings.status_failed), MB_OK | MB_ICONERROR);
}

/// Reports a failure while the window stays usable. On a thread of its own, because a message
/// box would run a second event loop inside the window callback that opened it.
fn show_error_beside_window(strings: &'static PopupStrings, reason: String) {
    std::thread::spawn(move || show_error(strings, &reason));
}

/// The same question without our own window, for when that one cannot be drawn.
fn ask_with_message_box(request: &Request, language: &str) -> Option<Choice> {
    let answers = if language == "tr" {
        "Evet: DeepNode Copy\nHayır: Windows Gezgini"
    } else {
        "Yes: DeepNode Copy\nNo: Windows Explorer"
    };
    let source = request.sources.first().map(String::as_str).unwrap_or_default();
    let text = format!("{source}\n→ {}\n\n{answers}", request.destination);
    match message_box(&text, MB_YESNOCANCEL | MB_ICONQUESTION) {
        IDYES => Some(Choice::DeepnodeCopy),
        IDNO => Some(Choice::Explorer),
        _ => None,
    }
}

/// Latin texts use `latin`; the scripts below need a font that has them. The automatic fallback
/// picks a Japanese font for every Chinese character and leaves out the simplified ones.
fn font_for<'a>(text: &str, language: &str, latin: &'a str) -> &'a str {
    let has = |range: std::ops::RangeInclusive<char>| text.chars().any(|c| range.contains(&c));
    if has('\u{3040}'..='\u{30ff}') {
        "Yu Gothic UI"
    } else if has('\u{ac00}'..='\u{d7af}') {
        "Malgun Gothic"
    } else if has('\u{3400}'..='\u{9fff}') {
        match language {
            "ja" => "Yu Gothic UI",
            "zh-TW" => "Microsoft JhengHei UI",
            _ => "Microsoft YaHei UI",
        }
    } else if has('\u{0900}'..='\u{097f}') {
        "Nirmala UI"
    } else {
        latin
    }
}

/// Cascadia Code comes with Windows 11, Consolas with every Windows.
fn mono_font() -> &'static str {
    let windows = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default();
    if windows.join(r"Fonts\CascadiaCode.ttf").exists() {
        "Cascadia Code"
    } else {
        "Consolas"
    }
}

/// The user's Windows display language, such as `de-DE`.
fn windows_language() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut length) = (0u32, 0u32);
    unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR::null(), &mut length).ok()?;
        let mut names = vec![0u16; length as usize];
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR(names.as_mut_ptr()), &mut length).ok()?;
        names.split(|&c| c == 0).next().map(String::from_utf16_lossy)
    }
}

/// The supported language closest to `wanted`; Turkish, the app's default, when there is none.
fn texts_for(wanted: Option<&str>) -> (&'static str, &'static PopupStrings) {
    let wanted = wanted.unwrap_or_default();
    let base = wanted.split('-').next().unwrap_or_default();
    let supported = match base {
        "zh" if ["TW", "HK", "MO", "Hant"].iter().any(|region| wanted.contains(region)) => "zh-TW",
        "zh" => "zh-CN",
        other => other,
    };
    let find = |code: &str| LANGUAGES.iter().find(|(language, _)| *language == code);
    let (language, strings) = find(supported).or_else(|| find("tr")).expect("Turkish is always there");
    (language, strings)
}

/// Where a window of the given logical size goes, in physical pixels: its top-left corner at
/// `anchor` or at the mouse pointer, moved as far as needed to stay on that monitor.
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

/// Shifts, never flips, a window that would leave the work area (the screen without taskbar).
fn fit(work: RECT, at: POINT, (width, height): (i32, i32)) -> RECT {
    let left = at.x.min(work.right - width).max(work.left);
    let top = at.y.min(work.bottom - height).max(work.top);
    RECT { left, top, right: left + width, bottom: top + height }
}

#[cfg(test)]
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

    #[test]
    fn windows_language_maps_to_a_supported_one() {
        let language = |wanted| texts_for(wanted).0;
        assert_eq!(language(Some("de-DE")), "de");
        assert_eq!(language(Some("en")), "en");
        assert_eq!(language(Some("zh-Hant-HK")), "zh-TW");
        assert_eq!(language(Some("zh-CN")), "zh-CN");
        assert_eq!(language(Some("fi-FI")), "tr");
        assert_eq!(language(None), "tr");
    }

    #[test]
    fn texts_come_from_the_web_translations() {
        assert_eq!(LANGUAGES.len(), 20);
        let (_, turkish) = texts_for(Some("tr"));
        assert_eq!((turkish.copy, turkish.cancel), ("Kopyala", "İptal Et"));
        assert!(LANGUAGES.iter().all(|(_, s)| !s.app_title.is_empty() && !s.status_failed.is_empty()));
    }

    #[test]
    fn chinese_text_gets_a_font_that_has_it() {
        assert_eq!(font_for(r"D:\Belgeler\ığüş.txt", "tr", "Consolas"), "Consolas");
        assert_eq!(font_for(r"D:\报告.txt", "tr", "Consolas"), "Microsoft YaHei UI");
        assert_eq!(font_for("複製", "zh-TW", "Consolas"), "Microsoft JhengHei UI");
        assert_eq!(font_for("コピー先", "zh-CN", "Consolas"), "Yu Gothic UI");
        assert_eq!(font_for("복사", "ko", "Consolas"), "Malgun Gothic");
        assert_eq!(font_for("कॉपी", "hi", "Consolas"), "Nirmala UI");
    }
}
