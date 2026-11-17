//! `git status --porcelain=v2 -z` parsing.

use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

use rootcause::prelude::*;

use super::{CommandExt, Repo};

/// The work tree's changes, split into the two lists gzy shows.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Changes in the index relative to HEAD.
    pub staged: Vec<Entry>,
    /// Changes in the work tree relative to the index, plus untracked and unmerged paths.
    pub unstaged: Vec<Entry>,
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
        let mut command = self.git();
        command.args(["status", "--porcelain=v2", "-z", "--untracked-files=all"]);
        Status::parse(&command.run(&[0])?)
    }
}

impl Status {
    /// Parses `git status --porcelain=v2 -z` output, keeping git's order.
    pub fn parse(output: &[u8]) -> rootcause::Result<Self> {
        let mut status = Self::default();
        let mut fields = output
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty());
        // A rename or copy record is followed by a second NUL-terminated field, so records are not one per item.
        while let Some(record) = fields.next() {
            status
                .push(record, &mut fields)
                .attach_with(|| format!("status record: {:?}", String::from_utf8_lossy(record)))?;
        }
        Ok(status)
    }

    fn push<'a>(
        &mut self,
        record: &'a [u8],
        fields: &mut impl Iterator<Item = &'a [u8]>,
    ) -> rootcause::Result<()> {
        match record.first() {
            Some(b'1') => {
                let [_, xy, sub, _, _, _, _, _, path] = Self::split::<9>(record)?;
                self.push_sides(xy, sub, path, None)
            }
            Some(b'2') => {
                let [_, xy, sub, _, _, _, _, _, _, path] = Self::split::<10>(record)?;
                let from = fields
                    .next()
                    .ok_or_else(|| report!("rename record without its original path"))?;
                self.push_sides(xy, sub, path, Some(from))
            }
            Some(b'u') => {
                let [_, xy, sub, _, _, _, _, _, _, _, path] = Self::split::<11>(record)?;
                let change = Change::Unmerged(Conflict::from_xy(xy)?);
                self.unstaged.push(Entry {
                    path: Self::path(path),
                    change,
                    object: Object::from_sub(sub)?,
                });
                Ok(())
            }
            Some(b'?') => {
                let path = record
                    .strip_prefix(b"? ")
                    .ok_or_else(|| report!("malformed untracked record"))?;
                self.unstaged.push(Entry {
                    path: Self::path(path),
                    change: Change::Untracked,
                    object: Object::File,
                });
                Ok(())
            }
            Some(b'!' | b'#') => Ok(()),
            _ => bail!("unrecognised status record"),
        }
    }

    fn push_sides(
        &mut self,
        xy: &[u8],
        sub: &[u8],
        path: &[u8],
        from: Option<&[u8]>,
    ) -> rootcause::Result<()> {
        let &[x, y] = xy else {
            bail!("malformed XY field")
        };
        let object = Object::from_sub(sub)?;
        let staged = Change::from_code(x, from)?.map(|change| Entry {
            path: Self::path(path),
            change,
            object,
        });
        let unstaged = Change::from_code(y, from)?.map(|change| Entry {
            path: Self::path(path),
            change,
            object,
        });
        self.staged.extend(staged);
        self.unstaged.extend(unstaged);
        Ok(())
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

    fn entry(path: &str, change: Change) -> Entry {
        Entry {
            path: PathBuf::from(path),
            change,
            object: Object::File,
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

        assert_eq!(status.staged, vec![entry("f.txt", Change::Modified)]);
        assert_eq!(status.unstaged, vec![entry("f.txt", Change::Modified)]);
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
            status.staged,
            vec![
                entry("gone-staged.txt", Change::Deleted),
                entry("new.txt", Change::Added)
            ]
        );
        assert_eq!(
            status.unstaged,
            vec![
                entry("gone-unstaged.txt", Change::Deleted),
                entry("dir/untracked.txt", Change::Untracked)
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

        assert_eq!(status.staged, vec![]);
        assert_eq!(status.unstaged, vec![entry("f.txt", Change::Added)]);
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
            status.staged,
            vec![entry("new name.txt", Change::Renamed { from })]
        );
        assert_eq!(status.unstaged, vec![]);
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
            status.staged,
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

        assert_eq!(status.unstaged, vec![entry("link", Change::TypeChanged)]);
    }

    #[test]
    fn unmerged_paths_are_unstaged_conflicts() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");

        let status = repo.repo().status().unwrap();

        assert_eq!(status.staged, vec![]);
        assert_eq!(
            status.unstaged,
            vec![entry("f.txt", Change::Unmerged(Conflict::BothModified))]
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
        assert_eq!(status.staged, vec![added]);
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
        assert_eq!(status.staged, vec![added]);
        assert_eq!(
            status.unstaged,
            vec![deleted, entry("a b\nc.txt", Change::Untracked)]
        );
    }
}
