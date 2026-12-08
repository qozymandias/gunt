//! Pushing the current branch.

use std::ffi::OsString;

use rootcause::prelude::*;

use super::{CommandExt, Repo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Force {
    No,
    /// `--force-with-lease`: overwrites the remote branch only where it is still at its remote-tracking ref.
    WithLease,
}

/// What `git push` did with the branch.
#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    /// The remote branch is at a commit the branch has left behind (a rebase or an amend), so only a forced push
    /// lands; everything git printed.
    Rejected(String),
    /// git, a hook or the remote refused; everything they printed, in the order they printed it.
    Refused(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upstream {
    Keep,
    Set,
}

impl Repo {
    /// Pushes `branch` to the same-named branch on its push remote, the first of `branch.<b>.pushRemote`,
    /// `remote.pushDefault` and `branch.<b>.remote`, as git orders them. A branch with no upstream becomes tracked
    /// there, or, with no remote configured, on the only remote, else on `origin`. Only that branch moves, whatever
    /// `push.default` says. Neither git nor ssh asks on the terminal, so credentials must come from a credential
    /// helper or ssh-agent. Fails when there is no remote to push to, or git cannot be run.
    pub fn push(&self, branch: &str, force: Force) -> rootcause::Result<PushOutcome> {
        let span = tracing::info_span!(
            "git",
            subcommand = %"push",
            bytes = tracing::field::Empty,
            outcome = tracing::field::Empty
        )
        .entered();
        let (remote, upstream) = self.destination(branch)?;
        let mut command = self.git();
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["push", "--porcelain"]);
        if let Some(ssh) = self.batch_ssh()? {
            command.env("GIT_SSH_COMMAND", ssh);
        }
        if force == Force::WithLease {
            command.arg("--force-with-lease");
        }
        if upstream == Upstream::Set {
            command.arg("--set-upstream");
        }
        command
            .arg(remote)
            .arg(format!("refs/heads/{branch}:refs/heads/{branch}"));
        let (status, output) = command.run_merged()?;
        span.record("bytes", output.len());
        let output = String::from_utf8_lossy(&output).into_owned();
        let outcome = match (status.success(), force) {
            (true, _) => PushOutcome::Pushed,
            (false, Force::No) if Self::needs_force(&output) => PushOutcome::Rejected(output),
            (false, _) => PushOutcome::Refused(output),
        };
        span.record(
            "outcome",
            tracing::field::display(match outcome {
                PushOutcome::Pushed => "pushed",
                PushOutcome::Rejected(_) => "rejected",
                PushOutcome::Refused(_) => "refused",
            }),
        );
        Ok(outcome)
    }

    /// The branch `HEAD` is on. Fails on a detached `HEAD`, which has no branch to push.
    pub fn branch_to_push(&self) -> rootcause::Result<String> {
        let output = self
            .git()
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .run(&[0, 1])?;
        // Not `--short`, which keeps `heads/` on a branch whose name a tag shares.
        match String::from_utf8_lossy(&output)
            .strip_suffix('\n')
            .and_then(|head| head.strip_prefix("refs/heads/"))
        {
            Some(branch) => Ok(branch.to_owned()),
            None => bail!("HEAD is detached; check out a branch to push it"),
        }
    }

    fn destination(&self, branch: &str) -> rootcause::Result<(String, Upstream)> {
        // The configured upstream, not `@{upstream}`, which fails for one whose remote-tracking ref is not fetched.
        let upstream = match self.config(&format!("branch.{branch}.merge"))? {
            Some(_) => Upstream::Keep,
            None => Upstream::Set,
        };
        let configured = [
            format!("branch.{branch}.pushRemote"),
            "remote.pushDefault".to_owned(),
            format!("branch.{branch}.remote"),
        ]
        .iter()
        .find_map(|key| self.config(key).transpose())
        .transpose()?;
        if let Some(remote) = configured {
            return Ok((remote, upstream));
        }
        let remotes = self.git().arg("remote").run(&[0])?;
        let remotes = String::from_utf8_lossy(&remotes);
        let remotes = remotes.lines().collect::<Vec<_>>();
        match remotes.as_slice() {
            [only] => Ok(((*only).to_owned(), upstream)),
            _ if remotes.contains(&"origin") => Ok(("origin".to_owned(), upstream)),
            [] => bail!("no remote to push to; add one with git remote add"),
            _ => bail!(
                "no remote to push to: several remotes and none is origin; set remote.pushDefault"
            ),
        }
    }

    fn config(&self, key: &str) -> rootcause::Result<Option<String>> {
        let value = self.git().args(["config", "--get", key]).run(&[0, 1])?;
        Ok(String::from_utf8_lossy(&value)
            .strip_suffix('\n')
            .map(str::to_owned))
    }

    /// The ssh command git would run, with `BatchMode` so ssh fails rather than asking for a passphrase or a host
    /// key on gunt's terminal; `None` when git would run `GIT_SSH`, a program that may not take ssh's options.
    fn batch_ssh(&self) -> rootcause::Result<Option<OsString>> {
        // git's own order: `get_ssh_command` in connect.c, then `GIT_SSH`, then `ssh`.
        let base = match (
            std::env::var_os("GIT_SSH_COMMAND"),
            self.config("core.sshCommand")?,
        ) {
            (Some(command), _) => command,
            (None, Some(command)) => OsString::from(command),
            (None, None) if std::env::var_os("GIT_SSH").is_some() => return Ok(None),
            (None, None) => OsString::from("ssh"),
        };
        let mut command = base;
        command.push(" -o BatchMode=yes");
        Ok(Some(command))
    }

    /// Whether git refused only for want of force: a `--porcelain` status line `!<tab><from>:<to><tab>[rejected]
    /// (non-fast-forward)`. A rejection for `fetch first` is not: the remote has commits never fetched, which
    /// `--force-with-lease` refuses to overwrite.
    fn needs_force(output: &str) -> bool {
        output.lines().any(|line| {
            let fields = line.split('\t').collect::<Vec<_>>();
            matches!(fields.as_slice(), ["!", _, "[rejected] (non-fast-forward)"])
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::test_support::{Remote, TempDir, TempRepo};

    fn branch(repo: &TempRepo) -> String {
        String::from_utf8(repo.git(["symbolic-ref", "--short", "HEAD"]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn upstream(repo: &TempRepo) -> String {
        String::from_utf8(repo.git(["rev-parse", "--abbrev-ref", "@{upstream}"]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn a_branch_is_pushed_to_its_upstream() {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["push", "-q", "-u", "origin", "HEAD"]);
        repo.commit_all();

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();

        assert_eq!(push, PushOutcome::Pushed);
        assert_eq!(
            remote.head_of(&repo, &branch(&repo)),
            repo.git(["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn a_branch_with_no_upstream_is_pushed_to_the_only_remote_which_becomes_its_upstream() {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "backup");
        repo.commit_all();

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();

        assert_eq!(push, PushOutcome::Pushed);
        assert_eq!(upstream(&repo), format!("backup/{}", branch(&repo)));
    }

    #[test]
    fn a_branch_with_no_upstream_and_several_remotes_is_pushed_to_origin() {
        let repo = TempRepo::new();
        let (backup, origin) = (Remote::new(&repo), Remote::new(&repo));
        backup.add_to(&repo, "backup");
        origin.add_to(&repo, "origin");
        repo.commit_all();

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();

        assert_eq!(push, PushOutcome::Pushed);
        assert_eq!(upstream(&repo), format!("origin/{}", branch(&repo)));
    }

    #[test]
    fn a_push_over_a_rewritten_commit_is_rejected_until_forced() {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["push", "-q", "-u", "origin", "HEAD"]);
        repo.git(["commit", "-q", "--amend", "--allow-empty", "-m", "amended"]);

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();
        let forced = repo.repo().push(&branch(&repo), Force::WithLease).unwrap();

        assert!(matches!(push, PushOutcome::Rejected(_)), "{push:?}");
        assert_eq!(
            (
                forced,
                remote.head_of(&repo, &branch(&repo)) == repo.git(["rev-parse", "HEAD"])
            ),
            (PushOutcome::Pushed, true)
        );
    }

    #[test]
    fn a_push_behind_commits_never_fetched_is_refused_not_offered_force() {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["push", "-q", "-u", "origin", "HEAD"]);
        let other = TempRepo::new();
        other.git(["fetch", "-q", remote.path(), &branch(&repo)]);
        other.git(["reset", "-q", "--hard", "FETCH_HEAD"]);
        other.write("theirs.txt", "theirs\n");
        other.commit_all();
        other.git([
            "push",
            "-q",
            remote.path(),
            &format!("HEAD:refs/heads/{}", branch(&repo)),
        ]);
        repo.commit_all();

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();

        let PushOutcome::Refused(output) = push else {
            panic!("not refused: {push:?}");
        };
        assert!(output.contains("(fetch first)"), "{output}");
    }

    #[test]
    fn only_the_branch_is_pushed_even_where_push_default_would_match_others() {
        let repo = TempRepo::new();
        let remote = Remote::new(&repo);
        remote.add_to(&repo, "origin");
        repo.commit_all();
        repo.git(["branch", "other"]);
        repo.git(["push", "-q", "-u", "origin", "master", "other"]);
        let other_pushed = remote.head_of(&repo, "other");
        repo.git(["checkout", "-q", "other"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "on other"]);
        repo.git(["checkout", "-q", "master"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "on master"]);
        repo.git(["config", "push.default", "matching"]);

        let push = repo.repo().push("master", Force::No).unwrap();

        assert_eq!(
            (
                push,
                remote.head_of(&repo, "master") == repo.git(["rev-parse", "HEAD"]),
                remote.head_of(&repo, "other") == other_pushed
            ),
            (PushOutcome::Pushed, true, true)
        );
    }

    #[test]
    fn a_push_remote_beats_the_default_push_remote_which_beats_the_upstreams_remote() {
        let repo = TempRepo::new();
        let (origin, backup, mirror) = (Remote::new(&repo), Remote::new(&repo), Remote::new(&repo));
        origin.add_to(&repo, "origin");
        backup.add_to(&repo, "backup");
        mirror.add_to(&repo, "mirror");
        repo.commit_all();
        repo.git(["push", "-q", "-u", "origin", "HEAD"]);
        repo.git(["config", "remote.pushDefault", "backup"]);
        repo.commit_all();

        let to_default = repo.repo().push("master", Force::No).unwrap();
        repo.git(["config", "branch.master.pushRemote", "mirror"]);
        let to_push_remote = repo.repo().push("master", Force::No).unwrap();

        let head = repo.git(["rev-parse", "HEAD"]);
        assert_eq!(
            (
                to_default,
                to_push_remote,
                backup.head_of(&repo, "master") == head,
                mirror.head_of(&repo, "master") == head,
                origin.head_of(&repo, "master") == head,
                upstream(&repo)
            ),
            (
                PushOutcome::Pushed,
                PushOutcome::Pushed,
                true,
                true,
                false,
                "origin/master".to_owned()
            )
        );
    }

    #[test]
    fn a_branch_sharing_its_name_with_a_tag_is_still_pushed_by_its_own_name() {
        let repo = TempRepo::new();
        repo.commit_all();
        repo.git(["tag", "master"]);

        let branch = repo.repo().branch_to_push().unwrap();

        assert_eq!(branch, "master");
    }

    #[test]
    fn a_detached_head_has_no_branch_to_push() {
        let repo = TempRepo::new();
        repo.commit_all();
        repo.git(["checkout", "-q", "--detach"]);

        let error = repo.repo().branch_to_push().unwrap_err();

        assert!(error.to_string().contains("detached"), "{error}");
    }

    #[test]
    fn with_no_remote_there_is_nowhere_to_push() {
        let repo = TempRepo::new();
        repo.commit_all();

        let error = repo.repo().push("master", Force::No).unwrap_err();

        assert!(error.to_string().contains("no remote"), "{error}");
    }

    #[test]
    fn ssh_is_run_in_batch_mode_so_it_never_asks_on_the_terminal() {
        let repo = TempRepo::new();
        let bin = TempDir::new();
        let ssh = bin.path().join("ssh");
        let args = bin.path().join("args");
        repo.write(
            &ssh,
            format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 255\n", args.display()),
        );
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        repo.git(["config", "core.sshCommand", ssh.to_str().unwrap()]);
        repo.git(["remote", "add", "origin", "ssh://gunt.invalid/repo.git"]);
        repo.commit_all();

        let push = repo.repo().push(&branch(&repo), Force::No).unwrap();

        assert!(matches!(push, PushOutcome::Refused(_)), "{push:?}");
        let args = std::fs::read_to_string(args).unwrap();
        assert!(args.starts_with("-o BatchMode=yes "), "{args}");
    }
}
