//! Copies one file with everything that belongs to it: retries, verification, dates, streams, and
//! for a move the deletion of its source. Small files go through this side by side: most of their
//! time is spent waiting for the disk to confirm that they are stored, which it can do for several
//! files at once. Every file gets the same care either way.
//!
//! Measured on NVMe drives, one at a time and side by side: 12 KB 117 and 435 files per second,
//! 6 MB 44 and 195, 16 MB 30 and 87.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{error, info, warn};
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{DeleteFileW, SetFileAttributesW, FILE_ATTRIBUTE_NORMAL};

use crate::engine::config::{TransferConfig, TransferMode, VerifyMode};
use crate::engine::events::EngineEvent;
use crate::engine::item::FileItem;
use crate::engine::stats::{SpeedCalculator, TransferStats};
use crate::error::{Result, TransferError};
use crate::hash::hasher::MultiHasher;
use crate::hash::verifier::HashVerifier;
use crate::io::copier::FileCopier;
use crate::io::disk::DiskDetector;
#[cfg(windows)]
use crate::io::win32_file::Win32FileHandle;
use crate::metadata::acl::SecurityAcl;
use crate::metadata::ads::AdsManager;
use crate::metadata::attributes::FileAttributes;
use crate::metadata::timestamps::FileTimestamps;
use crate::vss::shadow_copy::{ResolvedShadow, VssManager};

/// How small files are copied between two drives.
#[derive(Clone, Copy)]
struct Pace {
    at_a_time: usize,
    /// Larger ones are copied alone: they are followed while they are copied, and can be skipped.
    up_to: u64,
}
/// More at a time brought nothing.
const SOLID_STATE: Pace = Pace { at_a_time: 8, up_to: 16 << 20 };
/// The head of a hard disk has to travel: four at a time were slower than two. Network drives and
/// memory cards are treated alike.
const OTHER_DISKS: Pace = Pace { at_a_time: 2, up_to: 1 << 20 };

pub(super) struct FileWorker {
    pub config: TransferConfig,
    pub copier: FileCopier,
    pub event_tx: UnboundedSender<EngineEvent>,
    pub pause_flag: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub skip_flag: Arc<AtomicBool>,
    /// Windows makes one shadow copy at a time.
    pub shadow_copies: Mutex<()>,
}

/// How a file ended.
pub(super) enum End {
    Completed,
    Failed(String),
    /// Skipped before all of its bytes were there; nothing of it is left at the target.
    SkippedUncopied,
    /// Skipped while it was verified; the complete copy stays.
    SkippedCopied,
    Canceled,
}

pub(super) struct Finished {
    pub item: FileItem,
    /// Its size when it arrived at the target, whatever happened to it there.
    pub bytes: Option<u64>,
    /// Verified and with its dates and streams.
    pub complete: bool,
    pub end: End,
}

/// For a file that is followed while it is copied.
pub(super) struct Live {
    /// As they were before this file.
    pub stats: TransferStats,
    pub speed: Arc<Mutex<SpeedCalculator>>,
}

impl FileWorker {
    pub fn transfer(&self, mut item: FileItem, had_difference: bool, live: Option<&Live>) -> Finished {
        let copy_started = Instant::now();
        // The snapshot a locked file was read from lives until its metadata has been read, too.
        let (bytes, source, _shadow) = match self.copy_with_retry(&mut item, live) {
            Ok(copied) => copied,
            Err(e) => {
                let end = match e {
                    TransferError::Canceled => End::Canceled,
                    TransferError::SkippedByUser => End::SkippedUncopied,
                    e => {
                        warn!("File transfer failed for {:?}: {}", item.src_path, e);
                        End::Failed(e.to_string())
                    }
                };
                return Finished { item, bytes: None, complete: false, end };
            }
        };
        let copy_ms = copy_started.elapsed().as_millis();
        let ended = |item, complete, end| Finished { item, bytes: Some(bytes), complete, end };

        let should_verify = match self.config.verify_mode {
            VerifyMode::Always => item.size > 0,
            VerifyMode::Never => false,
            VerifyMode::OnDifferenceOnly => item.size > 0 && had_difference,
        };
        let verify_started = Instant::now();
        if should_verify {
            // It is complete at the target already and stays: deleting it would lose data.
            if self.cancel_flag.load(Ordering::SeqCst) {
                return ended(item, false, End::Canceled);
            }
            let verified = self.verify(&mut item, &source, live.is_some());
            let _ = self.event_tx.send(EngineEvent::VerificationCompleted { item: item.clone(), matched: verified.is_ok() });
            if let Err(e) = verified {
                error!("Verification failed for {:?}: {}", item.dst_path, e);
                return ended(item, false, End::Failed(e.to_string()));
            }
        }
        let verify_ms = verify_started.elapsed().as_millis();

        // Asked for during the copy or the verification.
        if self.skip_flag.swap(false, Ordering::SeqCst) {
            return ended(item, false, End::SkippedCopied);
        }
        if self.cancel_flag.load(Ordering::SeqCst) {
            return ended(item, false, End::Canceled);
        }

        let finish_started = Instant::now();
        let problems = self.carry_over_metadata(&item, &source);
        if !problems.is_empty() && item.error_message.is_none() {
            item.error_message = Some(problems.join("; "));
        }
        if self.config.mode == TransferMode::Move {
            if let Err(reason) = self.remove_source(&item, &problems) {
                return ended(item, true, End::Failed(reason));
            }
        }
        info!(
            "File transfer completed: {} (transferred {} bytes; copy={}ms verify={}ms finish={}ms)",
            item.src_path.display(),
            bytes,
            copy_ms,
            verify_ms,
            finish_started.elapsed().as_millis()
        );
        ended(item, true, End::Completed)
    }

    /// Reads the copy back from the disk and compares it with what was read from the source.
    fn verify(&self, item: &mut FileItem, source: &Path, live: bool) -> Result<()> {
        if live {
            let _ = self.event_tx.send(EngineEvent::VerificationStarted(item.clone()));
        }
        let algorithm = self.config.hash_algorithm;
        let Some(expected) = item.src_hash.clone() else {
            return HashVerifier::verify_files(source, &item.dst_path, algorithm).map(|_| ());
        };
        let mut last_emit = Instant::now();
        let actual = HashVerifier::compute_file_hash_with_progress(&item.dst_path, algorithm, true, |verified, total| {
            if live && (verified == total || last_emit.elapsed() >= Duration::from_millis(100)) {
                last_emit = Instant::now();
                let _ = self.event_tx.send(EngineEvent::VerificationProgress { id: item.id, verified, total });
            }
        })?;
        item.dst_hash = Some(actual.clone());
        if expected.eq_ignore_ascii_case(&actual) {
            return Ok(());
        }
        Err(TransferError::HashMismatch { path: item.dst_path.to_string_lossy().to_string(), expected, actual })
    }

    /// Returns what could not be carried over.
    fn carry_over_metadata(&self, item: &FileItem, source: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        let mut note = |what: &str, message: &str, result: std::result::Result<(), String>| {
            if let Err(e) = result {
                warn!("Failed to copy {what} for {:?}: {e}", item.dst_path);
                problems.push(format!("{message}: {e}"));
            }
        };
        let text = |e: TransferError| e.to_string();
        let config = &self.config;

        // 1. Alternate Data Streams (ADS) - must be written BEFORE timestamps
        // because writing/modifying any ADS stream automatically updates LastWriteTime on NTFS!
        if config.preserve_ads {
            note("ADS streams", "ADS kopyalanamadı", AdsManager::copy_alternate_streams(source, &item.dst_path).map_err(text));
        }
        // 2. NTFS ADS checksum writing - must also occur BEFORE timestamps
        if let Some(hash) = item.src_hash.as_ref().filter(|_| config.write_checksum_to_ads) {
            let written = HashVerifier::write_hash_to_ads(&item.dst_path, config.hash_algorithm, hash);
            note("the checksum", "ADS sağlama yazılamadı", written.map_err(|e| e.to_string()));
        }
        // 3. Security ACLs
        if config.preserve_acl {
            note("security ACL", "ACL kopyalanamadı", SecurityAcl::copy_dacl(source, &item.dst_path).map_err(text));
        }
        // 4. Timestamps - applied AFTER all file and ADS stream writes have finished
        if config.preserve_timestamps {
            let copied = FileTimestamps::copy_between_paths(source, &item.dst_path);
            note("timestamps", "Zaman damgası kopyalanamadı", copied.map_err(text));
        }
        // 5. Attributes (READONLY, HIDDEN, SYSTEM) - MUST BE APPLIED LAST
        // so that setting READONLY does not block any previous stream/timestamp write operations
        if config.preserve_attributes {
            let copied = FileAttributes::copy_attributes(source, &item.dst_path);
            note("file attributes", "Öznitelikler kopyalanamadı", copied.map_err(text));
        }
        problems
    }

    /// The last step of a move, once the copy is known to be good.
    fn remove_source(&self, item: &FileItem, problems: &[String]) -> std::result::Result<(), String> {
        // Never remove the source when metadata could not be preserved: doing so
        // would permanently lose ACLs, streams, timestamps or attributes.
        if !problems.is_empty() {
            error!("Move aborted source deletion because metadata copy failed for {:?}", item.dst_path);
            return Err(format!(
                "Kopyalandı ancak meta veriler korunamadığı için kaynak silinmedi: {}",
                problems.join("; ")
            ));
        }
        // Of a link the link itself has to be there, not what it leads to.
        let arrived = std::fs::symlink_metadata(&item.dst_path).map(|m| m.len());
        if !arrived.is_ok_and(|size| item.size == 0 || size == item.size) {
            error!("Move failed: destination file missing or truncated ({:?})", item.dst_path);
            return Err("Destination file missing or size mismatch after move".to_string());
        }
        delete_source_after_move(&item.src_path).map_err(|e| {
            warn!("Failed to delete source file after move: {:?}: {}", item.src_path, e);
            format!("Copied to destination but failed to delete source: {e}")
        })
    }

    /// Attempts copying a file with configurable retries, timeout, and VSS fallback for locked files.
    /// Returns its size and where it was read from in the end.
    fn copy_with_retry(&self, item: &mut FileItem, live: Option<&Live>) -> Result<(u64, PathBuf, Option<ResolvedShadow>)> {
        let max_retries = self.config.retry_count;
        let timeout_duration = Duration::from_secs(self.config.retry_timeout_secs);
        // Counted from the first failure: a long copy must not use up its own retry time.
        let mut first_failure: Option<Instant> = None;
        let mut source = item.src_path.clone();
        let mut shadow_lease: Option<ResolvedShadow> = None;

        for attempt in 1.. {
            item.retry_attempts = attempt;
            let mut hasher = MultiHasher::new(self.config.hash_algorithm);
            let copied = self.copier.copy_file_with_skip(
                &source,
                &item.dst_path,
                Some(&mut hasher),
                Arc::clone(&self.pause_flag),
                Arc::clone(&self.cancel_flag),
                Some(Arc::clone(&self.skip_flag)),
                progress_of(item, live, &self.event_tx),
            );
            let error = match copied {
                Ok(bytes) => {
                    item.src_hash = Some(hasher.finalize_hex());
                    return Ok((bytes, source, shadow_lease));
                }
                // The copier removed its partial temporary file; never touch the destination.
                Err(e @ (TransferError::Canceled | TransferError::SkippedByUser)) => return Err(e),
                Err(e) => e,
            };
            if matches!(error, TransferError::FileLocked) && self.config.use_vss_for_locked && source == item.src_path {
                warn!("File is locked: {:?}. Attempting VSS shadow copy...", item.src_path);
                let _one_at_a_time = self.shadow_copies.lock();
                match VssManager::resolve_shadow_path(&item.src_path) {
                    Ok(shadow) => {
                        source = shadow.path().to_path_buf();
                        shadow_lease = Some(shadow);
                        continue;
                    }
                    Err(e) => warn!("VSS shadow copy unavailable: {}", e),
                }
            }
            let failing_since = *first_failure.get_or_insert_with(Instant::now);
            if is_permanent_error(&error) || attempt >= max_retries || failing_since.elapsed() >= timeout_duration {
                return Err(explain_error(error, item.size));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        unreachable!("the attempts end with a return")
    }
}

/// Tells how far the file is. Nobody can follow the small ones, they are reported when they are done.
fn progress_of(
    item: &FileItem,
    live: Option<&Live>,
    event_tx: &UnboundedSender<EngineEvent>,
) -> impl Fn(u64) + Send + Sync + 'static {
    let (id, size, event_tx) = (item.id, item.size, event_tx.clone());
    let live = live.map(|live| (live.stats.clone(), Arc::clone(&live.speed), Mutex::new(Instant::now())));
    move |copied| {
        let Some((before, speed, last_emit)) = &live else { return };
        let transferred_bytes = before.transferred_bytes + copied;
        let mut speed = speed.lock();
        speed.record_progress(transferred_bytes);

        // The last block always reports, so the UI reaches the file's true end
        // before the (possibly slow) flush and verification start.
        let file_done = copied >= size;
        let mut last_emit = last_emit.lock();
        if !file_done && last_emit.elapsed() < Duration::from_millis(100) {
            return;
        }
        *last_emit = Instant::now();
        let mut stats = TransferStats { transferred_bytes, current_file_transferred: copied, ..before.clone() };
        update_speed(&mut stats, &speed);
        let _ = event_tx.send(EngineEvent::ProgressUpdated(stats));
        let _ = event_tx.send(EngineEvent::FileProgress { id, transferred: copied, total: size });
        if file_done {
            let _ = event_tx.send(EngineEvent::FileFinalizing { id });
        }
    }
}

/// Everything in the statistics that follows from the bytes and the speed.
pub(super) fn update_speed(stats: &mut TransferStats, speed: &SpeedCalculator) {
    stats.current_speed_bps = speed.current_speed();
    stats.average_speed_bps = speed.average_speed(stats.transferred_bytes);
    stats.eta_seconds = speed.estimate_eta(stats.total_bytes.saturating_sub(stats.transferred_bytes));
    if stats.total_bytes > 0 {
        stats.overall_percentage = (stats.transferred_bytes as f32 / stats.total_bytes as f32) * 100.0;
    }
}

/// Errors that a retry cannot fix; repeating the copy would only waste time and writes.
fn is_permanent_error(err: &TransferError) -> bool {
    // WRITE_PROTECT, HANDLE_DISK_FULL, DISK_FULL, INVALID_NAME, FILE_TOO_LARGE
    matches!(err, TransferError::Win32 { code: 19 | 39 | 112 | 123 | 223, .. })
}

/// Explains the FAT32 file size limit, which Windows reports as a full disk.
fn explain_error(err: TransferError, file_size: u64) -> TransferError {
    match err {
        TransferError::Win32 { code: code @ (39 | 112 | 223), message } if file_size >= u32::MAX as u64 => {
            TransferError::Win32 {
                code,
                message: format!(
                    "{} — Hedef FAT32 ise tek dosya 4 GB'ı geçemez (exFAT veya NTFS gerekir)",
                    message
                ),
            }
        }
        other => other,
    }
}

#[cfg(windows)]
fn delete_source_after_move(src_path: &Path) -> std::io::Result<()> {
    if !src_path.exists() {
        return Ok(());
    }
    if let Ok(metadata) = std::fs::metadata(src_path) {
        let mut perms = metadata.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(src_path, perms);
        }
    }
    std::fs::remove_file(src_path).or_else(|_| {
        let wide = Win32FileHandle::to_wide_path(src_path);
        unsafe {
            let _ = SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_NORMAL);
            DeleteFileW(PCWSTR(wide.as_ptr())).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string())
            })
        }
    })
}

/// Deleting depends on the directory, not on the file's bits; a link is removed as a
/// link, even when its target is gone.
#[cfg(unix)]
fn delete_source_after_move(src_path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(src_path).is_err() {
        return Ok(());
    }
    std::fs::remove_file(src_path)
}

struct Job {
    index: usize,
    item: FileItem,
    had_difference: bool,
}

/// The small files that are on their way. Its threads start when they are first needed.
pub(super) struct SideBySide {
    worker: Arc<FileWorker>,
    jobs: Option<crossbeam_channel::Sender<Job>>,
    waiting_jobs: crossbeam_channel::Receiver<Job>,
    report: crossbeam_channel::Sender<(usize, Finished)>,
    reports: crossbeam_channel::Receiver<(usize, Finished)>,
    threads: Vec<JoinHandle<()>>,
    /// Index and target of the files that are under way.
    open: HashMap<usize, String>,
    /// By the drives of source and target.
    paces: HashMap<(Option<String>, Option<String>), Pace>,
}

impl SideBySide {
    pub fn new(worker: Arc<FileWorker>) -> Self {
        let (jobs, waiting_jobs) = crossbeam_channel::unbounded();
        let (report, reports) = crossbeam_channel::unbounded();
        Self {
            worker,
            jobs: Some(jobs),
            waiting_jobs,
            report,
            reports,
            threads: Vec::new(),
            open: HashMap::new(),
            paces: HashMap::new(),
        }
    }

    pub fn takes(&mut self, item: &FileItem) -> bool {
        item.size <= OTHER_DISKS.up_to || (item.size <= SOLID_STATE.up_to && item.size <= self.pace(item).up_to)
    }

    /// Whether a file on its way will have this path. Windows ignores the case of names.
    pub fn is_writing(&self, target: &Path) -> bool {
        !self.open.is_empty() && self.open.values().any(|open| *open == key(target))
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Whether one of them has to end before this one can start.
    pub fn is_full(&mut self, item: &FileItem) -> bool {
        self.open.len() >= self.pace(item).at_a_time
    }

    fn pace(&mut self, item: &FileItem) -> Pace {
        let volume = |path: &Path| -> Option<String> {
            #[cfg(windows)]
            { path.components().next().map(|c| c.as_os_str().to_string_lossy().to_lowercase()) }
            #[cfg(unix)]
            { Some(format!("{:?}", DiskDetector::medium(path))) }
        };
        *self.paces.entry((volume(&item.src_path), volume(&item.dst_path))).or_insert_with(|| {
            let solid = DiskDetector::is_solid_state(&item.src_path) && DiskDetector::is_solid_state(&item.dst_path);
            if solid { SOLID_STATE } else { OTHER_DISKS }
        })
    }

    pub fn start(&mut self, index: usize, item: FileItem, had_difference: bool) {
        if self.threads.len() < self.pace(&item).at_a_time {
            let (worker, jobs, report) = (self.worker.clone(), self.waiting_jobs.clone(), self.report.clone());
            let thread = std::thread::Builder::new().name("deepnode-small-files".to_string()).spawn(move || {
                for Job { index, item, had_difference } in jobs {
                    let id = item.clone();
                    let work = std::panic::AssertUnwindSafe(|| worker.transfer(item, had_difference, None));
                    // A file without a report would be waited for forever.
                    let finished = std::panic::catch_unwind(work).unwrap_or_else(|_| {
                        let end = End::Failed("Internal error while copying this file".to_string());
                        Finished { item: id, bytes: None, complete: false, end }
                    });
                    let _ = report.send((index, finished));
                }
            });
            match thread {
                Ok(thread) => self.threads.push(thread),
                Err(e) => warn!("no further thread for small files: {e}"),
            }
        }
        if self.threads.is_empty() {
            let finished = self.worker.transfer(item, had_difference, None);
            self.open.insert(index, String::new());
            let _ = self.report.send((index, finished));
            return;
        }
        self.open.insert(index, key(&item.dst_path));
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Job { index, item, had_difference });
        }
    }

    /// The next one that has ended. `wait`: for as long as one is under way.
    pub fn next_finished(&mut self, wait: bool) -> Option<(usize, Finished)> {
        let finished = match wait && !self.open.is_empty() {
            true => self.reports.recv().ok(),
            false => self.reports.try_recv().ok(),
        }?;
        self.open.remove(&finished.0);
        Some(finished)
    }
}

impl Drop for SideBySide {
    fn drop(&mut self) {
        self.jobs = None; // ends the threads
        self.threads.drain(..).for_each(|thread| drop(thread.join()));
    }
}

fn key(path: &Path) -> String {
    // Two names that differ only in case are one file on Windows, on a Mac and on most memory
    // sticks. Where they are two, one of them merely waits a moment for the other.
    let key = path.to_string_lossy().to_lowercase();
    if cfg!(windows) { key.replace('/', "\\") } else { key }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_disk_is_not_retried_and_names_the_fat32_limit() {
        let err = TransferError::Win32 { code: 112, message: "full".into() };
        assert!(is_permanent_error(&err));
        assert!(!is_permanent_error(&TransferError::Win32 { code: 64, message: "net".into() }));
        assert!(!explain_error(err.clone(), 1024).to_string().contains("FAT32"));
        assert!(explain_error(err, 5 << 30).to_string().contains("FAT32"));
    }
}
