//! The laws in specs/gunt_laws.md, against real git. Each test names its law's ID.

use std::{path::Path, process::Command};

use proptest::prelude::*;

use super::Selection;
use crate::{
    git::{
        Repo,
        diff::{FileDiff, Hunk, LineKind, Newline, Presence, Side},
        status::{Change, File},
    },
    test_support::TempRepo,
};

/// Paths git quotes in a diff, and one a command could take for an option.
static PATHS: [&str; 7] = [
    "f.txt",
    "sp ace.txt",
    "quo\"te.txt",
    "back\\slash.txt",
    "tab\tand\nnewline.txt",
    "d/caf\u{e9}.txt",
    "-dash",
];

/// Which versions of the file a generated line is in. Each line's text is unique, so a diff aligns lines in
/// only one way, and a line is found again in any diff by its kind and text.
#[derive(Debug, Clone, Copy)]
struct Membership {
    head: bool,
    index: bool,
    worktree: bool,
}

#[derive(Debug, Clone, Copy)]
struct Version {
    exists: bool,
    final_newline: bool,
}

#[derive(Debug, Clone)]
struct Case {
    path: &'static str,
    lines: Vec<Membership>,
    head: Version,
    index: Version,
    worktree: Version,
    crlf: bool,
    side: Side,
    /// Whether each changed line of the diff is selected, cycled to cover them all.
    picks: Vec<bool>,
}

/// Runs of `changed` lines between runs of unchanged ones. Under -U3 a gap of up to 6 lines joins two hunks
/// and a longer one splits them, so both are common.
fn lines(changed: impl Strategy<Value = Membership>) -> impl Strategy<Value = Vec<Membership>> {
    let unchanged = Membership {
        head: true,
        index: true,
        worktree: true,
    };
    let block = (0..10_usize, prop::collection::vec(changed, 1..4));
    (prop::collection::vec(block, 0..4), 0..10_usize).prop_map(move |(blocks, tail)| {
        blocks
            .into_iter()
            .flat_map(|(gap, changed)| std::iter::repeat_n(unchanged, gap).chain(changed))
            .chain(std::iter::repeat_n(unchanged, tail))
            .collect()
    })
}

fn any_membership() -> impl Strategy<Value = Membership> {
    any::<(bool, bool, bool)>().prop_map(|(head, index, worktree)| Membership {
        head,
        index,
        worktree,
    })
}

fn version() -> impl Strategy<Value = Version> {
    (prop::bool::weighted(0.85), prop::bool::weighted(0.7)).prop_map(|(exists, final_newline)| {
        Version {
            exists,
            final_newline,
        }
    })
}

fn any_side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Unstaged), Just(Side::Staged)]
}

fn cases(
    side: impl Strategy<Value = Side>,
    changed: impl Strategy<Value = Membership>,
) -> impl Strategy<Value = Case> {
    (
        prop::sample::select(PATHS.as_slice()),
        lines(changed),
        (version(), version(), version()),
        prop::bool::weighted(0.25),
        side,
        prop::collection::vec(any::<bool>(), 1..16),
    )
        .prop_map(
            |(path, lines, (head, index, worktree), crlf, side, picks)| Case {
                path,
                lines,
                head,
                index,
                worktree,
                crlf,
                side,
                picks,
            },
        )
}

impl Case {
    /// The text of `version`, made of the lines `member` says it has; `None` when it does not exist.
    fn content(&self, version: Version, member: fn(&Membership) -> bool) -> Option<String> {
        let ending = match self.crlf {
            true => "\r\n",
            false => "\n",
        };
        version.exists.then(|| {
            let text = self
                .lines
                .iter()
                .enumerate()
                .filter(|(_, membership)| member(membership))
                .map(|(number, _)| format!("line {number}{ending}"))
                .collect::<String>();
            match version.final_newline {
                true => text,
                false => text.strip_suffix(ending).unwrap_or(&text).to_owned(),
            }
        })
    }

    /// The case written out: HEAD committed, the index staged and the worktree on disk, beside `other.txt`
    /// with changes of its own on both sides.
    fn set_up(&self) -> TempRepo {
        let repo = TempRepo::new();
        let path = self.path;
        repo.write("other.txt", "o1\no2\n");
        if let Some(head) = self.content(self.head, |line| line.head) {
            repo.write(path, head);
        }
        repo.commit_all();
        repo.write("other.txt", "o1\nstaged\n");
        repo.git(["add", "other.txt"]);
        repo.write("other.txt", "o1\nunstaged\n");
        match self.content(self.index, |line| line.index) {
            Some(index) => {
                repo.write(path, index);
                repo.git(["--literal-pathspecs", "add", "--", path]);
            }
            None if self.head.exists => {
                repo.git(["--literal-pathspecs", "rm", "-q", "--cached", "--", path]);
            }
            None => {}
        }
        let file = repo.path().join(path);
        match self.content(self.worktree, |line| line.worktree) {
            Some(worktree) => repo.write(path, worktree),
            None if file.exists() => std::fs::remove_file(file).unwrap(),
            None => {}
        }
        repo
    }

    /// The case set up with its selection; rejected when its side of the file has no lines to select.
    fn prepare(&self) -> Result<Prepared, TestCaseError> {
        let repo = self.set_up();
        let git = repo.repo();
        let file = Prepared::file(&git, self.path)
            .ok_or_else(|| TestCaseError::reject("the file has no changes"))?;
        let diff = Prepared::diff(&git, &file, self.side)
            .ok_or_else(|| TestCaseError::reject("no lines on this side"))?;
        let changed = Prepared::changed(&diff);
        let picked = changed
            .iter()
            .zip(self.picks.iter().cycle())
            .filter(|(_, pick)| **pick)
            .map(|(line, _)| *line)
            .collect::<Selection>();
        let selection = match picked.0.is_empty() {
            true => changed.into_iter().take(1).collect(),
            false => picked,
        };
        Ok(Prepared {
            repo,
            git,
            path: self.path,
            side: self.side,
            file,
            diff,
            selection,
        })
    }
}

/// A case set up, with the file's status, its diff on the case's side, and the lines selected in it.
struct Prepared {
    repo: TempRepo,
    /// Kept rather than discovered again for each use, which costs two git runs.
    git: Repo,
    path: &'static str,
    side: Side,
    file: File,
    diff: FileDiff,
    selection: Selection,
}

impl Prepared {
    fn file(git: &Repo, path: &str) -> Option<File> {
        let status = git.status().unwrap();
        status
            .files
            .into_iter()
            .find(|file| file.path == Path::new(path))
    }

    /// The file's diff on `side` as the app reads it; `None` without lines to select, or when it is not a plain
    /// change line staging takes.
    fn diff(git: &Repo, file: &File, side: Side) -> Option<FileDiff> {
        let entry = file.side(side)?;
        let diff = match entry.change {
            Change::Untracked => git.diff_untracked(&file.path),
            Change::Modified | Change::Added | Change::Deleted => git.diff(&file.path, side),
            _ => return None,
        };
        Some(diff.unwrap()).filter(|diff| !diff.hunks().is_empty())
    }

    fn changed(diff: &FileDiff) -> Vec<(usize, usize)> {
        diff.hunks()
            .iter()
            .enumerate()
            .flat_map(|(hunk, lines)| {
                let lines = lines.lines().iter().enumerate();
                lines
                    .filter(|(_, line)| line.kind != LineKind::Context)
                    .map(move |(line, _)| (hunk, line))
            })
            .collect()
    }

    fn apply(&self) -> Result<(), TestCaseError> {
        self.git
            .apply_lines(&self.file, self.side, &self.diff, &self.selection)
            .map_err(|report| TestCaseError::fail(format!("{report:?}")))
    }

    /// The index content STAGE-SUBSET sets out for the selection; `None` for no entry.
    fn expected(&self) -> Option<Vec<u8>> {
        // With every line in one hunk, the walk sees the whole file. A creation or deletion already is one.
        let whole;
        let full = match self.diff.presence {
            Presence::Both => {
                let cached = match self.side {
                    Side::Unstaged => None,
                    Side::Staged => Some("--cached"),
                };
                let diff = ["--literal-pathspecs", "diff", "--no-color", "-U100000"]
                    .into_iter()
                    .chain(cached)
                    .chain(["--", self.path]);
                whole = FileDiff::parse(&self.repo.git(diff)).unwrap();
                &whole
            }
            Presence::Created(_) | Presence::Deleted(_) => &self.diff,
        };
        let hunks = self.diff.hunks();
        let selected = self
            .selection
            .0
            .iter()
            .map(|(hunk, line)| &hunks[*hunk].lines()[*line])
            .map(|line| (line.kind, line.content.as_slice()))
            .collect::<Vec<_>>();
        let kept = full
            .hunks()
            .iter()
            .flat_map(Hunk::lines)
            .filter(|line| {
                let selected = selected.contains(&(line.kind, line.content.as_slice()));
                match (line.kind, self.side) {
                    (LineKind::Context, _) => true,
                    (LineKind::Removed, Side::Unstaged) | (LineKind::Added, Side::Staged) => {
                        !selected
                    }
                    (LineKind::Added, Side::Unstaged) | (LineKind::Removed, Side::Staged) => {
                        selected
                    }
                }
            })
            .collect::<Vec<_>>();
        let gone = matches!(
            (self.side, &self.diff.presence),
            (Side::Unstaged, Presence::Deleted(_)) | (Side::Staged, Presence::Created(_))
        );
        if kept.is_empty() && gone {
            return None;
        }
        let bytes = kept
            .iter()
            .enumerate()
            .flat_map(|(number, line)| {
                let newline = number + 1 < kept.len() || line.newline == Newline::Present;
                line.content.iter().copied().chain(newline.then_some(b'\n'))
            })
            .collect();
        Some(bytes)
    }
}

/// The file's `git ls-files --stage -z` records.
fn entries(repo: &TempRepo, path: &str) -> String {
    let output = repo.git([
        "--literal-pathspecs",
        "ls-files",
        "--stage",
        "-z",
        "--",
        path,
    ]);
    String::from_utf8(output).unwrap()
}

/// Every other path's `git ls-files --stage -z` records.
fn other_entries(repo: &TempRepo, path: &str) -> Vec<String> {
    repo.index()
        .split('\0')
        .filter(|record| record.split_once('\t').is_none_or(|(_, name)| name != path))
        .map(str::to_owned)
        .collect()
}

/// The file's index content; `None` without an entry.
fn indexed(repo: &TempRepo, path: &str) -> Option<Vec<u8>> {
    let entries = entries(repo, path);
    let blob = entries.split(' ').nth(1)?;
    Some(repo.git(["cat-file", "blob", blob]))
}

/// Runs git with `args` on a copy of the index, returning the file's entries in that copy afterwards.
fn entries_after(repo: &TempRepo, path: &str, args: &[&str]) -> String {
    let copy = repo.path().join(".git/index.law");
    std::fs::copy(repo.path().join(".git/index"), &copy).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .arg("--literal-pathspecs")
            .args(args)
            .env("GIT_INDEX_FILE", &copy)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(args);
    git(&["ls-files", "--stage", "-z", "--", path])
}

/// The changed lines between two versions of the file's content, absent counting as empty, by kind, text and
/// newline.
fn changes(
    repo: &TempRepo,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
) -> Vec<(LineKind, Vec<u8>, Newline)> {
    let write = |name: &str, content: Option<&[u8]>| {
        let path = repo.path().join(".git").join(name);
        std::fs::write(&path, content.unwrap_or_default()).unwrap();
        path
    };
    let (before, after) = (write("law-before", before), write("law-after", after));
    let output = Command::new("git")
        .current_dir(repo.path())
        .args(["diff", "--no-index", "--no-color", "-U0", "--"])
        .args([&before, &after])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.code().is_some_and(|code| code <= 1));
    let diff = FileDiff::parse(&output.stdout).unwrap();
    diff.hunks()
        .iter()
        .flat_map(Hunk::lines)
        .map(|line| (line.kind, line.content.clone(), line.newline))
        .collect()
}

/// Whether unstaging `selection` puts back a `-` line in the same run of changed lines as a `+` line it keeps.
/// A diff prints each run's `-` lines before its `+` lines, so it does not say where among them the line was.
fn restores_among_kept(diff: &FileDiff, selection: &Selection) -> bool {
    diff.hunks().iter().enumerate().any(|(hunk, lines)| {
        let lines = lines.lines().iter().enumerate().collect::<Vec<_>>();
        lines
            .split(|(_, line)| line.kind == LineKind::Context)
            .any(|run| {
                let has = |kind, selected| {
                    run.iter().any(|(line, diff_line)| {
                        diff_line.kind == kind && selection.0.contains(&(hunk, *line)) == selected
                    })
                };
                has(LineKind::Removed, true) && has(LineKind::Added, false)
            })
    })
}

/// 64 cases a law, under a minute in all; set PROPTEST_CASES to search further.
fn config() -> ProptestConfig {
    match std::env::var_os("PROPTEST_CASES") {
        Some(_) => ProptestConfig::default(),
        None => ProptestConfig::with_cases(64),
    }
}

proptest! {
    #![proptest_config(config())]

    /// STAGE-SUBSET
    #[test]
    fn staging_a_selection_applies_exactly_it(case in cases(any_side(), any_membership())) {
        let prepared = case.prepare()?;
        let expected = prepared.expected();

        prepared.apply()?;

        prop_assert_eq!(indexed(&prepared.repo, case.path), expected);
    }

    /// STAGE-ALL
    #[test]
    fn staging_every_line_matches_git_add(
        case in cases(any_side(), any_membership()).prop_map(|case| Case { picks: vec![true], ..case })
    ) {
        let prepared = case.prepare()?;
        let whole: &[&str] = match case.side {
            Side::Unstaged => &["add", "-A", "--", case.path],
            Side::Staged => &["reset", "-q", "--", case.path],
        };
        let expected = entries_after(&prepared.repo, case.path, whole);

        prepared.apply()?;

        prop_assert_eq!(entries(&prepared.repo, case.path), expected);
    }

    /// STAGE-ISOLATION
    #[test]
    fn staging_a_selection_touches_nothing_else(case in cases(any_side(), any_membership())) {
        let prepared = case.prepare()?;
        let worktree = prepared.repo.worktree();
        let others = other_entries(&prepared.repo, case.path);

        prepared.apply()?;

        prop_assert_eq!(prepared.repo.worktree(), worktree);
        prop_assert_eq!(other_entries(&prepared.repo, case.path), others);
    }

    /// STAGE-ROUNDTRIP. A line only the index has, which staging removes, is discarded whenever selected, so the
    /// generator leaves it out rather than set up cases to discard.
    #[test]
    fn unstaging_what_staging_changed_restores_the_index(
        case in cases(
            Just(Side::Unstaged),
            any_membership().prop_filter("a line staging removes that HEAD never had", |line| {
                line.head || !line.index || line.worktree
            }),
        )
    ) {
        prop_assume!(case.index.exists || !case.head.exists, "a staged deletion with an untracked file");
        let prepared = case.prepare()?;
        let (repo, path) = (&prepared.repo, case.path);
        let entries_before = entries(repo, path);
        let before = indexed(repo, path);
        prop_assume!(
            case.head.exists || before.as_ref().is_none_or(|before| !before.is_empty()),
            "an empty file HEAD never had"
        );
        prepared.apply()?;
        let changed = changes(repo, before.as_deref(), indexed(repo, path).as_deref());
        let file = Prepared::file(&prepared.git, path);
        let staged = file
            .as_ref()
            .and_then(|file| Prepared::diff(&prepared.git, file, Side::Staged));
        let (Some(file), Some(staged)) = (file, staged) else {
            return Err(TestCaseError::reject("the staged diff shows none of it"));
        };
        let selection = Prepared::changed(&staged)
            .into_iter()
            .filter(|(hunk, line)| {
                let line = &staged.hunks()[*hunk].lines()[*line];
                changed.contains(&(line.kind, line.content.clone(), line.newline))
            })
            .collect::<Selection>();
        prop_assume!(selection.0.len() == changed.len(), "the staged diff shows only part of it");
        prop_assume!(!restores_among_kept(&staged, &selection), "the staged diff does not order it");

        let unstaged = prepared.git.apply_lines(&file, Side::Staged, &staged, &selection);

        prop_assert!(unstaged.is_ok(), "{:?}", unstaged.err());
        prop_assert_eq!(entries(repo, path), entries_before);
    }
}
