// Prevents additional console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

mod about;
#[cfg(windows)]
mod clipboard;
#[cfg(unix)]
#[path = "clipboard_unix.rs"]
mod clipboard;
mod copy_window;
mod curve;
mod desk;
mod details;
#[cfg(windows)]
mod dialog;
#[cfg(unix)]
#[path = "dialog_unix.rs"]
mod dialog;
mod history_page;
mod jobs;
mod platform;
mod popup;
mod privacy;
mod rows;
mod screens;
mod settings;
mod signals;
#[cfg(windows)]
mod taskbar;
#[cfg(unix)]
#[path = "taskbar_unix.rs"]
mod taskbar;
mod texts;
mod ui_thread;
mod without_windows;
/// The native windows, laid out in `ui/*.slint`.
mod ui {
    slint::include_modules!();
}

use crate::platform::AppHandle;
use deepnode_core::conflict::policy::ConflictPolicy;
use deepnode_core::engine::config::{TransferConfig, TransferMode, VerifyMode};
use deepnode_core::engine::coordinator::TransferCoordinator;
use deepnode_core::engine::events::{ConflictInfo, ConflictResolutionChoice, EngineEvent};
use deepnode_core::engine::item::{FileItem, FileItemStatus};
use deepnode_core::engine::on_finish::{OnFinishAction, OnFinishExecutor};
use deepnode_core::engine::scanner::{FileScanner, FolderPlan};
use deepnode_core::engine::stats::TransferStats;
use deepnode_core::hash::hasher::HashAlgorithm;
use deepnode_core::{clean_path_str, is_deepnode_temp_list, validate_filesystem_path};
#[cfg(windows)]
use deepnode_core::{resolve_star_path, sanitize_path, StarPathResolution};
use deepnode_db::Database;

/// Where settings, history and logs live.
pub fn data_folder() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var("APPDATA")
            .map(|a| PathBuf::from(a).join("DeepNodeCopy"))
            .unwrap_or_else(|_| PathBuf::from("."))
    }
    #[cfg(unix)]
    {
        let home = || PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()));
        #[cfg(target_os = "macos")]
        {
            home().join("Library/Application Support/DeepNode Copy")
        }
        #[cfg(not(target_os = "macos"))]
        {
            std::env::var("XDG_DATA_HOME")
                .ok()
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join(".local/share"))
                .join("deepnode-copy")
        }
    }
}

pub fn log_engine(msg: &str) {
    // Without APPDATA there was nowhere to log, as before.
    #[cfg(windows)]
    if std::env::var_os("APPDATA").is_none() {
        return;
    }
    let dir = data_folder();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("engine.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(f, "[{}] {}", timestamp, msg);
        let _ = f.flush();
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct LaunchArgs {
    pub sources: Vec<String>,
    pub destination: Option<String>,
    pub mode: String,
    pub is_popup: bool,
    pub is_silent: bool,
    pub auto_start: bool,
    pub conflict_policy: Option<String>,
    pub on_finish: Option<String>,
    /// Physical screen point where the window's top-left corner goes (`--pos x,y`); the shell
    /// extension passes the cursor position captured at drop/paste time, like TeraCopy.
    #[serde(default)]
    pub popup_anchor: Option<(i32, i32)>,
    /// The user picked DeepNode Copy for this job in the choice window (`--chosen`).
    #[serde(default)]
    pub chosen: bool,
    /// Pasted with DeepNode Copy's own menu entry, which passes only the folder.
    #[serde(skip)]
    pub from_clipboard: bool,
    /// Temporary list files the sources were read from; see `consume_list_files`.
    #[serde(skip)]
    pub list_files: Vec<PathBuf>,
}

impl LaunchArgs {
    /// To be called by the process that takes on the request. One that only passes its command
    /// line on must leave the lists for the receiver.
    fn consume_list_files(&mut self) {
        for list in self.list_files.drain(..) {
            let _ = std::fs::remove_file(list);
        }
    }
}

/// Files the detailed window should list, from a command line without a complete job.
#[derive(Clone, Debug)]
pub struct StagedSources {
    pub sources: Vec<String>,
    pub destination: Option<String>,
}

/// What the engine does with the current file once its bytes are copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePhase {
    Writing,
    Verifying { percent: u64 },
}

/// How far a transfer is, or how it ended.
#[derive(Clone, Debug, Default)]
pub struct CurrentTransferState {
    /// Counts its runs: 0 before the first one, and a retry is another one.
    pub number: u64,
    /// "scanning", "transferring", "paused", "completed", "canceled" or "failed"
    pub status: String,
    pub stats: TransferStats,
    pub files: Vec<FileItem>,
    pub sources: Vec<String>,
    pub destination: Option<String>,
    pub active_conflict: Option<ConflictInfo>,
    pub phase: Option<FilePhase>,
    /// Why it stopped, until the user has been told.
    pub error: Option<String>,
}

impl CurrentTransferState {
    /// A new run: nothing of the last one stays visible.
    pub fn begin(&mut self, sources: &[String], destination: &str) {
        *self = Self {
            number: self.number + 1,
            status: "scanning".to_string(),
            sources: sources.to_vec(),
            destination: Some(destination.to_string()),
            ..Self::default()
        };
    }

    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "scanning" | "transferring" | "paused")
    }

    fn cancel_open_files(&mut self) {
        for file in self.files.iter_mut() {
            if matches!(file.status, FileItemStatus::Copying | FileItemStatus::Pending) {
                file.status = FileItemStatus::Canceled;
            }
        }
    }
}

/// One transfer of the list: its controls and what is known about it.
#[derive(Clone, Default)]
pub struct Transfer {
    pub id: u64,
    pub pause_flag: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub skip_flag: Arc<AtomicBool>,
    is_worker_running: Arc<AtomicBool>,
    skipped_ids: Arc<std::sync::Mutex<std::collections::HashSet<u64>>>,
    pub last_failed_items: Arc<Mutex<Vec<FileItem>>>,
    pub last_config: Arc<Mutex<Option<TransferConfig>>>,
    /// Directory work of the last run, so a retried move can still remove emptied folders.
    last_folders: Arc<Mutex<FolderPlan>>,
    conflict_sender: Arc<Mutex<Option<tokio::sync::oneshot::Sender<ConflictResolutionChoice>>>>,
    pub state: Arc<Mutex<CurrentTransferState>>,
    pub curve: Arc<std::sync::Mutex<curve::Curve>>,
}

impl Transfer {
    /// Not started yet. Once it is, the scan comes first.
    pub fn new(id: u64, sources: &[String], destination: &str) -> Self {
        let state = CurrentTransferState {
            status: "scanning".to_string(),
            sources: sources.to_vec(),
            destination: Some(destination.to_string()),
            ..Default::default()
        };
        Self { id, state: Arc::new(Mutex::new(state)), ..Default::default() }
    }

    /// A pause or cancel from here on is meant for the run that begins now.
    pub fn reset_controls(&self) {
        self.pause_flag.store(false, Ordering::SeqCst);
        self.cancel_flag.store(false, Ordering::SeqCst);
        *curve::read(&self.curve) = Default::default();
    }

    /// Lets the engine stop: raises the flag and answers a question it may be waiting for.
    async fn signal_cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        if let Some(tx) = self.conflict_sender.lock().await.take() {
            let _ = tx.send(ConflictResolutionChoice { action: "skip".to_string(), apply_to_all: false });
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    /// Rings when a transfer starts.
    transfer_claimed: Arc<tokio::sync::Notify>,
    jobs: Arc<std::sync::Mutex<jobs::Jobs>>,
    staged: Arc<std::sync::Mutex<Option<StagedSources>>>,
    screen: Arc<std::sync::Mutex<screens::Screen>>,
    #[cfg(windows)]
    carrying_over: Arc<tokio::sync::Mutex<()>>,
    /// "Always on top".
    pinned: Arc<AtomicBool>,
    /// Raised while a new job would have to queue, for choice windows open in other processes.
    transfer_signal: Arc<std::sync::Mutex<Option<signals::Signal>>>,
    /// Set, while `jobs` is locked, when the app shuts down. Requests are then left for a fresh
    /// process.
    pub closing: Arc<AtomicBool>,
    /// Requests of other processes that were confirmed to them but not handled yet.
    received_args: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    /// Held while a request is confirmed. False once this process can take no more: the sender
    /// then gets no confirmation and starts its job itself.
    accepts_requests: Arc<tokio::sync::Mutex<bool>>,
    pub db: Arc<Mutex<Option<Database>>>,
}

impl AppState {
    fn new(db: Option<Database>) -> Self {
        Self {
            transfer_claimed: Default::default(),
            jobs: Default::default(),
            staged: Default::default(),
            screen: Default::default(),
            #[cfg(windows)]
            carrying_over: Default::default(),
            pinned: Default::default(),
            transfer_signal: Default::default(),
            closing: Default::default(),
            received_args: Default::default(),
            accepts_requests: Arc::new(Mutex::new(true)),
            db: Arc::new(Mutex::new(db)),
        }
    }

    pub fn jobs(&self) -> std::sync::MutexGuard<'_, jobs::Jobs> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn screen(&self) -> screens::Screen {
        *self.screen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the one before.
    pub fn set_screen(&self, screen: screens::Screen) -> screens::Screen {
        std::mem::replace(&mut *self.screen.lock().unwrap_or_else(|e| e.into_inner()), screen)
    }

    pub fn take_staged(&self) -> Option<StagedSources> {
        self.staged.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned.load(Ordering::SeqCst)
    }

    pub fn set_pinned(&self, pinned: bool) {
        self.pinned.store(pinned, Ordering::SeqCst);
    }

    /// Something is copied or about to be.
    pub fn is_busy(&self) -> bool {
        self.jobs().is_busy()
    }
}

#[cfg(windows)]
fn recombine_split_paths(tokens: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].starts_with('/') || tokens[i].starts_with('-') {
            result.push(tokens[i].clone());
            i += 1;
            continue;
        }

        let mut best_combined = tokens[i].clone();
        let mut best_j = i;

        let has_star = tokens[i].starts_with('*');
        let base = if has_star { tokens[i].trim_start_matches('*') } else { tokens[i].as_str() };
        let base_exists = sanitize_path(base).exists();
        let mut candidate = tokens[i].clone();
        let mut j = i + 1;
        while j < tokens.len() {
            if tokens[j].starts_with('/') || tokens[j].starts_with('-') {
                break;
            }

            candidate.push(' ');
            candidate.push_str(&tokens[j]);
            let check_path = if has_star {
                candidate.trim_start_matches('*')
            } else {
                &candidate
            };
            let p = sanitize_path(check_path);
            if p.exists() {
                best_combined = candidate.clone();
                best_j = j;
                break;
            }
            // An existing path is already complete; absorbing the next argument (e.g. a
            // `*deepnode_list_*.tmp` followed by the destination) corrupts both.
            if !base_exists && p.parent().map(|par| par.exists()).unwrap_or(false) && p.is_absolute() {
                best_combined = candidate.clone();
                best_j = j;
            }
            j += 1;
        }

        if best_j > i {
            result.push(best_combined);
            i = best_j + 1;
        } else {
            result.push(tokens[i].clone());
            i += 1;
        }
    }
    result
}

#[cfg(windows)]
fn parse_cli_args(args: &[String]) -> LaunchArgs {
    let mut sources = Vec::new();
    let mut destination = None;
    let mut mode = "copy".to_string();
    let mut mode_explicit = false;
    let mut is_popup = false;
    let mut is_silent = false;
    let mut auto_start = false;
    let mut conflict_policy = None;
    let mut on_finish = None;
    let mut popup_anchor = None;
    let mut chosen = false;
    let mut from_clipboard = false;
    let mut list_files = Vec::new();

    if args.len() > 1 {
        let first = clean_path_str(&args[1]).to_lowercase();
        let mut idx = 1;

        if first == "copy" {
            mode = "copy".to_string();
            mode_explicit = true;
            auto_start = true;
            idx = 2;
        } else if first == "move" {
            mode = "move".to_string();
            mode_explicit = true;
            auto_start = true;
            idx = 2;
        }

        let recombined = recombine_split_paths(&args[idx..]);
        let mut positional = Vec::new();
        let mut r_idx = 0;

        while r_idx < recombined.len() {
            let raw_arg = &recombined[r_idx];
            let arg = clean_path_str(raw_arg);
            if arg.is_empty() {
                r_idx += 1;
                continue;
            }

            if arg.eq_ignore_ascii_case("--popup") || arg.eq_ignore_ascii_case("-p") {
                is_popup = true;
            } else if arg.eq_ignore_ascii_case("--chosen") {
                chosen = true;
            } else if arg.eq_ignore_ascii_case("--silent") || arg.eq_ignore_ascii_case("--background") || arg.eq_ignore_ascii_case("-b") {
                is_silent = true;
            } else if arg.eq_ignore_ascii_case("--pos") && r_idx + 1 < recombined.len() {
                let pos = clean_path_str(&recombined[r_idx + 1]);
                popup_anchor = pos
                    .split_once(',')
                    .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)));
                r_idx += 1;
            } else if arg.eq_ignore_ascii_case("--mode") && r_idx + 1 < recombined.len() {
                mode = clean_path_str(&recombined[r_idx + 1]);
                mode_explicit = true;
                r_idx += 1;
            } else if arg.eq_ignore_ascii_case("--target") && r_idx + 1 < recombined.len() {
                let target_cleaned = clean_path_str(&recombined[r_idx + 1]);
                if !target_cleaned.is_empty() {
                    destination = Some(target_cleaned);
                }
                r_idx += 1;
            } else if arg.eq_ignore_ascii_case("--source") {
                r_idx += 1;
                while r_idx < recombined.len() && !recombined[r_idx].starts_with('-') && !recombined[r_idx].starts_with('/') {
                    let cleaned = clean_path_str(&recombined[r_idx]);
                    if !cleaned.is_empty() {
                        if cleaned.starts_with('*') {
                            let file_path = clean_path_str(cleaned.trim_start_matches('*'));
                            let path = sanitize_path(&file_path);
                            match resolve_star_path(&path) {
                                StarPathResolution::FileList(items_from_list) => {
                                    sources.extend(items_from_list);
                                    if is_deepnode_temp_list(&path) {
                                        list_files.push(path);
                                    }
                                }
                                StarPathResolution::SingleSource(p) => {
                                    sources.push(p.to_string_lossy().to_string());
                                }
                                StarPathResolution::NotFound(p) => {
                                    sources.push(p.to_string_lossy().to_string());
                                }
                            }
                        } else {
                            positional.push(cleaned);
                        }
                    }
                    r_idx += 1;
                }
                continue;
            } else if arg.eq_ignore_ascii_case("/overwriteolder") {
                conflict_policy = Some("older".to_string());
            } else if arg.eq_ignore_ascii_case("/skipall") {
                conflict_policy = Some("skip".to_string());
            } else if arg.eq_ignore_ascii_case("/overwriteall") {
                conflict_policy = Some("overwrite".to_string());
            } else if arg.eq_ignore_ascii_case("/renameall") {
                conflict_policy = Some("auto_rename".to_string());
            } else if arg.eq_ignore_ascii_case("/close") {
                on_finish = Some("close_app".to_string());
            } else if arg.eq_ignore_ascii_case("/noclose") {
                on_finish = Some("do_nothing".to_string());
            } else if arg.eq_ignore_ascii_case("/shutdown") {
                on_finish = Some("shutdown".to_string());
            } else if arg.starts_with('*') {
                let file_path = clean_path_str(arg.trim_start_matches('*'));
                let path = sanitize_path(&file_path);
                match resolve_star_path(&path) {
                    StarPathResolution::FileList(items_from_list) => {
                        sources.extend(items_from_list);
                        if is_deepnode_temp_list(&path) {
                            list_files.push(path);
                        }
                    }
                    StarPathResolution::SingleSource(p) => {
                        positional.push(p.to_string_lossy().to_string());
                    }
                    StarPathResolution::NotFound(p) => {
                        positional.push(p.to_string_lossy().to_string());
                    }
                }
            } else if !arg.starts_with('-') && !arg.starts_with('/') {
                positional.push(arg);
            }
            r_idx += 1;
        }

        if destination.is_none() && positional.len() > 1 && (auto_start || is_popup) {
            destination = positional.pop().map(|p| clean_path_str(&p));
            for p in positional {
                let c = clean_path_str(&p);
                if !c.is_empty() {
                    sources.push(c);
                }
            }
        } else if destination.is_none() && positional.len() == 1 && (auto_start || is_popup) {
            destination = positional.pop().map(|p| clean_path_str(&p));
        } else {
            for p in positional {
                let c = clean_path_str(&p);
                if !c.is_empty() {
                    sources.push(c);
                }
            }
        }
    }

    let destination = destination.map(|d| clean_path_str(&d)).filter(|d| !d.is_empty());
    let mut sources: Vec<String> = sources
        .into_iter()
        .map(|s| clean_path_str(&s))
        .filter(|s| !s.is_empty())
        .collect();

    // If destination is specified (e.g. via --target from Explorer context menu) but sources is empty,
    // automatically read the copied file list from Windows Clipboard!
    if destination.is_some() && sources.is_empty() && !chosen {
        #[cfg(target_os = "windows")]
        {
            let (clip_files, clip_is_move) = get_clipboard_hdrop_info();
            if !clip_files.is_empty() {
                sources = clip_files;
                from_clipboard = true;
                is_popup = true;
                if !mode_explicit {
                    mode = if clip_is_move { "move" } else { "copy" }.to_string();
                }
            }
        }
    }

    if destination.is_some() && !sources.is_empty() && !is_popup && !chosen && (mode == "copy" || mode == "move") {
        auto_start = true;
    }

    LaunchArgs {
        sources,
        destination,
        mode,
        is_popup,
        is_silent,
        auto_start,
        conflict_policy,
        on_finish,
        popup_anchor,
        chosen,
        from_clipboard,
        list_files,
    }
}

/// The running instance has another working folder: paths have to say where they start.
#[cfg(unix)]
fn absolute_args(mut args: Vec<String>) -> Vec<String> {
    for i in 1..args.len() {
        let is_verb = i == 1 && (args[1].eq_ignore_ascii_case("copy") || args[1].eq_ignore_ascii_case("move"));
        let is_path = !is_verb && !args[i].starts_with("--") && !args[i].starts_with("*/") && args[i - 1] != "--mode";
        if let Some(path) = is_path.then(|| std::path::absolute(&args[i]).ok()).flatten() {
            args[i] = path.to_string_lossy().into_owned();
        }
    }
    args
}

/// `copy`/`move SOURCES... DESTINATION`, or paths only, which go on the list. Options start with
/// `--`; an argument that starts with `/` is a path there, never an option.
#[cfg(unix)]
fn parse_cli_args(args: &[String]) -> LaunchArgs {
    let mut sources = Vec::new();
    let mut destination = None;
    let mut mode = "copy".to_string();
    let mut auto_start = false;
    let mut is_silent = false;
    let mut conflict_policy = None;
    let mut on_finish = None;

    let mut idx = 1;
    if args.len() > 1 && (args[1].eq_ignore_ascii_case("copy") || args[1].eq_ignore_ascii_case("move")) {
        mode = args[1].to_lowercase();
        auto_start = true;
        idx = 2;
    }
    let mut chosen = false;
    let mut list_files = Vec::new();
    let mut positional = Vec::new();
    let mut i = idx;
    while i < args.len() {
        let arg = clean_path_str(&args[i]);
        if arg.is_empty() {
            i += 1;
            continue;
        }
        if arg == "--silent" || arg == "--background" {
            is_silent = true;
        } else if arg == "--chosen" {
            // From `popup::chosen_args`: a job that an ending process passes on.
            chosen = true;
        } else if let Some(list) = arg.strip_prefix('*').filter(|_| chosen) {
            positional.extend(deepnode_core::read_file_list(Path::new(list)));
            if is_deepnode_temp_list(Path::new(list)) {
                list_files.push(PathBuf::from(list));
            }
        } else if arg == "--mode" && i + 1 < args.len() {
            mode = clean_path_str(&args[i + 1]);
            i += 1;
        } else if arg == "--target" && i + 1 < args.len() {
            let target = clean_path_str(&args[i + 1]);
            if !target.is_empty() {
                destination = Some(target);
            }
            i += 1;
        } else if arg == "--source" {
            i += 1;
            while i < args.len() && !args[i].starts_with("--") {
                let cleaned = clean_path_str(&args[i]);
                if !cleaned.is_empty() {
                    sources.push(cleaned);
                }
                i += 1;
            }
            continue;
        } else if arg == "--overwriteolder" {
            conflict_policy = Some("older".to_string());
        } else if arg == "--skipall" {
            conflict_policy = Some("skip".to_string());
        } else if arg == "--overwriteall" {
            conflict_policy = Some("overwrite".to_string());
        } else if arg == "--renameall" {
            conflict_policy = Some("auto_rename".to_string());
        } else if arg == "--close" {
            on_finish = Some("close_app".to_string());
        } else if arg == "--noclose" {
            on_finish = Some("do_nothing".to_string());
        } else if arg == "--shutdown" {
            on_finish = Some("shutdown".to_string());
        } else if !arg.starts_with("--") {
            positional.push(arg);
        }
        i += 1;
    }

    // With a verb the last path is the destination, as on Windows.
    if destination.is_none() && auto_start && !positional.is_empty() {
        destination = positional.pop();
    }
    sources.extend(positional);

    let destination = destination.map(|d| clean_path_str(&d)).filter(|d| !d.is_empty());
    let sources: Vec<String> = sources.into_iter().map(|s| clean_path_str(&s)).filter(|s| !s.is_empty()).collect();
    if destination.is_some() && !sources.is_empty() && (mode == "copy" || mode == "move") {
        auto_start = true;
    }

    LaunchArgs {
        sources,
        destination,
        mode,
        is_popup: false,
        is_silent,
        auto_start,
        conflict_policy,
        on_finish,
        popup_anchor: None,
        chosen,
        from_clipboard: false,
        list_files,
    }
}

pub async fn toggle_pause(transfer: &Transfer) {
    let mut now = transfer.state.lock().await;
    if !now.is_active() {
        return;
    }
    let paused = !transfer.pause_flag.fetch_xor(true, Ordering::SeqCst);
    // During the scan the flag alone waits for the first file.
    if now.status != "scanning" {
        now.status = if paused { "paused" } else { "transferring" }.to_string();
    }
}

/// Cancels a running transfer and waits until it has wound up. Atomic copies write to a .dnpart-*
/// temporary sibling, which the copier removes itself; a file at the target is never touched here.
pub async fn stop_transfer(state: &AppState, transfer: &Transfer) {
    log_engine(&format!("canceling transfer {}", transfer.id));
    transfer.signal_cancel().await;

    // Wait up to 2000ms for the worker to exit its loop and write its DB records
    let start = std::time::Instant::now();
    while state.jobs().holds_disks(transfer.id) && start.elapsed() < std::time::Duration::from_millis(2000) {
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }

    let mut now = transfer.state.lock().await;
    now.status = "canceled".to_string();
    now.active_conflict = None;
    now.stats.current_speed_bps = 0;
    now.stats.eta_seconds = 0;
    for file in now.files.iter_mut() {
        if file.status == FileItemStatus::Copying
            || file.status == FileItemStatus::Pending
            || (file.status != FileItemStatus::Completed && file.bytes_transferred > 0)
        {
            file.status = FileItemStatus::Canceled;
        }
    }
}

pub fn skip_current(transfer: &Transfer) {
    log_engine("skipping the current file");
    transfer.skip_flag.store(true, Ordering::SeqCst);
}

/// Skips these files of a running transfer, also one that is being copied.
pub async fn skip_files(transfer: &Transfer, ids: Vec<u64>) {
    log_engine(&format!("skipping files {:?}", ids));
    transfer.skipped_ids.lock().unwrap_or_else(|e| e.into_inner()).extend(&ids);
    let mut now = transfer.state.lock().await;
    for file in now.files.iter_mut().filter(|file| ids.contains(&file.id)) {
        if file.status == FileItemStatus::Copying || file.status == FileItemStatus::Verifying {
            transfer.skip_flag.store(true, Ordering::SeqCst);
        } else if file.status == FileItemStatus::Pending {
            file.status = FileItemStatus::Skipped;
        }
    }
}

/// Skips these files of a running transfer and takes them off its list.
pub async fn remove_queued_files(transfer: &Transfer, ids: Vec<u64>) {
    log_engine(&format!("removing files {:?}", ids));
    transfer.skipped_ids.lock().unwrap_or_else(|e| e.into_inner()).extend(&ids);
    let mut now = transfer.state.lock().await;
    let current = |file: &FileItem| matches!(file.status, FileItemStatus::Copying | FileItemStatus::Verifying);
    if now.files.iter().any(|file| ids.contains(&file.id) && current(file)) {
        transfer.skip_flag.store(true, Ordering::SeqCst);
    }
    now.files.retain(|f| !ids.contains(&f.id) || f.status == FileItemStatus::Completed);
    now.stats.total_files = now.files.len();
    now.stats.total_bytes = now.files.iter().map(|f| f.size).sum();
}

/// Opens the file manager with the file selected, or in the folder.
pub fn show_in_folder(path: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let clean = clean_path_str(path);
        let target_path = validate_filesystem_path(&clean)?;
        if !target_path.exists() {
            return Err(format!("Dosya veya klasör bulunamadı: {:?}", target_path));
        }

        let p_str = target_path.to_string_lossy().to_string();
        if target_path.is_file() {
            std::process::Command::new("explorer")
                .args(["/select,", &p_str])
                .creation_flags(0x08000000)
                .spawn()
                .map_err(|e| e.to_string())?;
        } else {
            std::process::Command::new("explorer")
                .arg(&p_str)
                .creation_flags(0x08000000)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        let clean = clean_path_str(path);
        let target_path = validate_filesystem_path(&clean)?;
        if !path_exists(&target_path) {
            return Err(format!("Dosya veya klasör bulunamadı: {:?}", target_path));
        }
        if target_path.is_dir() {
            return open_folder(path);
        }
        // macOS reveals the file or link in Finder; elsewhere the folder opens, there is no selection.
        #[cfg(target_os = "macos")]
        let opened = std::process::Command::new("open").arg("-R").arg(&target_path).spawn();
        #[cfg(not(target_os = "macos"))]
        let opened = std::process::Command::new("xdg-open").arg(target_path.parent().unwrap_or(&target_path)).spawn();
        opened.map_err(|e| e.to_string())?;
        Ok(())
    }
}

pub fn open_folder(path: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let clean = clean_path_str(path);
        let target_path = validate_filesystem_path(&clean)?;
        if !target_path.exists() {
            return Err(format!("Klasör bulunamadı: {:?}", target_path));
        }
        if !target_path.is_dir() {
            return Err(format!("Belirtilen yol bir klasör değil: {:?}", target_path));
        }

        let p_str = target_path.to_string_lossy().to_string();
        std::process::Command::new("explorer")
            .arg(&p_str)
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(unix)]
    {
        let clean = clean_path_str(path);
        let target_path = validate_filesystem_path(&clean)?;
        if !target_path.exists() {
            return Err(format!("Klasör bulunamadı: {:?}", target_path));
        }
        if !target_path.is_dir() {
            return Err(format!("Belirtilen yol bir klasör değil: {:?}", target_path));
        }
        folder_opener().arg(&target_path).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// The program that opens folders and addresses. No shell is involved, so a name with spaces or
/// quotes stays one argument.
#[cfg(unix)]
fn folder_opener() -> std::process::Command {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::process::Command::new("xdg-open")
    }
}

#[cfg(target_os = "windows")]
fn get_clipboard_hdrop_info() -> (Vec<String>, bool) {
    use windows::Win32::Foundation::{HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP: u32 = 15;
    const DROPEFFECT_MOVE: u32 = 2;

    let mut files = Vec::new();
    let mut is_move = false;
    unsafe {
        let mut opened = false;
        for _ in 0..6 {
            if OpenClipboard(HWND::default()).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if opened {
            if let Ok(handle) = GetClipboardData(CF_HDROP) {
                if !handle.0.is_null() {
                    let hdrop = HDROP(handle.0);
                    let count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
                    for i in 0..count {
                        let len = DragQueryFileW(hdrop, i, None) as usize;
                        if len > 0 {
                            let mut buf = vec![0u16; len + 1];
                            DragQueryFileW(hdrop, i, Some(&mut buf));
                            let path = String::from_utf16_lossy(&buf[..len]);
                            let trimmed = path.trim();
                            if !trimmed.is_empty() {
                                files.push(trimmed.to_string());
                            }
                        }
                    }
                }
            }

            // Explorer stores whether the cut (Ctrl+X) or copied (Ctrl+C) data is on the
            // clipboard in the "Preferred DropEffect" format.
            let format = RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect"));
            if format != 0 {
                if let Ok(handle) = GetClipboardData(format) {
                    if !handle.0.is_null() {
                        let hglobal = HGLOBAL(handle.0);
                        let ptr = GlobalLock(hglobal);
                        if !ptr.is_null() {
                            let effect = std::ptr::read_unaligned(ptr as *const u32);
                            is_move = (effect & DROPEFFECT_MOVE) != 0;
                        }
                        let _ = GlobalUnlock(hglobal);
                    }
                }
            }

            let _ = CloseClipboard();
        }
    }
    (files, is_move)
}

/// What `web/settings.js` found in the browser storage of an older version.
#[cfg(windows)]
#[tauri::command]
fn carry_over_settings(
    language: String,
    remember: bool,
    last_choice: Option<settings::Choice>,
    transfer: settings::TransferSettings,
) -> Result<(), String> {
    settings::update(&settings::path(), |s| s.carry_over(language, remember, last_choice, transfer))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The name changes with the protocol: a build that does not confirm requests is never asked.
#[cfg(target_os = "windows")]
const IPC_PIPE: &str = r"\\.\pipe\deepnode_copy_ipc_v2";
const IPC_CONFIRMED: u8 = b'1';

/// True once the primary instance has confirmed that it takes care of the request.
#[cfg(target_os = "windows")]
fn try_send_args_to_existing_instance(args: &[String]) -> bool {
    use std::io::{Read, Write};
    use windows::Win32::System::Pipes::WaitNamedPipeW;
    use windows::core::HSTRING;

    // Check if pipe exists or wait briefly (300ms)
    if !unsafe { WaitNamedPipeW(&HSTRING::from(IPC_PIPE), 300).as_bool() } {
        return false;
    }
    let Ok(mut pipe) = std::fs::OpenOptions::new().read(true).write(true).open(IPC_PIPE) else { return false };
    // We were started by Explorer and hold foreground rights; pass them to the primary
    // instance so it can bring its popup to the front.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX); // ASFW_ANY
    }
    let Ok(json) = serde_json::to_string(args) else { return false };
    // Reading a pipe has no timeout of its own, and a stuck primary must not block this process.
    let (confirmed, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reply = [0u8; 1];
        let ok = writeln!(pipe, "{}", json).is_ok() && pipe.read_exact(&mut reply).is_ok() && reply[0] == IPC_CONFIRMED;
        let _ = confirmed.send(ok);
    });
    answer.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or(false)
}

#[cfg(unix)]
fn try_send_args_to_existing_instance(args: &[String]) -> bool {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let Ok(mut stream) = UnixStream::connect(socket_path()) else { return false };
    let Ok(json) = serde_json::to_string(args) else { return false };
    // A stuck primary must not block this process.
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut reply = [0u8; 1];
    writeln!(stream, "{}", json).is_ok() && stream.read_exact(&mut reply).is_ok() && reply[0] == IPC_CONFIRMED
}

/// The socket that marks the primary instance: runtime dir, per-user temp dir on macOS (short
/// enough for `sun_path`), or the data folder.
#[cfg(unix)]
fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("deepnode-copy.sock");
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::env::temp_dir().join("deepnode-copy.sock")
    }
    #[cfg(not(target_os = "macos"))]
    {
        data_folder().join("deepnode-copy.sock")
    }
}

#[cfg(unix)]
static PRIMARY_SOCKET: std::sync::Mutex<Option<std::os::unix::net::UnixListener>> = std::sync::Mutex::new(None);
/// Path and `(dev, ino)` of the socket file this process bound.
#[cfg(unix)]
static OWNED_SOCKET: std::sync::Mutex<Option<(PathBuf, u64, u64)>> = std::sync::Mutex::new(None);

#[cfg(unix)]
fn socket_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Binds the primary socket. One whose owner is gone is stale and may be replaced.
#[cfg(unix)]
fn bind_or_replace_stale(path: &Path) -> std::io::Result<(std::os::unix::net::UnixListener, (u64, u64))> {
    use std::io::ErrorKind;
    use std::os::unix::net::{UnixListener, UnixStream};
    // One at a time: of two that find a stale socket, the second would remove the new one of the first.
    let turn = std::fs::File::create(path.with_extension("lock"))?;
    turn.lock()?;
    let listener = match UnixListener::bind(path) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => match UnixStream::connect(path) {
            // Replace only when no process listens; a full backlog or EINTR can fail differently.
            Err(connect_err) if connect_err.kind() == ErrorKind::ConnectionRefused => {
                if let Err(rm) = std::fs::remove_file(path) {
                    if rm.kind() != ErrorKind::NotFound {
                        return Err(rm);
                    }
                }
                UnixListener::bind(path)?
            }
            _ => return Err(e),
        },
        result => result?,
    };
    let id = socket_id(path).ok_or_else(|| std::io::Error::other("bound socket disappeared"))?;
    Ok((listener, id))
}

/// Removes the socket file only if it is still the one this process bound, under the same lock.
#[cfg(unix)]
fn remove_socket_if_owned(path: &Path, owned: (u64, u64)) {
    let Ok(turn) = std::fs::File::create(path.with_extension("lock")) else { return };
    if turn.lock().is_err() {
        return;
    }
    if socket_id(path) == Some(owned) {
        let _ = std::fs::remove_file(path);
    }
}

fn handle_received_args(app: &AppHandle, state: &AppState) {
    if state.closing.load(Ordering::SeqCst) {
        log_engine("handle_received_args: app is closing, request deferred");
        return; // `shut_down` passes them on
    }
    let received = std::mem::take(&mut *state.received_args.lock().unwrap_or_else(|e| e.into_inner()));
    for args in received {
        let mut launch_args = parse_cli_args(&args);
        launch_args.consume_list_files();
        carry_out(app, state, launch_args);
    }
}

/// Does what a command line asks for: this process's own or one another process passed on. Must be
/// called on the main thread.
fn carry_out(app: &AppHandle, state: &AppState, args: LaunchArgs) {
    match args.destination {
        Some(destination) if (args.chosen || args.auto_start) && !args.sources.is_empty() => {
            // A job that starts at once without the choice window runs with fixed settings.
            let fixed = !args.chosen && !state.is_busy();
            let settings = fixed.then(|| settings::TransferSettings {
                on_finish: args.on_finish.unwrap_or_else(|| "do_nothing".to_string()),
                ..Default::default()
            });
            let job = jobs::Job {
                sources: args.sources,
                destination,
                mode: args.mode,
                conflict_policy: args.conflict_policy,
                settings,
                exclude_paths: Vec::new(),
            };
            jobs::add(app, state, job, args.popup_anchor);
        }
        destination => {
            if !args.sources.is_empty() {
                let staged = StagedSources { sources: args.sources, destination };
                *state.staged.lock().unwrap_or_else(|e| e.into_inner()) = Some(staged);
            }
            screens::show_details(app, state, None);
        }
    }
}

/// Reads one request line: at most 4 MiB, with a deadline for every chunk.
async fn read_request_line(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];
    let mut too_long = false;
    loop {
        let n = match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            _ => break,
        };
        if n == 0 {
            break;
        }
        let newline = chunk[..n].iter().position(|&b| b == b'\n');
        let take = newline.map(|i| i + 1).unwrap_or(n);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() > 4 * 1024 * 1024 {
            too_long = true;
            break;
        }
        if newline.is_some() {
            break;
        }
    }
    if too_long {
        log_engine("IPC request rejected: payload exceeded 4 MiB");
        return None;
    }
    std::str::from_utf8(&buf).ok().map(|text| text.trim().to_string())
}

/// Confirms a request to its sender and hands it to the main thread.
async fn take_request(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    app: &AppHandle,
    state: &AppState,
    args: Vec<String>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let accepts = state.accepts_requests.lock().await;
    if !*accepts {
        return; // no confirmation: the sender becomes the next primary instance
    }
    state.received_args.lock().unwrap_or_else(|e| e.into_inner()).push(args);
    let _ = stream.write_all(&[IPC_CONFIRMED]).await;
    // The sender hangs up when it has read the answer; exiting earlier could lose it.
    let mut chunk = [0u8; 4096];
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), stream.read(&mut chunk)).await;
    drop(accepts);
    let (its_app, state) = (app.clone(), state.clone());
    let _ = app.run_on_main_thread(move || handle_received_args(&its_app, &state));
}

#[cfg(target_os = "windows")]
fn start_ipc_pipe_server(app: AppHandle, state: AppState) {
    crate::platform::spawn(async move {
        use tokio::net::windows::named_pipe::ServerOptions;

        let mut first = true;

        loop {
            let server_res = ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create(IPC_PIPE);

            let server = match server_res {
                Ok(s) => {
                    first = false;
                    s
                }
                Err(e) => {
                    log_engine(&format!("IPC Named Pipe server create error: {:?}", e));
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
            };

            let mut server = match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                server.connect(),
            )
            .await
            {
                Ok(Ok(())) => server,
                _ => continue,
            };

            let Some(text) = read_request_line(&mut server).await else { continue };
            if let Ok(forwarded_args) = serde_json::from_str::<Vec<String>>(&text) {
                log_engine(&format!("IPC Named Pipe received arguments from secondary instance: {:?}", forwarded_args));
                take_request(&mut server, &app, &state, forwarded_args).await;
            }
        }
    });
}

#[cfg(unix)]
fn start_ipc_socket_server(app: AppHandle, state: AppState) {
    let Some(listener) = PRIMARY_SOCKET.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    crate::platform::spawn(async move {
        let listener = match tokio::net::UnixListener::from_std(listener) {
            Ok(listener) => listener,
            Err(e) => {
                log_engine(&format!("IPC socket server error: {:?}", e));
                return;
            }
        };
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    log_engine(&format!("IPC socket accept error: {:?}", e));
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
            };
            let Some(text) = read_request_line(&mut stream).await else { continue };
            if let Ok(forwarded_args) = serde_json::from_str::<Vec<String>>(&text) {
                log_engine(&format!("IPC socket received arguments from secondary instance: {:?}", forwarded_args));
                take_request(&mut stream, &app, &state, forwarded_args).await;
            }
        }
    });
}

/// Handle of the mutex that marks this process as the primary instance.
#[cfg(windows)]
static PRIMARY_MUTEX_HANDLE: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

/// Closes the app at the user's wish, whatever is still running or queued.
pub async fn shut_down(app: AppHandle, state: AppState) {
    let already_closing = {
        let _jobs = state.jobs(); // see `AppState::closing`
        state.closing.swap(true, Ordering::SeqCst)
    };
    if !already_closing {
        finish_closing(app, state).await;
    }
}

/// Cancels the running transfers, lets them remove their temporary files and write their history,
/// applies a staged update and exits. Jobs that arrived too late go to a new process. `closing` is set.
pub async fn finish_closing(app: AppHandle, state: AppState) {
    let transfers = state.jobs().transfers();
    for transfer in &transfers {
        transfer.signal_cancel().await;
    }

    // Hide windows immediately for instant UI feedback
    screens::hide_all();

    // Give active workers up to 1s to exit, clean their partial file and finalize SQLite records
    let start = std::time::Instant::now();
    let running = || transfers.iter().any(|transfer| transfer.is_worker_running.load(Ordering::SeqCst));
    while running() && start.elapsed() < std::time::Duration::from_millis(1000) {
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }

    // A request the main thread began to handle just before `closing` was set reaches `jobs`
    // first; every later one stays in `received_args`.
    let (handled, main_thread) = tokio::sync::oneshot::channel();
    let _ = app.run_on_main_thread(move || {
        let _ = handled.send(());
    });
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), main_thread).await;

    // Nothing is confirmed to other processes from here on, so what is collected now is complete.
    *state.accepts_requests.lock().await = false;
    let mut deferred = std::mem::take(&mut *state.received_args.lock().unwrap_or_else(|e| e.into_inner()));
    let late = state.jobs().take_late();
    for job in late {
        match popup::chosen_args(&job.sources, &job.destination, &job.mode, None) {
            Ok(args) => deferred.push(std::iter::once(String::new()).chain(args).collect()),
            Err(e) => log_engine(&format!("shut_down: a waiting job could not be passed on: {}", e)),
        }
    }

    // Nothing is copied here any more; an installer would wait for that.
    signals::set(&state.transfer_signal, signals::TRANSFER_ACTIVE, false);

    // Apply any staged silent update on exit. The installer closes every running instance, so
    // it has to wait when another one is about to be started.
    #[cfg(target_os = "windows")]
    if deferred.is_empty() && !INSTALLER_STARTED.load(Ordering::SeqCst) {
        apply_silent_update_on_exit();
    }

    flush_telemetry();
    // Give up the single-instance role first, or the new process would report back to us.
    #[cfg(unix)]
    if let Some((path, dev, ino)) = OWNED_SOCKET.lock().unwrap_or_else(|e| e.into_inner()).take() {
        remove_socket_if_owned(&path, (dev, ino));
    }
    if !deferred.is_empty() {
        #[cfg(windows)]
        if let Some(handle) = PRIMARY_MUTEX_HANDLE.get() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(windows::Win32::Foundation::HANDLE(
                    *handle as *mut std::ffi::c_void,
                ));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            for args in deferred {
                log_engine("shut_down: starting a new instance for a deferred request");
                let _ = std::process::Command::new(&exe).args(args.iter().skip(1)).spawn();
            }
        }
    }
    std::process::exit(0);
}

/// The folder to copy into when the user names a file of it.
pub fn destination_folder(path: &str) -> String {
    let clean = clean_path_str(path);
    match Path::new(&clean).parent() {
        Some(parent) if Path::new(&clean).is_file() => parent.to_string_lossy().to_string(),
        _ => clean,
    }
}

/// A dangling link still exists as a link on unix; Windows keeps its plain check.
fn path_exists(path: &Path) -> bool {
    #[cfg(unix)]
    { std::fs::symlink_metadata(path).is_ok() }
    #[cfg(windows)]
    { path.exists() }
}

/// The files a transfer of these sources would copy. May take long on slow drives.
pub fn find_files(sources: &[String]) -> Result<Vec<FileItem>, String> {
    let mut validated_sources = Vec::new();
    for s in sources {
        let clean = clean_path_str(s);
        if clean.is_empty() {
            continue;
        }
        if let Some(stripped) = clean.strip_prefix('*') {
            if let Ok(list_path) = validate_filesystem_path(stripped) {
                if list_path.exists() {
                    validated_sources.push(format!("*{}", list_path.to_string_lossy()));
                }
            }
        } else if let Ok(src_path) = validate_filesystem_path(&clean) {
            if path_exists(&src_path) {
                validated_sources.push(src_path.to_string_lossy().to_string());
            }
        }
    }
    if validated_sources.is_empty() {
        return Ok(Vec::new());
    }
    FileScanner::scan(&validated_sources, &std::env::temp_dir()).map_err(|e| e.to_string())
}

/// Sends queued Sentry events before the process exits. `std::process::exit` skips the guard's
/// drop in `main`, which would otherwise discard anything captured just before closing.
fn flush_telemetry() {
    if let Some(client) = sentry::Hub::main().client() {
        let flushed = client.flush(Some(std::time::Duration::from_secs(2)));
        log_engine(&format!("flush_telemetry: Sentry queue flushed={}", flushed));
    }
}

#[cfg(windows)]
fn run_reg(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let output = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("reg.exe çalıştırılamadı: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let msg = if !err.is_empty() { err } else { out };
        Err(format!("Kayıt defteri hatası: {}", msg))
    }
}

#[cfg(windows)]
fn get_context_menu_exe_path() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("Yürütülebilir dosya yolu alınamadı: {}", e))
}

/// Whether Explorer's context menu has our entries.
#[cfg(windows)]
pub fn is_shell_context_menu_registered() -> bool {
    run_reg(&["query", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeCopy"]).is_ok()
}

/// Takes a few seconds. Returns what to tell the user.
#[cfg(windows)]
pub fn register_shell_context_menu(lang: &str) -> Result<String, String> {
    let exe = get_context_menu_exe_path()?;
    let exe_str = exe.to_string_lossy().to_string();
    let exe_icon = format!("\"{}\",0", exe_str);

    let t = |turkish, english| texts::either(lang, turkish, english);
    let copy_title = t("DeepNode Copy ile Kopyala", "Copy with DeepNode Copy");
    let move_title = t("DeepNode Copy ile Taşı", "Move with DeepNode Copy");
    let paste_title = t("DeepNode Copy ile Buraya Yapıştır", "Paste here with DeepNode Copy");
    let success_msg = t("Sağ tık menüsüne eklendi.", "Added to the context menu.");

    // 1. Files (*)
    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeCopy", "/ve", "/d", copy_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeCopy", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeCopy\\command", "/ve", "/d", &format!("\"{}\" --source \"%1\"", exe_str), "/f"])?;

    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeMove", "/ve", "/d", move_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeMove", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeMove\\command", "/ve", "/d", &format!("\"{}\" --mode move --source \"%1\"", exe_str), "/f"])?;

    // 2. Directories / Folders (Directory)
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeCopy", "/ve", "/d", copy_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeCopy", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeCopy\\command", "/ve", "/d", &format!("\"{}\" --source \"%1\"", exe_str), "/f"])?;

    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeMove", "/ve", "/d", move_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeMove", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeMove\\command", "/ve", "/d", &format!("\"{}\" --mode move --source \"%1\"", exe_str), "/f"])?;

    // 3. Drives (Drive)
    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeCopy", "/ve", "/d", copy_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeCopy", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeCopy\\command", "/ve", "/d", &format!("\"{}\" --source \"%1\"", exe_str), "/f"])?;

    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeMove", "/ve", "/d", move_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeMove", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeMove\\command", "/ve", "/d", &format!("\"{}\" --mode move --source \"%1\"", exe_str), "/f"])?;

    // 4. Folder Background (Directory\Background)
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\Background\\shell\\DeepNodeCopy", "/ve", "/d", paste_title, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\Background\\shell\\DeepNodeCopy", "/v", "Icon", "/d", &exe_icon, "/f"])?;
    run_reg(&["add", "HKCU\\Software\\Classes\\Directory\\Background\\shell\\DeepNodeCopy\\command", "/ve", "/d", &format!("\"{}\" --target \"%V\"", exe_str), "/f"])?;

    // 5. Default Copy & Move Interception Handlers (CopyHook & DragDrop)
    let clsid_dd = "{6E8F3C72-A2D9-4E61-8C9B-93E48F1A7C21}";
    let clsid_ch = "{8F3A2C71-9B4E-4D26-A5F0-6E1D2B7C9A83}";
    // Explorer runs the DragDropHandlers chain for every drop and paste onto these keys
    // (same set as TeraCopy); the handler makes its item the default to take over the transfer.
    for target in &["Directory", "Folder", "Drive", "lnkfile"] {
        let _ = run_reg(&["add", &format!("HKCU\\Software\\Classes\\{}\\shellex\\DragDropHandlers\\DeepNodeCopy", target), "/ve", "/d", clsid_dd, "/f"]);
    }
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\*\\shellex\\DragDropHandlers\\DeepNodeCopy", "/f"]);
    for target in &["Directory", "Folder"] {
        let _ = run_reg(&["add", &format!("HKCU\\Software\\Classes\\{}\\shellex\\CopyHookHandlers\\DeepNodeCopy", target), "/ve", "/d", clsid_ch, "/f"]);
    }

    // Older builds replaced Explorer's own folder DropHandler with ours, which bypasses the
    // DragDropHandlers chain. The DLL's DllRegisterServer (regsvr32 below) resets the
    // DropHandler value where it still points at our CLSID.
    for target in &["Directory", "Folder", "Directory\\Background", "Drive"] {
        let _ = run_reg(&["delete", &format!("HKCU\\Software\\Classes\\{}\\shellex\\DropHandler\\DeepNodeCopy", target), "/f"]);
    }

    // 6. InprocServer32 DLL Registration via regsvr32
    if let Some(exe_dir) = exe.parent() {
        let dll_candidates = [
            exe_dir.join("deepnode_shell.dll"),
            exe_dir.join("bin").join("deepnode_shell.dll"),
            exe_dir.parent().map(|p| p.join("bin").join("deepnode_shell.dll")).unwrap_or_default(),
        ];
        if let Some(dll_path) = dll_candidates.iter().find(|p| p.exists()) {
            let _ = std::process::Command::new("regsvr32")
                .args(["/s", &dll_path.to_string_lossy()])
                .creation_flags(0x08000000)
                .output();
        }
    }

    // 7. Windows 11 Modern Context Menu. The signed sparse MSIX works without developer mode;
    // loose manifest registration remains as a fallback for development layouts.
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    if let Some(exe_dir) = exe.parent() {
        let msix_candidates = [
            exe_dir.join("DeepNodeCopy.msix"),
            exe_dir.join("resources").join("DeepNodeCopy.msix"),
            exe_dir.join("resources").join("bin").join("DeepNodeCopy.msix"),
            exe_dir.join("bin").join("DeepNodeCopy.msix"),
            exe_dir.join("_up_").join("bin").join("DeepNodeCopy.msix"),
            exe_dir.parent().map(|p| p.join("bin").join("DeepNodeCopy.msix")).unwrap_or_default(),
        ];
        let mut registered = false;
        if let Some(msix) = msix_candidates.iter().find(|p| p.exists()) {
            let cer = msix.parent().unwrap_or(exe_dir).join("DeepNodePublic.cer");
            let cer = if cer.exists() { cer } else { exe_dir.join("DeepNodePublic.cer") };
            registered = register_signed_sparse_package(msix, exe_dir, &cer);
        }

        if !registered {
            let manifest_candidates = [
                exe_dir.join("AppxManifest.xml"),
                exe_dir.join("resources").join("AppxManifest.xml"),
                exe_dir.join("resources").join("bin").join("AppxManifest.xml"),
                exe_dir.join("bin").join("AppxManifest.xml"),
                exe_dir.join("_up_").join("bin").join("AppxManifest.xml"),
                exe_dir.parent().map(|p| p.join("bin").join("AppxManifest.xml")).unwrap_or_default(),
            ];
            if let Some(manifest) = manifest_candidates.iter().find(|p| p.exists()) {
                let (manifest, external_dir) = prepare_sparse_layout(manifest, exe_dir);
                import_trusted_shell_certificate(&external_dir.join("DeepNodePublic.cer"));
                let _ = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-Command",
                        &format!("Add-AppxPackage -Path '{}' -Register -ExternalLocation '{}' -ErrorAction SilentlyContinue", manifest.display(), external_dir.display()),
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
        }
    }

    Ok(success_msg.to_string())
}

/// Takes a few seconds. Returns what to tell the user.
#[cfg(windows)]
pub fn unregister_shell_context_menu(lang: &str) -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeCopy", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\*\\shell\\DeepNodeMove", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeCopy", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\Directory\\shell\\DeepNodeMove", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\Directory\\Background\\shell\\DeepNodeCopy", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeCopy", "/f"]);
    let _ = run_reg(&["delete", "HKCU\\Software\\Classes\\Drive\\shell\\DeepNodeMove", "/f"]);

    for target in &["*", "Directory", "Folder", "Drive", "lnkfile"] {
        let _ = run_reg(&["delete", &format!("HKCU\\Software\\Classes\\{}\\shellex\\DragDropHandlers\\DeepNodeCopy", target), "/f"]);
    }
    for target in &["Directory", "Folder"] {
        let _ = run_reg(&["delete", &format!("HKCU\\Software\\Classes\\{}\\shellex\\CopyHookHandlers\\DeepNodeCopy", target), "/f"]);
    }
    for target in &["Directory", "Folder", "Directory\\Background", "Drive"] {
        let _ = run_reg(&["delete", &format!("HKCU\\Software\\Classes\\{}\\shellex\\DropHandler\\DeepNodeCopy", target), "/f"]);
    }
    let _ = run_reg(&["delete", "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run", "/v", "DeepNode Copy", "/f"]);

    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-AppxPackage -Name '*DeepNode*' | Remove-AppxPackage -ErrorAction SilentlyContinue",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    texts::either(lang, "Sağ tık menüsünden kaldırıldı.", "Removed from the context menu.").to_string()
}

/// Runs a transfer that `jobs` has started. `jobs::ended` follows by itself unless this fails.
fn spawn_transfer_worker(
    app: AppHandle,
    state: AppState,
    transfer: Transfer,
    items: Vec<FileItem>,
    folders: FolderPlan,
    config: TransferConfig,
    on_finish: String,
    destination: Option<PathBuf>,
) -> Result<(), String> {
    if transfer.is_worker_running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Err("Aktif bir aktarım zaten devam ediyor".to_string());
    }

    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    let total_files = items.len();

    // Prepare transfer session record for history database
    let session_uuid = uuid::Uuid::new_v4().to_string();
    let source_summary = if !items.is_empty() {
        let first = items[0].src_path.file_name().and_then(|n| n.to_str()).unwrap_or("-");
        if items.len() > 1 {
            format!("{} (+{})", first, items.len() - 1)
        } else {
            first.to_string()
        }
    } else {
        folders
            .roots
            .first()
            .and_then(|r| r.src.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "-".to_string())
    };
    let dest_str = destination.as_ref().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
    let mode_str = format!("{:?}", config.mode).to_lowercase();

    let session_rec = deepnode_db::SessionRecord {
        id: None,
        session_uuid,
        start_time: chrono::Utc::now(),
        end_time: None,
        mode: mode_str,
        source_summary,
        destination: dest_str,
        total_files,
        completed_files: 0,
        skipped_files: 0,
        failed_files: 0,
        total_bytes,
        transferred_bytes: 0,
        average_speed_bps: 0.0,
        status: "in_progress".to_string(),
    };

    let db_for_worker = Arc::clone(&state.db);

    transfer.skip_flag.store(false, Ordering::SeqCst);
    transfer.skipped_ids.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let pause_flag = Arc::clone(&transfer.pause_flag);
    let cancel_flag = Arc::clone(&transfer.cancel_flag);
    let last_failed = Arc::clone(&transfer.last_failed_items);
    let conflict_sender = Arc::clone(&transfer.conflict_sender);
    let transfer_state_arc = Arc::clone(&transfer.state);

    let (event_tx, event_rx) = mpsc::unbounded_channel();

    let mut coordinator = TransferCoordinator::new(
        config,
        items.clone(),
        event_tx,
        pause_flag,
        Arc::clone(&cancel_flag),
    );
    coordinator.set_skip_controls(Arc::clone(&transfer.skip_flag), Some(Arc::clone(&transfer.skipped_ids)));
    if let Some(dest) = destination {
        coordinator.set_destination_dir(dest);
    }
    coordinator.set_conflict_hook(conflict_sender);
    coordinator.set_folder_plan(folders.clone());

    let on_finish_action = match on_finish.as_str() {
        "shutdown" => OnFinishAction::Shutdown,
        "sleep" => OnFinishAction::Sleep,
        "hibernate" => OnFinishAction::Hibernate,
        // "close_app" goes through `jobs::close_when_finished`, which applies staged updates.
        _ => OnFinishAction::DoNothing,
    };
    let close_when_done = on_finish == "close_app";
    let last_folders = Arc::clone(&transfer.last_folders);

    let app_coord = app.clone();
    let ts_worker = transfer_state_arc;
    let worker_running_flag = Arc::clone(&transfer.is_worker_running);
    let state_for_worker = state.clone();
    let transfer_id = transfer.id;
    let cancel_for_worker = Arc::clone(&cancel_flag);
    let thread_spawn_res = std::thread::Builder::new()
        .name("deepnode-transfer-worker".to_string())
        .spawn(move || {
            struct WorkerGuard(Arc<AtomicBool>);
            impl Drop for WorkerGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                    log_engine("Transfer worker thread terminated: is_worker_running reset to false");
                }
            }
            let _worker_guard = WorkerGuard(worker_running_flag);
            log_engine("Transfer worker thread spawned");
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(runtime) = rt {
                runtime.block_on(async move {
                    let session_id_opt = {
                        let db_guard = db_for_worker.lock().await;
                        if let Some(ref db) = *db_guard {
                            match db.insert_session(&session_rec) {
                                Ok(id) => Some(id),
                                Err(err) => {
                                    log_engine(&format!("CRITICAL: Failed to record transfer session in DB: {}", err));
                                    tracing::error!("Failed to record transfer session in DB: {}", err);
                                    None
                                }
                            }
                        } else {
                            log_engine("WARNING: History database is not available for this session");
                            None
                        }
                    };

                    *last_folders.lock().await = folders;
                    log_engine("worker thread calling coordinator.run()...");
                    let stats_result = coordinator.run().await;
                    let failed_items = coordinator.get_failed_items();
                    // The coordinator's own items and stats are authoritative. The shared UI state is
                    // filled by the event forwarder, which may still be behind and never carries
                    // hashes or error messages.
                    let final_items = coordinator.items().to_vec();
                    let final_stats = stats_result.as_ref().ok().cloned();
                    *last_failed.lock().await = coordinator.get_retryable_items();
                    log_engine(&format!(
                        "coordinator.run completed: stats_result={:?}",
                        stats_result.as_ref().map(|s| (s.completed_files, s.total_files, s.transferred_bytes))
                    ));

                    let is_canc = cancel_for_worker.load(Ordering::SeqCst);
                    if is_canc {
                        log_engine("Worker thread: cancel_flag is true, reporting canceled");
                        let mut cur = ts_worker.lock().await;
                        cur.status = "canceled".to_string();
                        cur.cancel_open_files();
                    } else {
                        match stats_result {
                            Ok(_stats) => {
                                let mut cur = ts_worker.lock().await;
                                if !cancel_for_worker.load(Ordering::SeqCst) && cur.status != "canceled" {
                                    cur.status = "completed".to_string();
                                } else {
                                    cur.status = "canceled".to_string();
                                }
                            }
                            Err(deepnode_core::error::TransferError::Canceled) => {
                                log_engine("coordinator returned Canceled");
                                let mut cur = ts_worker.lock().await;
                                cur.status = "canceled".to_string();
                            }
                            Err(e) => {
                                log_engine(&format!("coordinator returned error: {:?}", e));
                                sentry::capture_message(&format!("Transfer failed: {}", e), sentry::Level::Error);
                                tracing::error!("Transfer failed with error: {:?}", e);
                                let mut cur = ts_worker.lock().await;
                                cur.status = "failed".to_string();
                                cur.error = Some(e.to_string());
                            }
                        }
                    }

                    // 1. Write SQLite history records FIRST before executing OnFinish action (especially CloseApp/Shutdown)
                    if let Some(session_id) = session_id_opt {
                        let cur = ts_worker.lock().await;
                        let final_status = if is_canc || cur.status == "canceled" {
                            "canceled"
                        } else if !failed_items.is_empty() || cur.status == "failed" {
                            "failed"
                        } else {
                            "completed"
                        };

                        let file_records: Vec<deepnode_db::FileRecord> = final_items.iter().map(|f| deepnode_db::FileRecord {
                            id: None,
                            session_id,
                            src_path: f.src_path.to_string_lossy().to_string(),
                            dst_path: f.dst_path.to_string_lossy().to_string(),
                            size: f.size,
                            status: match f.status {
                                FileItemStatus::Completed => "completed".to_string(),
                                FileItemStatus::Failed => "failed".to_string(),
                                FileItemStatus::Skipped => "skipped".to_string(),
                                FileItemStatus::Canceled => "canceled".to_string(),
                                _ => "pending".to_string(),
                            },
                            src_hash: f.src_hash.clone(),
                            dst_hash: f.dst_hash.clone(),
                            error_message: f.error_message.clone(),
                            retry_count: f.retry_attempts,
                        }).collect();

                        let mut db_guard = db_for_worker.lock().await;
                        if let Some(ref mut db) = *db_guard {
                            if let Err(e) = db.insert_files_batch(session_id, &file_records) {
                                log_engine(&format!("CRITICAL: insert_files_batch failed: {}", e));
                                tracing::error!("insert_files_batch failed: {}", e);
                            }
                            let stats = final_stats.as_ref().unwrap_or(&cur.stats);
                            if let Err(e) = db.update_session_finish(
                                session_id,
                                final_status,
                                stats.completed_files,
                                stats.skipped_files,
                                stats.failed_files,
                                stats.transferred_bytes,
                                stats.average_speed_bps as f64,
                            ) {
                                log_engine(&format!("CRITICAL: update_session_finish failed: {}", e));
                                tracing::error!("update_session_finish failed: {}", e);
                            }
                        }
                    }

                    // 2. NOW execute completion sound and OnFinish action
                    let current_worker_status = {
                        let cur = ts_worker.lock().await;
                        cur.status.clone()
                    };

                    if current_worker_status == "completed" {
                        let has_errors = !failed_items.is_empty();
                        OnFinishExecutor::play_completion_sound(has_errors);
                        // The last of all decides, also when two end at the same moment.
                        if !state_for_worker.jobs().wrap_up(transfer_id) {
                            log_engine("On-finish action deferred: other jobs are running or waiting");
                        } else if close_when_done {
                            if !has_errors {
                                jobs::close_when_finished(&app_coord, &state_for_worker);
                            }
                        } else if signals::is_raised(signals::POPUP_WORK) {
                            log_engine("On-finish action skipped: a choice window or an Explorer copy is open");
                        } else {
                            // An update is not for a moment when Windows shuts down or goes to sleep.
                            if !matches!(on_finish_action, OnFinishAction::DoNothing) {
                                state_for_worker.jobs().put_off_update();
                            }
                            if let Err(err_msg) = OnFinishExecutor::execute(on_finish_action) {
                                log_engine(&format!("CRITICAL: OnFinishExecutor error: {}", err_msg));
                                tracing::error!("OnFinishExecutor error: {}", err_msg);
                            }
                        }
                    } else if current_worker_status == "failed" {
                        OnFinishExecutor::play_completion_sound(true);
                    }
                });
            } else {
                log_engine("Failed to create worker thread runtime!");
            }
        });

    if let Err(e) = thread_spawn_res {
        transfer.is_worker_running.store(false, Ordering::SeqCst);
        return Err(e.to_string());
    }
    tokio::spawn(follow_transfer(app, state, transfer, event_rx));
    Ok(())
}

/// The files are numbered in ascending order. Going through all of them for every event would take
/// longer than copying them once there are many.
fn file_of(files: &mut [FileItem], id: u64) -> Option<&mut FileItem> {
    match files.binary_search_by_key(&id, |file| file.id) {
        Ok(index) => files.get_mut(index),
        Err(_) => files.iter_mut().find(|file| file.id == id),
    }
}

/// Keeps the state the windows look at up to date until the transfer is over.
async fn follow_transfer(
    app: AppHandle,
    state: AppState,
    transfer: Transfer,
    mut events: mpsc::UnboundedReceiver<EngineEvent>,
) {
    fn replace(files: &mut [FileItem], item: &FileItem, status: FileItemStatus) {
        // The whole item: it carries the hashes and the error message.
        if let Some(file) = file_of(files, item.id) {
            *file = FileItem { status, ..item.clone() };
        }
    }

    while let Some(event) = events.recv().await {
        let mut cur = transfer.state.lock().await;
        match &event {
            EngineEvent::ConflictDetected(info) => {
                log_engine(&format!("Event loop: ConflictDetected for {}", info.filename));
                cur.active_conflict = Some(info.clone());
            }
            EngineEvent::ProgressUpdated(stats) => {
                curve::read(&transfer.curve).add(stats.overall_percentage.clamp(0.0, 100.0) / 100.0, stats.current_speed_bps as f32);
                cur.stats = stats.clone();
            }
            EngineEvent::FileStarted(item) => {
                cur.active_conflict = None;
                cur.phase = None;
                cur.stats.current_file_name = item.relative_path.to_string_lossy().to_string();
                cur.stats.current_file_size = item.size;
                if let Some(file) = file_of(&mut cur.files, item.id) {
                    file.status = FileItemStatus::Copying;
                }
            }
            EngineEvent::FileProgress { id, transferred, .. } => {
                cur.stats.current_file_transferred = *transferred;
                if let Some(file) = file_of(&mut cur.files, *id) {
                    file.bytes_transferred = *transferred;
                    file.status = FileItemStatus::Copying;
                }
            }
            EngineEvent::FileFinalizing { .. } => cur.phase = Some(FilePhase::Writing),
            EngineEvent::VerificationStarted(_) => cur.phase = Some(FilePhase::Verifying { percent: 0 }),
            EngineEvent::VerificationProgress { verified, total, .. } => {
                let percent = (verified * 100).checked_div(*total).unwrap_or(100);
                cur.phase = Some(FilePhase::Verifying { percent });
            }
            EngineEvent::FileCompleted(item) => {
                cur.active_conflict = None;
                cur.phase = None;
                let done = FileItem { bytes_transferred: item.size, ..item.clone() };
                replace(&mut cur.files, &done, FileItemStatus::Completed);
            }
            EngineEvent::FileSkipped { item, .. } => {
                cur.active_conflict = None;
                cur.phase = None;
                replace(&mut cur.files, item, FileItemStatus::Skipped);
            }
            EngineEvent::FileFailed { item, .. } => {
                cur.active_conflict = None;
                cur.phase = None;
                replace(&mut cur.files, item, FileItemStatus::Failed);
            }
            EngineEvent::TransferCompleted(stats) => {
                cur.active_conflict = None;
                cur.phase = None;
                if transfer.cancel_flag.load(Ordering::SeqCst) || cur.status == "canceled" {
                    cur.status = "canceled".to_string();
                    continue;
                }
                cur.status = "completed".to_string();
                cur.stats = stats.clone();
            }
            EngineEvent::TransferCanceled => {
                cur.active_conflict = None;
                cur.phase = None;
                cur.status = "canceled".to_string();
                cur.cancel_open_files();
            }
            EngineEvent::TransferFailed(_) => {
                cur.active_conflict = None;
                cur.phase = None;
                cur.status = "failed".to_string();
            }
            _ => {}
        }
    }

    // The channel closes when the coordinator is dropped, so every event of this transfer is out
    // by now. Once the worker has also released its flag the next job may start.
    while transfer.is_worker_running.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    jobs::ended(&app, &state, &transfer).await;
}

fn path_is_same_or_within(path: &Path, root: &Path) -> bool {
    // Windows paths differ in case and separator; unix paths are exact.
    #[cfg(windows)]
    let normalize = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    #[cfg(unix)]
    let normalize = |p: &Path| p.to_string_lossy().into_owned();
    let path_n = normalize(path);
    let root_n = normalize(root);
    let separator = if cfg!(windows) { '\\' } else { '/' };
    let root_n = root_n.trim_end_matches(separator);
    path_n == root_n || path_n.starts_with(&format!("{}{}", root_n, separator))
}

/// Tauri ships resources under `_up_\bin`, but a sparse package needs the manifest, assets,
/// COM DLL and executable in one external location. Copy the bundle next to the exe when
/// possible, otherwise report the manifest's own directory.
#[cfg(windows)]
fn prepare_sparse_layout(manifest: &Path, exe_dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let manifest_dir = manifest.parent().unwrap_or(exe_dir);
    if manifest_dir == exe_dir {
        return (manifest.to_path_buf(), exe_dir.to_path_buf());
    }

    let dest_manifest = exe_dir.join("AppxManifest.xml");
    if std::fs::copy(manifest, &dest_manifest).is_err() {
        return (manifest.to_path_buf(), manifest_dir.to_path_buf());
    }

    let src_assets = manifest_dir.join("Assets");
    if let Ok(entries) = std::fs::read_dir(&src_assets) {
        let dst_assets = exe_dir.join("Assets");
        let _ = std::fs::create_dir_all(&dst_assets);
        for entry in entries.flatten() {
            if entry.path().is_file() {
                let _ = std::fs::copy(entry.path(), dst_assets.join(entry.file_name()));
            }
        }
    }

    let src_cer = manifest_dir.join("DeepNodePublic.cer");
    if src_cer.exists() {
        let _ = std::fs::copy(&src_cer, exe_dir.join("DeepNodePublic.cer"));
    }

    let src_dll = manifest_dir.join("deepnode_shell.dll");
    let dst_dll = exe_dir.join("deepnode_shell.dll");
    if src_dll.exists() && !dst_dll.exists() {
        let _ = std::fs::copy(&src_dll, &dst_dll);
    }

    (dest_manifest, exe_dir.to_path_buf())
}

#[cfg(windows)]
fn import_trusted_shell_certificate(cer_path: &Path) {
    if !cer_path.exists() {
        return;
    }
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "Import-Certificate -FilePath '{}' -CertStoreLocation 'Cert:\\CurrentUser\\TrustedPeople' -ErrorAction SilentlyContinue",
                cer_path.display()
            ),
        ])
        .creation_flags(0x08000000)
        .output();
}

/// Registers the signed sparse MSIX so the Windows 11 top-level context menu works without
/// developer mode. Migrates away from packages signed by an older publisher if needed.
#[cfg(windows)]
fn register_signed_sparse_package(msix: &Path, external_dir: &Path, cer_path: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    import_trusted_shell_certificate(cer_path);

    let script = format!(
        "$pkg = Get-AppxPackage -Name DeepNodeCopy -ErrorAction SilentlyContinue; \
         if ($pkg -and $pkg.Publisher -and $pkg.Publisher -ne 'CN=DeepNode Studios') {{ Remove-AppxPackage -Package $pkg.PackageFullName -ErrorAction SilentlyContinue }}; \
         Add-AppxPackage -Path '{}' -ExternalLocation '{}' -ErrorAction SilentlyContinue; \
         $pkg = Get-AppxPackage -Name DeepNodeCopy -ErrorAction SilentlyContinue; \
         if (-not $pkg) {{ Get-AppxPackage -Name DeepNodeCopy -ErrorAction SilentlyContinue | Remove-AppxPackage -ErrorAction SilentlyContinue; Add-AppxPackage -Path '{}' -ExternalLocation '{}' -ErrorAction SilentlyContinue; $pkg = Get-AppxPackage -Name DeepNodeCopy -ErrorAction SilentlyContinue }}; \
         if ($pkg) {{ exit 0 }} else {{ exit 1 }}",
        msix.display(),
        external_dir.display(),
        msix.display(),
        external_dir.display()
    );

    std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .creation_flags(0x08000000)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[derive(Clone, Debug)]
pub struct TransferRequest {
    pub sources: Vec<String>,
    pub destination: String,
    pub mode: String,
    pub settings: settings::TransferSettings,
    pub exclude_paths: Vec<PathBuf>,
}

/// Scans the sources and starts copying. When this fails, the caller has to report that and call
/// `jobs::ended`.
pub async fn begin_transfer(
    app: &AppHandle,
    state: &AppState,
    transfer: &Transfer,
    request: TransferRequest,
) -> Result<(), String> {
    let TransferRequest { sources, destination, mode, settings, exclude_paths } = request;

    let dest_buf = match validate_filesystem_path(&clean_path_str(&destination)) {
        Ok(buf) if buf.is_file() => match buf.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return Err("Hedef yol bir dosya olamaz, geçerli bir klasör olmalıdır".to_string()),
        },
        Ok(buf) => buf,
        Err(e) => return Err(format!("Geçersiz hedef klasör yolu: {}", e)),
    };

    if sources.is_empty() {
        return Err("Kaynak dosya veya klasör belirtilmedi".to_string());
    }

    let mut validated_sources = Vec::new();
    for s in &sources {
        let clean = clean_path_str(s);
        if clean.is_empty() {
            continue;
        }
        if let Some(stripped) = clean.strip_prefix('*') {
            let list_path =
                validate_filesystem_path(stripped).map_err(|e| format!("Geçersiz liste dosyası yolu: {}", e))?;
            if list_path.exists() {
                validated_sources.push(format!("*{}", list_path.to_string_lossy()));
            }
        } else {
            let src_path = validate_filesystem_path(&clean).map_err(|e| format!("Geçersiz kaynak yolu: {}", e))?;
            if path_exists(&src_path) {
                validated_sources.push(src_path.to_string_lossy().to_string());
            }
        }
    }

    if validated_sources.is_empty() {
        return Err("Geçerli hiçbir kaynak dosya veya klasör bulunamadı".to_string());
    }

    let scan_sources = validated_sources.clone();
    let scan_dest = dest_buf.clone();
    let scan_res = tokio::task::spawn_blocking(move || {
        FileScanner::scan_with_folders(&scan_sources, &scan_dest)
    })
    .await
    .map_err(|e| e.to_string())?;

    let (mut items, mut folders) = scan_res.map_err(|e| e.to_string())?;
    if items.is_empty() && !folders.creates_folders() {
        return Err("Geçerli hiçbir kaynak dosya veya klasör bulunamadı".to_string());
    }

    let exclusions: Vec<PathBuf> = exclude_paths
        .iter()
        .filter_map(|p| validate_filesystem_path(&clean_path_str(&p.to_string_lossy())).ok())
        .collect();
    if !exclusions.is_empty() {
        items.retain(|item| {
            !exclusions
                .iter()
                .any(|excluded| path_is_same_or_within(&item.src_path, excluded))
        });
        folders.empty.retain(|pair| {
            !exclusions
                .iter()
                .any(|excluded| path_is_same_or_within(&pair.src, excluded))
        });
        if items.is_empty() {
            return Err("Kuyruktaki tüm dosyalar listeden çıkarıldı".to_string());
        }
    }

    let t_mode = match mode.as_str() {
        "move" => TransferMode::Move,
        _ => TransferMode::Copy,
    };

    let v_mode = match settings.verify_mode.as_str() {
        "never" => VerifyMode::Never,
        "ondifference" | "difference" => VerifyMode::OnDifferenceOnly,
        _ => VerifyMode::Always,
    };

    let h_algo = match settings.hash_algorithm.as_str() {
        "xxhash128" => HashAlgorithm::XxHash3_128,
        "blake3" => HashAlgorithm::Blake3,
        "md5" => HashAlgorithm::Md5,
        "sha1" => HashAlgorithm::Sha1,
        "sha256" => HashAlgorithm::Sha256,
        _ => HashAlgorithm::XxHash3_64,
    };

    let c_policy = match settings.conflict_policy.to_lowercase().as_str() {
        "overwrite" | "overwriteall" => ConflictPolicy::OverwriteAll,
        "skip" | "skipall" => ConflictPolicy::SkipAll,
        "older" | "overwriteolder" => ConflictPolicy::OverwriteOlder,
        "rename" | "autorename" | "auto_rename" => ConflictPolicy::AutoRename,
        _ => ConflictPolicy::AskUser,
    };

    let config = TransferConfig {
        mode: t_mode,
        buffer_size: 2 * 1024 * 1024,
        direct_io: settings.direct_io,
        conflict_policy: c_policy,
        verify_mode: v_mode,
        hash_algorithm: h_algo,
        preserve_timestamps: true,
        preserve_attributes: true,
        preserve_ads: true,
        preserve_acl: false,
        use_vss_for_locked: true,
        retry_count: 3,
        retry_timeout_secs: 30,
        export_checksum_file: false,
        write_checksum_to_ads: false,
    };

    if transfer.cancel_flag.load(Ordering::SeqCst) {
        return Err("Aktarım iptal edildi".to_string()); // during the scan
    }

    *transfer.last_config.lock().await = Some(config.clone());
    show_as_running(transfer, &items, &dest_buf).await;
    let (app, state) = (app.clone(), state.clone());
    spawn_transfer_worker(app, state, transfer.clone(), items, folders, config, settings.on_finish, Some(dest_buf))
}

async fn show_as_running(transfer: &Transfer, items: &[FileItem], destination: &Path) {
    let mut cur = transfer.state.lock().await;
    let paused = transfer.pause_flag.load(Ordering::SeqCst); // already during the scan
    cur.status = if paused { "paused" } else { "transferring" }.to_string();
    cur.files = items.to_vec();
    cur.destination = Some(destination.to_string_lossy().to_string());
    cur.active_conflict = None;
    cur.phase = None;
    cur.stats = TransferStats {
        total_files: items.len(),
        total_bytes: items.iter().map(|i| i.size).sum(),
        ..TransferStats::default()
    };
    if let Some(first) = items.first() {
        cur.stats.current_file_name = first.relative_path.to_string_lossy().to_string();
        cur.stats.current_file_size = first.size;
    }
}

/// Runs the files again that failed last time.
pub async fn begin_retry(app: &AppHandle, state: &AppState, transfer: &Transfer) -> Result<(), String> {
    let mut retry_items = transfer.last_failed_items.lock().await.clone();

    // Reset status of all retry items to Pending and clear transient failure errors
    for item in retry_items.iter_mut() {
        item.status = FileItemStatus::Pending;
        item.bytes_transferred = 0;
        item.error_message = None;
    }

    let destination = {
        let mut now = transfer.state.lock().await;
        now.number += 1;
        now.destination.clone().map(PathBuf::from)
    };
    let config = transfer.last_config.lock().await.clone().unwrap_or_default();
    let folders = transfer.last_folders.lock().await.clone();
    let destination = destination
        .or_else(|| retry_items.first().and_then(|i| i.dst_path.parent().map(|p| p.to_path_buf())))
        .unwrap_or_default();

    show_as_running(transfer, &retry_items, &destination).await;
    let on_finish = "do_nothing".to_string();
    let (app, state) = (app.clone(), state.clone());
    spawn_transfer_worker(app, state, transfer.clone(), retry_items, folders, config, on_finish, Some(destination))
}

pub async fn answer_conflict(transfer: &Transfer, action: String, apply_to_all: bool) {
    log_engine(&format!("answer_conflict: action={}, apply_to_all={}", action, apply_to_all));
    transfer.state.lock().await.active_conflict = None;
    if let Some(tx) = transfer.conflict_sender.lock().await.take() {
        let _ = tx.send(ConflictResolutionChoice { action, apply_to_all });
    }
}

/// Opens a web or mail address in the program the system has for it.
pub fn open_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let lower = trimmed.to_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") && !lower.starts_with("mailto:") {
        return Err("Geçersiz URL şeması: yalnızca http, https veya mailto desteklenir".to_string());
    }

    // Reject control characters, quotes, and command-injection meta-characters
    if trimmed.chars().any(|c| c.is_control() || c == '"' || c == '\'' || c == '`' || c == '<' || c == '>' || c == '^' || c == '&' || c == '|') {
        return Err("Güvenlik ihlali: URL geçersiz veya tehlikeli karakterler içeriyor".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = OsStr::new(trimmed).encode_wide().chain(std::iter::once(0)).collect();
        unsafe {
            let res = windows::Win32::UI::Shell::ShellExecuteW(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                windows::core::w!("open"),
                windows::core::PCWSTR(wide.as_ptr()),
                windows::core::PCWSTR::null(),
                windows::core::PCWSTR::null(),
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            );
            if res.0 as usize <= 32 {
                return Err(format!("URL açılamadı: ShellExecuteW {}", res.0 as usize));
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        folder_opener().arg(trimmed).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// How far the download of an update is that the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Download {
    Idle,
    /// Percent.
    Running(u32),
    Ready,
    Failed(String),
}
static DOWNLOAD: std::sync::Mutex<Download> = std::sync::Mutex::new(Download::Idle);

pub fn download_state() -> Download {
    DOWNLOAD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_download_state(download: Download) {
    *DOWNLOAD.lock().unwrap_or_else(|e| e.into_inner()) = download;
}

pub fn is_portable_app() -> bool {
    #[cfg(windows)]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                if parent.join("uninstall.exe").exists()
                    || parent.join("Uninstall DeepNode Copy.exe").exists()
                {
                    return false;
                }
            }
            let s = exe.to_string_lossy().to_lowercase();
            !(s.contains("program files")
                || s.contains("appdata\\local\\programs")
                || s.contains("appdata\\local\\deepnode copy"))
        } else {
            true
        }
    }
    // There is no installer layout to tell apart here.
    #[cfg(unix)]
    {
        false
    }
}

#[cfg(windows)]
static UPDATE_INSTALLER_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
#[cfg(windows)]
static IS_DOWNLOADING_UPDATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn validate_update_url(url_str: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url_str).map_err(|e| format!("Geçersiz URL: {}", e))?;
    if parsed.scheme() != "https" {
        return Err("Güncelleme kaynağı yalnızca güvenli HTTPS protokolü kullanabilir".to_string());
    }

    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let path = parsed.path();

    let is_valid = match host.as_str() {
        "github.com" => path.starts_with("/deepnodestudios/deepnode-copy/releases/download/"),
        "objects.githubusercontent.com" | "github-releases.githubusercontent.com" => true,
        "deepnodestudios.com" | "www.deepnodestudios.com" => true,
        _ => false,
    };

    if !is_valid {
        return Err(format!("Güvenilmeyen güncelleme kaynağı/alan adı: {}", host));
    }

    Ok(parsed)
}

#[cfg(windows)]
fn verify_installer_authenticode(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let path_str = path.to_string_lossy().to_string();
    // Pin the release signing certificate by thumbprint. A subject substring alone would
    // accept any attacker-generated self-signed certificate that merely says "DeepNode".
    // NotTrusted/UnknownError are allowed because end-user machines do not install our
    // self-signed root; the exact certificate identity plus the Authenticode hash check
    // (HashMismatch/NotSigned are rejected) is what proves the installer came from us.
    let ps_cmd = format!(
        "$sig = Get-AuthenticodeSignature -FilePath '{}'; \
         $pinned = '548A57C15C1AAAACAC7EDE40AE73042D42295EC9'; \
         if ($sig.SignerCertificate -ne $null -and $sig.SignerCertificate.Thumbprint -eq $pinned -and $sig.Status -ne 'HashMismatch' -and $sig.Status -ne 'NotSigned') {{ \
             exit 0 \
         }} else {{ \
             exit 1 \
         }}",
        path_str.replace('\'', "''")
    );

    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("İmza doğrulama süreci çalıştırılamadı: {}", e))?;

    if !output.status.success() {
        log_engine(&format!("CRITICAL: Installer authenticode validation failed for {:?}", path));
        return Err("Güncelleme kurulmadı, dijital imzası eksik ya da bozuk".to_string());
    }

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct LatestReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: Option<String>,
    pub html_url: String,
    pub assets: Vec<ReleaseAssetInfo>,
}

pub async fn check_latest_release() -> Result<LatestReleaseInfo, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("DeepNodeCopy/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("GitHub'a bağlanılamadı: {}", e))?;

    let url = "https://api.github.com/repos/deepnodestudios/deepnode-copy/releases/latest";
    let res = client
        .get(url)
        .header("Accept", "application/vnd.github.v3+json")
        .send()
        .await
        .map_err(|e| format!("GitHub'a bağlanılamadı: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("GitHub yanıt vermedi: HTTP {}", res.status()));
    }

    let val: serde_json::Value = res.json().await.map_err(|e| format!("GitHub yanıt vermedi: {}", e))?;

    let tag_name = val["tag_name"].as_str().unwrap_or("").to_string();
    let name = val["name"].as_str().unwrap_or(&tag_name).to_string();
    let body = val["body"].as_str().map(|s| s.to_string());
    let html_url = val["html_url"].as_str().unwrap_or("").to_string();

    let mut assets = Vec::new();
    if let Some(arr) = val["assets"].as_array() {
        for a in arr {
            let aname = a["name"].as_str().unwrap_or("").to_string();
            let durl = a["browser_download_url"].as_str().unwrap_or("").to_string();
            let size = a["size"].as_u64().unwrap_or(0);
            if !aname.is_empty() && !durl.is_empty() {
                assets.push(ReleaseAssetInfo {
                    name: aname,
                    browser_download_url: durl,
                    size,
                });
            }
        }
    }

    Ok(LatestReleaseInfo {
        tag_name,
        name,
        body,
        html_url,
        assets,
    })
}

pub fn compare_semver(v1: &str, v2: &str) -> i32 {
    let parse = |v: &str| -> Vec<u32> {
        let clean = v.trim_start_matches('v').trim_start_matches('V');
        let base = clean.split('-').next().unwrap_or(clean);
        base.split('.')
            .map(|p| p.parse::<u32>().unwrap_or(0))
            .collect()
    };
    let p1 = parse(v1);
    let p2 = parse(v2);
    for i in 0..3 {
        let n1 = p1.get(i).copied().unwrap_or(0);
        let n2 = p2.get(i).copied().unwrap_or(0);
        if n1 > n2 {
            return 1;
        }
        if n1 < n2 {
            return -1;
        }
    }
    0
}

/// Version of an update that was downloaded in the background and waits to be applied.
pub fn staged_update() -> Option<String> {
    #[cfg(windows)]
    if std::env::var_os("APPDATA").is_none() {
        return None;
    }
    let update_dir = data_folder().join("updates");
    let json_path = update_dir.join("pending_update.json");
    if !json_path.exists() {
        return None;
    }
    let s = std::fs::read_to_string(&json_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&s).ok()?;
    let target_ver = val.get("version").and_then(|v| v.as_str())?;
    if compare_semver(target_ver, env!("CARGO_PKG_VERSION")) > 0 {
        let target_name = val.get("file_name").and_then(|v| v.as_str()).unwrap_or("pending_setup.exe");
        if update_dir.join(target_name).exists() {
            return Some(target_ver.to_string());
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn apply_silent_update_on_exit() {
    let app_dir = match std::env::var("APPDATA") {
        Ok(a) => PathBuf::from(a).join("DeepNodeCopy"),
        Err(_) => return,
    };
    let update_dir = app_dir.join("updates");
    let json_path = update_dir.join("pending_update.json");

    if !json_path.exists() {
        return;
    }

    // The installer closes every DeepNode Copy process, also one that waits for an answer or
    // lets Explorer copy. The update stays staged until the next time.
    if signals::is_raised(signals::POPUP_WORK) {
        log_engine("staged update postponed: a choice window or an Explorer copy is open");
        return;
    }

    let meta_str = match std::fs::read_to_string(&json_path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let meta: serde_json::Value = match serde_json::from_str(&meta_str) {
        Ok(v) => v,
        Err(_) => return,
    };

    let target_version = meta.get("version").and_then(|v| v.as_str()).unwrap_or("");
    let is_setup = meta.get("is_setup").and_then(|v| v.as_bool()).unwrap_or(true);
    let target_file_name = meta.get("file_name").and_then(|v| v.as_str()).unwrap_or("pending_setup.exe");
    let update_file = update_dir.join(target_file_name);

    if !update_file.exists() {
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    let cur_ver = env!("CARGO_PKG_VERSION");
    if compare_semver(cur_ver, target_version) >= 0 {
        let _ = std::fs::remove_file(&update_file);
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    if verify_installer_authenticode(&update_file).is_err() {
        log_engine("apply_silent_update_on_exit: authenticode verification failed, discarding");
        let _ = std::fs::remove_file(&update_file);
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    let reopen = REOPEN_AFTER_UPDATE.load(Ordering::SeqCst);
    log_engine(&format!(
        "apply_silent_update_on_exit: applying silent update to v{} in background without displaying any window",
        target_version
    ));

    if is_setup {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let is_msi = target_file_name.to_lowercase().ends_with(".msi");
        if is_msi {
            let _ = std::process::Command::new("msiexec.exe")
                .args(["/i", &update_file.to_string_lossy(), "/qn", "/norestart"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        } else {
            let mut installer = std::process::Command::new(&update_file);
            installer.arg("/S").creation_flags(CREATE_NO_WINDOW);
            if reopen {
                installer.arg("/R");
            }
            let _ = installer.spawn();
        }
    } else {
        if let Ok(cur_exe) = std::env::current_exe() {
            let old_exe = cur_exe.with_extension("exe.old");
            let _ = std::fs::remove_file(&old_exe);
            if std::fs::rename(&cur_exe, &old_exe).is_ok() {
                if std::fs::copy(&update_file, &cur_exe).is_ok() {
                    let _ = std::fs::remove_file(&update_file);
                    let _ = std::fs::remove_file(&json_path);
                    log_engine("apply_silent_update_on_exit: portable in-place swap complete");
                    if reopen {
                        let _ = std::process::Command::new(&cur_exe).spawn();
                    }
                } else {
                    let _ = std::fs::rename(&old_exe, &cur_exe);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_pending_update_at_startup() {
    let app_dir = match std::env::var("APPDATA") {
        Ok(a) => PathBuf::from(a).join("DeepNodeCopy"),
        Err(_) => return,
    };
    let update_dir = app_dir.join("updates");
    let json_path = update_dir.join("pending_update.json");

    if !json_path.exists() {
        return;
    }

    // The installer closes every DeepNode Copy process, also one that waits for an answer or
    // lets Explorer copy. The update stays staged until the next time.
    if signals::is_raised(signals::POPUP_WORK) {
        log_engine("staged update postponed: a choice window or an Explorer copy is open");
        return;
    }

    let meta_str = match std::fs::read_to_string(&json_path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let meta: serde_json::Value = match serde_json::from_str(&meta_str) {
        Ok(v) => v,
        Err(_) => return,
    };

    let target_version = meta.get("version").and_then(|v| v.as_str()).unwrap_or("");
    let is_setup = meta.get("is_setup").and_then(|v| v.as_bool()).unwrap_or(true);
    let target_file_name = meta.get("file_name").and_then(|v| v.as_str()).unwrap_or("pending_setup.exe");
    let update_file = update_dir.join(target_file_name);

    if !update_file.exists() {
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    let cur_ver = env!("CARGO_PKG_VERSION");
    if compare_semver(cur_ver, target_version) >= 0 {
        let _ = std::fs::remove_file(&update_file);
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    if verify_installer_authenticode(&update_file).is_err() {
        let _ = std::fs::remove_file(&update_file);
        let _ = std::fs::remove_file(&json_path);
        return;
    }

    // The installer also closes this process, so arguments (a paste or drop) would be lost with
    // it. Do the user's work first; the update is applied when the app exits.
    if std::env::args_os().len() > 1 {
        log_engine("apply_pending_update_at_startup: started with a request, update postponed until exit");
        return;
    }

    // The installer force-closes every running instance. When one exists we are only here to hand
    // it our arguments, and it may be in the middle of a transfer.
    let another_instance = unsafe {
        use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
        match OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            windows::core::w!("Local\\DeepNodeCopy_SingleInstance_Mutex"),
        ) {
            Ok(handle) => {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                true
            }
            Err(_) => false,
        }
    };
    if another_instance {
        log_engine("apply_pending_update_at_startup: another instance is running, update postponed");
        return;
    }

    log_engine(&format!(
        "apply_pending_update_at_startup: applying update to v{} (current is v{}) before continuing launch",
        target_version, cur_ver
    ));

    let raw_args: Vec<String> = std::env::args().collect();
    let cur_exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };

    if is_setup {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        let old_exe = cur_exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&old_exe);
        let _ = std::fs::rename(&cur_exe, &old_exe);

        let status = std::process::Command::new(&update_file)
            .arg("/S")
            .creation_flags(CREATE_NO_WINDOW)
            .status();

        if let Ok(st) = status {
            if st.success() {
                let _ = std::fs::remove_file(&update_file);
                let _ = std::fs::remove_file(&json_path);

                if cur_exe.exists() {
                    let mut cmd = std::process::Command::new(&cur_exe);
                    if raw_args.len() > 1 {
                        cmd.args(&raw_args[1..]);
                    }
                    let _ = cmd.spawn();
                    std::process::exit(0);
                }
            }
        }

        if !cur_exe.exists() && old_exe.exists() {
            let _ = std::fs::rename(&old_exe, &cur_exe);
        }
    } else {
        let old_exe = cur_exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&old_exe);
        if std::fs::rename(&cur_exe, &old_exe).is_ok() {
            if std::fs::copy(&update_file, &cur_exe).is_ok() {
                let _ = std::fs::remove_file(&update_file);
                let _ = std::fs::remove_file(&json_path);

                let mut cmd = std::process::Command::new(&cur_exe);
                if raw_args.len() > 1 {
                    cmd.args(&raw_args[1..]);
                }
                let _ = cmd.spawn();
                std::process::exit(0);
            } else {
                let _ = std::fs::rename(&old_exe, &cur_exe);
            }
        }
    }
}

#[cfg(windows)]
async fn run_silent_update_check_cycle(state: &AppState) {
    let mut wait_count = 0;
    while state.is_busy() && wait_count < 60 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        wait_count += 1;
    }
    if state.is_busy() {
        log_engine("Silent update check postponed: transfer is actively running");
        return;
    }

    let app_dir = match std::env::var("APPDATA") {
        Ok(a) => PathBuf::from(a).join("DeepNodeCopy"),
        Err(_) => return,
    };
    let update_dir = app_dir.join("updates");
    let json_path = update_dir.join("pending_update.json");

    if json_path.exists() {
        if let Ok(meta_str) = std::fs::read_to_string(&json_path) {
            if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
                let staged_ver = meta.get("version").and_then(|v| v.as_str()).unwrap_or("");
                let cur_ver = env!("CARGO_PKG_VERSION");
                if compare_semver(staged_ver, cur_ver) > 0 {
                    let target_name = meta.get("file_name").and_then(|v| v.as_str()).unwrap_or("pending_setup.exe");
                    let staged_file = update_dir.join(target_name);
                    if staged_file.exists() && verify_installer_authenticode(&staged_file).is_ok() {
                        log_engine(&format!(
                            "Silent update already staged for v{} (ready to apply on exit or next run)",
                            staged_ver
                        ));
                        return;
                    }
                }
            }
        }
    }

    log_engine("Silent update background check querying GitHub releases...");
    let release = match check_latest_release().await {
        Ok(r) => r,
        Err(e) => {
            log_engine(&format!("Silent update check failed to fetch latest release: {}", e));
            return;
        }
    };

    let latest_tag = release.tag_name;
    let cur_ver = env!("CARGO_PKG_VERSION");
    if compare_semver(&latest_tag, cur_ver) <= 0 {
        log_engine(&format!(
            "Silent update check: application is up-to-date (current: v{}, latest: {})",
            cur_ver, latest_tag
        ));
        return;
    }

    log_engine(&format!(
        "Silent update found newer version: {} (current: v{}). Choosing download asset...",
        latest_tag, cur_ver
    ));

    let is_portable = is_portable_app();
    let is_setup = !is_portable;

    let chosen_asset = if is_setup {
        release.assets.iter().find(|a| {
            let n = a.name.to_lowercase();
            n == "deepnodecopy_setup.exe" || (n.contains("setup") && n.ends_with(".exe"))
        }).cloned()
    } else {
        release.assets.iter().find(|a| {
            let n = a.name.to_lowercase();
            n == "deepnodecopy.exe" || (n.ends_with(".exe") && !n.contains("setup"))
        }).cloned()
    };

    let asset = match chosen_asset {
        Some(a) => a,
        None => {
            log_engine("Silent update asset not found for current environment");
            return;
        }
    };

    let file_name = if is_setup {
        "pending_setup.exe"
    } else {
        "pending_update.exe"
    };

    let _ = std::fs::create_dir_all(&update_dir);
    let part_path = update_dir.join(format!("{}.part", file_name));
    let target_path = update_dir.join(file_name);

    log_engine(&format!(
        "Silently downloading {} ({:.2} MB) in background...",
        asset.name, asset.size as f64 / 1_048_576.0
    ));

    let client = match reqwest::Client::builder()
        .user_agent(format!("DeepNodeCopy/{}", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log_engine(&format!("Silent update HTTP client build failed: {}", e));
            return;
        }
    };

    let res = match client.get(&asset.browser_download_url).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            log_engine(&format!("Silent update download failed: HTTP {}", r.status()));
            return;
        }
        Err(e) => {
            log_engine(&format!("Silent update network error: {}", e));
            return;
        }
    };

    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let mut file = match tokio::fs::File::create(&part_path).await {
        Ok(f) => f,
        Err(e) => {
            log_engine(&format!("Silent update could not create part file: {}", e));
            return;
        }
    };

    let mut stream = res.bytes_stream();
    let mut download_ok = true;

    while let Some(chunk_res) = stream.next().await {
        match chunk_res {
            Ok(chunk) => {
                if let Err(e) = file.write_all(&chunk).await {
                    log_engine(&format!("Silent update write failed: {}", e));
                    download_ok = false;
                    break;
                }
            }
            Err(e) => {
                log_engine(&format!("Silent update stream failed: {}", e));
                download_ok = false;
                break;
            }
        }
    }

    let _ = file.flush().await;
    drop(file);

    if !download_ok {
        let _ = tokio::fs::remove_file(&part_path).await;
        return;
    }

    if let Err(err) = verify_installer_authenticode(&part_path) {
        log_engine(&format!("Silent update signature verification failed: {}", err));
        let _ = std::fs::remove_file(&part_path);
        return;
    }

    if let Err(e) = std::fs::rename(&part_path, &target_path) {
        log_engine(&format!("Silent update rename failed: {}", e));
        let _ = std::fs::remove_file(&part_path);
        return;
    }

    let clean_ver = latest_tag.trim_start_matches('v').trim_start_matches('V').to_string();
    let meta = serde_json::json!({
        "version": clean_ver,
        "target_tag": latest_tag,
        "is_setup": is_setup,
        "file_name": file_name,
        "downloaded_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "ready": true
    });

    if let Ok(meta_str) = serde_json::to_string_pretty(&meta) {
        let _ = std::fs::write(&json_path, meta_str);
    }

    log_engine(&format!(
        "Silent update v{} successfully staged! Will be applied silently when application closes or on next run.",
        clean_ver
    ));

}

#[cfg(windows)]
async fn run_silent_update_background_service(state: AppState) {
    // Initial wait before first background check
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;

    loop {
        run_silent_update_check_cycle(&state).await;

        // Periodic check every 4 hours matching reference updater lifecycle
        tokio::time::sleep(std::time::Duration::from_secs(4 * 3600)).await;
    }
}

/// Downloads an update; `download_state` tells how it goes.
#[cfg(windows)]
pub async fn start_update_download(url: String) -> Result<(), String> {
    let parsed_url = validate_update_url(&url)?;

    if IS_DOWNLOADING_UPDATE.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Err("Zaten devam eden bir güncelleme indirme işlemi var".to_string());
    }

    let temp_dir = std::env::temp_dir().join("DeepNodeUpdate");
    let _ = std::fs::create_dir_all(&temp_dir);
    let is_setup = parsed_url.path().to_lowercase().contains("setup");
    let file_name = if is_setup {
        "DeepNodeCopy_Setup.exe"
    } else {
        "DeepNodeCopy_Update.exe"
    };
    let target_file = temp_dir.join(file_name);
    let download_id = uuid::Uuid::new_v4();
    let part_file = temp_dir.join(format!("{}.{}.part", file_name, download_id));

    let client = reqwest::Client::builder()
        .user_agent(format!("DeepNodeCopy/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| {
            IS_DOWNLOADING_UPDATE.store(false, Ordering::SeqCst);
            e.to_string()
        })?;

    crate::platform::spawn(async move {
        struct DownloadGuard;
        impl Drop for DownloadGuard {
            fn drop(&mut self) {
                IS_DOWNLOADING_UPDATE.store(false, Ordering::SeqCst);
            }
        }
        let _guard = DownloadGuard;

        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;

        let res = client.get(&url).send().await;
        let response = match res {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                set_download_state(Download::Failed(format!("HTTP {}", r.status())));
                return;
            }
            Err(e) => {
                set_download_state(Download::Failed(e.to_string()));
                return;
            }
        };

        let total_size = response.content_length().unwrap_or(0);
        let mut file = match tokio::fs::File::create(&part_file).await {
            Ok(f) => f,
            Err(e) => {
                set_download_state(Download::Failed(e.to_string()));
                return;
            }
        };

        let mut downloaded: u64 = 0;
        let mut stream = response.bytes_stream();
        let mut last_emit = std::time::Instant::now();

        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    if let Err(e) = file.write_all(&chunk).await {
                        set_download_state(Download::Failed(e.to_string()));
                        let _ = tokio::fs::remove_file(&part_file).await;
                        return;
                    }
                    downloaded += chunk.len() as u64;
                    let pct = if total_size > 0 {
                        ((downloaded as f64 / total_size as f64) * 100.0) as u32
                    } else {
                        50
                    };

                    if last_emit.elapsed() >= std::time::Duration::from_millis(300) || pct == 100 {
                        set_download_state(Download::Running(pct));
                        last_emit = std::time::Instant::now();
                    }
                }
                Err(e) => {
                    set_download_state(Download::Failed(e.to_string()));
                    let _ = tokio::fs::remove_file(&part_file).await;
                    return;
                }
            }
        }

        let _ = file.flush().await;
        drop(file);

        if let Err(e) = std::fs::rename(&part_file, &target_file) {
            set_download_state(Download::Failed(e.to_string()));
            let _ = std::fs::remove_file(&part_file);
            return;
        }

        if let Ok(mut lock) = UPDATE_INSTALLER_PATH.lock() {
            *lock = Some(target_file);
        }

        set_download_state(Download::Ready);
    });

    Ok(())
}

/// The update the user downloaded is being installed; one that came in the background is not needed.
#[cfg(windows)]
static INSTALLER_STARTED: AtomicBool = AtomicBool::new(false);
/// The user asked for the update that waits for the app to close, and expects the app to come back.
pub static REOPEN_AFTER_UPDATE: AtomicBool = AtomicBool::new(false);

/// Starts the installer that was downloaded. The app has to end then, see `jobs::install_update`.
#[cfg(windows)]
pub fn install_app_update() -> Result<(), String> {
    let path = {
        let lock = UPDATE_INSTALLER_PATH.lock().map_err(|e| e.to_string())?;
        lock.clone().unwrap_or_else(|| {
            let temp_dir = std::env::temp_dir().join("DeepNodeUpdate");
            let update_exe = temp_dir.join("DeepNodeCopy_Update.exe");
            if update_exe.exists() {
                update_exe
            } else {
                temp_dir.join("DeepNodeCopy_Setup.exe")
            }
        })
    };

    if !path.exists() {
        return Err("Güncelleme dosyası bulunamadı".to_string());
    }

    // Verify Authenticode digital signature and publisher integrity before execution
    verify_installer_authenticode(&path)?;

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path_str = path.to_string_lossy().to_string();
    let cur_exe_str = current_exe.to_string_lossy().to_string();
    let is_setup = path_str.to_lowercase().contains("setup");

    log_engine(&format!(
        "install_app_update: installer='{}', current_exe='{}', is_setup={}",
        path_str, cur_exe_str, is_setup
    ));

    if is_setup {
        let needs_elevation = cur_exe_str.to_lowercase().contains("program files");
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        let path_wide: Vec<u16> = OsStr::new(&path_str).encode_wide().chain(std::iter::once(0)).collect();
        let verb = if needs_elevation {
            windows::core::w!("runas")
        } else {
            windows::core::w!("open")
        };

        unsafe {
            let res = windows::Win32::UI::Shell::ShellExecuteW(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                verb,
                windows::core::PCWSTR(path_wide.as_ptr()),
                // Without its pages; `/R` opens the new version when it is done.
                windows::core::w!("/S /R"),
                windows::core::PCWSTR::null(),
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            );
            if res.0 as usize <= 32 {
                return Err(format!("Kurulum başlatılamadı: ShellExecuteW {}", res.0 as usize));
            }
        }
    } else {
        // Portable standalone executable:
        // On Windows NTFS, a running executable file can be renamed while open.
        // Once renamed to .exe.old, the original path is vacant and can be replaced immediately.
        let cur_clean_str = if cur_exe_str.starts_with(r"\\?\") {
            cur_exe_str.trim_start_matches(r"\\?\").to_string()
        } else {
            cur_exe_str.clone()
        };
        let current_clean_path = PathBuf::from(&cur_clean_str);
        let old_exe = current_clean_path.with_extension("exe.old");

        if old_exe.exists() {
            let _ = std::fs::remove_file(&old_exe);
        }

        let mut swap_done = false;
        if let Ok(()) = std::fs::rename(&current_clean_path, &old_exe) {
            if let Ok(_) = std::fs::copy(&path, &current_clean_path) {
                swap_done = true;
                log_engine(&format!(
                    "In-process portable swap succeeded: '{}' replaced with '{}'",
                    cur_clean_str, path_str
                ));
            } else {
                // Rollback rename if copy failed
                let _ = std::fs::rename(&old_exe, &current_clean_path);
            }
        }

        if swap_done {
            // Launch the updated current_exe via ShellExecuteW
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            let cur_wide: Vec<u16> = OsStr::new(&cur_clean_str)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            unsafe {
                let res = windows::Win32::UI::Shell::ShellExecuteW(
                    windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                    windows::core::w!("open"),
                    windows::core::PCWSTR(cur_wide.as_ptr()),
                    windows::core::PCWSTR::null(),
                    windows::core::PCWSTR::null(),
                    windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
                );
                if res.0 as usize <= 32 {
                    let _ = std::process::Command::new(&current_clean_path).spawn();
                }
            }
        } else {
            // Fallback if direct rename failed (e.g. read-only folder):
            // Create a temporary batch file to wait, copy, and relaunch without cmd /C quote mangling
            let bat_path = std::env::temp_dir().join("DeepNodeUpdate").join("apply_update.bat");
            let bat_content = format!(
                "@echo off\r\ntimeout /t 1 /nobreak >nul\r\n:retry\r\ncopy /y \"{}\" \"{}\" >nul 2>&1\r\nif errorlevel 1 (\r\n    timeout /t 1 /nobreak >nul\r\n    goto retry\r\n)\r\nstart \"\" \"{}\"\r\n(goto) 2>nul & del \"%~f0\"\r\n",
                path_str, cur_clean_str, cur_clean_str
            );
            let _ = std::fs::write(&bat_path, bat_content);

            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            let bat_wide: Vec<u16> = OsStr::new(&bat_path.to_string_lossy().to_string())
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            unsafe {
                windows::Win32::UI::Shell::ShellExecuteW(
                    windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                    windows::core::w!("open"),
                    windows::core::PCWSTR(bat_wide.as_ptr()),
                    windows::core::PCWSTR::null(),
                    windows::core::PCWSTR::null(),
                    windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            }
        }
    }

    INSTALLER_STARTED.store(true, Ordering::SeqCst);
    Ok(())
}

const NO_HISTORY: &str = "Geçmiş şu anda açılamıyor";

/// The latest transfers, those that match `filter` if it is not empty.
pub async fn history_sessions(state: &AppState, filter: &str) -> Result<Vec<deepnode_db::SessionRecord>, String> {
    match &*state.db.lock().await {
        Some(db) => db.get_recent_sessions(100, 0, Some(filter).filter(|f| !f.is_empty())).map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn history_files(state: &AppState, session: i64) -> Result<Vec<deepnode_db::FileRecord>, String> {
    match &*state.db.lock().await {
        Some(db) => db.get_files_by_session(session).map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn delete_history_session(state: &AppState, session: i64) -> Result<(), String> {
    let db = state.db.lock().await;
    db.as_ref().ok_or(NO_HISTORY)?.delete_session(session).map_err(|e| e.to_string())
}

pub async fn clear_history(state: &AppState) -> Result<(), String> {
    let db = state.db.lock().await;
    db.as_ref().ok_or(NO_HISTORY)?.clear_all_history().map_err(|e| e.to_string())
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn sanitize_csv_cell(input: &str) -> String {
    let trimmed = input.trim();
    let escaped = input.replace('"', "\"\"");
    if trimmed.starts_with('=') || trimmed.starts_with('+') || trimmed.starts_with('-') || trimmed.starts_with('@') {
        format!("'{}", escaped)
    } else {
        escaped
    }
}

/// A report about a transfer: "csv", "checksum" or "html".
pub async fn export_history_session(
    state: &AppState,
    session_id: i64,
    format: String,
    language: &'static str,
) -> Result<String, String> {
    let db_guard = state.db.lock().await;
    let (session, files) = if let Some(ref db) = *db_guard {
        let s = db.get_session_by_id(session_id).map_err(|e| e.to_string())?
            .ok_or_else(|| "Geçmiş şu anda açılamıyor".to_string())?;
        let f = db.get_files_by_session(session_id).map_err(|e| e.to_string())?;
        (s, f)
    } else {
        return Err("Geçmiş şu anda açılamıyor".to_string());
    };

    tokio::task::spawn_blocking(move || {
        let t = |turkish: &'static str, english: &'static str| texts::either(language, turkish, english);
        let outcome = |status: &str| match status.to_lowercase().as_str() {
            "completed" => t("Tamamlandı", "Completed").to_string(),
            "failed" => t("Başarısız", "Failed").to_string(),
            "skipped" => t("Atlandı", "Skipped").to_string(),
            "canceled" => t("İptal edildi", "Canceled").to_string(),
            other => history_page::other_outcome(other, language).to_string(),
        };
        match format.to_lowercase().as_str() {
            "csv" => {
                let columns = [
                    t("Kaynak", "Source"),
                    t("Hedef", "Target"),
                    t("Boyut", "Size"),
                    t("Durum", "Status"),
                    t("Kaynağın sağlaması", "Checksum of the source"),
                    t("Hedefin sağlaması", "Checksum of the target"),
                    t("Hata", "Error"),
                ];
                // Excel needs the mark in front to read the letters of other languages.
                let mut csv = format!("\u{feff}{}\n", columns.join(","));
                for f in files {
                    csv.push_str(&format!(
                        "\"{}\",\"{}\",{},\"{}\",\"{}\",\"{}\",\"{}\"\n",
                        sanitize_csv_cell(&f.src_path),
                        sanitize_csv_cell(&f.dst_path),
                        f.size,
                        f.status,
                        f.src_hash.unwrap_or_default(),
                        f.dst_hash.unwrap_or_default(),
                        sanitize_csv_cell(&texts::error_text(language, &f.error_message.unwrap_or_default()))
                    ));
                }
                Ok(csv)
            }
            "checksum" => {
                let mut out = String::new();
                for f in files {
                    let filename = Path::new(&f.dst_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&f.dst_path);
                    if let Some(hash) = f.dst_hash.or(f.src_hash) {
                        out.push_str(&format!("{} *{}\n", hash, filename));
                    } else if f.status.to_lowercase() == "failed" {
                        out.push_str(&format!("# FAILED: {}\n", filename));
                    }
                }
                Ok(out)
            }
            _ => {
                let duration_secs = session.end_time.map(|e| (e - session.start_time).num_seconds()).unwrap_or(0);
                let mut html = format!(
                    r#"<!DOCTYPE html>
<html lang="{language}" dir="{direction}">
<head>
    <meta charset="UTF-8">
    <title>{title} - {start_time}</title>
    <style>
        body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; background: #0f172a; color: #f1f5f9; padding: 24px; margin: 0; }}
        .card {{ background: #1e293b; border-radius: 12px; padding: 20px; margin-bottom: 20px; border: 1px solid #334155; }}
        h1 {{ margin: 0 0 16px 0; font-size: 20px; color: #38bdf8; }}
        .grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(160px, 1fr)); gap: 12px; margin-bottom: 16px; }}
        .stat {{ background: #0f172a; padding: 12px; border-radius: 8px; border: 1px solid #1e293b; }}
        .stat-label {{ font-size: 11px; color: #94a3b8; text-transform: uppercase; }}
        .stat-val {{ font-size: 16px; font-weight: 700; color: #f8fafc; margin-top: 4px; }}
        table {{ width: 100%; border-collapse: collapse; font-size: 12px; }}
        th, td {{ padding: 10px 12px; text-align: start; border-bottom: 1px solid #334155; }}
        th {{ background: #0f172a; color: #94a3b8; font-weight: 600; text-transform: uppercase; font-size: 11px; }}
        .completed {{ color: #4ade80; font-weight: 600; }}
        .failed {{ color: #f87171; font-weight: 600; }}
        .skipped {{ color: #fbbf24; font-weight: 600; }}
        .hash {{ font-family: monospace; font-size: 11px; color: #38bdf8; }}
        .footer {{ text-align: center; font-size: 11px; color: #64748b; margin-top: 24px; }}
    </style>
</head>
<body>
    <div class="card">
        <h1>{title}</h1>
        <div class="grid">
            <div class="stat"><div class="stat-label">{date_label}</div><div class="stat-val">{start_time}</div></div>
            <div class="stat"><div class="stat-label">{status_label}</div><div class="stat-val">{status}</div></div>
            <div class="stat"><div class="stat-label">{files_label}</div><div class="stat-val">{total_files}</div></div>
            <div class="stat"><div class="stat-label">{transferred_label}</div><div class="stat-val">{size_mb:.2} MB</div></div>
            <div class="stat"><div class="stat-label">{duration_label}</div><div class="stat-val">{duration} {seconds}</div></div>
            <div class="stat"><div class="stat-label">{speed_label}</div><div class="stat-val">{avg_speed:.1} MB/s</div></div>
        </div>
        <div style="font-size: 12px; color: #94a3b8;"><strong>{target_label}:</strong> {destination}</div>
    </div>
    <div class="card">
        <table>
            <thead>
                <tr>
                    <th>{path_label}</th>
                    <th>{size_label}</th>
                    <th>{status_label}</th>
                    <th>{hash_label}</th>
                </tr>
            </thead>
            <tbody>"#,
                    direction = if language == "ar" { "rtl" } else { "ltr" },
                    title = t("DeepNode Copy Aktarım Raporu", "DeepNode Copy transfer report"),
                    date_label = t("Tarih", "Date"),
                    status_label = t("Durum", "Status"),
                    files_label = t("Dosya", "Files"),
                    transferred_label = t("Aktarılan", "Transferred"),
                    duration_label = t("Süre", "Duration"),
                    speed_label = t("Ortalama hız", "Average speed"),
                    target_label = t("Hedef", "Target"),
                    path_label = t("Dosya yolu", "File path"),
                    size_label = t("Boyut", "Size"),
                    hash_label = t("Sağlama", "Checksum"),
                    seconds = texts::of(language).seconds,
                    start_time = copy_window::format_date(session.start_time.timestamp() as u64, language),
                    status = outcome(&session.status),
                    total_files = session.total_files,
                    size_mb = session.transferred_bytes as f64 / 1_048_576.0,
                    duration = duration_secs,
                    avg_speed = session.average_speed_bps / 1_048_576.0,
                    destination = escape_html(&session.destination)
                );

                for f in files {
                    let size_mb = f.size as f64 / 1_048_576.0;
                    let hash_display = f.dst_hash.or(f.src_hash).unwrap_or_else(|| "-".to_string());
                    html.push_str(&format!(
                        r#"<tr>
                            <td>{}</td>
                            <td>{:.2} MB</td>
                            <td class="{}">{}</td>
                            <td class="hash">{}</td>
                        </tr>"#,
                        escape_html(&f.src_path),
                        size_mb,
                        f.status.to_lowercase(),
                        outcome(&f.status),
                        escape_html(&hash_display)
                    ));
                }

                html.push_str(
                    r#"</tbody>
            </table>
        </div>
        <div class="footer">DeepNode Copy</div>
    </body>
    </html>"#
                );

                Ok(html)
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn cleanup_stale_temp_lists() {
    let temp_dir = std::env::temp_dir();
    if let Ok(entries) = std::fs::read_dir(temp_dir) {
        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            if is_deepnode_temp_list(&path) {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if let Ok(duration) = now.duration_since(modified) {
                            if duration.as_secs() > 300 {
                                let _ = std::fs::remove_file(&path);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn cleanup_stale_update_files() {
    if let Ok(exe) = std::env::current_exe() {
        let old_exe = exe.with_extension("exe.old");
        if old_exe.exists() {
            let _ = std::fs::remove_file(old_exe);
        }
    }
    let temp_dir = std::env::temp_dir().join("DeepNodeUpdate");
    if let Ok(entries) = std::fs::read_dir(&temp_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                if ext == "part" || ext == "bat" {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
/// Older builds started the app with Windows (`Run` → `--silent`) to keep the global input hooks
/// alive. The shell extension now launches the app on demand (like TeraCopy), so remove that entry.
fn remove_legacy_autostart() {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_CURRENT_USER};
    unsafe {
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            w!("DeepNode Copy"),
        );
    }
}

/// Where a paste without a target folder goes.
#[cfg(windows)]
fn desktop_folder() -> String {
    std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Desktop").to_string_lossy().to_string())
        .unwrap_or_default()
}

fn main() {
    taskbar::identify();
    #[cfg(windows)]
    let raw_args: Vec<String> = std::env::args().collect();
    #[cfg(unix)]
    let raw_args = absolute_args(std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()).collect());
    let mut launch_args = parse_cli_args(&raw_args);
    #[cfg(windows)]
    if launch_args.is_popup && !launch_args.sources.is_empty() {
        // Ahead of everything else: this process only shows the choice window.
        launch_args.consume_list_files();
        popup::run(popup::Request {
            sources: launch_args.sources,
            destination: launch_args.destination.unwrap_or_else(desktop_folder),
            move_files: launch_args.mode == "move",
            anchor: launch_args.popup_anchor,
            named: launch_args.from_clipboard,
        });
        return;
    }

    cleanup_stale_temp_lists();
    cleanup_stale_update_files();
    #[cfg(target_os = "windows")]
    apply_pending_update_at_startup();
    #[cfg(target_os = "windows")]
    remove_legacy_autostart();

    let app_dir = data_folder();
    let _ = std::fs::create_dir_all(&app_dir);

    // Initialize Sentry with official project DSN or SENTRY_DSN environment variable
    let sentry_dsn = std::env::var("SENTRY_DSN").unwrap_or_else(|_| {
        "https://b475ca7076c2499baac1d734301acaff@o4512196697128960.ingest.de.sentry.io/4512196703420496".to_string()
    });

    let mut sentry_opts = sentry::ClientOptions::default();
    sentry_opts.release = Some(format!("deepnode-copy@{}", env!("CARGO_PKG_VERSION")).into());
    sentry_opts.environment = Some(if cfg!(debug_assertions) { "development".into() } else { "production".into() });
    sentry_opts.attach_stacktrace = true;
    sentry_opts.send_default_pii = false;
    sentry_opts.before_send = Some(Arc::new(privacy::scrub_event));

    let _sentry_guard = sentry::init((sentry_dsn, sentry_opts));

    log_engine(&format!(
        "DeepNodeCopy main starting (PID: {}). Command line args: {:?}",
        std::process::id(),
        raw_args
    ));


#[cfg(target_os = "windows")]
fn check_single_instance(raw_args: &[String]) -> bool {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;

    // Losing the user's copy/move is worse than a second window: if the primary instance does
    // not confirm in time, this one continues on its own.
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut attempt = 0;
    loop {
        // Creating and checking in one step: two processes started at the same moment (two choice
        // windows answered in a row) cannot both become the primary instance.
        let mutex_res = unsafe { CreateMutexW(None, true, w!("Local\\DeepNodeCopy_SingleInstance_Mutex")) };
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        match mutex_res {
            // Holding it would keep the name alive after the primary instance has exited.
            Ok(handle) if already_exists => {
                let _ = unsafe { CloseHandle(handle) };
            }
            // This is the primary instance: keep the mutex open for the life of the process.
            Ok(handle) => {
                log_engine(&format!(
                    "Primary instance mutex created successfully (PID: {}, handle={:?})",
                    std::process::id(),
                    handle
                ));
                let _ = PRIMARY_MUTEX_HANDLE.set(handle.0 as isize);
                return true;
            }
            Err(e) => {
                log_engine(&format!("Primary instance CreateMutexW warning: {:?}", e));
                return true;
            }
        }

        attempt += 1;
        if attempt == 1 {
            log_engine(&format!(
                "Secondary instance detected (PID: {}). Forwarding args to primary instance via Named Pipe...",
                std::process::id()
            ));
            unsafe {
                // Explicitly allow primary instance to bring itself to foreground
                let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(0xFFFFFFFF);
            }
        }
        if try_send_args_to_existing_instance(raw_args) {
            log_engine(&format!(
                "Arguments successfully forwarded on attempt {}. Exiting secondary process (PID: {}).",
                attempt,
                std::process::id()
            ));
            return false;
        }
        if std::time::Instant::now() >= give_up {
            log_engine(&format!(
                "WARNING: Failed to forward arguments to primary instance after {} attempts. Starting standalone instance instead (PID: {}).",
                attempt,
                std::process::id()
            ));
            return true;
        }
        // The primary instance is still starting or just closing: then this one may take its place.
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

    #[cfg(unix)]
    fn check_single_instance(raw_args: &[String]) -> bool {
        // Losing the user's copy/move is worse than a second window: if the primary instance does
        // not confirm in time, this one continues on its own.
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut attempt = 0;
        loop {
            let path = socket_path();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
                // The fallback socket lives in the data folder; keep it as private as the runtime dir.
                if parent == data_folder() {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
            match bind_or_replace_stale(&path) {
                // This is the primary instance: keep the socket for the life of the process.
                Ok((listener, (dev, ino))) => {
                    let _ = listener.set_nonblocking(true);
                    log_engine(&format!(
                        "Primary instance socket bound successfully (PID: {}, path={:?})",
                        std::process::id(),
                        path
                    ));
                    *PRIMARY_SOCKET.lock().unwrap_or_else(|e| e.into_inner()) = Some(listener);
                    *OWNED_SOCKET.lock().unwrap_or_else(|e| e.into_inner()) = Some((path, dev, ino));
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(e) => {
                    log_engine(&format!("Primary instance socket warning: {:?}", e));
                    return true;
                }
            }

            attempt += 1;
            if attempt == 1 {
                log_engine(&format!(
                    "Secondary instance detected (PID: {}). Forwarding args to primary instance via socket...",
                    std::process::id()
                ));
            }
            if try_send_args_to_existing_instance(raw_args) {
                log_engine(&format!(
                    "Arguments successfully forwarded on attempt {}. Exiting secondary process (PID: {}).",
                    attempt,
                    std::process::id()
                ));
                return false;
            }
            if std::time::Instant::now() >= give_up {
                log_engine(&format!(
                    "WARNING: Failed to forward arguments to primary instance after {} attempts. Starting standalone instance instead (PID: {}).",
                    attempt,
                    std::process::id()
                ));
                return true;
            }
            // The primary instance is still starting or just closing: then this one may take its place.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    if !check_single_instance(&raw_args) {
        return;
    }

    let panic_log_path = app_dir.join("panic.log");
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            format!("{:?}", info)
        };
        let loc = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let msg = format!("PANIC: {} at {}\n", payload, loc);
        let _ = std::fs::write(&panic_log_path, &msg);
        log_engine(&msg);
        sentry::capture_message(&msg, sentry::Level::Fatal);
    }));

    let log_file_path = app_dir.join("engine.log");
    if std::fs::metadata(&log_file_path).map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&log_file_path, app_dir.join("engine.old.log"));
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file_path)
    {
        use tracing_subscriber::prelude::*;
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_writer(file)
            .with_ansi(false);
        // Log lines name the user's files. They stay on this machine: only errors become Sentry
        // events (without paths, see `privacy`), and no other line travels along as a breadcrumb.
        let sentry_layer = sentry_tracing::layer().event_filter(|metadata| {
            if *metadata.level() == tracing::Level::ERROR {
                sentry_tracing::EventFilter::Event
            } else {
                sentry_tracing::EventFilter::Ignore
            }
        });
        // Library internals (HTTP, window toolkit) made up most of the log at TRACE/DEBUG.
        let levels = tracing_subscriber::filter::Targets::new()
            .with_default(tracing::Level::WARN)
            .with_target("deepnode_core", tracing::Level::INFO)
            .with_target("deepnode_db", tracing::Level::INFO)
            .with_target("deepnode_gui", tracing::Level::INFO);
        let _ = tracing_subscriber::registry()
            .with(levels)
            .with(fmt_layer)
            .with(sentry_layer)
            .try_init();
    }

    let db_path = app_dir.join("history.db");
    let db_instance = match Database::open(db_path.clone()) {
        Ok(db) => {
            log_engine(&format!("SQLite history database opened successfully at {:?}", db_path));
            Some(db)
        }
        Err(err) => {
            log_engine(&format!("CRITICAL: Failed to open SQLite history database at {:?}: {}", db_path, err));
            eprintln!("Failed to open SQLite history database at {:?}: {}", db_path, err);
            None
        }
    };

    launch_args.consume_list_files();
    log_engine(&format!(
        "Parsed CLI launch args: sources={:?}, dest={:?}, mode={}, auto_start={}, chosen={}",
        launch_args.sources, launch_args.destination, launch_args.mode, launch_args.auto_start, launch_args.chosen
    ));
    let state = AppState::new(db_instance);

    #[cfg(windows)]
    {
        log_engine("Database opened. Initializing tauri::Builder...");

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tauri::Builder::default()
                .setup(move |app| {
                    log_engine("tauri setup hook entered!");
                    let taskbar_state = state.clone();
                    std::thread::spawn(move || taskbar::run(taskbar_state));
                    if launch_args.is_silent {
                        log_engine("Application started in silent background mode, without a window.");
                    } else {
                        carry_out(app.handle(), &state, launch_args);
                    }

                    tauri::async_runtime::spawn(run_silent_update_background_service(state.clone()));

                    #[cfg(target_os = "windows")]
                    start_ipc_pipe_server(app.handle().clone(), state.clone());

                    Ok(())
                })
                .invoke_handler(tauri::generate_handler![carry_over_settings])
                .build(tauri::generate_context!())
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?
                .run(|_app_handle, event| {
                    if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                        // The page with the settings of an older version was closed again. The app
                        // itself ends through `finish_closing`.
                        api.prevent_exit();
                    }
                });
            Ok::<(), Box<dyn std::error::Error>>(())
        }));

        match res {
            Ok(Ok(_)) => log_engine("Tauri application exited cleanly"),
            Ok(Err(e)) => log_engine(&format!("Tauri application run error: {:?}", e)),
            Err(panic) => log_engine(&format!("Tauri application panicked in run: {:?}", panic)),
        }
    }
    #[cfg(unix)]
    {
        log_engine("Database opened. Starting the Slint event loop on the main thread.");
        let app = AppHandle;
        let taskbar_state = state.clone();
        std::thread::spawn(move || taskbar::run(taskbar_state));
        if launch_args.is_silent && launch_args.sources.is_empty() {
            log_engine("Application started in silent background mode, without a window.");
        } else {
            carry_out(&app, &state, launch_args);
        }
        start_ipc_socket_server(app.clone(), state.clone());
        // Requests that arrive before the loop runs cannot wake it: it looks for them itself.
        let (its_app, its_state) = (app.clone(), state.clone());
        ui_thread::run(&app, &state, move |_| handle_received_args(&its_app, &its_state));
        // macOS allows windows only on the main thread, so the loop runs here instead of in a
        // thread of its own. The program ends through `finish_closing`, as on Windows.
        ui_thread::run_on_main(app, state);
    }
}

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod cli_args_tests {
    use super::*;

    #[test]
    fn a_file_is_found_by_its_number() {
        let numbered = |ids: &[u64]| -> Vec<FileItem> {
            ids.iter().map(|&id| FileItem::new(id, PathBuf::new(), PathBuf::new(), PathBuf::new(), 0)).collect()
        };
        // Also when some were taken out, as for a retry, and in any order.
        for mut files in [numbered(&[1, 2, 3, 4]), numbered(&[2, 5, 9]), numbered(&[9, 2, 5])] {
            assert_eq!(file_of(&mut files, 2).map(|file| file.id), Some(2));
            assert!(file_of(&mut files, 7).is_none());
        }
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(windows)]
    #[test]
    fn list_file_and_destination_stay_separate() {
        let list = std::env::temp_dir().join(format!("deepnode_list_{}.tmp", uuid::Uuid::new_v4()));
        let source = std::env::temp_dir().join("source file.mp4");
        std::fs::write(&list, format!("{}\n", source.display())).unwrap();

        let star = format!("*{}", list.display());
        let mut parsed = parse_cli_args(&args(&["deepnode-gui.exe", "--popup", "--pos", "10,20", "--mode", "copy", &star, "D:\\"]));

        assert!(parsed.is_popup);
        assert_eq!(parsed.sources, vec![source.to_string_lossy().to_string()]);
        assert_eq!(parsed.destination.as_deref(), Some("D:\\"));
        assert!(list.exists(), "a process that only forwards its arguments must leave the list");
        parsed.consume_list_files();
        assert!(!list.exists(), "the temporary list file must be consumed");
    }

    #[cfg(windows)]
    #[test]
    fn answered_job_reaches_the_main_app_unchanged() {
        let sources = vec![r"D:\Belgelerim\yıllık rapor.txt".to_string(), r"E:\资料\-a b.bin".to_string()];
        let destination = r"D:\Yedek klasörü\2026";
        let mut line = args(&["deepnode-gui.exe"]);
        line.extend(popup::chosen_args(&sources, destination, "move", Some((-1200, 35))).unwrap());

        let mut parsed = parse_cli_args(&line);
        parsed.consume_list_files();

        assert!(parsed.chosen && !parsed.is_popup && !parsed.auto_start);
        assert_eq!(parsed.sources, sources);
        assert_eq!(parsed.destination.as_deref(), Some(destination));
        assert_eq!((parsed.mode.as_str(), parsed.popup_anchor), ("move", Some((-1200, 35))));
        assert!(!Path::new(line.iter().find_map(|a| a.strip_prefix('*')).unwrap()).exists());
    }

    #[cfg(windows)]
    #[test]
    fn consecutive_existing_sources_stay_separate() {
        let dir = std::env::temp_dir().join(format!("deepnode_src_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.txt");
        let second = dir.join("b.txt");
        std::fs::write(&first, b"a").unwrap();
        std::fs::write(&second, b"b").unwrap();

        let parsed = parse_cli_args(&args(&[
            "deepnode-gui.exe",
            "--popup",
            "--source",
            &first.to_string_lossy(),
            &second.to_string_lossy(),
            "--target",
            "D:\\",
        ]));

        assert_eq!(
            parsed.sources,
            vec![first.to_string_lossy().to_string(), second.to_string_lossy().to_string()]
        );
        assert_eq!(parsed.destination.as_deref(), Some("D:\\"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn split_path_with_spaces_is_recombined() {
        let dir = std::env::temp_dir().join(format!("deepnode_split_{}", uuid::Uuid::new_v4()));
        let spaced = dir.join("My Folder");
        std::fs::create_dir_all(&spaced).unwrap();
        let file = spaced.join("report.txt");
        std::fs::write(&file, b"x").unwrap();

        let full = file.to_string_lossy().to_string();
        let (head, tail) = full.split_once(' ').unwrap();
        let parsed = parse_cli_args(&args(&["deepnode-gui.exe", "--popup", head, tail, "D:\\"]));

        assert_eq!(parsed.sources, vec![full]);
        assert_eq!(parsed.destination.as_deref(), Some("D:\\"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn exclusion_matches_same_path_child_and_case() {
        use std::path::Path;

        assert!(path_is_same_or_within(Path::new(r"C:\Data\file.txt"), Path::new(r"C:\Data\file.txt")));
        assert!(path_is_same_or_within(Path::new(r"c:\data\FILE.TXT"), Path::new(r"C:\Data\file.txt")));
        assert!(path_is_same_or_within(Path::new(r"C:\Data\Folder\file.txt"), Path::new(r"C:\Data")));
        assert!(path_is_same_or_within(Path::new(r"C:\Data\Folder\file.txt"), Path::new(r"C:\Data\")));
        assert!(path_is_same_or_within(Path::new("C:/Data/file.txt"), Path::new(r"C:\Data")));
        // A sibling that shares only a name prefix must not be excluded.
        assert!(!path_is_same_or_within(Path::new(r"C:\Database\file.txt"), Path::new(r"C:\Data")));
        assert!(!path_is_same_or_within(Path::new(r"D:\Data\file.txt"), Path::new(r"C:\Data")));
    }

    #[cfg(unix)]
    #[test]
    fn a_verb_starts_the_transfer_at_once() {
        let parsed = parse_cli_args(&args(&["deepnode-gui", "copy", "/home/me/a.txt", "/home/me/b.txt", "/home/me/Backup"]));
        assert!(parsed.auto_start && !parsed.is_popup);
        assert_eq!(parsed.mode, "copy");
        assert_eq!(parsed.sources, vec!["/home/me/a.txt", "/home/me/b.txt"]);
        assert_eq!(parsed.destination.as_deref(), Some("/home/me/Backup"));

        let parsed = parse_cli_args(&args(&["deepnode-gui", "MOVE", "/home/me/a.txt", "/home/me/Backup"]));
        assert!(parsed.auto_start);
        assert_eq!(parsed.mode, "move");
        assert_eq!(parsed.sources, vec!["/home/me/a.txt"]);
        assert_eq!(parsed.destination.as_deref(), Some("/home/me/Backup"));
    }

    #[cfg(unix)]
    #[test]
    fn a_job_passed_on_keeps_its_way_of_working() {
        let sources = vec!["/home/me/ a ".to_string(), "/home/me/b".to_string()];
        let mut line = args(&["deepnode-gui"]);
        line.extend(popup::chosen_args(&sources, "/home/me/Backup", "move", None).unwrap());
        let mut parsed = parse_cli_args(&absolute_args(line));
        parsed.consume_list_files();
        assert!(parsed.chosen);
        assert_eq!((parsed.mode.as_str(), parsed.destination.as_deref()), ("move", Some("/home/me/Backup")));
        assert_eq!(parsed.sources, sources);
    }

    #[cfg(unix)]
    #[test]
    fn paths_say_where_they_start() {
        let here = std::env::current_dir().unwrap();
        let line = absolute_args(args(&["deepnode-gui", "copy", "a b", "--mode", "move", "/x", "Backup"]));
        let at = |name: &str| here.join(name).to_string_lossy().into_owned();
        assert_eq!(line, ["deepnode-gui", "copy", &at("a b"), "--mode", "move", "/x", &at("Backup")]);
    }

    #[cfg(unix)]
    #[test]
    fn paths_only_go_on_the_list() {
        let parsed = parse_cli_args(&args(&["deepnode-gui", "/home/me/a.txt", "/home/me/b.txt"]));
        assert!(!parsed.auto_start);
        assert_eq!(parsed.sources, vec!["/home/me/a.txt", "/home/me/b.txt"]);
        assert_eq!(parsed.destination, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_slash_is_a_path_and_options_start_with_dashes() {
        let parsed = parse_cli_args(&args(&["deepnode-gui", "/home/me/a.txt", "--silent", "--target", "/home/me/Backup"]));
        assert!(parsed.is_silent);
        assert_eq!(parsed.sources, vec!["/home/me/a.txt"]);
        assert_eq!(parsed.destination.as_deref(), Some("/home/me/Backup"));
        assert!(parsed.auto_start);
    }

    #[cfg(unix)]
    #[test]
    fn exclusion_matches_the_same_path_and_children() {
        use std::path::Path;

        assert!(path_is_same_or_within(Path::new("/home/me/Data/file.txt"), Path::new("/home/me/Data/file.txt")));
        assert!(path_is_same_or_within(Path::new("/home/me/Data/Folder/file.txt"), Path::new("/home/me/Data")));
        assert!(path_is_same_or_within(Path::new("/home/me/Data/Folder/file.txt"), Path::new("/home/me/Data/")));
        // Case is part of the name here.
        assert!(!path_is_same_or_within(Path::new("/home/me/data/file.txt"), Path::new("/home/me/Data")));
        // A sibling that shares only a name prefix must not be excluded.
        assert!(!path_is_same_or_within(Path::new("/home/me/Database/file.txt"), Path::new("/home/me/Data")));
    }

    #[cfg(unix)]
    #[test]
    fn the_data_folder_is_where_the_system_keeps_data() {
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            assert_eq!(data_folder(), PathBuf::from(home).join("Library/Application Support/DeepNode Copy"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            let dir = std::env::temp_dir().join(format!("deepnode_data_{}", uuid::Uuid::new_v4()));
            let before = std::env::var("XDG_DATA_HOME").ok();
            std::env::set_var("XDG_DATA_HOME", &dir);
            assert_eq!(data_folder(), dir.join("deepnode-copy"));
            match before {
                Some(v) => std::env::set_var("XDG_DATA_HOME", v),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            assert_eq!(data_folder(), PathBuf::from(home).join(".local/share/deepnode-copy"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_second_start_passes_its_arguments_on() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        // The path of a socket has to be short.
        let dir = PathBuf::from(format!("/tmp/deepnode_sock_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let before = std::env::var("XDG_RUNTIME_DIR").ok();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let path = socket_path();
        assert_eq!(path, dir.join("deepnode-copy.sock"));

        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let raw = args(&["deepnode-gui", "copy", "/home/me/a.txt", "/home/me/Backup"]);
        let expected = raw.clone();
        let sender = std::thread::spawn(move || try_send_args_to_existing_instance(&raw));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(accepted) => break accepted,
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => panic!("no connection arrived: {e}"),
            }
        };
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&mut stream).read_line(&mut line).unwrap();
        let received: Vec<String> = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(received, expected);
        stream.write_all(&[IPC_CONFIRMED]).unwrap();
        assert!(sender.join().unwrap());

        drop(listener);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        match before {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_socket_is_replaced() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = PathBuf::from(format!("/tmp/deepnode_stale_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("deepnode-copy.sock");
        let old = UnixListener::bind(&path).unwrap();
        drop(old); // the file stays behind, but its owner is gone
        assert!(path.exists());
        assert!(UnixStream::connect(&path).is_err());

        let (new, id) = bind_or_replace_stale(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        // A socket with a living owner stays.
        assert!(bind_or_replace_stale(&path).is_err());
        remove_socket_if_owned(&path, id);
        assert!(!path.exists());
        drop(new);
        let _ = std::fs::remove_file(path.with_extension("lock"));
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_live_socket_is_never_removed() {
        use std::os::unix::net::UnixStream;

        let dir = PathBuf::from(format!("/tmp/deepnode_live_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("deepnode-copy.sock");

        // An earlier owner exits and a new one replaces the stale socket.
        let (first, first_id) = bind_or_replace_stale(&path).unwrap();
        drop(first);
        let (live, live_id) = bind_or_replace_stale(&path).unwrap();

        // Another caller sees the live listener and must not unlink or replace it.
        let err = bind_or_replace_stale(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert_eq!(socket_id(&path), Some(live_id));
        assert!(UnixStream::connect(&path).is_ok());

        // An earlier owner finishing late must not remove a socket it no longer owns.
        if first_id != live_id {
            remove_socket_if_owned(&path, first_id);
            assert_eq!(socket_id(&path), Some(live_id));
        }
        remove_socket_if_owned(&path, (live_id.0, live_id.1.wrapping_add(1)));
        assert_eq!(socket_id(&path), Some(live_id));
        assert!(UnixStream::connect(&path).is_ok());

        remove_socket_if_owned(&path, live_id);
        assert!(!path.exists());
        drop(live);
        let _ = std::fs::remove_file(path.with_extension("lock"));
        let _ = std::fs::remove_dir(&dir);
    }
}
