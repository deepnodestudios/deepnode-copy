//! The list of copies and moves: which ones run side by side, which ones wait and for what, what
//! happens when one ends or is canceled, and when the app may close. The screens only show it and
//! pass on what the user clicks.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use deepnode_core::io::{DiskDetector, Medium};

use crate::desk::last_part;
use crate::platform::AppHandle;
use crate::screens::{self, Screen};
use crate::settings::TransferSettings;
use crate::{details, log_engine, signals, AppState, CurrentTransferState, FilePhase, Transfer, TransferRequest};

/// Finished transfers of earlier rounds that stay on the list.
const KEPT: usize = 20;

/// A copy or move as it was asked for.
#[derive(Clone, Debug, Default)]
pub struct Job {
    pub sources: Vec<String>,
    pub destination: String,
    pub mode: String,
    /// Instead of the user's setting, for this job only.
    pub conflict_policy: Option<String>,
    /// `None`: the user's settings at the time the job starts.
    pub settings: Option<TransferSettings>,
    /// Files and folders below the sources that the user took out.
    pub exclude_paths: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Waiting,
    Running,
    /// Still being wound up.
    Canceling,
    Over,
}

/// A new version the user wants now. Installing it ends the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    /// It came in the background and would be installed when the app closes.
    Staged,
    /// The user had it downloaded.
    Downloaded,
}

/// A disk or server the job reads or writes, and what the user calls it.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    medium: Medium,
    name: String,
}

struct Entry {
    transfer: Transfer,
    job: Arc<Job>,
    phase: Phase,
    places: Vec<Place>,
    /// Only the files that failed before.
    again: bool,
    /// Jobs that ran or waited together belong to the same round.
    round: u32,
    failures: usize,
    /// Everything is copied and it has been decided what the computer does then.
    wrapped_up: bool,
    /// Tells choice windows which disks are in use, for as long as they are.
    signals: Vec<signals::Signal>,
}

#[derive(Default)]
pub struct Jobs {
    entries: Vec<Entry>,
    last_id: u64,
    round: u32,
    /// An update is being installed; nothing may start.
    reserved: bool,
    /// Arrived when the app was already closing: for the next process.
    late: Vec<Job>,
    /// To be installed once everything is copied.
    update: Option<Update>,
    /// The transfer the windows should turn to, and how often that has changed.
    focus: (u64, u64),
}

/// What the small window says about the jobs it does not show.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Others {
    pub waiting: usize,
    pub running: usize,
    pub failures: usize,
}

/// A line of the list.
#[derive(Clone)]
pub struct Listed {
    pub transfer: Transfer,
    pub job: Arc<Job>,
    pub phase: Phase,
    /// Of the jobs that belong together at the moment.
    pub recent: bool,
    /// The disk a waiting job needs and another one uses.
    pub waits_for: Option<String>,
    /// A running transfer reads or writes files this waiting job needs.
    pub same_files: bool,
    /// Name of the disk or mount point the first source lies on.
    pub from: Option<String>,
    /// It waits to copy only what failed before.
    pub again: bool,
}

impl Listed {
    /// Stands for the transfer the user still prepares.
    pub fn nothing() -> Self {
        Self {
            transfer: Transfer::default(),
            job: Arc::default(),
            phase: Phase::Waiting,
            recent: true,
            waits_for: None,
            same_files: false,
            from: None,
            again: false,
        }
    }
}

/// Why a waiting job cannot be started by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is not waiting any more, or the app is about to close.
    TooLate,
    /// It needs files that a running transfer is writing or moving.
    SameFiles,
}

impl Entry {
    fn holds_disks(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Canceling)
    }
}

impl Jobs {
    fn entry(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.transfer.id == id)
    }

    pub fn transfer(&self, id: u64) -> Option<Transfer> {
        self.entries.iter().find(|entry| entry.transfer.id == id).map(|entry| entry.transfer.clone())
    }

    pub fn transfers(&self) -> Vec<Transfer> {
        self.entries.iter().map(|entry| entry.transfer.clone()).collect()
    }

    pub fn list(&self) -> Vec<Listed> {
        let line = |entry: &Entry| Listed {
            transfer: entry.transfer.clone(),
            job: entry.job.clone(),
            phase: entry.phase,
            recent: entry.round == self.round,
            waits_for: (entry.phase == Phase::Waiting).then(|| self.occupied(entry)).flatten(),
            // Asked several times a second: only when no disk explains the waiting.
            same_files: entry.phase == Phase::Waiting && self.occupied(entry).is_none() && self.shares_running_files(entry),
            from: entry.places.first().map(|place| place.name.clone()),
            again: entry.again,
        };
        self.entries.iter().map(line).collect()
    }

    pub fn others(&self, shown: Option<u64>) -> Others {
        let mut others = Others::default();
        for entry in self.entries.iter().filter(|entry| Some(entry.transfer.id) != shown) {
            match entry.phase {
                Phase::Waiting => others.waiting += 1,
                Phase::Running | Phase::Canceling => others.running += 1,
                Phase::Over if entry.round == self.round => others.failures += entry.failures,
                Phase::Over => {}
            }
        }
        others
    }

    /// Something is copied, or an update keeps everything from starting.
    pub fn is_busy(&self) -> bool {
        self.reserved || self.entries.iter().any(Entry::holds_disks)
    }

    pub fn holds_disks(&self, id: u64) -> bool {
        self.entries.iter().any(|entry| entry.transfer.id == id && entry.holds_disks())
    }

    pub fn phase(&self, id: u64) -> Option<Phase> {
        self.entries.iter().find(|entry| entry.transfer.id == id).map(|entry| entry.phase)
    }

    pub fn is_reserved(&self) -> bool {
        self.reserved
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn focus(&self) -> (u64, u64) {
        self.focus
    }

    pub fn focus_on(&mut self, id: u64) {
        self.focus = (self.focus.0 + 1, id);
    }

    /// Takes a job unless the app is closing.
    fn add(&mut self, job: Job, places: Vec<Place>, closing: bool) -> Option<u64> {
        if closing {
            self.late.push(job);
            return None;
        }
        self.begin_round();
        self.last_id += 1;
        let entry = Entry {
            transfer: Transfer::new(self.last_id, &job.sources, &job.destination),
            job: Arc::new(job),
            phase: Phase::Waiting,
            places,
            again: false,
            round: self.round,
            failures: 0,
            wrapped_up: false,
            signals: Vec::new(),
        };
        self.entries.push(entry);
        Some(self.last_id)
    }

    /// With nothing left to do, what comes now does not belong to what was before.
    fn begin_round(&mut self) {
        if !self.nothing_left() {
            return;
        }
        self.round += 1;
        let over = self.entries.len();
        self.entries.drain(..over.saturating_sub(KEPT));
    }

    /// Has the files copied again that failed. They wait for their disks like any other job.
    fn repeat(&mut self, id: u64) -> bool {
        if self.entry(id).is_none_or(|entry| entry.phase != Phase::Over) {
            return false;
        }
        self.begin_round();
        let round = self.round;
        let Some(entry) = self.entry(id) else { return false };
        (entry.phase, entry.again, entry.round) = (Phase::Waiting, true, round);
        (entry.failures, entry.wrapped_up) = (0, false);
        true
    }

    /// The disk this job would have to share with a running one.
    fn occupied(&self, entry: &Entry) -> Option<String> {
        let shared = |place: &&Place| {
            let running = self.entries.iter().filter(|other| other.holds_disks() && other.transfer.id != entry.transfer.id);
            running.flat_map(|other| &other.places).any(|other| other.medium.may_be_same(&place.medium))
        };
        entry.places.iter().find(shared).map(|place| place.name.clone())
    }

    /// Whether a running or canceling transfer reads or writes any of this job's files.
    fn shares_running_files(&self, entry: &Entry) -> bool {
        self.entries
            .iter()
            .filter(|other| other.holds_disks() && other.transfer.id != entry.transfer.id)
            .any(|other| share_files(&entry.job, &other.job))
    }

    /// The first waiting job whose disks and files nobody uses. From here on it runs.
    fn take_ready(&mut self) -> Option<Start> {
        if self.reserved {
            return None;
        }
        let ready = |entry: &Entry| {
            entry.phase == Phase::Waiting && self.occupied(entry).is_none() && !self.shares_running_files(entry)
        };
        let id = self.entries.iter().find(|entry| ready(entry))?.transfer.id;
        self.take(id)
    }

    fn take(&mut self, id: u64) -> Option<Start> {
        let entry = self.entry(id)?;
        entry.phase = Phase::Running;
        entry.transfer.reset_controls();
        entry.signals = entry.places.iter().filter_map(|place| signals::Signal::of_medium(&place.medium)).collect();
        Some(Start { transfer: entry.transfer.clone(), job: entry.job.clone(), again: std::mem::take(&mut entry.again) })
    }

    /// The same for a job the user does not want to wait any longer. Sharing a disk only makes both
    /// slower; sharing files would spoil them.
    fn take_now(&mut self, id: u64) -> Result<Start, Refusal> {
        let entry = self.entries.iter().find(|entry| entry.transfer.id == id && entry.phase == Phase::Waiting);
        let Some(entry) = entry.filter(|_| !self.reserved) else { return Err(Refusal::TooLate) };
        if self.shares_running_files(entry) {
            return Err(Refusal::SameFiles);
        }
        self.take(id).ok_or(Refusal::TooLate)
    }

    fn finish(&mut self, id: u64, failures: usize) {
        if let Some(entry) = self.entry(id) {
            (entry.phase, entry.failures) = (Phase::Over, failures);
            entry.signals.clear();
        }
    }

    /// Takes a job off the list that does not run. A retry that waits goes back to what it was.
    pub fn remove(&mut self, id: u64) {
        if self.entry(id).is_some_and(|entry| entry.phase == Phase::Waiting && entry.again) {
            return self.finish(id, 0);
        }
        self.entries.retain(|entry| entry.transfer.id != id || entry.holds_disks());
    }

    pub fn clear_waiting(&mut self) {
        let waiting = |entry: &&Entry| entry.phase == Phase::Waiting;
        let ids: Vec<u64> = self.entries.iter().filter(waiting).map(|entry| entry.transfer.id).collect();
        ids.into_iter().for_each(|id| self.remove(id));
    }

    pub fn clear_finished(&mut self) {
        self.entries.retain(|entry| entry.phase != Phase::Over);
    }

    /// Changes what a waiting job copies. Without sources nothing is left of it.
    pub fn change_waiting(&mut self, id: u64, sources: Vec<String>, exclude_paths: Vec<PathBuf>) {
        if sources.is_empty() {
            return self.remove(id);
        }
        if let Some(entry) = self.entry(id).filter(|entry| entry.phase == Phase::Waiting && !entry.again) {
            let job = Arc::make_mut(&mut entry.job);
            (job.sources, job.exclude_paths) = (sources, exclude_paths);
        }
    }

    /// True for the last one of the jobs that ran or waited together. Of two that end at the same
    /// moment exactly one is the last.
    pub fn wrap_up(&mut self, id: u64) -> bool {
        if let Some(entry) = self.entry(id) {
            entry.wrapped_up = true;
        }
        self.entries.iter().all(|entry| entry.phase == Phase::Over || entry.wrapped_up)
    }

    pub fn take_late(&mut self) -> Vec<Job> {
        std::mem::take(&mut self.late)
    }

    /// The user does not want the update right after the transfer any more, or it cannot be then.
    pub fn put_off_update(&mut self) -> bool {
        self.update.take().is_some()
    }

    pub fn update_waits(&self) -> bool {
        self.update.is_some()
    }

    fn nothing_left(&self) -> bool {
        self.entries.iter().all(|entry| entry.phase == Phase::Over)
    }

    /// The update that can be installed now that a transfer is over; nothing starts any more then.
    /// When files failed the user has to see that, and decides about the update once more.
    fn take_update(&mut self, went_well: bool) -> Option<Update> {
        if !self.nothing_left() {
            return None;
        }
        let went_well = went_well && self.others(None).failures == 0;
        let update = self.update.take().filter(|_| went_well);
        self.reserved |= update.is_some();
        update
    }
}

/// A job that has been given its disks.
struct Start {
    transfer: Transfer,
    job: Arc<Job>,
    again: bool,
}

/// The disks a job needs. They are asked for by drive, however many files there are.
#[cfg(windows)]
fn places_of(sources: &[String], destination: &String) -> Vec<Place> {
    let paths = sources.iter().filter(|source| !source.starts_with('*')).chain([destination]);
    let mut seen = HashSet::new();
    let mut places: Vec<Place> = Vec::new();
    for path in paths {
        let name = drive_of(path);
        if seen.insert(name.to_lowercase()) {
            places.push(Place { medium: DiskDetector::medium(Path::new(path)), name });
        }
    }
    places
}

/// The disks a job needs. Asked once per distinct parent folder of the sources and for the
/// destination, keeping one place per medium.
#[cfg(unix)]
fn places_of(sources: &[String], destination: &String) -> Vec<Place> {
    let source_folders = sources.iter().filter(|source| !source.starts_with('*')).map(|source| {
        source_folder(Path::new(source))
    });
    let mut asked = HashSet::new();
    let mut places: Vec<Place> = Vec::new();
    for path in source_folders.chain([Path::new(destination)]) {
        if !asked.insert(path) {
            continue;
        }
        let medium = DiskDetector::medium(path);
        if !places.iter().any(|place| place.medium == medium) {
            places.push(Place { medium, name: drive_of(&path.to_string_lossy()) });
        }
    }
    places
}

#[cfg(unix)]
fn source_folder(path: &Path) -> &Path {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| std::fs::symlink_metadata(path).ok().map(|meta| meta.dev());
    match path.parent() {
        // A whole disk, such as /media/usb: its folder is on another one.
        Some(parent) if device(path).is_some() && device(path) != device(parent) => path,
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        Some(_) => Path::new("."),
        None => path,
    }
}

#[cfg(windows)]
pub fn disks_of(sources: &[String], destination: &String) -> Vec<Medium> {
    places_of(sources, destination).into_iter().map(|place| place.medium).collect()
}

/// `D:` or `\\server\share` on Windows; the mount point's name on unix.
pub fn drive_of(path: &str) -> String {
    #[cfg(windows)]
    {
        let path = path.replace('/', "\\");
        match path.strip_prefix(r"\\") {
            Some(share) => format!(r"\\{}", share.splitn(3, '\\').take(2).collect::<Vec<_>>().join("\\")),
            None => path.split('\\').next().unwrap_or_default().to_uppercase(),
        }
    }
    #[cfg(unix)]
    {
        mount_name(Path::new(path))
    }
}

/// Last part of the mount point holding `path`, or `/` for the root filesystem.
#[cfg(unix)]
fn mount_name(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    if path.as_os_str().is_empty() {
        return String::new();
    }
    let mut probe = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return String::new(),
        }
    };
    let dev = loop {
        if let Ok(meta) = std::fs::metadata(&probe) {
            break meta.dev();
        }
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
            _ => return String::new(),
        }
    };
    let mut mount = std::fs::canonicalize(&probe).unwrap_or(probe);
    while let Some(parent) = mount.parent() {
        if parent == mount {
            break;
        }
        if std::fs::metadata(parent).is_ok_and(|meta| meta.dev() == dev) {
            mount = parent.to_path_buf();
        } else {
            break;
        }
    }
    mount
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

/// Whether one of them writes or moves something the other one reads or writes.
fn share_files(one: &Job, other: &Job) -> bool {
    #[cfg(windows)]
    const SEP: char = '\\';
    #[cfg(unix)]
    const SEP: char = '/';
    let normalized = |path: &str| {
        #[cfg(windows)]
        { path.replace('/', "\\").trim_end_matches('\\').to_lowercase() }
        // Case-insensitive on purpose so mixed-case overlaps still serialize; `\` is part of a name.
        #[cfg(unix)]
        { path.trim_end_matches('/').to_lowercase() }
    };
    let read = |job: &Job| -> HashSet<String> { job.sources.iter().map(|source| normalized(source)).collect() };
    let written = |job: &Job| -> HashSet<String> {
        let target = normalized(&job.destination);
        let copies = job.sources.iter().map(|source| match normalized(last_part(source)) {
            #[cfg(windows)]
            drive if drive.ends_with(':') => target.clone(), // all of a drive goes right into the folder
            #[cfg(unix)]
            root if root.is_empty() => target.clone(), // all of `/` goes right into the folder
            name => format!("{target}{SEP}{name}"),
        });
        let moved = job.sources.iter().filter(|_| job.mode == "move").map(|source| normalized(source));
        copies.chain(moved).collect()
    };
    // Also when one lies somewhere below the other.
    let inside = |paths: &HashSet<String>, others: &HashSet<String>| {
        let above = |path: &str| {
            let mut path = Some(path);
            std::iter::from_fn(move || {
                let this = path?;
                path = this.rsplit_once(SEP).map(|(parent, _)| parent);
                Some(this)
            })
            .any(|parent| others.contains(parent))
        };
        paths.iter().any(|path| above(path))
    };
    let meet = |a: &HashSet<String>, b: &HashSet<String>| inside(a, b) || inside(b, a);
    let (mine, theirs) = (written(one), written(other));
    meet(&mine, &theirs) || meet(&mine, &read(other)) || meet(&read(one), &theirs)
}

/// What can be seen of a transfer at a glance.
#[derive(Clone, Debug, Default)]
pub struct Glance {
    pub status: String,
    pub asking: bool,
    /// What is done with the current file once its bytes are copied.
    pub phase: Option<FilePhase>,
    pub stats: deepnode_core::engine::stats::TransferStats,
}

impl Glance {
    pub fn of(transfer: &CurrentTransferState) -> Self {
        Self {
            status: transfer.status.clone(),
            asking: transfer.active_conflict.is_some(),
            phase: transfer.phase,
            stats: transfer.stats.clone(),
        }
    }

    pub fn has_failed(&self) -> bool {
        self.status == "failed" || (self.status == "completed" && self.stats.failed_files > 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    Nothing,
    /// The sizes are still unknown.
    Scanning,
    Running,
    Paused,
    /// Waits for the user.
    Asking,
    Failed,
}

/// All transfers together, for places that have room for one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overview {
    pub mood: Mood,
    /// 0 to 1.
    pub share: f32,
}

impl Overview {
    pub fn of<'a>(transfers: impl Iterator<Item = (Phase, bool, &'a Glance)>) -> Self {
        let (mut running, mut failed) = (Vec::new(), false);
        for (phase, recent, glance) in transfers {
            match phase {
                Phase::Running => running.push(glance),
                Phase::Over => failed |= recent && glance.has_failed(),
                Phase::Waiting | Phase::Canceling => {}
            }
        }
        let every = |status: &str| running.iter().all(|glance| glance.status == status);
        let mood = match running.len() {
            0 if failed => Mood::Failed,
            0 => Mood::Nothing,
            _ if running.iter().any(|glance| glance.asking) => Mood::Asking,
            _ if every("scanning") => Mood::Scanning,
            _ if every("paused") => Mood::Paused,
            _ => Mood::Running,
        };
        let (mut done, mut all) = (0.0, 0.0);
        for glance in running {
            let size = glance.stats.total_bytes as f64;
            done += size * f64::from(glance.stats.overall_percentage) / 100.0;
            all += size;
        }
        Self { mood, share: if all > 0.0 { (done / all).clamp(0.0, 1.0) as f32 } else { 0.0 } }
    }
}

/// Tells open choice windows whether a new job may have to wait, and an installer that it has to.
fn announce(state: &AppState) {
    let active = {
        let jobs = state.jobs();
        jobs.is_busy() || jobs.others(None).waiting > 0
    };
    signals::set(&state.transfer_signal, signals::TRANSFER_ACTIVE, active);
}

/// Puts a job on the list, starts it when its disks are free, and shows what is going on. `at` is
/// where the choice window was.
pub fn add(app: &AppHandle, state: &AppState, job: Job, at: Option<(i32, i32)>) -> Option<u64> {
    let places = places_of(&job.sources, &job.destination);
    let (id, first) = {
        let mut jobs = state.jobs();
        let first = !jobs.is_busy();
        let Some(id) = jobs.add(job, places, state.closing.load(Ordering::SeqCst)) else {
            log_engine("job arrived while the app closes, keeping it for the next process");
            return None;
        };
        jobs.focus_on(id);
        (id, first)
    };
    start_ready(app, state);
    if first && state.screen() != Screen::Details {
        screens::show_compact(app, state, at);
    } else {
        screens::bring_to_front(app, state);
    }
    Some(id)
}

/// Runs the files again that failed last time.
pub fn retry(app: &AppHandle, state: &AppState, id: u64) {
    if !state.closing.load(Ordering::SeqCst) && state.jobs().repeat(id) {
        start_ready(app, state);
    }
}

/// Starts a waiting job although another one uses its disk.
pub fn start_now(app: &AppHandle, state: &AppState, id: u64) -> Result<(), Refusal> {
    let start = {
        let mut jobs = state.jobs();
        if state.closing.load(Ordering::SeqCst) {
            return Err(Refusal::TooLate);
        }
        jobs.take_now(id)?
    };
    run(app, state, start);
    announce(state);
    Ok(())
}

pub fn clear_waiting(state: &AppState) {
    state.jobs().clear_waiting();
    announce(state);
}

pub fn remove(state: &AppState, id: u64) {
    state.jobs().remove(id);
    announce(state);
}

/// Starts every waiting job whose disks are free.
fn start_ready(app: &AppHandle, state: &AppState) {
    loop {
        let start = {
            let mut jobs = state.jobs();
            if state.closing.load(Ordering::SeqCst) { None } else { jobs.take_ready() }
        };
        match start {
            Some(start) => run(app, state, start),
            None => break,
        }
    }
    announce(state);
}

fn run(app: &AppHandle, state: &AppState, start: Start) {
    let Start { transfer, job, again } = start;
    log_engine(&format!("transfer {} starts", transfer.id));
    state.transfer_claimed.notify_one();
    let (app, state) = (app.clone(), state.clone());
    crate::platform::spawn(async move {
        // One that could not even start has no files to repeat.
        let again = again && !transfer.last_failed_items.lock().await.is_empty();
        let started = if again {
            crate::begin_retry(&app, &state, &transfer).await
        } else {
            transfer.state.lock().await.begin(&job.sources, &job.destination);
            let job = Arc::unwrap_or_clone(job);
            let mut settings = match job.settings {
                Some(settings) => settings,
                None => screens::transfer_settings(&app, &state).await,
            };
            if let Some(policy) = job.conflict_policy {
                settings.conflict_policy = policy;
            }
            let request = TransferRequest {
                sources: job.sources,
                destination: job.destination,
                mode: job.mode,
                settings,
                exclude_paths: job.exclude_paths,
            };
            crate::begin_transfer(&app, &state, &transfer, request).await
        };
        if let Err(reason) = started {
            log_engine(&format!("job could not start: {reason}"));
            {
                let mut now = transfer.state.lock().await;
                if transfer.cancel_flag.load(Ordering::SeqCst) {
                    now.status = "canceled".to_string();
                } else {
                    now.status = "failed".to_string();
                    now.error = Some(reason);
                }
            }
            ended(&app, &state, &transfer).await;
        }
    });
}

/// To be called once nothing of a transfer runs any more, however it ended.
pub async fn ended(app: &AppHandle, state: &AppState, transfer: &Transfer) {
    let (status, failed_files, error) = {
        let mut now = transfer.state.lock().await;
        if now.is_active() {
            // The worker is gone without a word: it crashed.
            now.status = "failed".to_string();
        }
        (now.status.clone(), now.stats.failed_files, now.error.take())
    };
    let (last, update, put_off) = {
        let mut jobs = state.jobs();
        let failures = match status.as_str() {
            "failed" => failed_files.max(1),
            "completed" => failed_files,
            _ => 0,
        };
        jobs.finish(transfer.id, failures);
        let wanted = jobs.update_waits();
        // Decided under the lock: a job added now sees either a reserved app or this list.
        let update = jobs.take_update(failures == 0);
        (jobs.nothing_left(), update, wanted && update.is_none() && !jobs.update_waits())
    };
    if let Some(update) = update {
        return change_over(app, state, update).await;
    }
    if put_off {
        log_engine("the update is put off: not everything could be copied");
        details::post(|details| details.about().put_off(details));
    }
    if let Some(reason) = error.filter(|_| last) {
        screens::show_failure(state, reason);
    }
    start_ready(app, state);
}

/// Installs an update, which ends the app. What is copied or waits for its turn comes first.
pub fn install_update(app: &AppHandle, state: &AppState, update: Update) {
    {
        let mut jobs = state.jobs();
        if !jobs.nothing_left() || jobs.reserved {
            log_engine("the update waits until everything is copied");
            jobs.update = Some(update);
            return;
        }
        jobs.reserved = true;
    }
    let (app, state) = (app.clone(), state.clone());
    crate::platform::spawn(async move { change_over(&app, &state, update).await });
}

/// Ends the app for an update. Everything is reserved, so jobs that arrive have to wait: for the
/// next process, or for this one if the installer does not start.
async fn change_over(app: &AppHandle, state: &AppState, update: Update) {
    details::post(|details| details.about().installs(details));
    #[cfg(windows)]
    if update == Update::Downloaded {
        // Checks the signature, which takes a moment.
        let started = crate::platform::spawn_blocking(crate::install_app_update).await;
        if let Err(reason) = started.unwrap_or_else(|e| Err(e.to_string())) {
            log_engine(&format!("the update could not be installed: {reason}"));
            details::post(move |details| details.about().show_install_error(details, reason));
            state.jobs().reserved = false;
            return start_ready(app, state);
        }
    }
    {
        let mut jobs = state.jobs();
        if state.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        let waiting = jobs.entries.extract_if(.., |entry| entry.phase == Phase::Waiting && !entry.again);
        let waiting: Vec<Job> = waiting.map(|entry| (*entry.job).clone()).collect();
        jobs.late.extend(waiting);
    }
    crate::REOPEN_AFTER_UPDATE.store(update == Update::Staged, Ordering::SeqCst);
    crate::finish_closing(app.clone(), state.clone()).await;
}

/// Cancels a running transfer. With nothing else to do the small window closes, and the app with it;
/// the large one stays, for it has more to show.
pub async fn cancel(app: &AppHandle, state: &AppState, id: u64) {
    let transfer = {
        let mut jobs = state.jobs();
        let Some(entry) = jobs.entry(id).filter(|entry| entry.phase == Phase::Running) else {
            return; // clicked twice
        };
        entry.phase = Phase::Canceling;
        entry.transfer.clone()
    };
    crate::stop_transfer(state, &transfer).await;
    // Decided in one step: a job arriving right now either starts here or in the next process.
    let closes = {
        let jobs = state.jobs();
        let others = jobs.others(Some(id));
        let alone = others.waiting + others.running == 0 && !jobs.reserved;
        alone && state.screen() != Screen::Details && !state.closing.swap(true, Ordering::SeqCst)
    };
    if closes {
        crate::finish_closing(app.clone(), state.clone()).await;
    }
}

/// Closes the app unless there is something left to do.
pub fn close_if_idle(app: &AppHandle, state: &AppState) {
    {
        let jobs = state.jobs();
        if jobs.is_busy() || !jobs.nothing_left() || state.closing.swap(true, Ordering::SeqCst) {
            return;
        }
    }
    crate::platform::spawn(crate::finish_closing(app.clone(), state.clone()));
}

/// "Close when finished". The small window has its own countdown, which the user can hold.
pub fn close_when_finished(app: &AppHandle, state: &AppState) {
    let (app, state) = (app.clone(), state.clone());
    crate::platform::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        if state.screen() == Screen::Details {
            close_if_idle(&app, &state);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(source: &str, destination: &str) -> Job {
        Job { sources: vec![source.into()], destination: destination.into(), mode: "copy".into(), ..Default::default() }
    }

    fn disks(numbers: &[u32]) -> Vec<Place> {
        numbers.iter().map(|&n| Place { medium: Medium::Device(900, n), name: format!("disk {n}") }).collect()
    }

    /// Adds a job on these disks and starts whatever can start.
    fn add(jobs: &mut Jobs, numbers: &[u32]) -> u64 {
        let id = jobs.add(job(&format!(r"C:\{}", jobs.last_id), r"D:\Yedek"), disks(numbers), false).unwrap();
        start(jobs);
        id
    }

    fn start(jobs: &mut Jobs) -> Vec<u64> {
        std::iter::from_fn(|| jobs.take_ready()).map(|start| start.transfer.id).collect()
    }

    fn phases(jobs: &Jobs) -> Vec<Phase> {
        jobs.entries.iter().map(|entry| entry.phase).collect()
    }

    use Phase::{Canceling, Over, Running, Waiting};

    #[test]
    fn jobs_on_other_disks_start_at_once_and_the_rest_in_order() {
        let mut jobs = Jobs::default();
        let first = add(&mut jobs, &[1, 2]);
        add(&mut jobs, &[3, 2]);
        add(&mut jobs, &[2, 1]);
        add(&mut jobs, &[4, 5]);
        assert_eq!(phases(&jobs), [Running, Waiting, Waiting, Running]);
        assert_eq!(jobs.others(Some(first)), Others { waiting: 2, running: 1, failures: 0 });
        assert_eq!(jobs.list()[1].waits_for.as_deref(), Some("disk 2"));
        jobs.finish(first, 0);
        start(&mut jobs);
        assert_eq!(phases(&jobs), [Over, Running, Waiting, Running]);
    }

    #[test]
    fn a_job_on_an_unknown_disk_waits() {
        let mut jobs = Jobs::default();
        add(&mut jobs, &[1]);
        jobs.add(job("a", "b"), vec![Place { medium: Medium::Unknown, name: "X:".into() }], false);
        assert!(start(&mut jobs).is_empty());
    }

    #[test]
    fn a_canceled_transfer_keeps_its_disks_until_it_is_wound_up() {
        let mut jobs = Jobs::default();
        let first = add(&mut jobs, &[1]);
        add(&mut jobs, &[1]);
        jobs.entry(first).unwrap().phase = Canceling;
        assert!(start(&mut jobs).is_empty());
        jobs.finish(first, 0);
        assert_eq!(start(&mut jobs), [2]);
    }

    #[test]
    fn a_waiting_job_can_be_started_by_hand_unless_it_needs_the_same_files() {
        let mut jobs = Jobs::default();
        for (source, target) in [("E:/Part4", "F:/Film"), ("G:/Part6", "F:/Film"), ("F:/Film/Part4/a.mkv", "G:/")] {
            jobs.add(job(source, target), disks(&[1]), false);
        }
        assert_eq!(start(&mut jobs), [1]);
        assert!(jobs.take_now(2).is_ok());
        assert_eq!(jobs.take_now(3).err(), Some(Refusal::SameFiles));
        assert_eq!(jobs.take_now(2).err(), Some(Refusal::TooLate), "it runs already");
        assert_eq!(phases(&jobs), [Running, Running, Waiting]);
    }

    #[test]
    fn a_waiting_job_waits_when_it_shares_files_even_on_other_disks() {
        let mut jobs = Jobs::default();
        let first = jobs.add(job("E:/Part4", "F:/Film"), disks(&[1]), false).unwrap();
        jobs.add(job("F:/Film/Part4/a.mkv", "G:/Out"), disks(&[2]), false);
        assert_eq!(start(&mut jobs), [first]);
        assert_eq!(phases(&jobs), [Running, Waiting]);
        let listed = jobs.list();
        assert_eq!((listed[1].waits_for.as_deref(), listed[1].same_files), (None, true));
        jobs.finish(first, 0);
        assert_eq!(start(&mut jobs), [2]);
    }

    #[test]
    fn jobs_share_files_when_one_writes_what_the_other_uses() {
        let moved = |source, target| Job { mode: "move".into(), ..job(source, target) };
        let base = job("E:/Part4", "F:/Film");
        assert!(share_files(&base, &job("G:/part4/", "f:/film/")), "the same folder is written twice");
        assert!(share_files(&base, &job("F:/Film", "G:/")), "what is being written would be read");
        assert!(share_files(&base, &job("G:/a", "F:/Film/Part4/alt")));
        assert!(share_files(&base, &moved("E:/Part4/a.mkv", "G:/")), "it would be moved away");
        assert!(!share_files(&base, &job("E:/Part4", "G:/")), "both only read it");
        assert!(!share_files(&base, &job("G:/Part40", "F:/Film")));
        #[cfg(windows)]
        {
            assert!(share_files(&job(r"E:\Part4", r"F:\Film"), &job(r"G:\part4\", "f:/film/")));
            assert!(share_files(&base, &job(r"G:\", r"F:\Film")), "a whole drive may contain that name");
        }
        #[cfg(unix)]
        {
            assert!(share_files(&job("/mnt/a/Part4", "/mnt/b/Film"), &job("/", "/mnt/b/Film")));
            // Backslashes are ordinary characters on unix, not separators.
            assert!(!share_files(&job(r"/mnt/a/x\y", "/mnt/b/out"), &job("/mnt/c/y", "/mnt/b/out")));
        }
    }

    #[test]
    fn jobs_arriving_while_closing_are_kept_for_the_next_process() {
        let mut jobs = Jobs::default();
        assert_eq!(jobs.add(job("a", "b"), vec![], true), None);
        assert!(jobs.is_empty());
        assert_eq!(jobs.take_late().len(), 1);
        assert!(jobs.take_late().is_empty());
    }

    #[test]
    fn an_update_waits_until_everything_is_copied() {
        let mut jobs = Jobs { update: Some(Update::Staged), ..Default::default() };
        let (first, second) = (add(&mut jobs, &[1]), add(&mut jobs, &[2]));
        jobs.finish(first, 0);
        assert_eq!(jobs.take_update(true), None, "another transfer runs");
        jobs.finish(second, 0);
        assert_eq!(jobs.take_update(true), Some(Update::Staged));
        assert!(!jobs.update_waits(), "it is installed once");
        assert_eq!(phases(&jobs), [Over, Over]);
        add(&mut jobs, &[3]);
        assert_eq!(phases(&jobs)[2], Waiting, "nothing starts during the installation");
    }

    #[test]
    fn an_update_does_not_close_the_app_over_files_that_failed() {
        let mut jobs = Jobs { update: Some(Update::Downloaded), ..Default::default() };
        let (first, second) = (add(&mut jobs, &[1]), add(&mut jobs, &[1]));
        jobs.finish(first, 2);
        assert_eq!(jobs.take_update(true), None);
        assert!(jobs.update_waits(), "nothing is decided before the last job");
        jobs.finish(second, 0);
        assert_eq!(jobs.take_update(true), None, "an earlier job had failures");
        assert!(!jobs.update_waits(), "the user decides again");
    }

    #[test]
    fn failures_count_until_a_new_start() {
        let mut jobs = Jobs::default();
        let (first, second) = (add(&mut jobs, &[1]), add(&mut jobs, &[2]));
        jobs.finish(first, 3);
        assert_eq!(jobs.others(Some(first)).failures, 0, "the finished transfer itself shows them");
        assert_eq!(jobs.others(Some(second)).failures, 3);
        jobs.finish(second, 0);
        let third = add(&mut jobs, &[1]);
        assert_eq!(jobs.others(Some(third)).failures, 0);
    }

    #[test]
    fn exactly_one_of_several_transfers_is_the_last() {
        let mut jobs = Jobs::default();
        let (first, second, third) = (add(&mut jobs, &[1]), add(&mut jobs, &[2]), add(&mut jobs, &[2]));
        assert!(!jobs.wrap_up(first));
        assert!(!jobs.wrap_up(second), "one is waiting");
        jobs.remove(third);
        let fourth = add(&mut jobs, &[4]);
        assert!(jobs.wrap_up(fourth));
    }

    #[test]
    fn failed_files_are_repeated_in_turn() {
        let mut jobs = Jobs::default();
        let first = add(&mut jobs, &[1]);
        assert!(!jobs.repeat(first), "it still runs");
        jobs.finish(first, 1);
        add(&mut jobs, &[1]);
        assert!(jobs.repeat(first) && jobs.take_ready().is_none());
        assert_eq!(phases(&jobs), [Waiting, Running]);
        jobs.clear_waiting();
        assert_eq!(phases(&jobs), [Over, Running], "it stays on the list as it was");
        jobs.repeat(first);
        jobs.finish(2, 0);
        assert!(jobs.take_ready().is_some_and(|start| start.again));
    }

    #[test]
    fn a_waiting_job_can_be_changed_or_taken_away_but_a_running_one_stays() {
        let mut jobs = Jobs::default();
        let (first, second) = (add(&mut jobs, &[1]), add(&mut jobs, &[1]));
        jobs.change_waiting(second, vec!["x".into()], vec!["x/a".into()]);
        assert_eq!((jobs.entries[1].job.sources.len(), jobs.entries[1].job.exclude_paths.len()), (1, 1));
        jobs.change_waiting(second, vec![], vec![]);
        jobs.remove(first);
        assert_eq!(phases(&jobs), [Running]);
    }

    #[test]
    fn the_list_does_not_grow_without_end() {
        let mut jobs = Jobs::default();
        for _ in 0..50 {
            let id = add(&mut jobs, &[1]);
            jobs.finish(id, 0);
        }
        assert_eq!(jobs.entries.len(), KEPT + 1);
        jobs.clear_finished();
        assert!(jobs.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn drives_are_named_as_the_user_knows_them() {
        assert_eq!(drive_of(r"f:\Medya\Filmler"), "F:");
        assert_eq!(drive_of(r"\\NAS\film\a\b.mkv"), r"\\NAS\film");
        let places = places_of(&[r"C:\a".into(), r"c:\b".into()], &r"C:\c".into());
        assert_eq!(places.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn unix_places_cover_source_folder_and_destination() {
        let dir = std::env::temp_dir().join(format!("deepnode_places_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt").to_string_lossy().into_owned();
        let b = dir.join("b.txt").to_string_lossy().into_owned();
        let dest = dir.join("out/nested").to_string_lossy().into_owned();

        let expected = Place { medium: DiskDetector::medium(&dir), name: drive_of(&dir.to_string_lossy()) };
        assert!(!expected.name.is_empty());
        assert_eq!(drive_of("/"), "/");
        assert_eq!(drive_of(&dest), expected.name);
        assert_eq!(places_of(&[a, b], &dest), vec![expected]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn all_transfers_together() {
        let glance = |status: &str, percent: f32, size: u64, failed: usize, asking: bool| {
            let mut glance = Glance { status: status.into(), asking, ..Default::default() };
            glance.stats.overall_percentage = percent;
            glance.stats.total_bytes = size;
            glance.stats.failed_files = failed;
            glance
        };
        let (half, slow) = (glance("transferring", 50.0, 300, 0, false), glance("paused", 10.0, 100, 0, false));
        let over = |list: &[(Phase, bool, &Glance)]| Overview::of(list.iter().copied());
        assert_eq!(over(&[(Running, true, &half), (Running, true, &slow)]), Overview { mood: Mood::Running, share: 0.4 });
        assert_eq!(over(&[(Running, true, &slow), (Waiting, true, &half)]), Overview { mood: Mood::Paused, share: 0.1 });
        let asking = glance("transferring", 0.0, 100, 0, true);
        assert_eq!(over(&[(Running, true, &half), (Running, true, &asking)]).mood, Mood::Asking);
        assert_eq!(over(&[(Running, true, &glance("scanning", 0.0, 0, 0, false))]).mood, Mood::Scanning);
        let failed = glance("completed", 100.0, 100, 1, false);
        assert_eq!(over(&[(Over, true, &failed)]).mood, Mood::Failed);
        assert_eq!(over(&[(Over, false, &failed), (Over, true, &glance("canceled", 5.0, 9, 1, false))]).mood, Mood::Nothing);
        assert_eq!(over(&[(Over, true, &failed), (Running, true, &half)]).mood, Mood::Running);
    }
}
