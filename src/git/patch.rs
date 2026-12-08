//! Staging and unstaging selected lines of a file's diff, through a patch for `git apply --cached`.

use std::{collections::BTreeSet, os::unix::ffi::OsStrExt, path::Path};

use rootcause::prelude::*;

use super::{
    CommandExt, Repo,
    diff::{Content, DiffLine, FileDiff, Hunk, LineKind, Newline, Presence, Side},
    status::{Change, File},
};

#[cfg(test)]
mod laws;

/// Changed lines of one `FileDiff`, each as its hunk's index and the line's index within that hunk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection(BTreeSet<(usize, usize)>);

impl FromIterator<(usize, usize)> for Selection {
    fn from_iter<T: IntoIterator<Item = (usize, usize)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Repo {
    /// Moves `selection`'s lines of `diff`, `file`'s diff on `side`, to the other side, as `File::line_patch` and
    /// `apply_patch` do in turn.
    pub fn apply_lines(
        &self,
        file: &File,
        side: Side,
        diff: &FileDiff,
        selection: &Selection,
    ) -> rootcause::Result<()> {
        self.apply_patch(&file.line_patch(side, diff, selection)?)
    }

    /// Applies `patch` to the index alone.
    #[tracing::instrument(skip_all)]
    pub fn apply_patch(&self, patch: &LinePatch) -> rootcause::Result<()> {
        let mut command = self.git();
        command.args(["apply", "--cached", "--whitespace=nowarn"]);
        if patch.side == Side::Staged {
            command.arg("--reverse");
        }
        command.arg("-").feed(&patch.bytes, &[0])?;
        Ok(())
    }
}

/// A patch that moves lines of a file's diff on `side` to the other side, built without running git.
#[derive(Debug, Clone)]
pub struct LinePatch {
    side: Side,
    bytes: Vec<u8>,
}

impl File {
    /// The patch that moves `selection`'s lines of `diff`, this file's diff on `side`, to the other side: stages
    /// them from the unstaged diff, unstages them from the staged one. The resulting content is set out by
    /// STAGE-SUBSET in specs/gunt_laws.md. Fails for a file that can only be moved whole (a submodule, rename,
    /// copy, type change, binary file, or one without changed lines), and for a selection that names no changed
    /// line or a line `diff` does not have.
    pub fn line_patch(
        &self,
        side: Side,
        diff: &FileDiff,
        selection: &Selection,
    ) -> rootcause::Result<LinePatch> {
        self.refuse_line_staging(side, diff)?;
        Ok(LinePatch {
            side,
            bytes: diff.line_patch(&self.path, side, selection)?,
        })
    }

    /// Fails when `side` of this file, whose diff there is `diff`, can only be moved whole.
    fn refuse_line_staging(&self, side: Side, diff: &FileDiff) -> rootcause::Result<()> {
        let change = self.side(side).map(|entry| &entry.change);
        let reason = match (change, &diff.content) {
            _ if self.is_submodule() => Some("is a submodule"),
            (Some(Change::Renamed { .. }), _) => Some("is renamed"),
            (Some(Change::Copied { .. }), _) => Some("is copied"),
            (Some(Change::TypeChanged), _) => Some("changed type"),
            (_, Content::Binary) => Some("is binary"),
            (_, Content::Text(hunks)) if hunks.is_empty() => Some("has no changed lines"),
            _ => None,
        };
        match reason {
            Some(reason) => bail!("{} {reason}; {} it whole", self.path.display(), side.verb()),
            None => Ok(()),
        }
    }
}

impl Side {
    /// What moving lines off this side does.
    fn verb(self) -> &'static str {
        match self {
            Self::Unstaged => "stage",
            Self::Staged => "unstage",
        }
    }

    /// The changed lines of this side's diff that the index has: the unstaged diff's removed lines, the staged
    /// diff's added ones.
    fn index_kind(self) -> LineKind {
        match self {
            Self::Unstaged => LineKind::Removed,
            Self::Staged => LineKind::Added,
        }
    }
}

impl LineKind {
    /// Whether a line of this kind is on the old side and on the new side of a diff.
    fn sides(self) -> (bool, bool) {
        match self {
            Self::Context => (true, true),
            Self::Removed => (true, false),
            Self::Added => (false, true),
        }
    }
}

/// How the patch's file header presents the file.
enum Header<'a> {
    Modified,
    /// The old side is absent; the new one has this mode.
    Created(&'a str),
    /// The new side is absent; the old one had this mode.
    Deleted(&'a str),
}

impl FileDiff {
    /// The patch that moves `selection` off `side` when applied to the index, in reverse for the staged side.
    /// Either way the patch's hunks keep the index's side of this diff as it is, apart from the selected lines.
    fn line_patch(
        &self,
        path: &Path,
        side: Side,
        selection: &Selection,
    ) -> rootcause::Result<Vec<u8>> {
        let hunks = self.hunks();
        let changed = |(hunk, line): &(usize, usize)| {
            let line = hunks.get(*hunk).and_then(|hunk| hunk.lines().get(*line));
            line.is_some_and(|line| line.kind != LineKind::Context)
        };
        if selection.0.is_empty() || !selection.0.iter().all(changed) {
            bail!("select a changed line to {}", side.verb());
        }
        let patch_hunks = hunks
            .iter()
            .enumerate()
            .filter_map(|(index, hunk)| {
                let selected = |line| selection.0.contains(&(index, line));
                (0..hunk.lines().len())
                    .any(selected)
                    .then(|| PatchHunk::new(hunk, side, selected))
            })
            .collect::<Vec<_>>();
        let emptied = patch_hunks.iter().all(|hunk| hunk.target_count(side) == 0);
        let header = match (side, &self.presence) {
            (Side::Unstaged, Presence::Created(mode)) => Header::Created(mode),
            (Side::Staged, Presence::Deleted(mode)) => Header::Deleted(mode),
            (Side::Unstaged, Presence::Deleted(mode)) if emptied => Header::Deleted(mode),
            (Side::Staged, Presence::Created(mode)) if emptied => Header::Created(mode),
            _ => Header::Modified,
        };
        let (old, new) = (Self::quote("a/", path), Self::quote("b/", path));
        let null = b"/dev/null".as_slice();
        let (mode, old_name, new_name) = match header {
            Header::Modified => (String::new(), old.as_slice(), new.as_slice()),
            Header::Created(mode) => (format!("new file mode {mode}\n"), null, new.as_slice()),
            Header::Deleted(mode) => (format!("deleted file mode {mode}\n"), old.as_slice(), null),
        };
        let body = patch_hunks
            .iter()
            .scan(0_i64, |delta, hunk| Some(hunk.render(side, delta)))
            .collect::<Vec<_>>();
        Ok([
            b"diff --git ".as_slice(),
            &old,
            b" ",
            &new,
            b"\n",
            mode.as_bytes(),
            b"--- ",
            old_name,
            b"\n+++ ",
            new_name,
            b"\n",
        ]
        .into_iter()
        .chain(body.iter().map(Vec::as_slice))
        .collect::<Vec<_>>()
        .concat())
    }

    /// `prefix` and `path` C-quoted as git quotes a path, always in double quotes; the inverse of `unquote`.
    fn quote(prefix: &str, path: &Path) -> Vec<u8> {
        let escaped = prefix
            .as_bytes()
            .iter()
            .chain(path.as_os_str().as_bytes())
            .flat_map(|byte| match byte {
                b'"' | b'\\' => vec![b'\\', *byte],
                0x20..0x7f => vec![*byte],
                _ => format!("\\{byte:03o}").into_bytes(),
            });
        b"\"".iter().copied().chain(escaped).chain(*b"\"").collect()
    }
}

/// A diff hunk with the selection applied, where its index side starts.
struct PatchHunk<'a> {
    /// The hunk's start on the index's side of the diff, as git numbers it.
    base_start: u32,
    lines: Vec<PatchLine<'a>>,
}

/// A line of the patch, with its newline on each side it is on.
struct PatchLine<'a> {
    content: &'a [u8],
    old: Option<Newline>,
    new: Option<Newline>,
}

impl<'a> PatchHunk<'a> {
    /// The lines of `hunk` with `selected` ones moved off `side`: an unselected line the index has becomes
    /// context, and an unselected one it does not have is left out.
    fn new(hunk: &'a Hunk, side: Side, selected: impl Fn(usize) -> bool) -> Self {
        let kept = hunk
            .lines()
            .iter()
            .enumerate()
            .filter_map(|(index, line)| match (line.kind, selected(index)) {
                (LineKind::Context, _) | (_, true) => Some((line, line.kind.sides())),
                (kind, false) if kind == side.index_kind() => Some((line, (true, true))),
                (_, false) => None,
            })
            .collect::<Vec<_>>();
        let last_old = kept.iter().rposition(|(_, (old, _))| *old);
        let last_new = kept.iter().rposition(|(_, (_, new))| *new);
        // Only a version's last line may lack its newline; a line that did and no longer ends it gains one.
        let newline = |index, on: bool, last, line: &DiffLine| {
            on.then_some(match line.newline {
                Newline::Missing if Some(index) == last => Newline::Missing,
                _ => Newline::Present,
            })
        };
        let lines = kept
            .iter()
            .enumerate()
            .map(|(index, (line, (old, new)))| PatchLine {
                content: &line.content,
                old: newline(index, *old, last_old, line),
                new: newline(index, *new, last_new, line),
            })
            .collect();
        let base_start = match side {
            Side::Unstaged => hunk.old_start(),
            Side::Staged => hunk.new_start(),
        };
        Self { base_start, lines }
    }

    fn old_count(&self) -> i64 {
        self.lines.iter().filter(|line| line.old.is_some()).count() as i64
    }

    fn new_count(&self) -> i64 {
        self.lines.iter().filter(|line| line.new.is_some()).count() as i64
    }

    /// The hunk's length on the side applying the patch leaves the index with.
    fn target_count(&self, side: Side) -> i64 {
        match side {
            Side::Unstaged => self.new_count(),
            Side::Staged => self.old_count(),
        }
    }

    /// The hunk as patch text. `delta` is how many lines the earlier hunks add to the index, and grows by this
    /// hunk's own.
    fn render(&self, side: Side, delta: &mut i64) -> Vec<u8> {
        let target_count = self.target_count(side);
        let base_count = self.old_count() + self.new_count() - target_count;
        let base_start = i64::from(self.base_start);
        // git numbers an empty side by the line before it.
        let first = match base_count {
            0 => base_start + 1,
            _ => base_start,
        } + *delta;
        let target_start = match target_count {
            0 => first - 1,
            _ => first,
        };
        *delta += target_count - base_count;
        let (old, new) = match side {
            Side::Unstaged => ((base_start, base_count), (target_start, target_count)),
            Side::Staged => ((target_start, target_count), (base_start, base_count)),
        };
        let header = format!("@@ -{},{} +{},{} @@\n", old.0, old.1, new.0, new.1);
        let lines = self.lines.iter().flat_map(PatchLine::render);
        header.into_bytes().into_iter().chain(lines).collect()
    }
}

impl PatchLine<'_> {
    /// The line as patch text: a context line when it is the same on both sides, else removed and added again so
    /// it can gain or lose its newline.
    fn render(&self) -> Vec<u8> {
        let as_line = |prefix: u8, newline: Newline| {
            let marker = match newline {
                Newline::Present => b"".as_slice(),
                Newline::Missing => b"\\ No newline at end of file\n",
            };
            [&[prefix], self.content, b"\n", marker].concat()
        };
        match (self.old, self.new) {
            (Some(old), Some(new)) if old == new => as_line(b' ', old),
            (old, new) => [(b'-', old), (b'+', new)]
                .into_iter()
                .filter_map(|(prefix, newline)| Some(as_line(prefix, newline?)))
                .collect::<Vec<_>>()
                .concat(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{git::status::Status, test_support::TempRepo};

    fn file<'a>(status: &'a Status, path: &str) -> &'a File {
        status
            .files
            .iter()
            .find(|file| file.path == Path::new(path))
            .unwrap()
    }

    /// The refusal for staging (or unstaging, on the staged side) the first line of `path`'s diff, with the
    /// index unchanged by it.
    fn refusal(repo: &TempRepo, path: &str, side: Side) -> String {
        let status = repo.repo().status().unwrap();
        let diff = repo.repo().diff(Path::new(path), side).unwrap();
        let index = repo.index();

        let report = repo
            .repo()
            .apply_lines(
                file(&status, path),
                side,
                &diff,
                &Selection::from_iter([(0, 0)]),
            )
            .unwrap_err();

        assert_eq!(repo.index(), index);
        report.format_current_context().to_string()
    }

    #[test]
    fn a_binary_file_is_refused() {
        let repo = TempRepo::new();
        repo.write("image.png", b"\x00\x01");
        repo.commit_all();
        repo.write("image.png", b"\x00\x02");

        let refusal = refusal(&repo, "image.png", Side::Unstaged);

        assert_eq!(refusal, "image.png is binary; stage it whole");
    }

    #[test]
    fn a_mode_change_alone_is_refused_on_the_staged_side() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        repo.git(["update-index", "--chmod=+x", "run.sh"]);

        let refusal = refusal(&repo, "run.sh", Side::Staged);

        assert_eq!(refusal, "run.sh has no changed lines; unstage it whole");
    }

    #[test]
    fn an_empty_file_is_refused() {
        let repo = TempRepo::new();
        repo.write("empty", "");
        repo.git(["add", "empty"]);

        let refusal = refusal(&repo, "empty", Side::Staged);

        assert_eq!(refusal, "empty has no changed lines; unstage it whole");
    }

    #[test]
    fn a_submodule_is_refused() {
        let repo = TempRepo::new();
        repo.write("sub/f.txt", "x\n");
        let commit = [
            "-C",
            "sub",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
        ];
        repo.git(["-C", "sub", "init", "-q"]);
        repo.git(["-C", "sub", "add", "f.txt"]);
        repo.git(commit.iter().chain(&["-m", "one"]));
        repo.commit_all();
        repo.git(commit.iter().chain(&["--allow-empty", "-m", "two"]));

        let refusal = refusal(&repo, "sub", Side::Unstaged);

        assert_eq!(refusal, "sub is a submodule; stage it whole");
    }

    #[test]
    fn a_staged_rename_is_refused() {
        let repo = TempRepo::new();
        repo.write("old.txt", "a\nb\nc\n");
        repo.commit_all();
        repo.git(["mv", "old.txt", "new.txt"]);
        repo.write("new.txt", "a\nb\nc\nd\n");
        repo.git(["add", "new.txt"]);
        let status = repo.repo().status().unwrap();
        let diff = repo
            .repo()
            .diff_rename(Path::new("old.txt"), Path::new("new.txt"), Side::Staged)
            .unwrap();

        let report = repo
            .repo()
            .apply_lines(
                file(&status, "new.txt"),
                Side::Staged,
                &diff,
                &Selection::from_iter([(0, 3)]),
            )
            .unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "new.txt is renamed; unstage it whole"
        );
    }

    #[test]
    fn a_selection_without_a_changed_line_is_refused() {
        let repo = TempRepo::new();
        repo.write("f.txt", "a\nb\n");
        repo.commit_all();
        repo.write("f.txt", "a\nc\n");
        let status = repo.repo().status().unwrap();
        let diff = repo
            .repo()
            .diff(Path::new("f.txt"), Side::Unstaged)
            .unwrap();
        let index = repo.index();

        // Line 0 is the context line `a`; there is no hunk 1.
        let refusals = [vec![], vec![(0, 0)], vec![(1, 0)]].map(|lines| {
            let report = repo
                .repo()
                .apply_lines(
                    file(&status, "f.txt"),
                    Side::Unstaged,
                    &diff,
                    &Selection::from_iter(lines),
                )
                .unwrap_err();
            report.format_current_context().to_string()
        });

        assert_eq!(
            refusals,
            ["select a changed line to stage"; 3].map(str::to_owned)
        );
        assert_eq!(repo.index(), index);
    }

    #[test]
    fn a_later_hunk_lands_where_the_worktree_has_it_among_repeated_lines() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n".repeat(20));
        repo.commit_all();
        let worktree = format!("x\none\n{}two\n{}", "x\n".repeat(14), "x\n".repeat(5));
        repo.write("f.txt", &worktree);
        let status = repo.repo().status().unwrap();
        let diff = repo
            .repo()
            .diff(Path::new("f.txt"), Side::Unstaged)
            .unwrap();
        let changed = diff
            .hunks()
            .iter()
            .enumerate()
            .flat_map(|(hunk, lines)| {
                lines
                    .lines()
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| line.kind != LineKind::Context)
                    .map(move |(line, _)| (hunk, line))
            })
            .collect::<Selection>();

        repo.repo()
            .apply_lines(file(&status, "f.txt"), Side::Unstaged, &diff, &changed)
            .unwrap();

        assert_eq!(diff.hunks().len(), 2);
        assert_eq!(
            String::from_utf8(repo.git(["show", ":f.txt"])).unwrap(),
            worktree
        );
    }
}
