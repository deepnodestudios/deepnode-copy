//! The Slint event loop owns the main thread; a single multi-thread tokio runtime does the async
//! work, as Tauri's runtime does on Windows.

use std::future::Future;
use std::sync::OnceLock;
use tokio::runtime::Runtime;

/// Stands in for Tauri's handle. There is no webview here, only the event loop of the windows.
#[derive(Clone)]
pub struct AppHandle;

impl AppHandle {
    pub fn run_on_main_thread<F: FnOnce() + Send + 'static>(&self, f: F) -> Result<(), slint::PlatformError> {
        if crate::ui_thread::has_failed() {
            // No loop any more, and message boxes keep the main thread busy.
            std::thread::spawn(f);
            return Ok(());
        }
        slint::invoke_from_event_loop(f).map_err(|e| e.to_string().into())
    }
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("the tokio runtime must start")
    })
}

pub fn spawn<F>(task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(task)
}

pub fn block_on<F: Future>(task: F) -> F::Output {
    runtime().block_on(task)
}
