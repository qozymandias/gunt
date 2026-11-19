//! The history of `HEAD`, read a page at a time, and the files each commit changed.

use rootcause::prelude::*;

use super::{
    CommandExt, Repo,
    status::{Change, Entry, Object, Status},
};

/// Commits read per page.
pub const PAGE: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The full id.
    pub id: String,
    pub short: String,
    /// The first line of the message, decoded lossily.
    pub subject: String,
}

/// `HEAD`'s commits, newest first, as far as they have been read.
#[derive(Debug, Default)]
pub struct History {
    /// The commit every page walks from: `HEAD` as the first page was read, so a commit or a branch switch
    /// since cannot duplicate or skip rows. `None` while the branch has no commits.
    head: Option<String>,
    commits: Vec<Commit>,
    /// Whether the last read came back short, leaving nothing more to read.
    complete: bool,
}

/// The files a commit changed against its first parent, or against the empty tree for a root commit, so a merge
/// shows what it brought into the branch.
#[derive(Debug)]
pub struct Changes {
    /// What the commit is compared with: its first parent's id, or the empty tree's.
    pub base: String,
    pub files: Vec<Entry>,
}

impl History {
    /// The first `pages` pages of `HEAD`'s history.
    pub fn read(repo: &Repo, pages: usize) -> rootcause::Result<Self> {
        Self::read_at(repo, repo.head()?, pages)
    }

    /// The first `pages` pages of `head`'s history, as `Repo::head` read it.
    #[tracing::instrument(name = "history_read", skip_all)]
    pub fn read_at(repo: &Repo, head: Option<String>, pages: usize) -> rootcause::Result<Self> {
        let mut history = Self {
            complete: head.is_none(),
            head,
            commits: Vec::new(),
        };
        history.load(repo, pages * PAGE)?;
        Ok(history)
    }

    /// Reads the next page, unless nothing is left.
    pub fn load_page(&mut self, repo: &Repo) -> rootcause::Result<()> {
        self.load(repo, PAGE)
    }

    fn load(&mut self, repo: &Repo, count: usize) -> rootcause::Result<()> {
        let Some(head) = self.head.as_deref().filter(|_| !self.complete) else {
            return Ok(());
        };
        let commits = repo.log(head, self.commits.len(), count)?;
        self.complete = commits.len() < count;
        self.commits.extend(commits);
        Ok(())
    }

    pub fn commits(&self) -> &[Commit] {
        &self.commits
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// The commit the history walks from; `None` while the branch has no commits.
    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// Pages read so far, counting a part-filled one; at least one.
    pub fn pages(&self) -> usize {
        self.commits.len().div_ceil(PAGE).max(1)
    }

    /// Where the commit with the full id `id` is, if it has been read.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.commits.iter().position(|commit| commit.id == id)
    }
}

impl Repo {
    /// The files the commit with the full id `commit` changed, renames paired.
    #[tracing::instrument(skip_all)]
    pub fn changes(&self, commit: &str) -> rootcause::Result<Changes> {
        let base = match self.first_parent(commit)? {
            Some(parent) => parent,
            None => self.empty_tree()?,
        };
        let output = self
            .git()
            .args(["diff-tree", "-r", "-z", "--raw", "--find-renames"])
            .args([&base, commit])
            .run(&[0])?;
        Ok(Changes {
            files: Entry::parse_raw(&output)?,
            base,
        })
    }

    /// `None` for a root commit.
    fn first_parent(&self, commit: &str) -> rootcause::Result<Option<String>> {
        let output = self
            .git()
            .args(["rev-list", "--parents", "-n", "1", commit])
            .run(&[0])?;
        let ids = String::from_utf8(output).context("reading a commit's parents")?;
        Ok(ids.split_whitespace().nth(1).map(str::to_owned))
    }

    /// Asked of git rather than hard-coded, as it differs between SHA-1 and SHA-256 repositories.
    fn empty_tree(&self) -> rootcause::Result<String> {
        let output = self
            .git()
            .args(["hash-object", "-t", "tree", "/dev/null"])
            .run(&[0])?;
        let id = String::from_utf8(output).context("reading the empty tree's id")?;
        Ok(id.trim_end().to_owned())
    }

    /// `HEAD`'s commit id; `None` while its branch has no commits.
    pub(crate) fn head(&self) -> rootcause::Result<Option<String>> {
        // Not peeled with ^{commit}: that exits 1 for a missing object too, which would read as an empty history.
        // Unpeeled, only an unborn branch exits 1, and a HEAD naming a missing object fails in `log` instead.
        let output = self
            .git()
            .args(["rev-parse", "-q", "--verify", "HEAD"])
            .run(&[0, 1])?;
        let id = String::from_utf8(output).context("reading HEAD's id")?;
        let id = id.trim_end();
        Ok((!id.is_empty()).then(|| id.to_owned()))
    }

    /// Up to `count` commits of `from`'s history, after the first `skip`.
    fn log(&self, from: &str, skip: usize, count: usize) -> rootcause::Result<Vec<Commit>> {
        let output = self
            .git()
            .args([
                "log",
                "-z",
                "--no-show-signature",
                "--format=%H%x00%h%x00%s",
            ])
            .arg(format!("--skip={skip}"))
            .arg(format!("--max-count={count}"))
            .arg(from)
            .run(&[0])?;
        Commit::parse_page(&output)
    }
}

impl Commit {
    /// `git log -z` output in the format `%H%x00%h%x00%s`: three NUL-separated fields a commit, NUL between
    /// commits.
    fn parse_page(output: &[u8]) -> rootcause::Result<Vec<Self>> {
        if output.is_empty() {
            return Ok(Vec::new());
        }
        let fields = output
            .strip_suffix(b"\0")
            .unwrap_or(output)
            .split(|byte| *byte == 0)
            .collect::<Vec<_>>();
        let commits = fields.chunks(3).map(|fields| match fields {
            [id, short, subject]
                if !id.is_empty()
                    && id.iter().all(u8::is_ascii_hexdigit)
                    && id.starts_with(short) =>
            {
                Ok(Self {
                    id: String::from_utf8_lossy(id).into_owned(),
                    short: String::from_utf8_lossy(short).into_owned(),
                    subject: String::from_utf8_lossy(subject).into_owned(),
                })
            }
            _ => Err(report!("unexpected git log output")
                .attach(String::from_utf8_lossy(&fields.join(&b' ')).into_owned())
                .into_dynamic()),
        });
        commits.collect()
    }
}

impl Entry {
    /// `git diff-tree -r -z --raw` output: per file a field of modes, ids and status letter, then the path, or
    /// for a rename or copy the original path and then the path.
    fn parse_raw(output: &[u8]) -> rootcause::Result<Vec<Self>> {
        let mut fields = output
            .strip_suffix(b"\0")
            .unwrap_or(output)
            .split(|byte| *byte == 0)
            .filter(|_| !output.is_empty());
        // A file has one path or two, so the fields cannot be taken in fixed chunks.
        std::iter::from_fn(|| {
            let status = fields.next()?;
            Some(Self::parse_raw_file(status, &mut fields))
        })
        .collect()
    }

    fn parse_raw_file<'a>(
        status: &[u8],
        paths: &mut impl Iterator<Item = &'a [u8]>,
    ) -> rootcause::Result<Self> {
        let unexpected = || {
            report!("unexpected git diff-tree output")
                .attach(String::from_utf8_lossy(status).into_owned())
                .into_dynamic()
        };
        let fields = status
            .strip_prefix(b":")
            .map(|status| status.split(|byte| *byte == b' ').collect::<Vec<_>>());
        let Some([old_mode, new_mode, _, _, [code, ..]]) = fields.as_deref() else {
            return Err(unexpected());
        };
        let from = match code {
            b'R' | b'C' => Some(paths.next().ok_or_else(unexpected)?),
            _ => None,
        };
        let path = paths.next().ok_or_else(unexpected)?;
        let submodule = [old_mode, new_mode].contains(&&&b"160000"[..]);
        Ok(Self {
            path: Status::path(path),
            change: Change::from_code(*code, from)?.ok_or_else(unexpected)?,
            object: match submodule {
                true => Object::Submodule,
                false => Object::File,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::test_support::TempRepo;

    fn ids_and_subjects(history: &History) -> String {
        history
            .commits()
            .iter()
            .map(|commit| format!("{} {}\n", commit.id, commit.subject))
            .collect()
    }

    #[test]
    fn history_lists_head_in_log_order_with_subjects_only() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "second\n\nbody"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        let expected = String::from_utf8(repo.git(["log", "--format=%H %s"])).unwrap();
        let abbreviated = history.commits().iter().all(|commit| {
            commit.id.starts_with(&commit.short) && commit.short.len() < commit.id.len()
        });
        assert_eq!(
            (
                ids_and_subjects(&history),
                abbreviated,
                history.is_complete()
            ),
            (expected, true, true)
        );
    }

    #[test]
    fn a_branch_with_no_commits_has_an_empty_complete_history() {
        let repo = TempRepo::new();

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!((history.commits(), history.is_complete()), (&[][..], true));
    }

    #[test]
    fn a_head_naming_a_missing_commit_is_an_error_not_an_empty_history() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        let branch = String::from_utf8(repo.git(["symbolic-ref", "HEAD"])).unwrap();
        repo.write(
            format!(".git/{}", branch.trim_end()),
            "1111111111111111111111111111111111111111\n",
        );

        assert!(History::read(&repo.repo(), 1).is_err());
    }

    #[test]
    fn later_pages_walk_from_the_head_the_first_page_read() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 50);
        let git = repo.repo();
        let mut history = History::read(&git, 1).unwrap();
        let first_page = (history.commits().len(), history.is_complete());
        let pinned = String::from_utf8(repo.git(["log", "--format=%H %s"])).unwrap();
        repo.git(["commit", "-q", "--allow-empty", "-m", "moved"]);

        history.load_page(&git).unwrap();

        assert_eq!(
            (
                first_page,
                ids_and_subjects(&history),
                history.is_complete()
            ),
            ((PAGE, false), pinned, true)
        );
    }

    #[test]
    fn reading_several_pages_reads_them_all() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 1);

        let history = History::read(&repo.repo(), 2).unwrap();

        assert_eq!(
            (history.commits().len(), history.is_complete()),
            (PAGE + 1, true)
        );
    }

    /// The base and files as `git show --name-status` lists them, rename scores dropped.
    fn listed(changes: &Changes) -> (String, String) {
        let files = changes.files.iter().map(|entry| match &entry.change {
            Change::Renamed { from } => {
                format!("R\t{}\t{}\n", from.display(), entry.path.display())
            }
            change => format!("{}\t{}\n", change.code(), entry.path.display()),
        });
        (changes.base.clone(), files.collect())
    }

    fn shown(repo: &TempRepo, commit: &str) -> (String, String) {
        let parent = format!("{commit}^1");
        let parents =
            String::from_utf8(repo.git(["rev-list", "--parents", "-n", "1", commit])).unwrap();
        let base = match parents.split_whitespace().count() {
            1 => repo.git(["hash-object", "-t", "tree", "/dev/null"]),
            _ => repo.git(["rev-parse", &parent]),
        };
        let show = [
            "show",
            "--format=",
            "--name-status",
            "-M",
            "--diff-merges=first-parent",
            commit,
        ];
        let files = String::from_utf8(repo.git(show)).unwrap();
        let files = files.lines().map(|line| match line.strip_prefix('R') {
            Some(rest) => format!(
                "R{}\n",
                rest.trim_start_matches(|c: char| c.is_ascii_digit())
            ),
            None => format!("{line}\n"),
        });
        (
            String::from_utf8(base).unwrap().trim_end().to_owned(),
            files.collect(),
        )
    }

    #[test]
    fn root_rename_deletion_and_merge_commits_list_the_files_git_show_lists() {
        let repo = TempRepo::new();
        repo.write("a", "1\n2\n3\n4\n5\n");
        repo.write("gone", "x\n");
        repo.commit_all();
        repo.git(["mv", "a", "b"]);
        repo.write("b", "1\n2\nTHREE\n4\n5\n");
        repo.git(["rm", "-q", "gone"]);
        repo.commit_all();
        repo.git(["checkout", "-q", "-b", "side"]);
        repo.write("side", "s\n");
        repo.commit_all();
        repo.git(["checkout", "-q", "-"]);
        repo.write("main", "m\n");
        repo.commit_all();
        repo.git(["merge", "-q", "--no-edit", "side"]);
        let ids = String::from_utf8(repo.git(["rev-list", "--first-parent", "HEAD"])).unwrap();
        let git = repo.repo();

        let (actual, expected) = ids
            .lines()
            .map(|id| (listed(&git.changes(id).unwrap()), shown(&repo, id)))
            .unzip::<_, _, Vec<_>, Vec<_>>();

        assert_eq!((actual.len(), actual), (4, expected));
    }

    #[test]
    fn a_submodule_a_commit_changed_is_listed_as_one() {
        let repo = TempRepo::new();
        repo.commit_all();
        let head = String::from_utf8(repo.git(["rev-parse", "HEAD"])).unwrap();
        let cacheinfo = format!("160000,{},sub", head.trim_end());
        repo.git(["update-index", "--add", "--cacheinfo", &cacheinfo]);
        repo.write("f", "x\n");
        // Not commit_all: `add -A` would stage the gitlink's deletion, as no checkout of it exists.
        repo.git(["add", "f"]);
        repo.git(["commit", "-q", "-m", "sub"]);

        let changes = repo.repo().changes("HEAD").unwrap();

        let objects = changes
            .files
            .iter()
            .map(|entry| (entry.path.as_path(), entry.object));
        assert_eq!(
            objects.collect::<Vec<_>>(),
            [
                (Path::new("f"), Object::File),
                (Path::new("sub"), Object::Submodule)
            ]
        );
    }

    #[test]
    fn a_missing_commit_has_no_changes() {
        let repo = TempRepo::new();
        repo.commit_all();

        assert!(
            repo.repo()
                .changes("1111111111111111111111111111111111111111")
                .is_err()
        );
    }
}
