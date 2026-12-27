use std::collections::BTreeMap;
use std::fmt::Write;

fn main() {
    println!("cargo:rerun-if-changed=../web");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    generate_texts();
    generate_translations();
    slint_build::compile("ui/windows.slint").expect("the native windows must compile");
    // Tauri only builds on Windows; on unix the Slint windows are the whole app.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        tauri_build::build();
    }
}

/// Turns the translations in `texts.json` into the table that `src/texts.rs` includes. The struct
/// there names the texts; one that is missing in a language stops the build.
fn generate_texts() {
    const SOURCE: &str = "texts.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    let source = std::fs::read_to_string(SOURCE).expect("texts.json is readable");
    let table: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(&source).expect("texts.json is valid");

    let mut out = String::from("static LANGUAGES: &[Strings] = &[\n");
    for texts in table {
        out.push_str("    Strings { ");
        for (name, text) in &texts {
            write!(out, "{name}: {:?}, ", text.as_str().expect("a text is a string")).unwrap();
        }
        out.push_str("},\n");
    }
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("texts.rs");
    std::fs::write(path, out).unwrap();
}

/// Turns `translations.json`, which has the languages of every text under its English wording, into
/// a sorted table. A text that lacks a language stops the build.
fn generate_translations() {
    const SOURCE: &str = "translations.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    let source = std::fs::read_to_string(SOURCE).expect("translations.json is readable");
    let texts: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(&source).expect("translations.json is valid");
    let codes: Vec<&String> = texts.values().next().expect("there are texts").keys().collect();

    let mut out = format!("static TRANSLATED: [&str; {}] = {codes:?};\n", codes.len());
    writeln!(out, "static TRANSLATIONS: &[(&str, [&str; {}])] = &[", codes.len()).unwrap();
    for (key, languages) in &texts {
        assert!(languages.keys().eq(codes.iter().copied()), "translations.json: \"{key}\" has other languages than the rest");
        writeln!(out, "    ({key:?}, {:?}),", languages.values().collect::<Vec<_>>()).unwrap();
    }
    out.push_str("];\n");
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("translations.rs");
    std::fs::write(path, out).unwrap();
}
