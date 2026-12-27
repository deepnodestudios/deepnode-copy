#[cfg(windows)]
pub mod shadow_copy;

/// Volume Shadow Copies are a Windows service; the stand-ins keep callers compiling
/// and report honestly that there is nothing to fall back to.
#[cfg(unix)]
pub mod shadow_copy {
    use std::path::{Path, PathBuf};
    use crate::error::{Result, TransferError};

    pub struct VssManager;

    pub struct ResolvedShadow {
        path: PathBuf,
    }

    impl ResolvedShadow {
        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl VssManager {
        pub fn get_shadow_devices_for_drive(_drive: &str) -> Vec<String> {
            Vec::new()
        }

        pub fn create_shadow_for_drive(_drive: &str) -> Result<String> {
            Err(TransferError::Vss("VSS is only available on Windows".to_string()))
        }

        pub fn resolve_shadow_path(_path: &Path) -> Result<ResolvedShadow> {
            Err(TransferError::Vss("VSS is only available on Windows".to_string()))
        }
    }
}

pub use shadow_copy::VssManager;