use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, QueryDosDeviceW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::IO::DeviceIoControl;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskTopology {
    SamePhysicalDrive(u32),
    DifferentPhysicalDrives(u32, u32),
    NetworkOrUnknown,
}

/// What a path is read from or written to, as far as two transfers can slow each other down there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Medium {
    /// Kind and number of the device: disks and DVD drives are numbered separately.
    Device(u32, u32),
    /// Name of a computer in the network.
    Server(String),
    /// Could be any of them.
    Unknown,
}

impl Medium {
    pub fn may_be_same(&self, other: &Medium) -> bool {
        self == other || *self == Medium::Unknown || *other == Medium::Unknown
    }
}

pub struct DiskDetector;

impl DiskDetector {
    /// Extracts the volume root from a path (e.g., "C:\Folder" -> "\\.\C:")
    pub fn get_volume_path(path: &Path) -> Option<String> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let str_path = abs.to_str()?;
        let clean = str_path.strip_prefix(r"\\?\").unwrap_or(str_path);

        if let Some(drive_letter) = clean.chars().next() {
            if drive_letter.is_alphabetic() && clean.chars().nth(1) == Some(':') {
                return Some(format!(r"\\.\{}:", drive_letter));
            }
        }
        None
    }

    /// Queries the physical disk number of the volume using IOCTL_STORAGE_GET_DEVICE_NUMBER.
    pub fn get_physical_drive_number(path: &Path) -> Option<u32> {
        Self::ask_volume::<(), STORAGE_DEVICE_NUMBER>(path, IOCTL_STORAGE_GET_DEVICE_NUMBER, None)
            .map(|answer| answer.DeviceNumber)
    }

    /// Where a path is, without touching the network: a server that is away would take long to answer.
    pub fn medium(path: &Path) -> Medium {
        let text = path.to_string_lossy().replace('/', "\\");
        // `subst` may put one letter behind another.
        Self::medium_of(&text, 4)
    }

    fn medium_of(path: &str, depth: u32) -> Medium {
        let path = path.strip_prefix(r"\\?\").map_or(path.to_string(), |rest| match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_string(),
        });
        if let Some(share) = path.strip_prefix(r"\\") {
            return server_of(share);
        }
        let mut chars = path.chars();
        let (Some(letter), Some(':')) = (chars.next().filter(char::is_ascii_alphabetic), chars.next()) else {
            return Medium::Unknown;
        };
        let device = dos_device(letter).unwrap_or_default();
        if let Some(behind) = device.strip_prefix(r"\??\") {
            let behind = behind.strip_prefix(r"UNC\").map_or(behind.to_string(), |share| format!(r"\\{share}"));
            return if depth > 0 { Self::medium_of(&behind, depth - 1) } else { Medium::Unknown };
        }
        // `\Device\LanmanRedirector\;Z:00000000000a1b2c\server\share`
        if let Some((_, share)) = device.split_once(r"\;").and_then(|(_, rest)| rest.split_once('\\')) {
            return server_of(share);
        }
        Self::ask_device::<(), STORAGE_DEVICE_NUMBER>(&format!(r"\\.\{letter}:"), IOCTL_STORAGE_GET_DEVICE_NUMBER, None)
            .map_or(Medium::Unknown, |answer| Medium::Device(answer.DeviceType, answer.DeviceNumber))
    }

    /// Whether the disk below a path is known to have no head that has to travel. Network drives and
    /// disks that do not say so count as having one.
    pub fn is_solid_state(path: &Path) -> bool {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            ..Default::default()
        };
        Self::ask_volume::<_, DEVICE_SEEK_PENALTY_DESCRIPTOR>(path, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query))
            .is_some_and(|answer| !answer.IncursSeekPenalty.as_bool())
    }

    /// Sends a control code that needs no access rights to the volume below a path.
    fn ask_volume<Q, A: Default>(path: &Path, code: u32, question: Option<&Q>) -> Option<A> {
        Self::ask_device(&Self::get_volume_path(path)?, code, question)
    }

    fn ask_device<Q, A: Default>(volume: &str, code: u32, question: Option<&Q>) -> Option<A> {
        let wide: Vec<u16> = OsStr::new(volume)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let handle: HANDLE = match CreateFileW(
                PCWSTR(wide.as_ptr()),
                0, // No access right needed just for device query
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
                HANDLE(std::ptr::null_mut()),
            ) {
                Ok(h) if h != INVALID_HANDLE_VALUE => h,
                _ => return None,
            };

            let mut answer = A::default();
            let mut bytes_returned: u32 = 0;
            let success = DeviceIoControl(
                handle,
                code,
                question.map(|q| q as *const Q as *const _),
                question.map_or(0, |_| std::mem::size_of::<Q>() as u32),
                Some(&mut answer as *mut A as *mut _),
                std::mem::size_of::<A>() as u32,
                Some(&mut bytes_returned),
                None,
            );
            let _ = CloseHandle(handle);
            success.is_ok().then_some(answer)
        }
    }

    /// Analyzes the topology between source and destination paths.
    pub fn analyze(source: &Path, destination: &Path) -> DiskTopology {
        let src_disk = Self::get_physical_drive_number(source);
        let dst_disk = Self::get_physical_drive_number(destination);

        match (src_disk, dst_disk) {
            (Some(s), Some(d)) if s == d => DiskTopology::SamePhysicalDrive(s),
            (Some(s), Some(d)) => DiskTopology::DifferentPhysicalDrives(s, d),
            _ => DiskTopology::NetworkOrUnknown,
        }
    }
}

fn server_of(share: &str) -> Medium {
    match share.split('\\').next() {
        Some(server) if !server.is_empty() && server != "." => Medium::Server(server.to_lowercase()),
        _ => Medium::Unknown,
    }
}

/// What Windows has behind a drive letter.
fn dos_device(letter: char) -> Option<String> {
    let name: Vec<u16> = format!("{letter}:").encode_utf16().chain(std::iter::once(0)).collect();
    let mut target = [0u16; 1024];
    let length = unsafe { QueryDosDeviceW(PCWSTR(name.as_ptr()), Some(&mut target)) } as usize;
    let target = &target[..length.min(target.len())];
    target.split(|&c| c == 0).next().filter(|first| !first.is_empty()).map(String::from_utf16_lossy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_on_one_disk_have_the_same_medium() {
        let windows = DiskDetector::medium(Path::new(&std::env::var("WINDIR").unwrap()));
        assert!(matches!(windows, Medium::Device(..)), "{windows:?}");
        let missing = format!(r"\\?\{}\not there\yet", std::env::var("WINDIR").unwrap().to_lowercase());
        assert_eq!(DiskDetector::medium(Path::new(&missing)), windows);
    }

    #[test]
    fn shares_are_told_apart_by_their_server() {
        let medium = |path: &str| DiskDetector::medium(Path::new(path));
        assert_eq!(medium(r"\\NAS\films\a.mkv"), Medium::Server("nas".into()));
        assert_eq!(medium(r"\\?\UNC\nas\music"), medium("//nas/films"));
        assert!(!medium(r"\\nas\a").may_be_same(&medium(r"\\office\a")));
    }

    #[test]
    fn what_is_unknown_may_be_any_disk() {
        let unknown = DiskDetector::medium(Path::new("folder"));
        assert_eq!(unknown, Medium::Unknown);
        assert!(unknown.may_be_same(&Medium::Device(7, 1)) && Medium::Device(7, 1).may_be_same(&unknown));
        assert!(!Medium::Device(7, 1).may_be_same(&Medium::Device(2, 1)));
    }
}
