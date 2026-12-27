use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;

use crate::error::{Result, TransferError};

/// The unix counterpart of Win32FileHandle: the same public methods, so the copier,
/// worker and verifier work on both platforms without knowing which one they hold.
pub struct UnixFileHandle {
    file: File,
}

impl UnixFileHandle {
    pub fn raw(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    fn last_error(context: &str) -> TransferError {
        TransferError::Io(format!("{context}: {}", io::Error::last_os_error()))
    }

    /// New files are for the owner alone until the permissions of the original are known: a
    /// private file must not be readable for others while it is copied.
    fn open_raw(path: &Path, flags: libc::c_int) -> Result<File> {
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| TransferError::InvalidPath(format!("Path contains a null byte: {path:?}")))?;
        let fd = unsafe { libc::open(cpath.as_ptr(), flags, 0o600 as libc::c_uint) };
        if fd < 0 {
            return Err(Self::last_error(&format!("Failed to open {path:?}")));
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Opens a file for reading. `direct_io` bypasses the page cache so a verification
    /// read comes from the disk: O_DIRECT on Linux, F_NOCACHE on macOS.
    pub fn open_read(path: &Path, direct_io: bool, _overlapped: bool) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if direct_io {
            if let Ok(handle) = Self::open_direct_read(path) {
                return Ok(handle);
            }
            let handle = Self::open_buffered_read(path)?;
            // The copy was fsynced, so dropping its clean pages makes the read hit the disk.
            unsafe { libc::posix_fadvise(handle.raw(), 0, 0, libc::POSIX_FADV_DONTNEED); }
            return Ok(handle);
        }
        let handle = Self::open_buffered_read(path)?;
        #[cfg(target_os = "macos")]
        if direct_io {
            unsafe { libc::fcntl(handle.raw(), libc::F_NOCACHE, 1); }
        }
        Ok(handle)
    }

    fn open_buffered_read(path: &Path) -> Result<Self> {
        Ok(Self { file: Self::open_raw(path, libc::O_RDONLY | libc::O_CLOEXEC)? })
    }

    #[cfg(target_os = "linux")]
    fn open_direct_read(path: &Path) -> Result<Self> {
        let handle = Self { file: Self::open_raw(path, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECT)? };
        // Some file systems accept O_DIRECT at open but reject the I/O itself; find out now
        // with one aligned sector, then rewind so the caller starts at the beginning.
        let mut probe = crate::io::buffer::AlignedBuffer::new(4096, 4096);
        let n = unsafe { libc::read(handle.raw(), probe.as_mut_ptr() as *mut libc::c_void, 4096) };
        if n < 0 {
            return Err(Self::last_error("Direct read probe"));
        }
        if unsafe { libc::lseek(handle.raw(), 0, libc::SEEK_SET) } < 0 {
            return Err(Self::last_error("Rewind after direct read probe"));
        }
        Ok(handle)
    }

    /// Opens or creates a file for writing. `overwrite` truncates an existing file.
    pub fn open_write(path: &Path, overwrite: bool, direct_io: bool, _overlapped: bool) -> Result<Self> {
        let mut flags = libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC;
        if overwrite {
            flags |= libc::O_TRUNC;
        }
        #[cfg(target_os = "linux")]
        if direct_io && overwrite {
            if let Ok(handle) = Self::open_direct_write(path, flags | libc::O_DIRECT) {
                return Ok(handle);
            }
        }
        let handle = Self { file: Self::open_raw(path, flags)? };
        #[cfg(target_os = "macos")]
        if direct_io {
            unsafe { libc::fcntl(handle.raw(), libc::F_NOCACHE, 1); }
        }
        Ok(handle)
    }

    #[cfg(target_os = "linux")]
    fn open_direct_write(path: &Path, flags: libc::c_int) -> Result<Self> {
        let handle = Self { file: Self::open_raw(path, flags)? };
        // Probe with one aligned sector and restore the empty file: the file was just
        // created or truncated for this transfer, so the probe leaves nothing behind.
        let probe = crate::io::buffer::AlignedBuffer::new(4096, 4096);
        let n = unsafe { libc::write(handle.raw(), probe.as_ptr() as *const libc::c_void, 4096) };
        if n < 0 {
            return Err(Self::last_error("Direct write probe"));
        }
        if unsafe { libc::ftruncate(handle.raw(), 0) } < 0
            || unsafe { libc::lseek(handle.raw(), 0, libc::SEEK_SET) } < 0
        {
            return Err(Self::last_error("Reset after direct write probe"));
        }
        Ok(handle)
    }

    /// Opens a file for setting timestamps; read-only files are opened for reading,
    /// their owner may still change their dates.
    pub fn open_for_timestamps(path: &Path) -> Result<Self> {
        match Self::open_raw(path, libc::O_RDWR | libc::O_CLOEXEC) {
            Ok(file) => Ok(Self { file }),
            Err(_) => Ok(Self { file: Self::open_raw(path, libc::O_RDONLY | libc::O_CLOEXEC)? }),
        }
    }

    /// Gets the exact file size in bytes.
    pub fn get_size(&self) -> Result<u64> {
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.raw(), &mut info) } != 0 {
            return Err(Self::last_error("Failed to read file size"));
        }
        Ok(info.st_size as u64)
    }

    /// Pre-allocates disk space to minimize fragmentation. Failure is not an error:
    /// dynamic allocation during writing is always safe.
    pub fn preallocate_size(&self, size: u64) -> Result<()> {
        #[cfg(target_os = "linux")]
        unsafe {
            // KEEP_SIZE leaves EOF alone, so a cancelled transfer never leaves a
            // full-sized file behind; posix_fallocate is the fallback where it is unsupported.
            if libc::fallocate(self.raw(), libc::FALLOC_FL_KEEP_SIZE, 0, size as libc::off_t) != 0 {
                let _ = libc::posix_fallocate(self.raw(), 0, size as libc::off_t);
            }
        }
        #[cfg(target_os = "macos")]
        unsafe {
            let mut store: libc::fstore_t = std::mem::zeroed();
            store.fst_flags = libc::F_ALLOCATECONTIG;
            store.fst_posmode = libc::F_PEOFPOSMODE;
            store.fst_length = size as libc::off_t;
            if libc::fcntl(self.raw(), libc::F_PREALLOCATE, &store) == -1 {
                store.fst_flags = libc::F_ALLOCATEALL;
                let _ = libc::fcntl(self.raw(), libc::F_PREALLOCATE, &store);
            }
        }
        Ok(())
    }

    /// Sets the exact file length.
    pub fn set_length(&self, size: u64) -> Result<()> {
        if unsafe { libc::ftruncate(self.raw(), size as libc::off_t) } != 0 {
            return Err(Self::last_error("Failed to set file length"));
        }
        Ok(())
    }

    /// Reads up to buffer.len() bytes synchronously.
    pub fn read_sync(&self, buffer: &mut [u8]) -> Result<usize> {
        loop {
            let n = unsafe { libc::read(self.raw(), buffer.as_mut_ptr() as *mut libc::c_void, buffer.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(TransferError::Io(format!("Read failed: {err}")));
            }
        }
    }

    /// Reads exact buffer length synchronously in a loop until full or EOF.
    pub fn read_exact_sync(&self, buffer: &mut [u8]) -> Result<usize> {
        let mut total_read = 0;
        while total_read < buffer.len() {
            let read = self.read_sync(&mut buffer[total_read..])?;
            if read == 0 {
                break;
            }
            total_read += read;
        }
        Ok(total_read)
    }

    /// Writes up to buffer.len() bytes synchronously.
    pub fn write_sync(&self, buffer: &[u8]) -> Result<usize> {
        loop {
            let n = unsafe { libc::write(self.raw(), buffer.as_ptr() as *const libc::c_void, buffer.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(TransferError::Io(format!("Write failed: {err}")));
            }
        }
    }

    /// Writes all buffer bytes synchronously, looping if partial writes occur.
    pub fn write_all_sync(&self, mut buffer: &[u8]) -> Result<usize> {
        let total_to_write = buffer.len();
        while !buffer.is_empty() {
            let written = self.write_sync(buffer)?;
            if written == 0 {
                return Err(TransferError::Io("Write wrote 0 bytes unexpectedly".to_string()));
            }
            buffer = &buffer[written..];
        }
        Ok(total_to_write)
    }

    /// Flushes buffered file data to disk. On macOS fsync alone does not flush the
    /// drive's own cache; F_FULLFSYNC does, with fsync as the fallback.
    pub fn flush_sync(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        if unsafe { libc::fcntl(self.raw(), libc::F_FULLFSYNC) } == 0 {
            return Ok(());
        }
        if unsafe { libc::fsync(self.raw()) } == 0 {
            Ok(())
        } else {
            Err(Self::last_error("Failed to flush file"))
        }
    }
}
