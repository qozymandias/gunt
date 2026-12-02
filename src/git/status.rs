//! `git status --porcelain=v2 -z` parsing.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use rootcause::prelude::*;

use super::{CommandExt, IndexWrite, Repo, batches, diff::Side};

/// The work tree's changes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// One per path, in git's order.
    pub files: Vec<File>,
}

/// A path's changes on each side: at least one of the two is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: PathBuf,
    pub staged: Option<Entry>,
    /// Untracked and unmerged paths are here only.
    pub unstaged: Option<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the repository root. Kept as raw bytes from git, so any file name round-trips.
    pub path: PathBuf,
    pub change: Change,
    pub object: Object,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed {
        from: PathBuf,
    },
    Copied {
        from: PathBuf,
    },
    Untracked,
    /// Shown but not stageable: resolving a conflict is left to the user's tools.
    Unmerged(Conflict),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    BothDeleted,
    AddedByUs,
    DeletedByThem,
    AddedByThem,
    DeletedByUs,
    BothAdded,
    BothModified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Object {
    File,
    Submodule,
}

impl Repo {
    pub fn status(&self) -> rootcause::Result<Status> {
        self.status_with(IndexWrite::Skip)
    }

    #[tracing::instrument(name = "status", skip_all)]
    pub fn status_with(&self, index: IndexWrite) -> rootcause::Result<Status> {
        let mut command = self.git_writing(index);
        // Normal mode, with untracked directories listed file by file below, rather than --untracked-files=all:
        // git keeps one untracked cache, in the mode status.showUntrackedFiles names (normal by default), and
        // bypasses it in any other mode. Only under IndexWrite::Save can gunt rewrite it either, so -uall would walk
        // every directory on every refresh.
        command.args(["status", "--porcelain=v2", "-z", "--untracked-files=normal"]);
        let records = Status::records(&command.run(&[0])?)?;
        let untracked = records
            .iter()
            .filter_map(|(_, unstaged)| unstaged.as_ref())
            .filter(|entry| entry.is_untracked_directory());
        // Normal mode reports nothing under a path the index still holds as a file, though a directory is there.
        let replaced = records
            .iter()
            .filter_map(|(_, unstaged)| unstaged.as_ref())
            .filter(|entry| {
                entry.change == Change::Deleted
                    && std::fs::symlink_metadata(self.root().join(&entry.path))
                        .is_ok_and(|metadata| metadata.is_dir())
            });
        let directories = untracked
            .chain(replaced)
            .map(|entry| entry.path.as_path())
            .collect::<HashSet<_>>();
        let mut below = self.untracked_below(&directories)?;
        let mut records = records
            .into_iter()
            .flat_map(|record| Status::expand(record, &mut below))
            .collect::<Vec<_>>();
        if below.values().any(|paths| !paths.is_empty()) {
            // Porcelain lists untracked paths after every other record, in byte order.
            let start = records
                .iter()
                .position(|(staged, unstaged)| {
                    staged.is_none()
                        && unstaged
                            .as_ref()
                            .is_some_and(|entry| entry.change == Change::Untracked)
                })
                .unwrap_or(records.len());
            records.extend(below.into_values().flatten().map(Status::untracked));
            records[start..].sort_by(|(_, a), (_, b)| {
                let a = a.as_ref().map(|entry| entry.path.as_os_str().as_bytes());
                a.cmp(&b.as_ref().map(|entry| entry.path.as_os_str().as_bytes()))
            });
        }
        Ok(Status::from_records(records))
    }

    /// Every untracked, unignored path below each of `directories`, by directory, as --untracked-files=all
    /// lists them: files, and a nested repository as its directory.
    fn untracked_below(
        &self,
        directories: &HashSet<&Path>,
    ) -> rootcause::Result<HashMap<PathBuf, Vec<PathBuf>>> {
        // Without its trailing slash a directory is met by the walk from its parent, where a nested repository
        // is recognised as one rather than walked into.
        let pathspecs = directories.iter().map(|directory| {
            let bytes = directory.as_os_str().as_bytes();
            OsStr::from_bytes(bytes.strip_suffix(b"/").unwrap_or(bytes))
        });
        let outputs = batches(pathspecs)
            .into_iter()
            .map(|batch| {
                let mut command = self.git();
                command
                    .args(["ls-files", "-z", "--others", "--exclude-standard", "--"])
                    .args(batch);
                command.run(&[0])
            })
            .collect::<rootcause::Result<Vec<_>>>()?;
        let mut below = HashMap::<PathBuf, Vec<PathBuf>>::new();
        outputs
            .iter()
            .flat_map(|output| output.split(|byte| *byte == 0))
            .filter(|path| !path.is_empty())
            .map(Status::path)
            .try_for_each(|path| {
                let directory = path
                    .ancestors()
                    .find(|ancestor| directories.contains(ancestor))
                    .ok_or_else(|| {
                        report!("ls-files listed {path:?}, outside the directories asked for")
                    })?
                    .to_path_buf();
                below.entry(directory).or_default().push(path);
                Ok::<_, Report>(())
            })?;
        Ok(below)
    }
}

/// A status record's staged and unstaged entries.
type Record = (Option<Entry>, Option<Entry>);

impl Status {
    /// Parses `git status --porcelain=v2 -z` output, keeping git's order.
    pub fn parse(output: &[u8]) -> rootcause::Result<Self> {
        Ok(Self::from_records(Self::records(output)?))
    }

    fn records(output: &[u8]) -> rootcause::Result<Vec<Record>> {
        let mut records = Vec::new();
        let mut fields = output
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty());
        // A rename or copy record is followed by a second NUL-terminated field, so records are not one per item.
        while let Some(record) = fields.next() {
            records.push(
                Self::sides(record, &mut fields).attach_with(|| {
                    format!("status record: {:?}", String::from_utf8_lossy(record))
                })?,
            );
        }
        Ok(records)
    }

    /// `record`, or for an untracked directory, a record for each of its paths in `below`.
    fn expand(record: Record, below: &mut HashMap<PathBuf, Vec<PathBuf>>) -> Vec<Record> {
        match &record.1 {
            Some(directory) if directory.is_untracked_directory() => below
                .remove(&directory.path)
                .unwrap_or_default()
                .into_iter()
                .map(Status::untracked)
                .collect(),
            _ => vec![record],
        }
    }

    fn untracked(path: PathBuf) -> Record {
        let entry = Entry {
            path,
            change: Change::Untracked,
            object: Object::File,
        };
        (None, Some(entry))
    }

    fn from_records(records: impl IntoIterator<Item = Record>) -> Self {
        let mut status = Self::default();
        let mut positions = HashMap::<PathBuf, usize>::new();
        records
            .into_iter()
            .for_each(|(staged, unstaged)| status.add(staged, unstaged, &mut positions));
        status
    }

    /// Adds a record's sides to its path's file, which `positions` finds by path: a staged deletion and an
    /// untracked record can share one.
    fn add(
        &mut self,
        staged: Option<Entry>,
        unstaged: Option<Entry>,
        positions: &mut HashMap<PathBuf, usize>,
    ) {
        let Some(path) = staged
            .as_ref()
            .or(unstaged.as_ref())
            .map(|entry| entry.path.clone())
        else {
            return;
        };
        let at = *positions.entry(path.clone()).or_insert(self.files.len());
        if at == self.files.len() {
            self.files.push(File {
                path,
                staged: None,
                unstaged: None,
            });
        }
        let file = &mut self.files[at];
        if let Some(entry) = staged {
            file.staged = Some(entry);
        }
        if let Some(entry) = unstaged {
            file.unstaged = Some(entry);
        }
    }

    /// A record's staged and unstaged entries; neither for a record gunt does not show.
    fn sides<'a>(
        record: &'a [u8],
        fields: &mut impl Iterator<Item = &'a [u8]>,
    ) -> rootcause::Result<(Option<Entry>, Option<Entry>)> {
        match record.first() {
            Some(b'1') => {
                let [_, xy, sub, _, _, _, _, _, path] = Self::split::<9>(record)?;
                Self::both_sides(xy, sub, path, None)
            }
            Some(b'2') => {
                let [_, xy, sub, _, _, _, _, _, _, path] = Self::split::<10>(record)?;
                let from = fields
                    .next()
                    .ok_or_else(|| report!("rename record without its original path"))?;
                Self::both_sides(xy, sub, path, Some(from))
            }
            Some(b'u') => {
                let [_, xy, sub, _, _, _, _, _, _, _, path] = Self::split::<11>(record)?;
                let change = Change::Unmerged(Conflict::from_xy(xy)?);
                let entry = Entry {
                    path: Self::path(path),
                    change,
                    object: Object::from_sub(sub)?,
                };
                Ok((None, Some(entry)))
            }
            Some(b'?') => {
                let path = record
                    .strip_prefix(b"? ")
                    .ok_or_else(|| report!("malformed untracked record"))?;
                let entry = Entry {
                    path: Self::path(path),
                    change: Change::Untracked,
                    object: Object::File,
                };
                Ok((None, Some(entry)))
            }
            Some(b'!' | b'#') => Ok((None, None)),
            _ => bail!("unrecognised status record"),
        }
    }

    fn both_sides(
        xy: &[u8],
        sub: &[u8],
        path: &[u8],
        from: Option<&[u8]>,
    ) -> rootcause::Result<(Option<Entry>, Option<Entry>)> {
        let &[x, y] = xy else {
            bail!("malformed XY field")
        };
        let object = Object::from_sub(sub)?;
        let entry = |change| Entry {
            path: Self::path(path),
            change,
            object,
        };
        Ok((
            Change::from_code(x, from)?.map(entry),
            Change::from_code(y, from)?.map(entry),
        ))
    }

    /// The record's first `N` space-separated fields; the last one is the path, which may itself hold spaces.
    fn split<const N: usize>(record: &[u8]) -> rootcause::Result<[&[u8]; N]> {
        record
            .splitn(N, |byte| *byte == b' ')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|fields: Vec<_>| report!("expected {N} fields, found {}", fields.len()))
    }

    pub(super) fn path(bytes: &[u8]) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(bytes))
    }
}

impl Entry {
    /// Where its content was before the change: a rename's or copy's source, else its own path.
    pub fn old_path(&self) -> &Path {
        match &self.change {
            Change::Renamed { from } | Change::Copied { from } => from,
            _ => &self.path,
        }
    }

    /// Whether git listed it as an untracked directory, as it does in normal mode for a directory of untracked
    /// files and in any mode for a nested repository.
    fn is_untracked_directory(&self) -> bool {
        self.change == Change::Untracked && self.path.as_os_str().as_bytes().ends_with(b"/")
    }
}

/// The path it is listed under: a rename's new path.
impl AsRef<Path> for Entry {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for File {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl File {
    /// Its change on `side`.
    pub fn side(&self, side: Side) -> Option<&Entry> {
        match side {
            Side::Unstaged => self.unstaged.as_ref(),
            Side::Staged => self.staged.as_ref(),
        }
    }

    /// Its changes, unstaged first.
    pub fn sides(&self) -> impl Iterator<Item = (Side, &Entry)> {
        [Side::Unstaged, Side::Staged]
            .into_iter()
            .filter_map(|side| Some((side, self.side(side)?)))
    }
}

impl Change {
    /// The status letter shown beside a path: porcelain's `M`, `T`, `A`, `D`, `R`, `C`, `?` for untracked,
    /// and a conflict's two-letter code such as `UU`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::TypeChanged => "T",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed { .. } => "R",
            Self::Copied { .. } => "C",
            Self::Untracked => "?",
            Self::Unmerged(conflict) => conflict.code(),
        }
    }

    /// One side of an XY code; `None` for `.` (unchanged on that side).
    pub(super) fn from_code(code: u8, from: Option<&[u8]>) -> rootcause::Result<Option<Self>> {
        let original = || {
            from.map(Status::path)
                .ok_or_else(|| report!("rename or copy without its original path").into_dynamic())
        };
        Ok(Some(match code {
            b'.' => return Ok(None),
            b'M' => Self::Modified,
            b'T' => Self::TypeChanged,
            b'A' => Self::Added,
            b'D' => Self::Deleted,
            b'R' => Self::Renamed { from: original()? },
            b'C' => Self::Copied { from: original()? },
            _ => bail!("unknown change code {:?}", char::from(code)),
        }))
    }
}

impl Conflict {
    const ALL: [Self; 7] = [
        Self::BothDeleted,
        Self::AddedByUs,
        Self::DeletedByThem,
        Self::AddedByThem,
        Self::DeletedByUs,
        Self::BothAdded,
        Self::BothModified,
    ];

    /// The porcelain XY code, such as `UU`.
    pub fn code(self) -> &'static str {
        match self {
            Self::BothDeleted => "DD",
            Self::AddedByUs => "AU",
            Self::DeletedByThem => "UD",
            Self::AddedByThem => "UA",
            Self::DeletedByUs => "DU",
            Self::BothAdded => "AA",
            Self::BothModified => "UU",
        }
    }

    fn from_xy(xy: &[u8]) -> rootcause::Result<Self> {
        let conflict = Self::ALL
            .into_iter()
            .find(|conflict| conflict.code().as_bytes() == xy);
        conflict.ok_or_else(|| {
            report!("unknown conflict code {:?}", String::from_utf8_lossy(xy)).into_dynamic()
        })
    }
}

impl Object {
    fn from_sub(sub: &[u8]) -> rootcause::Result<Self> {
        Ok(match sub.first() {
            Some(b'N') => Self::File,
            Some(b'S') => Self::Submodule,
            _ => bail!("unknown submodule field {:?}", String::from_utf8_lossy(sub)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

    use super::*;
    use crate::test_support::TempRepo;

    #[test]
    fn a_saving_status_honours_the_users_own_git_optional_locks() {
        let repo = TempRepo::new();
        repo.write("f", "f\n");
        repo.commit_all();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(repo.path().join("f"))
            .and_then(|file| file.set_modified(hour_ago))
            .expect("touch f");

        let git = repo.repo().with_optional_locks(Some("0"));
        git.status_with(IndexWrite::Save).unwrap();

        // diff-files never refreshes the index, so `f` stays listed while its saved stat data is stale.
        assert_eq!(repo.git(["diff-files", "--name-only"]), b"f\n");
    }

    fn entry(path: &str, change: Change) -> Entry {
        Entry {
            path: PathBuf::from(path),
            change,
            object: Object::File,
        }
    }

    impl Status {
        /// Its entries on `side`, in git's order.
        fn entries(&self, side: Side) -> Vec<Entry> {
            self.files
                .iter()
                .filter_map(|file| file.side(side))
                .cloned()
                .collect()
        }
    }

    #[test]
    fn modified_in_both_index_and_work_tree() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        repo.write("f.txt", "2\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "3\n");

        let status = repo.repo().status().unwrap();

        assert_eq!(
            status.entries(Side::Staged),
            vec![entry("f.txt", Change::Modified)]
        );
        assert_eq!(
            status.entries(Side::Unstaged),
            vec![entry("f.txt", Change::Modified)]
        );
    }

    #[test]
    fn untracked_files_are_listed_one_by_one_as_untracked_files_all_lists_them() {
        let repo = TempRepo::new();
        repo.write(".gitignore", "*.log\n");
        repo.write("tracked/kept.txt", "1\n");
        repo.write("gone.txt", "1\n");
        repo.write("left.txt", "1\n");
        repo.commit_all();
        repo.git(["rm", "-q", "gone.txt"]);
        repo.write("gone.txt/inside", "x\n");
        std::fs::remove_file(repo.path().join("left.txt")).unwrap();
        repo.write("left.txt/inside", "x\n");
        repo.write("root.txt", "x\n");
        repo.write("tracked/new.txt", "x\n");
        repo.write("u/a.txt", "x\n");
        repo.write("u/v/w/b.txt", "x\n");
        repo.write("u/v/skip.log", "x\n");
        repo.write("only-ignored/x.log", "x\n");
        std::fs::create_dir_all(repo.path().join("empty/inner")).unwrap();
        repo.write("odd */we ird\nname", "x\n");
        repo.write("*/literal", "x\n");
        repo.git(["init", "-q", "sub"]);
        repo.git(["init", "-q", "holder/nested"]);

        let all = repo.git(["status", "--porcelain=v2", "-z", "--untracked-files=all"]);

        assert_eq!(repo.repo().status().unwrap(), Status::parse(&all).unwrap());
    }

    #[test]
    fn more_untracked_directories_than_one_command_line_holds_are_all_listed() {
        let repo = TempRepo::new();
        repo.write("kept.txt", "1\n");
        repo.commit_all();
        // About 1.3 MB of directory names, above macOS's 1 MB ARG_MAX.
        let long = "x".repeat(250);
        (0..5_000).for_each(|n| repo.write(format!("{n:04}{long}/f"), ""));

        let all = repo.git(["status", "--porcelain=v2", "-z", "--untracked-files=all"]);

        assert_eq!(repo.repo().status().unwrap(), Status::parse(&all).unwrap());
    }

    #[test]
    fn added_deleted_and_untracked() {
        let repo = TempRepo::new();
        repo.write("gone-staged.txt", "staged deletion\n");
        repo.write("gone-unstaged.txt", "unstaged deletion\n");
        repo.commit_all();
        repo.write("new.txt", "addition\n");
        repo.git(["add", "new.txt"]);
        repo.git(["rm", "-q", "gone-staged.txt"]);
        std::fs::remove_file(repo.path().join("gone-unstaged.txt")).unwrap();
        repo.write("dir/untracked.txt", "x\n");

        let status = repo.repo().status().unwrap();

        assert_eq!(
            status.entries(Side::Staged),
            vec![
                entry("gone-staged.txt", Change::Deleted),
                entry("new.txt", Change::Added)
            ]
        );
        assert_eq!(
            status.entries(Side::Unstaged),
            vec![
                entry("gone-unstaged.txt", Change::Deleted),
                entry("dir/untracked.txt", Change::Untracked)
            ]
        );
    }

    #[test]
    fn each_path_is_one_file_in_git_order() {
        let repo = TempRepo::new();
        repo.write("a.txt", "1\n");
        repo.write("old.txt", "renamed\n");
        repo.write("gone.txt", "untracked again\n");
        repo.commit_all();
        repo.write("a.txt", "2\n");
        repo.git(["add", "a.txt"]);
        repo.write("a.txt", "3\n");
        repo.git(["mv", "old.txt", "new.txt"]);
        repo.write("new.txt", "renamed\nedited\n");
        repo.git(["rm", "-q", "--cached", "gone.txt"]);
        repo.write("u.txt", "x\n");

        let status = repo.repo().status().unwrap();

        let file = |path: &str, staged: Option<Change>, unstaged: Option<Change>| File {
            path: PathBuf::from(path),
            staged: staged.map(|change| entry(path, change)),
            unstaged: unstaged.map(|change| entry(path, change)),
        };
        let from = PathBuf::from("old.txt");
        assert_eq!(
            status.files,
            vec![
                file("a.txt", Some(Change::Modified), Some(Change::Modified)),
                file("gone.txt", Some(Change::Deleted), Some(Change::Untracked)),
                file(
                    "new.txt",
                    Some(Change::Renamed { from }),
                    Some(Change::Modified)
                ),
                file("u.txt", None, Some(Change::Untracked)),
            ]
        );
    }

    #[test]
    fn intent_to_add_is_an_unstaged_addition() {
        let repo = TempRepo::new();
        repo.commit_all();
        repo.write("f.txt", "x\n");
        repo.git(["add", "-N", "f.txt"]);

        let status = repo.repo().status().unwrap();

        assert_eq!(status.entries(Side::Staged), vec![]);
        assert_eq!(
            status.entries(Side::Unstaged),
            vec![entry("f.txt", Change::Added)]
        );
    }

    #[test]
    fn rename_keeps_the_original_path() {
        let repo = TempRepo::new();
        repo.write("old name.txt", "same content\n");
        repo.commit_all();
        repo.git(["mv", "old name.txt", "new name.txt"]);

        let status = repo.repo().status().unwrap();

        let from = PathBuf::from("old name.txt");
        assert_eq!(
            status.entries(Side::Staged),
            vec![entry("new name.txt", Change::Renamed { from })]
        );
        assert_eq!(status.entries(Side::Unstaged), vec![]);
    }

    #[test]
    fn copy_keeps_the_original_path() {
        let repo = TempRepo::new();
        repo.git(["config", "status.renames", "copies"]);
        repo.write("a.txt", "copied content\n");
        repo.commit_all();
        repo.write("a.txt", "copied content\nchanged\n");
        repo.write("b.txt", "copied content\n");
        repo.git(["add", "-A"]);

        let status = repo.repo().status().unwrap();

        let from = PathBuf::from("a.txt");
        assert_eq!(
            status.entries(Side::Staged),
            vec![
                entry("a.txt", Change::Modified),
                entry("b.txt", Change::Copied { from })
            ]
        );
    }

    #[test]
    fn type_change_from_file_to_symlink() {
        let repo = TempRepo::new();
        repo.write("link", "x\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", repo.path().join("link")).unwrap();

        let status = repo.repo().status().unwrap();

        assert_eq!(
            status.entries(Side::Unstaged),
            vec![entry("link", Change::TypeChanged)]
        );
    }

    #[test]
    fn unmerged_paths_are_unstaged_conflicts() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");

        let status = repo.repo().status().unwrap();

        assert_eq!(
            status.files,
            vec![File {
                path: PathBuf::from("f.txt"),
                staged: None,
                unstaged: Some(entry("f.txt", Change::Unmerged(Conflict::BothModified))),
            }]
        );
    }

    #[test]
    fn submodule_entries_are_marked() {
        let repo = TempRepo::new();
        repo.commit_all();
        let sub = repo.path().join("sub");
        repo.write("sub/f.txt", "x\n");
        let in_sub = |args: &[&str]| {
            repo.git(
                [OsStr::new("-C"), sub.as_os_str()]
                    .into_iter()
                    .chain(args.iter().map(OsStr::new)),
            )
        };
        in_sub(&["init", "-q"]);
        in_sub(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "s",
        ]);
        repo.git(["add", "sub"]);

        let status = repo.repo().status().unwrap();

        let added = Entry {
            path: PathBuf::from("sub"),
            change: Change::Added,
            object: Object::Submodule,
        };
        assert_eq!(status.entries(Side::Staged), vec![added]);
    }

    #[test]
    fn paths_with_spaces_newlines_and_invalid_utf8_round_trip() {
        let repo = TempRepo::new();
        repo.commit_all();
        repo.write("a b\nc.txt", "x\n");
        // macOS file systems reject invalid UTF-8 names, so this one exists only in the index.
        let blob = String::from_utf8(repo.git(["hash-object", "-w", "--stdin"])).unwrap();
        let invalid = OsStr::from_bytes(b"bad\xff name");
        let mut cacheinfo = format!("100644,{},", blob.trim()).into_bytes();
        cacheinfo.extend_from_slice(invalid.as_bytes());
        repo.git(
            [
                OsStr::new("update-index"),
                OsStr::new("--add"),
                OsStr::new("--cacheinfo"),
            ]
            .into_iter()
            .chain([OsStr::from_bytes(&cacheinfo)]),
        );

        let status = repo.repo().status().unwrap();

        let invalid = Path::new(invalid).to_path_buf();
        let added = Entry {
            path: invalid.clone(),
            change: Change::Added,
            object: Object::File,
        };
        let deleted = Entry {
            path: invalid,
            change: Change::Deleted,
            object: Object::File,
        };
        assert_eq!(status.entries(Side::Staged), vec![added]);
        assert_eq!(
            status.entries(Side::Unstaged),
            vec![deleted, entry("a b\nc.txt", Change::Untracked)]
        );
    }
}
