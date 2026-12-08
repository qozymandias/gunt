//! Re-reads status and the log on a worker thread, so a slow git never holds up keys.

use std::{
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
    time::Instant,
};

use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use crate::{
    git::{
        IndexWrite, Repo,
        log::{History, Refs},
        status::Status,
    },
    switch::QUIET_WAIT,
};

/// A refresh to make, as owned data so it can cross to the worker.
#[derive(Debug, Clone)]
pub(crate) struct RefreshJob {
    /// `None` leaves the log as it is.
    pub(crate) log: Option<LogJob>,
    pub(crate) index: IndexWrite,
}

/// The log as last read, which a refresh re-reads from the current `HEAD`.
#[derive(Debug, Clone)]
pub(crate) struct LogJob {
    /// The `HEAD` and refs the shown history was read with; `None` when it failed to read.
    pub(crate) shown: Option<(Option<String>, Refs)>,
    pub(crate) pages: usize,
    /// The selected commit's full id, read on for when new commits push it past the pages read.
    pub(crate) selected: Option<String>,
}

/// What a refresh read.
pub(crate) struct Refreshed {
    pub(crate) log: LogRefresh,
    pub(crate) status: Result<Status, String>,
}

pub(crate) enum LogRefresh {
    /// Not asked for, or `HEAD` and the refs have not moved.
    Unchanged,
    Read {
        history: Box<History>,
        /// The pages asked for: a history paged further meanwhile has commits this one may lack.
        pages: usize,
        /// The commit read on for: one selected meanwhile may be past the pages read.
        selected: Option<String>,
    },
    Failed(String),
}

impl RefreshJob {
    #[tracing::instrument(name = "refresh", skip_all)]
    fn run(self, repo: &Repo) -> Refreshed {
        Refreshed {
            log: self.log.map_or(LogRefresh::Unchanged, |log| log.run(repo)),
            status: repo
                .status_with(self.index)
                .map_err(|report| report.format_current_context().to_string()),
        }
    }

    /// This job, still asking for whatever `superseded` asked for.
    fn absorb(self, superseded: Self) -> Self {
        Self {
            log: self.log.or(superseded.log),
            index: match (self.index, superseded.index) {
                (IndexWrite::Skip, IndexWrite::Skip) => IndexWrite::Skip,
                _ => IndexWrite::Save,
            },
        }
    }
}

impl LogJob {
    #[tracing::instrument(name = "refresh_log", skip_all)]
    pub(crate) fn run(self, repo: &Repo) -> LogRefresh {
        let pages = self.pages;
        let selected = self.selected.clone();
        match self.read(repo) {
            Ok(Some(history)) => LogRefresh::Read {
                history: Box::new(history),
                pages,
                selected,
            },
            Ok(None) => LogRefresh::Unchanged,
            Err(report) => LogRefresh::Failed(report.format_current_context().to_string()),
        }
    }

    /// As many pages as were read, and one more if the selected commit is not among them; `None` for an unmoved
    /// `HEAD` and unmoved refs.
    fn read(self, repo: &Repo) -> rootcause::Result<Option<History>> {
        let head = repo.head()?;
        let refs = repo.refs()?;
        if self
            .shown
            .is_some_and(|shown| shown.0 == head && shown.1 == refs)
        {
            return Ok(None);
        }
        let mut history = History::read_at(repo, head, refs, self.pages)?;
        if self
            .selected
            .is_some_and(|id| history.position(&id).is_none())
        {
            history.load_next_page(repo)?;
        }
        Ok(Some(history))
    }
}

/// A job for the worker, where to send what it read, and the trace to record its reads in.
struct Request {
    job: RefreshJob,
    reply: Sender<Refreshed>,
    trace: Dispatch,
}

/// The refresh waited on, and what it asked for, which a later one must ask for too.
struct Pending {
    job: RefreshJob,
    refreshed: Receiver<Refreshed>,
    /// When the first of the refreshes this one superseded was asked for.
    since: Instant,
    /// Whether it has run long enough to say so on screen.
    noticed: bool,
}

/// Hands refreshes to the worker, keeping a receiver for the latest only, so a superseded one is never shown.
pub(crate) struct RefreshLoader {
    jobs: Sender<Request>,
    pending: Option<Pending>,
}

impl RefreshLoader {
    /// Starts the worker, which reads with its own `repo` until the loader is dropped.
    pub(crate) fn spawn(repo: Repo) -> rootcause::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        thread::Builder::new()
            .name("refresh".to_owned())
            .spawn(move || Self::work(&repo, &requests))
            .context("spawning the refresh reader")?;
        Ok(Self {
            jobs,
            pending: None,
        })
    }

    /// Reads each request, skipping any superseded by a later one already queued.
    fn work(repo: &Repo, requests: &Receiver<Request>) {
        requests.iter().for_each(|first| {
            let request = requests.try_iter().last().unwrap_or(first);
            dispatcher::with_default(&request.trace, || {
                // Note: the send fails only once the job is superseded, when nothing waits for what it read.
                let _ = request.reply.send(request.job.run(repo));
            });
        });
    }

    /// Asks for `job` in place of any refresh still pending, along with whatever that one asked for.
    pub(crate) fn load(&mut self, job: RefreshJob) {
        let (job, since, noticed) = match self.pending.take() {
            Some(pending) => (job.absorb(pending.job), pending.since, pending.noticed),
            None => (job, Instant::now(), false),
        };
        let (reply, refreshed) = mpsc::channel();
        let trace = dispatcher::get_default(Dispatch::clone);
        // Note: the send fails only once the worker has stopped, dropping `reply`, which the receive then reports.
        let _ = self.jobs.send(Request {
            job: job.clone(),
            reply,
            trace,
        });
        self.pending = Some(Pending {
            job,
            refreshed,
            since,
            noticed,
        });
    }

    /// Whether the pending refresh has, by `now`, run long enough to say so on screen; true the first time only.
    pub(crate) fn notice(&mut self, now: Instant) -> bool {
        match &mut self.pending {
            Some(pending)
                if !pending.noticed
                    && now.saturating_duration_since(pending.since) >= QUIET_WAIT =>
            {
                pending.noticed = true;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn is_noticed(&self) -> bool {
        self.pending.as_ref().is_some_and(|pending| pending.noticed)
    }

    /// The pending refresh, if it has been read.
    pub(crate) fn poll(&mut self) -> Option<Refreshed> {
        let refreshed = match self.pending.as_ref()?.refreshed.try_recv() {
            Err(TryRecvError::Empty) => return None,
            received => received.unwrap_or_else(|_| Self::stopped()),
        };
        self.pending = None;
        Some(refreshed)
    }

    /// The pending refresh, waiting for it to be read.
    pub(crate) fn settle(&mut self) -> Option<Refreshed> {
        let refreshed = self.pending.take()?.refreshed.recv();
        Some(refreshed.unwrap_or_else(|_| Self::stopped()))
    }

    /// Read in place of a refresh once the worker has stopped, which only a panic in it does.
    fn stopped() -> Refreshed {
        Refreshed {
            log: LogRefresh::Unchanged,
            status: Err("the refresh reader stopped; restart gunt to refresh".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempRepo;

    #[test]
    fn a_refresh_asked_for_while_another_is_pending_reads_whatever_both_asked_for() {
        let repo = TempRepo::new();
        repo.write("a", "1\n");
        repo.commit_all();
        let mut loader = RefreshLoader::spawn(repo.repo()).unwrap();
        loader.load(RefreshJob {
            log: Some(LogJob {
                shown: None,
                pages: 1,
                selected: None,
            }),
            index: IndexWrite::Skip,
        });

        loader.load(RefreshJob {
            log: None,
            index: IndexWrite::Skip,
        });

        assert!(matches!(
            loader.settle().map(|refreshed| refreshed.log),
            Some(LogRefresh::Read { .. })
        ));
    }

    #[test]
    fn a_refresh_is_noticed_once_it_has_run_for_the_quiet_wait_and_stays_so_when_superseded() {
        let repo = TempRepo::new();
        let mut loader = RefreshLoader::spawn(repo.repo()).unwrap();
        let job = RefreshJob {
            log: None,
            index: IndexWrite::Skip,
        };
        loader.load(job.clone());
        let since = loader.pending.as_ref().unwrap().since;

        let noticed = [
            loader.notice(since + QUIET_WAIT / 2),
            loader.notice(since + QUIET_WAIT),
            loader.notice(since + QUIET_WAIT * 2),
        ];
        loader.load(job);

        assert_eq!((noticed, loader.is_noticed()), ([false, true, false], true));
    }

    #[test]
    fn a_refresh_saves_the_index_when_any_it_supersedes_would_have() {
        let skip = RefreshJob {
            log: None,
            index: IndexWrite::Skip,
        };
        let save = RefreshJob {
            log: None,
            index: IndexWrite::Save,
        };

        assert_eq!(
            [
                skip.clone().absorb(save.clone()).index,
                save.clone().absorb(skip.clone()).index,
                skip.clone().absorb(skip).index,
            ],
            [IndexWrite::Save, IndexWrite::Save, IndexWrite::Skip]
        );
    }
}
