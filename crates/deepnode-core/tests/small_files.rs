//! Small files are copied side by side. Nothing else about them may change.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use deepnode_core::conflict::policy::ConflictPolicy;
use deepnode_core::engine::config::TransferConfig;
use deepnode_core::engine::coordinator::TransferCoordinator;
use deepnode_core::engine::events::EngineEvent;
use deepnode_core::engine::item::{FileItem, FileItemStatus};
use deepnode_core::engine::stats::TransferStats;
use deepnode_core::error::{Result, TransferError};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

struct Setup {
    dir: tempfile::TempDir,
    items: Vec<FileItem>,
    config: TransferConfig,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl Setup {
    fn new() -> Self {
        let config = TransferConfig { conflict_policy: ConflictPolicy::AutoRename, use_vss_for_locked: false, ..Default::default() };
        let flag = || Arc::new(AtomicBool::new(false));
        Self { dir: tempfile::tempdir().unwrap(), items: Vec::new(), config, pause: flag(), cancel: flag() }
    }

    fn target(&self) -> PathBuf {
        self.dir.path().join("target")
    }

    /// A source file, to be copied to `to` below the target.
    fn file(&mut self, from: &str, to: &str, content: &[u8]) {
        let source = self.dir.path().join("source").join(from);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, content).unwrap();
        let id = self.items.len() as u64 + 1;
        self.items.push(FileItem::new(id, source, self.target().join(to), to.into(), content.len() as u64));
    }

    fn files(&mut self, count: usize) {
        for i in 0..count {
            self.file(&format!("{}/{i}.txt", i % 7), &format!("{}/{i}.txt", i % 7), format!("content {i}").as_bytes());
        }
    }

    fn start(&self) -> (TransferCoordinator, UnboundedReceiver<EngineEvent>) {
        let (events, received) = unbounded_channel();
        let mut coordinator = TransferCoordinator::new(
            self.config.clone(), self.items.clone(), events, self.pause.clone(), self.cancel.clone(),
        );
        coordinator.set_destination_dir(self.target());
        (coordinator, received)
    }

    fn run(&self) -> (Result<TransferStats>, Vec<FileItem>, Vec<EngineEvent>) {
        let (mut coordinator, mut received) = self.start();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let result = runtime.block_on(coordinator.run());
        let items = coordinator.items().to_vec();
        drop(coordinator);
        (result, items, std::iter::from_fn(|| received.try_recv().ok()).collect())
    }
}

fn found(dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir).into_iter().flatten().filter(|e| e.file_type().is_file()).map(|e| e.into_path()).collect()
}

#[test]
fn several_small_files_are_on_their_way_at_once() {
    let mut setup = Setup::new();
    setup.files(30);
    let (_, _, events) = setup.run();
    let first_done = events.iter().position(|e| matches!(e, EngineEvent::FileCompleted(_))).unwrap();
    let started = events[..first_done].iter().filter(|e| matches!(e, EngineEvent::FileStarted(_))).count();
    assert!(started >= 2, "{started} started before the first was done");
}

#[test]
fn every_small_file_arrives_verified_and_is_counted_once() {
    let mut setup = Setup::new();
    setup.files(200);
    setup.file("empty", "empty", b"");
    let (stats, items, events) = setup.run();
    let stats = stats.unwrap();
    let bytes: u64 = setup.items.iter().map(|i| i.size).sum();
    assert_eq!((stats.completed_files, stats.failed_files, stats.skipped_files), (201, 0, 0));
    assert_eq!((stats.transferred_bytes, stats.total_bytes, stats.overall_percentage), (bytes, bytes, 100.0));
    for (item, original) in items.iter().zip(&setup.items) {
        assert_eq!((item.id, item.status), (original.id, FileItemStatus::Completed));
        assert_eq!(std::fs::read(&item.dst_path).unwrap(), std::fs::read(&item.src_path).unwrap());
        assert!(item.size == 0 || (item.dst_hash.is_some() && item.dst_hash == item.src_hash), "{item:?}");
        let (a, b) = (item.src_path.metadata().unwrap(), item.dst_path.metadata().unwrap());
        assert_eq!(a.modified().unwrap(), b.modified().unwrap());
    }
    assert_eq!(found(&setup.target()).len(), 201, "no temporary file is left");
    let mut per_file: HashMap<u64, (u32, u32)> = HashMap::new();
    let mut last_bytes = 0;
    for event in &events {
        match event {
            EngineEvent::FileStarted(item) => per_file.entry(item.id).or_default().0 += 1,
            EngineEvent::FileCompleted(item) => per_file.entry(item.id).or_default().1 += 1,
            EngineEvent::ProgressUpdated(stats) => {
                assert!(stats.transferred_bytes >= last_bytes, "progress never goes back");
                last_bytes = stats.transferred_bytes;
            }
            _ => {}
        }
    }
    assert!(per_file.len() == 201 && per_file.values().all(|n| *n == (1, 1)));
}

#[test]
fn files_of_the_same_name_do_not_overwrite_each_other() {
    let mut setup = Setup::new();
    for i in 0..40 {
        let name = if i % 2 == 0 { "photo.jpg" } else { "PHOTO.JPG" };
        setup.file(&format!("card {i}/photo.jpg"), name, format!("photo {i}").as_bytes());
    }
    let (stats, _, _) = setup.run();
    assert_eq!(stats.unwrap().completed_files, 40);
    let mut contents: Vec<String> = found(&setup.target()).iter().map(|f| std::fs::read_to_string(f).unwrap()).collect();
    contents.sort();
    contents.dedup();
    assert_eq!(contents.len(), 40, "every photo is still there");
}

#[test]
fn an_existing_file_is_skipped_also_when_it_arrived_just_now() {
    let mut setup = Setup::new();
    setup.config.conflict_policy = ConflictPolicy::SkipAll;
    for i in 0..20 {
        setup.file(&format!("{i}/a.txt"), "a.txt", format!("version {i}").as_bytes());
    }
    let (stats, _, _) = setup.run();
    let stats = stats.unwrap();
    assert_eq!((stats.completed_files, stats.skipped_files), (1, 19));
    assert_eq!(std::fs::read_to_string(setup.target().join("a.txt")).unwrap(), "version 0");
}

#[test]
#[cfg(windows)]
fn one_locked_file_does_not_stop_the_others() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut setup = Setup::new();
    setup.config.retry_count = 1;
    setup.files(50);
    let _locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&setup.items[20].src_path).unwrap();
    let (stats, items, events) = setup.run();
    let stats = stats.unwrap();
    assert_eq!((stats.completed_files, stats.failed_files), (49, 1));
    assert_eq!(items[20].status, FileItemStatus::Failed);
    assert!(items[20].error_message.is_some());
    assert_eq!(events.iter().filter(|e| matches!(e, EngineEvent::FileFailed { .. })).count(), 1);
    assert_eq!(found(&setup.target()).len(), 49);
}

#[test]
fn canceling_leaves_whole_files_only() {
    let mut setup = Setup::new();
    setup.files(600);
    let (mut coordinator, mut received) = setup.start();
    let cancel = setup.cancel.clone();
    let watcher = std::thread::spawn(move || {
        let mut done = 0;
        while let Some(event) = received.blocking_recv() {
            done += matches!(event, EngineEvent::FileCompleted(_)) as u32;
            if done == 60 {
                cancel.store(true, Ordering::SeqCst);
            }
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert!(matches!(runtime.block_on(coordinator.run()), Err(TransferError::Canceled)));
    let items = coordinator.items().to_vec();
    drop(coordinator);
    watcher.join().unwrap();

    let completed = items.iter().filter(|i| i.status == FileItemStatus::Completed).count();
    assert!((60..600).contains(&completed), "{completed}");
    assert!(items.iter().all(|i| matches!(i.status, FileItemStatus::Completed | FileItemStatus::Canceled)));
    for file in found(&setup.target()) {
        let source = setup.dir.path().join("source").join(file.strip_prefix(setup.target()).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(source).unwrap(), "{file:?}");
    }
}

#[test]
fn a_pause_holds_all_of_them() {
    let mut setup = Setup::new();
    setup.files(400);
    let (mut coordinator, mut received) = setup.start();
    let (pause, target) = (setup.pause.clone(), setup.target());
    let watcher = std::thread::spawn(move || {
        let mut done = 0;
        while let Some(event) = received.blocking_recv() {
            done += matches!(event, EngineEvent::FileCompleted(_)) as u32;
            if done == 40 {
                pause.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(400)); // what is under way ends
                let before = found(&target).len();
                std::thread::sleep(std::time::Duration::from_millis(400));
                assert_eq!(found(&target).len(), before);
                assert!(before < 400);
                pause.store(false, Ordering::SeqCst);
                done += 1;
            }
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert_eq!(runtime.block_on(coordinator.run()).unwrap().completed_files, 400);
    drop(coordinator);
    watcher.join().unwrap();
}

#[test]
fn files_taken_off_the_list_meanwhile_are_left_out() {
    let mut setup = Setup::new();
    setup.files(60);
    let (mut coordinator, _received) = setup.start();
    let taken: std::collections::HashSet<u64> = (31..=60).collect();
    coordinator.set_skip_controls(Arc::new(AtomicBool::new(false)), Some(Arc::new(Mutex::new(taken))));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let stats = runtime.block_on(coordinator.run()).unwrap();
    assert_eq!((stats.completed_files, stats.skipped_files, stats.overall_percentage), (30, 30, 100.0));
    assert_eq!(found(&setup.target()).len(), 30);
}

#[test]
fn a_large_file_between_small_ones_is_copied_alone() {
    let mut setup = Setup::new();
    setup.files(20);
    setup.file("large.bin", "large.bin", &vec![7u8; 20 << 20]);
    let (from, count) = (setup.items.len(), 20);
    for i in 0..count {
        setup.file(&format!("after/{i}.txt"), &format!("after/{i}.txt"), b"x");
    }
    let (stats, _, events) = setup.run();
    assert_eq!(stats.unwrap().completed_files, 41);
    let large = from as u64;
    let at = |wanted: &dyn Fn(&EngineEvent) -> bool| events.iter().position(wanted).unwrap();
    let started = at(&|e| matches!(e, EngineEvent::FileStarted(i) if i.id == large));
    let completed = at(&|e| matches!(e, EngineEvent::FileCompleted(i) if i.id == large));
    assert!(events[..started].iter().filter(|e| matches!(e, EngineEvent::FileCompleted(_))).count() <= 20);
    let others = events[started..completed].iter().filter(|e| matches!(e, EngineEvent::FileStarted(i) if i.id != large));
    assert_eq!(others.count(), 0);
    assert!(events[started..completed].iter().any(|e| matches!(e, EngineEvent::FileProgress { transferred, total, .. } if transferred < total)));
}
