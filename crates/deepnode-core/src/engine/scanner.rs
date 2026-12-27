use std::path::{Path, PathBuf};
use crate::engine::item::FileItem;
use crate::error::Result;
use crate::util::{
    clean_path_str, is_deepnode_temp_list, resolve_star_path, sanitize_path, StarPathResolution,
};

pub struct FileScanner;

/// A source directory and the directory it maps to under the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPair {
    pub src: PathBuf,
    pub dst: PathBuf,
}

/// Directory work of a transfer that the file list cannot express.
#[derive(Debug, Clone, Default)]
pub struct FolderPlan {
    /// Directories given as sources; a move removes their emptied trees at the end.
    pub roots: Vec<FolderPair>,
    /// Directories without any content, which no copied file would create.
    pub empty: Vec<FolderPair>,
}

impl FolderPlan {
    /// Whether the transfer has directories to create even without any files.
    pub fn creates_folders(&self) -> bool {
        !self.empty.is_empty()
    }

    /// Creates the empty directories at the destination.
    pub fn create_empty_dirs(&self) -> Result<()> {
        for pair in &self.empty {
            std::fs::create_dir_all(&pair.dst).map_err(|e| {
                crate::error::TransferError::Io(format!(
                    "Failed to create directory {:?}: {}", pair.dst, e
                ))
            })?;
        }
        Ok(())
    }

    /// Removes the source directories a move has emptied. A directory survives when it still
    /// holds anything (failed, skipped or excluded files, links) or has no counterpart at the
    /// destination.
    pub fn remove_emptied_sources(&self) {
        for pair in &self.roots {
            if !same_path(&pair.src, &pair.dst) {
                remove_empty_tree(&pair.src, &pair.dst);
            }
        }
    }
}

fn remove_empty_tree(src: &Path, dst: &Path) {
    let is_real_dir = std::fs::symlink_metadata(src)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_real_dir {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(src) {
        for entry in entries.flatten() {
            remove_empty_tree(&entry.path(), &dst.join(entry.file_name()));
        }
    }
    let is_empty = std::fs::read_dir(src).map(|mut d| d.next().is_none()).unwrap_or(false);
    if !is_empty || !dst.is_dir() {
        return;
    }
    // Folders with a custom icon carry READONLY, which blocks their removal.
    if let Ok(metadata) = std::fs::metadata(src) {
        let mut perms = metadata.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(src, perms);
        }
    }
    // remove_dir only ever deletes an empty directory.
    if let Err(e) = std::fs::remove_dir(src) {
        tracing::warn!("Could not remove emptied source directory {:?}: {}", src, e);
    }
}

impl FileScanner {
    /// Scans source items (which can be files, directories, or a "*listfile.txt" file)
    /// and constructs the list of FileItems relative to destination directory.
    /// Nothing is written to the destination; use `scan_with_folders` to also learn about
    /// empty directories.
    pub fn scan(sources: &[String], destination: &Path) -> Result<Vec<FileItem>> {
        Self::scan_with_folders(sources, destination).map(|(items, _)| items)
    }

    /// Like `scan`, also returning the directory work the transfer has to do.
    pub fn scan_with_folders(
        sources: &[String],
        destination: &Path,
    ) -> Result<(Vec<FileItem>, FolderPlan)> {
        let mut plan = FolderPlan::default();
        let clean_dest = sanitize_path(destination);
        let mut items = Vec::new();
        let mut id_counter: u64 = 1;

        for src_str in sources {
            let clean_src = clean_path_str(src_str);
            if clean_src.is_empty() {
                continue;
            }

            // Check if this is a file list pointer or an XYplorer *"<curitem>" source
            if let Some(stripped) = clean_src.strip_prefix('*') {
                let list_path = sanitize_path(stripped);
                match resolve_star_path(&list_path) {
                    StarPathResolution::FileList(files_in_list) => {
                        for item_path in files_in_list {
                            let path = sanitize_path(&item_path);
                            if !source_exists(&path) {
                                return Err(crate::error::TransferError::Io(format!(
                                    "Source file in list not found: {:?}", path
                                )));
                            }
                            Self::collect_path(&path, &clean_dest, &mut items, &mut plan, &mut id_counter)?;
                        }
                        if is_deepnode_temp_list(&list_path) {
                            let _ = std::fs::remove_file(&list_path);
                        }
                        continue;
                    }
                    StarPathResolution::SingleSource(path) => {
                        Self::collect_path(&path, &clean_dest, &mut items, &mut plan, &mut id_counter)?;
                        continue;
                    }
                    StarPathResolution::NotFound(path) => {
                        return Err(crate::error::TransferError::Io(format!(
                            "Source path or file list not found: {:?}", path
                        )));
                    }
                }
            }

            let path = sanitize_path(&clean_src);
            if !source_exists(&path) {
                return Err(crate::error::TransferError::Io(format!(
                    "Source path does not exist: {:?}", path
                )));
            }
            Self::collect_path(&path, &clean_dest, &mut items, &mut plan, &mut id_counter)?;
        }

        Ok((items, plan))
    }

    fn collect_path(
        src: &Path,
        destination: &Path,
        items: &mut Vec<FileItem>,
        plan: &mut FolderPlan,
        id_counter: &mut u64,
    ) -> Result<()> {
        let clean_src = sanitize_path(src);
        if !source_exists(&clean_src) {
            return Err(crate::error::TransferError::Io(format!(
                "Source path does not exist: {:?}", clean_src
            )));
        }

        // A link is one item of its own, even a dangling one: size 0, copied as a link.
        #[cfg(unix)]
        if std::fs::symlink_metadata(&clean_src).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            let filename = clean_src.file_name().unwrap_or_default();
            let dst_file = destination.join(filename);
            if same_path(&dst_file, &clean_src) {
                return Err(crate::error::TransferError::InvalidPath(format!(
                    "Kaynak ve hedef aynı dosya: {:?}",
                    clean_src
                )));
            }
            items.push(FileItem::new(
                *id_counter,
                clean_src.clone(),
                dst_file,
                PathBuf::from(filename),
                0,
            ));
            *id_counter += 1;
            return Ok(());
        }

        if clean_src.is_file() {
            let filename = clean_src.file_name().unwrap_or_default();
            let dst_file = destination.join(filename);
            if same_path(&dst_file, &clean_src) {
                return Err(crate::error::TransferError::InvalidPath(format!(
                    "Kaynak ve hedef aynı dosya: {:?}",
                    clean_src
                )));
            }
            let size = clean_src.metadata().map(|m| m.len()).map_err(|e| {
                crate::error::TransferError::Io(format!(
                    "Failed to read metadata for {:?}: {}", clean_src, e
                ))
            })?;

            items.push(FileItem::new(
                *id_counter,
                clean_src.clone(),
                dst_file,
                PathBuf::from(filename),
                size,
            ));
            *id_counter += 1;
        } else if clean_src.is_dir() {
            if is_same_or_within(destination, &clean_src) {
                return Err(crate::error::TransferError::InvalidPath(format!(
                    "Hedef klasör kaynak klasörün içinde olamaz: {:?} -> {:?}",
                    clean_src, destination
                )));
            }

            let dir_name = clean_src.file_name().unwrap_or_default();
            plan.roots.push(FolderPair {
                src: clean_src.clone(),
                dst: destination.join(dir_name),
            });

            for entry_res in walkdir::WalkDir::new(&clean_src) {
                let entry = entry_res.map_err(|e| {
                    crate::error::TransferError::Io(format!(
                        "Failed to scan source directory {:?}: {}",
                        e.path().map(|p| p.to_path_buf()).unwrap_or_else(|| clean_src.clone()),
                        e
                    ))
                })?;
                let entry_path = entry.path();
                // Links inside the tree are copied as links; walkdir never follows them,
                // so even a loop cannot draw the scan in. Pipes, sockets and devices are listed as
                // well: the copier refuses them, and the user sees what was left out.
                #[cfg(unix)]
                if !entry.file_type().is_file() && !entry.file_type().is_dir() {
                    if let Ok(rel) = entry_path.strip_prefix(&clean_src) {
                        let rel_with_dir = std::path::Path::new(dir_name).join(rel);
                        items.push(FileItem::new(
                            *id_counter,
                            entry_path.to_path_buf(),
                            destination.join(&rel_with_dir),
                            rel_with_dir,
                            0,
                        ));
                        *id_counter += 1;
                    }
                    continue;
                }
                if entry_path.is_file() {
                    if let Ok(rel) = entry_path.strip_prefix(&clean_src) {
                        let rel_with_dir = std::path::Path::new(dir_name).join(rel);
                        let dst_file = destination.join(&rel_with_dir);
                        let size = entry_path.metadata().map(|m| m.len()).map_err(|e| {
                            crate::error::TransferError::Io(format!(
                                "Failed to read metadata for {:?}: {}", entry_path, e
                            ))
                        })?;

                        items.push(FileItem::new(
                            *id_counter,
                            entry_path.to_path_buf(),
                            dst_file,
                            rel_with_dir,
                            size,
                        ));
                        *id_counter += 1;
                    }
                } else if entry_path.is_dir() {
                    let is_empty = std::fs::read_dir(entry_path).map(|mut d| d.next().is_none()).unwrap_or(false);
                    if is_empty {
                        if let Ok(rel) = entry_path.strip_prefix(&clean_src) {
                            plan.empty.push(FolderPair {
                                src: entry_path.to_path_buf(),
                                dst: destination.join(dir_name).join(rel),
                            });
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

/// A dangling link still exists as a link on unix; Windows keeps its plain check.
fn source_exists(path: &Path) -> bool {
    #[cfg(unix)]
    { std::fs::symlink_metadata(path).is_ok() }
    #[cfg(windows)]
    { path.exists() }
}

#[cfg(windows)]
fn normalize_for_compare(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut s = absolute
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase();
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

/// Only '/' separates; the root itself stays "/". A Mac takes names that differ in case for one.
#[cfg(unix)]
fn normalize_for_compare(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut s = absolute.to_string_lossy().into_owned();
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if cfg!(target_os = "macos") { s.to_lowercase() } else { s }
}

fn same_path(a: &Path, b: &Path) -> bool {
    normalize_for_compare(a) == normalize_for_compare(b)
}

fn is_same_or_within(child: &Path, parent: &Path) -> bool {
    let child = normalize_for_compare(child);
    let parent = normalize_for_compare(parent);
    child == parent || child.starts_with(&format!("{}{}", parent, std::path::MAIN_SEPARATOR))
}
