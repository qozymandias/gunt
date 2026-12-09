//! The git CLI wrapper. Every operation shells out to `git` so the user's config, hooks, filters and attributes
//! apply.

use std::{
    ffi::{OsStr, OsString},
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output, Stdio},
};

use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use crate::version::Version;

pub mod commit;
pub mod diff;
pub mod log;
pub mod patch;
pub mod push;
pub mod stage;
pub mod status;

/// A work tree, identified by its top-level directory.
#[derive(Debug, Clone)]
pub struct Repo {
    root: PathBuf,
    /// The user's own `GIT_OPTIONAL_LOCKS` as gunt started, which `IndexWrite::Save` restores.
    optional_locks: Option<OsString>,
}

impl Repo {
    /// The repository containing `path`; fails with `not a git repository: <path>` outside one, or when the
    /// installed git is older than gunt supports. The version check runs alongside the lookup, and its failure
    /// is the one reported.
    #[tracing::instrument(skip_all)]
    pub fn discover(path: &Path) -> rootcause::Result<Self> {
        let trace = dispatcher::get_default(Dispatch::clone);
        let (version, toplevel) = std::thread::scope(|scope| {
            let version = scope.spawn(|| {
                dispatcher::with_default(&trace, || Command::new("git").arg("version").run(&[0]))
            });
            let toplevel = Command::new("git")
                .arg("-C")
                .arg(path)
                .args(["rev-parse", "--show-toplevel"])
                .run(&[0]);
            (version.join(), toplevel)
        });
        Version::check_git(&version.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?)?;
        let toplevel = toplevel.map_err(|report| {
            report!("not a git repository: {}", path.display())
                .attach(report.format_current_context().to_string())
                .into_dynamic()
        })?;
        let root = toplevel.strip_suffix(b"\n").unwrap_or(&toplevel);
        Ok(Self {
            root: PathBuf::from(OsStr::from_bytes(root)),
            optional_locks: std::env::var_os("GIT_OPTIONAL_LOCKS"),
        })
    }

    /// Replaces the inherited `GIT_OPTIONAL_LOCKS`, so a test does not depend on the shell it runs in.
    #[cfg(test)]
    pub(crate) fn with_optional_locks(self, value: Option<&str>) -> Self {
        Self {
            optional_locks: value.map(OsString::from),
            ..self
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The blobs `specs` name, such as `HEAD:path` or `:0:path`, in order, read with one `git cat-file`; `None` for
    /// one that names nothing, or something other than a blob, such as a submodule's commit.
    #[tracing::instrument(skip_all)]
    pub fn blobs(&self, specs: &[&OsStr]) -> rootcause::Result<Vec<Option<Vec<u8>>>> {
        // `--batch` reads one name per line, so a path with a newline in it cannot be asked for.
        let askable = |spec: &OsStr| !spec.as_bytes().contains(&b'\n');
        let input = specs
            .iter()
            .filter(|spec| askable(spec))
            .flat_map(|spec| spec.as_bytes().iter().chain(b"\n"))
            .copied()
            .collect::<Vec<_>>();
        let output = match input.is_empty() {
            true => Vec::new(),
            false => self
                .git()
                .args(["cat-file", "--batch", "--buffer"])
                .feed(&input, &[0])?,
        };
        let mut answers = Answers(&output);
        specs
            .iter()
            .map(|spec| match askable(spec) {
                true => answers.next_blob(),
                false => Ok(None),
            })
            .collect()
    }

    /// A git command run in the root, with every pathspec taken literally so a selected path never expands as
    /// a glob or magic pathspec. Inherited variables that would override the flags gunt relies on are removed.
    fn git(&self) -> Command {
        self.git_with(Pathspecs::Literal)
    }

    /// `git()`, but under `IndexWrite::Save` a read may take `index.lock` to save what it refreshed, as git's
    /// default (or the user's own `GIT_OPTIONAL_LOCKS`) allows.
    fn git_writing(&self, index: IndexWrite) -> Command {
        let mut command = self.git();
        if index == IndexWrite::Save {
            match &self.optional_locks {
                Some(value) => command.env("GIT_OPTIONAL_LOCKS", value),
                None => command.env_remove("GIT_OPTIONAL_LOCKS"),
            };
        }
        command
    }

    fn git_with(&self, pathspecs: Pathspecs) -> Command {
        let mut command = Command::new("git");
        if pathspecs == Pathspecs::Literal {
            command.arg("--literal-pathspecs");
        }
        command
            .arg("-C")
            .arg(&self.root)
            // Any of these makes git refuse --literal-pathspecs, and the last two change what magic matches.
            .env_remove("GIT_GLOB_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS")
            .env_remove("GIT_ICASE_PATHSPECS")
            // Turns every pathspec's magic off, as --literal-pathspecs does.
            .env_remove("GIT_LITERAL_PATHSPECS")
            // Overrides -U3, which hunk targets depend on.
            .env_remove("GIT_DIFF_OPTS")
            // Stops reads such as status refreshing the index in the background and holding index.lock while
            // the user runs their own git command. Gits before 2.15 ignore it.
            .env("GIT_OPTIONAL_LOCKS", "0");
        command
    }
}

/// What `git cat-file --batch` printed, not yet read: an answer per name asked for, in order.
struct Answers<'a>(&'a [u8]);

impl Answers<'_> {
    /// The next answer's blob; `None` for a missing object or one that is not a blob.
    fn next_blob(&mut self) -> rootcause::Result<Option<Vec<u8>>> {
        let Some(end) = self.0.iter().position(|byte| *byte == b'\n') else {
            bail!("git cat-file answered fewer names than it was asked");
        };
        let header = &self.0[..end];
        // `<id> <type> <size>`, or `<spec> missing`, where the spec may hold spaces.
        let fields = header.split(|byte| *byte == b' ').collect::<Vec<_>>();
        let size = fields
            .get(2)
            .filter(|_| fields.len() == 3)
            .and_then(|size| std::str::from_utf8(size).ok()?.parse::<usize>().ok());
        match (fields.get(1), size) {
            (Some(kind), Some(size)) => {
                // The contents are followed by a newline of their own.
                let Some(object) = self.0.get(end + 1..end + 1 + size) else {
                    bail!("git cat-file gave an object shorter than its {size} bytes");
                };
                let blob = (*kind == b"blob").then(|| object.to_vec());
                self.0 = self.0.get(end + 2 + size..).unwrap_or_default();
                Ok(blob)
            }
            _ if header.ends_with(b" missing") => {
                self.0 = &self.0[end + 1..];
                Ok(None)
            }
            _ => bail!("git cat-file answered {}", String::from_utf8_lossy(header)),
        }
    }
}

/// Bytes of pathspecs given to one git command: well under macOS's 1 MiB ARG_MAX, which the environment shares.
const PATHSPEC_BYTES: usize = 256 * 1024;

/// `pathspecs` split into runs that each fit in one command line, in order.
fn batches<'a>(pathspecs: impl IntoIterator<Item = &'a OsStr>) -> Vec<Vec<&'a OsStr>> {
    pathspecs
        .into_iter()
        .fold(
            Vec::<(usize, Vec<&OsStr>)>::new(),
            |mut batches, pathspec| {
                match batches.last_mut() {
                    Some((bytes, batch)) if *bytes + pathspec.len() < PATHSPEC_BYTES => {
                        *bytes += pathspec.len() + 1;
                        batch.push(pathspec);
                    }
                    _ => batches.push((pathspec.len() + 1, vec![pathspec])),
                }
                batches
            },
        )
        .into_iter()
        .map(|(_, batch)| batch)
        .collect()
}

/// How a git command reads its pathspecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pathspecs {
    /// Every pathspec is a literal path.
    Literal,
    /// Pathspec magic applies, so every path must carry its own `:(literal)`.
    Magic,
}

/// Whether a read may write the index to save what it learnt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexWrite {
    /// Never takes `index.lock`, so a git command the user runs at the same moment cannot fail on it.
    Skip,
    /// Saves refreshed stat data, so later reads stop rehashing files that were touched but not changed. A git
    /// command the user runs during the write fails on `index.lock`.
    Save,
}

/// GIT_OPTIONAL_LOCKS, which keeps status from taking index.lock, arrived in 2.15; `git add --pathspec-from-file`,
/// which stages a directory of any size in one command, in 2.25.
const GIT_MINIMUM: Version = Version(2, 25);

impl Version {
    /// Fails when the installed git is older than gunt supports.
    fn check_git(output: &[u8]) -> rootcause::Result<()> {
        Self::parse(output, "git version ")?.require("git", GIT_MINIMUM)
    }
}

trait CommandExt {
    /// Runs to completion and returns stdout when the exit code is one of `accept`.
    fn run(&mut self, accept: &[i32]) -> rootcause::Result<Vec<u8>>;

    /// `run`, with `input` on stdin.
    fn feed(&mut self, input: &[u8], accept: &[i32]) -> rootcause::Result<Vec<u8>>;

    /// `run`, taking the finished process's output from `output`.
    fn run_with(
        &mut self,
        accept: &[i32],
        output: impl FnOnce(&mut Self) -> std::io::Result<Output>,
    ) -> rootcause::Result<Vec<u8>>;

    /// Runs to completion with no stdin, and stdout and stderr in one pipe, so the output keeps the order it was
    /// printed in. Fails only when the command cannot be run.
    fn run_merged(&mut self) -> rootcause::Result<(ExitStatus, Vec<u8>)>;
}

impl CommandExt for Command {
    fn run_merged(&mut self) -> rootcause::Result<(ExitStatus, Vec<u8>)> {
        let (mut reader, writer) = std::io::pipe().context("opening a pipe for git")?;
        let mut child = self
            .stdin(Stdio::null())
            .stdout(writer.try_clone().context("opening a pipe for git")?)
            .stderr(writer)
            .spawn()
            .context("spawning git")?;
        // The command keeps copies of the pipe's write end until it is dropped or reconfigured; without this the
        // read below would never see the end.
        self.stdout(Stdio::null()).stderr(Stdio::null());
        let mut output = Vec::new();
        // Waited for even when the read fails, so git never lingers as a zombie.
        let read = reader.read_to_end(&mut output);
        let status = child.wait().context("waiting for git")?;
        read.context("reading git's output")?;
        Ok((status, output))
    }

    fn run(&mut self, accept: &[i32]) -> rootcause::Result<Vec<u8>> {
        self.run_with(accept, Command::output)
    }

    fn feed(&mut self, input: &[u8], accept: &[i32]) -> rootcause::Result<Vec<u8>> {
        self.run_with(accept, |command| {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            // Written while the output is read, so a command that answers as it reads, as git cat-file --batch does,
            // cannot fill both pipes.
            let stdin = child.stdin.take();
            let (written, output) = std::thread::scope(|scope| {
                let writer =
                    scope.spawn(|| stdin.map_or(Ok(()), |mut stdin| stdin.write_all(input)));
                let output = child.wait_with_output();
                (writer.join(), output)
            });
            let written = written.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            let output = output?;
            // A command that exits before reading breaks the pipe; its own error says why.
            match written {
                Err(error) if output.status.success() => Err(error),
                _ => Ok(output),
            }
        })
    }

    fn run_with(
        &mut self,
        accept: &[i32],
        output: impl FnOnce(&mut Self) -> std::io::Result<Output>,
    ) -> rootcause::Result<Vec<u8>> {
        let args = self
            .get_args()
            .map(OsStr::to_string_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        // Messages and spans name only the subcommand: the full command line carries the repository path. The span
        // records the output's size in its place, to tell a slow read of a large output from a slow git.
        let mut takes_value = false;
        let subcommand = self.get_args().find(|arg| {
            let is_subcommand = !takes_value && !arg.as_bytes().starts_with(b"-");
            takes_value = !takes_value && (*arg == "-C" || *arg == "-c");
            is_subcommand
        });
        let subcommand = subcommand
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let span =
            tracing::info_span!("git", subcommand = %subcommand, bytes = tracing::field::Empty)
                .entered();
        let output = output(self).context("spawning git").attach(args.clone())?;
        span.record("bytes", output.stdout.len());
        if !output
            .status
            .code()
            .is_some_and(|code| accept.contains(&code))
        {
            // The full command line goes in an attachment, not the message shown in the status line.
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
    use crate::test_support::{TempDir, TempRepo, traced};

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
    fn discovering_a_repository_traces_both_its_git_runs() {
        let repo = TempRepo::new();

        let written = traced(|| {
            Repo::discover(repo.path()).unwrap();
        });

        assert!(
            written.contains(r#""subcommand":"version""#)
                && written.contains(r#""subcommand":"rev-parse""#),
            "{written}"
        );
    }

    #[test]
    fn git_versions_from_2_25_are_supported() {
        let supported = [
            &b"git version 2.25.0\n"[..],
            b"git version 2.56.0\n",
            b"git version 2.39.5 (Apple Git-154)\n",
            b"git version 2.45.1.windows.1\n",
            b"git version 3.0.0\n",
        ];

        let checked = supported.map(Version::check_git);

        assert!(checked.iter().all(Result::is_ok), "{checked:?}");
    }

    #[test]
    fn git_before_2_25_is_refused_by_name() {
        let report = Version::check_git(b"git version 2.24.4\n").unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "gunt needs git 2.25 or newer, found 2.24"
        );
    }

    #[test]
    fn unrecognised_version_output_is_an_error() {
        assert!(Version::check_git(b"hub version 2.14.2\n").is_err());
    }

    #[test]
    fn blobs_answers_each_spec_in_order_whatever_it_names() {
        let repo = TempRepo::new();
        repo.write("a b", "a\n");
        repo.write("dir/c", "c\n");
        repo.commit_all();

        let blobs = repo.repo().blobs(&[
            OsStr::new("HEAD:gone with spaces"),
            OsStr::new("HEAD:a b"),
            OsStr::new("HEAD:dir"),
            OsStr::new("HEAD:new\nline"),
            OsStr::new("HEAD:dir/c"),
        ]);

        let expected = [
            None,
            Some(b"a\n".to_vec()),
            None,
            None,
            Some(b"c\n".to_vec()),
        ];
        assert_eq!(blobs.unwrap(), expected);
    }

    #[test]
    fn blobs_reads_more_than_a_pipe_holds_each_way() {
        let repo = TempRepo::new();
        repo.write("a", "a\n");
        repo.commit_all();
        let id = String::from_utf8(repo.git(["rev-parse", "HEAD:a"])).unwrap();
        let root = repo.path().to_path_buf();
        let (sent, read) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let specs = vec![OsStr::new(id.trim_end()); 4000];
            let blobs = Repo::discover(&root)
                .unwrap()
                .blobs(&specs)
                .map(|blobs| blobs.len());
            sent.send(blobs.unwrap()).unwrap();
        });

        assert_eq!(
            read.recv_timeout(std::time::Duration::from_secs(30)),
            Ok(4000)
        );
    }
}
