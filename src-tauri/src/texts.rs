//! The texts of the native windows, in the user's language, and the fonts that can show them.

use crate::settings::Settings;

/// The texts that exist in all languages, taken from `texts.json` at build time.
pub struct Strings {
    pub code: &'static str,
    pub native_name: &'static str,
    pub app_title: &'static str,
    pub copy: &'static str,
    pub move_files: &'static str,
    pub direct_io: &'static str,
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
    pub retry_failed: &'static str,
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

/// All languages, in the order the settings list them.
pub fn all() -> &'static [Strings] {
    LANGUAGES
}

/// Of texts that exist in two languages only.
pub fn either<'a>(language: &str, turkish: &'a str, english: &'a str) -> &'a str {
    if language == "tr" { turkish } else { english }
}

/// The language the user picked in the app, or the one Windows is shown in.
pub fn for_user(settings: &Settings) -> (&'static str, &'static Strings) {
    texts_for(settings.language.clone().or_else(windows_language).as_deref())
}

/// Latin texts use `latin`; the scripts below need a font that has them. The automatic fallback
/// picks a Japanese font for every Chinese character and leaves out the simplified ones.
pub fn font_for<'a>(text: &str, language: &str, latin: &'a str) -> &'a str {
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

/// Cascadia Code comes with Windows 11, Consolas with every Windows.
pub fn mono_font() -> &'static str {
    let windows = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default();
    if windows.join(r"Fonts\CascadiaCode.ttf").exists() {
        "Cascadia Code"
    } else {
        "Consolas"
    }
}

/// The user's Windows display language, such as `de-DE`.
fn windows_language() -> Option<String> {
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

/// The supported language closest to `wanted`; Turkish, the app's default, when there is none.
fn texts_for(wanted: Option<&str>) -> (&'static str, &'static Strings) {
    let wanted = wanted.unwrap_or_default();
    let base = wanted.split('-').next().unwrap_or_default();
    let supported = match base {
        "zh" if ["TW", "HK", "MO", "Hant"].iter().any(|region| wanted.contains(region)) => "zh-TW",
        "zh" => "zh-CN",
        other => other,
    };
    let find = |code: &str| LANGUAGES.iter().find(|strings| strings.code == code);
    let strings = find(supported).or_else(|| find("tr")).expect("Turkish is always there");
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
        assert_eq!(language(Some("fi-FI")), "tr");
        assert_eq!(language(None), "tr");
    }

    #[test]
    fn every_language_has_its_texts() {
        assert_eq!(LANGUAGES.len(), 20);
        let (_, turkish) = texts_for(Some("tr"));
        assert_eq!((turkish.copy, turkish.cancel, turkish.native_name), ("Kopyala", "İptal Et", "Türkçe"));
        assert!(LANGUAGES.iter().all(|s| !s.app_title.is_empty() && s.downloading.contains("{n}")));
    }

    #[test]
    fn chinese_text_gets_a_font_that_has_it() {
        assert_eq!(font_for(r"D:\Belgeler\ığüş.txt", "tr", "Consolas"), "Consolas");
        assert_eq!(font_for(r"D:\报告.txt", "tr", "Consolas"), "Microsoft YaHei UI");
        assert_eq!(font_for("複製", "zh-TW", "Consolas"), "Microsoft JhengHei UI");
        assert_eq!(font_for("コピー先", "zh-CN", "Consolas"), "Yu Gothic UI");
        assert_eq!(font_for("복사", "ko", "Consolas"), "Malgun Gothic");
        assert_eq!(font_for("कॉपी", "hi", "Consolas"), "Nirmala UI");
    }
}
