//! Reads the diff pane's diff on a worker thread, so moving through a list never waits on git.

use std::{
    cell::OnceCell,
    path::{Path, PathBuf},
    slice,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use crate::{
    app::{Diff, DirFile, Section},
    git::{
        Repo,
        diff::Side,
        status::{Change, Entry, File},
    },
    paint::Snapshots,
};

/// A diff to read, as owned data so it can cross to the worker.
pub(crate) enum DiffJob {
    /// The selected file's, a section per side it changed on.
    File(File),
    /// Each file under the selected directory, in tree order.
    Dir { path: PathBuf, files: Vec<File> },
    /// An open commit's file, against `base`.
    Commit {
        base: String,
        commit: String,
        entry: Entry,
    },
    /// Each of an open commit's files under the directory at `path`, in tree order, against `base`.
    CommitDir {
        base: String,
        commit: String,
        path: PathBuf,
        entries: Vec<Entry>,
    },
}

impl DiffJob {
    #[tracing::instrument(skip_all)]
    fn run(self, repo: &Repo) -> Diff {
        match self {
            Self::File(file) => Diff::File {
                sections: Self::sections(repo, &file.path, slice::from_ref(&file))
                    .into_iter()
                    .flatten()
                    .collect(),
                path: Some(file.path),
            },
            Self::Dir { path, files } => {
                let sections = Self::sections(repo, &path, &files);
                Diff::Dir {
                    path,
                    files: files
                        .into_iter()
                        .map(DirFile::Worktree)
                        .zip(sections)
                        .collect(),
                }
            }
            Self::Commit {
                base,
                commit,
                entry,
            } => Diff::File {
                path: None,
                sections: vec![Section::new(
                    None,
                    Snapshots::commit(&base, &commit, &entry),
                    repo.commit_diff(&base, &commit, &entry),
                )],
            },
            Self::CommitDir {
                base,
                commit,
                path,
                entries,
            } => {
                let diffs = OnceCell::new();
                let section = |entry: &Entry| {
                    let snapshots = Snapshots::commit(&base, &commit, entry);
                    if let Change::Renamed { .. } = entry.change {
                        return Section::new(
                            None,
                            snapshots,
                            repo.commit_diff(&base, &commit, entry),
                        );
                    }
                    let diffs = diffs.get_or_init(|| {
                        repo.commit_diffs(&base, &commit, &path)
                            .map_err(|report| report.format_current_context().to_string())
                    });
                    match diffs {
                        Ok(diffs) => Section::new(None, snapshots, diffs.of(&entry.path)),
                        Err(message) => Section {
                            side: None,
                            snapshots,
                            diff: Err(message.clone()),
                        },
                    }
                };
                Diff::Dir {
                    files: entries
                        .into_iter()
                        .map(|entry| {
                            let sections = vec![section(&entry)];
                            (DirFile::Commit(entry), sections)
                        })
                        .collect(),
                    path,
                }
            }
        }
    }

    /// Each of `files`' sections, one per side it changed on. A modified, added or deleted file's diff is picked
    /// out of one diff of `pathspec` per side, read when first needed; a rename and an untracked file need a
    /// call each.
    fn sections(repo: &Repo, pathspec: &Path, files: &[File]) -> Vec<Vec<Section>> {
        let (unstaged, staged) = (OnceCell::new(), OnceCell::new());
        let section = |side, entry: &Entry| {
            let snapshots = Snapshots::side(side, entry);
            match (side, &entry.change) {
                (Side::Unstaged, Change::Untracked) => {
                    Section::new(Some(side), snapshots, repo.diff_untracked(&entry.path))
                }
                (side, Change::Renamed { from }) => Section::new(
                    Some(side),
                    snapshots,
                    repo.diff_rename(from, &entry.path, side),
                ),
                (side, _) => {
                    let read = match side {
                        Side::Unstaged => &unstaged,
                        Side::Staged => &staged,
                    };
                    let diffs = read.get_or_init(|| {
                        repo.diffs(pathspec, side)
                            .map_err(|report| report.format_current_context().to_string())
                    });
                    match diffs {
                        Ok(diffs) => Section::new(Some(side), snapshots, diffs.of(&entry.path)),
                        Err(message) => Section {
                            side: Some(side),
                            snapshots,
                            diff: Err(message.clone()),
                        },
                    }
                }
            }
        };
        files
            .iter()
            .map(|file| {
                file.sides()
                    .map(|(side, entry)| section(side, entry))
                    .collect()
            })
            .collect()
    }
}

/// A job for the worker, where to send its diff, and the trace to record its reads in.
struct Request {
    job: DiffJob,
    reply: Sender<Diff>,
    trace: Dispatch,
}

/// Hands diff jobs to the worker, keeping a receiver for the latest only, so a superseded diff is never shown.
pub(crate) struct DiffLoader {
    jobs: Sender<Request>,
    pending: Option<Receiver<Diff>>,
}

impl DiffLoader {
    /// Starts the worker, which reads with its own `repo` until the loader is dropped.
    pub(crate) fn spawn(repo: Repo) -> rootcause::Result<Self> {
        let (jobs, requests) = mpsc::channel();
        thread::Builder::new()
            .name("diff".to_owned())
            .spawn(move || Self::work(&repo, &requests))
            .context("spawning the diff reader")?;
        Ok(Self {
            jobs,
            pending: None,
        })
    }

    /// Reads each request's diff, skipping any superseded by a later one already queued.
    fn work(repo: &Repo, requests: &Receiver<Request>) {
        requests.iter().for_each(|first| {
            let request = requests.try_iter().last().unwrap_or(first);
            dispatcher::with_default(&request.trace, || {
                // Note: the send fails only once the job is superseded, when nothing waits for its diff.
                let _ = request.reply.send(request.job.run(repo));
            });
        });
    }

    /// Asks for `job`'s diff in place of any still pending.
    pub(crate) fn load(&mut self, job: DiffJob) {
        let (reply, diff) = mpsc::channel();
        let trace = dispatcher::get_default(Dispatch::clone);
        // Note: the send fails only once the worker has stopped, dropping `reply`, which the receive then reports.
        let _ = self.jobs.send(Request { job, reply, trace });
        self.pending = Some(diff);
    }

    /// Forgets any pending diff, for a selection with none to read.
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The pending diff, if it has been read.
    pub(crate) fn poll(&mut self) -> Option<Diff> {
        let diff = match self.pending.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            received => received.unwrap_or_else(|_| Self::stopped()),
        };
        self.pending = None;
        Some(diff)
    }

    /// The pending diff, waiting for it to be read.
    pub(crate) fn settle(&mut self) -> Option<Diff> {
        let diff = self.pending.take()?.recv();
        Some(diff.unwrap_or_else(|_| Self::stopped()))
    }

    /// Shown in place of a diff once the worker has stopped, which only a panic in it does.
    fn stopped() -> Diff {
        Diff::File {
            path: None,
            sections: vec![Section {
                side: None,
                snapshots: Snapshots::default(),
                diff: Err("the diff reader stopped; restart gunt to read diffs".to_owned()),
            }],
        }
    }
}
