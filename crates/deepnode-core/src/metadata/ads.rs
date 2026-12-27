use std::path::Path;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, GetVolumeInformationW,
    GetVolumePathNameW, WIN32_FIND_STREAM_DATA,
};
use crate::error::Result;
#[cfg(windows)]
use crate::io::win32_file::Win32FileHandle;

pub struct StreamInfo {
    pub name: String,
    pub size: i64,
}

pub struct AdsManager;

#[cfg(windows)]
impl AdsManager {
    /// Enumerates all alternate data streams on an NTFS file.
    pub fn list_streams(path: &Path) -> Vec<StreamInfo> {
        let wide = Win32FileHandle::to_wide_path(path);
        let mut streams = Vec::new();

        unsafe {
            let mut find_data = WIN32_FIND_STREAM_DATA::default();
            let handle = match FindFirstStreamW(
                PCWSTR(wide.as_ptr()),
                FindStreamInfoStandard,
                &mut find_data as *mut _ as *mut _,
                0,
            ) {
                Ok(h) if h != INVALID_HANDLE_VALUE => h,
                _ => return streams,
            };

            loop {
                let stream_name_len = find_data.cStreamName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(find_data.cStreamName.len());

                let stream_name = String::from_utf16_lossy(&find_data.cStreamName[..stream_name_len]);

                // Skip the primary unnamed data stream (::$DATA)
                if stream_name != "::$DATA" && !stream_name.is_empty() {
                    streams.push(StreamInfo {
                        name: stream_name,
                        size: find_data.StreamSize,
                    });
                }

                if FindNextStreamW(handle, &mut find_data as *mut _ as *mut _).is_err() {
                    break;
                }
            }

            let _ = CloseHandle(handle);
        }

        streams
    }

    /// Whether the volume holding `path` can store alternate data streams. FAT32, exFAT and many
    /// cloud drives cannot. Unknown volumes count as capable, so a real failure is reported.
    pub fn supports_named_streams(path: &Path) -> bool {
        const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
        let wide = Win32FileHandle::to_wide_path(path);
        let mut root = vec![0u16; 1024];
        let mut flags = 0u32;
        unsafe {
            if GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut root).is_err() {
                return true;
            }
            if GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, Some(&mut flags), None)
                .is_err()
            {
                return true;
            }
        }
        flags & FILE_NAMED_STREAMS != 0
    }

    /// Copies all alternate data streams from source file to destination file.
    pub fn copy_alternate_streams(src: &Path, dst: &Path) -> Result<()> {
        let mut streams = Self::list_streams(src);
        if !streams.is_empty() && !Self::supports_named_streams(dst) {
            // The "downloaded from the internet" mark cannot exist there, exactly as with
            // Explorer. Treating it as a failure would keep every downloaded file from being
            // moved to a USB stick.
            streams.retain(|s| {
                !s.name.starts_with(":Zone.Identifier") && !s.name.starts_with(":SmartScreen")
            });
        }
        for stream in streams {
            // Stream names typically come formatted as ":StreamName:$DATA"
            // To access stream: "C:\path\file.txt:StreamName"
            let stream_clean = stream.name.trim_end_matches(":$DATA");
            let src_stream_path = format!("{}{}", src.to_string_lossy(), stream_clean);
            let dst_stream_path = format!("{}{}", dst.to_string_lossy(), stream_clean);

            let mut reader = std::fs::File::open(Path::new(&src_stream_path))
                .map_err(|e| crate::error::TransferError::Io(format!(
                    "Failed to open source stream {}: {}", src_stream_path, e
                )))?;

            let mut writer = std::fs::File::create(Path::new(&dst_stream_path))
                .map_err(|e| crate::error::TransferError::Io(format!(
                    "Failed to create target stream {}: {}", dst_stream_path, e
                )))?;

            std::io::copy(&mut reader, &mut writer)
                .map_err(|e| crate::error::TransferError::Io(format!(
                    "Failed to copy stream data to {}: {}", dst_stream_path, e
                )))?;
        }
        Ok(())
    }
}

/// On unix the counterpart of an alternate data stream is an extended attribute. Linux keeps
/// those of the user in the `user.` namespace, the others belong to the system; macOS has no
/// namespaces.
#[cfg(unix)]
impl AdsManager {
    /// Enumerates the user extended attributes of a file. Links have none of their own.
    pub fn list_streams(path: &Path) -> Vec<StreamInfo> {
        let mut streams = Vec::new();
        if std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return streams;
        }
        let Ok(names) = xattr::list(path) else { return streams };
        for name in names {
            let name = name.to_string_lossy().into_owned();
            if cfg!(target_os = "linux") && !name.starts_with("user.") {
                continue;
            }
            let size = xattr::get(path, &name).ok().flatten().map_or(0, |v| v.len() as i64);
            streams.push(StreamInfo { name, size });
        }
        streams
    }

    /// Whether the file system holding `path` can store user extended attributes.
    pub fn supports_named_streams(path: &Path) -> bool {
        xattr::list(path).is_ok()
    }

    /// Copies the user extended attributes from source file to destination file.
    pub fn copy_alternate_streams(src: &Path, dst: &Path) -> Result<()> {
        for stream in Self::list_streams(src) {
            let Ok(Some(value)) = xattr::get(src, &stream.name) else { continue };
            match xattr::set(dst, &stream.name, &value) {
                Ok(()) => {}
                // A file system that cannot store the attribute loses it, exactly as
                // Explorer loses the download mark on a FAT stick.
                Err(e) if e.raw_os_error().is_some_and(|c| c == libc::ENOTSUP || c == libc::EOPNOTSUPP) => continue,
                Err(e) => return Err(crate::error::TransferError::Io(format!(
                    "Failed to copy attribute {} to {:?}: {}", stream.name, dst, e
                ))),
            }
        }
        Ok(())
    }
}
