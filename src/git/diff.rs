//! Unified diff parsing for one file, and the hunk targets navigation is built on.

use std::{
    iter::Peekable, ops::RangeInclusive, os::unix::ffi::OsStrExt, path::Path, process::Command,
};

use rootcause::prelude::*;

use super::{
    CommandExt, Repo,
    status::{Change, Entry},
};

/// Which pair of snapshots a diff compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Index to work tree.
    Unstaged,
    /// HEAD to index.
    Staged,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unstaged => "Unstaged",
            Self::Staged => "Staged",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub mode: Option<ModeChange>,
    pub presence: Presence,
    pub content: Content,
}

/// Whether the file is on both sides of the diff, or only one, with its mode there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// On both sides; a type change counts, as its two sections cover the same path.
    Both,
    /// Only on the new side.
    Created(String),
    /// Only on the old side.
    Deleted(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ModeChange {
    pub old: String,
    pub new: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Content {
    Text(Vec<Hunk>),
    Binary,
}

/// A hunk header's old and new `(start, length)`.
type Ranges = [(u32, u32); 2];

#[derive(Debug, PartialEq, Eq)]
pub struct Hunk {
    old_start: u32,
    new_start: u32,
    lines: Vec<DiffLine>,
    /// New-side lines gunt navigates to and matches against: the added lines, or for a deletion-only hunk the
    /// first surviving line after it, clamped to the file's last line. Set once by `FileDiff::parse`.
    target: RangeInclusive<u32>,
    /// See `Hunk::context`.
    context: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// 1-based line number on the old side; `None` for added lines.
    pub old: Option<u32>,
    /// 1-based line number on the new side; `None` for removed lines.
    pub new: Option<u32>,
    /// The line without its `\n`; a CRLF file keeps its `\r`.
    pub content: Vec<u8>,
    pub newline: Newline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

/// Whether the line ends with `\n` in its snapshot; `Missing` for a last line marked `\ No newline at end of
/// file`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newline {
    Present,
    Missing,
}

/// Flags that pin the output format against user config: colour, external and textconv drivers, submodule logs,
/// context or hunk-merging settings, and the `a/` and `b/` prefixes sections are matched by would otherwise change
/// what is parsed. Rename pairing is set per call by `Renames`. Intent-to-add paths are shown as new files, as
/// status shows them; git 2.19 made that the default, and before it the empty index entry stopped a renamed
/// intent-to-add path pairing with its origin.
const DIFF_FLAGS: [&str; 9] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    "-U3",
    "--inter-hunk-context=0",
    "--ita-invisible-in-index",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// Whether git pairs a deleted and an added path as a rename, overriding `diff.renames`.
#[derive(Clone, Copy)]
enum Renames {
    Off,
    Find,
}

impl Renames {
    fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Off => &["--no-renames"],
            // Status before git 2.18 breaks rewrites when pairing staged renames, so a content swap is two renames
            // there. A path renamed to or from exists on one side only, so breaking cannot unpair any other rename.
            Self::Find => &["--find-renames", "--break-rewrites"],
        }
    }
}

/// `git diff --no-renames` output on one side for a file or a directory, split into sections, that each file's
/// diff is picked out of.
pub struct Diffs(Vec<Vec<u8>>);

impl Diffs {
    fn new(output: &[u8]) -> Self {
        Self(
            FileDiff::sections(output)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect(),
        )
    }

    /// The diff of the file at `path`: its own sections, without those of files under a directory of the same
    /// name, which a pathspec also matches. A file git prints nothing for has no content change.
    pub fn of(&self, path: &Path) -> rootcause::Result<FileDiff> {
        let own = FileDiff::own(self.0.iter().map(Vec::as_slice), path);
        FileDiff::parse(&own).attach_with(|| path.display().to_string())
    }
}

impl Repo {
    #[tracing::instrument(skip_all)]
    pub fn diff(&self, path: &Path, side: Side) -> rootcause::Result<FileDiff> {
        self.diffs(path, side)?.of(path)
    }

    /// Every modified, added and deleted file's diff at or under `path` on `side`, renames unpaired.
    #[tracing::instrument(skip_all)]
    pub fn diffs(&self, path: &Path, side: Side) -> rootcause::Result<Diffs> {
        Ok(Diffs::new(&self.diff_output(
            &[path],
            side,
            Renames::Off,
        )?))
    }

    /// Every file's diff at or under `path` in the commit `commit` against `base`, renames unpaired.
    #[tracing::instrument(skip_all)]
    pub fn commit_diffs(&self, base: &str, commit: &str, path: &Path) -> rootcause::Result<Diffs> {
        let output = self
            .diff_command(Renames::Off)
            .args([base, commit, "--"])
            .arg(path)
            .run(&[0])?;
        Ok(Diffs::new(&output))
    }

    /// A rename's diff from `from` to `path`: only the lines that changed, as git shows a rename.
    #[tracing::instrument(skip_all)]
    pub fn diff_rename(&self, from: &Path, path: &Path, side: Side) -> rootcause::Result<FileDiff> {
        let output = self.diff_output(&[from, path], side, Renames::Find)?;
        FileDiff::parse_rename(&output, from, path)
            .attach_with(|| format!("{} -> {}", from.display(), path.display()))
    }

    /// `entry`'s diff in the commit `commit` against `base`, as `Repo::changes` listed it.
    #[tracing::instrument(skip_all)]
    pub fn commit_diff(
        &self,
        base: &str,
        commit: &str,
        entry: &Entry,
    ) -> rootcause::Result<FileDiff> {
        let (renames, from) = match &entry.change {
            Change::Renamed { from } => (Renames::Find, Some(from.as_path())),
            _ => (Renames::Off, None),
        };
        let output = self
            .diff_command(renames)
            .args([base, commit, "--"])
            .args(from)
            .arg(&entry.path)
            .run(&[0])?;
        match from {
            Some(from) => FileDiff::parse_rename(&output, from, &entry.path),
            None => FileDiff::parse_path(&output, &entry.path),
        }
        .attach_with(|| entry.path.display().to_string())
    }

    fn diff_output(
        &self,
        paths: &[&Path],
        side: Side,
        renames: Renames,
    ) -> rootcause::Result<Vec<u8>> {
        let mut command = self.diff_command(renames);
        if side == Side::Staged {
            // `--cached` prints an unquoted `* Unmerged path <path>` line for a conflict, which lands inside the
            // previous file's section; the conflict's error comes from the unstaged `diff --cc` instead.
            command.args(["--cached", "--diff-filter=u"]);
        }
        command.arg("--").args(paths).run(&[0])
    }

    /// An all-added diff for an untracked file, without touching the index.
    #[tracing::instrument(skip_all)]
    pub fn diff_untracked(&self, path: &Path) -> rootcause::Result<FileDiff> {
        let mut command = self.diff_command(Renames::Off);
        // Absolute, because --no-index reads a bare `-` operand as stdin even after `--`.
        command
            .args(["--no-index", "--", "/dev/null"])
            .arg(self.root.join(path));
        // --no-index exits 1 when the files differ, which against /dev/null is every file, even an empty one. It
        // also exits 1 with no output when the file cannot be read, so empty output is the only failure signal.
        let output = command.run(&[0, 1])?;
        if output.is_empty() {
            bail!("could not read untracked file {}", path.display());
        }
        FileDiff::parse(&output).attach_with(|| path.display().to_string())
    }

    fn diff_command(&self, renames: Renames) -> Command {
        let mut command = self.git();
        // Otherwise a file whose mtime changed but whose content did not makes git rewrite the index.
        command
            .args(["-c", "diff.autoRefreshIndex=false", "diff"])
            .args(DIFF_FLAGS)
            .args(renames.flags());
        command
    }
}

impl FileDiff {
    /// Parses `git diff` output for a single file. A type change (say file to symlink) is printed as a deletion
    /// section then a creation section; their hunks are kept in that order, and the two modes become `mode`.
    pub fn parse(output: &[u8]) -> rootcause::Result<Self> {
        let output = output.strip_suffix(b"\n").unwrap_or(output);
        let mut lines = output
            .split(|byte| *byte == b'\n')
            .filter(|_| !output.is_empty())
            .peekable();
        let mut binary = false;
        let (mut old_mode, mut new_mode, mut sections) = (None, None, vec![]);
        let (mut deleted, mut created) = (None, None);
        let mut hunks = vec![];
        while lines.peek().is_some() {
            std::iter::from_fn(|| lines.next_if(|line| !line.starts_with(b"@@"))).for_each(
                |line| {
                    let mode = |prefix: &[u8]| {
                        let mode = line.strip_prefix(prefix)?;
                        Some(String::from_utf8_lossy(mode).into_owned())
                    };
                    if line.starts_with(b"diff ") {
                        sections.push(line);
                    } else if line.starts_with(b"Binary files ") || line == b"GIT binary patch" {
                        binary = true;
                    } else if let Some(mode) = mode(b"old mode ") {
                        old_mode = Some(mode);
                    } else if let Some(mode) = mode(b"deleted file mode ") {
                        deleted = Some(mode);
                    } else if let Some(mode) = mode(b"new mode ") {
                        new_mode = Some(mode);
                    } else if let Some(mode) = mode(b"new file mode ") {
                        created = Some(mode);
                    }
                },
            );
            // Each hunk consumes as many lines as its header counts, so the loop cannot be a plain map.
            while let Some(header) = lines.next_if(|line| line.starts_with(b"@@")) {
                let hunk = Hunk::parse(header, &mut lines);
                hunks.push(hunk.attach_with(|| String::from_utf8_lossy(header).into_owned())?);
            }
        }
        let presence = match (&deleted, &created) {
            (Some(mode), None) => Presence::Deleted(mode.clone()),
            (None, Some(mode)) => Presence::Created(mode.clone()),
            _ => Presence::Both,
        };
        let mode = old_mode
            .or(deleted)
            .zip(new_mode.or(created))
            .map(|(old, new)| ModeChange { old, new });
        // Every section of one path shares its `diff --git` line; two sections only arise from a type change.
        if sections.len() > 2 || sections.windows(2).any(|pair| pair[0] != pair[1]) {
            bail!("diff covers more than one file");
        }
        let content = if binary {
            Content::Binary
        } else {
            Content::Text(hunks)
        };
        Ok(Self {
            mode,
            presence,
            content,
        })
    }

    /// Parses the section of `git diff --find-renames -- from to` output that renames `from` to `to`. A pathspec
    /// also matches everything under a directory, so when `from` is now a directory its files are printed too.
    fn parse_rename(output: &[u8], from: &Path, to: &Path) -> rootcause::Result<Self> {
        let section = Self::sections(output)
            .into_iter()
            .find(|section| Self::renames(section, from, to));
        match section {
            Some(section) => Self::parse(section),
            None => bail!("git diff does not show this rename"),
        }
    }

    /// Parses `path`'s own sections of `git diff --no-renames -- path` output, leaving out the files under a
    /// directory of the same name that the pathspec also matches.
    fn parse_path(output: &[u8], path: &Path) -> rootcause::Result<Self> {
        let own = Self::own(Self::sections(output), path);
        if own.is_empty() {
            bail!("git diff does not show this file");
        }
        Self::parse(&own)
    }

    /// `path`'s own sections of `git diff --no-renames` output.
    fn own<'a>(sections: impl IntoIterator<Item = &'a [u8]>, path: &Path) -> Vec<u8> {
        sections
            .into_iter()
            .filter(|section| Self::names(section, path))
            .collect::<Vec<_>>()
            .concat()
    }

    /// `git diff` output split before each `diff ` line.
    fn sections(output: &[u8]) -> Vec<&[u8]> {
        // Hunk lines all start with a prefix character, so a line starting `diff ` always opens a section.
        let starts = output
            .split_inclusive(|byte| *byte == b'\n')
            .scan(0, |offset, line| {
                let start = *offset;
                *offset += line.len();
                Some((start, line))
            })
            .filter(|(_, line)| line.starts_with(b"diff "))
            .map(|(start, _)| start)
            .chain([output.len()])
            .collect::<Vec<_>>();
        starts
            .windows(2)
            .map(|pair| &output[pair[0]..pair[1]])
            .collect()
    }

    /// Whether `section` opens `diff --git a/<path> b/<path>`, or `diff --cc <path>` for a conflict. Both names
    /// are quoted alike, as they differ only in their prefix, so the line splits at its middle space.
    fn names(section: &[u8], path: &Path) -> bool {
        let line = section
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        if let Some(name) = line.strip_prefix(b"diff --cc ") {
            return Self::unquote(name).as_deref() == Some(path.as_os_str().as_bytes());
        }
        let Some(names) = line.strip_prefix(b"diff --git ") else {
            return false;
        };
        let half = names.len() / 2;
        let names_path = |prefix: &[u8], name: &[u8]| {
            Self::unquote(name)
                .is_some_and(|name| name.strip_prefix(prefix) == Some(path.as_os_str().as_bytes()))
        };
        names.len() % 2 == 1
            && names[half] == b' '
            && names_path(b"a/", &names[..half])
            && names_path(b"b/", &names[half + 1..])
    }

    fn renames(section: &[u8], from: &Path, to: &Path) -> bool {
        let header = |prefix: &[u8]| {
            section
                .split(|byte| *byte == b'\n')
                .take_while(|line| !line.starts_with(b"@@"))
                .find_map(|line| line.strip_prefix(prefix))
                .and_then(Self::unquote)
        };
        header(b"rename from ").as_deref() == Some(from.as_os_str().as_bytes())
            && header(b"rename to ").as_deref() == Some(to.as_os_str().as_bytes())
    }

    /// Undoes git's C-style path quoting, as `unquote_c_style` in git's quote.c does (unchanged from git 2.15 to
    /// 2.56). A path that needed no quoting is printed bare; one that did is wrapped in double quotes.
    fn unquote(name: &[u8]) -> Option<Vec<u8>> {
        let Some(quoted) = name.strip_prefix(b"\"") else {
            return Some(name.to_vec());
        };
        let mut bytes = quoted.strip_suffix(b"\"")?.iter().copied();
        let mut path = vec![];
        // An escape consumes one to three more bytes, so this cannot be a plain map.
        while let Some(byte) = bytes.next() {
            let byte = match byte {
                b'\\' => match bytes.next()? {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    escaped @ (b'\\' | b'"') => escaped,
                    first @ b'0'..=b'3' => {
                        let mut digit =
                            || bytes.next().filter(|digit| (b'0'..=b'7').contains(digit));
                        let (second, third) = (digit()?, digit()?);
                        ((first - b'0') << 6) | ((second - b'0') << 3) | (third - b'0')
                    }
                    _ => return None,
                },
                b'"' => return None,
                byte => byte,
            };
            path.push(byte);
        }
        Some(path)
    }

    pub fn hunks(&self) -> &[Hunk] {
        match &self.content {
            Content::Text(hunks) => hunks,
            Content::Binary => &[],
        }
    }

    /// The index of the hunk whose target contains `line`, else of the nearest one; ties go to the earlier hunk.
    pub fn hunk_at(&self, line: u32) -> Option<usize> {
        self.hunks()
            .iter()
            .enumerate()
            .min_by_key(|(_, hunk)| hunk.distance_to(line))
            .map(|(index, _)| index)
    }

    /// The index of the hunk whose target contains `line`.
    pub fn hunk_containing(&self, line: u32) -> Option<usize> {
        self.hunks()
            .iter()
            .position(|hunk| hunk.target.contains(&line))
    }

    /// Where new-side `line` is on the old side; `None` for a line this diff adds.
    pub fn to_old(&self, line: u32) -> Option<u32> {
        self.map_line(line, Version::New)
    }

    /// `line` of version `from`, on the other version; `None` for a line only in `from`.
    fn map_line(&self, line: u32, from: Version) -> Option<u32> {
        // A pair of lines known to match, one per version; the lines below them match line for line until the
        // next hunk.
        let mut aligned = (1, 1);
        for hunk in self.hunks() {
            let (start, after) = hunk.span(from);
            if line < start {
                break;
            }
            if line < after {
                return hunk
                    .lines
                    .iter()
                    .find(|diff_line| diff_line.on(from) == Some(line))
                    .and_then(|diff_line| diff_line.on(from.other()));
            }
            aligned = (after, hunk.span(from.other()).1);
        }
        Some(line.saturating_sub(aligned.0) + aligned.1)
    }
}

/// One of the two versions of a file that a diff compares.
#[derive(Debug, Clone, Copy)]
enum Version {
    Old,
    New,
}

impl Version {
    fn other(self) -> Self {
        match self {
            Self::Old => Self::New,
            Self::New => Self::Old,
        }
    }
}

impl Hunk {
    /// The `@@ -a,b +c,d @@` header git printed for this hunk, without the function context after it.
    pub fn header(&self) -> String {
        let count = |other: LineKind| self.lines.iter().filter(|line| line.kind != other).count();
        // git omits a length of 1.
        let range = |start: u32, len: usize| match len {
            1 => start.to_string(),
            _ => format!("{start},{len}"),
        };
        format!(
            "@@ -{} +{} @@",
            range(self.old_start, count(LineKind::Added)),
            range(self.new_start, count(LineKind::Removed))
        )
    }

    /// Parses one hunk from its `@@` header, consuming exactly the lines the header counts plus any trailing
    /// `\ No newline at end of file` marker. Counting, rather than matching prefixes, keeps a removed `-- x` or
    /// added `++ x` line from being read as a file header.
    fn parse<'a>(
        header: &[u8],
        lines: &mut Peekable<impl Iterator<Item = &'a [u8]>>,
    ) -> rootcause::Result<Self> {
        if header.starts_with(b"@@@") {
            bail!("combined diff of an unmerged path is not supported");
        }
        let ([(old_start, old_len), (new_start, new_len)], context) = Self::ranges(header)?;
        let (mut old, mut new) = (old_start, new_start);
        let (mut old_left, mut new_left) = (old_len, new_len);
        let mut parsed = Vec::<DiffLine>::new();
        while old_left > 0
            || new_left > 0
            || lines.peek().is_some_and(|line| line.starts_with(b"\\"))
        {
            let line = lines
                .next()
                .ok_or_else(|| report!("hunk ends before its header's line counts"))?;
            let (kind, content) = match line.split_first() {
                Some((b'\\', _)) => {
                    let previous = parsed
                        .last_mut()
                        .ok_or_else(|| report!("no-newline marker opens the hunk"))?;
                    previous.newline = Newline::Missing;
                    continue;
                }
                Some((b' ', content)) => (LineKind::Context, content),
                // diff.suppressBlankEmpty prints an empty context line without its leading space.
                None => (LineKind::Context, line),
                Some((b'+', content)) => (LineKind::Added, content),
                Some((b'-', content)) => (LineKind::Removed, content),
                Some(_) => bail!(
                    "unexpected line in hunk: {:?}",
                    String::from_utf8_lossy(line)
                ),
            };
            let on_old = kind != LineKind::Added;
            let on_new = kind != LineKind::Removed;
            if on_old {
                old_left = old_left
                    .checked_sub(1)
                    .ok_or_else(|| report!("more old lines than the header counts"))?;
            }
            if on_new {
                new_left = new_left
                    .checked_sub(1)
                    .ok_or_else(|| report!("more new lines than the header counts"))?;
            }
            parsed.push(DiffLine {
                kind,
                old: on_old.then_some(old),
                new: on_new.then_some(new),
                content: content.to_vec(),
                newline: Newline::Present,
            });
            old += u32::from(on_old);
            new += u32::from(on_new);
        }
        let target = Self::target_of(&parsed, new_start, new_len)?;
        Ok(Self {
            old_start,
            new_start,
            lines: parsed,
            target,
            context: context.to_vec(),
        })
    }

    /// The `(start, length)` pairs from `@@ -a[,b] +c[,d] @@`, an omitted length 1, then the context after it.
    fn ranges(header: &[u8]) -> rootcause::Result<(Ranges, &[u8])> {
        let rest = header
            .strip_prefix(b"@@ ")
            .ok_or_else(|| report!("expected a hunk header"))?;
        let end = rest
            .windows(3)
            .position(|window| window == b" @@")
            .ok_or_else(|| report!("unterminated header"))?;
        let (old, new) = std::str::from_utf8(&rest[..end])?
            .split_once(' ')
            .ok_or_else(|| report!("one range"))?;
        let range = |range: Option<&str>| -> rootcause::Result<(u32, u32)> {
            let range = range.ok_or_else(|| report!("range without its sign"))?;
            let (start, len) = range.split_once(',').unwrap_or((range, "1"));
            Ok((start.parse()?, len.parse()?))
        };
        let context = &rest[end + 3..];
        Ok((
            [range(old.strip_prefix('-'))?, range(new.strip_prefix('+'))?],
            context.strip_prefix(b" ").unwrap_or(context),
        ))
    }

    /// See `Hunk::target`. Relies on `-U3`: a deletion with surviving lines after it always has trailing
    /// context, so a deletion without any reached the end of the file.
    fn target_of(
        lines: &[DiffLine],
        new_start: u32,
        new_len: u32,
    ) -> rootcause::Result<RangeInclusive<u32>> {
        let mut added = lines
            .iter()
            .filter(|line| line.kind == LineKind::Added)
            .filter_map(|line| line.new);
        if let Some(first) = added.next() {
            return Ok(first..=added.next_back().unwrap_or(first));
        }
        let last_removed = lines
            .iter()
            .rposition(|line| line.kind == LineKind::Removed)
            .ok_or_else(|| report!("hunk without changed lines"))?;
        let anchor = lines[last_removed + 1..]
            .iter()
            .find_map(|line| line.new)
            .unwrap_or(match new_len {
                0 => 1,
                len => new_start + len - 1,
            });
        Ok(anchor..=anchor)
    }

    /// The text git printed after the header: the nearest line above the hunk its funcname rule matches, as
    /// `diff.<driver>.xfuncname` or git's default sets it, or empty for none.
    pub fn context(&self) -> &[u8] {
        &self.context
    }

    pub fn old_start(&self) -> u32 {
        self.old_start
    }

    pub fn new_start(&self) -> u32 {
        self.new_start
    }

    pub fn lines(&self) -> &[DiffLine] {
        &self.lines
    }

    pub fn target(&self) -> &RangeInclusive<u32> {
        &self.target
    }

    /// Lines between `line` and this hunk's target; 0 when inside.
    pub fn distance_to(&self, line: u32) -> u32 {
        if line < *self.target.start() {
            self.target.start() - line
        } else {
            line.saturating_sub(*self.target.end())
        }
    }

    /// The first line this hunk covers in `version`, and the first line after it.
    fn span(&self, version: Version) -> (u32, u32) {
        let (start, other) = match version {
            Version::Old => (self.old_start, LineKind::Added),
            Version::New => (self.new_start, LineKind::Removed),
        };
        let len = self.lines.iter().filter(|line| line.kind != other).count();
        // At most the header's u32 count, which parsing enforced.
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        match len {
            // git numbers an empty side by the line before it.
            0 => (start + 1, start + 1),
            len => (start, start.saturating_add(len)),
        }
    }
}

impl DiffLine {
    fn on(&self, version: Version) -> Option<u32> {
        match version {
            Version::Old => self.old,
            Version::New => self.new,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    use super::*;
    use crate::{git::log::History, test_support::TempRepo};

    /// `count` lines reading `line 1` to `line <count>`, each newline-terminated.
    fn numbered(count: u32) -> Vec<String> {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    fn unstaged(before: impl AsRef<[u8]>, after: impl AsRef<[u8]>) -> FileDiff {
        let repo = TempRepo::new();
        repo.write("f.txt", before);
        repo.commit_all();
        repo.write("f.txt", after);
        repo.repo()
            .diff(Path::new("f.txt"), Side::Unstaged)
            .unwrap()
    }

    fn targets(diff: &FileDiff) -> Vec<RangeInclusive<u32>> {
        diff.hunks()
            .iter()
            .map(|hunk| hunk.target().clone())
            .collect()
    }

    #[test]
    fn each_commit_file_diff_shows_that_file_alone_beside_a_directory_of_the_same_name() {
        let repo = TempRepo::new();
        // Section headers are matched with git's default prefixes, which this would drop.
        repo.git(["config", "diff.noprefix", "true"]);
        repo.write("a", "1\n2\n3\n4\n5\n");
        repo.write("d", "x\n");
        repo.commit_all();
        repo.git(["mv", "a", "b"]);
        repo.write("b", "1\n2\nTHREE\n4\n5\n");
        repo.git(["rm", "-q", "d"]);
        repo.write("a/c", "c\n");
        repo.write("d/e", "e\n");
        repo.commit_all();
        let git = repo.repo();
        let history = History::read(&git, 1).unwrap();

        let mut diffs = history
            .commits()
            .iter()
            .flat_map(|commit| {
                let changes = git.changes(commit).unwrap();
                let diffs = changes.files.iter().map(|entry| {
                    let diff = git.commit_diff(&changes.base, &commit.id, entry).unwrap();
                    let lines = diff.hunks().iter().flat_map(Hunk::lines).map(|line| {
                        let kind = match line.kind {
                            LineKind::Context => '=',
                            LineKind::Added => '+',
                            LineKind::Removed => '-',
                        };
                        format!(" {kind}{}", String::from_utf8_lossy(&line.content))
                    });
                    format!("{}:{}", entry.path.display(), lines.collect::<String>())
                });
                diffs.collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        diffs.sort();

        assert_eq!(
            diffs,
            [
                "a/c: +c",
                "a: +1 +2 +3 +4 +5",
                "b: =1 =2 -3 +THREE =4 =5",
                "d/e: +e",
                "d: +x",
                "d: -x",
            ]
        );
    }

    #[test]
    fn modified_line_numbers_both_sides() {
        let mut after = numbered(10);
        after[4] = "five\n".into();

        let diff = unstaged(numbered(10).concat(), after.concat());

        let [hunk] = diff.hunks() else {
            panic!("expected one hunk: {diff:?}")
        };
        let numbers = hunk
            .lines()
            .iter()
            .map(|line| (line.kind, line.old, line.new))
            .collect::<Vec<_>>();
        assert_eq!((hunk.old_start(), hunk.new_start()), (2, 2));
        assert_eq!(
            numbers,
            vec![
                (LineKind::Context, Some(2), Some(2)),
                (LineKind::Context, Some(3), Some(3)),
                (LineKind::Context, Some(4), Some(4)),
                (LineKind::Removed, Some(5), None),
                (LineKind::Added, None, Some(5)),
                (LineKind::Context, Some(6), Some(6)),
                (LineKind::Context, Some(7), Some(7)),
                (LineKind::Context, Some(8), Some(8)),
            ]
        );
        assert_eq!(hunk.target(), &(5..=5));
    }

    #[test]
    fn target_spans_every_added_line_in_the_hunk() {
        let mut after = numbered(10);
        after[2] = "three\n".into();
        after[4] = "five\n".into();

        let diff = unstaged(numbered(10).concat(), after.concat());

        assert_eq!(targets(&diff), vec![3..=5]);
    }

    #[test]
    fn deletion_targets_the_next_surviving_line() {
        let mut after = numbered(10);
        after.drain(4..6);

        let diff = unstaged(numbered(10).concat(), after.concat());

        // Old lines 5 and 6 are gone, so old line 7 is now line 5.
        assert_eq!(targets(&diff), vec![5..=5]);
    }

    #[test]
    fn deletion_at_end_of_file_targets_the_last_line() {
        let mut after = numbered(10);
        after.truncate(8);

        let diff = unstaged(numbered(10).concat(), after.concat());

        assert_eq!(targets(&diff), vec![8..=8]);
    }

    #[test]
    fn emptied_file_targets_line_one() {
        let diff = unstaged(numbered(3).concat(), "");

        assert_eq!(targets(&diff), vec![1..=1]);
    }

    #[test]
    fn a_hunk_keeps_the_function_context_git_printed_after_its_header() {
        let body = (1..=9).map(|n| format!("    {n}\n")).collect::<String>();
        let before = format!("fn outer() {{\n{body}}}\n");

        let diff = unstaged(&before, before.replace("    7\n", "    seven\n"));

        let contexts = diff.hunks().iter().map(Hunk::context).collect::<Vec<_>>();
        assert_eq!(contexts, vec![b"fn outer() {".as_slice()]);
    }

    #[test]
    fn removed_lines_that_look_like_headers_stay_in_the_hunk() {
        let before = "a\n-- b\n++ c\n@@ d\n";

        let diff = unstaged(before, "a\n");

        let [hunk] = diff.hunks() else {
            panic!("expected one hunk: {diff:?}")
        };
        let removed = hunk
            .lines()
            .iter()
            .filter(|line| line.kind == LineKind::Removed);
        let removed = removed
            .map(|line| line.content.as_slice())
            .collect::<Vec<_>>();
        assert_eq!(removed, vec![b"-- b".as_slice(), b"++ c", b"@@ d"]);
    }

    #[test]
    fn missing_newline_marks_the_last_line_on_each_side() {
        let diff = unstaged("a\nb", "a\nc");

        let [hunk] = diff.hunks() else {
            panic!("expected one hunk: {diff:?}")
        };
        let lines = hunk
            .lines()
            .iter()
            .map(|line| (line.kind, line.content.as_slice(), line.newline));
        assert_eq!(
            lines.collect::<Vec<_>>(),
            vec![
                (LineKind::Context, b"a".as_slice(), Newline::Present),
                (LineKind::Removed, b"b", Newline::Missing),
                (LineKind::Added, b"c", Newline::Missing),
            ]
        );
    }

    #[test]
    fn crlf_lines_keep_their_carriage_return() {
        let diff = unstaged("a\r\nb\r\n", "a\r\nc\r\n");

        let added = diff
            .hunks()
            .iter()
            .flat_map(Hunk::lines)
            .filter(|line| line.kind == LineKind::Added);
        let added = added
            .map(|line| line.content.as_slice())
            .collect::<Vec<_>>();
        assert_eq!(added, vec![b"c\r".as_slice()]);
    }

    #[test]
    fn binary_files_have_no_hunks() {
        let diff = unstaged(b"\x00\x01".as_slice(), b"\x00\x02".as_slice());

        assert_eq!(diff.content, Content::Binary);
    }

    #[test]
    fn mode_only_change_has_no_hunks() {
        let repo = TempRepo::new();
        repo.write("f.sh", "echo\n");
        repo.commit_all();
        repo.git(["update-index", "--chmod=+x", "f.sh"]);

        let diff = repo.repo().diff(Path::new("f.sh"), Side::Staged).unwrap();

        let mode = ModeChange {
            old: "100644".into(),
            new: "100755".into(),
        };
        assert_eq!(
            diff,
            FileDiff {
                mode: Some(mode),
                presence: Presence::Both,
                content: Content::Text(vec![])
            }
        );
    }

    #[test]
    fn staged_and_unstaged_sides_are_separate() {
        let repo = TempRepo::new();
        repo.write("f.txt", "a\n");
        repo.commit_all();
        repo.write("f.txt", "b\n");
        repo.git(["add", "f.txt"]);
        repo.write("f.txt", "c\n");
        let added = |side| {
            let diff = repo.repo().diff(Path::new("f.txt"), side).unwrap();
            let added = diff
                .hunks()
                .iter()
                .flat_map(Hunk::lines)
                .filter(|line| line.kind == LineKind::Added);
            added.map(|line| line.content.clone()).collect::<Vec<_>>()
        };

        assert_eq!(added(Side::Staged), vec![b"b".to_vec()]);
        assert_eq!(added(Side::Unstaged), vec![b"c".to_vec()]);
    }

    #[test]
    fn path_is_matched_literally() {
        let repo = TempRepo::new();
        repo.write("*.txt", "a\n");
        repo.write("x.txt", "a\n");
        repo.commit_all();
        repo.write("*.txt", "star\n");
        repo.write("x.txt", "x\n");

        let diff = repo
            .repo()
            .diff(Path::new("*.txt"), Side::Unstaged)
            .unwrap();

        let added = diff
            .hunks()
            .iter()
            .flat_map(Hunk::lines)
            .filter(|line| line.kind == LineKind::Added);
        assert_eq!(
            added
                .map(|line| line.content.as_slice())
                .collect::<Vec<_>>(),
            vec![b"star".as_slice()]
        );
    }

    #[test]
    fn untracked_text_file_is_all_added() {
        let repo = TempRepo::new();
        repo.write("new file.txt", "a\nb\n");

        let diff = repo
            .repo()
            .diff_untracked(Path::new("new file.txt"))
            .unwrap();

        assert_eq!(targets(&diff), vec![1..=2]);
        assert_eq!(repo.git(["ls-files", "--stage"]), b"");
    }

    #[test]
    fn untracked_empty_file_has_no_hunks() {
        let repo = TempRepo::new();
        repo.write("empty", "");

        let diff = repo.repo().diff_untracked(Path::new("empty")).unwrap();

        assert_eq!(
            diff,
            FileDiff {
                mode: None,
                presence: Presence::Created("100644".into()),
                content: Content::Text(vec![])
            }
        );
    }

    #[test]
    fn a_deleted_executable_is_deleted_with_its_mode() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        repo.git(["update-index", "--chmod=+x", "run.sh"]);
        repo.git(["commit", "-q", "-m", "x"]);
        std::fs::remove_file(repo.path().join("run.sh")).unwrap();

        let diff = repo
            .repo()
            .diff(Path::new("run.sh"), Side::Unstaged)
            .unwrap();

        assert_eq!(diff.presence, Presence::Deleted("100755".into()));
    }

    #[test]
    fn a_type_change_is_on_both_sides() {
        let repo = TempRepo::new();
        repo.write("link", "x\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", repo.path().join("link")).unwrap();

        let diff = repo.repo().diff(Path::new("link"), Side::Unstaged).unwrap();

        assert_eq!(diff.presence, Presence::Both);
    }

    #[test]
    fn untracked_file_named_dash_is_not_read_as_stdin() {
        let repo = TempRepo::new();
        repo.write("-", "a\n");

        let diff = repo.repo().diff_untracked(Path::new("-")).unwrap();

        assert_eq!(targets(&diff), vec![1..=1]);
    }

    #[test]
    fn type_change_parses_both_sections() {
        let repo = TempRepo::new();
        repo.write("link", "x\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("link")).unwrap();
        std::os::unix::fs::symlink("elsewhere", repo.path().join("link")).unwrap();

        let diff = repo.repo().diff(Path::new("link"), Side::Unstaged).unwrap();

        let changed = diff.hunks().iter().flat_map(Hunk::lines);
        let changed = changed.map(|line| (line.kind, line.content.as_slice()));
        assert_eq!(
            diff.mode,
            Some(ModeChange {
                old: "100644".into(),
                new: "120000".into()
            })
        );
        assert_eq!(
            changed.collect::<Vec<_>>(),
            vec![
                (LineKind::Removed, b"x".as_slice()),
                (LineKind::Added, b"elsewhere")
            ]
        );
    }

    #[test]
    fn diff_leaves_the_index_file_alone() {
        let repo = TempRepo::new();
        repo.write("f.txt", "same\n");
        repo.commit_all();
        // Same content, different mtime: git would refresh the index entry's stat data while diffing.
        let file = std::fs::File::options()
            .write(true)
            .open(repo.path().join("f.txt"))
            .unwrap();
        let long_ago =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        file.set_modified(long_ago).unwrap();
        let index = repo.path().join(".git/index");
        let before = std::fs::read(&index).unwrap();

        repo.repo()
            .diff(Path::new("f.txt"), Side::Unstaged)
            .unwrap();

        assert!(
            std::fs::read(&index).unwrap() == before,
            "the index was rewritten"
        );
    }

    /// Runs itself again with git environment variables that would override `-U3` and `--literal-pathspecs`.
    #[test]
    fn inherited_git_environment_is_ignored() {
        const CHILD: &str = "GUNT_TEST_INHERITED_GIT_ENV";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "git::diff::tests::inherited_git_environment_is_ignored",
                ])
                .env(CHILD, "1")
                .env("GIT_DIFF_OPTS", "--unified=0")
                .env("GIT_GLOB_PATHSPECS", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            let passed = child.status.success() && stdout.contains("1 passed");
            assert!(passed, "child run failed:\n{stdout}");
            return;
        }
        let mut after = numbered(10);
        after.drain(4..6);

        let diff = unstaged(numbered(10).concat(), after.concat());

        assert_eq!(targets(&diff), vec![5..=5]);
    }

    #[test]
    fn untracked_file_that_vanished_is_an_error() {
        let repo = TempRepo::new();

        let diff = repo.repo().diff_untracked(Path::new("gone"));

        assert!(diff.is_err(), "{diff:?}");
    }

    #[test]
    fn a_deleted_file_diffs_alone_beside_a_new_file_under_its_name() {
        let repo = TempRepo::new();
        repo.write("d/p", "x\n");
        repo.commit_all();
        repo.git(["rm", "-q", "d/p"]);
        repo.write("d/p/q", "y\n");
        repo.git(["add", "d/p/q"]);

        let diff = repo.repo().diff(Path::new("d/p"), Side::Staged).unwrap();

        let lines = diff.hunks().iter().flat_map(Hunk::lines);
        assert_eq!(
            lines
                .map(|line| (line.kind, line.content.clone()))
                .collect::<Vec<_>>(),
            [(LineKind::Removed, b"x".to_vec())]
        );
    }

    #[test]
    fn a_conflicts_name_does_not_leak_into_a_staged_neighbours_directory_diff() {
        let repo = TempRepo::new();
        repo.write("d/a", "a\n");
        repo.conflict("d/z\n@@");
        repo.write("d/a", "b\n");
        repo.git(["add", "d/a"]);

        let diffs = repo.repo().diffs(Path::new("d"), Side::Staged).unwrap();

        let lines = diffs.of(Path::new("d/a")).unwrap();
        let lines = lines.hunks().iter().flat_map(Hunk::lines);
        assert_eq!(
            lines
                .map(|line| (line.kind, line.content.clone()))
                .collect::<Vec<_>>(),
            [
                (LineKind::Removed, b"a".to_vec()),
                (LineKind::Added, b"b".to_vec())
            ]
        );
    }

    #[test]
    fn a_staged_rename_diffs_only_the_edited_lines() {
        let repo = TempRepo::new();
        repo.write("old.txt", numbered(10).concat());
        repo.commit_all();
        repo.git(["mv", "old.txt", "new.txt"]);
        let mut after = numbered(10);
        after[4] = "five\n".into();
        repo.write("new.txt", after.concat());
        repo.git(["add", "new.txt"]);

        let diff = repo
            .repo()
            .diff_rename(Path::new("old.txt"), Path::new("new.txt"), Side::Staged)
            .unwrap();

        let changed = diff
            .hunks()
            .iter()
            .flat_map(Hunk::lines)
            .filter(|line| line.kind != LineKind::Context)
            .map(|line| (line.kind, line.old, line.new, line.content.as_slice()))
            .collect::<Vec<_>>();
        assert_eq!(
            changed,
            [
                (LineKind::Removed, Some(5), None, &b"line 5"[..]),
                (LineKind::Added, None, Some(5), b"five"),
            ]
        );
    }

    #[test]
    fn a_rename_whose_old_path_is_now_a_directory_diffs_alone() {
        let repo = TempRepo::new();
        repo.write("a", "x\n");
        repo.commit_all();
        repo.git(["mv", "a", "b"]);
        repo.write("a/c", "y\n");
        repo.git(["add", "a/c"]);

        let diff = repo
            .repo()
            .diff_rename(Path::new("a"), Path::new("b"), Side::Staged)
            .unwrap();

        assert_eq!(
            diff,
            FileDiff {
                mode: None,
                presence: Presence::Both,
                content: Content::Text(vec![])
            }
        );
    }

    #[test]
    fn a_rename_between_quoted_paths_diffs_alone() {
        let repo = TempRepo::new();
        let from = OsStr::from_bytes(b"tab\there \"caf\xc3\xa9\"\\.txt");
        let to = OsStr::from_bytes(b"new\x01\x7f.txt");
        repo.write(from, "x\n");
        repo.commit_all();
        repo.git([OsStr::new("mv"), from, to]);
        repo.write(Path::new(from).join("c"), "y\n");
        repo.git(["add", "-A"]);

        let diff = repo
            .repo()
            .diff_rename(Path::new(from), Path::new(to), Side::Staged);

        assert!(diff.is_ok(), "{diff:?}");
    }

    #[test]
    fn a_rename_paired_only_by_breaking_a_rewrite_is_found() {
        // Status from git before 2.18 breaks rewrites when pairing staged renames, so swapping the content of two
        // files is reported as each renamed from the other.
        let repo = TempRepo::new();
        let lines =
            |range: std::ops::Range<u32>| range.map(|n| format!("{n}\n")).collect::<String>();
        repo.write("a", lines(1..201));
        repo.write("b", lines(1001..1201));
        repo.commit_all();
        repo.write("a", lines(1001..1201));
        repo.write("b", lines(1..201));
        repo.git(["add", "-A"]);

        let diff = repo
            .repo()
            .diff_rename(Path::new("b"), Path::new("a"), Side::Staged)
            .unwrap();

        assert_eq!(diff.hunks(), &[]);
    }

    #[test]
    fn an_unstaged_pure_rename_has_no_hunks() {
        let repo = TempRepo::new();
        repo.write("old.txt", numbered(3).concat());
        repo.commit_all();
        std::fs::rename(repo.path().join("old.txt"), repo.path().join("new.txt")).unwrap();
        repo.git(["add", "-N", "new.txt"]);

        let diff = repo
            .repo()
            .diff_rename(Path::new("old.txt"), Path::new("new.txt"), Side::Unstaged)
            .unwrap();

        assert_eq!(
            diff,
            FileDiff {
                mode: None,
                presence: Presence::Both,
                content: Content::Text(vec![])
            }
        );
    }

    #[test]
    fn user_diff_config_does_not_change_the_parse() {
        let mut before = numbered(20);
        before[3] = "\n".into();
        let mut after = before.clone();
        after[2] = "two\n".into();
        after[12] = "twelve\n".into();
        let parse = |configure: &dyn Fn(&TempRepo)| {
            let repo = TempRepo::new();
            configure(&repo);
            repo.write("f.txt", before.concat());
            repo.commit_all();
            repo.write("f.txt", after.concat());
            repo.repo()
                .diff(Path::new("f.txt"), Side::Unstaged)
                .unwrap()
        };

        let plain = parse(&|_| ());
        let hostile = parse(&|repo| {
            [
                ["color.ui", "always"],
                ["diff.noprefix", "true"],
                ["diff.mnemonicPrefix", "true"],
                ["diff.suppressBlankEmpty", "true"],
                ["diff.context", "0"],
                ["diff.interHunkContext", "10"],
                ["diff.external", "false"],
                ["diff.upper.textconv", "tr a-z A-Z"],
            ]
            .iter()
            .for_each(|[key, value]| _ = repo.git(["config", key, value]));
            repo.write(".gitattributes", "*.txt diff=upper\n");
        });

        assert_eq!(hostile, plain);
    }

    /// Hunks with targets 5, 15, 24..=36, 44 and a deletion at the end of a 60-line file (target 58).
    #[test]
    fn header_matches_the_one_git_printed() {
        let repo = TempRepo::new();
        repo.write("long.txt", numbered(60).concat());
        repo.write("one.txt", "a\n");
        repo.commit_all();
        let mut after = numbered(60);
        after.truncate(58);
        after[4] = "five\n".into();
        repo.write("long.txt", after.concat());
        repo.write("one.txt", "b\n");
        repo.write("new.txt", "x\n");
        let git_headers = |output: Vec<u8>| -> Vec<String> {
            let output = String::from_utf8(output).unwrap();
            let headers = output.lines().filter(|line| line.starts_with("@@ "));
            headers
                .map(|line| line[..line[3..].find("@@").unwrap() + 5].to_owned())
                .collect()
        };
        let headers = |diff: FileDiff| diff.hunks().iter().map(Hunk::header).collect::<Vec<_>>();

        let tracked = ["long.txt", "one.txt"].map(|path| {
            let diff = repo.repo().diff(Path::new(path), Side::Unstaged).unwrap();
            (
                headers(diff),
                git_headers(repo.git(["diff", "-U3", "--inter-hunk-context=0", "--", path])),
            )
        });
        let untracked = headers(repo.repo().diff_untracked(Path::new("new.txt")).unwrap());

        tracked
            .into_iter()
            .for_each(|(ours, git)| assert_eq!(ours, git));
        assert_eq!(untracked, vec!["@@ -0,0 +1 @@"]);
    }

    fn spread_hunks() -> FileDiff {
        let mut after = numbered(60);
        after.truncate(58);
        after[43] = "forty-four\n".into();
        after[23..36]
            .iter_mut()
            .for_each(|line| *line = format!("long {line}"));
        after[14] = "fifteen\n".into();
        after[4] = "five\n".into();
        unstaged(numbered(60).concat(), after.concat())
    }

    #[test]
    fn spread_hunks_have_the_expected_targets() {
        assert_eq!(
            targets(&spread_hunks()),
            vec![5..=5, 15..=15, 24..=36, 44..=44, 58..=58]
        );
    }

    // Indices into spread_hunks, whose targets are pinned above.

    #[test]
    fn hunk_at_inside_a_hunk() {
        assert_eq!(spread_hunks().hunk_at(15), Some(1));
    }

    #[test]
    fn hunk_at_before_the_first_hunk() {
        assert_eq!(spread_hunks().hunk_at(1), Some(0));
    }

    #[test]
    fn hunk_at_tie_goes_to_the_earlier_hunk() {
        assert_eq!(spread_hunks().hunk_at(10), Some(0));
    }

    #[test]
    fn hunk_at_end_of_a_long_hunk_stays_in_it() {
        // Line 36 is 12 lines from the long hunk's start but only 8 from the next hunk.
        assert_eq!(spread_hunks().hunk_at(36), Some(2));
    }

    #[test]
    fn hunk_at_past_the_end_finds_the_end_of_file_deletion() {
        assert_eq!(spread_hunks().hunk_at(60), Some(4));
    }

    #[test]
    fn hunk_at_with_no_hunks() {
        assert_eq!(
            FileDiff {
                mode: None,
                presence: Presence::Both,
                content: Content::Binary
            }
            .hunk_at(1),
            None
        );
    }

    #[test]
    fn hunk_containing_ignores_lines_between_hunks() {
        let diff = spread_hunks();

        assert_eq!(
            (diff.hunk_containing(10), diff.hunk_containing(30)),
            (None, Some(2))
        );
    }

    /// 30 lines with two added after line 5 and lines 20 to 22 removed: separate hunks.
    fn insertion_and_deletion() -> FileDiff {
        let mut after = numbered(30);
        after.drain(19..22);
        after.splice(5..5, ["new a\n".to_owned(), "new b\n".to_owned()]);
        unstaged(numbered(30).concat(), after.concat())
    }

    #[test]
    fn to_old_shifts_back_and_has_nothing_for_added_lines() {
        let diff = insertion_and_deletion();

        let mapped = [1, 6, 7, 8, 17, 22, 27].map(|line| diff.to_old(line));

        assert_eq!(
            mapped,
            [Some(1), None, None, Some(6), Some(15), Some(23), Some(28)]
        );
    }
}
