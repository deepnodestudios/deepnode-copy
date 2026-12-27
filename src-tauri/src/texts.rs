//! The texts of the native windows, in the user's language, and the fonts that can show them.

use crate::settings::Settings;

/// The texts that exist in all languages, taken from `texts.json` at build time.
#[cfg_attr(unix, allow(dead_code))]
pub struct Strings {
    pub code: &'static str,
    pub native_name: &'static str,
    pub app_title: &'static str,
    pub copy: &'static str,
    pub move_files: &'static str,
    pub selected_items: &'static str,
    pub cancel: &'static str,
    pub status_failed: &'static str,
    pub status_ready: &'static str,
    pub always_on_top: &'static str,
    pub close: &'static str,
    pub pause: &'static str,
    pub resume: &'static str,
    pub seconds: &'static str,
    pub minutes: &'static str,
    pub hours: &'static str,
    pub about: &'static str,
    pub version: &'static str,
    pub check_updates: &'static str,
    pub checking_updates: &'static str,
    pub up_to_date: &'static str,
    pub update_available: &'static str,
    pub download_install: &'static str,
    pub downloading: &'static str,
    pub install_started: &'static str,
    pub update_error: &'static str,
    pub retry_download: &'static str,
}
include!(concat!(env!("OUT_DIR"), "/texts.rs"));
include!(concat!(env!("OUT_DIR"), "/translations.rs"));

/// All languages, in the order the settings list them.
pub fn all() -> &'static [Strings] {
    LANGUAGES
}

/// A text of the app. Turkish and English stand where it is used; the English one is also its key in
/// `translations.json`, which has the other languages. A test looks for texts that are missing there.
pub fn either<'a>(language: &str, turkish: &'a str, english: &'a str) -> &'a str {
    if language == "tr" {
        return turkish;
    }
    let column = TRANSLATED.iter().position(|&code| code == language);
    let row = TRANSLATIONS.binary_search_by(|(key, _)| (*key).cmp(english));
    match (column, row) {
        (Some(column), Ok(row)) => TRANSLATIONS[row].1[column],
        _ => english,
    }
}

/// A sentence with a number in it, in place of `{n}`.
pub fn counted(language: &str, count: usize, turkish: &str, one: &str, more: &str) -> String {
    either(language, turkish, if count == 1 { one } else { more }).replace("{n}", &count.to_string())
}

/// Facts in a row. Between Arabic words, numbers and units need marks to stay together and in order.
pub fn listed(language: &str, facts: &[String]) -> String {
    if language != "ar" {
        return facts.join(", ");
    }
    let is_latin = |fact: &String| !fact.chars().any(|c| ('\u{0600}'..='\u{06ff}').contains(&c));
    let facts = facts.iter().map(|fact| if is_latin(fact) { format!("\u{200e}{fact}\u{200e}") } else { fact.clone() });
    facts.collect::<Vec<_>>().join("\u{200f}، ")
}

/// What went wrong, in the user's language. The parts of the app that do the work report it in Turkish
/// or English, mostly with a path or the words of Windows behind it; those stay as they are.
pub fn error_text(language: &str, error: &str) -> String {
    let mut text = error.to_string();
    for (turkish, english) in ERRORS {
        for known in [turkish, english] {
            if text.contains(known) {
                text = text.replace(known, either(language, turkish, english));
                break;
            }
        }
    }
    text
}

/// Longer ones before those they contain.
const ERRORS: &[(&str, &str)] = &[
    ("Dosya veya klasör bulunamadı", "File or folder not found"),
    ("Kayıt defteri hatası", "Registry error"),
    ("Aktif bir aktarım zaten devam ediyor", "Another transfer is already running"),
    ("Hedef yol bir dosya olamaz, geçerli bir klasör olmalıdır", "The target must be a folder, not a file"),
    ("Geçersiz hedef klasör yolu", "Invalid target folder"),
    ("Kaynak dosya veya klasör belirtilmedi", "No source file or folder was given"),
    ("Geçersiz kaynak yolu", "Invalid source path"),
    ("Geçerli hiçbir kaynak dosya veya klasör bulunamadı", "None of the source files or folders could be found"),
    ("Kuyruktaki tüm dosyalar listeden çıkarıldı", "All files were removed from the list"),
    ("Aktarım iptal edildi", "The transfer was canceled"),
    ("Yeniden denenecek dosya yok", "There are no files to retry"),
    ("Güncelleme kurulmadı, dijital imzası eksik ya da bozuk", "The update was not installed, its digital signature is missing or damaged"),
    ("GitHub'a bağlanılamadı", "Could not connect to GitHub"),
    ("GitHub yanıt vermedi", "GitHub did not respond"),
    ("Zaten devam eden bir güncelleme indirme işlemi var", "An update is already being downloaded"),
    ("Güncelleme dosyası bulunamadı", "The update file was not found"),
    ("Kurulum başlatılamadı", "The installer could not be started"),
    ("Geçmiş şu anda açılamıyor", "The history is not available right now"),
    ("Windows Gezgini işlemi iptal edildi", "The operation was canceled in Windows Explorer"),
    ("Windows Gezgini hatası", "Windows Explorer error"),
    ("Kaynak ve hedef aynı dosya", "Source and target are the same file"),
    ("Hedef klasör kaynak klasörün içinde olamaz", "The target folder can't be inside the source folder"),
    ("Hedef FAT32 ise tek dosya 4 GB'ı geçemez (exFAT veya NTFS gerekir)", "On a FAT32 drive a file can't be larger than 4 GB (exFAT or NTFS is needed)"),
    ("Kopyalandı ancak meta veriler korunamadığı için kaynak silinmedi", "Copied, but the original was kept because some file properties could not be copied"),
    ("ADS sağlama yazılamadı", "The checksum could not be saved with the file"),
    ("ADS kopyalanamadı", "The additional data of the file could not be copied"),
    ("ACL kopyalanamadı", "The permissions could not be copied"),
    ("Zaman damgası kopyalanamadı", "The file dates could not be copied"),
    ("Öznitelikler kopyalanamadı", "The file attributes could not be copied"),
    ("Dosya veya klasör yolu boş olamaz", "The path is empty"),
    ("Yol geçersiz kontrol karakterleri içeriyor", "The path contains invalid characters"),
    ("Aygıt veya rezerve edilmiş yol kullanılamaz", "This path is reserved by Windows"),
    ("Dosya başka bir program tarafından kullanılıyor", "File is locked by another process (sharing violation)"),
    ("Kopya, orijinaliyle aynı değil", "Integrity verification failed for"),
    ("Hedef diskte yeterli yer yok", "Target disk is full"),
    ("Kaynak bulunamadı", "Source path does not exist"),
    ("Geçersiz yol", "Invalid path"),
];

/// How the language writes a day.
pub fn day_format(language: &str) -> &'static str {
    match language {
        "en" => "%-m/%-d/%Y",
        "de" => "%-d.%-m.%Y",
        "tr" | "ru" | "uk" | "pl" => "%d.%m.%Y",
        "nl" => "%d-%m-%Y",
        "sv" | "ko" => "%Y-%m-%d",
        "ja" | "zh-CN" | "zh-TW" => "%Y/%m/%d",
        _ => "%d/%m/%Y",
    }
}

/// The language the user picked in the app, or the one the system is shown in.
pub fn for_user(settings: &Settings) -> (&'static str, &'static Strings) {
    texts_for(settings.language.clone().or_else(system_language).as_deref())
}

/// The texts of a language by its code.
pub fn of(language: &str) -> &'static Strings {
    texts_for(Some(language)).1
}

/// Latin texts use `latin`; the scripts below need a font that has them. The automatic fallback
/// picks a Japanese font for every Chinese character and leaves out the simplified ones.
pub fn font_for<'a>(text: &str, language: &str, latin: &'a str) -> &'a str {
    // On unix the system font covers every script; an empty name lets Slint pick it.
    #[cfg(unix)]
    {
        let _ = (text, language, latin);
        ""
    }
    #[cfg(windows)]
    {
        let has = |range: std::ops::RangeInclusive<char>| text.chars().any(|c| range.contains(&c));
        if has('\u{3040}'..='\u{30ff}') {
            "Yu Gothic UI"
        } else if has('\u{ac00}'..='\u{d7af}') {
            "Malgun Gothic"
        } else if has('\u{3400}'..='\u{9fff}') {
            match language {
                "ja" => "Yu Gothic UI",
                "zh-TW" => "Microsoft JhengHei UI",
                _ => "Microsoft YaHei UI",
            }
        } else if has('\u{0900}'..='\u{097f}') {
            "Nirmala UI"
        } else {
            latin
        }
    }
}

/// Cascadia Code comes with Windows 11, Consolas with every Windows.
pub fn mono_font() -> &'static str {
    #[cfg(windows)]
    {
        let windows = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default();
        if windows.join(r"Fonts\CascadiaCode.ttf").exists() {
            "Cascadia Code"
        } else {
            "Consolas"
        }
    }
    #[cfg(target_os = "macos")]
    {
        "Menlo"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "monospace"
    }
}

/// The user's Windows display language, such as `de-DE`.
#[cfg(windows)]
fn system_language() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut length) = (0u32, 0u32);
    unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR::null(), &mut length).ok()?;
        let mut names = vec![0u16; length as usize];
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR(names.as_mut_ptr()), &mut length).ok()?;
        names.split(|&c| c == 0).next().map(String::from_utf16_lossy)
    }
}

/// Programs opened from the Finder get no locale variables.
#[cfg(target_os = "macos")]
fn system_language() -> Option<String> {
    sys_locale::get_locale()
}

/// The language of the locale, such as `tr-TR` from `tr_TR.UTF-8`.
#[cfg(all(unix, not(target_os = "macos")))]
fn system_language() -> Option<String> {
    let name = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))?;
    let name = name.split(['.', '@']).next()?.replace('_', "-");
    (!name.is_empty() && name != "C" && name != "POSIX").then_some(name)
}

/// The supported language closest to `wanted`; English when there is none.
fn texts_for(wanted: Option<&str>) -> (&'static str, &'static Strings) {
    let wanted = wanted.unwrap_or_default();
    let base = wanted.split('-').next().unwrap_or_default();
    let supported = match base {
        "zh" if ["TW", "HK", "MO", "Hant"].iter().any(|region| wanted.contains(region)) => "zh-TW",
        "zh" => "zh-CN",
        other => other,
    };
    let find = |code: &str| LANGUAGES.iter().find(|strings| strings.code == code);
    let strings = find(supported).or_else(|| find("en")).expect("English is always there");
    (strings.code, strings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_language_maps_to_a_supported_one() {
        let language = |wanted| texts_for(wanted).0;
        assert_eq!(language(Some("de-DE")), "de");
        assert_eq!(language(Some("en")), "en");
        assert_eq!(language(Some("zh-Hant-HK")), "zh-TW");
        assert_eq!(language(Some("zh-CN")), "zh-CN");
        assert_eq!(language(Some("tr-TR")), "tr");
        assert_eq!(language(Some("fi-FI")), "en");
        assert_eq!(language(None), "en");
    }

    #[test]
    fn every_language_has_its_texts() {
        assert_eq!(LANGUAGES.len(), 20);
        let (_, turkish) = texts_for(Some("tr"));
        assert_eq!((turkish.copy, turkish.cancel, turkish.native_name), ("Kopyala", "İptal Et", "Türkçe"));
        assert!(LANGUAGES.iter().all(|s| !s.app_title.is_empty() && s.downloading.contains("{n}")));
    }

    #[test]
    #[cfg(windows)]
    fn chinese_text_gets_a_font_that_has_it() {
        assert_eq!(font_for(r"D:\Belgeler\ığüş.txt", "tr", "Consolas"), "Consolas");
        assert_eq!(font_for(r"D:\报告.txt", "tr", "Consolas"), "Microsoft YaHei UI");
        assert_eq!(font_for("複製", "zh-TW", "Consolas"), "Microsoft JhengHei UI");
        assert_eq!(font_for("コピー先", "zh-CN", "Consolas"), "Yu Gothic UI");
        assert_eq!(font_for("복사", "ko", "Consolas"), "Malgun Gothic");
        assert_eq!(font_for("कॉपी", "hi", "Consolas"), "Nirmala UI");
    }

    #[test]
    #[cfg(unix)]
    fn the_system_font_covers_every_script() {
        assert_eq!(font_for("報告コピー복사कॉपी", "zh-CN", "Segoe UI"), "");
        assert!(!mono_font().is_empty());
    }

    /// Every text in the source: the Turkish one and what stands for it in English.
    fn texts_in_source() -> Vec<(String, Vec<String>)> {
        let mut found = Vec::new();
        for folder in ["src", "ui"] {
            let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(folder);
            for file in std::fs::read_dir(folder).unwrap() {
                let path = file.unwrap().path();
                if path.is_dir() {
                    continue; // `platform` shows no texts
                }
                let source = std::fs::read_to_string(path).unwrap();
                let source = source.split("#[cfg(test)]").next().unwrap();
                for call in ["t(", "either(", "in_language(", "counted(", ".text("] {
                    for (at, _) in source.match_indices(call) {
                        let before = source[..at].chars().next_back().unwrap_or(' ');
                        if !call.starts_with('.') && (before.is_alphanumeric() || before == '_') {
                            continue;
                        }
                        let texts = literals(&source[at + call.len()..]);
                        if let Some((turkish, english)) = texts.split_first().filter(|(_, english)| !english.is_empty()) {
                            found.push((turkish.clone(), english.to_vec()));
                        }
                    }
                }
            }
        }
        found.extend(ERRORS.iter().map(|(turkish, english)| (turkish.to_string(), vec![english.to_string()])));
        found
    }

    /// The texts between here and the closing bracket.
    fn literals(source: &str) -> Vec<String> {
        let (mut texts, mut depth, mut rest) = (Vec::new(), 0, source.chars());
        while let Some(c) = rest.next() {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => break,
                ')' => depth -= 1,
                '"' => {
                    let mut text = String::new();
                    while let Some(c) = rest.next() {
                        match c {
                            '"' => break,
                            '\\' => match rest.next() {
                                Some('n') => text.push('\n'),
                                Some(c) => text.push(c),
                                None => break,
                            },
                            c => text.push(c),
                        }
                    }
                    texts.push(text);
                }
                ';' | '{' => break,
                _ => {}
            }
        }
        texts
    }

    #[test]
    fn every_text_is_there_in_every_language() {
        let texts = texts_in_source();
        assert!(texts.len() > 250, "only {} texts found", texts.len());
        let keys: std::collections::HashSet<&str> = TRANSLATIONS.iter().map(|(key, _)| *key).collect();
        let used: std::collections::HashSet<&str> = texts.iter().flat_map(|(_, all)| all).map(String::as_str).collect();
        let mut missing: Vec<_> = used.difference(&keys).collect();
        missing.sort();
        assert!(missing.is_empty(), "missing in translations.json: {missing:#?}");
        let mut unused: Vec<_> = keys.difference(&used).collect();
        unused.sort();
        assert!(unused.is_empty(), "not used any more: {unused:#?}");
        assert!(LANGUAGES.iter().all(|l| ["tr", "en"].contains(&l.code) != TRANSLATED.contains(&l.code)));
    }

    #[test]
    fn translations_keep_numbers_and_edges() {
        let parts = |text: &str| ["{n}", "{next}"].map(|part| text.matches(part).count());
        let edges = |text: &str| (text.starts_with(' '), text.ends_with(' '), text.ends_with('…'));
        for (key, texts) in TRANSLATIONS {
            for (text, code) in texts.iter().zip(TRANSLATED) {
                assert!(!text.trim().is_empty(), "{code}: {key}");
                assert_eq!(parts(text), parts(key), "{code}: {key}");
                assert_eq!(edges(text), edges(key), "{code}: {key}");
            }
        }
    }

    #[test]
    fn numbers_and_errors_in_the_users_language() {
        let files = |language, count| counted(language, count, "{n} dosya", "{n} file", "{n} files");
        assert_eq!((files("en", 1), files("en", 2), files("tr", 1)), ("1 file".into(), "2 files".into(), "1 dosya".into()));
        let error = r#"Dosya veya klasör bulunamadı: "D:\a""#;
        assert_eq!(error_text("en", error), r#"File or folder not found: "D:\a""#);
        assert_eq!(error_text("tr", error), error);
        assert_eq!(error_text("tr", "Target disk is full: required 5 bytes"), "Hedef diskte yeterli yer yok: required 5 bytes");
        assert_ne!(error_text("de", error), error);
    }
}
