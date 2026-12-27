//! The file, folder and save dialogs of the desktop, through the portal on Linux. The parent
//! window is not passed on: the portal places dialogs itself.

/// `None` from the dialog means the user canceled, as on Windows an empty list.
pub fn pick_files(_parent: Option<isize>) -> Result<Vec<String>, String> {
    let paths = rfd::FileDialog::new().pick_files().unwrap_or_default();
    Ok(paths.into_iter().map(|path| path.to_string_lossy().into_owned()).collect())
}

pub fn pick_folder(_parent: Option<isize>) -> Result<Option<String>, String> {
    Ok(rfd::FileDialog::new().pick_folder().map(|path| path.to_string_lossy().into_owned()))
}

/// Asks where to save a file, starting in the user's downloads. `None` when the user cancels.
pub fn save_file(_parent: Option<isize>, name: &str, extension: &str) -> Result<Option<String>, String> {
    let mut dialog = rfd::FileDialog::new()
        .add_filter(&extension.to_uppercase(), &[extension])
        .set_file_name(name);
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        let downloads = home.join("Downloads");
        dialog = dialog.set_directory(if downloads.is_dir() { downloads } else { home });
    }
    Ok(dialog.save_file().map(|path| path.to_string_lossy().into_owned()))
}
