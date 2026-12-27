use std::path::Path;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::GetLastError;
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES, INVALID_FILE_ATTRIBUTES,
};
use crate::error::{Result, TransferError};
#[cfg(windows)]
use crate::io::win32_file::Win32FileHandle;

pub struct FileAttributes;

#[cfg(windows)]
impl FileAttributes {
    /// Copies standard Windows file attributes (Read-only, Hidden, System, Archive).
    pub fn copy_attributes(src: &Path, dst: &Path) -> Result<()> {
        let src_wide = Win32FileHandle::to_wide_path(src);
        let dst_wide = Win32FileHandle::to_wide_path(dst);

        unsafe {
            let attrs = GetFileAttributesW(PCWSTR(src_wide.as_ptr()));
            if attrs == INVALID_FILE_ATTRIBUTES {
                return Err(TransferError::Win32 {
                    code: GetLastError().0,
                    message: "Failed to read file attributes".to_string(),
                });
            }

            // Exclude temporary or sparse attributes if needed, keep standard
            let mask = 0x00000001 /* READONLY */
                | 0x00000002     /* HIDDEN */
                | 0x00000004     /* SYSTEM */
                | 0x00000020;    /* ARCHIVE */

            let preserved_attrs = FILE_FLAGS_AND_ATTRIBUTES(attrs & mask);

            SetFileAttributesW(PCWSTR(dst_wide.as_ptr()), preserved_attrs)
                .map_err(|e| TransferError::Win32 {
                    code: GetLastError().0,
                    message: e.to_string(),
                })?;
        }

        Ok(())
    }
}

#[cfg(unix)]
impl FileAttributes {
    /// Copies the permission bits. Links have no portable permissions of their own. The bits that
    /// run a program as its owner stay behind: the copy may belong to someone else.
    pub fn copy_attributes(src: &Path, dst: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::symlink_metadata(dst).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Ok(());
        }
        let perms = std::fs::metadata(src).map_err(|e| TransferError::Io(format!(
            "Failed to read file attributes of {:?}: {}", src, e
        )))?.permissions();
        let perms = std::fs::Permissions::from_mode(perms.mode() & 0o777);
        match std::fs::set_permissions(dst, perms) {
            // FAT, exFAT and many network shares have no permissions to set.
            Err(e) if !matches!(e.raw_os_error(), Some(libc::EPERM | libc::ENOTSUP | libc::EINVAL | libc::ENOSYS)) => {
                Err(TransferError::Io(format!("Failed to set file attributes on {:?}: {}", dst, e)))
            }
            _ => Ok(()),
        }
    }
}
