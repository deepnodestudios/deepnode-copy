//! Which window the user sees: the small native one that follows a transfer or the detailed web
//! one. The web window costs about a second and 80 MB, so it is created when first needed.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::{HWND, RECT};

use crate::settings::{self, TransferSettings};
use crate::{copy_window, jobs, log_engine, popup, signals, texts, AppState};

const DETAILS: &str = "main";
const DETAILS_SIZE: (f64, f64) = (960.0, 640.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    None,
    Compact,
    Details,
}

#[derive(Default)]
pub struct Screens {
    current: Screen,
    /// The web page has drawn itself; before that its window is black.
    details_ready: bool,
    /// Where the detailed window goes when it is shown next; the middle of the screen if missing.
    details_at: Option<(i32, i32)>,
    details_handle: Option<isize>,
}

impl Screens {
    pub fn current(&self) -> Screen {
        self.current
    }

    /// The Windows handle of the detailed window, if it exists.
    pub fn details_handle(&self) -> Option<isize> {
        self.details_handle
    }
}

/// Shows the small window at a physical screen point, by default at the pointer.
pub fn show_compact(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    if copy_window::has_failed() {
        return show_details(app, state, at);
    }
    state.screens().current = Screen::Compact;
    copy_window::show(app, state, at);
}

/// Shows the detailed window. The small one stays until that is on screen.
pub fn show_details(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    {
        let mut screens = state.screens();
        if screens.current == Screen::Details && screens.details_ready {
            drop(screens);
            return bring_to_front(app, state);
        }
        screens.current = Screen::Details;
        screens.details_at = at;
    }
    let (app, state) = (app.clone(), state.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(e) = create_details(&app, &state).await {
            log_engine(&format!("the detailed window could not be created: {e}"));
            sentry::capture_message("Detailed window could not be created", sentry::Level::Error);
            let (_, strings) = texts::for_user(&settings::load(&settings::path()).unwrap_or_default());
            let reason = format!("WebView2: {e}");
            std::thread::spawn(move || popup::show_error(strings, &reason));
            if !copy_window::has_failed() {
                show_compact(&app, &state, at);
            }
            return;
        }
        // Otherwise the page reports with `details_are_ready` in a moment.
        if state.screens().details_ready {
            reveal_details(&app, &state);
        }
    });
}

/// Creates the web window, hidden, unless it exists.
async fn create_details(app: &AppHandle, state: &AppState) -> tauri::Result<()> {
    let _one_at_a_time = state.creating_details.lock().await;
    if app.get_webview_window(DETAILS).is_none() {
        log_engine("creating the detailed window");
        let window = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?.build()?;
        let handle = window.hwnd()?.0 as isize;
        state.screens().details_handle = Some(handle);
    }
    Ok(())
}

/// The web page has loaded and drawn itself.
pub fn details_are_ready(app: &AppHandle, state: &AppState) {
    state.screens().details_ready = true;
    reveal_details(app, state);
}

fn reveal_details(app: &AppHandle, state: &AppState) {
    let (handle, state) = (app.clone(), state.clone());
    // On the main thread, so a changed size is in effect when it is measured.
    let _ = app.run_on_main_thread(move || {
        let at = {
            let screens = state.screens();
            if screens.current != Screen::Details {
                return;
            }
            screens.details_at
        };
        let Some(window) = handle.get_webview_window(DETAILS) else { return };
        let _ = window.unmaximize();
        let _ = window.set_always_on_top(state.is_pinned());
        match popup::target_rect(at, DETAILS_SIZE) {
            Some(target) if at.is_some() => place(&window, target),
            _ => {
                let _ = window.set_size(tauri::LogicalSize::new(DETAILS_SIZE.0, DETAILS_SIZE.1));
                let _ = window.center();
            }
        }
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        take_foreground(&window);
        signals::announce_takeover();
        copy_window::hide();
        log_engine("detailed window opened");
    });
}

/// Back from the detailed window to the small one, which opens in its place.
pub fn shrink_details(app: &AppHandle, state: &AppState) {
    let (handle, state) = (app.clone(), state.clone());
    let _ = app.run_on_main_thread(move || {
        let at = handle.get_webview_window(DETAILS).and_then(|window| {
            let _ = window.unmaximize();
            visible_frame(HWND(window.hwnd().ok()?.0)).map(|(_, visible)| (visible.left, visible.top))
        });
        show_compact(&handle, &state, at);
    });
}

/// To be called when the small window is on screen.
pub fn hide_details(app: &AppHandle, state: &AppState) {
    let (handle, state) = (app.clone(), state.clone());
    let _ = app.run_on_main_thread(move || {
        if state.screen() == Screen::Compact {
            if let Some(window) = handle.get_webview_window(DETAILS) {
                let _ = window.hide();
            }
        }
    });
}

/// Brings whichever window is in use to the front, without moving it.
pub fn bring_to_front(app: &AppHandle, state: &AppState) {
    match state.screen() {
        Screen::None => show_compact(app, state, None),
        Screen::Compact => copy_window::bring_to_front(),
        Screen::Details => {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(window) = handle.get_webview_window(DETAILS) {
                    let _ = window.unminimize();
                    take_foreground(&window);
                }
            });
        }
    }
}

pub fn hide_all(app: &AppHandle) {
    copy_window::hide();
    if let Some(window) = app.get_webview_window(DETAILS) {
        let _ = window.hide();
    }
}

/// "Always on top", for both windows.
pub fn set_pinned(app: &AppHandle, state: &AppState, pinned: bool) {
    state.pinned.store(pinned, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window(DETAILS) {
        let _ = window.set_always_on_top(pinned);
    }
    jobs::announce(app, state);
}

/// Reports why a transfer could not run, in the window the user looks at.
pub fn show_failure(app: &AppHandle, state: &AppState, reason: String) {
    if state.closing.load(Ordering::SeqCst) {
        return;
    }
    if state.screen() == Screen::Details {
        let _ = app.emit("transfer_error", reason);
    } else {
        let (_, strings) = texts::for_user(&settings::load(&settings::path()).unwrap_or_default());
        copy_window::show_error(strings, reason);
    }
}

/// How the user wants transfers to run. Versions before 0.3.8 kept that in the browser storage of
/// the web page, which has to be opened once, unseen, to carry it over.
pub async fn transfer_settings(app: &AppHandle, state: &AppState) -> TransferSettings {
    let stored = || settings::load(&settings::path()).and_then(|settings| settings.transfer);
    if let Some(settings) = stored() {
        return settings;
    }
    let storage = app.path().app_local_data_dir().map(|dir| dir.join("EBWebView"));
    if !storage.is_ok_and(|dir| dir.exists()) {
        return TransferSettings::default(); // never used before
    }
    log_engine("reading the settings of an older version");
    if let Err(e) = create_details(app, state).await {
        log_engine(&format!("they could not be read: {e}"));
        return TransferSettings::default();
    }
    let since = Instant::now();
    while stored().is_none() && since.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    log_engine(&format!("older settings: {:?} after {} ms", stored(), since.elapsed().as_millis()));
    let (handle, state) = (app.clone(), state.clone());
    let _ = app.run_on_main_thread(move || {
        let mut screens = state.screens();
        if screens.current != Screen::Details {
            screens.details_ready = false;
            screens.details_handle = None;
            if let Some(window) = handle.get_webview_window(DETAILS) {
                let _ = window.destroy(); // gives its memory back
            }
        }
    });
    stored().unwrap_or_default()
}

/// Foreground rights come from whoever launched or messaged us: the shell extension and a second
/// instance call AllowSetForegroundWindow for this process. No AttachThreadInput or synthetic Alt
/// key: those hung WebView2 when Explorer's thread was busy, and antivirus programs flag them.
fn take_foreground(window: &WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };
    let Ok(hwnd) = window.hwnd() else { return };
    let hwnd = HWND(hwnd.0);
    unsafe {
        let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// The window's outer rectangle and the visible part of it: an undecorated window keeps invisible
/// resize borders around its frame.
fn visible_frame(hwnd: HWND) -> Option<(RECT, RECT)> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut outer = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut outer).ok()?;
        let mut visible = outer;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut visible as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        Some((outer, visible))
    }
}

/// Puts the visible frame of the window at `target`, in physical pixels: a window that has not
/// been shown yet reports a scale factor of 1, so logical sizes come out wrong on scaled displays.
fn place(window: &WebviewWindow, target: RECT) {
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    let Ok(hwnd) = window.hwnd() else { return };
    let hwnd = HWND(hwnd.0);
    // Moving first lets Windows assign the target monitor's DPI. The second pass covers a resize
    // that this triggers.
    for _ in 0..2 {
        let Some((outer, visible)) = visible_frame(hwnd) else { return };
        unsafe {
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let _ = SetWindowPos(
                hwnd,
                None,
                target.left - (visible.left - outer.left),
                target.top - (visible.top - outer.top),
                (target.right - target.left) + (outer.right - outer.left) - client.right,
                (target.bottom - target.top) + (outer.bottom - outer.top) - client.bottom,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}
