//! Puts text on the clipboard.

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

const CF_UNICODETEXT: u32 = 13;

/// `owner` has to be a window of this thread, or the clipboard stays empty.
pub fn set_text(owner: HWND, text: &str) -> windows::core::Result<()> {
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        OpenClipboard(owner)?;
        let stored = EmptyClipboard().and_then(|()| {
            let memory = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(text.as_slice()))?;
            let target = GlobalLock(memory).cast::<u16>();
            if target.is_null() {
                return Err(windows::core::Error::from_win32());
            }
            std::ptr::copy_nonoverlapping(text.as_ptr(), target, text.len());
            let _ = GlobalUnlock(memory);
            // The memory belongs to Windows from here on.
            SetClipboardData(CF_UNICODETEXT, HANDLE(memory.0)).map(|_| ())
        });
        let _ = CloseClipboard();
        stored
    }
}
