//! Opt-in recording of gunt's code paths: with `GUNT_TRACE` naming a directory, each run writes a Chrome-format trace
//! of its spans there, for ui.perfetto.dev or chrome://tracing.

use std::{
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    time::SystemTime,
};

use rootcause::prelude::*;
use tracing_chrome::{ChromeLayer, ChromeLayerBuilder, FlushGuard};
use tracing_subscriber::{
    Layer, Registry,
    filter::{Filtered, LevelFilter, Targets},
    layer::SubscriberExt,
};

/// The layer that writes a trace: gunt's own spans only, as dependencies log whole nvim RPC messages.
type TraceLayer = Filtered<ChromeLayer<Registry>, Targets, Registry>;

/// A trace being written. Dropping it writes out what is buffered and ends the file.
pub struct Trace {
    path: PathBuf,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "held for its drop, which ends the file")
    )]
    guard: FlushGuard,
}

impl Trace {
    /// Starts recording into a new file in the directory `GUNT_TRACE` names, creating the directory; `None` when it
    /// is unset or empty.
    pub fn from_env() -> rootcause::Result<Option<Self>> {
        let Some(dir) = std::env::var_os("GUNT_TRACE").filter(|dir| !dir.is_empty()) else {
            return Ok(None);
        };
        let dir = Path::new(&dir);
        let (trace, layer) = Self::create(dir).context(format!(
            "GUNT_TRACE: cannot write a trace to {}",
            dir.display()
        ))?;
        // Not `try_init`, which would also route the `log` crate's records into the trace.
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))?;
        Ok(Some(trace))
    }

    /// A new trace file in `dir`, named by the time and process so runs never share one, and the layer that fills it.
    pub(crate) fn create(dir: &Path) -> rootcause::Result<(Self, TraceLayer)> {
        std::fs::create_dir_all(dir)
            .context("creating the trace directory")
            .attach(dir.display().to_string())?;
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .context("reading the clock")?;
        let mut name = OsString::from(format!("gunt-{}-{}", started.as_secs(), std::process::id()));
        name.push(".json");
        let path = dir.join(name);
        let file = File::create_new(&path)
            .context("creating the trace file")
            .attach(path.display().to_string())?;
        let (layer, guard) = ChromeLayerBuilder::new()
            .writer(file)
            .include_args(true)
            .build();
        Ok((
            Self { path, guard },
            layer.with_filter(Targets::new().with_target("gunt", LevelFilter::TRACE)),
        ))
    }

    /// Writes out what is buffered and ends the file, returning where it is.
    pub fn finish(self) -> PathBuf {
        self.path
    }

    /// What has been written so far. The flush it asks for happens in the background, so the newest records may
    /// not be in it yet.
    #[cfg(test)]
    pub(crate) fn written(&self) -> String {
        self.guard.flush();
        std::fs::read_to_string(&self.path).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, TempRepo};
    use std::ffi::OsStr;

    #[test]
    fn a_trace_records_each_git_command_by_subcommand() {
        let repo = TempRepo::new();
        let dir = TempDir::new();
        let (trace, layer) = Trace::create(dir.path()).unwrap();

        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            repo.repo().status().unwrap();
        });
        let path = trace.finish();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(r#""name":"git","#) && written.contains(r#""subcommand":"status""#),
            "{written}"
        );
        assert!(written.trim_end().ends_with(']'), "{written}");
    }

    #[test]
    fn a_trace_records_a_commit_like_other_git_commands_with_its_outcome() {
        let repo = TempRepo::new();
        let dir = TempDir::new();
        let (trace, layer) = Trace::create(dir.path()).unwrap();

        repo.write("a", "1\n");
        repo.git(["add", "a"]);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            repo.repo().commit("made").unwrap();
            repo.repo().commit("refused").unwrap();
        });
        let path = trace.finish();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(r#""subcommand":"commit""#)
                && written.contains(r#""outcome":"made""#)
                && written.contains(r#""outcome":"refused""#),
            "{written}"
        );
    }

    #[test]
    fn a_trace_records_how_much_each_git_command_printed() {
        let repo = TempRepo::new();
        let dir = TempDir::new();
        let (trace, layer) = Trace::create(dir.path()).unwrap();

        repo.write("a", "hello\n");
        repo.commit_all();
        let id = String::from_utf8(repo.git(["rev-parse", "HEAD:a"])).unwrap();
        // cat-file --batch prints `<id> <type> <size>`, the contents and a newline.
        let printed = format!("{} blob 6\nhello\n\n", id.trim_end()).len();

        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            repo.repo().blobs(&[OsStr::new("HEAD:a")]).unwrap();
        });
        let path = trace.finish();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(&format!(r#""bytes":"{printed}""#)),
            "{written}"
        );
    }

    #[test]
    fn a_trace_leaves_out_what_dependencies_record() {
        let dir = TempDir::new();
        let (trace, layer) = Trace::create(dir.path()).unwrap();

        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info_span!("gunt_span").in_scope(|| {
                tracing::debug!(target: "nvim_rs::neovim", "Get message secret");
            });
        });

        let written = std::fs::read_to_string(trace.finish()).unwrap();
        assert!(written.contains("gunt_span"), "{written}");
        assert!(!written.contains("secret"), "{written}");
    }

    #[test]
    fn a_trace_directory_that_is_a_file_fails_naming_it() {
        let dir = TempDir::new();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();

        let report = Trace::create(&file).map(drop).unwrap_err();

        assert_eq!(
            report.format_current_context().to_string(),
            "creating the trace directory"
        );
    }
}
