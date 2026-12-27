use std::path::Path;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, QueryDosDeviceW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
#[cfg(windows)]
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
};
#[cfg(windows)]
use windows::Win32::System::IO::DeviceIoControl;
#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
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

#[cfg(windows)]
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

#[cfg(windows)]
fn server_of(share: &str) -> Medium {
    match share.split('\\').next() {
        Some(server) if !server.is_empty() && server != "." => Medium::Server(server.to_lowercase()),
        _ => Medium::Unknown,
    }
}

/// What Windows has behind a drive letter.
#[cfg(windows)]
fn dos_device(letter: char) -> Option<String> {
    let name: Vec<u16> = format!("{letter}:").encode_utf16().chain(std::iter::once(0)).collect();
    let mut target = [0u16; 1024];
    let length = unsafe { QueryDosDeviceW(PCWSTR(name.as_ptr()), Some(&mut target)) } as usize;
    let target = &target[..length.min(target.len())];
    target.split(|&c| c == 0).next().filter(|first| !first.is_empty()).map(String::from_utf16_lossy)
}

#[cfg(unix)]
impl DiskDetector {
    /// Where a path is: the whole disk below it, or the server when it lies on a network
    /// file system. A path that does not exist yet is judged by its nearest existing parent.
    pub fn medium(path: &Path) -> Medium {
        unix::medium(path)
    }

    /// Whether the disk below a path is known to have no head that has to travel.
    /// Disks that do not say so count as having one.
    pub fn is_solid_state(path: &Path) -> bool {
        unix::is_solid_state(path)
    }

    /// The whole-disk device id of a path, for topology comparisons.
    pub fn get_physical_drive_number(path: &Path) -> Option<u32> {
        match Self::medium(path) {
            Medium::Device(major, minor) => Some(libc::makedev(major as _, minor as _) as u32),
            _ => None,
        }
    }

    /// Analyzes the topology between source and destination paths.
    pub fn analyze(source: &Path, destination: &Path) -> DiskTopology {
        let (src_disk, dst_disk) = (Self::get_physical_drive_number(source), Self::get_physical_drive_number(destination));
        match (src_disk, dst_disk) {
            (Some(s), Some(d)) if s == d => DiskTopology::SamePhysicalDrive(s),
            (Some(s), Some(d)) => DiskTopology::DifferentPhysicalDrives(s, d),
            _ => DiskTopology::NetworkOrUnknown,
        }
    }
}

#[cfg(unix)]
pub(crate) mod unix {
    use super::Medium;
    use std::path::{Path, PathBuf};

    /// The nearest existing ancestor of a path, so a target that is not there yet can be
    /// judged by the file system it will land on.
    pub(crate) fn nearest_existing(path: &Path) -> Option<PathBuf> {
        let mut probe = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        loop {
            if probe.exists() {
                return Some(probe);
            }
            match probe.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
                _ => return None,
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn medium(path: &Path) -> Medium {
        let Some(existing) = nearest_existing(path) else { return Medium::Unknown };
        let mount = mount_of(&existing);
        if let Some(server) = mount.as_ref().and_then(|(fstype, source)| network_host(fstype, source)) {
            return Medium::Server(server);
        }
        let Some(disk) = disk_of(&existing, mount) else { return Medium::Unknown };
        let Ok(dev) = std::fs::read_to_string(disk.join("dev")) else { return Medium::Unknown };
        let Some((major, minor)) = dev.trim().split_once(':') else { return Medium::Unknown };
        match (major.parse::<u32>(), minor.parse::<u32>()) {
            (Ok(a), Ok(b)) => Medium::Device(a, b),
            _ => Medium::Unknown,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn is_solid_state(path: &Path) -> bool {
        nearest_existing(path)
            .and_then(|existing| disk_of(&existing, mount_of(&existing)))
            .and_then(|disk| std::fs::read_to_string(disk.join("queue/rotational")).ok())
            .is_some_and(|rotational| rotational.trim() == "0")
    }

    /// The sysfs directory of the disk a path is on. Btrfs answers with a device number of its
    /// own that no disk has; the mount then says which partition is behind it.
    #[cfg(target_os = "linux")]
    fn disk_of(existing: &Path, mount: Option<(String, String)>) -> Option<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let number = std::fs::metadata(existing).ok()?.dev();
        sysfs_disk_dir(number).or_else(|| sysfs_disk_dir(std::fs::metadata(mount?.1).ok()?.rdev()))
    }

    /// The sysfs directory of the whole disk behind a device number. A partition's directory has
    /// a "partition" file, and its parent is the disk. Encrypted and logical volumes lie on
    /// others: as long as that is a single one, it is the disk that counts.
    #[cfg(target_os = "linux")]
    fn sysfs_disk_dir(dev: u64) -> Option<PathBuf> {
        let link = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
        let mut real = std::fs::canonicalize(link).ok()?;
        for _ in 0..8 {
            if real.join("partition").exists() {
                real = real.parent()?.to_path_buf();
            }
            let mut below = std::fs::read_dir(real.join("slaves")).into_iter().flatten().flatten();
            match (below.next(), below.next()) {
                (Some(only), None) => real = std::fs::canonicalize(only.path()).ok()?,
                _ => break,
            }
        }
        Some(real)
    }

    /// Type and source of the mount a path lies on, from /proc/self/mountinfo. The longest
    /// mount point that contains the path is the one that counts.
    #[cfg(target_os = "linux")]
    fn mount_of(path: &Path) -> Option<(String, String)> {
        // Mounts know nothing of the links on the way to them.
        let path = std::fs::canonicalize(path).ok()?;
        let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        mount_in(&text, &path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn mount_in(text: &str, path: &Path) -> Option<(String, String)> {
        let mut best: Option<(usize, (String, String))> = None;
        for line in text.lines() {
            // id parent major:minor root mountpoint options... - type source options
            let Some((place, what)) = line.split_once(" - ") else { continue };
            let Some(mountpoint) = place.split(' ').nth(4).map(unescape_mount) else { continue };
            let mut what = what.split(' ');
            let (Some(fstype), Some(source)) = (what.next(), what.next()) else { continue };
            // Of two at the same place the later one covers the earlier.
            if path.starts_with(&mountpoint) && best.as_ref().is_none_or(|(length, _)| mountpoint.len() >= *length) {
                best = Some((mountpoint.len(), (fstype.to_string(), unescape_mount(source))));
            }
        }
        best.map(|(_, mount)| mount)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn network_host(fstype: &str, source: &str) -> Option<String> {
        let host = match fstype {
            "nfs" | "nfs4" => source.split(':').next()?,
            "cifs" | "smb3" | "smbfs" => source.strip_prefix("//")?.split('/').next()?,
            "fuse.sshfs" => source.split(':').next()?.rsplit('@').next()?,
            _ => return None,
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        (!host.is_empty()).then(|| host.to_lowercase())
    }

    /// Mount points escape spaces and a few other characters as octal.
    #[cfg(target_os = "linux")]
    fn unescape_mount(field: &str) -> String {
        field.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
    }

    #[cfg(target_os = "macos")]
    pub(super) fn medium(path: &Path) -> Medium {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Some(existing) = nearest_existing(path) else { return Medium::Unknown };
        let Ok(cpath) = CString::new(existing.as_os_str().as_bytes()) else { return Medium::Unknown };
        let mut info: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(cpath.as_ptr(), &mut info) } != 0 {
            return Medium::Unknown;
        }
        let from: String = info.f_mntfromname.iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8 as char)
            .collect();
        // /dev/diskNsM: every slice of one disk is the same medium.
        if let Some(rest) = from.strip_prefix("/dev/disk") {
            let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
            return number.parse::<u32>().map(|n| Medium::Device(n, 0)).unwrap_or(Medium::Unknown);
        }
        if let Some(host) = network_host(&from) {
            return Medium::Server(host);
        }
        Medium::Unknown
    }

    /// macOS has no portable query for the rotation of a disk; an unknown disk counts
    /// as having a head that has to travel.
    #[cfg(target_os = "macos")]
    pub(super) fn is_solid_state(_path: &Path) -> bool {
        false
    }

    /// "//[user@]server/share" or "server:/export".
    #[cfg(target_os = "macos")]
    pub(super) fn network_host(from: &str) -> Option<String> {
        let host = if let Some(rest) = from.strip_prefix("//") {
            rest.split('/').next()?
        } else if from.contains(':') {
            from.split(':').next()?
        } else {
            return None;
        };
        let host = host.rsplit('@').next().unwrap_or(host);
        (!host.is_empty()).then(|| host.to_lowercase())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::unix::*;
    use std::path::Path;

    const MOUNTS: &str = "22 1 0:21 / / rw - btrfs /dev/nvme0n1p3 rw,subvol=/root\n\
        30 22 0:40 / /mnt/my\\040nas rw shared:1 - cifs //NAS/films rw\n\
        31 30 8:1 / /mnt/my\\040nas/stick rw - ext4 /dev/sda1 rw\n";

    #[test]
    fn the_innermost_mount_counts() {
        let mount = |path: &str| mount_in(MOUNTS, Path::new(path)).unwrap();
        assert_eq!(mount("/home/a"), ("btrfs".into(), "/dev/nvme0n1p3".into()));
        assert_eq!(mount("/mnt/my nas/b"), ("cifs".into(), "//NAS/films".into()));
        assert_eq!(mount("/mnt/my nas/stick/c"), ("ext4".into(), "/dev/sda1".into()));
        assert_eq!(mount("/mnt/my nas2"), ("btrfs".into(), "/dev/nvme0n1p3".into()));
        assert_eq!(network_host("cifs", "//NAS/films").as_deref(), Some("nas"));
        assert_eq!(network_host("fuse.sshfs", "me@Office:/data").as_deref(), Some("office"));
    }
}

#[cfg(all(test, windows))]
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
