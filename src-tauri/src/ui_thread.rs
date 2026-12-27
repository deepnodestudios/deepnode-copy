//! The thread that draws the app's windows, next to Tauri's event loop on the main one. Slint has a
//! single event loop per process, so both windows live here. On unix the main thread runs the loop
//! itself: macOS allows windows only there.

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Mutex;

use crate::platform::AppHandle;

use crate::copy_window::Follower;
use crate::details::Details;
use crate::{log_engine, without_windows, AppState};

type Task = Box<dyn FnOnce(&Windows) + Send>;

#[derive(Default)]
struct ThreadState {
    started: bool,
    /// Windows cannot be drawn here; message boxes have to do.
    failed: bool,
    tasks: Vec<Task>,
}
static THREAD: Mutex<ThreadState> = Mutex::new(ThreadState { started: false, failed: false, tasks: Vec::new() });

pub struct Windows {
    pub copy: Follower,
    /// Created when first shown: most copies never need it.
    details: OnceCell<Rc<Details>>,
    app: AppHandle,
    state: AppState,
}

thread_local! {
    static WINDOWS: RefCell<Option<Rc<Windows>>> = const { RefCell::new(None) };
}

impl Windows {
    /// The detailed window, created if there is none yet.
    pub fn details(&self) -> Option<Rc<Details>> {
        if let Some(details) = self.details.get() {
            return Some(details.clone());
        }
        match Details::new(self.app.clone(), self.state.clone()) {
            Ok(details) => Some(self.details.get_or_init(|| details).clone()),
            Err(e) => {
                log_engine(&format!("the detailed window could not be created: {e}"));
                give_up();
                None
            }
        }
    }

    pub fn existing_details(&self) -> Option<Rc<Details>> {
        self.details.get().cloned()
    }

    pub fn hide_details(&self) {
        if let Some(details) = self.details.get() {
            details.hide();
        }
    }
}

fn thread_state() -> std::sync::MutexGuard<'static, ThreadState> {
    THREAD.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_running() -> bool {
    let thread = thread_state();
    thread.started && !thread.failed
}

#[cfg(unix)]
pub fn has_failed() -> bool {
    thread_state().failed
}

/// Runs a task on the thread, which is started for the first one.
#[cfg_attr(unix, allow(unused_variables))]
pub fn run(app: &AppHandle, state: &AppState, task: impl FnOnce(&Windows) + Send + 'static) {
    let start = {
        let mut thread = thread_state();
        if thread.failed {
            return; // `without_windows` follows the transfers
        }
        thread.tasks.push(Box::new(task));
        !std::mem::replace(&mut thread.started, true)
    };
    if start {
        #[cfg(windows)]
        {
            let (app, state) = (app.clone(), state.clone());
            std::thread::spawn(move || run_thread(app, state));
            return;
        }
        // On unix the main thread starts the loop itself and takes the queued tasks along.
    }
    // Fails only while the thread is still starting; it looks for tasks itself then.
    let _ = slint::invoke_from_event_loop(run_tasks);
}

/// Runs a task on the thread; without windows there is nothing to do.
pub fn post(task: impl FnOnce(&Windows) + Send + 'static) {
    let mut thread = thread_state();
    if thread.started && !thread.failed {
        thread.tasks.push(Box::new(task));
        drop(thread);
        let _ = slint::invoke_from_event_loop(run_tasks);
    }
}

/// For code that is on the thread already, such as timers and what a button does.
pub fn with(action: impl FnOnce(&Windows)) {
    if let Some(windows) = WINDOWS.with_borrow(Clone::clone) {
        action(&windows);
    }
}

/// A window cannot be shown: ends the thread, and with it the attempt to use windows.
pub fn give_up() {
    let _ = slint::quit_event_loop();
}

fn run_tasks() {
    with(|windows| loop {
        let tasks = std::mem::take(&mut thread_state().tasks);
        if tasks.is_empty() {
            return;
        }
        tasks.into_iter().for_each(|task| task(windows));
    });
}

fn run_thread(app: AppHandle, state: AppState) {
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), slint::PlatformError> {
        select_backend()?;
        let copy = Follower::new(app.clone(), state.clone())?;
        let windows = Windows { copy, details: OnceCell::new(), app: app.clone(), state: state.clone() };
        WINDOWS.set(Some(Rc::new(windows)));
        slint::invoke_from_event_loop(run_tasks).map_err(|e| e.to_string())?;
        slint::run_event_loop_until_quit()
    }));
    let reason = match ended {
        Ok(Ok(())) => "its event loop ended".to_string(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "panic".to_string(),
    };
    log_engine(&format!("the app's windows failed: {reason}"));
    sentry::capture_message(&format!("The app's windows failed: {reason}"), sentry::Level::Error);
    thread_state().failed = true;
    without_windows::take_over(app, state);
}

/// On unix the main thread owns the windows. Called once after everything is prepared.
#[cfg(unix)]
pub fn run_on_main(app: AppHandle, state: AppState) -> ! {
    run_thread(app, state);
    // `finish_closing` cleans up and ends the process; returning from `main` would cut it short.
    loop {
        std::thread::park();
    }
}

#[cfg(windows)]
fn select_backend() -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit;
    use winit::platform::windows::{CornerPreference, EventLoopBuilderExtWindows, WindowAttributesExtWindows};
    let mut event_loop = winit::event_loop::EventLoop::with_user_event();
    event_loop.with_any_thread(true); // the main one belongs to Tauri
    slint::BackendSelector::new()
        .backend_name("winit".into())
        // The software renderer needs a few megabytes; a GPU context costs over 100 MB.
        .renderer_name("software".into())
        .with_winit_event_loop_builder(event_loop)
        .with_winit_window_attributes_hook(|attributes| attributes.with_corner_preference(CornerPreference::Round))
        .select()
}

/// The loop is built on the calling thread, which is the main one.
#[cfg(unix)]
fn select_backend() -> Result<(), slint::PlatformError> {
    let selector = || slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into());
    // On Wayland winit cannot receive dropped files yet; its X11 window, which every common desktop
    // offers there as well, can. Fall back to the default backend when X11 is unavailable.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()) {
        use slint::winit_030::winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11};
        let mut event_loop = EventLoop::with_user_event();
        event_loop.with_x11();
        match selector().with_winit_event_loop_builder(event_loop).select() {
            Ok(()) => return Ok(()),
            Err(e) => log_engine(&format!("X11 backend failed, retrying without forcing X11: {e}")),
        }
    }
    selector().select()
}
