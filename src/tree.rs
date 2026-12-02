//! The rows of a file list (the Files list, or an open commit's files): its paths grouped into a tree of
//! directories, or flat.

use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// How the file lists lay out their files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Tree,
    Flat,
}

/// One visible row of a status list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) depth: usize,
    /// A directory's folded chain relative to its parent row, a file's last component, or a flat row's full path.
    pub(crate) name: PathBuf,
    pub(crate) node: Node,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node {
    Dir {
        path: PathBuf,
        fold: Fold,
    },
    /// The index of its file in the list.
    File(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fold {
    Expanded,
    Collapsed,
}

/// What a row shows, independent of where it sits: kept selected across a refresh or a change of view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Key {
    Dir(PathBuf),
    File(PathBuf),
}

impl Row {
    /// `files` being the list the row was built from.
    pub(crate) fn key(&self, files: &[impl AsRef<Path>]) -> Option<Key> {
        match &self.node {
            Node::Dir { path, .. } => Some(Key::Dir(path.clone())),
            Node::File(index) => Some(Key::File(files.get(*index)?.as_ref().to_owned())),
        }
    }
}

impl View {
    /// Tree for flat and flat for tree.
    pub(crate) fn other(self) -> Self {
        match self {
            Self::Tree => Self::Flat,
            Self::Flat => Self::Tree,
        }
    }

    /// `files` as rows, hiding everything under a directory whose full path is in `collapsed`.
    pub(crate) fn rows(self, files: &[impl AsRef<Path>], collapsed: &HashSet<PathBuf>) -> Vec<Row> {
        match self {
            Self::Flat => files
                .iter()
                .enumerate()
                .map(|(index, file)| Row {
                    depth: 0,
                    name: file.as_ref().to_owned(),
                    node: Node::File(index),
                })
                .collect(),
            Self::Tree => {
                let mut root = Dir::default();
                files.iter().enumerate().for_each(|(index, file)| {
                    root.insert(file.as_ref().as_os_str().as_bytes(), index);
                });
                let mut rows = vec![];
                root.push_rows(&PathBuf::new(), 0, collapsed, &mut rows);
                rows
            }
        }
    }
}

/// A directory of the tree, by name bytes so a sibling order is git's byte order.
#[derive(Default)]
struct Dir<'a> {
    dirs: BTreeMap<&'a [u8], Dir<'a>>,
    files: Vec<(&'a [u8], usize)>,
}

impl<'a> Dir<'a> {
    fn insert(&mut self, path: &'a [u8], index: usize) {
        match path.iter().position(|byte| *byte == b'/') {
            Some(slash) => self
                .dirs
                .entry(&path[..slash])
                .or_default()
                .insert(&path[slash + 1..], index),
            None => self.files.push((path, index)),
        }
    }

    /// Appends the rows under this directory, whose full path is `path`, at `depth`.
    fn push_rows(
        &self,
        path: &Path,
        depth: usize,
        collapsed: &HashSet<PathBuf>,
        rows: &mut Vec<Row>,
    ) {
        self.dirs.iter().for_each(|(name, dir)| {
            let mut name = PathBuf::from(OsStr::from_bytes(name));
            let mut dir = dir;
            while dir.files.is_empty()
                && let Some((child, only)) = dir.only_dir()
            {
                name.push(OsStr::from_bytes(child));
                dir = only;
            }
            let full = path.join(&name);
            let fold = match collapsed.contains(&full) {
                true => Fold::Collapsed,
                false => Fold::Expanded,
            };
            rows.push(Row {
                depth,
                name,
                node: Node::Dir {
                    path: full.clone(),
                    fold,
                },
            });
            if fold == Fold::Expanded {
                dir.push_rows(&full, depth + 1, collapsed, rows);
            }
        });
        let mut files = self.files.clone();
        files.sort_by_key(|(name, _)| *name);
        rows.extend(files.into_iter().map(|(name, index)| Row {
            depth,
            name: PathBuf::from(OsStr::from_bytes(name)),
            node: Node::File(index),
        }));
    }

    /// The one subdirectory, when there is exactly one.
    fn only_dir(&self) -> Option<(&'a [u8], &Self)> {
        match self.dirs.len() {
            1 => self.dirs.iter().next().map(|(name, dir)| (*name, dir)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::status::{Change, Entry, File, Object};

    fn entries(paths: &[&[u8]]) -> Vec<File> {
        paths
            .iter()
            .map(|path| {
                let path = PathBuf::from(OsStr::from_bytes(path));
                File {
                    path: path.clone(),
                    staged: None,
                    unstaged: Some(Entry {
                        path,
                        change: Change::Modified,
                        object: Object::File,
                    }),
                }
            })
            .collect()
    }

    /// Each row indented by depth: a directory as `name/`, `+` when collapsed; a file as its name and file index.
    fn outline(view: View, entries: &[File], collapsed: &[&str]) -> Vec<String> {
        let collapsed = collapsed.iter().map(PathBuf::from).collect();
        view.rows(entries, &collapsed)
            .iter()
            .map(|row| {
                let indent = "  ".repeat(row.depth);
                let name = row.name.display();
                match &row.node {
                    Node::Dir { path, fold } => {
                        let mark = match fold {
                            Fold::Expanded => "",
                            Fold::Collapsed => " +",
                        };
                        assert!(path.ends_with(&row.name), "{path:?} vs {:?}", row.name);
                        format!("{indent}{name}/{mark}")
                    }
                    Node::File(index) => format!("{indent}{name} #{index}"),
                }
            })
            .collect()
    }

    fn repo_like() -> Vec<File> {
        entries(&[
            b"README.md",
            b"a/b/c/d.rs",
            b"src/main.rs",
            b"src/ui/mod.rs",
            b"src/ui/view.rs",
            b"src/uix/a.rs",
            b"z.txt",
        ])
    }

    #[test]
    fn directories_come_before_files_and_single_child_chains_share_a_row() {
        let rows = outline(View::Tree, &repo_like(), &[]);

        assert_eq!(
            rows,
            [
                "a/b/c/",
                "  d.rs #1",
                "src/",
                "  ui/",
                "    mod.rs #3",
                "    view.rs #4",
                "  uix/",
                "    a.rs #5",
                "  main.rs #2",
                "README.md #0",
                "z.txt #6",
            ]
        );
    }

    #[test]
    fn files_are_in_byte_order_whatever_order_git_listed_them() {
        let rows = outline(View::Tree, &entries(&[b"d/b", b"d/a", b"d/B"]), &[]);

        assert_eq!(rows, ["d/", "  B #2", "  a #1", "  b #0"]);
    }

    #[test]
    fn a_collapsed_directory_hides_every_row_under_it() {
        let entries = repo_like();

        assert_eq!(
            outline(View::Tree, &entries, &["src"]),
            ["a/b/c/", "  d.rs #1", "src/ +", "README.md #0", "z.txt #6"]
        );
        assert_eq!(
            outline(View::Tree, &entries, &["src/ui", "a/b/c"]),
            [
                "a/b/c/ +",
                "src/",
                "  ui/ +",
                "  uix/",
                "    a.rs #5",
                "  main.rs #2",
                "README.md #0",
                "z.txt #6",
            ]
        );
    }

    #[test]
    fn a_collapsed_path_that_is_not_a_row_hides_nothing() {
        let entries = repo_like();

        assert_eq!(
            outline(View::Tree, &entries, &["a/b", "src/main.rs"]),
            outline(View::Tree, &entries, &[])
        );
    }

    #[test]
    fn a_file_and_a_directory_may_share_a_path() {
        let rows = outline(View::Tree, &entries(&[b"d/p", b"d/p/q", b"e"]), &[]);

        assert_eq!(rows, ["d/", "  p/", "    q #1", "  p #0", "e #2"]);
    }

    #[test]
    fn names_split_on_slash_bytes_whatever_else_they_hold() {
        let entries = entries(&[b"d\xff/f\nx", b"d\xff/g"]);
        let rows = View::Tree.rows(&entries, &HashSet::new());

        let names = rows
            .iter()
            .map(|row| row.name.as_os_str().as_bytes())
            .collect::<Vec<_>>();
        assert_eq!(names, [&b"d\xff"[..], b"f\nx", b"g"]);
    }

    #[test]
    fn flat_rows_are_the_full_paths_in_gits_order_ignoring_collapse() {
        let rows = outline(View::Flat, &entries(&[b"src/b", b"a"]), &["src"]);

        assert_eq!(rows, ["src/b #0", "a #1"]);
    }
}
