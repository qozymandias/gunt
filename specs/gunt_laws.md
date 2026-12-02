# gunt laws

Rules that hold for every input. Each is checked by a property test that names its ID, run against real
`git` in a temp repository (`src/git/patch/laws.rs`).

Terms:

- A *selection* is a non-empty set of changed (`+` or `-`) lines of one file's diff on one side: the
  unstaged diff (index to worktree) when staging, the staged diff (HEAD to index) when unstaging.
- A file's *entries* are its `git ls-files --stage -z` records: mode, blob id, stage and path. Never raw
  `.git/index` bytes, which carry cache metadata.
- Scope: text files with at least one hunk, whose diff is not a rename. Their contents are generated with
  CRLF endings, missing final newlines, adjacent hunks, deletion-only hunks, changes already staged, and
  files created or deleted on either side; their paths include names git quotes. Binary files, mode-only and
  type changes, renames, empty files and submodules are file-level only, covered by example tests.

## STAGE-SUBSET

Staging selection S sets the file's index content to the diff's old version with exactly S applied. Walking
the diff in order: context lines stay; a selected `-` line goes and an unselected one stays; a selected `+`
line is added and an unselected one is not. Unstaging S is the mirror on the diff's new version: a selected
`+` line goes and an unselected one stays; a selected `-` line comes back and an unselected one does not.

Only the last line of the result may lack its newline, and only if it lacked one in the diff. A line that
lacked one and no longer ends the file gains it, so diffing the index before and after shows S plus that
line changed.

The file has no entry afterwards only when nothing is left of a file the diff creates or deletes on the
side being changed: every line of a deletion staged, or every line of a creation unstaged.

This holds whatever was already staged.

## STAGE-ALL

Staging every line of every hunk gives the file the same entries as `git add -A -- <path>`. Unstaging every
line gives it the same entries as `git reset -- <path>`. Both hold where the change has no mode change on top:
a line patch carries a mode only when it creates or deletes the file, so otherwise line staging leaves the
index's mode as it was.

## STAGE-ISOLATION

Staging or unstaging a selection never changes the worktree, nor the entries of any other path.

## STAGE-ROUNDTRIP

Staging S and then unstaging the lines S changed restores the file's entries exactly. The lines S changed
are those of the diff between the index before and after (S, plus any line that gained its newline, per
STAGE-SUBSET), selected where the staged diff then shows them, matched by kind, content and newline.

The law does not apply, and the test discards the case (or the generator leaves it out), when the staged diff
cannot show them all: a `-`
line of S that HEAD never had leaves no line to select, nor does a newline gained by a line HEAD never had.
Nor when the file had no index entry while HEAD had one (a staged deletion with an untracked file of the
same name): staging lines makes it a modification, and unstaging lines cannot make it a deletion again.
Nor when the index held an empty file HEAD never had: unstaging every line of a creation removes the entry,
as STAGE-ALL requires, where staging had found an empty one. Nor when a `-` line to put back shares a run of
changed lines with a `+` line that stays: a diff prints each run's `-` lines before its `+` lines, so the
staged diff no longer says where among them the line was.
