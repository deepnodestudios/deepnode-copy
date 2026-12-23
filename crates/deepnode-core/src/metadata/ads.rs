use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, GetVolumeInformationW,
    GetVolumePathNameW, WIN32_FIND_STREAM_DATA,
};
use crate::error::Result;
use crate::io::win32_file::Win32FileHandle;

pub struct StreamInfo {
    pub name: String,
    pub size: i64,
}

pub struct AdsManager;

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
