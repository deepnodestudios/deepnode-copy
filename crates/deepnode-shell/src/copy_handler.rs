use std::path::{Path, PathBuf};
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{BOOL, CLASS_E_NOAGGREGATION, HWND};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SCROLL};
use windows::Win32::UI::Shell::{ICopyHookW, ICopyHookW_Impl};
use windows_core::implement;
use crate::util::get_exe_path;

pub const CLSID_DEEPNODE_COPYHOOK: GUID = GUID::from_u128(0x8f3a2c71_9b4e_4d26_a5f0_6e1d2b7c9a83);

#[implement(ICopyHookW)]
pub struct DeepNodeCopyHook;

impl DeepNodeCopyHook {
    pub fn new() -> Self {
        crate::dll_add_ref();
        Self
    }
}

impl Default for DeepNodeCopyHook {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeepNodeCopyHook {
    fn drop(&mut self) {
        crate::dll_release();
    }
}

/// The hook receives the final folder path (destination\foldername), whether or not that folder
/// already exists, so the directory to copy into is its parent. Using the raw value would create a
/// duplicated nesting level (destination\foldername\foldername).
fn resolve_copyhook_destination(sources: &[String], dest: &Path) -> PathBuf {
    let trimmed = dest.to_string_lossy();
    let candidate = PathBuf::from(trimmed.trim_end_matches(['\\', '/']));
    if let [source] = sources {
        if let (Some(src_name), Some(dest_name), Some(parent)) =
            (Path::new(source).file_name(), candidate.file_name(), candidate.parent())
        {
            if same_text(src_name, dest_name) && parent.is_dir() {
                return parent.to_path_buf();
            }
        }
    }
    if dest.is_dir() {
        return dest.to_path_buf();
    }
    candidate
}

/// True when a folder is being duplicated next to itself. Explorer passes the source itself as the
/// destination and picks the new name ("X - Copy") afterwards; other callers pass the new name.
fn is_duplicate_in_place(source: &Path, dest: &Path) -> bool {
    let (Some(src_parent), Some(dest_parent)) = (source.parent(), dest.parent()) else {
        return false;
    };
    same_text(src_parent.as_os_str(), dest_parent.as_os_str())
        && (same_text(source.as_os_str(), dest.as_os_str()) || !dest.exists())
}

/// Case-insensitive path comparison that also covers non-ASCII letters.
fn same_text(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

impl ICopyHookW_Impl for DeepNodeCopyHook_Impl {
    fn CopyCallback(
        &self,
        _hwnd: HWND,
        wfunc: u32,
        _wflags: u32,
        pszsrcfile: &PCWSTR,
        _dwsrcattribs: u32,
        pszdestfile: &PCWSTR,
        _dwdestsattribs: u32,
    ) -> u32 {
        const IDYES: u32 = 6;
        const IDCANCEL: u32 = 2;

        // wfunc: FO_MOVE = 1, FO_COPY = 2
        if wfunc != 1 && wfunc != 2 {
            return IDYES;
        }

        // If Scroll Lock is active, bypass DeepNode Copy
        if !CopyHookHandler::should_intercept_operation() {
            return IDYES;
        }

        let src_str = unsafe {
            if pszsrcfile.is_null() {
                String::new()
            } else {
                pszsrcfile.to_string().unwrap_or_default()
            }
        };

        let dest_str = unsafe {
            if pszdestfile.is_null() {
                String::new()
            } else {
                pszdestfile.to_string().unwrap_or_default()
            }
        };

        if src_str.is_empty() || dest_str.is_empty() {
            return IDYES;
        }

        // The user explicitly chose "Explorer" in our popup; do not intercept again.
        if deepnode_core::shell_suppress::copy_hooks_suppressed() {
            crate::util::log_shell("CopyCallback: suppression event active, leaving operation to Explorer");
            return IDYES;
        }

        // Explorer calls the hook once per folder. ';' is a legal character in folder names, so
        // the value is only treated as a list when it is not itself an existing path.
        let whole = src_str.trim().trim_matches('"');
        let sources: Vec<String> = if Path::new(whole).exists() {
            vec![whole.to_string()]
        } else {
            src_str
                .split(';')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if sources.is_empty() {
            return IDYES;
        }

        // Duplicating a folder next to itself is Explorer's job; we would refuse source == target.
        let raw_dest = Path::new(dest_str.trim_matches('"'));
        if sources.iter().any(|src| is_duplicate_in_place(Path::new(src), raw_dest)) {
            crate::util::log_shell("CopyCallback: folder duplicated in place, leaving to Explorer");
            return IDYES;
        }

        let resolved_dest = resolve_copyhook_destination(&sources, raw_dest);
        let mode = if wfunc == 1 { "move" } else { "copy" };

        // A move inside one volume is an instant rename; Explorer does it better than
        // copy+delete and must keep ownership of it.
        if wfunc == 1
            && sources
                .iter()
                .all(|src| crate::drag_drop::same_volume(Path::new(src), &resolved_dest))
        {
            crate::util::log_shell(&format!(
                "CopyCallback: same-volume folder move, leaving to Explorer (src={}, dest={:?})",
                src_str, resolved_dest
            ));
            return IDYES;
        }

        let exe = get_exe_path();
        let mut cmd = std::process::Command::new(&exe);
        if let Some(parent) = exe.parent() {
            cmd.current_dir(parent);
        }

        crate::util::log_shell(&format!(
            "ICopyHookW::CopyCallback: wfunc={} ({}), src={}, dest={}, resolved_dest={:?}",
            wfunc, mode, src_str, dest_str, resolved_dest
        ));

        cmd.arg("--popup")
            .arg("--mode")
            .arg(mode)
            .arg("--source");
        for source in &sources {
            cmd.arg(source);
        }
        cmd.arg("--target")
            .arg(&resolved_dest);

        if cmd.spawn().is_ok() {
            crate::util::log_shell("ICopyHookW::CopyCallback spawned popup successfully, returning IDCANCEL to abort native copy");
            // Cancel native Explorer operation so DeepNode Copy takes over
            IDCANCEL
        } else {
            IDYES
        }
    }
}

#[implement(IClassFactory)]
pub struct DeepNodeCopyHookClassFactory;

impl DeepNodeCopyHookClassFactory {
    pub fn new() -> Self {
        crate::dll_add_ref();
        Self
    }
}

impl Default for DeepNodeCopyHookClassFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeepNodeCopyHookClassFactory {
    fn drop(&mut self) {
        crate::dll_release();
    }
}

impl IClassFactory_Impl for DeepNodeCopyHookClassFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Option<&windows::core::IUnknown>,
        iid: *const GUID,
        ppv: *mut *mut std::ffi::c_void,
    ) -> windows_core::Result<()> {
        if outer.is_some() {
            return Err(windows_core::Error::from(CLASS_E_NOAGGREGATION));
        }
        unsafe {
            let hook: ICopyHookW = DeepNodeCopyHook::new().into();
            hook.query(iid, ppv).ok()
        }
    }

    fn LockServer(&self, lock: BOOL) -> windows_core::Result<()> {
        if lock.as_bool() {
            crate::dll_add_ref();
        } else {
            crate::dll_release();
        }
        Ok(())
    }
}

pub struct CopyHookHandler;

impl CopyHookHandler {
    /// Checks whether Scroll Lock is active. If active, bypass DeepNode Copy and fallback to Windows Explorer copy.
    pub fn is_scroll_lock_active() -> bool {
        unsafe {
            let state = GetKeyState(VK_SCROLL.0 as i32);
            (state & 1) != 0
        }
    }

    /// Handles file drag and drop / clipboard paste request.
    /// Returns true if intercepted and handed over to DeepNode Copy.
    pub fn should_intercept_operation() -> bool {
        if Self::is_scroll_lock_active() {
            tracing::info!("Scroll Lock is active: Bypassing DeepNode Copy, using standard Explorer handler.");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(src: &Path, dest: &Path) -> PathBuf {
        resolve_copyhook_destination(&[src.to_string_lossy().into_owned()], dest)
    }

    #[test]
    fn destination_is_the_parent_of_the_final_folder() {
        let dir = std::env::temp_dir().join(format!("dn_hook_{}", std::process::id()));
        let (src, dst) = (dir.join("src").join("Folder"), dir.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        assert_eq!(resolve(&src, &dst.join("Folder")), dst);
        // A folder of that name already exists there: still merge into it, do not nest.
        std::fs::create_dir_all(dst.join("Folder")).unwrap();
        assert_eq!(resolve(&src, &dst.join("folder")), dst);
        assert_eq!(resolve(&src, &dst), dst);

        assert!(is_duplicate_in_place(&src, &src));
        assert!(is_duplicate_in_place(&src, &dir.join("src").join("Folder - Copy")));
        assert!(!is_duplicate_in_place(&src, &dst.join("Folder")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
