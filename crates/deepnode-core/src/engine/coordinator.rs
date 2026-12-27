use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info};

use crate::conflict::policy::{ConflictPolicy, ConflictResolutionAction};
use crate::conflict::resolver::ConflictResolver;
use crate::engine::config::{TransferConfig, TransferMode};
use crate::engine::events::{ConflictInfo, ConflictResolutionChoice, EngineEvent};
use crate::engine::item::{FileItem, FileItemStatus};
use crate::engine::scanner::FolderPlan;
use crate::engine::stats::{SpeedCalculator, TransferStats};
use crate::engine::worker::{update_speed, End, FileWorker, Finished, Live, SideBySide};
use crate::error::{Result, TransferError};
use crate::hash::verifier::HashVerifier;
use crate::io::copier::FileCopier;
#[cfg(windows)]
use crate::io::win32_file::Win32FileHandle;
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
fn available_space_for_path(path: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut probe = path.to_path_buf();
    let existing = loop {
        if probe.exists() {
            break probe;
        }
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
            _ => return None,
        }
    };

    let wide = Win32FileHandle::to_wide_path(&existing);
    let mut free_to_caller: u64 = 0;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_to_caller as *mut u64),
            None,
            None,
        )
        .ok()?;
    }
    Some(free_to_caller)
}

#[cfg(unix)]
fn available_space_for_path(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let existing = crate::io::disk::unix::nearest_existing(path)?;
    let cpath = CString::new(existing.as_os_str().as_bytes()).ok()?;
    let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut info) } != 0 {
        return None;
    }
    // Blocks available to an unprivileged caller, in fragment units.
    Some(info.f_bavail as u64 * info.f_frsize as u64)
}

/// Space the transfer needs at most, given what is already at the destination. Only consulted
/// when the plain total does not fit: files a policy will skip must not block the rest.
fn required_space(items: &[FileItem], policy: ConflictPolicy, renames_on_volume: bool) -> u64 {
    let mut growth: u64 = 0;
    let mut largest_replacement: u64 = 0;
    for item in items {
        if renames_on_volume && same_volume(&item.src_path, &item.dst_path) {
            continue;
        }
        match std::fs::metadata(&item.dst_path) {
            Ok(existing) => match policy {
                ConflictPolicy::Skip | ConflictPolicy::SkipAll => {}
                ConflictPolicy::AutoRename => growth += item.size,
                _ => {
                    // The old file stays until its replacement is complete.
                    growth += item.size.saturating_sub(existing.len());
                    largest_replacement = largest_replacement.max(item.size);
                }
            },
            Err(_) => growth += item.size,
        }
    }
    growth.saturating_add(largest_replacement)
}

/// True when both paths name the same drive letter or network share.
#[cfg(windows)]
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::path::{Component, Prefix};
    let key = |p: &Path| match p.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                Some((d as char).to_ascii_lowercase().to_string())
            }
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some(format!(
                r"\\{}\{}",
                server.to_string_lossy().to_lowercase(),
                share.to_string_lossy().to_lowercase()
            )),
            _ => None,
        },
        _ => None,
    };
    matches!((key(a), key(b)), (Some(x), Some(y)) if x == y)
}

/// True when both paths lie on the same mounted file system. A target that does not
/// exist yet is judged by its nearest existing parent.
#[cfg(unix)]
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| {
        crate::io::disk::unix::nearest_existing(p)
            .and_then(|existing| std::fs::metadata(existing).ok())
            .map(|m| m.dev())
    };
    matches!((dev(a), dev(b)), (Some(x), Some(y)) if x == y)
}

pub struct TransferCoordinator {
    config: TransferConfig,
    items: Vec<FileItem>,
    event_tx: mpsc::UnboundedSender<EngineEvent>,
    pause_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    skip_flag: Arc<AtomicBool>,
    skipped_ids: Option<Arc<std::sync::Mutex<std::collections::HashSet<u64>>>>,
    conflict_hook: Option<Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<ConflictResolutionChoice>>>>>,
    destination_dir: Option<std::path::PathBuf>,
    folder_plan: FolderPlan,
}

impl TransferCoordinator {
    pub fn new(
        config: TransferConfig,
        items: Vec<FileItem>,
        event_tx: mpsc::UnboundedSender<EngineEvent>,
        pause_flag: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        Self {
            config,
            items,
            event_tx,
            pause_flag,
            cancel_flag,
            skip_flag: Arc::new(AtomicBool::new(false)),
            skipped_ids: None,
            conflict_hook: None,
            destination_dir: None,
            folder_plan: FolderPlan::default(),
        }
    }

    pub fn set_skip_controls(
        &mut self,
        skip_flag: Arc<AtomicBool>,
        skipped_ids: Option<Arc<std::sync::Mutex<std::collections::HashSet<u64>>>>,
    ) {
        self.skip_flag = skip_flag;
        self.skipped_ids = skipped_ids;
    }

    pub fn set_conflict_hook(
        &mut self,
        hook: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<ConflictResolutionChoice>>>>,
    ) {
        self.conflict_hook = Some(hook);
    }

    pub fn set_destination_dir(&mut self, dest: std::path::PathBuf) {
        self.destination_dir = Some(dest);
    }

    /// Empty directories to create and, for a move, source trees to remove at the end.
    pub fn set_folder_plan(&mut self, plan: FolderPlan) {
        self.folder_plan = plan;
    }

    pub fn cleanup_cancelled_item(&self, dst_path: &Path) -> bool {
        crate::io::copier::cleanup_cancelled_empty_parents(
            dst_path,
            self.destination_dir.as_deref(),
        )
    }

    fn mark_remaining_canceled(&mut self, from_idx: usize) {
        for i in from_idx..self.items.len() {
            if self.items[i].status == FileItemStatus::Copying {
                self.items[i].status = FileItemStatus::Canceled;
            } else if self.items[i].status == FileItemStatus::Pending {
                self.items[i].status = FileItemStatus::Canceled;
                // Never delete Pending files - they were never written to by this transfer!
            }
        }
    }

    /// Executes the full batch transfer with smart skip & retry error recovery.
    pub async fn run(&mut self) -> Result<TransferStats> {
        let total_files = self.items.len();
        let total_bytes: u64 = self.items.iter().map(|i| i.size).sum();

        if self.destination_dir.is_none() {
            if let Some(first) = self.items.first() {
                let rel_components = first.relative_path.components().count();
                let mut inferred = first.dst_path.as_path();
                if rel_components > 0 {
                    for _ in 0..rel_components {
                        if let Some(p) = inferred.parent() {
                            inferred = p;
                        }
                    }
                } else if let Some(p) = inferred.parent() {
                    inferred = p;
                }
                self.destination_dir = Some(inferred.to_path_buf());
            }
        }

        if let Some(dest) = self.destination_dir.as_deref() {
            if let Some(available) = available_space_for_path(dest) {
                let required = if total_bytes > available {
                    required_space(
                        &self.items,
                        self.config.conflict_policy,
                        self.config.mode == TransferMode::Move,
                    )
                } else {
                    total_bytes
                };
                if required > available {
                    error!(
                        "Not enough free space on destination {:?}: required {}, available {}",
                        dest, required, available
                    );
                    let err = TransferError::DiskFull {
                        required,
                        available,
                    };
                    // The caller reports the returned error; an event here would show it twice.
                    return Err(err);
                }
            }
        }

        info!("TransferCoordinator::run starting: {} files, {} bytes", total_files, total_bytes);

        let _ = self.event_tx.send(EngineEvent::TransferStarted {
            total_files,
            total_bytes,
            items: self.items.clone(),
        });

        let stats = TransferStats {
            total_files,
            total_bytes,
            ..Default::default()
        };

        self.folder_plan.create_empty_dirs()?;

        let speed = Arc::new(parking_lot::Mutex::new(SpeedCalculator::new(3.0)));
        let worker = Arc::new(FileWorker {
            config: self.config.clone(),
            copier: FileCopier::new(self.config.buffer_size, self.config.direct_io),
            event_tx: self.event_tx.clone(),
            pause_flag: Arc::clone(&self.pause_flag),
            cancel_flag: Arc::clone(&self.cancel_flag),
            skip_flag: Arc::clone(&self.skip_flag),
            shadow_copies: Default::default(),
        });
        let mut small_files = SideBySide::new(Arc::clone(&worker));
        let mut run = Run { stats, speed, checksums: Vec::new() };

        for idx in 0..self.items.len() {
            if self.cancel_flag.load(Ordering::SeqCst) {
                info!("TransferCoordinator canceled before processing file idx {}", idx);
                self.settle_all(&mut small_files, &mut run);
                self.cleanup_cancelled_item(&self.items[idx].dst_path);
                self.mark_remaining_canceled(idx);
                let _ = self.event_tx.send(EngineEvent::TransferCanceled);
                return Err(TransferError::Canceled);
            }

            // Handle pause state between files before touching the next file
            while self.pause_flag.load(Ordering::Relaxed) {
                if self.cancel_flag.load(Ordering::SeqCst) {
                    info!("TransferCoordinator canceled while paused before processing file idx {}", idx);
                    self.settle_all(&mut small_files, &mut run);
                    self.cleanup_cancelled_item(&self.items[idx].dst_path);
                    self.mark_remaining_canceled(idx);
                    let _ = self.event_tx.send(EngineEvent::TransferCanceled);
                    return Err(TransferError::Canceled);
                }
                self.settle_ready(&mut small_files, &mut run);
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
            self.settle_ready(&mut small_files, &mut run);

            let is_skipped = {
                let id = self.items[idx].id;
                let in_set = if let Some(ref s_ids) = self.skipped_ids {
                    s_ids.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
                } else {
                    false
                };
                in_set || self.items[idx].status == FileItemStatus::Skipped
            };

            if is_skipped {
                let mut item = self.items[idx].clone();
                item.status = FileItemStatus::Skipped;
                self.items[idx] = item.clone();
                account_pre_copy_skip(&mut run.stats, item.size);
                let _ = self.event_tx.send(EngineEvent::FileSkipped {
                    item: item.clone(),
                    reason: "Skipped by user".to_string(),
                });
                let _ = self.event_tx.send(EngineEvent::ProgressUpdated(run.stats.clone()));
                continue;
            }

            let mut item = self.items[idx].clone();

            run.stats.current_file_name = item
                .src_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            run.stats.current_file_size = item.size;
            run.stats.current_file_transferred = 0;

            // Conflict resolution
            let resolution = loop {
                let resolution =
                    ConflictResolver::resolve(&item.src_path, &item.dst_path, self.config.conflict_policy);
                // Files from several folders can lead to the same name. What is under way there has to
                // have arrived first, or this one would replace it unasked. While the user is asked
                // nothing should be under way either: the numbers on the screen stand still then.
                let settled = match &resolution {
                    ConflictResolutionAction::ProceedRenamed(path) => {
                        !small_files.is_writing(path) && !small_files.is_writing(&item.dst_path)
                    }
                    ConflictResolutionAction::PromptNeeded => small_files.is_empty(),
                    _ => !small_files.is_writing(&item.dst_path),
                };
                if settled {
                    break resolution;
                }
                self.settle_all(&mut small_files, &mut run);
            };

            match resolution {
                ConflictResolutionAction::SkipFile => {
                    item.status = FileItemStatus::Skipped;
                    account_pre_copy_skip(&mut run.stats, item.size);
                    let _ = self.event_tx.send(EngineEvent::FileSkipped {
                        item: item.clone(),
                        reason: "Skipped by conflict resolution policy".to_string(),
                    });
                    self.items[idx] = item;
                    continue;
                }
                ConflictResolutionAction::ProceedRenamed(new_path) => {
                    item.dst_path = new_path;
                }
                ConflictResolutionAction::PromptNeeded => {
                    if let Some(ref conflict_hook) = self.conflict_hook {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        *conflict_hook.lock().await = Some(tx);

                        let src_meta = std::fs::metadata(&item.src_path).ok();
                        let dst_meta = std::fs::metadata(&item.dst_path).ok();
                        let src_size = src_meta.as_ref().map(|m| m.len()).unwrap_or(item.size);
                        let dst_size = dst_meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        let src_modified = src_meta
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let dst_modified = dst_meta
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);

                        let filename = item
                            .src_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();

                        let conflict_info = ConflictInfo {
                            file_id: item.id,
                            filename,
                            src_path: item.src_path.to_string_lossy().to_string(),
                            dst_path: item.dst_path.to_string_lossy().to_string(),
                            src_size,
                            dst_size,
                            src_modified,
                            dst_modified,
                        };

                        let _ = self.event_tx.send(EngineEvent::ConflictDetected(conflict_info));

                        // Wait for the user's answer or cancellation. There is deliberately no
                        // timeout: skipping the file while the user is away would leave the old
                        // version in place without anyone noticing.
                        let choice_res = tokio::select! {
                            res = rx => res.ok(),
                            _ = async {
                                loop {
                                    if self.cancel_flag.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            } => None,
                        };

                        if self.cancel_flag.load(Ordering::SeqCst) || choice_res.is_none() {
                            self.cleanup_cancelled_item(&item.dst_path);
                            item.status = FileItemStatus::Canceled;
                            self.items[idx] = item;
                            self.mark_remaining_canceled(idx + 1);
                            let _ = self.event_tx.send(EngineEvent::TransferCanceled);
                            return Err(TransferError::Canceled);
                        }

                        let choice = choice_res.unwrap();
                        if choice.apply_to_all {
                            match choice.action.as_str() {
                                "overwrite" => self.config.conflict_policy = ConflictPolicy::OverwriteAll,
                                "skip" => self.config.conflict_policy = ConflictPolicy::SkipAll,
                                "rename" => self.config.conflict_policy = ConflictPolicy::AutoRename,
                                "older" => self.config.conflict_policy = ConflictPolicy::OverwriteOlder,
                                _ => {}
                            }
                        }

                        match choice.action.as_str() {
                            "overwrite" => {
                                // Proceed overwrite
                            }
                            "skip" => {
                                item.status = FileItemStatus::Skipped;
                                account_pre_copy_skip(&mut run.stats, item.size);
                                let _ = self.event_tx.send(EngineEvent::FileSkipped {
                                    item: item.clone(),
                                    reason: "User skipped conflicting file".to_string(),
                                });
                                self.items[idx] = item;
                                continue;
                            }
                            "rename" => {
                                item.dst_path = ConflictResolver::generate_unique_path(&item.dst_path);
                            }
                            "older" => {
                                if src_modified > dst_modified {
                                    // Source is newer -> overwrite
                                } else {
                                    item.status = FileItemStatus::Skipped;
                                    account_pre_copy_skip(&mut run.stats, item.size);
                                    let _ = self.event_tx.send(EngineEvent::FileSkipped {
                                        item: item.clone(),
                                        reason: "Skipped: Target file is newer or same age".to_string(),
                                    });
                                    self.items[idx] = item;
                                    continue;
                                }
                            }
                            _ => {
                                item.dst_path = ConflictResolver::generate_unique_path(&item.dst_path);
                            }
                        }
                    } else {
                        item.dst_path = ConflictResolver::generate_unique_path(&item.dst_path);
                    }
                }
                ConflictResolutionAction::ProceedOverwrite => {}
            }

            // Probe the final path: conflict resolution may have renamed the destination.
            let had_difference = match std::fs::metadata(&item.dst_path).ok() {
                Some(ref dm) => {
                    let size_diff = dm.len() != item.size;
                    let time_diff = match (
                        std::fs::metadata(&item.src_path).ok().and_then(|m| m.modified().ok()),
                        dm.modified().ok(),
                    ) {
                        (Some(st), Some(dt)) => st != dt,
                        _ => true,
                    };
                    size_diff || time_diff
                }
                None => true,
            };

            item.status = FileItemStatus::Copying;
            self.items[idx].status = FileItemStatus::Copying;

            info!("Starting file transfer [{}/{}]: {} ({} bytes)", idx + 1, total_files, run.stats.current_file_name, item.size);

            let _ = self.event_tx.send(EngineEvent::FileStarted(item.clone()));
            let _ = self.event_tx.send(EngineEvent::FileProgress {
                id: item.id,
                transferred: 0,
                total: item.size,
            });
            let _ = self.event_tx.send(EngineEvent::ProgressUpdated(run.stats.clone()));

            // A move inside one volume is a rename: instant, and it needs no free space.
            if self.config.mode == TransferMode::Move && same_volume(&item.src_path, &item.dst_path) {
                if let Some(parent) = item.dst_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::rename(&item.src_path, &item.dst_path) {
                    Ok(()) => {
                        run.stats.transferred_bytes += item.size;
                        run.stats.current_file_transferred = item.size;
                        run.stats.completed_files += 1;
                        if run.stats.total_bytes > 0 {
                            run.stats.overall_percentage =
                                (run.stats.transferred_bytes as f32 / run.stats.total_bytes as f32) * 100.0;
                        }
                        item.status = FileItemStatus::Completed;
                        item.bytes_transferred = item.size;
                        info!("File moved by rename: {}", item.src_path.display());
                        let _ = self.event_tx.send(EngineEvent::FileCompleted(item.clone()));
                        self.items[idx] = item;
                        let _ = self.event_tx.send(EngineEvent::ProgressUpdated(run.stats.clone()));
                        continue;
                    }
                    // Mounted folders put another volume behind the same letter, and a locked
                    // file cannot be renamed; the regular copy handles both.
                    Err(e) => info!("Rename not possible for {:?}, copying instead: {}", item.src_path, e),
                }
            }

            // On its own a small file is followed like a large one.
            let has_company = !small_files.is_empty() || self.items.get(idx + 1).is_some_and(|next| small_files.takes(next));
            if has_company && small_files.takes(&item) {
                while small_files.is_full(&item) {
                    if let Some((index, finished)) = small_files.next_finished(true) {
                        self.settle(index, finished, &mut run, false);
                    }
                }
                small_files.start(idx, item, had_difference);
                continue;
            }

            // A large one has the disk for itself and is followed while it is copied.
            self.settle_all(&mut small_files, &mut run);
            let live = Live { stats: run.stats.clone(), speed: Arc::clone(&run.speed) };
            let finished = worker.transfer(item, had_difference, Some(&live));
            let canceled = matches!(finished.end, End::Canceled);
            self.settle(idx, finished, &mut run, true);
            if canceled {
                self.mark_remaining_canceled(idx + 1);
                let _ = self.event_tx.send(EngineEvent::TransferCanceled);
                return Err(TransferError::Canceled);
            }
        }
        self.settle_all(&mut small_files, &mut run);
        drop(small_files);
        let Run { mut stats, mut checksums, .. } = run;
        checksums.sort_by_key(|record| record.0);

        // Export checksum manifest file if requested
        if self.config.export_checksum_file && !checksums.is_empty() {
            if let Some(first_dst) = checksums.first().map(|r| &r.1) {
                if let Some(target_dir) = first_dst.parent() {
                    let ext = match self.config.hash_algorithm {
                        crate::hash::hasher::HashAlgorithm::Md5 => "md5",
                        crate::hash::hasher::HashAlgorithm::Sha1 => "sha1",
                        crate::hash::hasher::HashAlgorithm::Sha256 => "sha256",
                        _ => "hash",
                    };
                    let manifest_file = target_dir.join(format!("checksums.{}", ext));
                    let refs: Vec<(&Path, &str)> = checksums
                        .iter()
                        .map(|(_, p, h)| (p.as_path(), h.as_str()))
                        .collect();
                    if let Err(e) = HashVerifier::export_checksum_manifest(&manifest_file, &refs) {
                        error!("Failed to export checksum manifest to {:?}: {}", manifest_file, e);
                    }
                }
            }
        }

        if self.cancel_flag.load(Ordering::SeqCst) {
            info!("TransferCoordinator canceled at final check");
            self.mark_remaining_canceled(0);
            let _ = self.event_tx.send(EngineEvent::TransferCanceled);
            return Err(TransferError::Canceled);
        }

        if self.config.mode == TransferMode::Move {
            self.folder_plan.remove_emptied_sources();
        }
        if stats.total_bytes == 0 {
            stats.overall_percentage = 100.0;
        }

        info!("TransferCoordinator completed: completed={}, skipped={}, failed={}, total_transferred={}", stats.completed_files, stats.skipped_files, stats.failed_files, stats.transferred_bytes);
        let _ = self.event_tx.send(EngineEvent::TransferCompleted(stats.clone()));
        Ok(stats)
    }

    /// Takes in the result of a file. `live`: its bytes were reported while it was copied.
    fn settle(&mut self, index: usize, finished: Finished, run: &mut Run, live: bool) {
        let Finished { mut item, bytes, complete, end } = finished;
        let stats = &mut run.stats;
        if let Some(bytes) = bytes {
            stats.transferred_bytes += bytes;
            stats.current_file_transferred = bytes;
            let mut speed = run.speed.lock();
            if !live {
                speed.record_progress(stats.transferred_bytes);
            }
            update_speed(stats, &speed);
            let _ = self.event_tx.send(EngineEvent::FileProgress { id: item.id, transferred: bytes, total: item.size });
        }
        if complete && self.config.export_checksum_file {
            if let Some(hash) = &item.src_hash {
                run.checksums.push((index, item.dst_path.clone(), hash.clone()));
            }
        }
        let skipped = |item: &FileItem, reason: &str| EngineEvent::FileSkipped { item: item.clone(), reason: reason.to_string() };
        let event = match end {
            End::Completed => {
                item.status = FileItemStatus::Completed;
                stats.completed_files += 1;
                Some(EngineEvent::FileCompleted(item.clone()))
            }
            End::Failed(error) => {
                item.status = FileItemStatus::Failed;
                item.error_message = Some(error.clone());
                stats.failed_files += 1;
                Some(EngineEvent::FileFailed { item: item.clone(), error })
            }
            End::SkippedUncopied => {
                item.status = FileItemStatus::Skipped;
                account_pre_copy_skip(stats, item.size);
                Some(skipped(&item, "Skipped by user"))
            }
            End::SkippedCopied => {
                item.status = FileItemStatus::Skipped;
                stats.skipped_files += 1;
                Some(skipped(&item, "Skipped by user during verification"))
            }
            End::Canceled => {
                // The copier has removed its temporary file, and the original destination (if any)
                // was never touched, so only empty directories are reclaimed.
                item.status = FileItemStatus::Canceled;
                if bytes.is_none() {
                    self.cleanup_cancelled_item(&item.dst_path);
                }
                None
            }
        };
        self.items[index] = item;
        if let Some(event) = event {
            let _ = self.event_tx.send(event);
            let _ = self.event_tx.send(EngineEvent::ProgressUpdated(stats.clone()));
        }
    }

    /// Takes in what has ended meanwhile.
    fn settle_ready(&mut self, small_files: &mut SideBySide, run: &mut Run) {
        while let Some((index, finished)) = small_files.next_finished(false) {
            self.settle(index, finished, run, false);
        }
    }

    /// Waits until no small file is under way any more.
    fn settle_all(&mut self, small_files: &mut SideBySide, run: &mut Run) {
        while let Some((index, finished)) = small_files.next_finished(true) {
            self.settle(index, finished, run, false);
        }
    }

    /// Final state of every item (status, hashes, error, resolved destination path).
    pub fn items(&self) -> &[FileItem] {
        &self.items
    }

    /// Returns list of failed items for "Retry Failed Only" action.
    pub fn get_failed_items(&self) -> Vec<FileItem> {
        self.items
            .iter()
            .filter(|i| i.status == FileItemStatus::Failed)
            .cloned()
            .collect()
    }

    /// Failed and user-skipped items can both be retried by the Retry action.
    pub fn get_retryable_items(&self) -> Vec<FileItem> {
        self.items
            .iter()
            .filter(|i| i.status == FileItemStatus::Failed || i.status == FileItemStatus::Skipped)
            .cloned()
            .collect()
    }

    /// Returns list of skipped items.
    pub fn get_skipped_items(&self) -> Vec<FileItem> {
        self.items
            .iter()
            .filter(|i| i.status == FileItemStatus::Skipped)
            .cloned()
            .collect()
    }
}

/// What a transfer adds up while it runs.
struct Run {
    stats: TransferStats,
    speed: Arc<parking_lot::Mutex<SpeedCalculator>>,
    /// Position, target and checksum of the files that arrived.
    checksums: Vec<(usize, std::path::PathBuf, String)>,
}

/// A file skipped before any bytes were copied no longer counts toward progress totals.
fn account_pre_copy_skip(stats: &mut TransferStats, size: u64) {
    stats.skipped_files += 1;
    stats.total_files = stats.total_files.saturating_sub(1);
    stats.total_bytes = stats.total_bytes.saturating_sub(size);
    stats.overall_percentage = if stats.total_bytes == 0 {
        100.0
    } else {
        ((stats.transferred_bytes as f32 / stats.total_bytes as f32) * 100.0).min(100.0)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn item(id: u64, src: PathBuf, dst: PathBuf, size: u64) -> FileItem {
        let name = PathBuf::from(src.file_name().unwrap());
        FileItem::new(id, src, dst, name, size)
    }

    #[test]
    fn required_space_ignores_files_that_will_be_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing.bin");
        std::fs::write(&existing, vec![0u8; 100]).unwrap();
        let items = vec![
            item(1, PathBuf::from(r"Q:\existing.bin"), existing, 150),
            item(2, PathBuf::from(r"Q:\new.bin"), dir.path().join("new.bin"), 40),
        ];
        assert_eq!(required_space(&items, ConflictPolicy::SkipAll, false), 40);
        assert_eq!(required_space(&items, ConflictPolicy::AutoRename, false), 190);
        // Growth of the replaced file plus room for its replacement, plus the new file.
        assert_eq!(required_space(&items, ConflictPolicy::OverwriteAll, false), 50 + 40 + 150);
    }

    #[test]
    #[cfg(windows)]
    fn required_space_is_zero_for_moves_inside_a_volume() {
        let items = vec![item(1, PathBuf::from(r"C:\a\x"), PathBuf::from(r"c:\b\x"), 500)];
        assert_eq!(required_space(&items, ConflictPolicy::AskUser, true), 0);
        assert_eq!(required_space(&items, ConflictPolicy::AskUser, false), 500);
    }

    #[test]
    #[cfg(windows)]
    fn same_volume_compares_drives_and_shares() {
        assert!(same_volume(Path::new(r"C:\a"), Path::new(r"c:\b")));
        assert!(!same_volume(Path::new(r"C:\a"), Path::new(r"D:\a")));
        assert!(same_volume(Path::new(r"\\srv\share\a"), Path::new(r"\\SRV\Share\b")));
        assert!(!same_volume(Path::new(r"\\srv\one\a"), Path::new(r"\\srv\two\a")));
    }

}
