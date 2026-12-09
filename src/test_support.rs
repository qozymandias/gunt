//! Real git repositories in scratch directories, so parsers are tested on output captured from git itself.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};

use crate::{
    app::App,
    git::Repo,
    nvim::{Config, Server},
    trace::Trace,
};
use portable_pty::CommandBuilder;

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

/// A directory under the system temp dir, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new() -> Self {
        let name = format!(
            "gunt-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        // git reports the resolved root (/private/var on macOS), so compare against the same form.
        Self {
            path: path.canonicalize().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// What `run` records in a trace, as the trace file's text.
pub fn traced(run: impl FnOnce()) -> String {
    let dir = TempDir::new();
    let (trace, layer) = Trace::create(dir.path()).unwrap();
    tracing::subscriber::with_default(
        tracing_subscriber::layer::SubscriberExt::with(tracing_subscriber::registry(), layer),
        run,
    );
    std::fs::read_to_string(trace.finish()).unwrap()
}

/// A git repository whose setup commands ignore the user's global and system config. Commands run through
/// `Repo` still see that config, as they do in production.
pub struct TempRepo {
    dir: TempDir,
}

impl TempRepo {
    pub fn new() -> Self {
        let repo = Self {
            dir: TempDir::new(),
        };
        repo.git(["init", "-q"]);
        // Written directly rather than with one `git config` each, which many tests' setup spent most time on.
        // A global core.fsmonitor would otherwise start a daemon for every scratch repo, and maintenance would
        // run after every commit.
        let config = "[user]\n\tname = gunt test\n\temail = test@gunt.invalid\n[commit]\n\tgpgsign = false\n\
                      [core]\n\tfsmonitor = false\n[maintenance]\n\tauto = false\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(repo.path().join(".git/config"))
            .and_then(|mut file| file.write_all(config.as_bytes()))
            .unwrap();
        repo
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn repo(&self) -> Repo {
        Repo::discover(self.path())
            .unwrap()
            .with_optional_locks(None)
    }

    /// An app on this repository, with an nvim server that loads no config, its first status, log and diff read.
    pub fn app(&self) -> App {
        let mut app = self.app_before_first_read();
        app.settle_refresh();
        app.settle_diff();
        app
    }

    /// `app` as `App::new` returns it, before the status and log it asked for are shown.
    pub fn app_before_first_read(&self) -> App {
        let server = Server::start(self.path(), Config::Clean).unwrap();
        // `cat` rather than a shell: no prompt or rc files, so screens are the same everywhere.
        App::new(self.repo(), server, CommandBuilder::new("cat")).unwrap()
    }

    pub fn write(&self, path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
        let path = self.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    pub fn commit_all(&self) {
        self.git(["add", "-A"]);
        self.git(["commit", "-q", "--allow-empty", "-m", "test"]);
    }

    /// Installs `script` as the hook `name`, ahead of any global `core.hooksPath`.
    pub fn hook(&self, name: &str, script: &str) {
        self.git(["config", "core.hooksPath", ".git/hooks"]);
        let hook = self.path().join(".git/hooks").join(name);
        self.write(&hook, script);
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Leaves `path` in a both-modified merge conflict. Expects a repository with no changes.
    pub fn conflict(&self, path: &str) {
        self.write(path, "base\n");
        self.commit_all();
        self.git(["checkout", "-q", "-b", "other"]);
        self.write(path, "theirs\n");
        self.commit_all();
        self.git(["checkout", "-q", "-"]);
        self.write(path, "ours\n");
        self.commit_all();
        // The merge exits non-zero on conflict, so it bypasses the helper's success check.
        let merge = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["merge", "-q", "other"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge did not conflict");
    }

    /// The index as `git ls-files --stage -z`: mode, blob id, stage and path, without cache metadata.
    pub fn index(&self) -> String {
        String::from_utf8(self.git(["ls-files", "--stage", "-z"])).unwrap()
    }

    /// Every file outside `.git`, with its contents and mode.
    pub fn worktree(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        fn walk(dir: &Path, root: &Path, files: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
            std::fs::read_dir(dir).unwrap().for_each(|entry| {
                let path = entry.unwrap().path();
                if path.file_name() == Some(OsStr::new(".git")) {
                    return;
                }
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    walk(&path, root, files);
                } else {
                    let contents = std::fs::read(&path).unwrap();
                    let relative = path.strip_prefix(root).unwrap().to_owned();
                    files.insert(relative, (metadata.permissions().mode(), contents));
                }
            });
        }
        let mut files = BTreeMap::new();
        walk(self.path(), self.path(), &mut files);
        files
    }

    /// Runs git in the repo and returns stdout; panics with stderr on failure.
    pub fn git<S: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = S>) -> Vec<u8> {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Fixed dates give fixed commit ids, which snapshots of the log show.
            .env("GIT_AUTHOR_DATE", COMMIT_DATE)
            .env("GIT_COMMITTER_DATE", COMMIT_DATE)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Makes `count` empty commits with subjects `c1` to `c<count>` in one process. Expects a branch with no
    /// commits yet.
    pub fn empty_commits(&self, count: usize) {
        let branch = String::from_utf8(self.git(["symbolic-ref", "HEAD"])).unwrap();
        let stream = (1..=count)
            .map(|n| {
                format!(
                    "commit {}\ncommitter gunt test <test@gunt.invalid> {COMMIT_DATE}\ndata <<END\nc{n}\nEND\n\n",
                    branch.trim_end()
                )
            })
            .collect::<String>();
        let mut fast_import = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["fast-import", "--quiet"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        fast_import
            .stdin
            .take()
            .unwrap()
            .write_all(stream.as_bytes())
            .unwrap();
        assert!(
            fast_import.wait().unwrap().success(),
            "git fast-import failed"
        );
    }
}

/// A bare repository, for a work tree to push to.
pub struct Remote {
    dir: TempDir,
}

impl Remote {
    pub fn new(repo: &TempRepo) -> Self {
        let dir = TempDir::new();
        repo.git(["init", "-q", "--bare", dir.path().to_str().unwrap()]);
        Self { dir }
    }

    pub fn path(&self) -> &str {
        self.dir.path().to_str().unwrap()
    }

    pub fn add_to(&self, repo: &TempRepo, name: &str) {
        repo.git(["remote", "add", name, self.path()]);
    }

    pub fn head_of(&self, repo: &TempRepo, branch: &str) -> Vec<u8> {
        repo.git([
            "--git-dir",
            self.path(),
            "rev-parse",
            &format!("refs/heads/{branch}"),
        ])
    }
}

/// Every test commit's author and committer date, in the raw form both `GIT_*_DATE` and fast-import take.
const COMMIT_DATE: &str = "1767225600 +0000";
