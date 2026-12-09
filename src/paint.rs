//! Syntax highlighting for the diff pane: nvim's spans for the lines of each section's snapshots, asked for on a
//! worker thread so moving through a list never waits on nvim.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    io::ErrorKind,
    ops::Range,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use crate::{
    app::{Diff, Section},
    git::{
        Repo,
        diff::{DiffLine, Hunk, LineKind, Side},
        status::Entry,
    },
    nvim::{Client, Code, Enclosing, Highlight, Span, Theme},
};

/// How many snapshots' highlighting the worker keeps; past it, only those of the last job are kept.
const CACHED_SNAPSHOTS: usize = 64;

/// A job's blobs by revision spec, read in one go.
type Blobs = HashMap<OsString, Option<Vec<u8>>>;

/// Highlighting for the diff shown, under the colourscheme's `theme`.
#[derive(Debug)]
pub(crate) struct Paint {
    pub(crate) theme: Theme,
    /// One per section of the diff in the order drawn, a directory's files' in turn.
    pub(crate) sections: Vec<SectionPaint>,
}

/// One section's spans, by 1-based line number in its old and new snapshots. A line with none is plain.
#[derive(Debug, Default)]
pub(crate) struct SectionPaint {
    pub(crate) old: HashMap<u32, Vec<Span>>,
    pub(crate) new: HashMap<u32, Vec<Span>>,
    /// Whether a snapshot's filetype has no highlighter.
    pub(crate) plain: bool,
    /// By hunk index in the section, what encloses the hunk's first changed line; a hunk in no definition and not
    /// in test code, or whose snapshot nvim cannot parse, has no entry.
    pub(crate) enclosing: HashMap<usize, Enclosing>,
}

impl SectionPaint {
    /// The spans of `line`: a removed line's from the old snapshot, the others' from the new.
    pub(crate) fn spans(&self, line: &DiffLine) -> &[Span] {
        let (side, number) = match line.kind {
            LineKind::Removed => (&self.old, line.old),
            LineKind::Added | LineKind::Context => (&self.new, line.new),
        };
        number
            .and_then(|number| side.get(&number))
            .map_or(&[], Vec::as_slice)
    }
}

/// A version of a file, whose path, relative to the root, also gives its filetype.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    path: PathBuf,
    source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// A blob, by a revision spec such as `HEAD:path`.
    Blob(OsString),
    Worktree,
}

impl Snapshot {
    /// `path` in the tree of `rev`, or in the index when `rev` is `:0`.
    fn blob(rev: &str, path: &Path) -> Self {
        let spec = [rev.as_bytes(), b":", path.as_os_str().as_bytes()].concat();
        Self {
            path: path.to_owned(),
            source: Source::Blob(OsString::from_vec(spec)),
        }
    }

    /// The revision spec of the blob it is, if it is one.
    fn spec(&self) -> Option<&OsStr> {
        match &self.source {
            Source::Blob(spec) => Some(spec),
            Source::Worktree => None,
        }
    }

    /// Its contents, a blob's from `blobs`, read ahead by spec; `None` when it has none to highlight: gone, as after
    /// a change since the diff was read, or not a file, such as a submodule. A symlink's are its target, as git
    /// diffs it.
    fn read(&self, repo: &Repo, blobs: &Blobs) -> rootcause::Result<Option<Vec<u8>>> {
        let path = match &self.source {
            Source::Blob(spec) => match blobs.get(spec) {
                Some(blob) => return Ok(blob.clone()),
                None => bail!("{} was not read ahead", spec.display()),
            },
            Source::Worktree => repo.root().join(&self.path),
        };
        let read = std::fs::symlink_metadata(&path).and_then(|metadata| match metadata {
            metadata if metadata.is_symlink() => {
                std::fs::read_link(&path).map(|target| Some(target.into_os_string().into_vec()))
            }
            metadata if metadata.is_file() => std::fs::read(&path).map(Some),
            _ => Ok(None),
        });
        match read {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            read => Ok(read
                .context("reading a file to highlight")
                .attach(path.display().to_string())?),
        }
    }
}

/// The snapshots a section's old and new lines are in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Snapshots {
    old: Option<Snapshot>,
    new: Option<Snapshot>,
}

impl Snapshots {
    /// `entry`'s on `side`: the index against the worktree, or `HEAD` against the index.
    pub(crate) fn side(side: Side, entry: &Entry) -> Self {
        let (old, new) = match side {
            Side::Unstaged => (
                Snapshot::blob(":0", entry.old_path()),
                Snapshot {
                    path: entry.path.clone(),
                    source: Source::Worktree,
                },
            ),
            Side::Staged => (
                Snapshot::blob("HEAD", entry.old_path()),
                Snapshot::blob(":0", &entry.path),
            ),
        };
        Self {
            old: Some(old),
            new: Some(new),
        }
    }

    /// `entry`'s in `commit` against `base`.
    pub(crate) fn commit(base: &str, commit: &str, entry: &Entry) -> Self {
        Self {
            old: Some(Snapshot::blob(base, entry.old_path())),
            new: Some(Snapshot::blob(commit, &entry.path)),
        }
    }

    /// Whether its file is test code by its path: the new snapshot's, else the old one's.
    pub(crate) fn code(&self) -> Code {
        self.new
            .as_ref()
            .or(self.old.as_ref())
            .map_or(Code::Other, |snapshot| Code::of(&snapshot.path))
    }
}

/// A snapshot's lines to highlight: each 1-based number with the content the diff shows on it, and the hunks, by
/// index in the section, whose first changed line is here, by that line's number.
struct Lines {
    snapshot: Snapshot,
    lines: Vec<(u32, Vec<u8>)>,
    anchors: Vec<(usize, u32)>,
}

impl Lines {
    /// `None` when there is nothing to highlight.
    fn new(
        snapshot: Option<&Snapshot>,
        lines: Vec<(u32, Vec<u8>)>,
        anchors: Vec<(usize, u32)>,
    ) -> Option<Self> {
        let snapshot = snapshot?.clone();
        (!lines.is_empty()).then_some(Self {
            snapshot,
            lines,
            anchors,
        })
    }
}

/// One section's lines to highlight: removed lines in the old snapshot, the others in the new.
struct SectionJob {
    old: Option<Lines>,
    new: Option<Lines>,
}

impl SectionJob {
    fn of(section: &Section) -> Self {
        let number = |line: &DiffLine| match line.kind {
            LineKind::Removed => line.old,
            LineKind::Added | LineKind::Context => line.new,
        };
        let lines = |removed: bool| {
            section
                .hunks()
                .iter()
                .flat_map(Hunk::lines)
                .filter(|line| (line.kind == LineKind::Removed) == removed)
                .filter_map(|line| Some((number(line)?, line.content.clone())))
                .collect()
        };
        let anchors = |removed: bool| {
            section
                .hunks()
                .iter()
                .enumerate()
                .filter_map(|(index, hunk)| {
                    let line = hunk
                        .lines()
                        .iter()
                        .find(|line| line.kind != LineKind::Context)?;
                    ((line.kind == LineKind::Removed) == removed).then_some((index, number(line)?))
                })
                .collect()
        };
        Self {
            old: Lines::new(section.snapshots.old.as_ref(), lines(true), anchors(true)),
            new: Lines::new(section.snapshots.new.as_ref(), lines(false), anchors(false)),
        }
    }
}

/// A diff's lines to highlight, as owned data so it can cross to the worker.
pub(crate) struct PaintJob {
    client: Client,
    /// What the worker cached under an earlier epoch is dropped.
    epoch: u64,
    sections: Vec<SectionJob>,
}

impl PaintJob {
    pub(crate) fn new(client: Client, epoch: u64, diff: &Diff) -> Self {
        let sections = match diff {
            Diff::File { sections, .. } => sections.iter().map(SectionJob::of).collect(),
            Diff::Dir { files, .. } => files
                .iter()
                .flat_map(|(_, sections)| sections)
                .map(SectionJob::of)
                .collect(),
        };
        Self {
            client,
            epoch,
            sections,
        }
    }
}

/// Highlights jobs' snapshots, keeping what nvim gave for each, by path and contents, until the epoch changes.
pub(crate) struct Painter {
    repo: Repo,
    epoch: u64,
    theme: Option<Theme>,
    cache: HashMap<(PathBuf, Vec<u8>), Highlighted>,
    /// Counts jobs, to tell which snapshots the last one used.
    jobs: u64,
}

/// What nvim gave for one snapshot.
#[derive(Default)]
struct Highlighted {
    /// The 0-based lines it was asked about.
    asked: HashSet<usize>,
    spans: HashMap<usize, Vec<Span>>,
    /// The 0-based lines it was asked what encloses.
    scoped: HashSet<usize>,
    enclosing: HashMap<usize, Enclosing>,
    /// Its filetype has no highlighter.
    plain: bool,
    /// The last job that used it.
    job: u64,
}

/// One snapshot's part of a section's paint.
#[derive(Default)]
struct SidePaint {
    spans: HashMap<u32, Vec<Span>>,
    plain: bool,
    enclosing: HashMap<usize, Enclosing>,
}

impl Painter {
    pub(crate) fn new(repo: Repo) -> Self {
        Self {
            repo,
            epoch: 0,
            theme: None,
            cache: HashMap::new(),
            jobs: 0,
        }
    }

    /// `job`'s highlighting. Only lines whose snapshot shows them as the diff does are highlighted; the rest, as
    /// after a filter such as LFS or a change since the diff was read, are left plain.
    #[tracing::instrument(skip_all)]
    pub(crate) fn paint(&mut self, job: PaintJob) -> rootcause::Result<Paint> {
        if job.epoch != self.epoch {
            self.epoch = job.epoch;
            self.theme = None;
            self.cache.clear();
        }
        self.jobs += 1;
        let theme = match self.theme {
            Some(theme) => theme,
            None => *self.theme.insert(job.client.theme()?),
        };
        let specs = job
            .sections
            .iter()
            .flat_map(|section| [&section.old, &section.new])
            .flatten()
            .filter_map(|lines| lines.snapshot.spec())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let blobs = specs
            .iter()
            .map(|spec| spec.to_os_string())
            .zip(self.repo.blobs(&specs)?)
            .collect::<Blobs>();
        let sections = job
            .sections
            .into_iter()
            .map(|section| {
                let old = self.side(&job.client, section.old, &blobs)?;
                let new = self.side(&job.client, section.new, &blobs)?;
                Ok(SectionPaint {
                    old: old.spans,
                    new: new.spans,
                    plain: old.plain || new.plain,
                    enclosing: old.enclosing.into_iter().chain(new.enclosing).collect(),
                })
            })
            .collect::<rootcause::Result<Vec<_>>>();
        self.evict();
        Ok(Paint {
            theme,
            sections: sections?,
        })
    }

    /// Bounds the cache, keeping the last job's snapshots when they fit, as the diff most likely shown again.
    fn evict(&mut self) {
        if self.cache.len() > CACHED_SNAPSHOTS {
            self.cache
                .retain(|_, highlighted| highlighted.job == self.jobs);
        }
        if self.cache.len() > CACHED_SNAPSHOTS {
            self.cache.clear();
        }
    }

    /// The spans of `lines` by number, whether the snapshot's filetype has no highlighter, and what encloses its
    /// anchored hunks.
    fn side(
        &mut self,
        client: &Client,
        lines: Option<Lines>,
        blobs: &Blobs,
    ) -> rootcause::Result<SidePaint> {
        let Some(lines) = lines else {
            return Ok(SidePaint::default());
        };
        let Some(text) = lines.snapshot.read(&self.repo, blobs)? else {
            return Ok(SidePaint::default());
        };
        let snapshot = text.split(|byte| *byte == b'\n').collect::<Vec<_>>();
        let matching = lines
            .lines
            .into_iter()
            .filter_map(|(number, content)| {
                let index = usize::try_from(number).ok()?.checked_sub(1)?;
                (snapshot.get(index) == Some(&content.as_slice())).then_some((number, index))
            })
            .collect::<Vec<_>>();
        let matched = matching
            .iter()
            .map(|(_, index)| *index)
            .collect::<HashSet<_>>();
        let anchors = lines
            .anchors
            .into_iter()
            .filter_map(|(hunk, number)| {
                let index = usize::try_from(number).ok()?.checked_sub(1)?;
                matched.contains(&index).then_some((hunk, index))
            })
            .collect::<Vec<_>>();
        let key = (lines.snapshot.path, text);
        let known = self.cache.get(&key);
        let unknown = |index: &usize, asked: fn(&Highlighted) -> &HashSet<usize>| {
            known.is_none_or(|known| !known.plain && !asked(known).contains(index))
        };
        let missing = matching
            .iter()
            .map(|(_, index)| *index)
            .filter(|index| unknown(index, |known| &known.asked))
            .collect::<Vec<_>>();
        let unscoped = anchors
            .iter()
            .map(|(_, index)| *index)
            .filter(|index| unknown(index, |known| &known.scoped))
            .collect::<Vec<_>>();
        let highlight = match missing.is_empty() && unscoped.is_empty() {
            true => None,
            false => Some(client.highlight(&key.0, &key.1, &Self::ranges(&missing), &unscoped)?),
        };
        let highlighted = self.cache.entry(key).or_default();
        highlighted.job = self.jobs;
        match highlight {
            None => {}
            Some(Highlight::NoHighlighter) => highlighted.plain = true,
            Some(Highlight::Parsed(parsed)) => {
                parsed.spans.into_iter().for_each(|span| {
                    highlighted.spans.entry(span.line).or_default().push(span);
                });
                highlighted.enclosing.extend(parsed.enclosing);
            }
        }
        highlighted.asked.extend(missing);
        highlighted.scoped.extend(unscoped);
        let spans = matching
            .into_iter()
            .filter_map(|(number, index)| Some((number, highlighted.spans.get(&index)?.clone())))
            .collect();
        let enclosing = anchors
            .into_iter()
            .filter_map(|(hunk, index)| Some((hunk, highlighted.enclosing.get(&index)?.clone())))
            .collect();
        Ok(SidePaint {
            spans,
            plain: highlighted.plain,
            enclosing,
        })
    }

    /// Ascending `lines` as ranges of consecutive lines.
    fn ranges(lines: &[usize]) -> Vec<Range<usize>> {
        lines.iter().fold(Vec::new(), |mut ranges, &line| {
            match ranges.last_mut() {
                Some(Range { end, .. }) if *end == line => *end += 1,
                _ => ranges.push(line..line + 1),
            }
            ranges
        })
    }
}

/// A job for the worker, where to send its paint, and the trace to record its work in.
struct Request {
    job: PaintJob,
    reply: Sender<Result<Paint, String>>,
    trace: Dispatch,
}

/// Whether the diff shown has highlighting to ask for.
enum Load {
    /// None, or it has been given.
    Idle,
    /// It needs asking for, once nvim has started.
    Wanted,
    Pending(Receiver<Result<Paint, String>>),
}

/// Hands paint jobs to the worker, keeping a receiver for the latest only, so a superseded paint is never shown.
pub(crate) struct PaintLoader {
    jobs: Sender<Request>,
    load: Load,
    epoch: u64,
}

impl PaintLoader {
    /// Starts the worker, which reads snapshots with its own `repo` until the loader is dropped.
    pub(crate) fn spawn(repo: Repo) -> rootcause::Result<Self> {
        let (jobs, requests) = mpsc::channel::<Request>();
        let mut painter = Painter::new(repo);
        thread::Builder::new()
            .name("paint".to_owned())
            .spawn(move || {
                requests.iter().for_each(|first| {
                    let request = requests.try_iter().last().unwrap_or(first);
                    dispatcher::with_default(&request.trace, || {
                        let paint = painter
                            .paint(request.job)
                            .map_err(|report| report.format_current_context().to_string());
                        // Note: the send fails only once the job is superseded, when nothing waits for its paint.
                        let _ = request.reply.send(paint);
                    });
                });
            })
            .context("spawning the highlighter")?;
        Ok(Self {
            jobs,
            load: Load::Idle,
            epoch: 0,
        })
    }

    /// Marks the diff shown as wanting highlighting, in place of any pending for the one before.
    pub(crate) fn want(&mut self) {
        self.load = Load::Wanted;
    }

    pub(crate) fn is_wanted(&self) -> bool {
        matches!(self.load, Load::Wanted)
    }

    /// Asks for no highlighting, dropping any pending.
    pub(crate) fn cancel(&mut self) {
        self.load = Load::Idle;
    }

    /// Asks `client`'s nvim to highlight `diff`, the diff shown.
    pub(crate) fn load(&mut self, client: Client, diff: &Diff) {
        let (reply, paint) = mpsc::channel();
        let job = PaintJob::new(client, self.epoch, diff);
        let trace = dispatcher::get_default(Dispatch::clone);
        // Note: the send fails only once the worker has stopped, dropping `reply`, which the receive then reports.
        let _ = self.jobs.send(Request { job, reply, trace });
        self.load = Load::Pending(paint);
    }

    /// Drops what the worker has cached, as nvim's colourscheme and parsers may have changed since.
    pub(crate) fn forget(&mut self) {
        self.epoch += 1;
    }

    /// The pending paint, if it has been given.
    pub(crate) fn poll(&mut self) -> Option<Result<Paint, String>> {
        let Load::Pending(pending) = &self.load else {
            return None;
        };
        let paint = match pending.try_recv() {
            Err(TryRecvError::Empty) => return None,
            received => received.unwrap_or_else(|_| Err(Self::stopped())),
        };
        self.load = Load::Idle;
        Some(paint)
    }

    /// The pending paint, waiting for it.
    #[cfg(test)]
    pub(crate) fn settle(&mut self) -> Option<Result<Paint, String>> {
        let Load::Pending(pending) = std::mem::replace(&mut self.load, Load::Idle) else {
            return None;
        };
        Some(pending.recv().unwrap_or_else(|_| Err(Self::stopped())))
    }

    /// Why no paint comes once the worker has stopped, which only a panic in it does.
    fn stopped() -> String {
        "the highlighter stopped; restart gunt to highlight diffs".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        diff_load::{DiffJob, DiffLoader},
        git::log::History,
        nvim::{Config, Server},
        test_support::{TempRepo, traced},
    };

    fn started(repo: &TempRepo) -> Server {
        let mut server = Server::start(repo.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        server
    }

    fn diff(repo: &TempRepo, job: DiffJob) -> Diff {
        let mut loader = DiffLoader::spawn(repo.repo()).unwrap();
        loader.load(job);
        loader.settle().unwrap()
    }

    /// The diff of the worktree file at `path`, a section per side it changed on.
    fn file_diff(repo: &TempRepo, path: &str) -> Diff {
        let status = repo.repo().status().unwrap();
        let file = status
            .files
            .into_iter()
            .find(|file| file.path == Path::new(path))
            .unwrap();
        diff(repo, DiffJob::File(file))
    }

    /// nvim's spans for line `line` (1-based) of `text` as the contents of `path`.
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "a list of one range of lines"
    )]
    fn expected(server: &mut Server, path: &str, text: &[u8], line: usize) -> Vec<Span> {
        let Highlight::Parsed(parsed) = server
            .highlight(Path::new(path), text, &[line - 1..line], &[])
            .unwrap()
        else {
            panic!("{path} has no highlighter");
        };
        assert!(
            !parsed.spans.is_empty(),
            "the oracle has no spans to compare"
        );
        parsed.spans
    }

    #[test]
    fn a_staged_change_is_highlighted_from_head_and_the_index_not_the_worktree() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        repo.commit_all();
        repo.write("a.lua", "return 2\n");
        repo.git(["add", "a.lua"]);
        repo.write("a.lua", "-- c\n");
        let mut server = started(&repo);
        let diff = file_diff(&repo, "a.lua");

        let paint = Painter::new(repo.repo())
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        let staged = &paint.sections[1];
        assert_eq!(
            staged.old[&1],
            expected(&mut server, "a.lua", b"local a = 1\n", 1)
        );
        assert_eq!(
            staged.new[&1],
            expected(&mut server, "a.lua", b"return 2\n", 1)
        );
        let unstaged = &paint.sections[0];
        assert_eq!(
            unstaged.old[&1],
            expected(&mut server, "a.lua", b"return 2\n", 1)
        );
        assert_eq!(
            unstaged.new[&1],
            expected(&mut server, "a.lua", b"-- c\n", 1)
        );
    }

    #[test]
    fn a_commits_file_is_highlighted_from_the_commit_and_its_parent() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        repo.commit_all();
        repo.write("a.lua", "return 2\n");
        repo.commit_all();
        repo.write("a.lua", "-- c\n");
        let history = History::read(&repo.repo(), 1).unwrap();
        let commit = &history.commits()[0];
        let changes = repo.repo().changes(commit).unwrap();
        let mut server = started(&repo);
        let diff = diff(
            &repo,
            DiffJob::Commit {
                base: changes.base,
                commit: commit.id.clone(),
                entry: changes.files[0].clone(),
            },
        );

        let paint = Painter::new(repo.repo())
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        assert_eq!(
            paint.sections[0].old[&1],
            expected(&mut server, "a.lua", b"local a = 1\n", 1)
        );
        assert_eq!(
            paint.sections[0].new[&1],
            expected(&mut server, "a.lua", b"return 2\n", 1)
        );
    }

    #[test]
    fn a_line_changed_since_the_diff_was_read_is_left_plain() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local x = 0\nlocal k = 3\n");
        repo.commit_all();
        repo.write("a.lua", "local x = 1\nlocal k = 3\n");
        let mut server = started(&repo);
        let diff = file_diff(&repo, "a.lua");
        repo.write("a.lua", "local y = 22\nlocal k = 3\n");

        let paint = Painter::new(repo.repo())
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        let section = &paint.sections[0];
        assert!(!section.new.contains_key(&1), "{:?}", section.new.get(&1));
        let text = b"local y = 22\nlocal k = 3\n";
        assert_eq!(section.new[&2], expected(&mut server, "a.lua", text, 2));
    }

    #[test]
    fn a_hunks_scopes_are_those_of_its_first_changed_line_on_its_side() {
        let repo = TempRepo::new();
        let filler = (1..=8)
            .map(|n| format!("local f{n} = {n}\n"))
            .collect::<String>();
        let file = |x: &str, z: &str| {
            format!(
                "function a()\n  local x = {x}\nend\n{filler}function b()\n  local y = 2\n{z}end\n"
            )
        };
        repo.write("a.lua", file("1", ""));
        repo.commit_all();
        repo.write("a.lua", file("10", "  local z = 3\n"));
        let server = started(&repo);
        let diff = file_diff(&repo, "a.lua");

        let paint = Painter::new(repo.repo())
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        let scope = |line: &str| Enclosing {
            scopes: vec![line.as_bytes().to_vec()],
            code: crate::nvim::Code::Other,
        };
        assert_eq!(
            paint.sections[0].enclosing,
            HashMap::from([(0, scope("function a()")), (1, scope("function b()"))])
        );
    }

    #[test]
    fn a_file_without_a_highlighter_is_painted_plain() {
        let repo = TempRepo::new();
        repo.write("a.txt", "one\n");
        let server = started(&repo);
        let diff = file_diff(&repo, "a.txt");

        let paint = Painter::new(repo.repo())
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        assert!(paint.sections[0].plain);
    }

    /// A painter that has painted `diff`, with nvim stopped since, so anything not cached fails.
    fn painted_then_stopped(repo: &TempRepo, diff: &Diff) -> (Painter, Client) {
        let mut server = started(repo);
        let client = server.client().unwrap();
        let mut painter = Painter::new(repo.repo());
        painter
            .paint(PaintJob::new(client.clone(), 0, diff))
            .unwrap();
        server.quit();
        (painter, client)
    }

    #[test]
    fn painting_unchanged_snapshots_again_asks_nvim_nothing() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        let diff = file_diff(&repo, "a.lua");
        let (mut painter, client) = painted_then_stopped(&repo, &diff);

        let paint = painter.paint(PaintJob::new(client, 0, &diff));

        assert!(paint.is_ok_and(|paint| paint.sections[0].new.contains_key(&1)));
    }

    #[test]
    fn the_same_contents_under_another_filetype_are_highlighted_afresh() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        repo.write("a.txt", "local a = 1\n");
        let lua = file_diff(&repo, "a.lua");
        let (mut painter, client) = painted_then_stopped(&repo, &lua);

        let paint = painter.paint(PaintJob::new(client, 0, &file_diff(&repo, "a.txt")));

        assert!(paint.is_err());
    }

    #[test]
    fn a_directory_with_more_snapshots_than_the_cache_holds_leaves_it_within_bounds() {
        let repo = TempRepo::new();
        let paths = (0..CACHED_SNAPSHOTS / 2 + 1)
            .map(|index| format!("d/{index}.lua"))
            .collect::<Vec<_>>();
        paths
            .iter()
            .for_each(|path| repo.write(path, "local a = 1\n"));
        repo.commit_all();
        paths
            .iter()
            .for_each(|path| repo.write(path, "local b = 2\n"));
        let server = started(&repo);
        let files = repo.repo().status().unwrap().files;
        let diff = diff(
            &repo,
            DiffJob::Dir {
                path: PathBuf::from("d"),
                files,
            },
        );
        let mut painter = Painter::new(repo.repo());

        painter
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();

        assert!(painter.cache.len() <= CACHED_SNAPSHOTS);
    }

    #[test]
    fn a_directory_is_painted_from_one_read_of_all_its_blobs() {
        let repo = TempRepo::new();
        ["d/a.lua", "d/b.lua", "d/c.lua"]
            .iter()
            .for_each(|path| repo.write(path, "local a = 1\n"));
        repo.commit_all();
        ["d/a.lua", "d/b.lua", "d/c.lua"]
            .iter()
            .for_each(|path| repo.write(path, "local b = 2\n"));
        repo.git(["add", "d/a.lua", "d/b.lua"]);
        repo.write("d/a.lua", "local c = 3\n");
        let server = started(&repo);
        let files = repo.repo().status().unwrap().files;
        let diff = diff(
            &repo,
            DiffJob::Dir {
                path: PathBuf::from("d"),
                files,
            },
        );
        let mut painter = Painter::new(repo.repo());

        let mut painted = None;
        let written = traced(|| {
            painted = Some(painter.paint(PaintJob::new(server.client().unwrap(), 0, &diff)));
        });

        let reads = written.matches(r#""subcommand":"cat-file""#).count();
        assert_eq!(reads, 2, "one read, as a begin and an end: {written}");
        let paint = painted.unwrap().unwrap();
        let painted_lines = paint
            .sections
            .iter()
            .map(|section| (section.old.len(), section.new.len()))
            .collect::<Vec<_>>();
        assert_eq!(painted_lines, [(1, 1), (1, 1), (1, 1), (1, 1)]);
    }

    #[test]
    fn a_new_epoch_highlights_afresh_in_the_changed_colours() {
        let repo = TempRepo::new();
        repo.write("a.lua", "local a = 1\n");
        let mut server = started(&repo);
        let diff = file_diff(&repo, "a.lua");
        let mut painter = Painter::new(repo.repo());
        let before = painter
            .paint(PaintJob::new(server.client().unwrap(), 0, &diff))
            .unwrap();
        server
            .lua(
                "for _, group in ipairs(vim.fn.getcompletion('', 'highlight')) do \
                   vim.api.nvim_set_hl(0, group, { fg = 0x123456 }) \
                 end",
                Vec::new(),
            )
            .unwrap();

        let after = painter
            .paint(PaintJob::new(server.client().unwrap(), 1, &diff))
            .unwrap();

        let recoloured = expected(&mut server, "a.lua", b"local a = 1\n", 1);
        assert_ne!(before.sections[0].new[&1], recoloured);
        assert_eq!(after.sections[0].new[&1], recoloured);
    }
}
