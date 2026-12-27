//! What Tauri gives the app on Windows: its handle and its async runtime. On unix the Slint event
//! loop is the app and one tokio runtime does the async work; the same names stand for both.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use self::unix::*;
