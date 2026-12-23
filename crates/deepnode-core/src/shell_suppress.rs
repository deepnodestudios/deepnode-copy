//! Cross-process switch that stops the Explorer CopyHook from intercepting the
//! "Explorer" action the user explicitly chose in DeepNode's popup.

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};

const EVENT_NAME: windows::core::PCWSTR = w!("Local\\DeepNodeCopy_SuppressCopyHook");

/// Keeps the suppression event alive and signaled for its lifetime.
pub struct CopyHookSuppression {
    handle: HANDLE,
}

impl CopyHookSuppression {
    pub fn activate() -> Option<Self> {
        unsafe {
            let handle = CreateEventW(None, true, true, EVENT_NAME).ok()?;
            let _ = SetEvent(handle);
            Some(Self { handle })
        }
    }
}

impl Drop for CopyHookSuppression {
    fn drop(&mut self) {
        unsafe {
            // Not reset: another process may still need it. The event ends with its last handle.
            let _ = CloseHandle(self.handle);
        }
    }
}

/// True while this session has an explicit Explorer operation in flight.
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

#[cfg(test)]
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
