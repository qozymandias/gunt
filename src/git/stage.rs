//! File-level staging and unstaging.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    iter,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use rootcause::prelude::*;

use super::{CommandExt, Pathspecs, Repo};
use crate::git::status::{Change, Entry, File, Object};

impl Repo {
    /// Stages `file` in full, as `git add -A` would. Only its own path: a staged rename's original path is in
    /// neither the index nor the worktree, and `git add` fails on a pathspec that matches nothing.
    pub fn stage_file(&self, file: &File) -> rootcause::Result<()> {
        self.stage_files(&[file])
    }

    /// Stages every one of `files` with an unstaged change in full with one `git add`, each as `stage_file`
    /// would; nothing when one has a merge conflict or is an untracked repository, naming the first. A file
    /// under another's path (`d/p/q` under a deleted `d/p`) is staged by that file's pathspec, which then
    /// matches everything under it.
    #[tracing::instrument(skip_all)]
    pub fn stage_files(&self, files: &[&File]) -> rootcause::Result<()> {
        files.iter().try_for_each(|file| file.refuse_conflict())?;
        files
            .iter()
            .try_for_each(|file| file.refuse_nested_repository())?;
        // A file with nothing unstaged is staged in full already, and a staged deletion matches no path.
        let files = files
            .iter()
            .filter(|file| file.unstaged.is_some())
            .collect::<Vec<_>>();
        // `git add -A` with no pathspec stages the whole worktree.
        if files.is_empty() {
            return Ok(());
        }
        let paths = files
            .iter()
            .map(|file| file.path.as_path())
            .collect::<HashSet<_>>();
        let above = files
            .iter()
            .flat_map(|file| file.path.ancestors().skip(1))
            .collect::<HashSet<_>>();
        let input = files
            .iter()
            // Named on its own beside a symlink it is under, `git add` refuses it as beyond the symlink.
            .filter(|file| !file.path.ancestors().skip(1).any(|dir| paths.contains(dir)))
            .flat_map(|file| {
                let below = match above.contains(file.path.as_path())
                    || file.is_submodule()
                    || self.root().join(&file.path).is_symlink()
                {
                    true => Below::Matched,
                    false => Below::Excluded,
                };
                below.pathspecs(&file.path)
            })
            .fold(Vec::new(), |mut input, pathspec| {
                input.extend(pathspec.as_bytes());
                input.push(0);
                input
            });
        // On stdin: a directory's pathspecs can exceed ARG_MAX, and one command keeps the index write whole.
        self.git_with(Pathspecs::Magic)
            .args(["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"])
            .feed(&input, &[0])?;
        Ok(())
    }

    /// Puts `file`'s index entries back to HEAD's, a staged rename's original path with them, in one index write:
    /// each path HEAD has a blob or submodule at is restored to it, and every other path is removed. Exact paths,
    /// never pathspecs; but as with `git reset`, restoring `d` drops any other staged `d/...` entry, and restoring
    /// `d/f` a staged `d`, since the index cannot hold a file and a directory of the same name.
    pub fn unstage_file(&self, file: &File) -> rootcause::Result<()> {
        self.unstage_files(&[file])
    }

    /// Unstages every one of `files` in one index write, each as `unstage_file` would; nothing when one has a
    /// merge conflict, naming the first.
    #[tracing::instrument(skip_all)]
    pub fn unstage_files(&self, files: &[&File]) -> rootcause::Result<()> {
        files.iter().try_for_each(|file| file.refuse_conflict())?;
        let paths = files
            .iter()
            .flat_map(|file| file.index_paths())
            .collect::<Vec<_>>();
        let head = self.head()?;
        let entries = match &head {
            Some(head) => self.head_entries(head, &paths)?,
            None => Vec::new(),
        };
        // Mode 0 removes a path, whatever well-formed object id comes with it (git-update-index, USING
        // --INDEX-INFO); HEAD's id, else the empty blob's, is one in the repository's hash.
        let removal = match head {
            Some(head) => head,
            None => self.empty_blob()?,
        };
        let restored = entries
            .iter()
            .map(|entry| entry.path.as_path())
            .collect::<HashSet<_>>();
        let removed = paths
            .iter()
            .filter(|path| !restored.contains(*path))
            .map(|path| (format!("0 {removal}\t"), path.as_os_str()));
        let input = entries
            .iter()
            .map(|entry| {
                let meta = format!("{} {} {}\t", entry.mode, entry.kind, entry.oid);
                (meta, entry.path.as_os_str())
            })
            .chain(removed)
            .fold(Vec::new(), |mut input, (meta, path)| {
                input.extend(meta.as_bytes());
                input.extend(path.as_bytes());
                input.push(0);
                input
            });
        // --replace lets `d/f` back in while the rename's `d` is still in the index; its removal follows.
        // --index-info reads stdin as soon as it is parsed, so the options it relies on come before it.
        self.git()
            .args(["update-index", "--add", "--replace", "-z", "--index-info"])
            .feed(&input, &[0])
            .map(drop)
    }

    /// The empty blob's id, in the repository's hash.
    fn empty_blob(&self) -> rootcause::Result<String> {
        let output = self
            .git()
            .args(["hash-object", "-t", "blob", "--stdin"])
            .feed(b"", &[0])?;
        let id = String::from_utf8(output).context("reading the empty blob's id")?;
        Ok(id.trim_end().to_owned())
    }

    /// HEAD's blobs and submodules at exactly `paths`, read in batches that each fit in one command line.
    fn head_entries(&self, head: &str, paths: &[&Path]) -> rootcause::Result<Vec<HeadEntry>> {
        let wanted = paths.iter().copied().collect::<HashSet<_>>();
        let outputs = super::batches(paths.iter().map(|path| path.as_os_str()))
            .into_iter()
            .map(|batch| {
                let mut command = self.git();
                command.args(["ls-tree", "-z", head, "--"]).args(batch);
                command.run(&[0])
            })
            .collect::<rootcause::Result<Vec<_>>>()?;
        let entries = outputs
            .iter()
            .flat_map(|output| output.split(|byte| *byte == 0))
            .filter(|record| !record.is_empty())
            .map(HeadEntry::parse)
            .collect::<rootcause::Result<Vec<_>>>()?;
        // Given a directory and a path under it, ls-tree lists everything the directory holds.
        Ok(entries
            .into_iter()
            .filter(|entry| entry.kind != "tree" && wanted.contains(entry.path.as_path()))
            .collect())
    }
}

/// One entry of a `git ls-tree -z` listing.
#[derive(Debug)]
struct HeadEntry {
    mode: String,
    kind: String,
    oid: String,
    path: PathBuf,
}

impl HeadEntry {
    /// Parses `<mode> SP <type> SP <oid> TAB <path>`.
    fn parse(record: &[u8]) -> rootcause::Result<Self> {
        let malformed = || {
            report!("malformed git ls-tree record")
                .attach(String::from_utf8_lossy(record).into_owned())
        };
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(malformed)?;
        let meta = std::str::from_utf8(&record[..tab]).map_err(|_| malformed())?;
        let mut fields = meta.split(' ').map(str::to_owned);
        let (Some(mode), Some(kind), Some(oid), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(malformed().into_dynamic());
        };
        Ok(Self {
            mode,
            kind,
            oid,
            path: PathBuf::from(OsStr::from_bytes(&record[tab + 1..])),
        })
    }
}

/// What a file's pathspecs do with the paths under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Below {
    /// Excluded: a pathspec also matches everything under a directory of its name, such as an untracked `d/p/q`
    /// beside a deleted `d/p`, or HEAD's source of a rename out of it.
    Excluded,
    /// Matched. Excluding `sub/` excludes the submodule `sub` itself, `git add` refuses any pathspec beyond a
    /// symlink, so a directory a symlink replaced stages with it, and a file staged with others under its path
    /// would exclude them, since an exclude applies to every pathspec of a command.
    Matched,
}

impl Below {
    fn pathspecs(self, path: &Path) -> impl Iterator<Item = OsString> {
        let pathspec = |magic: &str, suffix: &str| {
            let mut pathspec = OsString::from(magic);
            pathspec.push(path);
            pathspec.push(suffix);
            pathspec
        };
        let exclude = (self == Self::Excluded).then(|| pathspec(":(exclude,literal)", "/"));
        iter::once(pathspec(":(literal)", "")).chain(exclude)
    }
}

impl File {
    pub(super) fn is_submodule(&self) -> bool {
        self.sides()
            .any(|(_, entry)| entry.object == Object::Submodule)
    }

    /// The paths this file has in the index: a staged rename's original path, then its own.
    fn index_paths(&self) -> impl Iterator<Item = &Path> {
        let from = match self.staged.as_ref().map(|entry| &entry.change) {
            Some(Change::Renamed { from }) => Some(from.as_path()),
            _ => None,
        };
        from.into_iter().chain(iter::once(self.path.as_path()))
    }

    /// Status lists an untracked repository inside the worktree as its directory, `sub/`, and `git add` of it
    /// stages nothing. Its entry's path keeps the slash even where the file's, shared with a deletion of `sub`,
    /// does not.
    fn refuse_nested_repository(&self) -> rootcause::Result<()> {
        if let Some(entry) = &self.unstaged
            && entry.change == Change::Untracked
            && entry.path.as_os_str().as_bytes().ends_with(b"/")
        {
            bail!(
                "{} is a git repository of its own; add it with git submodule add",
                entry.path.display()
            );
        }
        Ok(())
    }

    fn refuse_conflict(&self) -> rootcause::Result<()> {
        if let Some(Entry {
            change: Change::Unmerged(_),
            ..
        }) = &self.unstaged
        {
            bail!(
                "{} has a merge conflict; resolve it with your merge tool",
                self.path.display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, ffi::OsStr, path::PathBuf};

    use super::*;
    use crate::{
        git::status::{Change, File, Status},
        test_support::TempRepo,
    };

    /// One file per kind of change, each committed first so the change is against HEAD.
    fn every_kind(repo: &TempRepo) {
        repo.write("modified.txt", "one\n");
        repo.write("deleted.txt", "gone\n");
        repo.write("binary.bin", b"\x00\x01\x02");
        repo.write("mode.sh", "echo\n");
        repo.commit_all();
        repo.write("modified.txt", "two\n");
        std::fs::remove_file(repo.path().join("deleted.txt")).unwrap();
        repo.write("binary.bin", b"\x00\x03\x02");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("mode.sh"), executable).unwrap();
        repo.write("untracked.txt", "new\n");
    }

    #[test]
    fn staging_moves_each_kind_of_change_to_the_staged_side() {
        let repo = TempRepo::new();
        every_kind(&repo);
        let git = repo.repo();
        let worktree = repo.worktree();

        let status = git.status().unwrap();
        status
            .files
            .iter()
            .for_each(|file| git.stage_file(file).unwrap());

        let staged = |path: &str, code| (path.to_owned(), code, ".");
        assert_eq!(
            codes(&git.status().unwrap()),
            [
                staged("binary.bin", "M"),
                staged("deleted.txt", "D"),
                staged("mode.sh", "M"),
                staged("modified.txt", "M"),
                staged("untracked.txt", "A"),
            ]
        );
        assert_eq!(repo.worktree(), worktree);
    }

    #[test]
    fn unstaging_each_kind_of_change_restores_the_head_entry() {
        let repo = TempRepo::new();
        every_kind(&repo);
        let head = repo.index();
        repo.git(["add", "-A"]);
        let git = repo.repo();
        let worktree = repo.worktree();

        let status = git.status().unwrap();
        status
            .files
            .iter()
            .for_each(|file| git.unstage_file(file).unwrap());

        assert_eq!(repo.index(), head);
        assert_eq!(repo.worktree(), worktree);
    }

    #[test]
    fn unstaging_a_rename_restores_both_paths() {
        let repo = TempRepo::new();
        repo.write("old.txt", "contents\n");
        repo.commit_all();
        let head = repo.index();
        repo.git(["mv", "old.txt", "new.txt"]);
        let git = repo.repo();
        let status = git.status().unwrap();
        let rename = file(&status, "new.txt");
        assert_eq!(
            rename.staged.as_ref().map(|entry| &entry.change),
            Some(&Change::Renamed {
                from: PathBuf::from("old.txt")
            })
        );

        git.unstage_file(rename).unwrap();

        assert_eq!(repo.index(), head);
    }

    #[test]
    fn unstaging_a_rename_into_its_own_parent_restores_both_paths() {
        let repo = TempRepo::new();
        repo.write("d/f", "contents\n");
        repo.commit_all();
        let head = repo.index();
        repo.git(["mv", "d/f", "moving"]);
        std::fs::remove_dir(repo.path().join("d")).unwrap();
        repo.git(["mv", "moving", "d"]);
        let git = repo.repo();
        let status = git.status().unwrap();
        let rename = file(&status, "d");
        assert_eq!(
            rename.staged.as_ref().map(|entry| &entry.change),
            Some(&Change::Renamed {
                from: PathBuf::from("d/f")
            })
        );

        git.unstage_file(rename).unwrap();

        assert_eq!(repo.index(), head);
    }

    #[test]
    fn unstaging_a_rename_into_its_grandparent_leaves_a_sibling_deletion_staged() {
        let repo = TempRepo::new();
        repo.write("d/e/g", "moved\n");
        repo.write("d/f", "deleted\n");
        repo.commit_all();
        repo.git(["rm", "-q", "d/f"]);
        repo.git(["mv", "d/e/g", "moving"]);
        std::fs::remove_dir_all(repo.path().join("d")).unwrap();
        repo.git(["mv", "moving", "d"]);
        let git = repo.repo();
        let status = git.status().unwrap();

        git.unstage_file(file(&status, "d")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("d/e/g".to_owned(), ".", "D"),
                ("d/f".to_owned(), "D", "."),
                ("d".to_owned(), ".", "?")
            ]
        );
    }

    #[test]
    fn a_symlink_stages_and_unstages() {
        let repo = TempRepo::new();
        repo.write("target.txt", "x\n");
        repo.commit_all();
        std::os::unix::fs::symlink("target.txt", repo.path().join("link")).unwrap();
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_file(file(&status, "link")).unwrap();
        let staged = codes(&git.status().unwrap());
        let status = git.status().unwrap();
        git.unstage_file(file(&status, "link")).unwrap();

        assert_eq!(staged, [("link".to_owned(), "A", ".")]);
        assert_eq!(
            codes(&git.status().unwrap()),
            [("link".to_owned(), ".", "?")]
        );
    }

    /// Makes `dir` a repository of its own with `f.txt` committed.
    fn nested_repo(repo: &TempRepo, dir: &str) {
        repo.write(format!("{dir}/f.txt"), "x\n");
        git_in(repo, dir, &["init", "-q"]);
        git_in(repo, dir, &["add", "f.txt"]);
        git_in(repo, dir, &COMMIT);
    }

    fn git_in(repo: &TempRepo, dir: &str, args: &[&str]) {
        let path = repo.path().join(dir);
        repo.git(
            [OsStr::new("-C"), path.as_os_str()]
                .into_iter()
                .chain(args.iter().map(OsStr::new)),
        );
    }

    const COMMIT: [&str; 9] = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "s",
    ];

    #[test]
    fn a_submodule_moved_to_a_new_commit_stages_and_unstages() {
        let repo = TempRepo::new();
        nested_repo(&repo, "sub");
        repo.commit_all();
        git_in(&repo, "sub", &COMMIT);
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_file(file(&status, "sub")).unwrap();
        let staged = codes(&git.status().unwrap());
        let status = git.status().unwrap();
        git.unstage_file(file(&status, "sub")).unwrap();

        assert_eq!(staged, [("sub".to_owned(), "M", ".")]);
        assert_eq!(
            codes(&git.status().unwrap()),
            [("sub".to_owned(), ".", "M")]
        );
    }

    #[test]
    fn unstaging_a_new_submodule_leaves_a_rename_out_of_a_directory_of_its_name_staged() {
        let repo = TempRepo::new();
        repo.write("src/p/q", "moved\n");
        repo.commit_all();
        std::fs::create_dir(repo.path().join("elsewhere")).unwrap();
        repo.git(["mv", "src/p/q", "elsewhere/q"]);
        std::fs::remove_dir(repo.path().join("src/p")).unwrap();
        nested_repo(&repo, "src/p");
        repo.git(["add", "src/p"]);
        let git = repo.repo();
        let status = git.status().unwrap();

        git.unstage_file(file(&status, "src/p")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("elsewhere/q".to_owned(), "R", "."),
                ("src/p/".to_owned(), ".", "?")
            ]
        );
    }

    #[test]
    fn an_untracked_nested_repository_is_refused_and_the_index_left_alone() {
        let repo = TempRepo::new();
        repo.write("a.txt", "a\n");
        repo.commit_all();
        nested_repo(&repo, "sub");
        let index = repo.index();
        let git = repo.repo();
        let status = git.status().unwrap();

        let refused = git
            .stage_file(file(&status, "sub/"))
            .map_err(|report| report.format_current_context().to_string())
            .unwrap_err();

        assert_eq!(
            refused,
            "sub/ is a git repository of its own; add it with git submodule add"
        );
        assert_eq!(repo.index(), index);
    }

    #[test]
    fn a_nested_repository_where_a_staged_deletion_was_is_refused() {
        let repo = TempRepo::new();
        repo.write("sub", "file\n");
        repo.commit_all();
        repo.git(["rm", "-q", "sub"]);
        nested_repo(&repo, "sub");
        let index = repo.index();
        let git = repo.repo();
        let status = git.status().unwrap();

        let refused = git
            .stage_file(file(&status, "sub"))
            .map_err(|report| report.format_current_context().to_string())
            .unwrap_err();

        assert_eq!(
            refused,
            "sub/ is a git repository of its own; add it with git submodule add"
        );
        assert_eq!(repo.index(), index);
    }

    #[test]
    fn unstaging_on_an_unborn_head_keeps_the_edited_file() {
        let repo = TempRepo::new();
        repo.write("f.txt", "staged\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "edited again\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.unstage_file(file(&status, "f.txt")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [("f.txt".to_owned(), ".", "?")]
        );
        assert_eq!(
            std::fs::read(repo.path().join("f.txt")).unwrap(),
            b"edited again\n"
        );
    }

    fn file<'a>(status: &'a Status, path: &str) -> &'a File {
        status
            .files
            .iter()
            .find(|file| file.path == Path::new(path))
            .unwrap_or_else(|| panic!("{path} not in {:?}", status.files))
    }

    /// Each path with its staged and unstaged codes, as `git status --short` shows them.
    fn codes(status: &Status) -> Vec<(String, &'static str, &'static str)> {
        let code = |entry: &Option<Entry>| entry.as_ref().map_or(".", |entry| entry.change.code());
        status
            .files
            .iter()
            .map(|file| {
                let path = file.path.to_str().unwrap().to_owned();
                (path, code(&file.staged), code(&file.unstaged))
            })
            .collect()
    }

    #[test]
    fn staging_a_deleted_file_leaves_an_untracked_file_under_its_name_alone() {
        let repo = TempRepo::new();
        repo.write("d/p", "file\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("d/p")).unwrap();
        repo.write("d/p/q", "now a directory\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_file(file(&status, "d/p")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [("d/p".to_owned(), "D", "."), ("d/p/q".to_owned(), ".", "?")]
        );
    }

    #[test]
    fn staging_an_edited_staged_rename_stages_the_edit() {
        let repo = TempRepo::new();
        repo.write("old.txt", "contents\n");
        repo.commit_all();
        repo.git(["mv", "old.txt", "new.txt"]);
        repo.write("new.txt", "contents\nedited\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_file(file(&status, "new.txt")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [("new.txt".to_owned(), "R", ".")]
        );
    }

    #[test]
    fn unstaging_a_file_leaves_a_rename_out_of_a_directory_of_its_name_staged() {
        let repo = TempRepo::new();
        repo.write("src/p/q", "moved\n");
        repo.commit_all();
        std::fs::create_dir(repo.path().join("elsewhere")).unwrap();
        repo.git(["mv", "src/p/q", "elsewhere/q"]);
        std::fs::remove_dir(repo.path().join("src/p")).unwrap();
        repo.write("src/p", "now a file\n");
        repo.git(["add", "src/p"]);
        let git = repo.repo();
        let status = git.status().unwrap();

        git.unstage_file(file(&status, "src/p")).unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("elsewhere/q".to_owned(), "R", "."),
                ("src/p".to_owned(), ".", "?")
            ]
        );
    }

    #[test]
    fn a_file_named_like_a_glob_or_magic_pathspec_stages_and_unstages_alone() {
        let repo = TempRepo::new();
        repo.write("*.rs", "literal\n");
        repo.write(":(top)x", "magic\n");
        repo.write("main.rs", "fn main() {}\n");
        repo.write("x", "other\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_file(file(&status, "*.rs")).unwrap();
        git.stage_file(file(&status, ":(top)x")).unwrap();
        let staged = codes(&git.status().unwrap());
        let status = git.status().unwrap();
        git.unstage_file(file(&status, ":(top)x")).unwrap();

        let untracked = |path: &str| (path.to_owned(), ".", "?");
        assert_eq!(
            staged,
            [
                ("*.rs".to_owned(), "A", "."),
                (":(top)x".to_owned(), "A", "."),
                untracked("main.rs"),
                untracked("x")
            ]
        );
        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("*.rs".to_owned(), "A", "."),
                untracked(":(top)x"),
                untracked("main.rs"),
                untracked("x")
            ]
        );
    }

    #[test]
    fn a_conflicted_file_is_refused_and_the_index_left_alone() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        let index = repo.index();
        let git = repo.repo();
        let status = git.status().unwrap();
        let conflict = file(&status, "f.txt");

        let refused = [git.stage_file(conflict), git.unstage_file(conflict)].map(|result| {
            result
                .map_err(|report| report.format_current_context().to_string())
                .unwrap_err()
        });

        let expected = "f.txt has a merge conflict; resolve it with your merge tool";
        assert_eq!(refused, [expected, expected]);
        assert_eq!(repo.index(), index);
    }

    #[test]
    fn staging_a_deleted_file_with_an_untracked_file_under_its_name_stages_both() {
        let repo = TempRepo::new();
        repo.write("d/p", "file\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("d/p")).unwrap();
        repo.write("d/p/q", "now a directory\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_files(&[file(&status, "d/p"), file(&status, "d/p/q")])
            .unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [("d/p".to_owned(), "D", "."), ("d/p/q".to_owned(), "A", ".")]
        );
    }

    #[test]
    fn staging_files_with_a_staged_deletion_among_them_stages_the_rest() {
        let repo = TempRepo::new();
        repo.write("d/edited", "1\n");
        repo.write("d/gone", "1\n");
        repo.commit_all();
        repo.git(["rm", "-q", "d/gone"]);
        repo.write("d/edited", "2\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_files(&[file(&status, "d/edited"), file(&status, "d/gone")])
            .unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("d/edited".to_owned(), "M", "."),
                ("d/gone".to_owned(), "D", ".")
            ]
        );
    }

    #[test]
    fn staging_a_symlink_with_the_files_of_the_directory_it_replaced_stages_all() {
        let repo = TempRepo::new();
        repo.write("d/link/a", "x\n");
        repo.write("target", "t\n");
        repo.commit_all();
        std::fs::remove_dir_all(repo.path().join("d/link")).unwrap();
        std::os::unix::fs::symlink("../target", repo.path().join("d/link")).unwrap();
        let git = repo.repo();
        let status = git.status().unwrap();

        git.stage_files(&[file(&status, "d/link"), file(&status, "d/link/a")])
            .unwrap();

        assert_eq!(
            codes(&git.status().unwrap()),
            [
                ("d/link".to_owned(), "A", "."),
                ("d/link/a".to_owned(), "D", ".")
            ]
        );
    }

    #[test]
    fn files_with_a_conflict_among_them_are_refused_by_its_name_and_the_index_left_alone() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        repo.write("a.txt", "new\n");
        let index = repo.index();
        let git = repo.repo();
        let status = git.status().unwrap();
        let files = [file(&status, "a.txt"), file(&status, "f.txt")];

        let refused = [git.stage_files(&files), git.unstage_files(&files)].map(|result| {
            result
                .map_err(|report| report.format_current_context().to_string())
                .unwrap_err()
        });

        let expected = "f.txt has a merge conflict; resolve it with your merge tool";
        assert_eq!(refused, [expected, expected]);
        assert_eq!(repo.index(), index);
    }

    #[test]
    fn unstaging_files_together_restores_each_head_entry() {
        let repo = TempRepo::new();
        repo.write("d/m", "one\n");
        repo.write("d/p", "file\n");
        repo.write("d/r", "moved\n");
        repo.commit_all();
        let head = repo.index();
        repo.write("d/m", "two\n");
        std::fs::rename(repo.path().join("d/r"), repo.path().join("d/s")).unwrap();
        std::fs::remove_file(repo.path().join("d/p")).unwrap();
        repo.write("d/p/q", "now a directory\n");
        repo.git(["add", "-A", "d"]);
        let git = repo.repo();
        let status = git.status().unwrap();
        let files = status.files.iter().collect::<Vec<_>>();

        git.unstage_files(&files).unwrap();

        assert_eq!(
            codes(&status),
            [
                ("d/m".to_owned(), "M", "."),
                ("d/p".to_owned(), "D", "."),
                ("d/p/q".to_owned(), "A", "."),
                ("d/s".to_owned(), "R", ".")
            ]
        );
        assert_eq!(repo.index(), head);
    }

    #[test]
    fn staging_and_unstaging_more_paths_than_fit_in_arguments() {
        let repo = TempRepo::new();
        repo.write("README", "x\n");
        repo.commit_all();
        // About 1.2 MB of paths, above macOS's 1 MB ARG_MAX.
        let name = "x".repeat(240);
        (0..5000).for_each(|n| repo.write(format!("d/{n}{name}"), "x\n"));
        let git = repo.repo();
        let status = git.status().unwrap();
        let files = status.files.iter().collect::<Vec<_>>();

        git.stage_files(&files).unwrap();
        let staged = git.status().unwrap();
        git.unstage_files(&staged.files.iter().collect::<Vec<_>>())
            .unwrap();

        let all = |status: &Status| {
            status
                .files
                .iter()
                .map(|file| (file.staged.is_some(), file.unstaged.is_some()))
                .collect::<HashSet<_>>()
        };
        assert_eq!(all(&staged), HashSet::from([(true, false)]));
        assert_eq!(staged.files.len(), 5000);
        assert_eq!(all(&git.status().unwrap()), HashSet::from([(false, true)]));
    }

    #[test]
    fn a_failed_stage_reports_git_stderr() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        std::fs::write(repo.path().join(".git/index.lock"), "").unwrap();
        let git = repo.repo();
        let status = git.status().unwrap();

        let report = git.stage_file(file(&status, "f.txt")).unwrap_err();

        let message = report.format_current_context().to_string();
        assert!(
            message.starts_with("git add failed (exit status: 128): fatal: Unable to create")
                && message.contains("index.lock"),
            "{message}"
        );
    }
}
