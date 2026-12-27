//! Which window the user sees: the small one that follows a transfer, or the detailed one.

use std::sync::atomic::Ordering;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use tauri::{Manager, WebviewWindowBuilder};

use crate::platform::AppHandle;
use crate::settings::{self, TransferSettings};
#[cfg(windows)]
use crate::log_engine;
use crate::{copy_window, details, texts, ui_thread, AppState};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    None,
    Compact,
    Details,
}

/// Shows the small window at a physical screen point, by default at the pointer.
pub fn show_compact(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    state.set_screen(Screen::Compact);
    copy_window::show(app, state, at);
}

/// Shows the detailed window. The small one stays until that is on screen.
pub fn show_details(app: &AppHandle, state: &AppState, at: Option<(i32, i32)>) {
    let shown = state.set_screen(Screen::Details) == Screen::Details;
    ui_thread::run(app, state, move |windows| {
        let Some(details) = windows.details() else { return };
        if shown {
            details.bring_to_front();
        } else {
            details.show(at);
        }
        details.take_staged();
    });
}

/// Brings whichever window is in use to the front, without moving it.
pub fn bring_to_front(app: &AppHandle, state: &AppState) {
    match state.screen() {
        Screen::None => show_compact(app, state, None),
        Screen::Compact => copy_window::bring_to_front(),
        Screen::Details => details::bring_to_front(),
    }
}

pub fn hide_all() {
    copy_window::hide();
    ui_thread::post(|windows| windows.hide_details());
}

/// Reports why a transfer could not run, in the window the user looks at.
pub fn show_failure(state: &AppState, reason: String) {
    if state.closing.load(Ordering::SeqCst) {
        return;
    }
    let (_, strings) = texts::for_user(&settings::load(&settings::path()).unwrap_or_default());
    if state.screen() == Screen::Details {
        details::show_error(format!("{}: {reason}", strings.status_failed));
    } else {
        copy_window::show_error(strings, reason);
    }
}

/// How the user wants transfers to run.
pub async fn transfer_settings(app: &AppHandle, state: &AppState) -> TransferSettings {
    let stored = || settings::load(&settings::path()).and_then(|settings| settings.transfer);
    if stored().is_none() {
        carry_over_old_settings(app, state).await;
    }
    stored().unwrap_or_default()
}

/// Versions up to 0.3.7 kept the settings in the browser storage of their web page. The first time
/// after an update from there, a page that reads it is opened once, unseen; see `web/settings.js`.
#[cfg(windows)]
pub async fn carry_over_old_settings(app: &AppHandle, state: &AppState) {
    const PAGE: &str = "main";
    let _one_at_a_time = state.carrying_over.lock().await;
    let stored = || settings::load(&settings::path()).is_some_and(|settings| settings.transfer.is_some());
    let storage = app.path().app_local_data_dir().map(|dir| dir.join("EBWebView"));
    if stored() || !storage.is_ok_and(|dir| dir.exists()) {
        return;
    }
    log_engine("reading the settings of an older version");
    let since = Instant::now();
    let page = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0]).and_then(|page| page.build());
    if let Err(e) = page {
        log_engine(&format!("they could not be read: {e}"));
        return;
    }
    while !stored() && since.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    log_engine(&format!("found: {}, after {} ms", stored(), since.elapsed().as_millis()));
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(page) = handle.get_webview_window(PAGE) {
            let _ = page.destroy(); // gives its memory back
        }
    });
}

/// There was no web page on unix, so there is nothing to carry over.
#[cfg(unix)]
pub async fn carry_over_old_settings(_app: &AppHandle, _state: &AppState) {}
