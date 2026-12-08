//! Committing the index.

use super::{CommandExt, Repo};

/// What `git commit` did with the index.
#[derive(Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    Made,
    /// git, or one of its hooks, refused; everything they printed, in the order they printed it.
    Refused(String),
}

impl Repo {
    /// Commits the index under `message`, running the user's hooks with no stdin. Fails only when git cannot be
    /// run.
    pub fn commit(&self, message: &str) -> rootcause::Result<CommitOutcome> {
        let span = tracing::info_span!(
            "git",
            subcommand = %"commit",
            bytes = tracing::field::Empty,
            outcome = tracing::field::Empty
        )
        .entered();
        // git says "nothing to commit" on stdout and runs hooks with their stdout on stderr: one pipe for both
        // keeps everything in the order it was printed.
        let (status, output) = self.git().args(["commit", "-m", message]).run_merged()?;
        span.record("bytes", output.len());
        span.record(
            "outcome",
            tracing::field::display(match status.success() {
                true => "made",
                false => "refused",
            }),
        );
        Ok(match status.success() {
            true => CommitOutcome::Made,
            false => CommitOutcome::Refused(String::from_utf8_lossy(&output).into_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempRepo;

    #[test]
    fn a_commit_records_the_staged_changes_under_the_message_and_leaves_the_unstaged_ones() {
        let repo = TempRepo::new();
        repo.write("staged.txt", "1\n");
        repo.write("unstaged.txt", "1\n");
        repo.commit_all();
        repo.write("staged.txt", "2\n");
        repo.write("unstaged.txt", "2\n");
        repo.git(["add", "staged.txt"]);

        let commit = repo.repo().commit("change staged.txt").unwrap();

        assert_eq!(commit, CommitOutcome::Made);
        assert_eq!(
            repo.git(["log", "-1", "--format=%s"]),
            b"change staged.txt\n"
        );
        assert_eq!(repo.git(["status", "--porcelain"]), b" M unstaged.txt\n");
    }

    #[test]
    fn with_nothing_staged_git_refuses_and_says_why() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.commit_all();
        repo.write("f.txt", "2\n");

        let commit = repo.repo().commit("nothing").unwrap();

        let CommitOutcome::Refused(output) = commit else {
            panic!("committed with nothing staged");
        };
        assert!(output.contains("no changes added to commit"), "{output}");
    }

    #[test]
    fn a_failing_hook_refuses_with_what_the_hook_printed() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n");
        repo.git(["add", "f.txt"]);
        repo.hook("pre-commit", "#!/bin/sh\necho lint failed\nexit 1\n");

        let commit = repo.repo().commit("blocked").unwrap();

        assert_eq!(commit, CommitOutcome::Refused("lint failed\n".to_owned()));
        assert!(repo.git(["rev-list", "--all"]).is_empty());
    }
}
