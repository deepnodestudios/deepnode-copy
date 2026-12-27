//! What the program is, and whether there is a newer version of it.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use crate::platform::spawn;

use crate::details::{self, Details};
use crate::jobs::{self, Update};
use crate::texts::error_text;
use crate::ui::{AboutTexts, DetailsWindow, UpdateStep};
use crate::{log_engine, Download, LatestReleaseInfo};

const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub struct About {
    /// Counts the questions to the server; only the last answer counts.
    request: Cell<u32>,
    /// Where the newer version can be downloaded.
    url: RefCell<Option<String>>,
    looked_for_staged: Cell<Instant>,
    /// The settings page asks by itself once.
    asked: Cell<bool>,
}

impl About {
    pub fn new(window: &DetailsWindow) -> Self {
        window.on_open_site(|| {
            if let Err(e) = crate::open_external_url("https://deepnodestudios.net/deepnodecopy/") {
                log_engine(&format!("the web site could not be opened: {e}"));
            }
        });
        window.on_update_mail(|| {
            if let Err(e) = crate::open_external_url("mailto:deepnodestudios@gmail.com") {
                log_engine(&format!("the mail program could not be opened: {e}"));
            }
        });
        Self {
            request: Cell::new(0),
            url: RefCell::default(),
            looked_for_staged: Cell::new(Instant::now()),
            asked: Cell::new(false),
        }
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
        });
    }

    fn set_step(&self, details: &Details, step: UpdateStep) {
        details.window.set_update_step(step);
        self.show_texts(details);
    }

    pub fn opened(&self, details: &Details) {
        self.look_for_staged(details);
        if !self.asked.replace(true) {
            self.check(details);
        }
    }

    fn look_for_staged(&self, details: &Details) {
        self.looked_for_staged.set(Instant::now());
        details.window.set_update_staged(crate::staged_update().unwrap_or_default().into());
    }

    /// While the settings page is open.
    pub fn tick(&self, details: &Details) {
        if self.looked_for_staged.get().elapsed() > Duration::from_secs(2) {
            self.look_for_staged(details);
        }
        match details.window.get_update_step() {
            UpdateStep::Downloading => {}
            // Put off by something else than this page.
            UpdateStep::Waiting if !details.state.jobs().update_waits() && !details.state.is_busy() => {
                return self.put_off(details);
            }
            _ => return,
        }
        match crate::download_state() {
            Download::Idle => {}
            Download::Running(percent) => {
                details.window.set_update_percent(percent as i32);
                self.show_texts(details);
            }
            Download::Failed(reason) => {
                details.window.set_update_error(error_text(details.code(), &reason).into());
                self.set_step(details, UpdateStep::DownloadFailed);
            }
            Download::Ready => self.install(details, Update::Downloaded),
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
                details.window.set_update_error(error_text(details.code(), &e).into());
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
        #[cfg(unix)]
        {
            // No installer there: the web site has the current version.
            if let Err(e) = crate::open_external_url("https://deepnodestudios.net/deepnodecopy/") {
                details.window.set_update_error(error_text(details.code(), &e.to_string()).into());
                self.set_step(details, UpdateStep::DownloadFailed);
            }
            return;
        }
        #[cfg(windows)]
        {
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
    }

    pub fn install_staged(&self, details: &Details) {
        self.install(details, Update::Staged);
    }

    /// Ends the app, but not before everything is copied.
    fn install(&self, details: &Details, update: Update) {
        // An answer of the server that is still under way would hide what happens now.
        self.request.set(self.request.get() + 1);
        jobs::install_update(&details.app, &details.state, update);
        let waits = details.state.jobs().update_waits();
        self.set_step(details, if waits { UpdateStep::Waiting } else { UpdateStep::Installing });
    }

    /// The user would rather not have it installed right after the transfer.
    pub fn keep_for_later(&self, details: &Details) {
        if details.state.jobs().put_off_update() {
            self.put_off(details);
        }
    }

    /// Back to where the user can decide.
    pub fn put_off(&self, details: &Details) {
        let downloaded = matches!(crate::download_state(), Download::Ready);
        self.set_step(details, if downloaded { UpdateStep::Available } else { UpdateStep::None });
    }

    pub fn installs(&self, details: &Details) {
        self.set_step(details, UpdateStep::Installing);
    }

    #[cfg(windows)]
    pub fn show_install_error(&self, details: &Details, reason: String) {
        details.window.set_update_error(error_text(details.code(), &reason).into());
        self.set_step(details, UpdateStep::DownloadFailed);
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
