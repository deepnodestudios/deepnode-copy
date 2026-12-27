//! Puts text on the clipboard.

use std::sync::Mutex;

/// On Linux the program that copied a text hands it out itself, for as long as this lives.
static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

pub fn set_text(text: &str) -> Result<(), String> {
    let mut held = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_none() {
        *held = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
    }
    held.as_mut().map_or(Ok(()), |clipboard| clipboard.set_text(text)).map_err(|e| e.to_string())
}
