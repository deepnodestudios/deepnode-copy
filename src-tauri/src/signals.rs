//! Named Windows objects through which the running copies of this program see each other: every
//! paste shows its choice window in a process of its own, next to the one that runs transfers.
//! The object vanishes with the process holding it, so a crash never leaves a stale signal.

use std::sync::Mutex;

use deepnode_core::io::Medium;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, SetEvent, WaitForSingleObject,
    EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
};

/// Raised while a transfer runs or jobs wait: an update must not be installed now.
pub const TRANSFER_ACTIVE: PCWSTR = w!("Local\\DeepNodeCopy_TransferActive");
/// Raised while a choice window is open or Explorer copies for one.
pub const POPUP_WORK: PCWSTR = w!("Local\\DeepNodeCopy_PopupWork");

/// Keeps a signal raised for its lifetime. Any number of processes may raise the same one.
pub struct Signal(HANDLE);

// SAFETY: a kernel handle is valid on every thread of the process.
unsafe impl Send for Signal {}

impl Signal {
    pub fn raise(name: PCWSTR) -> Option<Self> {
        unsafe { CreateMutexW(None, false, name) }.ok().map(Self)
    }

    /// Raised while a transfer uses this disk or server.
    pub fn of_medium(medium: &Medium) -> Option<Self> {
        Self::raise(PCWSTR(name_of(medium).as_ptr()))
    }
}

fn name_of(medium: &Medium) -> HSTRING {
    HSTRING::from(match medium {
        Medium::Device(kind, number) => format!("Local\\DeepNodeCopy_Disk_{kind}_{number}"),
        Medium::Server(name) => format!("Local\\DeepNodeCopy_Server_{name}"),
        Medium::Unknown => "Local\\DeepNodeCopy_AnyDisk".to_string(),
    })
}

/// Whether a job on these disks would have to wait for a transfer that runs now.
pub fn has_to_wait(needed: &[Medium]) -> bool {
    let raised = |medium: &Medium| is_raised(PCWSTR(name_of(medium).as_ptr()));
    is_raised(TRANSFER_ACTIVE)
        && (needed.contains(&Medium::Unknown) || raised(&Medium::Unknown) || needed.iter().any(raised))
}

impl Drop for Signal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Raises or drops the signal that `holder` keeps.
pub fn set(holder: &Mutex<Option<Signal>>, name: PCWSTR, raised: bool) {
    let mut signal = holder.lock().unwrap_or_else(|e| e.into_inner());
    if raised != signal.is_some() {
        *signal = raised.then(|| Signal::raise(name)).flatten();
    }
}

pub fn is_raised(name: PCWSTR) -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, name) } {
        Ok(handle) => {
            let _ = unsafe { CloseHandle(handle) };
            true
        }
        Err(_) => false,
    }
}

/// Tells the main window that started with this variable which event to set once it is visible.
const TAKEOVER_ENV: &str = "DEEPNODE_TAKEOVER_EVENT";

/// The choice window's side: lets it stay on screen until the main window has replaced it.
pub struct Takeover {
    event: HANDLE,
    name: String,
}

impl Takeover {
    pub fn new() -> Option<Self> {
        let name = format!("Local\\DeepNodeCopy_Takeover_{}", std::process::id());
        let event = unsafe { CreateEventW(None, true, false, &HSTRING::from(name.as_str())) }.ok()?;
        Some(Self { event, name })
    }

    pub fn pass_to(&self, command: &mut std::process::Command) {
        command.env(TAKEOVER_ENV, &self.name);
    }

    pub fn happened(&self) -> bool {
        unsafe { WaitForSingleObject(self.event, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Takeover {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.event) };
    }
}

/// The main window's side: it is on screen now.
pub fn announce_takeover() {
    let Ok(name) = std::env::var(TAKEOVER_ENV) else { return };
    unsafe {
        if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(name)) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_jobs_on_disks_in_use_have_to_wait() {
        let (used, free) = (Medium::Device(901, 1), Medium::Server("deepnode-test".into()));
        assert!(!has_to_wait(std::slice::from_ref(&used)));
        let _active = Signal::raise(TRANSFER_ACTIVE).unwrap();
        let _disk = Signal::of_medium(&used).unwrap();
        assert!(has_to_wait(&[free.clone(), used]));
        assert!(!has_to_wait(std::slice::from_ref(&free)));
        assert!(has_to_wait(&[Medium::Unknown]), "it could be the one in use");
    }

    #[test]
    fn signal_lasts_as_long_as_any_holder() {
        let name = w!("Local\\DeepNodeCopy_Test_Signal");
        assert!(!is_raised(name));
        let first = Signal::raise(name).unwrap();
        let second = Signal::raise(name).unwrap();
        drop(first);
        assert!(is_raised(name), "the second holder still has it");
        drop(second);
        assert!(!is_raised(name));
    }
}
