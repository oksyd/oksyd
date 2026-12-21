//! At most one search running and one pending. Results are published on
//! the Slint thread only if they still belong to the current input.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use slint::ComponentHandle;

use crate::{
    providers::files::FileSnapshot,
    search::{self, LauncherResult, SearchLabels},
    ui::{I18n, LauncherWindow},
    worker::{self, RecoverLock},
};

use super::{State, present_results, set_launcher_status};

pub(super) enum Work {
    Files {
        input: String,
        files: FileSnapshot,
        favorites: BTreeSet<String>,
    },
    Calculator(String),
}

impl Work {
    fn evaluate(self, labels: &SearchLabels) -> Vec<LauncherResult> {
        match self {
            Self::Files {
                input,
                files,
                favorites,
            } => search::file_results(&input, &files, labels, &favorites),
            Self::Calculator(input) => search::calculator_results(&input, labels),
        }
    }
}

pub(super) struct Request {
    pub work: Work,
    pub labels: SearchLabels,
    pub selected_id: Option<String>,
}

#[derive(Default)]
pub(in crate::application) struct SearchJobs {
    epoch: u64,
    active: bool,
    pending: bool,
    queued: Option<Request>,
    accept: bool,
}

impl SearchJobs {
    pub(in crate::application) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.queued = None;
        self.pending = false;
        self.accept = false;
    }

    pub(super) fn accept_current(&mut self) {
        self.accept = self.pending;
    }

    pub(super) fn submit(&mut self, request: Request) -> bool {
        self.cancel();
        self.queued = Some(request);
        self.pending = true;
        !std::mem::replace(&mut self.active, true)
    }

    fn take_next(&mut self) -> Option<(u64, Request)> {
        let request = self.queued.take();
        self.active = request.is_some();
        request.map(|item| (self.epoch, item))
    }

    fn complete(&mut self, epoch: u64) -> Option<bool> {
        if self.epoch != epoch || !self.pending {
            return None;
        }
        self.pending = false;
        Some(std::mem::take(&mut self.accept))
    }

    fn runner_unavailable(&mut self) {
        self.cancel();
        self.active = false;
    }
}

pub(super) fn start(launcher: &LauncherWindow, state: &Arc<Mutex<State>>) {
    let weak = launcher.as_weak();
    let jobs = state.clone();
    let runner = async move {
        loop {
            let next = jobs.lock_recover().search_jobs.take_next();
            let Some((
                epoch,
                Request {
                    work,
                    labels,
                    selected_id,
                },
            )) = next
            else {
                return;
            };
            let generation = match &work {
                Work::Files { files, .. } => Some(files.status.generation),
                Work::Calculator(_) => None,
            };
            let result = worker::unblock("oksyd-search", move || Ok(work.evaluate(&labels))).await;
            let Some(launcher) = weak.upgrade() else {
                return;
            };
            let (accepted, outdated) = {
                let mut state = jobs.lock_recover();
                let Some(accepted) = state.search_jobs.complete(epoch) else {
                    continue;
                };
                (
                    accepted,
                    generation.is_some_and(|value| state.files.status().generation != value),
                )
            };
            if outdated {
                // A notification for the newer snapshot triggers a refresh.
                launcher.set_search_pending(false);
                continue;
            }
            let results = match result {
                Ok(results) => results,
                Err(error) => {
                    search_failed(&launcher, &error);
                    continue;
                }
            };
            let activate = accepted && !results.is_empty();
            present_results(
                &launcher,
                &jobs,
                results,
                selected_id.as_deref(),
                generation,
            );
            if activate && launcher.window().is_visible() && !launcher.get_busy() {
                launcher.invoke_activate_result(launcher.get_selected_index());
            }
        }
    };
    if let Err(error) = slint::spawn_local(runner) {
        state.lock_recover().search_jobs.runner_unavailable();
        search_failed(launcher, &error);
    }
}

fn search_failed(launcher: &LauncherWindow, error: &dyn std::fmt::Display) {
    crate::diagnostics::error("launcher search", &format!("{error:#}"));
    launcher.set_search_pending(false);
    set_launcher_status(
        launcher,
        launcher.global::<I18n>().invoke_search_failed(),
        true,
    );
}

#[cfg(test)]
mod tests {
    use super::SearchJobs;

    #[test]
    fn failed_search_allows_a_fresh_request_without_inheriting_enter()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{I18n, LauncherWindow, Request, Work};
        use slint::ComponentHandle;

        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let launcher = LauncherWindow::new()?;
        let request = || Request {
            work: Work::Calculator("1+1".into()),
            labels: super::super::search_labels(&launcher.global::<I18n>()),
            selected_id: None,
        };
        let mut jobs = SearchJobs::default();
        assert!(jobs.submit(request()));
        jobs.accept_current();
        let first = jobs.epoch();
        launcher.set_search_pending(true);
        jobs.runner_unavailable();
        super::search_failed(&launcher, &"test worker unavailable");
        assert!(!launcher.get_search_pending());
        assert!(launcher.get_status_error());
        assert!(jobs.submit(request()));
        let (second, _) = jobs.take_next().unwrap();
        assert_eq!(jobs.complete(first), None);
        assert_eq!(jobs.complete(second), Some(false));
        assert!(jobs.take_next().is_none());
        assert!(jobs.submit(request()));
        Ok(())
    }

    #[test]
    fn completion_never_accepts_a_dismissed_or_superseded_query() {
        let mut jobs = SearchJobs {
            pending: true,
            ..Default::default()
        };
        jobs.accept_current();
        let first = jobs.epoch;
        jobs.cancel();
        assert_eq!(jobs.complete(first), None);
        jobs.pending = true;
        assert_eq!(jobs.complete(jobs.epoch), Some(false));
        jobs.cancel();
        jobs.pending = true;
        jobs.accept_current();
        assert_eq!(jobs.complete(jobs.epoch), Some(true));
        assert_eq!(jobs.complete(jobs.epoch), None);
    }
}
