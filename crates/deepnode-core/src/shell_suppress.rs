//! Cross-process switch that stops the Explorer CopyHook from intercepting the
//! "Explorer" action the user explicitly chose in DeepNode's popup.

#[cfg(windows)]
use windows::core::w;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};

#[cfg(windows)]
const EVENT_NAME: windows::core::PCWSTR = w!("Local\\DeepNodeCopy_SuppressCopyHook");

/// Keeps the suppression event alive and signaled for its lifetime.
#[cfg(windows)]
pub struct CopyHookSuppression {
    handle: HANDLE,
}

#[cfg(windows)]
impl CopyHookSuppression {
    pub fn activate() -> Option<Self> {
        unsafe {
            let handle = CreateEventW(None, true, true, EVENT_NAME).ok()?;
            let _ = SetEvent(handle);
            Some(Self { handle })
        }
    }
}

#[cfg(windows)]
impl Drop for CopyHookSuppression {
    fn drop(&mut self) {
        unsafe {
            // Not reset: another process may still need it. The event ends with its last handle.
            let _ = CloseHandle(self.handle);
        }
    }
}

/// True while this session has an explicit Explorer operation in flight.
#[cfg(windows)]
pub fn copy_hooks_suppressed() -> bool {
    unsafe {
        // SYNCHRONIZE (0x00100000): wait-only access to the cross-process event.
        match OpenEventW(SYNCHRONIZATION_ACCESS_RIGHTS(0x00100000), false, EVENT_NAME) {
            Ok(handle) => {
                let signaled = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(handle);
                signaled
            }
            Err(_) => false,
        }
    }
}

/// There is no Explorer CopyHook outside Windows; the stand-in keeps the same calls
/// working and never suppresses anything.
#[cfg(unix)]
pub struct CopyHookSuppression;

#[cfg(unix)]
impl CopyHookSuppression {
    pub fn activate() -> Option<Self> {
        Some(Self)
    }
}

#[cfg(unix)]
pub fn copy_hooks_suppressed() -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn lasts_until_the_last_of_several_operations_ends() {
        let first = CopyHookSuppression::activate().unwrap();
        let second = CopyHookSuppression::activate().unwrap();
        assert!(copy_hooks_suppressed());
        drop(first);
        assert!(copy_hooks_suppressed(), "the second operation is still running");
        drop(second);
        assert!(!copy_hooks_suppressed());
    }
}