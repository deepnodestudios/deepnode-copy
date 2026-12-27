use std::path::Path;
#[cfg(windows)]
use windows::Win32::Foundation::{FILETIME, GetLastError};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    GetFileTime, SetFileTime,
};
use crate::error::{Result, TransferError};
#[cfg(windows)]
use crate::io::win32_file::Win32FileHandle;
#[cfg(unix)]
use crate::io::unix_file::UnixFileHandle;

#[cfg(windows)]
pub struct FileTimestamps {
    pub creation_time: FILETIME,
    pub last_access_time: FILETIME,
    pub last_write_time: FILETIME,
}

#[cfg(windows)]
impl FileTimestamps {
    /// Converts a SystemTime to a Windows FILETIME.
    pub fn system_time_to_filetime(st: std::time::SystemTime) -> FILETIME {
        let dur = st.duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap_or_default();
        let intervals = (dur.as_secs() + 11644473600) * 10_000_000 + dur.subsec_nanos() as u64 / 100;
        FILETIME {
            dwLowDateTime: intervals as u32,
            dwHighDateTime: (intervals >> 32) as u32,
        }
    }

    /// Reads timestamps from a file handle.
    pub fn read(handle: &Win32FileHandle) -> Result<Self> {
        let mut creation = FILETIME::default();
        let mut access = FILETIME::default();
        let mut write = FILETIME::default();

        unsafe {
            GetFileTime(
                handle.raw(),
                Some(&mut creation),
                Some(&mut access),
                Some(&mut write),
            ).map_err(|e| TransferError::Win32 {
                code: GetLastError().0,
                message: e.to_string(),
            })?;
        }

        Ok(Self {
            creation_time: creation,
            last_access_time: access,
            last_write_time: write,
        })
    }

    /// Applies timestamps to destination file handle.
    pub fn apply(&self, handle: &Win32FileHandle) -> Result<()> {
        unsafe {
            SetFileTime(
                handle.raw(),
                Some(&self.creation_time),
                Some(&self.last_access_time),
                Some(&self.last_write_time),
            ).map_err(|e| TransferError::Win32 {
                code: GetLastError().0,
                message: e.to_string(),
            })?;
        }
        Ok(())
    }

    /// Copies timestamps directly from source path to destination path.
    pub fn copy_between_paths(src: &Path, dst: &Path) -> Result<()> {
        let src_handle = Win32FileHandle::open_read(src, false, false)?;
        let timestamps = Self::read(&src_handle)?;

        // Open destination specifically for timestamps (handles read-only files)
        let dst_handle = Win32FileHandle::open_for_timestamps(dst)?;
        timestamps.apply(&dst_handle)
    }
}

/// Unix files have an access and a write time; a birth time cannot be set portably.
/// Nanoseconds are kept so an unchanged copy is told apart from a rewritten one.
#[cfg(unix)]
pub struct FileTimestamps {
    pub last_access_time: libc::timespec,
    pub last_write_time: libc::timespec,
}

#[cfg(unix)]
impl FileTimestamps {
    /// Reads timestamps from a file handle.
    pub fn read(handle: &UnixFileHandle) -> Result<Self> {
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(handle.raw(), &mut info) } != 0 {
            return Err(TransferError::Io(format!(
                "Failed to read timestamps: {}", std::io::Error::last_os_error()
            )));
        }
        Ok(Self {
            last_access_time: libc::timespec { tv_sec: info.st_atime, tv_nsec: info.st_atime_nsec as _ },
            last_write_time: libc::timespec { tv_sec: info.st_mtime, tv_nsec: info.st_mtime_nsec as _ },
        })
    }

    /// Applies timestamps to destination file handle.
    pub fn apply(&self, handle: &UnixFileHandle) -> Result<()> {
        let times = [self.last_access_time, self.last_write_time];
        if unsafe { libc::futimens(handle.raw(), times.as_ptr()) } != 0 {
            return Err(TransferError::Io(format!(
                "Failed to apply timestamps: {}", std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    /// Copies timestamps directly from source path to destination path. Links have
    /// no settable times of their own on Linux, so they are left as they are.
    pub fn copy_between_paths(src: &Path, dst: &Path) -> Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;

        if std::fs::symlink_metadata(dst).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Ok(());
        }
        let meta = std::fs::symlink_metadata(src).map_err(|e| TransferError::Io(format!(
            "Failed to read timestamps of {:?}: {}", src, e
        )))?;
        let times = [
            libc::timespec { tv_sec: meta.atime(), tv_nsec: meta.atime_nsec() as _ },
            libc::timespec { tv_sec: meta.mtime(), tv_nsec: meta.mtime_nsec() as _ },
        ];
        let cpath = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| TransferError::InvalidPath(format!("Path contains a null byte: {dst:?}")))?;
        if unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) } != 0 {
            return Err(TransferError::Io(format!(
                "Failed to apply timestamps to {:?}: {}", dst, std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}