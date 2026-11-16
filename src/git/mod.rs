//! The git CLI wrapper. Every operation shells out to `git` so the user's config, hooks, filters and attributes
//! apply.

use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
};

use rootcause::prelude::*;

pub mod diff;
pub mod stage;
pub mod status;

/// A work tree, identified by its top-level directory.
#[derive(Debug)]
pub struct Repo {
    root: PathBuf,
}

impl Repo {
    /// The repository containing `path`; fails with `not a git repository: <path>` outside one, or when the
    /// installed git is older than gzy supports.
    pub fn discover(path: &Path) -> rootcause::Result<Self> {
        GitVersion::installed()?.check()?;
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .context("spawning git")?;
        if !output.status.success() {
            return Err(report!("not a git repository: {}", path.display())
                .attach(
                    String::from_utf8_lossy(&output.stderr)
                        .trim_end()
                        .to_owned(),
                )
                .into_dynamic());
        }
        let root = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        Ok(Self {
            root: PathBuf::from(OsStr::from_bytes(root)),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A git command run in the root, with every pathspec taken literally so a selected path never expands as
    /// a glob or magic pathspec. Inherited variables that would override the flags gzy relies on are removed.
    fn git(&self) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--literal-pathspecs")
            .arg("-C")
            .arg(&self.root)
            // Any of these makes git refuse --literal-pathspecs.
            .env_remove("GIT_GLOB_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS")
            .env_remove("GIT_ICASE_PATHSPECS")
            // Overrides -U3, which hunk targets depend on.
            .env_remove("GIT_DIFF_OPTS")
            // Stops reads such as status refreshing the index in the background and holding index.lock while
            // the user runs their own git command. Gits before 2.15 ignore it.
            .env("GIT_OPTIONAL_LOCKS", "0");
        command
    }
}

/// The installed git's major and minor version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GitVersion(u32, u32);

impl GitVersion {
    /// GIT_OPTIONAL_LOCKS, which keeps status from taking index.lock, arrived in 2.15.
    const MINIMUM: Self = Self(2, 15);

    fn installed() -> rootcause::Result<Self> {
        Self::parse(&Command::new("git").arg("version").run(&[0])?)
    }

    /// Reads `git version X.Y[.Z...][ suffix]`.
    fn parse(output: &[u8]) -> rootcause::Result<Self> {
        let text = std::str::from_utf8(output)?.trim_end();
        let Some(number) = text.strip_prefix("git version ") else {
            bail!("unrecognised `git version` output: {text}");
        };
        let mut parts = number.split([' ', '.']);
        let mut next = || parts.next().unwrap_or_default().parse::<u32>();
        Ok(Self(next()?, next()?))
    }

    fn check(self) -> rootcause::Result<()> {
        if self < Self::MINIMUM {
            bail!(
                "gzy needs git {}.{} or newer, found {}.{}",
                Self::MINIMUM.0,
                Self::MINIMUM.1,
                self.0,
                self.1
            );
        }
        Ok(())
    }
}

trait CommandExt {
    /// Runs to completion and returns stdout when the exit code is one of `accept`.
    fn run(&mut self, accept: &[i32]) -> rootcause::Result<Vec<u8>>;
}

impl CommandExt for Command {
    fn run(&mut self, accept: &[i32]) -> rootcause::Result<Vec<u8>> {
        let args = self
            .get_args()
            .map(OsStr::to_string_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        let output = self.output().context("spawning git").attach(args.clone())?;
        if !output
            .status
            .code()
            .is_some_and(|code| accept.contains(&code))
        {
            // The message names only the subcommand, as it is shown in the status line; the full command
            // line, which carries the repository path, goes in an attachment.
            let mut takes_value = false;
            let subcommand = self.get_args().find(|arg| {
                let is_subcommand = !takes_value && !arg.as_bytes().starts_with(b"-");
                takes_value = !takes_value && (*arg == "-C" || *arg == "-c");
                is_subcommand
            });
            let subcommand = subcommand.unwrap_or_default().to_string_lossy();
            return Err(report!(
                "git {subcommand} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim_end()
            )
            .attach(args)
            .into_dynamic());
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, TempRepo};

    #[test]
    fn discover_outside_a_repo_names_the_path() {
        let dir = TempDir::new();

        let report = Repo::discover(dir.path()).unwrap_err();

        let expected = format!("not a git repository: {}", dir.path().display());
        assert_eq!(report.format_current_context().to_string(), expected);
    }

    #[test]
    fn discover_from_a_subdirectory_finds_the_root() {
        let repo = TempRepo::new();
        repo.write("dir with space/f.txt", "x\n");

        let found = Repo::discover(&repo.path().join("dir with space")).unwrap();

        assert_eq!(found.root(), repo.path());
    }

    #[test]
    fn git_versions_from_2_15_are_supported() {
        let supported = [
            &b"git version 2.15.0\n"[..],
            b"git version 2.56.0\n",
            b"git version 2.39.5 (Apple Git-154)\n",
            b"git version 2.45.1.windows.1\n",
            b"git version 3.0.0\n",
        ];

        let checked = supported.map(|output| GitVersion::parse(output).and_then(GitVersion::check));

        assert!(checked.iter().all(Result::is_ok), "{checked:?}");
    }

    #[test]
    fn git_before_2_15_is_refused_by_name() {
        let report = GitVersion::parse(b"git version 2.14.6\n")
            .and_then(GitVersion::check)
            .unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "gzy needs git 2.15 or newer, found 2.14"
        );
    }

    #[test]
    fn unrecognised_version_output_is_an_error() {
        assert!(GitVersion::parse(b"hub version 2.14.2\n").is_err());
    }
}
