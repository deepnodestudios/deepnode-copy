//! The settings: language, the choice window's memory and how transfers run. They live in
//! `settings.json` inside the data folder of the system, which every process of the app reads and
//! writes. Versions up to 0.3.7 kept them in the browser storage of their web page.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The two answers of the choice window.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Explorer,
    DeepnodeCopy,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

/// How transfers run. The values are those of the older versions; the settings page lists them.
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

impl TransferSettings {
    /// Name of the method that verifies the files, `None` when none does.
    pub fn verified_by(&self) -> Option<&'static str> {
        (self.verify_mode != "never").then(|| HASH_METHODS[self.hash_index()].1)
    }

    pub fn hash_index(&self) -> usize {
        HASH_METHODS.iter().position(|(value, _)| *value == self.hash_algorithm).unwrap_or(0)
    }
}

/// The methods as they are stored and as they are shown.
pub const HASH_METHODS: [(&str, &str); 5] = [
    ("xxhash3", "xxHash3-64"),
    ("xxhash128", "xxHash3-128"),
    ("blake3", "BLAKE3"),
    ("sha256", "SHA-256"),
    ("md5", "MD5"),
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// `None` until the user has chosen one: the language of the system.
    pub language: Option<String>,
    /// Go on with `last_choice` without asking. Off until the user wants it: the choice window does
    /// not appear any more then.
    pub remember: bool,
    pub last_choice: Option<Choice>,
    /// Colours of the windows; `None`: like the other windows of the system.
    pub theme: Option<Theme>,
    /// `None` until the user has changed one, or those of an older version were carried over.
    pub transfer: Option<TransferSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { language: None, remember: false, last_choice: None, theme: None, transfer: None }
    }
}

impl Settings {
    #[cfg_attr(unix, allow(dead_code))]
    pub fn preselected(&self) -> Choice {
        self.last_choice.filter(|_| self.remember).unwrap_or(Choice::DeepnodeCopy)
    }

    /// The answer that needs no question. `named` when the user picked DeepNode Copy in a menu: then
    /// Explorer is not what they want without being asked.
    pub fn settled(&self, named: bool) -> Option<Choice> {
        self.last_choice.filter(|&choice| self.remember && !(named && choice == Choice::Explorer))
    }

    /// Which program starts without a question; `None` brings the choice window back.
    pub fn settle(&mut self, choice: Option<Choice>) {
        self.remember = choice.is_some();
        self.last_choice = choice.or(self.last_choice);
    }

    pub fn is_dark(&self) -> bool {
        self.theme.map_or_else(system_is_dark, |theme| theme == Theme::Dark)
    }
}

/// The colours the user has chosen in Windows for its apps.
#[cfg(windows)]
fn system_is_dark() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let (mut light, mut size) = (0u32, 4u32);
    let key = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let (value, target) = (w!("AppsUseLightTheme"), &mut light as *mut u32 as *mut _);
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key, value, RRF_RT_REG_DWORD, None, Some(target), Some(&mut size))
    };
    read.is_err() || light == 0
}

/// What Slint reports for the system scheme; dark while it is unknown.
#[cfg(unix)]
fn system_is_dark() -> bool {
    SYSTEM_DARK.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(unix)]
static SYSTEM_DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Takes the scheme of the system from a shown window, so `is_dark` can follow it. True if it changed.
#[cfg(unix)]
pub fn observe_color_scheme(window: &slint::Window) -> bool {
    use slint::private_unstable_api::re_exports::{ColorScheme, WindowInner};
    let scheme = WindowInner::from_pub(window).context().color_scheme(None);
    let dark = !matches!(scheme, ColorScheme::Light);
    SYSTEM_DARK.swap(dark, std::sync::atomic::Ordering::Relaxed) != dark
}

pub fn path() -> PathBuf {
    crate::data_folder().join("settings.json")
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
    /// Takes on what an older version kept in the browser storage. What was chosen since then wins.
    #[cfg_attr(unix, allow(dead_code))]
    pub fn carry_over(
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
        self.language.get_or_insert(language);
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

        update(&file, |s| s.carry_over("de".into(), false, None, Default::default())).unwrap();
        let last = update(&file, |s| s.last_choice = Some(Choice::Explorer)).unwrap();

        assert_eq!(
            last,
            Settings {
                language: Some("de".into()),
                remember: false,
                last_choice: Some(Choice::Explorer),
                theme: None,
                transfer: Some(TransferSettings::default()),
            }
        );
        assert_eq!(load(&file), Some(last));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn browser_storage_counts_only_the_first_time() {
        // The choice window was used before anything was carried over.
        let mut settings = Settings { last_choice: Some(Choice::Explorer), ..Default::default() };
        let old = TransferSettings { conflict_policy: "older".into(), direct_io: true, ..Default::default() };
        settings.carry_over("en".into(), false, Some(Choice::DeepnodeCopy), old.clone());
        assert_eq!((settings.remember, settings.last_choice), (false, Some(Choice::Explorer)));
        assert_eq!(settings.transfer, Some(old));

        // Changed by the user, while the browser storage still holds the old values.
        settings.remember = true;
        let new = TransferSettings { conflict_policy: "skip".into(), ..Default::default() };
        settings.transfer = Some(new.clone());
        settings.carry_over("fr".into(), false, None, TransferSettings::default());
        assert_eq!((settings.remember, settings.language.as_deref()), (true, Some("en")));
        assert_eq!(settings.transfer, Some(new));
    }

    #[test]
    fn choice_is_preselected_only_when_remembered() {
        let mut settings = Settings { last_choice: Some(Choice::Explorer), remember: true, ..Default::default() };
        assert_eq!(settings.preselected(), Choice::Explorer);
        settings.remember = false;
        assert_eq!(settings.preselected(), Choice::DeepnodeCopy);
        assert_eq!(Settings::default().preselected(), Choice::DeepnodeCopy);
    }

    #[test]
    fn nothing_is_asked_once_the_choice_is_remembered() {
        let with = |remember, last_choice| Settings { remember, last_choice, ..Default::default() };
        let (ours, explorer) = (Some(Choice::DeepnodeCopy), Some(Choice::Explorer));
        assert_eq!(with(true, ours).settled(false), ours);
        assert_eq!(with(true, explorer).settled(false), explorer);
        assert_eq!(with(true, None).settled(false), None, "nothing was chosen yet");
        assert_eq!(with(false, ours).settled(false), None);
        assert_eq!(with(true, explorer).settled(true), None, "the menu says DeepNode Copy");
        assert_eq!(Settings { last_choice: ours, ..Default::default() }.settled(false), None, "off by default");

        let mut settings = with(true, ours);
        settings.settle(explorer);
        assert_eq!(settings.settled(false), explorer);
        settings.settle(None);
        assert_eq!((settings.settled(false), settings.last_choice), (None, explorer));
    }

    #[test]
    fn a_chosen_theme_wins_over_windows() {
        let with = |theme| Settings { theme: Some(theme), ..Default::default() }.is_dark();
        assert_eq!((with(Theme::Dark), with(Theme::Light)), (true, false));
        assert_eq!(serde_json::to_string(&Theme::Light).unwrap(), "\"light\"");
    }

    #[test]
    fn the_method_is_named_only_when_it_is_used() {
        let with = |mode: &str, hash: &str| {
            TransferSettings { verify_mode: mode.into(), hash_algorithm: hash.into(), ..Default::default() }.verified_by()
        };
        assert_eq!(with("always", "blake3"), Some("BLAKE3"));
        assert_eq!(with("ondifference", "unknown"), Some("xxHash3-64"));
        assert_eq!(with("never", "blake3"), None);
    }

    #[test]
    fn choice_names_match_the_older_versions() {
        assert_eq!(serde_json::to_string(&Choice::DeepnodeCopy).unwrap(), "\"deepnode-copy\"");
        assert_eq!(serde_json::to_string(&Choice::Explorer).unwrap(), "\"explorer\"");
    }
}
