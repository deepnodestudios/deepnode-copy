pub mod buffer;
pub mod disk;
#[cfg(windows)]
pub mod win32_file;
#[cfg(unix)]
pub mod unix_file;
pub mod copier;

pub use buffer::{AlignedBuffer, AlignedBufferPool};
pub use disk::{DiskDetector, DiskTopology, Medium};
#[cfg(windows)]
pub use win32_file::Win32FileHandle;
#[cfg(windows)]
pub use win32_file::Win32FileHandle as FileHandle;
#[cfg(unix)]
pub use unix_file::UnixFileHandle as FileHandle;
pub use copier::FileCopier;