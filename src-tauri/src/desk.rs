//! The list of the detailed window: files the user puts together, or those of a transfer. Knows
//! folders, what is selected and what was taken out again, but nothing of how it is drawn.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use deepnode_core::engine::item::{FileItem, FileItemStatus};

use crate::CurrentTransferState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// Index into the folders.
    Folder(usize),
    /// Index into the files.
    File(usize),
    /// Index into the sources, as long as their files are not known.
    Source(usize),
}

/// A source folder with files in the list.
pub struct Folder {
    key: String,
    pub name: String,
    pub path: String,
    members: Vec<usize>,
}

/// How far the files of a folder are.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FolderState {
    pub files: usize,
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub running: bool,
    pub size: u64,
    pub copied: u64,
    pub selected: usize,
}

/// What a look at the transfer changed in the list.
#[derive(Debug, PartialEq)]
pub enum Change {
    /// Another transfer: also its sources and target are new.
    Transfer,
    List,
    Rows(Vec<usize>),
}

#[derive(Default)]
pub struct Desk {
    pub sources: Vec<String>,
    files: Vec<FileItem>,
    /// Source paths the user took out of the list.
    excluded: Vec<PathBuf>,
    /// Number of the transfer that was looked at last.
    seen: u64,
    /// The files are those of that transfer. Not so once the user changes the list.
    follows: bool,

    folders: Vec<Folder>,
    folder_of: Vec<Option<usize>>,
    row_of_folder: Vec<usize>,
    folded: HashSet<String>,
    rows: Vec<Row>,
    row_of: Vec<Option<usize>>,

    /// Ids of files, or indices of sources while no files are known.
    selected: HashSet<u64>,
    /// Where a selection with Shift starts.
    anchor: Option<u64>,
}

impl Desk {
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn files(&self) -> &[FileItem] {
        &self.files
    }

    pub fn folder(&self, index: usize) -> &Folder {
        &self.folders[index]
    }

    pub fn follows_transfer(&self) -> bool {
        self.follows
    }

    pub fn excluded(&self) -> &[PathBuf] {
        &self.excluded
    }

    /// Number of files, or of sources whose files are not known yet.
    pub fn count(&self) -> usize {
        if self.files.is_empty() { self.sources.len() } else { self.files.len() }
    }

    pub fn selected_count(&self) -> usize {
        self.selected.len()
    }

    pub fn selected_ids(&self) -> Vec<u64> {
        self.selected.iter().copied().collect()
    }

    pub fn can_retry(&self) -> bool {
        self.follows && self.files.iter().any(|f| matches!(f.status, FileItemStatus::Failed | FileItemStatus::Skipped))
    }

    pub fn is_folded(&self, folder: usize) -> bool {
        self.folded.contains(&self.folders[folder].key)
    }

    pub fn is_selected(&self, row: Row) -> bool {
        match row {
            Row::File(file) => self.selected.contains(&self.files[file].id),
            Row::Source(source) => self.selected.contains(&(source as u64)),
            Row::Folder(folder) => {
                let members = &self.folders[folder].members;
                members.iter().all(|&file| self.selected.contains(&self.files[file].id))
            }
        }
    }

    pub fn belongs_to_folder(&self, file: usize) -> bool {
        self.folder_of[file].is_some()
    }

    pub fn folder_state(&self, folder: usize) -> FolderState {
        let mut state = FolderState::default();
        for file in self.folders[folder].members.iter().map(|&file| &self.files[file]) {
            state.files += 1;
            state.size += file.size;
            state.selected += usize::from(self.selected.contains(&file.id));
            match file.status {
                FileItemStatus::Completed => {
                    state.completed += 1;
                    state.copied += file.size;
                }
                FileItemStatus::Copying | FileItemStatus::Verifying => {
                    state.running = true;
                    state.copied += file.bytes_transferred.min(file.size);
                }
                FileItemStatus::Failed => state.failed += 1,
                FileItemStatus::Skipped => state.skipped += 1,
                _ => {}
            }
        }
        state
    }

    /// Adds files and folders that are not listed yet. Their files have to be looked up then.
    pub fn add_sources(&mut self, paths: impl IntoIterator<Item = String>) {
        for path in paths {
            if !self.sources.contains(&path) {
                self.sources.push(path);
            }
        }
        self.excluded.clear();
    }

    /// Starts over with other sources.
    pub fn set_sources(&mut self, sources: Vec<String>) {
        self.clear();
        self.sources = sources;
        self.rebuild();
    }

    /// The files of the sources, as just found on the disk.
    pub fn set_preview(&mut self, files: Vec<FileItem>) {
        self.files = files;
        self.follows = false;
        self.forget_selection();
        self.rebuild();
    }

    /// For the next transfer, whose list this becomes.
    pub fn hand_over(&mut self) {
        (self.seen, self.follows) = (0, false);
        self.forget_selection();
    }

    pub fn clear(&mut self) {
        *self = Self { seen: self.seen, ..Self::default() };
    }

    /// Takes the selected rows out. Of a running transfer only the app can do that.
    pub fn remove_selected(&mut self) {
        if self.files.is_empty() {
            let mut index = 0;
            self.sources.retain(|_| {
                index += 1;
                !self.selected.contains(&(index - 1))
            });
            self.excluded.clear();
        } else {
            let selected = std::mem::take(&mut self.selected);
            let (removed, kept) = std::mem::take(&mut self.files).into_iter().partition(|f| selected.contains(&f.id));
            let removed: Vec<FileItem> = removed;
            self.files = kept;
            // The sources are searched again for the transfer, so it has to be told.
            self.excluded.extend(removed.into_iter().map(|f| f.src_path));
            self.follows = false;
            if self.files.is_empty() {
                self.clear();
            }
        }
        self.forget_selection();
        self.rebuild();
    }

    /// Brings the list in line with the transfer. `None` when there is nothing to show of it.
    pub fn follow(&mut self, transfer: &CurrentTransferState) -> Option<Change> {
        if transfer.number != self.seen {
            self.seen = transfer.number;
            self.follows = true;
            // Started from this very list, it stays until the files have been looked up.
            if self.sources != transfer.sources {
                self.sources = transfer.sources.clone();
                self.excluded.clear();
                self.files.clear();
                self.folded.clear();
            } else {
                for file in &mut self.files {
                    file.status = FileItemStatus::Pending;
                    file.bytes_transferred = 0;
                }
            }
            if !transfer.files.is_empty() {
                self.files = transfer.files.clone();
            }
            self.forget_selection();
            self.rebuild();
            return Some(Change::Transfer);
        }
        if !self.follows {
            return None;
        }
        if transfer.files.is_empty() && matches!(transfer.status.as_str(), "failed" | "canceled") {
            self.follows = false; // it could not start: the list is the user's again
            return Some(Change::List);
        }
        if transfer.files.is_empty() && transfer.status == "scanning" {
            return Some(Change::Rows(Vec::new()));
        }
        let same_files = self.files.len() == transfer.files.len()
            && self.files.first().map(|f| f.id) == transfer.files.first().map(|f| f.id)
            && self.files.last().map(|f| f.id) == transfer.files.last().map(|f| f.id);
        if !same_files {
            self.files = transfer.files.clone();
            let known: HashSet<u64> = self.files.iter().map(|f| f.id).collect();
            self.selected.retain(|id| known.contains(id));
            self.rebuild();
            return Some(Change::List);
        }
        let mut rows = Vec::new();
        for (index, (mine, theirs)) in self.files.iter_mut().zip(&transfer.files).enumerate() {
            if mine.status != theirs.status || mine.bytes_transferred != theirs.bytes_transferred {
                mine.clone_from(theirs);
                rows.extend(self.row_of[index]);
                rows.extend(self.folder_of[index].map(|folder| self.row_of_folder[folder]));
            }
        }
        rows.sort_unstable();
        rows.dedup();
        Some(Change::Rows(rows))
    }

    /// A click on a row that is not a folder. Returns nothing to redraw: selections concern all rows.
    pub fn press(&mut self, row: usize, ctrl: bool, shift: bool) {
        let Some(id) = self.rows.get(row).and_then(|&row| self.id_of(row)) else { return };
        if ctrl {
            self.toggle(id);
        } else if shift {
            self.select_to(row, id);
        } else {
            self.selected = HashSet::from([id]);
            self.anchor = Some(id);
        }
    }

    /// The box in front of a row.
    pub fn tick(&mut self, row: usize) {
        match self.rows.get(row) {
            Some(&Row::Folder(folder)) => {
                let all = self.is_selected(Row::Folder(folder));
                self.select_folder(folder, !all);
            }
            Some(&row) => {
                if let Some(id) = self.id_of(row) {
                    self.toggle(id);
                }
            }
            None => {}
        }
    }

    /// A right click selects the row, but keeps a selection that already contains it.
    pub fn select_for_menu(&mut self, row: usize) {
        match self.rows.get(row) {
            Some(&Row::Folder(folder)) => self.select_folder(folder, true),
            Some(&row) if !self.is_selected(row) => {
                if let Some(id) = self.id_of(row) {
                    self.selected = HashSet::from([id]);
                    self.anchor = Some(id);
                }
            }
            _ => {}
        }
    }

    pub fn fold(&mut self, row: usize) {
        if let Some(&Row::Folder(folder)) = self.rows.get(row) {
            let key = self.folders[folder].key.clone();
            if !self.folded.remove(&key) {
                self.folded.insert(key);
            }
            self.arrange();
        }
    }

    pub fn all_selected(&self) -> bool {
        self.count() > 0 && self.selected.len() == self.count()
    }

    pub fn select_all(&mut self) {
        self.selected = if self.files.is_empty() {
            (0..self.sources.len() as u64).collect()
        } else {
            self.files.iter().map(|f| f.id).collect()
        };
    }

    pub fn toggle_all(&mut self) {
        if self.all_selected() {
            self.selected.clear();
        } else {
            self.select_all();
        }
    }

    fn id_of(&self, row: Row) -> Option<u64> {
        match row {
            Row::File(file) => Some(self.files[file].id),
            Row::Source(source) => Some(source as u64),
            Row::Folder(_) => None,
        }
    }

    fn toggle(&mut self, id: u64) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        self.anchor = Some(id);
    }

    fn select_folder(&mut self, folder: usize, selected: bool) {
        for &file in &self.folders[folder].members {
            if selected {
                self.selected.insert(self.files[file].id);
            } else {
                self.selected.remove(&self.files[file].id);
            }
        }
    }

    /// Shift: everything visible between the last clicked row and this one.
    fn select_to(&mut self, row: usize, id: u64) {
        let start = self.anchor.and_then(|anchor| self.rows.iter().position(|&row| self.id_of(row) == Some(anchor)));
        let Some(start) = start else {
            self.selected = HashSet::from([id]);
            self.anchor = Some(id);
            return;
        };
        let range = start.min(row)..=start.max(row);
        self.selected = self.rows[range].iter().filter_map(|&row| self.id_of(row)).collect();
    }

    fn forget_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    /// Sorts the files into the source folders they come from; the innermost one counts.
    fn rebuild(&mut self) {
        #[cfg(windows)]
        const SEP: char = '\\';
        #[cfg(unix)]
        const SEP: char = '/';
        let mut found: HashMap<String, usize> = HashMap::new();
        let mut folders: Vec<Folder> = Vec::new();
        for source in &self.sources {
            let key = normalized(source);
            if !found.contains_key(&key) {
                found.insert(key.clone(), folders.len());
                folders.push(Folder { key, name: last_part(source).to_string(), path: source.clone(), members: Vec::new() });
            }
        }
        let mut folder_of = vec![None; self.files.len()];
        for (index, file) in self.files.iter().enumerate() {
            let path = normalized(&file.src_path.to_string_lossy());
            let mut above = path.as_str();
            while let Some((parent, _)) = above.rsplit_once(SEP) {
                if let Some(&folder) = found.get(parent) {
                    folders[folder].members.push(index);
                    folder_of[index] = Some(folder);
                    break;
                }
                above = parent;
            }
        }
        // Only those with files are shown.
        let mut moved = vec![None; folders.len()];
        let mut kept = Vec::new();
        for (index, folder) in folders.into_iter().enumerate() {
            if !folder.members.is_empty() {
                moved[index] = Some(kept.len());
                kept.push(folder);
            }
        }
        self.folders = kept;
        self.folder_of = folder_of.into_iter().map(|folder| folder.and_then(|folder: usize| moved[folder])).collect();
        self.arrange();
    }

    fn arrange(&mut self) {
        self.rows.clear();
        self.row_of_folder.clear();
        self.row_of = vec![None; self.files.len()];
        if self.files.is_empty() {
            self.rows.extend((0..self.sources.len()).map(Row::Source));
            return;
        }
        for (index, folder) in self.folders.iter().enumerate() {
            self.row_of_folder.push(self.rows.len());
            self.rows.push(Row::Folder(index));
            if !self.folded.contains(&folder.key) {
                for &file in &folder.members {
                    self.row_of[file] = Some(self.rows.len());
                    self.rows.push(Row::File(file));
                }
            }
        }
        for file in 0..self.files.len() {
            if self.folder_of[file].is_none() {
                self.row_of[file] = Some(self.rows.len());
                self.rows.push(Row::File(file));
            }
        }
    }
}

fn normalized(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    }
    #[cfg(target_os = "macos")]
    {
        path.trim_end_matches('/').to_lowercase()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        path.trim_end_matches('/').to_string()
    }
}

/// The name at the end of a path, also of `D:\` or `/`.
pub fn last_part(path: &str) -> &str {
    #[cfg(windows)]
    let name = path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next();
    #[cfg(unix)]
    let name = path.trim_end_matches('/').rsplit('/').next();
    match name {
        Some(name) if !name.is_empty() => name,
        _ => path,
    }
}

/// Where a file of the list ends up below the target folder.
pub fn target_of(file: &FileItem, destination: &str) -> PathBuf {
    if destination.is_empty() { PathBuf::new() } else { Path::new(destination).join(&file.relative_path) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: u64, path: &str) -> FileItem {
        let path = PathBuf::from(path);
        let name = PathBuf::from(path.file_name().unwrap());
        FileItem::new(id, path, PathBuf::new(), name, 100)
    }

    fn desk() -> Desk {
        let mut desk = Desk::default();
        #[cfg(windows)]
        {
            desk.add_sources([r"D:\Proje".into(), r"D:\Proje\kod".into(), r"C:\not.txt".into(), r"D:\Boş".into()]);
            desk.set_preview(vec![
                file(1, r"D:\Proje\a.txt"),
                file(2, r"d:\proje\KOD\b.rs"),
                file(3, r"C:\not.txt"),
                file(4, r"D:\Proje\alt\c.txt"),
            ]);
        }
        #[cfg(unix)]
        {
            desk.add_sources(["/Proje".into(), "/Proje/kod".into(), "/not.txt".into(), "/Boş".into()]);
            desk.set_preview(vec![
                file(1, "/Proje/a.txt"),
                file(2, "/Proje/kod/b.rs"),
                file(3, "/not.txt"),
                file(4, "/Proje/alt/c.txt"),
            ]);
        }
        desk
    }

    fn transfer(number: u64, status: &str, files: Vec<FileItem>, sources: &[&str]) -> CurrentTransferState {
        CurrentTransferState {
            number,
            status: status.into(),
            files,
            sources: sources.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn files_are_listed_below_the_innermost_source_folder() {
        let desk = desk();
        assert_eq!(
            desk.rows(),
            [Row::Folder(0), Row::File(0), Row::File(3), Row::Folder(1), Row::File(1), Row::File(2)]
        );
        assert_eq!((desk.folder(0).name.as_str(), desk.folder(1).name.as_str()), ("Proje", "kod"));
        assert_eq!(desk.count(), 4);
    }

    #[test]
    fn sources_are_listed_until_their_files_are_known() {
        let mut desk = Desk::default();
        desk.set_sources(vec![r"D:\a".into(), r"D:\b".into()]);
        assert_eq!(desk.rows(), [Row::Source(0), Row::Source(1)]);
        desk.press(0, false, false);
        desk.remove_selected();
        assert_eq!(desk.sources, [r"D:\b"]);
        assert_eq!(desk.selected_count(), 0);
    }

    #[test]
    fn clicks_select_like_in_explorer() {
        let mut desk = desk();
        desk.press(1, false, false);
        desk.press(5, false, true);
        assert_eq!(desk.selected_count(), 4, "Shift spans folders, whose own rows do not count");
        desk.press(2, true, false);
        assert!(!desk.is_selected(Row::File(3)));
        desk.press(4, false, false);
        assert_eq!(desk.selected_ids(), [2]);
        desk.press(0, false, false);
        assert_eq!(desk.selected_ids(), [2], "a click on a folder is not a selection");
    }

    #[test]
    fn a_folder_box_covers_all_its_files() {
        let mut desk = desk();
        desk.press(1, false, false);
        assert_eq!(desk.folder_state(0).selected, 1);
        desk.tick(0);
        assert!(desk.is_selected(Row::Folder(0)));
        desk.tick(0);
        assert_eq!(desk.selected_count(), 0);
        desk.toggle_all();
        assert!(desk.all_selected());
        desk.toggle_all();
        assert_eq!(desk.selected_count(), 0);
    }

    #[test]
    fn a_right_click_keeps_a_selection_that_contains_the_row() {
        let mut desk = desk();
        desk.press(1, false, false);
        desk.press(2, true, false);
        desk.select_for_menu(1);
        assert_eq!(desk.selected_count(), 2);
        desk.select_for_menu(5);
        assert_eq!(desk.selected_ids(), [3]);
    }

    #[test]
    fn a_folded_folder_hides_its_files_but_keeps_them_selected() {
        let mut desk = desk();
        desk.tick(0);
        desk.fold(0);
        assert_eq!(desk.rows(), [Row::Folder(0), Row::Folder(1), Row::File(1), Row::File(2)]);
        assert_eq!(desk.selected_count(), 2);
    }

    #[test]
    fn files_taken_out_are_left_out_of_the_transfer() {
        let mut desk = desk();
        desk.tick(0);
        desk.remove_selected();
        #[cfg(windows)]
        assert_eq!(desk.excluded(), [PathBuf::from(r"D:\Proje\a.txt"), PathBuf::from(r"D:\Proje\alt\c.txt")]);
        #[cfg(unix)]
        assert_eq!(desk.excluded(), [PathBuf::from("/Proje/a.txt"), PathBuf::from("/Proje/alt/c.txt")]);
        assert_eq!(desk.rows(), [Row::Folder(0), Row::File(0), Row::File(1)]);
        desk.toggle_all();
        desk.remove_selected();
        assert!(desk.rows().is_empty() && desk.sources.is_empty() && desk.excluded().is_empty());
    }

    #[test]
    fn only_rows_that_changed_are_redrawn() {
        let mut desk = Desk::default();
        let mut files = vec![file(1, "D:/Proje/a.txt"), file(2, "D:/Proje/b.txt"), file(3, "C:/c.txt")];
        let sources = ["D:/Proje", "C:/c.txt"];
        assert_eq!(desk.follow(&transfer(1, "transferring", files.clone(), &sources)), Some(Change::Transfer));
        assert_eq!(desk.follow(&transfer(1, "transferring", files.clone(), &sources)), Some(Change::Rows(vec![])));

        files[1].status = FileItemStatus::Copying;
        files[1].bytes_transferred = 40;
        assert_eq!(desk.follow(&transfer(1, "transferring", files.clone(), &sources)), Some(Change::Rows(vec![0, 2])));
        let state = desk.folder_state(0);
        assert_eq!((state.running, state.copied, state.size), (true, 40, 200));

        files.remove(0);
        assert_eq!(desk.follow(&transfer(1, "transferring", files.clone(), &sources)), Some(Change::List));
    }

    #[test]
    fn a_transfer_started_from_the_list_keeps_it_while_it_is_scanned() {
        let mut desk = desk();
        desk.tick(5);
        desk.remove_selected();
        let sources: Vec<String> = desk.sources.clone();
        let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
        assert_eq!(desk.follow(&transfer(1, "scanning", vec![], &sources)), Some(Change::Transfer));
        assert_eq!(desk.files().len(), 3);
        assert_eq!(desk.excluded().len(), 1, "still counts when the same list is copied again");
        // It could not start: the list is the user's again.
        assert_eq!(desk.follow(&transfer(1, "failed", vec![], &sources)), Some(Change::List));
        assert_eq!(desk.follow(&transfer(1, "failed", vec![], &sources)), None);
        assert_eq!(desk.files().len(), 3);
    }

    #[test]
    fn a_list_the_user_changed_no_longer_follows_the_finished_transfer() {
        let mut desk = Desk::default();
        let files = vec![file(1, r"C:\a.txt"), file(2, r"C:\b.txt")];
        desk.follow(&transfer(1, "completed", files.clone(), &[r"C:\a.txt", r"C:\b.txt"]));
        desk.press(0, false, false);
        desk.remove_selected();
        assert_eq!(desk.follow(&transfer(1, "completed", files.clone(), &[r"C:\a.txt", r"C:\b.txt"])), None);
        assert_eq!(desk.files().len(), 1);
        assert_eq!(desk.follow(&transfer(2, "scanning", vec![], &[r"C:\z.txt"])), Some(Change::Transfer));
        assert_eq!(desk.rows(), [Row::Source(0)]);
    }

    #[test]
    fn names_at_the_end_of_paths() {
        #[cfg(windows)]
        {
            assert_eq!(last_part(r"D:\Yedekler\proje\"), "proje");
            assert_eq!(last_part(r"D:\"), "D:");
        }
        assert_eq!(last_part("C:/a/b.txt"), "b.txt");
        assert_eq!(last_part(""), "");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn folders_differing_only_in_case_stay_apart() {
        let mut desk = Desk::default();
        desk.add_sources(["/home/me/Docs".into(), "/home/me/docs".into()]);
        desk.set_preview(vec![file(1, "/home/me/Docs/a.txt"), file(2, "/home/me/docs/b.txt")]);
        assert_eq!(desk.rows(), [Row::Folder(0), Row::File(0), Row::Folder(1), Row::File(1)]);
        assert_eq!((desk.folder(0).name.as_str(), desk.folder(1).name.as_str()), ("Docs", "docs"));
        desk.tick(0);
        desk.remove_selected();
        assert_eq!(desk.excluded(), [PathBuf::from("/home/me/Docs/a.txt")]);
        assert_eq!(desk.files().len(), 1);
        assert_eq!(desk.files()[0].id, 2);
    }

    #[cfg(unix)]
    #[test]
    fn backslashes_are_part_of_unix_names() {
        assert_eq!(last_part(r"/home/me/a\b.txt"), r"a\b.txt");
        assert_eq!(last_part(r"/home/me/dir\"), r"dir\");
        assert_eq!(last_part("/"), "/");

        let mut desk = Desk::default();
        desk.add_sources([r"/home/me/a\b".into()]);
        desk.set_preview(vec![file(1, r"/home/me/a\b/c\d.txt")]);
        assert_eq!(desk.rows(), [Row::Folder(0), Row::File(0)]);
        assert_eq!(desk.folder(0).name, r"a\b");
    }
}
