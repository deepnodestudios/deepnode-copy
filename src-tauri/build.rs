use std::fmt::Write;

fn main() {
    println!("cargo:rerun-if-changed=../web");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    generate_texts();
    slint_build::compile("ui/windows.slint").expect("the native windows must compile");
    tauri_build::build();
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
