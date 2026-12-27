#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::tempdir;

use deepnode_core::conflict::policy::ConflictPolicy;
use deepnode_core::engine::config::{TransferConfig, TransferMode, VerifyMode};
use deepnode_core::engine::coordinator::TransferCoordinator;
use deepnode_core::engine::item::FileItem;
use deepnode_core::engine::scanner::{FileScanner, FolderPlan};
use deepnode_core::error::TransferError;
use deepnode_core::io::copier::FileCopier;
use deepnode_core::io::disk::DiskDetector;
use tokio::sync::mpsc;

async fn run(config: TransferConfig, items: Vec<FileItem>, plan: Option<FolderPlan>) -> deepnode_core::engine::stats::TransferStats {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let pause_flag = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let mut coordinator = TransferCoordinator::new(config, items, event_tx, pause_flag, cancel_flag);
    if let Some(plan) = plan {
        coordinator.set_folder_plan(plan);
    }
    let handle = tokio::spawn(async move { coordinator.run().await });
    while event_rx.recv().await.is_some() {}
    handle.await.unwrap().expect("transfer must succeed")
}

fn set_times(path: &std::path::Path, secs: i64, nanos: i64) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
    let times = [
        libc::timespec { tv_sec: secs, tv_nsec: nanos },
        libc::timespec { tv_sec: secs, tv_nsec: nanos },
    ];
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) }, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_keeps_bytes_times_and_permissions() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.bin");
    let dst = dir.path().join("dst.bin");
    let data: Vec<u8> = (0..70_000).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o640)).unwrap();
    set_times(&src, 1_600_000_000, 123_456_789);

    let config = TransferConfig {
        verify_mode: VerifyMode::Always,
        preserve_timestamps: true,
        preserve_attributes: true,
        ..Default::default()
    };
    let item = FileItem::new(1, src.clone(), dst.clone(), "dst.bin".into(), data.len() as u64);
    let stats = run(config, vec![item], None).await;
    assert_eq!((stats.completed_files, stats.failed_files), (1, 0));

    // Stat before reading: a read may refresh the access time (relatime).
    let src_meta = std::fs::symlink_metadata(&src).unwrap();
    let dst_meta = std::fs::symlink_metadata(&dst).unwrap();
    assert_eq!(dst_meta.mtime(), 1_600_000_000);
    assert_eq!(dst_meta.mtime_nsec(), 123_456_789);
    assert_eq!(dst_meta.atime(), src_meta.atime());
    assert_eq!(dst_meta.atime_nsec(), src_meta.atime_nsec());
    assert_eq!(dst_meta.permissions().mode() & 0o7777, 0o640);
    assert_eq!(std::fs::read(&dst).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symlinks_are_copied_as_links_even_dangling_or_looping() {
    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("tree");
    let dst_dir = dir.path().join("out");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("real.txt"), b"payload").unwrap();
    std::os::unix::fs::symlink("real.txt", src_dir.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("nowhere.txt", src_dir.join("dangling.txt")).unwrap();
    // A link back into the tree must not draw the scan into a loop.
    std::os::unix::fs::symlink(&src_dir, src_dir.join("loop")).unwrap();

    let (items, plan) = FileScanner::scan_with_folders(
        &[src_dir.to_string_lossy().into_owned()],
        &dst_dir,
    ).unwrap();
    let config = TransferConfig { verify_mode: VerifyMode::Always, ..Default::default() };
    let stats = run(config, items, Some(plan)).await;
    assert_eq!(stats.failed_files, 0);

    let out = dst_dir.join("tree");
    for name in ["link.txt", "dangling.txt", "loop"] {
        let copied = out.join(name);
        assert!(std::fs::symlink_metadata(&copied).unwrap().file_type().is_symlink(), "{name}");
        assert_eq!(std::fs::read_link(&copied).unwrap(), std::fs::read_link(src_dir.join(name)).unwrap());
    }
    assert_eq!(std::fs::read(out.join("real.txt")).unwrap(), b"payload");
    assert_eq!(std::fs::read(out.join("link.txt")).unwrap(), b"payload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_an_existing_target_leaves_no_partial_files() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.bin");
    let dst = dir.path().join("dst.bin");
    std::fs::write(&src, vec![1u8; 5000]).unwrap();
    std::fs::write(&dst, vec![2u8; 90_000]).unwrap();

    let config = TransferConfig {
        conflict_policy: ConflictPolicy::Overwrite,
        verify_mode: VerifyMode::Always,
        ..Default::default()
    };
    let item = FileItem::new(1, src.clone(), dst.clone(), "dst.bin".into(), 5000);
    let stats = run(config, vec![item], None).await;
    assert_eq!((stats.completed_files, stats.failed_files), (1, 0));
    assert_eq!(std::fs::read(&dst).unwrap(), vec![1u8; 5000]);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".dnpart-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn cancel_leaves_the_existing_target_untouched() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.bin");
    let dst = dir.path().join("dst.bin");
    std::fs::write(&src, vec![7u8; 16 << 20]).unwrap();
    std::fs::write(&dst, b"the old version").unwrap();

    let pause = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_in_cb = Arc::clone(&cancel);
    let copier = FileCopier::new(1 << 20, false);
    let result = copier.copy_file(&src, &dst, None, pause, cancel, move |copied| {
        if copied > 0 {
            cancel_in_cb.store(true, Ordering::SeqCst);
        }
    });
    assert!(matches!(result, Err(TransferError::Canceled)));
    assert_eq!(std::fs::read(&dst).unwrap(), b"the old version");
    let leftovers: Vec<_> = std::fs::read_dir(dir.path()).unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".dnpart-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn paths_on_one_disk_share_their_medium() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a.bin");
    let b = dir.path().join("b.bin");
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    let medium_a = DiskDetector::medium(&a);
    assert_eq!(medium_a, DiskDetector::medium(&b));
    // A target that does not exist yet is judged by its nearest existing parent.
    let missing = dir.path().join("not/there/yet.bin");
    assert_eq!(DiskDetector::medium(&missing), medium_a);
    assert!(medium_a.may_be_same(&DiskDetector::medium(&b)));
}

/// A file with spaces around its name, a link that leads nowhere and a pipe.
fn odd_tree(root: &std::path::Path) -> std::path::PathBuf {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join(" name "), b"x").unwrap();
    std::os::unix::fs::symlink("nowhere", tree.join("link")).unwrap();
    let pipe = std::ffi::CString::new(tree.join("pipe").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    tree
}

async fn transfer_tree(tree: &std::path::Path, out: &std::path::Path, mode: TransferMode) -> (usize, usize) {
    let (items, plan) = FileScanner::scan_with_folders(&[tree.to_string_lossy().into_owned()], out).unwrap();
    assert_eq!(items.len(), 3);
    let config = TransferConfig { mode, conflict_policy: ConflictPolicy::OverwriteAll, ..Default::default() };
    let stats = run(config, items, Some(plan)).await;
    assert_eq!(std::fs::read_link(out.join("tree/link")).unwrap().to_str(), Some("nowhere"));
    assert_eq!(std::fs::read(out.join("tree/ name ")).unwrap(), b"x");
    (stats.completed_files, stats.failed_files)
}

#[tokio::test]
async fn a_pipe_is_refused_and_the_rest_arrives() {
    let dir = tempdir().unwrap();
    let tree = odd_tree(dir.path());
    assert_eq!(transfer_tree(&tree, &dir.path().join("out"), TransferMode::Copy).await, (2, 1));
}

/// To another file system, where a rename is not enough.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn a_move_to_another_disk_takes_the_originals_away() {
    let (dir, other) = (tempdir().unwrap(), tempfile::tempdir_in("/dev/shm").unwrap());
    let tree = odd_tree(dir.path());
    let device = |path: &std::path::Path| std::fs::metadata(path).unwrap().dev();
    assert_ne!(device(dir.path()), device(other.path()));

    assert_eq!(transfer_tree(&tree, other.path(), TransferMode::Move).await, (2, 1));
    assert!(!tree.join(" name ").exists() && std::fs::symlink_metadata(tree.join("link")).is_err());
    assert!(std::fs::symlink_metadata(tree.join("pipe")).is_ok(), "what was not copied stays");
}
