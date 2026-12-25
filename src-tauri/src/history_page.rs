//! The page with earlier transfers.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use deepnode_db::{FileRecord, SessionRecord};
use slint::{ModelRc, Timer, TimerMode};
use tauri::async_runtime::spawn;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION};

use crate::copy_window::{format_bytes, format_date};
use crate::desk::last_part;
use crate::details::{self, file_kind, Details};
use crate::rows::Rows;
use crate::texts::{counted, day_format, either, error_text, font_for, listed};
use crate::ui::{DetailsWindow, HistoryFileRow, Outcome, Page, SessionRow, SessionTexts};
use crate::{dialog, log_engine, ui_thread};

/// How long typing has to pause before the search starts.
const SEARCH_DELAY: Duration = Duration::from_millis(250);
/// How long a copied checksum is marked.
const COPIED_MARK: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Records {
    sessions: Vec<SessionRecord>,
    selected: Option<i64>,
    /// Files of the selected session, and those of them that pass the filters.
    files: Vec<FileRecord>,
    shown: Vec<usize>,
    copied: Option<(String, Instant)>,
    language: &'static str,
}

pub struct HistoryPage {
    records: Rc<RefCell<Records>>,
    sessions: Rc<Rows<SessionRow>>,
    files: Rc<Rows<HistoryFileRow>>,
    delay: Timer,
    /// Count the requests to the database; only the last answer counts.
    session_request: Cell<u32>,
    file_request: Cell<u32>,
}

fn with(action: impl FnOnce(&Details)) {
    ui_thread::with(|windows| {
        if let Some(details) = windows.existing_details() {
            action(&details);
        }
    });
}

impl HistoryPage {
    pub fn new(window: &DetailsWindow) -> Self {
        let records = Rc::new(RefCell::new(Records { language: "tr", ..Default::default() }));
        let sessions = Rows::new({
            let records = records.clone();
            move |row| {
                let records = records.borrow();
                let session = records.sessions.get(row)?;
                let above = row.checked_sub(1).map(|above| day_of(&records.sessions[above]));
                let day = (above != Some(day_of(session))).then(|| day_of(session));
                let day = day.map(|day| day_name(day, chrono::Local::now().date_naive(), records.language));
                Some(SessionRow {
                    day: day.unwrap_or_default().into(),
                    selected: records.selected == session.id,
                    ..session_row(session, records.language)
                })
            }
        });
        let files = Rows::new({
            let records = records.clone();
            move |row| {
                let records = records.borrow();
                let copied = records.copied.as_ref().map(|(hash, _)| hash.as_str());
                Some(history_file_row(&records.files[*records.shown.get(row)?], copied, records.language))
            }
        });
        window.set_sessions(ModelRc::from(sessions.clone()));
        window.set_session_files(ModelRc::from(files.clone()));

        window.on_history_search_edited(|_| with(|d| {
            d.history.delay.start(TimerMode::SingleShot, SEARCH_DELAY, || with(|d| d.history.load(d)));
        }));
        window.on_history_file_search_edited(|_| with(|d| d.history.filter(d)));
        window.on_history_set_filter(|filter| with(|d| {
            d.window.set_history_filter(filter);
            d.history.filter(d);
        }));
        window.on_history_choose(|row| with(|d| {
            let session = d.history.records.borrow().sessions.get(row as usize).and_then(|session| session.id);
            d.history.select(d, session);
        }));
        window.on_history_delete(|row| with(|d| {
            let session = d.history.records.borrow().sessions.get(row as usize).and_then(|session| session.id);
            d.history.delete(d, session);
        }));
        window.on_history_delete_current(|| with(|d| {
            let session = d.history.records.borrow().selected;
            d.history.delete(d, session);
        }));
        window.on_history_clear(|| with(|d| d.history.clear(d)));
        window.on_history_run_again(|only_failed| with(|d| d.history.run_again(d, only_failed)));
        window.on_history_export(|format| with(|d| d.history.export(d, format.to_string())));
        window.on_history_open_destination(|| with(|d| {
            if let Some(session) = d.history.records.borrow().current() {
                d.show_target(PathBuf::from(&session.destination));
            }
        }));
        window.on_history_show_file(|row| with(|d| {
            let records = d.history.records.borrow();
            let Some(file) = records.shown.get(row as usize).map(|&file| &records.files[file]) else { return };
            let target = PathBuf::from(&file.dst_path);
            // Moved on or deleted since then: the source may still be there.
            d.show_in_folder(if target.exists() { target } else { PathBuf::from(&file.src_path) });
        }));
        window.on_history_copy_hash(|row| with(|d| d.history.copy_hash(d, row as usize)));

        Self {
            records,
            sessions,
            files,
            delay: Timer::default(),
            session_request: Cell::new(0),
            file_request: Cell::new(0),
        }
    }

    pub fn show_language(&self, details: &Details) {
        self.records.borrow_mut().language = details.code();
        self.sessions.all_changed();
        self.files.all_changed();
        self.show_session(details);
    }

    /// Takes the mark off a checksum that was copied.
    pub fn tick(&self, _: &Details) {
        let over = self.records.borrow().copied.as_ref().is_some_and(|(_, since)| since.elapsed() > COPIED_MARK);
        if over {
            self.records.borrow_mut().copied = None;
            self.files.all_changed();
        }
    }

    /// Reads the list, narrowed down by the search text.
    pub fn load(&self, details: &Details) {
        let request = self.session_request.get() + 1;
        self.session_request.set(request);
        details.window.set_history_loading(true);
        let (state, filter) = (details.state.clone(), details.window.get_history_search().trim().to_string());
        spawn(async move {
            let found = crate::history_sessions(&state, &filter).await;
            details::post(move |details| {
                let page = &details.history;
                if request != page.session_request.get() {
                    return;
                }
                details.window.set_history_loading(false);
                match found {
                    Ok(sessions) => page.show_sessions(details, sessions),
                    Err(e) => log_engine(&format!("the history could not be read: {e}")),
                }
            });
        });
    }

    fn show_sessions(&self, details: &Details, sessions: Vec<SessionRecord>) {
        let selected = {
            let mut records = self.records.borrow_mut();
            let kept = records.selected.filter(|&id| sessions.iter().any(|session| session.id == Some(id)));
            records.sessions = sessions;
            kept.or_else(|| records.sessions.first().and_then(|session| session.id))
        };
        self.sessions.reset(self.records.borrow().sessions.len());
        details.window.set_session_count(self.records.borrow().sessions.len() as i32);
        self.select(details, selected);
    }

    fn select(&self, details: &Details, session: Option<i64>) {
        let other = {
            let mut records = self.records.borrow_mut();
            std::mem::replace(&mut records.selected, session) != session
        };
        if other {
            self.records.borrow_mut().files.clear();
            self.filter(details);
        }
        self.sessions.all_changed();
        self.show_session(details);
        let Some(session) = session else { return };
        let request = self.file_request.get() + 1;
        self.file_request.set(request);
        let state = details.state.clone();
        spawn(async move {
            let found = crate::history_files(&state, session).await;
            details::post(move |details| {
                let page = &details.history;
                if request != page.file_request.get() {
                    return;
                }
                match found {
                    Ok(files) => page.records.borrow_mut().files = files,
                    Err(e) => log_engine(&format!("the files of a transfer could not be read: {e}")),
                }
                page.filter(details);
                page.show_session(details);
            });
        });
    }

    /// Applies the status filter and the search text to the files.
    fn filter(&self, details: &Details) {
        let status = [None, Some("completed"), Some("failed"), Some("skipped")]
            .get(details.window.get_history_filter() as usize)
            .copied()
            .flatten();
        let text = details.window.get_history_file_search().trim().to_lowercase();
        let count = {
            let mut records = self.records.borrow_mut();
            records.shown = matching(&records.files, status, &text);
            records.shown.len()
        };
        self.files.reset(count);
    }

    fn show_session(&self, details: &Details) {
        let records = self.records.borrow();
        let session = records.current();
        details.window.set_has_session(session.is_some());
        let Some(session) = session else { return };
        let language = records.language;
        let count = |status: &str| records.files.iter().filter(|file| file.status == status).count() as i32;
        let row = session_row(session, language);
        // The window writes these in front of the paths, in the same font.
        let (from, to) = (either(language, "Kaynak: ", "From: "), either(language, "Hedef: ", "To: "));
        details.window.set_session(SessionTexts {
            moved: row.moved,
            outcome: row.outcome,
            outcome_text: row.outcome_text,
            name: row.name,
            name_font: row.name_font,
            share: row.share,
            date: format_date(session.start_time.timestamp() as u64, language).into(),
            id: session.session_uuid.as_str().into(),
            destination: session.destination.as_str().into(),
            destination_font: font_for(&format!("{to}{}", session.destination), language, "Segoe UI").into(),
            // Versions up to 0.4.2 wrote "(+7 öğe)".
            source: session.source_summary.replace(" öğe)", ")").into(),
            source_font: font_for(&format!("{from}{}", session.source_summary), language, "Segoe UI").into(),
            size: format_bytes(size_of(session)).into(),
            files: match session.failed_files {
                0 => format!("{} / {}", session.completed_files, session.total_files),
                failed => {
                    let failed = counted(language, failed, "{n} hata", "{n} failed", "{n} failed");
                    format!("{} / {}, {failed}", session.completed_files, session.total_files)
                }
            }
            .into(),
            speed: speed_of(session).unwrap_or("-".to_string()).into(),
            all: records.files.len() as i32,
            done: count("completed"),
            errors: count("failed"),
            skipped: count("skipped"),
        });
    }

    fn delete(&self, details: &Details, session: Option<i64>) {
        let Some(session) = session else { return };
        let state = details.state.clone();
        spawn(async move {
            if let Err(e) = crate::delete_history_session(&state, session).await {
                log_engine(&format!("a transfer could not be deleted from the history: {e}"));
            }
            details::post(|details| details.history.load(details));
        });
    }

    fn clear(&self, details: &Details) {
        details.window.set_history_confirming(false);
        let state = details.state.clone();
        spawn(async move {
            if let Err(e) = crate::clear_history(&state).await {
                log_engine(&format!("the history could not be cleared: {e}"));
            }
            details::post(|details| details.history.load(details));
        });
    }

    /// Puts the files on the list again; the user starts the transfer there.
    fn run_again(&self, details: &Details, only_failed: bool) {
        if details.window.get_active() {
            let text = details.text(
                "Aktif bir aktarım devam ederken yeni bir aktarım yüklenemez.",
                "Cannot load transfer while another transfer is active.",
            );
            return details.message(text, MB_ICONINFORMATION);
        }
        let (sources, destination) = {
            let records = self.records.borrow();
            let Some(session) = records.current() else { return };
            (sources_again(&records.files, only_failed), session.destination.clone())
        };
        if sources.is_empty() {
            return;
        }
        details.open_page(Page::Queue);
        details.put_on_list(sources, &destination);
    }

    fn export(&self, details: &Details, format: String) {
        let Some((session, id)) =
            self.records.borrow().current().and_then(|session| Some((session.id?, session.session_uuid.clone())))
        else {
            return;
        };
        let extension = if format == "checksum" { "xxh3" } else { &format }.to_string();
        let name = format!("DeepNodeCopy_History_{}.{extension}", id.get(..8).unwrap_or(&id));
        let (owner, state) = (details.hwnd().map(|hwnd| hwnd.0 as isize), details.state.clone());
        let language = details.code();
        std::thread::spawn(move || {
            let saved = dialog::save_file(owner, &name, &extension).and_then(|path| {
                let Some(path) = path else { return Ok(()) };
                let report = tauri::async_runtime::block_on(crate::export_history_session(&state, session, format, language))?;
                std::fs::write(path, report).map_err(|e| e.to_string())
            });
            if let Err(e) = saved {
                details::post(move |details| {
                    let text = details.text("Rapor dışa aktarma hatası", "Export error");
                    details.message(&format!("{text}: {e}"), MB_ICONERROR);
                });
            }
        });
    }

    fn copy_hash(&self, details: &Details, row: usize) {
        let hash = {
            let records = self.records.borrow();
            records.shown.get(row).and_then(|&file| hash_of(&records.files[file]).map(str::to_string))
        };
        let Some(hash) = hash else { return };
        details.copy_text(&hash);
        self.records.borrow_mut().copied = Some((hash, Instant::now()));
        self.files.all_changed();
    }
}

impl Records {
    fn current(&self) -> Option<&SessionRecord> {
        self.sessions.iter().find(|session| session.id.is_some() && session.id == self.selected)
    }
}

fn outcome(status: &str) -> Outcome {
    match status {
        "completed" => Outcome::Completed,
        "failed" => Outcome::Failed,
        "canceled" => Outcome::Canceled,
        "skipped" => Outcome::Skipped,
        _ => Outcome::Other,
    }
}

/// A state that is not an outcome yet, or never became one.
pub fn other_outcome<'a>(status: &'a str, language: &str) -> &'a str {
    match status {
        "in_progress" | "copying" | "verifying" => either(language, "Sürüyor", "Running"),
        "interrupted" => either(language, "Yarıda kaldı", "Interrupted"),
        "pending" => either(language, "Başlamadı", "Not started"),
        other => other,
    }
}

fn size_of(session: &SessionRecord) -> u64 {
    if session.transferred_bytes > 0 { session.transferred_bytes } else { session.total_bytes }
}

fn hash_of(file: &FileRecord) -> Option<&str> {
    file.dst_hash.as_deref().or(file.src_hash.as_deref())
}

/// Every source once, in the order of the files.
fn sources_again(files: &[FileRecord], only_failed: bool) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    files
        .iter()
        .filter(|file| !only_failed || file.status == "failed")
        .filter(|file| seen.insert(file.src_path.as_str()))
        .map(|file| file.src_path.clone())
        .collect()
}

fn matching(files: &[FileRecord], status: Option<&str>, text: &str) -> Vec<usize> {
    let contains = |value: &str| value.to_lowercase().contains(text);
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| status.is_none_or(|status| file.status == status))
        .filter(|(_, file)| {
            text.is_empty()
                || contains(&file.src_path)
                || contains(&file.dst_path)
                || file.error_message.as_deref().is_some_and(contains)
                || file.dst_hash.as_deref().is_some_and(contains)
        })
        .map(|(index, _)| index)
        .collect()
}

fn speed_of(session: &SessionRecord) -> Option<String> {
    Some(session.average_speed_bps).filter(|&speed| speed > 0.0).map(|speed| format!("{}/s", format_bytes(speed as u64)))
}

fn day_of(session: &SessionRecord) -> NaiveDate {
    session.start_time.with_timezone(&chrono::Local).date_naive()
}

fn day_name(day: NaiveDate, today: NaiveDate, language: &str) -> String {
    match (today - day).num_days() {
        0 => either(language, "Bugün", "Today").to_string(),
        1 => either(language, "Dün", "Yesterday").to_string(),
        _ => day.format(if language == "en" { "%-d %b %Y" } else { day_format(language) }).to_string(),
    }
}

fn session_row(session: &SessionRecord, language: &str) -> SessionRow {
    let name = last_part(&session.destination);
    let files = counted(language, session.total_files, "{n} dosya", "{n} file", "{n} files");
    let facts = [Some(files), Some(format_bytes(size_of(session))), speed_of(session)];
    let time = session.start_time.with_timezone(&chrono::Local);
    SessionRow {
        name: name.into(),
        name_font: font_for(name, language, "Segoe UI").into(),
        time: time.format(if language == "en" { "%-I:%M %p" } else { "%H:%M" }).to_string().into(),
        share: if session.total_files > 0 { session.completed_files as f32 / session.total_files as f32 } else { 0.0 },
        summary: listed(language, &facts.into_iter().flatten().collect::<Vec<_>>()).into(),
        moved: session.mode == "move",
        outcome: outcome(&session.status),
        outcome_text: other_outcome(&session.status, language).into(),
        destination: session.destination.as_str().into(),
        ..Default::default()
    }
}

fn history_file_row(file: &FileRecord, copied: Option<&str>, language: &str) -> HistoryFileRow {
    let name = last_part(&file.src_path);
    let hash = hash_of(file).unwrap_or_default();
    HistoryFileRow {
        file_kind: file_kind(name),
        name: name.into(),
        name_font: font_for(name, language, "Segoe UI").into(),
        path: file.src_path.as_str().into(),
        path_font: font_for(&file.src_path, language, "Segoe UI").into(),
        size: format_bytes(file.size).into(),
        outcome: outcome(&file.status),
        outcome_text: other_outcome(&file.status, language).into(),
        hash: hash.into(),
        copied: !hash.is_empty() && copied == Some(hash),
        error: error_text(language, file.error_message.as_deref().unwrap_or_default()).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(source: &str, status: &str) -> FileRecord {
        FileRecord {
            id: None,
            session_id: 1,
            src_path: source.into(),
            dst_path: format!(r"E:\Yedek\{}", last_part(source)),
            size: 2048,
            status: status.into(),
            src_hash: None,
            dst_hash: (status == "completed").then(|| "AB12".to_string()),
            error_message: (status == "failed").then(|| "Disk dolu".to_string()),
            retry_count: 0,
        }
    }

    #[test]
    fn files_are_found_by_status_and_text() {
        let files = [file(r"D:\Film.mkv", "completed"), file(r"D:\not.txt", "failed"), file(r"D:\film2.mkv", "skipped")];
        assert_eq!(matching(&files, None, ""), [0, 1, 2]);
        assert_eq!(matching(&files, None, "film"), [0, 2]);
        assert_eq!(matching(&files, Some("skipped"), "film"), [2]);
        assert_eq!(matching(&files, None, "disk dolu"), [1]);
        assert_eq!(matching(&files, None, "ab12"), [0]);
    }

    #[test]
    fn a_transfer_is_repeated_with_every_source_once() {
        let files = [file(r"D:\a", "completed"), file(r"D:\b", "failed"), file(r"D:\a", "failed")];
        assert_eq!(sources_again(&files, false), [r"D:\a", r"D:\b"]);
        assert_eq!(sources_again(&files, true), [r"D:\b", r"D:\a"]);
    }

    #[test]
    fn unfinished_transfers_are_named_in_words() {
        assert_eq!(other_outcome("interrupted", "tr"), "Yarıda kaldı");
        assert_eq!(other_outcome("in_progress", "de"), "Läuft");
        assert_eq!(other_outcome("something new", "tr"), "something new");
    }

    #[test]
    fn days_are_named_from_today() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert_eq!(day_name(day(24), day(24), "tr"), "Bugün");
        assert_eq!(day_name(day(23), day(24), "en"), "Yesterday");
        assert_eq!(day_name(day(3), day(24), "tr"), "03.12.2026");
        assert_eq!(day_name(day(3), day(24), "en"), "3 Dec 2026");
    }

    #[test]
    fn a_row_shows_the_checksum_and_marks_it_when_copied() {
        let row = history_file_row(&file(r"D:\Arşiv\film.mkv", "completed"), Some("AB12"), "tr");
        assert_eq!((row.name.as_str(), row.size.as_str(), row.hash.as_str(), row.copied), ("film.mkv", "2.0 KB", "AB12", true));
        let row = history_file_row(&file(r"D:\not.txt", "failed"), Some("AB12"), "tr");
        assert_eq!((row.outcome, row.error.as_str(), row.copied), (Outcome::Failed, "Disk dolu", false));
    }
}
