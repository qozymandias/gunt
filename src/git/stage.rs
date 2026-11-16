//! File-level staging and unstaging.

use std::path::Path;

use rootcause::prelude::*;

use super::{CommandExt, Repo};
use crate::git::status::{Change, Entry};

impl Repo {
    /// Stages the entry's whole file as `git add -A` would: content, mode, a deletion or a new file.
    pub fn stage(&self, entry: &Entry) -> rootcause::Result<()> {
        let mut command = self.git();
        command.args(["add", "-A", "--"]).args(entry.index_paths()?);
        command.run(&[0])?;
        Ok(())
    }

    /// Puts the entry's index entries back to HEAD's; on an unborn HEAD, removes them from the index.
    pub fn unstage(&self, entry: &Entry) -> rootcause::Result<()> {
        // Resets on an unborn HEAD since git 1.8.2 (commit 166ec2e), so needs no `update-index` fallback.
        let mut command = self.git();
        command
            .args(["reset", "-q", "--"])
            .args(entry.index_paths()?);
        command.run(&[0])?;
        Ok(())
    }
}

impl Entry {
    /// The index entries the entry covers: a rename's original path as well, since it moves with the new one.
    /// A copy's source is left alone; it has its own entry when it changed too.
    fn index_paths(&self) -> rootcause::Result<Vec<&Path>> {
        match &self.change {
            Change::Unmerged(_) => bail!(
                "{} has a merge conflict; resolve it with your merge tool",
                self.path.display()
            ),
            Change::Renamed { from } => Ok(vec![from, &self.path]),
            _ => Ok(vec![&self.path]),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        git::status::{Change, Status},
        test_support::TempRepo,
    };

    fn only(entries: &[Entry]) -> &Entry {
        let [entry] = entries else {
            panic!("expected one entry: {entries:?}")
        };
        entry
    }

    fn paths(entries: &[Entry]) -> Vec<&Path> {
        entries.iter().map(|entry| entry.path.as_path()).collect()
    }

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
    fn staging_moves_each_kind_of_change_to_the_staged_list() {
        let repo = TempRepo::new();
        every_kind(&repo);
        let git = repo.repo();
        let worktree = repo.worktree();

        let status = git.status().unwrap();
        status
            .unstaged
            .iter()
            .for_each(|entry| git.stage(entry).unwrap());

        let status = git.status().unwrap();
        let staged = status
            .staged
            .iter()
            .map(|entry| (entry.path.to_str().unwrap(), entry.change.code()))
            .collect::<Vec<_>>();
        assert_eq!(
            (staged, status.unstaged),
            (
                vec![
                    ("binary.bin", "M"),
                    ("deleted.txt", "D"),
                    ("mode.sh", "M"),
                    ("modified.txt", "M"),
                    ("untracked.txt", "A"),
                ],
                vec![]
            )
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
            .staged
            .iter()
            .for_each(|entry| git.unstage(entry).unwrap());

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
        let rename = only(&status.staged);
        assert_eq!(
            rename.change,
            Change::Renamed {
                from: PathBuf::from("old.txt")
            }
        );

        git.unstage(rename).unwrap();

        assert_eq!(repo.index(), head);
    }

    #[test]
    fn unstaging_on_an_unborn_head_keeps_the_edited_file() {
        let repo = TempRepo::new();
        repo.write("f.txt", "staged\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "edited again\n");
        let git = repo.repo();
        let status = git.status().unwrap();

        git.unstage(only(&status.staged)).unwrap();

        let status = git.status().unwrap();
        assert_eq!(
            (status.staged, only(&status.unstaged).change.clone()),
            (vec![], Change::Untracked)
        );
        assert_eq!(
            std::fs::read(repo.path().join("f.txt")).unwrap(),
            b"edited again\n"
        );
    }

    #[test]
    fn a_file_named_like_a_glob_stages_alone() {
        let repo = TempRepo::new();
        repo.write("*.rs", "literal\n");
        repo.write("main.rs", "fn main() {}\n");
        let git = repo.repo();
        let status = git.status().unwrap();
        let star = status
            .unstaged
            .iter()
            .find(|entry| entry.path == Path::new("*.rs"))
            .unwrap();

        git.stage(star).unwrap();

        let status = git.status().unwrap();
        assert_eq!(
            (paths(&status.staged), paths(&status.unstaged)),
            (vec![Path::new("*.rs")], vec![Path::new("main.rs")])
        );
    }

    #[test]
    fn a_conflict_is_refused_and_the_index_left_alone() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        let index = repo.index();
        let git = repo.repo();
        let status = git.status().unwrap();
        let conflict = only(&status.unstaged);

        let refused = [git.stage(conflict), git.unstage(conflict)].map(|result| {
            result
                .map_err(|report| report.format_current_context().to_string())
                .unwrap_err()
        });

        let expected = "f.txt has a merge conflict; resolve it with your merge tool";
        assert_eq!(refused, [expected, expected]);
        assert_eq!(repo.index(), index);
        assert_ne!(git.status().unwrap(), Status::default());
    }

    #[test]
    fn a_failed_stage_reports_git_stderr() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        std::fs::write(repo.path().join(".git/index.lock"), "").unwrap();
        let git = repo.repo();
        let status = git.status().unwrap();

        let report = git.stage(only(&status.unstaged)).unwrap_err();

        let message = report.format_current_context().to_string();
        assert!(
            message.starts_with("git add failed (exit status: 128): fatal: Unable to create")
                && message.contains("index.lock"),
            "{message}"
        );
    }
}
