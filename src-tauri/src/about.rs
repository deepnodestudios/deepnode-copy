//! What the program is, and whether there is a newer version of it.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use tauri::async_runtime::spawn;

use crate::details::{self, Details};
use crate::ui::{AboutTexts, DetailsWindow, UpdateStep};
use crate::{log_engine, Download, LatestReleaseInfo};

const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub struct About {
    /// Counts the questions to the server; only the last answer counts.
    request: Cell<u32>,
    /// Where the newer version can be downloaded.
    url: RefCell<Option<String>>,
    looked_for_staged: Cell<Instant>,
}

impl About {
    pub fn new(window: &DetailsWindow) -> Self {
        window.on_update_mail(|| {
            if let Err(e) = crate::open_external_url("mailto:deepnodestudios@gmail.com") {
                log_engine(&format!("the mail program could not be opened: {e}"));
            }
        });
        Self { request: Cell::new(0), url: RefCell::default(), looked_for_staged: Cell::new(Instant::now()) }
    }

    pub fn show_texts(&self, details: &Details) {
        let strings = details.strings();
        let percent = details.window.get_update_percent().to_string();
        let checking = details.window.get_update_step() == UpdateStep::Checking;
        details.window.set_about_texts(AboutTexts {
            title: strings.about.into(),
            app: strings.app_title.into(),
            version: format!("{} {CURRENT}", strings.version).into(),
            check: if checking { strings.checking_updates } else { strings.check_updates }.into(),
            up_to_date: strings.up_to_date.into(),
            available: strings.update_available.into(),
            download: strings.download_install.into(),
            downloading: strings.downloading.replace("{n}", &percent).into(),
            installing: strings.install_started.into(),
            retry: strings.retry_download.into(),
            close: strings.close.into(),
        });
    }

    fn set_step(&self, details: &Details, step: UpdateStep) {
        details.window.set_update_step(step);
        self.show_texts(details);
    }

    pub fn opened(&self, details: &Details) {
        self.look_for_staged(details);
        // A download goes on while the dialog is closed.
        if !matches!(details.window.get_update_step(), UpdateStep::Downloading | UpdateStep::Installing) {
            self.check(details);
        }
    }

    fn look_for_staged(&self, details: &Details) {
        self.looked_for_staged.set(Instant::now());
        details.window.set_update_staged(crate::staged_update().unwrap_or_default().into());
    }

    /// While the dialog is open.
    pub fn tick(&self, details: &Details) {
        if self.looked_for_staged.get().elapsed() > Duration::from_secs(2) {
            self.look_for_staged(details);
        }
        if details.window.get_update_step() != UpdateStep::Downloading {
            return;
        }
        match crate::download_state() {
            Download::Idle => {}
            Download::Running(percent) => {
                details.window.set_update_percent(percent as i32);
                self.show_texts(details);
            }
            Download::Failed(reason) => {
                details.window.set_update_error(reason.into());
                self.set_step(details, UpdateStep::DownloadFailed);
            }
            Download::Ready => {
                self.set_step(details, UpdateStep::Installing);
                // Checks the signature, which takes a moment, and ends the app.
                std::thread::spawn(|| {
                    if let Err(e) = crate::install_app_update() {
                        details::post(move |details| {
                            details.window.set_update_error(e.into());
                            details.window.set_update_step(UpdateStep::DownloadFailed);
                        });
                    }
                });
            }
        }
    }

    pub fn check(&self, details: &Details) {
        let request = self.request.get() + 1;
        self.request.set(request);
        self.set_step(details, UpdateStep::Checking);
        spawn(async move {
            let release = crate::check_latest_release().await;
            details::post(move |details| details.about().show_release(details, request, release));
        });
    }

    fn show_release(&self, details: &Details, request: u32, release: Result<LatestReleaseInfo, String>) {
        if request != self.request.get() {
            return;
        }
        let step = match release {
            Err(e) => {
                details.window.set_update_error(e.into());
                UpdateStep::Failed
            }
            Ok(release) if crate::compare_semver(&release.tag_name, CURRENT) <= 0 => UpdateStep::UpToDate,
            // It is here already and only has to be applied.
            Ok(release) if crate::compare_semver(&release.tag_name, &details.window.get_update_staged()) == 0 => {
                UpdateStep::None
            }
            Ok(release) => {
                self.url.replace(download_of(&release, crate::is_portable_app()));
                details.window.set_update_version(release.tag_name.into());
                details.window.set_update_notes(release.body.unwrap_or_default().replace('\r', "").into());
                UpdateStep::Available
            }
        };
        self.set_step(details, step);
    }

    pub fn download(&self, details: &Details) {
        let Some(url) = self.url.borrow().clone() else {
            details.window.set_update_error(details.strings().update_error.into());
            return self.set_step(details, UpdateStep::DownloadFailed);
        };
        details.window.set_update_percent(0);
        crate::set_download_state(Download::Running(0));
        self.set_step(details, UpdateStep::Downloading);
        spawn(async move {
            if let Err(e) = crate::start_update_download(url).await {
                crate::set_download_state(Download::Failed(e));
            }
        });
    }

    pub fn install_staged(&self, details: &Details) {
        self.set_step(details, UpdateStep::Installing);
        std::thread::spawn(|| crate::apply_staged_update_now());
    }
}

/// The file for this kind of installation: the program alone, or the installer.
fn download_of(release: &LatestReleaseInfo, portable: bool) -> Option<String> {
    let named = |exact: &str, setup: bool| {
        let names = || release.assets.iter().map(|asset| (asset.name.to_lowercase(), asset));
        names()
            .find(|(name, _)| name == exact)
            .or_else(|| names().find(|(name, _)| name.ends_with(".exe") && name.contains("setup") == setup))
            .map(|(_, asset)| asset.browser_download_url.clone())
    };
    let installer = || named("deepnodecopy_setup.exe", true);
    if portable { named("deepnodecopy.exe", false).or_else(installer) } else { installer() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReleaseAssetInfo;

    #[test]
    fn each_kind_of_installation_gets_its_file() {
        let release = |names: &[&str]| LatestReleaseInfo {
            tag_name: "v9.0.0".into(),
            name: String::new(),
            body: None,
            html_url: String::new(),
            assets: names
                .iter()
                .map(|name| ReleaseAssetInfo { name: name.to_string(), browser_download_url: format!("url/{name}"), size: 1 })
                .collect(),
        };
        let both = release(&["DeepNodeCopy_Setup.exe", "notes.txt", "DeepNodeCopy.exe"]);
        assert_eq!(download_of(&both, true).as_deref(), Some("url/DeepNodeCopy.exe"));
        assert_eq!(download_of(&both, false).as_deref(), Some("url/DeepNodeCopy_Setup.exe"));
        let installer_only = release(&["DeepNode_1.0_x64-setup.exe"]);
        assert_eq!(download_of(&installer_only, true).as_deref(), Some("url/DeepNode_1.0_x64-setup.exe"));
        assert_eq!(download_of(&release(&["a.msi"]), false), None);
    }
}
