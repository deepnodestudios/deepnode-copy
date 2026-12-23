//! What the native choice window shares with the web UI: the language and the remembered choice.
//! Both processes read and write `%APPDATA%\DeepNodeCopy\popup.json`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The two answers of the choice window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Explorer,
    DeepnodeCopy,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PopupSettings {
    /// `None` until the web UI has stored the user's language.
    pub language: Option<String>,
    /// Preselect `last_choice` instead of DeepNode Copy.
    pub remember: bool,
    pub last_choice: Option<Choice>,
}

impl Default for PopupSettings {
    fn default() -> Self {
        Self { language: None, remember: true, last_choice: None }
    }
}

impl PopupSettings {
    pub fn preselected(&self) -> Choice {
        self.last_choice.filter(|_| self.remember).unwrap_or(Choice::DeepnodeCopy)
    }
}

pub fn path() -> PathBuf {
    std::env::var("APPDATA")
        .map(|a| PathBuf::from(a).join("DeepNodeCopy"))
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("popup.json")
}

/// `None` when nothing (readable) was stored yet.
pub fn load(path: &Path) -> Option<PopupSettings> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Changes the stored settings, or the defaults when there are none.
pub fn update(path: &Path, change: impl FnOnce(&mut PopupSettings)) -> std::io::Result<PopupSettings> {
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

impl PopupSettings {
    /// Stores the web UI's language. The first time, `remember` and `last_choice` carry over what
    /// older versions kept in the browser storage; answers given since then win.
    pub fn sync_with_web_ui(&mut self, language: String, remember: bool, last_choice: Option<Choice>) {
        if self.language.is_none() {
            self.remember &= remember;
            self.last_choice = self.last_choice.or(last_choice);
        }
        self.language = Some(language);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_changes_survive_and_keep_the_rest() {
        let dir = std::env::temp_dir().join(format!("deepnode_popup_{}", uuid::Uuid::new_v4()));
        let file = dir.join("popup.json");
        assert_eq!(load(&file), None);

        update(&file, |s| s.sync_with_web_ui("de".into(), false, None)).unwrap();
        let last = update(&file, |s| s.last_choice = Some(Choice::Explorer)).unwrap();

        assert_eq!(
            last,
            PopupSettings { language: Some("de".into()), remember: false, last_choice: Some(Choice::Explorer) }
        );
        assert_eq!(load(&file), Some(last));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn browser_storage_counts_only_the_first_time() {
        // The choice window was used before the web UI ran for the first time.
        let mut settings = PopupSettings { last_choice: Some(Choice::Explorer), ..Default::default() };
        settings.sync_with_web_ui("en".into(), false, Some(Choice::DeepnodeCopy));
        assert_eq!((settings.remember, settings.last_choice), (false, Some(Choice::Explorer)));

        settings.remember = true; // changed by the user
        settings.sync_with_web_ui("fr".into(), false, None);
        assert_eq!((settings.remember, settings.language.as_deref()), (true, Some("fr")));
    }

    #[test]
    fn choice_is_preselected_only_when_remembered() {
        let mut settings = PopupSettings { last_choice: Some(Choice::Explorer), ..Default::default() };
        assert_eq!(settings.preselected(), Choice::Explorer);
        settings.remember = false;
        assert_eq!(settings.preselected(), Choice::DeepnodeCopy);
        assert_eq!(PopupSettings::default().preselected(), Choice::DeepnodeCopy);
    }

    #[test]
    fn choice_names_match_the_web_ui() {
        assert_eq!(serde_json::to_string(&Choice::DeepnodeCopy).unwrap(), "\"deepnode-copy\"");
        assert_eq!(serde_json::to_string(&Choice::Explorer).unwrap(), "\"explorer\"");
    }
}
