//! The history of `HEAD`, read a page at a time, and the files each commit changed.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use rootcause::prelude::*;
use tracing::{Dispatch, dispatcher};

use super::{
    CommandExt, Repo,
    status::{Change, Entry, Object, Status},
};

/// Commits read per page.
pub const PAGE: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The full id.
    pub id: String,
    pub short: String,
    /// The first line of the message, decoded lossily.
    pub subject: String,
    /// The full ids of its parents, the first parent first.
    pub parents: Vec<String>,
    /// The branches, remote-tracking branches and tags pointing at the commit, and `HEAD`, in git's order.
    pub refs: Vec<Ref>,
}

/// A name pointing at a commit, shortened as `git log --decorate` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    pub kind: RefKind,
    /// The branch `HEAD` is on, or `HEAD` when detached; else the name without its `refs/...` namespace.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Head,
    Branch,
    Remote,
    Tag,
}

/// How far a commit has travelled, as lazygit colours it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// On a main branch.
    Merged,
    /// Not merged, but on `HEAD`'s upstream.
    Pushed,
    /// Neither.
    Local,
}

/// Whose a read commit is, by the ownership rule on `Ownership`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Owner {
    /// The branch `HEAD` is on, or no branch, as for commits only a detached `HEAD` reaches.
    #[default]
    Head,
    /// A main branch: local `main` or `master`, or the branch they resolve to elsewhere (`Refs::mains`).
    Base,
    /// Another local branch, as an index into `History::branches`.
    Branch(usize),
}

/// `HEAD`'s commits, newest first, as far as they have been read.
#[derive(Debug, Default)]
pub struct History {
    /// The commit every page walks from: `HEAD` as the first page was read, so a commit or a branch switch
    /// since cannot duplicate or skip rows. `None` while the branch has no commits.
    head: Option<String>,
    /// The refs as the first page was read.
    refs: Refs,
    ancestry: Ancestry,
    ownership: Ownership,
    commits: Vec<Commit>,
    /// Whether the last read came back short, leaving nothing more to read.
    complete: bool,
}

/// Every ref as one `git for-each-ref` listed them: all the log's labels and colours depend on besides `HEAD`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Refs {
    listing: Vec<u8>,
    /// The upstream of the branch `HEAD` is on, if it has one that exists.
    upstream: Option<OsString>,
    /// What merged commits are on: for each of `main` and `master`, the local branch's upstream, else `origin`'s
    /// branch, else the local branch, whichever exists first, as lazygit picks them (main_branches.go).
    mains: Vec<OsString>,
    /// The local branches, by name, then the main branches resolved outside them.
    branches: Vec<Tip>,
}

/// A branch and the commit it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tip {
    /// Without `refs/heads/` or `refs/remotes/`, decoded lossily.
    name: String,
    id: String,
    /// Whether `HEAD` is on it.
    current: bool,
    /// Whether it is a main branch.
    trunk: bool,
}

/// The commits of `head`'s history not on a main branch, and those not on `HEAD`'s upstream either, as lazygit
/// reads them (commit_loader.go).
#[derive(Debug, Default)]
struct Ancestry {
    /// `None` with no main branch: nothing is merged.
    unmerged: Option<HashSet<String>>,
    /// `None` with no upstream: nothing is pushed.
    unpushed: Option<HashSet<String>>,
}

/// Which branch each read commit is on: the one reaching it in the fewest merges (second or later parents), then a
/// main branch, then the one reaching it in the fewest commits, then `HEAD`'s, then the first in `Refs::branches`.
#[derive(Debug, Default)]
struct Ownership {
    /// The branches owning a read commit, neither `HEAD`'s nor a main one, in the order they first own one down the
    /// history.
    branches: Vec<String>,
    /// Each read commit's owner, for those not `Owner::Head`.
    owners: HashMap<String, Owner>,
    /// The name of each branch by the commit its stretch of `HEAD`'s first parents starts at, below `HEAD`'s own.
    forks: HashMap<String, String>,
}

/// How a branch reaches a commit, ordered so the smallest is the commit's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Route {
    merges: usize,
    /// Not a main branch.
    off_trunk: bool,
    commits: usize,
    /// Not the branch `HEAD` is on.
    elsewhere: bool,
    /// The branch, as an index into `Refs::branches`.
    branch: usize,
}

/// The files a commit changed against its first parent, or against the empty tree for a root commit, so a merge
/// shows what it brought into the branch.
#[derive(Debug)]
pub struct Changes {
    /// What the commit is compared with: its first parent's id, or the empty tree's.
    pub base: String,
    pub files: Vec<Entry>,
}

impl History {
    /// The first `pages` pages of `HEAD`'s history.
    pub fn read(repo: &Repo, pages: usize) -> rootcause::Result<Self> {
        Self::read_at(repo, repo.head()?, repo.refs()?, pages)
    }

    /// The first `pages` pages of `head`'s history, as `Repo::head` read it, with `refs` as `Repo::refs` read them.
    /// What is merged and pushed is read alongside the commits.
    #[tracing::instrument(name = "history_read", skip_all)]
    pub fn read_at(
        repo: &Repo,
        head: Option<String>,
        refs: Refs,
        pages: usize,
    ) -> rootcause::Result<Self> {
        let count = pages * PAGE;
        let trace = dispatcher::get_default(Dispatch::clone);
        let (ancestry, loaded) = std::thread::scope(|scope| {
            let ancestry = scope.spawn(|| {
                dispatcher::with_default(&trace, || match head.as_deref() {
                    Some(head) => Ancestry::read(repo, head, &refs),
                    None => Ok(Ancestry::default()),
                })
            });
            let loaded = head
                .as_deref()
                .map_or_else(|| Ok(Vec::new()), |head| repo.log(head, 0, count))
                .and_then(|commits| {
                    let ownership = Ownership::read(repo, &refs, &commits)?;
                    Ok((commits, ownership))
                });
            (ancestry.join(), loaded)
        });
        let ancestry = ancestry.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        let (commits, ownership) = loaded?;
        Ok(Self {
            complete: head.is_none() || commits.len() < count,
            head,
            refs,
            ancestry,
            ownership,
            commits,
        })
    }

    /// Reads the next page, unless nothing is left. When refs moved since the history was read, every page is read
    /// again with them from the same commit, so labels and colours agree across pages and positions stay put.
    pub fn load_page(&mut self, repo: &Repo) -> rootcause::Result<()> {
        if self.complete {
            return Ok(());
        }
        let refs = repo.refs()?;
        if refs != self.refs {
            *self = Self::read_at(repo, self.head.clone(), refs, self.pages() + 1)?;
            return Ok(());
        }
        self.load_next_page(repo)
    }

    /// `load_page` without asking whether refs moved, for a history read with refs just read.
    pub fn load_next_page(&mut self, repo: &Repo) -> rootcause::Result<()> {
        self.load(repo, PAGE)
    }

    fn load(&mut self, repo: &Repo, count: usize) -> rootcause::Result<()> {
        let Some(head) = self.head.as_deref().filter(|_| !self.complete) else {
            return Ok(());
        };
        let commits = repo.log(head, self.commits.len(), count)?;
        self.complete = commits.len() < count;
        self.commits.extend(commits);
        self.ownership = Ownership::read(repo, &self.refs, &self.commits)?;
        Ok(())
    }

    pub fn commits(&self) -> &[Commit] {
        &self.commits
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// The commit the history walks from; `None` while the branch has no commits.
    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The refs the history was read with.
    pub fn refs(&self) -> &Refs {
        &self.refs
    }

    /// Pages read so far, counting a part-filled one; at least one.
    pub fn pages(&self) -> usize {
        self.commits.len().div_ceil(PAGE).max(1)
    }

    /// Where the commit with the full id `id` is, if it has been read.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.commits.iter().position(|commit| commit.id == id)
    }

    pub fn reach(&self, commit: &Commit) -> Reach {
        self.ancestry.reach(&commit.id)
    }

    pub fn owner(&self, commit: &Commit) -> Owner {
        self.ownership
            .owners
            .get(&commit.id)
            .copied()
            .unwrap_or_default()
    }

    /// The branch whose stretch of `HEAD`'s first parents, below `HEAD`'s own, starts at the commit.
    pub fn fork(&self, commit: &Commit) -> Option<&str> {
        self.ownership.forks.get(&commit.id).map(String::as_str)
    }

    /// The branches owning a read commit, `HEAD`'s aside, in the order they first own one down the history.
    pub fn branches(&self) -> &[String] {
        &self.ownership.branches
    }
}

impl Refs {
    /// `git for-each-ref` output in the format `%(HEAD)%00%(refname)%00%(upstream)%00%(objectname)`, a line a ref.
    fn parse(listing: Vec<u8>) -> rootcause::Result<Self> {
        let entries = listing
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(
                |line| match line.split(|byte| *byte == 0).collect::<Vec<_>>()[..] {
                    [head, name, upstream, id] => Ok((head == b"*", name, upstream, id)),
                    _ => Err(report!("unexpected git for-each-ref output")
                        .attach(String::from_utf8_lossy(line).into_owned())
                        .into_dynamic()),
                },
            )
            .collect::<rootcause::Result<Vec<_>>>()?;
        let exists = |name: &[u8]| entries.iter().any(|(_, listed, _, _)| *listed == name);
        // An upstream never fetched, or deleted since, is no upstream.
        let upstream = entries
            .iter()
            .find(|(current, _, _, _)| *current)
            .map(|(_, _, upstream, _)| *upstream)
            .filter(|name| exists(name))
            .map(|name| OsString::from_vec(name.to_vec()));
        let mains = ["main", "master"].into_iter().filter_map(|name| {
            let local = format!("refs/heads/{name}");
            let remote = format!("refs/remotes/origin/{name}");
            entries
                .iter()
                .find(|(_, listed, _, _)| *listed == local.as_bytes())
                .map(|(_, _, upstream, _)| *upstream)
                .filter(|name| exists(name))
                .or_else(|| exists(remote.as_bytes()).then_some(remote.as_bytes()))
                .or_else(|| exists(local.as_bytes()).then_some(local.as_bytes()))
                .map(|name| OsString::from_vec(name.to_vec()))
        });
        let mains = mains.collect::<Vec<_>>();
        let locals = entries.iter().filter_map(|(current, name, _, id)| {
            let name = String::from_utf8_lossy(name.strip_prefix(b"refs/heads/")?).into_owned();
            Some(Tip {
                trunk: matches!(name.as_str(), "main" | "master"),
                name,
                id: String::from_utf8_lossy(id).into_owned(),
                current: *current,
            })
        });
        // A main resolved outside the local branches, e.g. `origin/main`, is the trunk too, so the base still shows
        // with no local `main`.
        let remote_mains = mains
            .iter()
            .filter(|main| !main.as_bytes().starts_with(b"refs/heads/"))
            .filter_map(|main| {
                let (_, name, _, id) = entries
                    .iter()
                    .find(|(_, name, _, _)| *name == main.as_bytes())?;
                Some(Tip {
                    name: String::from_utf8_lossy(
                        name.strip_prefix(b"refs/remotes/").unwrap_or(name),
                    )
                    .into_owned(),
                    id: String::from_utf8_lossy(id).into_owned(),
                    current: false,
                    trunk: true,
                })
            });
        let branches = locals.chain(remote_mains).collect();
        Ok(Self {
            listing,
            upstream,
            mains,
            branches,
        })
    }
}

impl Ownership {
    /// For `commits`, the history read so far, with the local branches in `refs`.
    fn read(repo: &Repo, refs: &Refs, commits: &[Commit]) -> rootcause::Result<Self> {
        if refs.branches.is_empty() || commits.is_empty() {
            return Ok(Self::default());
        }
        let read = commits
            .iter()
            .map(|commit| (commit.id.as_str(), commit))
            .collect::<HashMap<_, _>>();
        // The walk stops where the read history does: any route to a read commit runs through its descendants, and
        // `--date-order` loads every descendant first.
        let frontier = commits
            .iter()
            .flat_map(|commit| &commit.parents)
            .filter(|parent| !read.contains_key(parent.as_str()));
        let parents = repo.parents(refs.branches.iter().map(|tip| tip.id.as_str()), frontier)?;
        let routes = Route::shortest(&parents, &refs.branches);
        let owning = |commit: &Commit| {
            let route = routes
                .get(commit.id.as_str())
                .filter(|route| route.elsewhere)?;
            Some((route.branch, refs.branches.get(route.branch)?))
        };
        let mut ownership = Self::default();
        // By index into `refs.branches`, as names read lossily from bytes can collide.
        let mut slots = Vec::new();
        commits
            .iter()
            .filter_map(|commit| Some((commit, owning(commit)?)))
            .for_each(|(commit, (branch, tip))| {
                let owner = match slots.iter().position(|known| *known == branch) {
                    _ if tip.trunk => Owner::Base,
                    Some(slot) => Owner::Branch(slot),
                    None => {
                        slots.push(branch);
                        ownership.branches.push(tip.name.clone());
                        Owner::Branch(slots.len() - 1)
                    }
                };
                ownership.owners.insert(commit.id.clone(), owner);
            });
        let first_parents = std::iter::successors(commits.first(), |commit| {
            read.get(commit.parents.first()?.as_str()).copied()
        });
        first_parents.fold(None, |previous, commit| {
            let owner = owning(commit);
            if let Some((_, tip)) = owner.filter(|(branch, _)| Some(*branch) != previous) {
                ownership.forks.insert(commit.id.clone(), tip.name.clone());
            }
            owner.map(|(branch, _)| branch)
        });
        Ok(ownership)
    }
}

impl Route {
    /// The smallest route to each commit in `parents` from the tips of `branches` among them.
    fn shortest<'a>(
        parents: &'a HashMap<String, Vec<String>>,
        branches: &[Tip],
    ) -> HashMap<&'a str, Self> {
        let starts = branches.iter().enumerate().filter_map(|(branch, tip)| {
            let (id, _) = parents.get_key_value(tip.id.as_str())?;
            let route = Self {
                merges: 0,
                off_trunk: !tip.trunk,
                commits: 0,
                elsewhere: !tip.current,
                branch,
            };
            Some(Reverse((route, id.as_str())))
        });
        let mut queue = starts.collect::<BinaryHeap<_>>();
        let mut best = HashMap::new();
        // Dijkstra's: a step adds the same to every route through it, so the first route popped to a commit is its
        // smallest.
        while let Some(Reverse((route, id))) = queue.pop() {
            if best.contains_key(id) {
                continue;
            }
            best.insert(id, route);
            let steps = parents.get(id).into_iter().flatten().enumerate();
            queue.extend(steps.filter_map(|(index, parent)| {
                let (parent, _) = parents.get_key_value(parent.as_str())?;
                let route = Self {
                    merges: route.merges + usize::from(index > 0),
                    commits: route.commits + 1,
                    ..route
                };
                Some(Reverse((route, parent.as_str())))
            }));
        }
        best
    }
}

impl Ancestry {
    fn read(repo: &Repo, head: &str, refs: &Refs) -> rootcause::Result<Self> {
        let unmerged = (!refs.mains.is_empty())
            .then(|| repo.reachable(head, &refs.mains))
            .transpose()?;
        let unpushed = refs
            .upstream
            .as_ref()
            .map(|upstream| repo.reachable(head, std::iter::once(upstream).chain(&refs.mains)))
            .transpose()?;
        Ok(Self { unmerged, unpushed })
    }

    fn reach(&self, id: &str) -> Reach {
        let outside =
            |set: &Option<HashSet<String>>| set.as_ref().is_some_and(|set| !set.contains(id));
        match (outside(&self.unmerged), outside(&self.unpushed)) {
            (true, _) => Reach::Merged,
            (false, true) => Reach::Pushed,
            (false, false) => Reach::Local,
        }
    }
}

impl Repo {
    /// The files `commit` changed against its first parent, renames paired.
    #[tracing::instrument(skip_all)]
    pub fn changes(&self, commit: &Commit) -> rootcause::Result<Changes> {
        let base = match commit.parents.first() {
            Some(parent) => parent.clone(),
            None => self.empty_tree()?,
        };
        let output = self
            .git()
            .args(["diff-tree", "-r", "-z", "--raw", "--find-renames"])
            .args([&base, &commit.id])
            .run(&[0])?;
        Ok(Changes {
            files: Entry::parse_raw(&output)?,
            base,
        })
    }

    /// Asked of git rather than hard-coded, as it differs between SHA-1 and SHA-256 repositories.
    fn empty_tree(&self) -> rootcause::Result<String> {
        let output = self
            .git()
            .args(["hash-object", "-t", "tree", "/dev/null"])
            .run(&[0])?;
        let id = String::from_utf8(output).context("reading the empty tree's id")?;
        Ok(id.trim_end().to_owned())
    }

    /// `HEAD`'s commit id; `None` while its branch has no commits.
    pub(crate) fn head(&self) -> rootcause::Result<Option<String>> {
        // Not peeled with ^{commit}: that exits 1 for a missing object too, which would read as an empty history.
        // Unpeeled, only an unborn branch exits 1, and a HEAD naming a missing object fails in `log` instead.
        let output = self
            .git()
            .args(["rev-parse", "-q", "--verify", "HEAD"])
            .run(&[0, 1])?;
        let id = String::from_utf8(output).context("reading HEAD's id")?;
        let id = id.trim_end();
        Ok((!id.is_empty()).then(|| id.to_owned()))
    }

    /// Every ref, and which branch `HEAD` is on. Not only the labelled namespaces: an upstream can be fetched anywhere.
    pub(crate) fn refs(&self) -> rootcause::Result<Refs> {
        let listing = self
            .git()
            .args([
                "for-each-ref",
                "--format=%(HEAD)%00%(refname)%00%(upstream)%00%(objectname)",
            ])
            .run(&[0])?;
        Refs::parse(listing)
    }

    /// The ids of the commits reachable from `head` but from none of `exclude`, full ref names.
    fn reachable<'a>(
        &self,
        head: &str,
        exclude: impl IntoIterator<Item = &'a OsString>,
    ) -> rootcause::Result<HashSet<String>> {
        let output = self
            .git()
            .args(["rev-list", head, "--not"])
            .args(exclude)
            .run(&[0])?;
        let ids = String::from_utf8(output).context("reading commit ids")?;
        Ok(ids.lines().map(str::to_owned).collect())
    }

    /// Each commit reachable from `tips` but from none of `exclude`, full ids, with its parents' full ids.
    fn parents<'a>(
        &self,
        tips: impl IntoIterator<Item = &'a str>,
        exclude: impl IntoIterator<Item = &'a String>,
    ) -> rootcause::Result<HashMap<String, Vec<String>>> {
        // On stdin, which rev-list reads to the end before walking (read_revisions_from_stdin in revision.c), so
        // `feed` suits it, and the frontier of a long history cannot outgrow the argument list.
        let input = tips
            .into_iter()
            .map(|tip| format!("{tip}\n"))
            .chain(exclude.into_iter().map(|id| format!("^{id}\n")))
            .collect::<String>();
        let output = self
            .git()
            .args(["rev-list", "--parents", "--stdin"])
            .feed(input.as_bytes(), &[0])?;
        let lines = String::from_utf8(output).context("reading commit parents")?;
        let parents = lines.lines().filter_map(|line| {
            let mut ids = line.split(' ').map(str::to_owned);
            Some((ids.next()?, ids.collect()))
        });
        Ok(parents.collect())
    }

    /// Up to `count` commits of `from`'s history, after the first `skip`.
    fn log(&self, from: &str, skip: usize, count: usize) -> rootcause::Result<Vec<Commit>> {
        let output = self
            .git()
            .args([
                "log",
                "-z",
                "--no-show-signature",
                // No parent before its children, so a commit not yet loaded never leads to a loaded one; the
                // branch-owner walk relies on it. Otherwise git's default, newest first.
                "--date-order",
                // Full names tell a local branch from a remote-tracking one of the same short name. Naming the
                // namespaces also overrides any `log.excludeDecoration`, and leaves out the stash and notes.
                "--decorate=full",
                "--decorate-refs=HEAD",
                "--decorate-refs=refs/heads/",
                "--decorate-refs=refs/remotes/",
                "--decorate-refs=refs/tags/",
                "--format=%H%x00%h%x00%P%x00%D%x00%s",
            ])
            .arg(format!("--skip={skip}"))
            .arg(format!("--max-count={count}"))
            .arg(from)
            .run(&[0])?;
        Commit::parse_page(&output)
    }
}

impl Commit {
    /// `git log -z` output in the format `%H%x00%h%x00%P%x00%D%x00%s` under `--decorate=full`: five NUL-separated
    /// fields a commit, NUL between commits.
    fn parse_page(output: &[u8]) -> rootcause::Result<Vec<Self>> {
        if output.is_empty() {
            return Ok(Vec::new());
        }
        let fields = output
            .strip_suffix(b"\0")
            .unwrap_or(output)
            .split(|byte| *byte == 0)
            .collect::<Vec<_>>();
        let commits = fields.chunks(5).map(|fields| {
            let unexpected = || {
                report!("unexpected git log output")
                    .attach(String::from_utf8_lossy(&fields.join(&b' ')).into_owned())
                    .into_dynamic()
            };
            let hex = |id: &[u8]| !id.is_empty() && id.iter().all(u8::is_ascii_hexdigit);
            match fields {
                [id, short, parents, refs, subject]
                    if hex(id)
                        && id.starts_with(short)
                        && parents
                            .split(|byte| *byte == b' ')
                            .all(|parent| parents.is_empty() || hex(parent)) =>
                {
                    Ok(Self {
                        id: String::from_utf8_lossy(id).into_owned(),
                        short: String::from_utf8_lossy(short).into_owned(),
                        subject: String::from_utf8_lossy(subject).into_owned(),
                        parents: String::from_utf8_lossy(parents)
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect(),
                        refs: Ref::parse_all(&String::from_utf8_lossy(refs))
                            .ok_or_else(unexpected)?,
                    })
                }
                _ => Err(unexpected()),
            }
        });
        commits.collect()
    }
}

impl Ref {
    /// `%D` under `--decorate=full`, e.g. `HEAD -> refs/heads/main, refs/remotes/origin/main, tag: refs/tags/v1`.
    /// Split on `, ` as no ref name holds a space (git-check-ref-format). `None` for an entry of another shape.
    /// `grafted`, which git adds at a shallow clone's boundary whatever `--decorate-refs` say, is no ref. Git marks
    /// any ref at an annotated tag object `tag: `, whatever its namespace.
    fn parse_all(refs: &str) -> Option<Vec<Self>> {
        const PREFIXES: [(&str, RefKind); 6] = [
            ("HEAD -> refs/heads/", RefKind::Head),
            ("tag: refs/tags/", RefKind::Tag),
            ("tag: refs/heads/", RefKind::Tag),
            ("tag: refs/remotes/", RefKind::Tag),
            ("refs/heads/", RefKind::Branch),
            ("refs/remotes/", RefKind::Remote),
        ];
        let parse = |label: &str| match label {
            "HEAD" => Some(Self {
                kind: RefKind::Head,
                name: label.to_owned(),
            }),
            _ => PREFIXES.iter().find_map(|(prefix, kind)| {
                label.strip_prefix(prefix).map(|name| Self {
                    kind: *kind,
                    name: name.to_owned(),
                })
            }),
        };
        refs.split(", ")
            .filter(|label| !label.is_empty() && *label != "grafted")
            .map(parse)
            .collect()
    }
}

impl Entry {
    /// `git diff-tree -r -z --raw` output: per file a field of modes, ids and status letter, then the path, or
    /// for a rename or copy the original path and then the path.
    fn parse_raw(output: &[u8]) -> rootcause::Result<Vec<Self>> {
        let mut fields = output
            .strip_suffix(b"\0")
            .unwrap_or(output)
            .split(|byte| *byte == 0)
            .filter(|_| !output.is_empty());
        // A file has one path or two, so the fields cannot be taken in fixed chunks.
        std::iter::from_fn(|| {
            let status = fields.next()?;
            Some(Self::parse_raw_file(status, &mut fields))
        })
        .collect()
    }

    fn parse_raw_file<'a>(
        status: &[u8],
        paths: &mut impl Iterator<Item = &'a [u8]>,
    ) -> rootcause::Result<Self> {
        let unexpected = || {
            report!("unexpected git diff-tree output")
                .attach(String::from_utf8_lossy(status).into_owned())
                .into_dynamic()
        };
        let fields = status
            .strip_prefix(b":")
            .map(|status| status.split(|byte| *byte == b' ').collect::<Vec<_>>());
        let Some([old_mode, new_mode, _, _, [code, ..]]) = fields.as_deref() else {
            return Err(unexpected());
        };
        let from = match code {
            b'R' | b'C' => Some(paths.next().ok_or_else(unexpected)?),
            _ => None,
        };
        let path = paths.next().ok_or_else(unexpected)?;
        let submodule = [old_mode, new_mode].contains(&&&b"160000"[..]);
        Ok(Self {
            path: Status::path(path),
            change: Change::from_code(*code, from)?.ok_or_else(unexpected)?,
            object: match submodule {
                true => Object::Submodule,
                false => Object::File,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::test_support::{TempRepo, traced};

    fn ids_and_subjects(history: &History) -> String {
        history
            .commits()
            .iter()
            .map(|commit| format!("{} {}\n", commit.id, commit.subject))
            .collect()
    }

    #[test]
    fn history_lists_head_in_log_order_with_subjects_only() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "second\n\nbody"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        let expected = String::from_utf8(repo.git(["log", "--format=%H %s"])).unwrap();
        let abbreviated = history.commits().iter().all(|commit| {
            commit.id.starts_with(&commit.short) && commit.short.len() < commit.id.len()
        });
        assert_eq!(
            (
                ids_and_subjects(&history),
                abbreviated,
                history.is_complete()
            ),
            (expected, true, true)
        );
    }

    fn labels(history: &History) -> Vec<Vec<String>> {
        let labels = history.commits().iter().map(|commit| {
            let mut refs = commit
                .refs
                .iter()
                .map(|label| format!("{:?} {}", label.kind, label.name))
                .collect::<Vec<_>>();
            refs.sort();
            refs
        });
        labels.collect()
    }

    #[test]
    fn commits_carry_the_head_branches_remotes_and_tags_pointing_at_them_and_no_other_refs() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["tag", "light"]);
        repo.git(["tag", "-a", "-m", "annotated", "v1"]);
        repo.git(["branch", "side"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(["update-ref", "refs/stash", "HEAD"]);
        repo.git(["update-ref", "refs/notes/other", "HEAD"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "second"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            labels(&history),
            [
                vec!["Head main".to_owned()],
                vec![
                    "Branch side".to_owned(),
                    "Remote origin/main".to_owned(),
                    "Tag light".to_owned(),
                    "Tag v1".to_owned(),
                ],
            ]
        );
    }

    #[test]
    fn a_detached_head_is_labelled_head_beside_the_branch_at_the_same_commit() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "--detach"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            labels(&history),
            [vec!["Branch main".to_owned(), "Head HEAD".to_owned()]]
        );
    }

    #[test]
    fn an_annotated_tag_outside_refs_tags_is_labelled_a_tag() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["tag", "-a", "-m", "annotated", "v1"]);
        repo.git(["update-ref", "refs/remotes/origin/tags/v1", "v1"]);
        repo.git(["tag", "-d", "v1"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            labels(&history),
            [vec![
                "Head main".to_owned(),
                "Tag origin/tags/v1".to_owned()
            ]]
        );
    }

    #[test]
    fn a_shallow_boundary_reads_without_a_label() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "second"]);
        // How a shallow clone records where its history was cut (gitrepository-layout).
        let second = String::from_utf8(repo.git(["rev-parse", "HEAD"])).unwrap();
        repo.write(".git/shallow", second);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(labels(&history), [vec!["Head main".to_owned()]]);
    }

    fn reaches(history: &History) -> Vec<(String, Reach)> {
        let reaches = history
            .commits()
            .iter()
            .map(|commit| (commit.subject.clone(), history.reach(commit)));
        reaches.collect()
    }

    /// Tracks `refs/heads/<branch>` of an `origin` remote, which need not be reachable: nothing is fetched.
    fn track(repo: &TempRepo, branch: &str) {
        let merge = format!("refs/heads/{branch}");
        repo.git(["config", &format!("branch.{branch}.remote"), "origin"]);
        repo.git(["config", &format!("branch.{branch}.merge"), &merge]);
    }

    fn with_origin() -> TempRepo {
        let repo = TempRepo::new();
        repo.git(["config", "remote.origin.url", "/nonexistent"]);
        repo.git([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        repo
    }

    #[test]
    fn what_is_merged_and_pushed_is_read_beside_the_log() {
        let repo = with_origin();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        track(&repo, "main");
        let git = repo.repo();

        let written = traced(|| {
            History::read(&git, 1).unwrap();
        });

        let threads = |subcommand: &str| {
            let started = format!(r#""args":{{"subcommand":"{subcommand}"}}"#);
            written
                .lines()
                .filter(|line| line.contains(&started) && line.contains(r#""ph":"B""#))
                .filter_map(|line| line.split(r#""tid":"#).nth(1)?.split(',').next())
                .collect::<HashSet<_>>()
        };
        assert_eq!(
            threads("rev-list").difference(&threads("log")).count(),
            1,
            "{written}"
        );
    }

    #[test]
    fn commits_on_main_are_merged_on_the_upstream_pushed_and_the_rest_local() {
        let repo = with_origin();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "m2"]);
        // The local main lags its upstream, which is what counts as main.
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(["reset", "-q", "--hard", "HEAD~1"]);
        track(&repo, "main");
        repo.git(["checkout", "-q", "-b", "feat", "origin/main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f1"]);
        repo.git(["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        track(&repo, "feat");
        repo.git(["commit", "-q", "--allow-empty", "-m", "f2"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            reaches(&history),
            [
                ("f2".to_owned(), Reach::Local),
                ("f1".to_owned(), Reach::Pushed),
                ("m2".to_owned(), Reach::Merged),
                ("m1".to_owned(), Reach::Merged),
            ]
        );
    }

    #[test]
    fn main_falls_back_to_origin_then_to_the_local_branch() {
        let repo = with_origin();
        repo.git(["commit", "-q", "--allow-empty", "-m", "on master"]);
        repo.git(["branch", "-m", "master"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "on origin/main"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(["branch", "-f", "main", "HEAD"]);
        repo.git(["reset", "-q", "--hard", "HEAD~1"]);
        repo.git(["checkout", "-q", "-b", "feat", "main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f1"]);
        // A later local main does not count while origin/main exists.
        repo.git(["branch", "-f", "main", "HEAD"]);
        // An upstream never fetched is no upstream.
        track(&repo, "feat");

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            reaches(&history),
            [
                ("f1".to_owned(), Reach::Local),
                ("on origin/main".to_owned(), Reach::Merged),
                ("on master".to_owned(), Reach::Merged),
            ]
        );
    }

    #[test]
    fn with_no_main_branch_nothing_is_merged() {
        let repo = with_origin();
        repo.git(["commit", "-q", "--allow-empty", "-m", "d1"]);
        repo.git(["branch", "-m", "develop"]);
        repo.git(["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        track(&repo, "develop");
        repo.git(["commit", "-q", "--allow-empty", "-m", "d2"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            reaches(&history),
            [
                ("d2".to_owned(), Reach::Local),
                ("d1".to_owned(), Reach::Pushed),
            ]
        );
    }

    #[test]
    fn an_upstream_fetched_outside_refs_remotes_counts() {
        let repo = TempRepo::new();
        repo.git(["config", "remote.origin.url", "/nonexistent"]);
        repo.git([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/upstreams/origin/*",
        ]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "d1"]);
        repo.git(["branch", "-m", "develop"]);
        repo.git(["update-ref", "refs/upstreams/origin/develop", "HEAD"]);
        track(&repo, "develop");
        repo.git(["commit", "-q", "--allow-empty", "-m", "d2"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            reaches(&history),
            [
                ("d2".to_owned(), Reach::Local),
                ("d1".to_owned(), Reach::Pushed),
            ]
        );
    }

    /// Each commit's subject with whose it is: `-` for `HEAD`'s branch or none, `base` for a main branch, else the
    /// branch's name.
    fn owners(history: &History) -> Vec<(String, String)> {
        let owners = history.commits().iter().map(|commit| {
            let owner = match history.owner(commit) {
                Owner::Head => "-".to_owned(),
                Owner::Base => "base".to_owned(),
                Owner::Branch(slot) => history.branches()[slot].clone(),
            };
            (commit.subject.clone(), owner)
        });
        owners.collect()
    }

    fn owned(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        let rows = rows
            .iter()
            .map(|(subject, owner)| ((*subject).to_owned(), (*owner).to_owned()));
        rows.collect()
    }

    /// The subject of each commit a branch's stretch of `HEAD`'s first parents starts at, with that branch.
    fn forks(history: &History) -> Vec<(String, String)> {
        let forks = history
            .commits()
            .iter()
            .filter_map(|commit| Some((commit.subject.clone(), history.fork(commit)?.to_owned())));
        forks.collect()
    }

    #[test]
    fn a_first_parent_stretch_belongs_to_the_nearest_tip_but_main_wins_and_head_breaks_ties() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        // Nearer m1 than main is, but main is the trunk.
        repo.git(["branch", "old"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "m2"]);
        repo.git(["checkout", "-q", "-b", "feat", "HEAD~1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f2"]);
        repo.git(["branch", "wip"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f3"]);
        // At HEAD's tip and first by name, but HEAD's branch wins the tie.
        repo.git(["branch", "a-twin"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            owners(&history),
            owned(&[("f3", "-"), ("f2", "wip"), ("f1", "wip"), ("m1", "base")])
        );
    }

    #[test]
    fn commits_merged_in_belong_to_their_branch_or_once_it_is_gone_to_the_merging_one() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "-b", "side"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "s1"]);
        repo.git(["checkout", "-q", "-b", "gone", "main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "g1"]);
        repo.git(["checkout", "-q", "main"]);
        repo.git(["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        repo.git(["merge", "-q", "--no-ff", "-m", "merge gone", "gone"]);
        repo.git(["branch", "-D", "-q", "gone"]);
        // Further from s1 than main is, but main reaches it only through a merge.
        repo.git(["checkout", "-q", "side"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "s2"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "s3"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "s4"]);
        repo.git(["checkout", "-q", "main"]);
        repo.git(["checkout", "-q", "-b", "feat"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f1"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            owners(&history),
            owned(&[
                ("f1", "-"),
                ("merge gone", "base"),
                ("merge side", "base"),
                ("g1", "base"),
                ("s1", "side"),
                ("m1", "base"),
            ])
        );
    }

    #[test]
    fn a_stack_forks_at_each_branch_down_head_s_first_parents() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "-b", "feat1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "a1"]);
        repo.git(["checkout", "-q", "-b", "feat2"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "b1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "b2"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            (owners(&history), forks(&history)),
            (
                owned(&[("b2", "-"), ("b1", "-"), ("a1", "feat1"), ("m1", "base")]),
                owned(&[("a1", "feat1"), ("m1", "main")]),
            )
        );
    }

    #[test]
    fn with_no_local_main_the_base_is_origin_s() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(["checkout", "-q", "-b", "feat"]);
        repo.git(["branch", "-D", "-q", "master"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "f1"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            (owners(&history), forks(&history)),
            (
                owned(&[("f1", "-"), ("m1", "base")]),
                owned(&[("m1", "origin/main")]),
            )
        );
    }

    #[test]
    fn on_main_level_with_origin_nothing_is_base() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "m2"]);
        repo.git(["update-ref", "refs/remotes/origin/main", "HEAD"]);

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!(
            (owners(&history), forks(&history)),
            (owned(&[("m2", "-"), ("m1", "-")]), owned(&[]))
        );
    }

    #[test]
    fn a_commit_loaded_before_its_child_still_has_its_owner() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "m1"]);
        repo.git(["branch", "-m", "main"]);
        repo.git(["checkout", "-q", "-b", "side"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "s1"]);
        repo.git(["checkout", "-q", "main"]);
        repo.git(["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        repo.git(["checkout", "-q", "-b", "feat"]);
        // With equal dates git's default order puts m1 before its child s1; here they would straddle the page end.
        (1..=PAGE - 2).for_each(|n| {
            repo.git(["commit", "-q", "--allow-empty", "-m", &format!("f{n}")]);
        });

        let history = History::read(&repo.repo(), 1).unwrap();

        let unowned = owners(&history)
            .into_iter()
            .filter(|(subject, owner)| owner == "-" && !subject.starts_with('f'))
            .collect::<Vec<_>>();
        assert_eq!(unowned, []);
    }

    #[test]
    fn branches_whose_names_read_alike_get_their_own_colours() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "c1"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "c2"]);
        repo.git(["commit", "-q", "--allow-empty", "-m", "c3"]);
        repo.git(["branch", "-m", "feat"]);
        let id = |rev: &str| String::from_utf8(repo.git(["rev-parse", rev])).unwrap();
        // Ref names are bytes: both decode to `topic-` and a replacement character.
        let packed = [
            id("HEAD~1").trim_end().as_bytes(),
            b" refs/heads/topic-\x80\n",
            id("HEAD~2").trim_end().as_bytes(),
            b" refs/heads/topic-\x81\n",
        ]
        .concat();
        repo.write(".git/packed-refs", packed);

        let history = History::read(&repo.repo(), 1).unwrap();

        let slots = history
            .commits()
            .iter()
            .map(|commit| history.owner(commit))
            .collect::<Vec<_>>();
        assert_eq!(slots, [Owner::Head, Owner::Branch(0), Owner::Branch(1)]);
    }

    #[test]
    fn a_branch_with_no_commits_has_an_empty_complete_history() {
        let repo = TempRepo::new();

        let history = History::read(&repo.repo(), 1).unwrap();

        assert_eq!((history.commits(), history.is_complete()), (&[][..], true));
    }

    #[test]
    fn a_head_naming_a_missing_commit_is_an_error_not_an_empty_history() {
        let repo = TempRepo::new();
        repo.git(["commit", "-q", "--allow-empty", "-m", "first"]);
        let branch = String::from_utf8(repo.git(["symbolic-ref", "HEAD"])).unwrap();
        repo.write(
            format!(".git/{}", branch.trim_end()),
            "1111111111111111111111111111111111111111\n",
        );

        assert!(History::read(&repo.repo(), 1).is_err());
    }

    #[test]
    fn later_pages_walk_from_the_head_the_first_page_read() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 50);
        let git = repo.repo();
        let mut history = History::read(&git, 1).unwrap();
        let first_page = (history.commits().len(), history.is_complete());
        let pinned = String::from_utf8(repo.git(["log", "--format=%H %s"])).unwrap();
        repo.git(["commit", "-q", "--allow-empty", "-m", "moved"]);

        history.load_page(&git).unwrap();

        assert_eq!(
            (
                first_page,
                ids_and_subjects(&history),
                history.is_complete()
            ),
            ((PAGE, false), pinned, true)
        );
    }

    #[test]
    fn a_page_read_after_refs_moved_relabels_the_pages_above_it() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 1);
        repo.git(["branch", "side"]);
        let git = repo.repo();
        let mut history = History::read(&git, 1).unwrap();
        repo.git(["branch", "-f", "side", &format!("HEAD~{PAGE}")]);

        history.load_page(&git).unwrap();

        let side = history
            .commits()
            .iter()
            .filter(|commit| commit.refs.iter().any(|label| label.name == "side"))
            .map(|commit| commit.subject.as_str())
            .collect::<Vec<_>>();
        assert_eq!((side, history.commits().len()), (vec!["c1"], PAGE + 1));
    }

    #[test]
    fn reading_several_pages_reads_them_all() {
        let repo = TempRepo::new();
        repo.empty_commits(PAGE + 1);

        let history = History::read(&repo.repo(), 2).unwrap();

        assert_eq!(
            (history.commits().len(), history.is_complete()),
            (PAGE + 1, true)
        );
    }

    /// The base and files as `git show --name-status` lists them, rename scores dropped.
    fn listed(changes: &Changes) -> (String, String) {
        let files = changes.files.iter().map(|entry| match &entry.change {
            Change::Renamed { from } => {
                format!("R\t{}\t{}\n", from.display(), entry.path.display())
            }
            change => format!("{}\t{}\n", change.code(), entry.path.display()),
        });
        (changes.base.clone(), files.collect())
    }

    fn shown(repo: &TempRepo, commit: &str) -> (String, String) {
        let parent = format!("{commit}^1");
        let parents =
            String::from_utf8(repo.git(["rev-list", "--parents", "-n", "1", commit])).unwrap();
        let base = match parents.split_whitespace().count() {
            1 => repo.git(["hash-object", "-t", "tree", "/dev/null"]),
            _ => repo.git(["rev-parse", &parent]),
        };
        let show = [
            "show",
            "--format=",
            "--name-status",
            "-M",
            "--diff-merges=first-parent",
            commit,
        ];
        let files = String::from_utf8(repo.git(show)).unwrap();
        let files = files.lines().map(|line| match line.strip_prefix('R') {
            Some(rest) => format!(
                "R{}\n",
                rest.trim_start_matches(|c: char| c.is_ascii_digit())
            ),
            None => format!("{line}\n"),
        });
        (
            String::from_utf8(base).unwrap().trim_end().to_owned(),
            files.collect(),
        )
    }

    #[test]
    fn root_rename_deletion_and_merge_commits_list_the_files_git_show_lists() {
        let repo = TempRepo::new();
        repo.write("a", "1\n2\n3\n4\n5\n");
        repo.write("gone", "x\n");
        repo.commit_all();
        repo.git(["mv", "a", "b"]);
        repo.write("b", "1\n2\nTHREE\n4\n5\n");
        repo.git(["rm", "-q", "gone"]);
        repo.commit_all();
        repo.git(["checkout", "-q", "-b", "side"]);
        repo.write("side", "s\n");
        repo.commit_all();
        repo.git(["checkout", "-q", "-"]);
        repo.write("main", "m\n");
        repo.commit_all();
        repo.git(["merge", "-q", "--no-edit", "side"]);
        let git = repo.repo();
        let history = History::read(&git, 1).unwrap();
        let first_parents =
            String::from_utf8(repo.git(["rev-list", "--first-parent", "HEAD"])).unwrap();

        let (actual, expected) = first_parents
            .lines()
            .map(|id| {
                let commit = &history.commits()[history.position(id).unwrap()];
                (listed(&git.changes(commit).unwrap()), shown(&repo, id))
            })
            .unzip::<_, _, Vec<_>, Vec<_>>();

        assert_eq!((actual.len(), actual), (4, expected));
    }

    #[test]
    fn a_submodule_a_commit_changed_is_listed_as_one() {
        let repo = TempRepo::new();
        repo.commit_all();
        let head = String::from_utf8(repo.git(["rev-parse", "HEAD"])).unwrap();
        let cacheinfo = format!("160000,{},sub", head.trim_end());
        repo.git(["update-index", "--add", "--cacheinfo", &cacheinfo]);
        repo.write("f", "x\n");
        // Not commit_all: `add -A` would stage the gitlink's deletion, as no checkout of it exists.
        repo.git(["add", "f"]);
        repo.git(["commit", "-q", "-m", "sub"]);

        let git = repo.repo();
        let history = History::read(&git, 1).unwrap();

        let changes = git.changes(&history.commits()[0]).unwrap();

        let objects = changes
            .files
            .iter()
            .map(|entry| (entry.path.as_path(), entry.object));
        assert_eq!(
            objects.collect::<Vec<_>>(),
            [
                (Path::new("f"), Object::File),
                (Path::new("sub"), Object::Submodule)
            ]
        );
    }

    #[test]
    fn a_missing_commit_has_no_changes() {
        let repo = TempRepo::new();
        repo.commit_all();
        let missing = Commit {
            id: "1111111111111111111111111111111111111111".to_owned(),
            short: "1111111".to_owned(),
            subject: String::new(),
            parents: Vec::new(),
            refs: Vec::new(),
        };

        assert!(repo.repo().changes(&missing).is_err());
    }
}
