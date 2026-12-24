//! The settings the native windows need: language, the choice window's memory and how transfers
//! run. They live in `%APPDATA%\DeepNodeCopy\settings.json`, which every process of the app reads
//! and writes. Older versions kept them in the web UI's browser storage.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The two answers of the choice window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Explorer,
    DeepnodeCopy,
}

/// How transfers run. The values are the ones the web UI's selection lists use.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TransferSettings {
    pub on_finish: String,
    pub conflict_policy: String,
    pub verify_mode: String,
    pub hash_algorithm: String,
    pub direct_io: bool,
}

impl Default for TransferSettings {
    fn default() -> Self {
        Self {
            on_finish: "do_nothing".into(),
            conflict_policy: "ask".into(),
            verify_mode: "always".into(),
            hash_algorithm: "xxhash3".into(),
            direct_io: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// `None` until the web UI has stored the user's language.
    pub language: Option<String>,
    /// Preselect `last_choice` instead of DeepNode Copy.
    pub remember: bool,
    pub last_choice: Option<Choice>,
    /// `None` until the web UI has carried over what older versions stored.
    pub transfer: Option<TransferSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { language: None, remember: true, last_choice: None, transfer: None }
    }
}

impl Settings {
    pub fn preselected(&self) -> Choice {
        self.last_choice.filter(|_| self.remember).unwrap_or(Choice::DeepnodeCopy)
    }
}

pub fn path() -> PathBuf {
    std::env::var("APPDATA")
        .map(|a| PathBuf::from(a).join("DeepNodeCopy"))
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("settings.json")
}

/// `None` when nothing (readable) was stored yet.
pub fn load(path: &Path) -> Option<Settings> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Changes the stored settings, or the defaults when there are none.
pub fn update(path: &Path, change: impl FnOnce(&mut Settings)) -> std::io::Result<Settings> {
    let stored = load(path);
    let mut settings = stored.clone().unwrap_or_default();
    change(&mut settings);
    if stored.as_ref() != Some(&settings) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Renamed into place, so the other process never reads a half-written file.
        let temporary = path.with_extension(format!("{}.new", std::process::id()));
        std::fs::write(&temporary, serde_json::to_vec_pretty(&settings)?)?;
        std::fs::rename(&temporary, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })?;
    }
    Ok(settings)
}

impl Settings {
    /// Stores the web UI's language. The first time, the other values carry over what older
    /// versions kept in the browser storage; answers given since then win.
    pub fn sync_with_web_ui(
        &mut self,
        language: String,
        remember: bool,
        last_choice: Option<Choice>,
        transfer: TransferSettings,
    ) {
        if self.language.is_none() {
            self.remember &= remember;
            self.last_choice = self.last_choice.or(last_choice);
        }
        self.language = Some(language);
        self.transfer.get_or_insert(transfer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_changes_survive_and_keep_the_rest() {
        let dir = std::env::temp_dir().join(format!("deepnode_settings_{}", uuid::Uuid::new_v4()));
        let file = dir.join("settings.json");
        assert_eq!(load(&file), None);

        update(&file, |s| s.sync_with_web_ui("de".into(), false, None, Default::default())).unwrap();
        let last = update(&file, |s| s.last_choice = Some(Choice::Explorer)).unwrap();

        assert_eq!(
            last,
            Settings {
                language: Some("de".into()),
                remember: false,
                last_choice: Some(Choice::Explorer),
                transfer: Some(TransferSettings::default()),
            }
        );
        assert_eq!(load(&file), Some(last));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn browser_storage_counts_only_the_first_time() {
        // The choice window was used before the web UI ran for the first time.
        let mut settings = Settings { last_choice: Some(Choice::Explorer), ..Default::default() };
        let old = TransferSettings { conflict_policy: "older".into(), direct_io: true, ..Default::default() };
        settings.sync_with_web_ui("en".into(), false, Some(Choice::DeepnodeCopy), old.clone());
        assert_eq!((settings.remember, settings.last_choice), (false, Some(Choice::Explorer)));
        assert_eq!(settings.transfer, Some(old));

        // Changed by the user, while the browser storage still holds the old values.
        settings.remember = true;
        let new = TransferSettings { conflict_policy: "skip".into(), ..Default::default() };
        settings.transfer = Some(new.clone());
        settings.sync_with_web_ui("fr".into(), false, None, TransferSettings::default());
        assert_eq!((settings.remember, settings.language.as_deref()), (true, Some("fr")));
        assert_eq!(settings.transfer, Some(new));
    }

    #[test]
    fn choice_is_preselected_only_when_remembered() {
        let mut settings = Settings { last_choice: Some(Choice::Explorer), ..Default::default() };
        assert_eq!(settings.preselected(), Choice::Explorer);
        settings.remember = false;
        assert_eq!(settings.preselected(), Choice::DeepnodeCopy);
        assert_eq!(Settings::default().preselected(), Choice::DeepnodeCopy);
    }

    #[test]
    fn choice_names_match_the_web_ui() {
        assert_eq!(serde_json::to_string(&Choice::DeepnodeCopy).unwrap(), "\"deepnode-copy\"");
        assert_eq!(serde_json::to_string(&Choice::Explorer).unwrap(), "\"explorer\"");
    }
}
