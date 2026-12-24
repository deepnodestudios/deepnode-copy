//! The queue of copies and moves: which one runs, what happens when it ends or is canceled, and
//! when the app may close. The screens only show it and pass on what the user clicks.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tauri::AppHandle;

use crate::screens::{self, Screen};
use crate::settings::TransferSettings;
use crate::{details, log_engine, signals, AppState, TransferRequest};

/// A copy or move that waits for its turn.
#[derive(Clone, Debug)]
pub struct Job {
    pub sources: Vec<String>,
    pub destination: String,
    pub mode: String,
    /// Instead of the user's setting, for this job only.
    pub conflict_policy: Option<String>,
    /// `None`: the user's settings at the time the job starts.
    pub settings: Option<TransferSettings>,
}

/// A new version the user wants now. Installing it ends the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    /// It came in the background and would be installed when the app closes.
    Staged,
    /// The user had it downloaded.
    Downloaded,
}

#[derive(Default)]
pub struct Jobs {
    waiting: VecDeque<Job>,
    /// Failures in jobs that already finished while others were waiting.
    failures: usize,
    /// A canceled transfer is being wound up; nothing starts until that is done.
    canceling: bool,
    /// Arrived when the app was already closing: for the next process.
    late: Vec<Job>,
    /// To be installed once everything is copied.
    update: Option<Update>,
}

/// What the windows show of the queue.
#[derive(Clone, Debug, PartialEq)]
pub struct QueueView {
    pub count: usize,
    pub next: Option<String>,
    pub failures: usize,
}

impl Jobs {
    pub fn view(&self) -> QueueView {
        QueueView {
            count: self.waiting.len(),
            next: self.waiting.front().and_then(|job| job.sources.first().cloned()),
            failures: self.failures,
        }
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    pub fn is_canceling(&self) -> bool {
        self.canceling
    }

    /// Takes a job unless the app is closing. True when it can start at once.
    fn add(&mut self, job: Job, closing: bool, busy: bool) -> bool {
        if closing {
            self.late.push(job);
            return false;
        }
        let idle = !busy && !self.canceling && self.waiting.is_empty();
        if idle {
            self.failures = 0;
        }
        self.waiting.push_back(job);
        idle
    }

    /// Counts the failures of a transfer that others wait for: they start without asking anyone.
    fn count_failures(&mut self, failures: usize) {
        if !self.waiting.is_empty() {
            self.failures += failures;
        }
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
        self.waiting.is_empty() && !self.canceling
    }

    /// The update that can be installed now that a transfer is over. When files failed the user
    /// has to see that, and decides about the update once more.
    fn take_update(&mut self, went_well: bool) -> Option<Update> {
        let went_well = went_well && self.failures == 0;
        if self.nothing_left() { self.update.take().filter(|_| went_well) } else { None }
    }
}

/// Tells open choice windows whether a new job would have to wait.
fn announce(state: &AppState) {
    let waiting = state.jobs().waiting() > 0;
    signals::set(&state.transfer_signal, signals::TRANSFER_ACTIVE, waiting || state.is_busy());
}

/// Queues a job, starts it when nothing else runs, and shows what is going on. `at` is where the
/// choice window was. Must be called on the main thread.
pub fn add(app: &AppHandle, state: &AppState, job: Job, at: Option<(i32, i32)>) {
    let next = {
        let mut jobs = state.jobs();
        let closing = state.closing.load(Ordering::SeqCst);
        let starts = jobs.add(job, closing, state.is_busy());
        if closing {
            log_engine("job arrived while the app closes, keeping it for the next process");
            return;
        }
        if starts { take_next(&mut jobs, state) } else { None }
    };
    if let Some(job) = next {
        state.transfer_state.blocking_lock().begin(&job.sources, &job.destination);
        screens::show_compact(app, state, at);
        run(app, state, job);
    } else {
        log_engine("a transfer is active, the job waits in the queue");
        screens::bring_to_front(app, state);
        announce(state);
    }
}

pub fn clear(state: &AppState) {
    state.jobs().waiting.clear();
    announce(state);
}

/// Reserves the engine for a transfer the user starts directly. `ended` has to follow.
pub fn claim(state: &AppState) -> bool {
    let claimed = {
        let jobs = state.jobs();
        !jobs.canceling && !state.closing.load(Ordering::SeqCst) && state.claim_transfer()
    };
    if claimed {
        announce(state);
    }
    claimed
}

/// The next waiting job, with the engine reserved for it.
fn take_next(jobs: &mut Jobs, state: &AppState) -> Option<Job> {
    let ready = !jobs.canceling && !jobs.waiting.is_empty() && !state.closing.load(Ordering::SeqCst);
    if ready && state.claim_transfer() {
        jobs.waiting.pop_front()
    } else {
        None
    }
}

fn start_next(app: &AppHandle, state: &AppState) {
    let next = take_next(&mut state.jobs(), state);
    match next {
        Some(job) => run(app, state, job),
        None => announce(state),
    }
}

fn run(app: &AppHandle, state: &AppState, job: Job) {
    announce(state);
    let (app, state) = (app.clone(), state.clone());
    tauri::async_runtime::spawn(async move {
        state.transfer_state.lock().await.begin(&job.sources, &job.destination);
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
            exclude_paths: Vec::new(),
        };
        if let Err(reason) = crate::begin_transfer(&app, &state, request).await {
            log_engine(&format!("job could not start: {reason}"));
            {
                let mut transfer = state.transfer_state.lock().await;
                if state.cancel_flag.load(Ordering::SeqCst) {
                    transfer.status = "canceled".to_string();
                } else {
                    transfer.status = "failed".to_string();
                    transfer.error = Some(reason);
                }
            }
            ended(&app, &state).await;
        }
    });
}

/// To be called once nothing of a transfer runs any more, however it ended.
pub async fn ended(app: &AppHandle, state: &AppState) {
    let (status, failed_files, error) = {
        let mut transfer = state.transfer_state.lock().await;
        if transfer.is_active() {
            // The worker is gone without a word: it crashed.
            transfer.status = "failed".to_string();
        }
        (transfer.status.clone(), transfer.stats.failed_files, transfer.error.take())
    };
    let (last, update, put_off) = {
        let mut jobs = state.jobs();
        match status.as_str() {
            "failed" => jobs.count_failures(1),
            "completed" => jobs.count_failures(failed_files),
            _ => {}
        }
        let wanted = jobs.update_waits();
        let update = jobs.take_update(status == "completed" && failed_files == 0);
        // Released under the queue's lock: a job added now sees either a busy app or this queue.
        // For an update the engine stays reserved.
        if update.is_none() {
            state.release_transfer();
        }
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
    start_next(app, state);
}

/// Installs an update, which ends the app. What is copied or waits for its turn comes first.
pub fn install_update(app: &AppHandle, state: &AppState, update: Update) {
    {
        let mut jobs = state.jobs();
        if !jobs.nothing_left() || !state.reserve() {
            log_engine("the update waits until everything is copied");
            jobs.update = Some(update);
            return;
        }
    }
    let (app, state) = (app.clone(), state.clone());
    tauri::async_runtime::spawn(async move { change_over(&app, &state, update).await });
}

/// Ends the app for an update. The engine is reserved, so jobs that arrive have to wait: for the
/// next process, or for this one if the installer does not start.
async fn change_over(app: &AppHandle, state: &AppState, update: Update) {
    details::post(|details| details.about().installs(details));
    if update == Update::Downloaded {
        // Checks the signature, which takes a moment.
        let started = tauri::async_runtime::spawn_blocking(crate::install_app_update).await;
        if let Err(reason) = started.unwrap_or_else(|e| Err(e.to_string())) {
            log_engine(&format!("the update could not be installed: {reason}"));
            details::post(move |details| details.about().show_install_error(details, reason));
            state.release_transfer();
            return start_next(app, state);
        }
    }
    {
        let mut jobs = state.jobs();
        if state.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        let waiting = std::mem::take(&mut jobs.waiting);
        jobs.late.extend(waiting);
    }
    crate::finish_closing(app.clone(), state.clone()).await;
}

/// Cancels the running transfer. The next job follows; without one the app closes.
pub async fn cancel(app: &AppHandle, state: &AppState) {
    if std::mem::replace(&mut state.jobs().canceling, true) {
        return; // clicked twice
    }
    crate::stop_transfer(state).await;
    // Decided in one step: a job arriving right now either starts here or in the next process.
    let (update, closes) = {
        let mut jobs = state.jobs();
        jobs.canceling = false;
        let update = jobs.take_update(true).filter(|_| state.reserve());
        let closes = update.is_none() && jobs.waiting.is_empty() && !state.closing.swap(true, Ordering::SeqCst);
        (update, closes)
    };
    if let Some(update) = update {
        change_over(app, state, update).await;
    } else if closes {
        crate::finish_closing(app.clone(), state.clone()).await;
    } else {
        start_next(app, state);
    }
}

/// Closes the app unless there is something left to do.
pub fn close_if_idle(app: &AppHandle, state: &AppState) {
    {
        let jobs = state.jobs();
        if state.is_busy() || jobs.canceling || !jobs.waiting.is_empty() || state.closing.swap(true, Ordering::SeqCst) {
            return;
        }
    }
    tauri::async_runtime::spawn(crate::finish_closing(app.clone(), state.clone()));
}

/// "Close when finished". The small window has its own countdown, which the user can hold.
pub fn close_when_finished(app: &AppHandle, state: &AppState) {
    let (app, state) = (app.clone(), state.clone());
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        if state.screen() == Screen::Details {
            close_if_idle(&app, &state);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(source: &str) -> Job {
        Job {
            sources: vec![source.into()],
            destination: r"D:\Yedek".into(),
            mode: "copy".into(),
            conflict_policy: None,
            settings: None,
        }
    }

    #[test]
    fn jobs_wait_while_one_runs_and_start_in_order() {
        let mut jobs = Jobs::default();
        assert!(jobs.add(job("a"), false, false), "an idle app starts at once");
        assert_eq!(jobs.waiting.pop_front().unwrap().sources, ["a"]);
        assert!(!jobs.add(job("b"), false, true));
        assert!(!jobs.add(job("c"), false, true));
        assert_eq!(jobs.view(), QueueView { count: 2, next: Some("b".into()), failures: 0 });
        assert!(!jobs.add(job("d"), false, false), "others are first even between two transfers");
    }

    #[test]
    fn nothing_starts_while_a_transfer_is_being_canceled() {
        let mut jobs = Jobs { canceling: true, ..Default::default() };
        assert!(!jobs.add(job("a"), false, false));
        assert_eq!(jobs.waiting(), 1);
    }

    #[test]
    fn jobs_arriving_while_closing_are_kept_for_the_next_process() {
        let mut jobs = Jobs::default();
        assert!(!jobs.add(job("a"), true, false));
        assert_eq!(jobs.waiting(), 0);
        assert_eq!(jobs.take_late().len(), 1);
        assert!(jobs.take_late().is_empty());
    }

    #[test]
    fn an_update_waits_until_everything_is_copied() {
        let mut jobs = Jobs { update: Some(Update::Staged), ..Default::default() };
        jobs.add(job("b"), false, true);
        assert_eq!(jobs.take_update(true), None, "another job is waiting");
        jobs.waiting.clear();
        jobs.canceling = true;
        assert_eq!(jobs.take_update(true), None, "the canceled one is still being wound up");
        jobs.canceling = false;
        assert_eq!(jobs.take_update(true), Some(Update::Staged));
        assert!(!jobs.update_waits(), "it is installed once");
    }

    #[test]
    fn an_update_does_not_close_the_app_over_files_that_failed() {
        let mut jobs = Jobs { update: Some(Update::Downloaded), ..Default::default() };
        assert_eq!(jobs.take_update(false), None);
        assert!(!jobs.update_waits(), "the user decides again");

        let mut jobs = Jobs { update: Some(Update::Downloaded), ..Default::default() };
        jobs.add(job("b"), false, true);
        jobs.count_failures(2);
        assert_eq!(jobs.take_update(true), None);
        assert!(jobs.update_waits(), "nothing is decided before the last job");
        jobs.waiting.clear();
        assert_eq!(jobs.take_update(true), None, "an earlier job had failures");
        assert!(!jobs.update_waits());
    }

    #[test]
    fn failures_count_only_with_jobs_behind_them_and_until_a_new_start() {
        let mut jobs = Jobs::default();
        jobs.count_failures(3);
        assert_eq!(jobs.view().failures, 0, "the finished transfer itself shows them");
        jobs.add(job("a"), false, true);
        jobs.count_failures(2);
        assert_eq!(jobs.view().failures, 2);
        jobs.waiting.clear();
        jobs.add(job("b"), false, false);
        assert_eq!(jobs.view().failures, 0);
    }
}
