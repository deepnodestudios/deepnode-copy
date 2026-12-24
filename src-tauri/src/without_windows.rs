//! For a computer on which the app's windows cannot be drawn, or after they crashed: the work goes
//! on, and what the user has to know or decide appears in message boxes of Windows.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tauri::AppHandle;
use windows::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDYES, MB_ICONQUESTION, MB_YESNOCANCEL};

use crate::texts::{self, either};
use crate::{jobs, log_engine, popup, settings, AppState};

/// Follows the transfers until there is none left, then closes the app.
pub fn take_over(app: AppHandle, state: AppState) {
    log_engine("continuing without windows");
    let (language, strings) = texts::for_user(&settings::load(&settings::path()).unwrap_or_default());
    // A job can still arrive while the last message is on screen.
    while !state.closing.load(Ordering::SeqCst) {
        let failed_files = follow(&app, &state, language);
        if state.closing.load(Ordering::SeqCst) {
            return;
        }
        if failed_files > 0 {
            let text = either(language, "dosya aktarılamadı.", "file(s) could not be transferred.");
            popup::show_error(strings, &format!("{failed_files} {text}"));
        } else if state.transfer_state.blocking_lock().number == 0 {
            popup::show_error(strings, either(language, "Pencere açılamadı.", "The window could not be opened."));
        }
        jobs::close_if_idle(&app, &state);
    }
}

/// Waits for the running transfer and the jobs behind it, and asks what they need to know. Returns
/// how many files failed.
fn follow(app: &AppHandle, state: &AppState, language: &str) -> usize {
    let (mut worked, mut failed_files) = (state.is_busy(), 0);
    while !state.closing.load(Ordering::SeqCst) {
        let conflict = state.transfer_state.blocking_lock().active_conflict.clone();
        if let Some(conflict) = conflict {
            let choices = either(
                language,
                "Bu dosya hedefte zaten var.\n\nEvet: üzerine yaz\nHayır: bu dosyayı atla\nİptal: aktarımı iptal et",
                "This file already exists at the destination.\n\nYes: overwrite it\nNo: skip this file\nCancel: cancel the transfer",
            );
            let text = format!("{}\n\n{choices}", conflict.dst_path);
            match popup::message_box(&text, MB_YESNOCANCEL | MB_ICONQUESTION) {
                IDCANCEL => tauri::async_runtime::block_on(jobs::cancel(app, state)),
                answer => {
                    let action = if answer == IDYES { "overwrite" } else { "skip" };
                    tauri::async_runtime::block_on(crate::answer_conflict(state, action.to_string(), false));
                }
            }
        }
        let busy = state.is_busy();
        if worked && !busy {
            failed_files += state.transfer_state.blocking_lock().stats.failed_files;
        }
        worked = busy;
        if !busy && state.jobs().waiting() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    failed_files
}
