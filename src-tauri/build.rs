use std::fmt::Write;

fn main() {
    println!("cargo:rerun-if-changed=../dist");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    generate_popup_strings();
    slint_build::compile("ui/popup.slint").expect("ui/popup.slint must compile");
    tauri_build::build();
}

/// Texts of the web UI's translation table that the native choice window shows as well.
const POPUP_KEYS: [(&str, &str); 7] = [
    ("app_title", "appTitle"),
    ("copy", "copy"),
    ("move_", "move"),
    ("direct_io", "directIo"),
    ("selected_items", "selectedItems"),
    ("cancel", "cancel"),
    ("status_failed", "statusFailed"),
];

/// Reads the texts from `src/i18n.ts`, so there is a single translation table to maintain.
fn generate_popup_strings() {
    const SOURCE: &str = "../src/i18n.ts";
    println!("cargo:rerun-if-changed={SOURCE}");
    let source = std::fs::read_to_string(SOURCE).expect("src/i18n.ts is readable");
    let table = source
        .split_once("export const translations")
        .and_then(|(_, rest)| rest.split_once('='))
        .map(|(_, rest)| rest.trim().trim_end_matches(';'))
        .expect("src/i18n.ts exports `translations`");
    let table: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&without_trailing_commas(table)).expect("`translations` is JSON apart from trailing commas");

    let mut out = String::from("static LANGUAGES: &[(&str, PopupStrings)] = &[\n");
    for (language, texts) in &table {
        write!(out, "    ({language:?}, PopupStrings {{ ").unwrap();
        for (field, key) in POPUP_KEYS {
            let text = texts[key].as_str().unwrap_or_else(|| panic!("{language}: \"{key}\" is missing"));
            write!(out, "{field}: {text:?}, ").unwrap();
        }
        out.push_str("}),\n");
    }
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("popup_strings.rs");
    std::fs::write(path, out).unwrap();
}

/// Drops commas that directly precede a closing brace, outside of strings.
fn without_trailing_commas(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for (i, c) in json.char_indices() {
        if in_string {
            in_string = escaped || c != '"';
            escaped = c == '\\' && !escaped;
        } else if c == '"' {
            in_string = true;
        } else if c == ',' && json[i + 1..].trim_start().starts_with('}') {
            continue;
        }
        out.push(c);
    }
    out
}
