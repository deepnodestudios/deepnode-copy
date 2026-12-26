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
            popup::show_error(strings, &crate::copy_window::failure_text(failed_files, language));
        } else if state.jobs().is_empty() {
            popup::show_error(strings, either(language, "Pencere açılamadı.", "The window could not be opened."));
        }
        jobs::close_if_idle(&app, &state);
    }
}

/// Waits for all transfers and asks what they need to know. Returns how many files failed.
fn follow(app: &AppHandle, state: &AppState, language: &str) -> usize {
    while !state.closing.load(Ordering::SeqCst) {
        let transfers = state.jobs().transfers();
        let question = transfers.into_iter().find_map(|transfer| {
            let conflict = transfer.state.blocking_lock().active_conflict.clone();
            conflict.map(|conflict| (transfer, conflict))
        });
        if let Some((transfer, conflict)) = question {
            let choices = either(
                language,
                "Bu dosya hedefte zaten var.\n\nEvet: üzerine yaz\nHayır: bu dosyayı atla\nİptal: aktarımı iptal et",
                "This file already exists at the destination.\n\nYes: overwrite it\nNo: skip this file\nCancel: cancel the transfer",
            );
            let text = format!("{}\n\n{choices}", conflict.dst_path);
            match popup::message_box(&text, MB_YESNOCANCEL | MB_ICONQUESTION) {
                IDCANCEL => tauri::async_runtime::block_on(jobs::cancel(app, state, transfer.id)),
                answer => {
                    let action = if answer == IDYES { "overwrite" } else { "skip" };
                    tauri::async_runtime::block_on(crate::answer_conflict(&transfer, action.to_string(), false));
                }
            }
        }
        let left = state.jobs().others(None);
        if left.running + left.waiting == 0 {
            return left.failures;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    0
}
