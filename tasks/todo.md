# gunt v1 tasks

Plan: `tasks/plan.md`. Every task also clears: `cargo fmt --check`, `cargo clippy --all-targets -- -D
warnings`, `cargo test` (from T3 on).

## Phase 0: Prove the design

### T1: Switch latency spike in real terminals (human-run)

**Description:** A script that starts `nvim --headless --listen` with the user's config, maps `<leader>gg` to
`:detach`, and loops attach/detach in the user's real terminal, measuring proxies for spec criterion 2's end
points. The remote-ui client runs under macOS `script -r`, whose per-chunk timestamps are microsecond
resolution (checked). The gunt-to-nvim proxy runs from the cursor-positioning RPC to the first output chunk
containing the fixture's marker line: it does not prove the whole frame or the final cursor position has
been written, nor include gunt's key handling. The nvim-to-gunt end point is the detach handler to a stand-in
full-screen redraw completing after client exit. `UIEnter` is logged as a diagnostic only. The full criterion
2 measurement stays with T16. macOS only: all three target terminals run there, and perl (shipped with
macOS) parses the binary recording.

**Acceptance criteria:**
- [x] `spikes/switch-latency.sh` runs with only `nvim` >= 0.11, `script`, perl and a POSIX shell
- [x] Frame observation shown to work (inside tmux only, by the author's decision)
- [x] `docs/spikes/switch-latency.md` records median and p90 for both directions (tmux runs)
- [x] Decision recorded: proceed

**Verification:**
- [x] Manual: user ran the script 20 times inside tmux, with and without their config, and pasted the output

**Dependencies:** None
**Files likely touched:** `spikes/switch-latency.sh`, `docs/spikes/switch-latency.md`
**Estimated scope:** S

### T2: Quit override spike

**Description:** Find a mechanism that makes `:q`, `:wq`, `:x`, `ZZ`, `ZQ` on the last window detach rather
than exit the server, without breaking those commands on non-last windows or in the cmdline window.

**Acceptance criteria:**
- [x] Each candidate (cmdline abbreviations, `ZZ`/`ZQ` maps, others found) tested against `--clean` and a
      LazyVim config; results table in `docs/spikes/quit-override.md`
- [x] Chosen mechanism written as Lua, or the restart fallback confirmed as the v1 behaviour
- [x] `:wq` still writes before detaching; `:q` on a modified buffer still refuses as nvim normally would

**Verification:**
- [x] Automated instead of manual: `spikes/quit-override-test.py` drives a real `--remote-ui` client per case

**Dependencies:** None
**Files likely touched:** `spikes/quit-override.lua`, `docs/spikes/quit-override.md`
**Estimated scope:** S

## Checkpoint 0
- [x] T1 decision is "proceed"; T2 mechanism or fallback chosen
- [x] Human review before Phase 1

## Phase 1: Foundation

### T3: Crate scaffold

**Description:** Library crate plus thin binary, dependencies from the spec's Tech Stack, licence files,
`gunt [path]` resolving the repo root via `git rev-parse --show-toplevel`. `Repo` runs every git command with
`--literal-pathspecs`, so a selected path never expands as a glob.

**Acceptance criteria:**
- [x] `cargo build` succeeds; dependencies match the spec's Tech Stack (no others)
- [x] `gunt` outside a repo exits non-zero with `not a git repository: <path>`
- [x] `LICENSE-MIT`, `LICENSE-APACHE` present; `license = "MIT OR Apache-2.0"` in `Cargo.toml`
- [x] No git subcommand newer than git 2.15 (the minimum, checked at startup) is used anywhere (e.g. no `git restore`)

**Verification:**
- [x] `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`
- [x] Manual: `cargo run -- /tmp` errors as above

**Dependencies:** Checkpoint 0
**Files likely touched:** `Cargo.toml`, `src/main.rs`, `src/lib.rs`, `src/git/mod.rs`, licence files
**Estimated scope:** S

### T4: Status parsing

**Description:** `Repo::status()` runs `git status --porcelain=v2 -z --untracked-files=all` and parses it
into staged and unstaged entries.

**Acceptance criteria:**
- [x] Handles modified, added, deleted, renamed/copied (with original path), untracked, unmerged (shown,
      not stageable in v1), type change and submodule entries
- [x] Paths with spaces, newlines and non-UTF-8 bytes round-trip (stored as bytes/`OsString`)
- [x] Fixtures are captured from real `git` by a test helper, not hand-written

**Verification:**
- [x] `cargo test git::status`

**Dependencies:** T3
**Files likely touched:** `src/git/status.rs`, `src/git/mod.rs`, `src/test_support.rs` (in-crate, so unit
tests can use it)
**Estimated scope:** S

### T5: Diff parsing, hunk targets, `hunk_at`

**Description:** Parse `git diff` and `git diff --cached` (`--no-color --no-ext-diff --no-renames -U3`) into
`FileDiff { hunks }` with `Hunk::target` as defined in the spec, and `FileDiff::hunk_at`. A rename entry is
diffed over both its paths with `--find-renames --break-rewrites` instead, so it shows only the edited lines,
and the section naming that exact pair is picked from the output (added in review of T6).
`--ita-invisible-in-index` makes git before 2.19 show intent-to-add paths as new, as status does. Checked
against git 2.15.0 and 2.17.0 built from source: only fixtures fail there (`status.renames` is 2.18+, and a
snapshot holds git's error wording). Untracked files get
an all-added diff from `git diff --no-index -- /dev/null <path>` (exit code 1 means "differs", not failure),
without touching the index.

**Acceptance criteria:**
- [x] Parses binary markers, `\ No newline at end of file`, CRLF, empty files, mode-only changes, and
      untracked text files
- [x] `target`: added-line span; deletion-only (detected from lines, with context) anchors on the next
      surviving line, clamped to the last line (line 1 for empty)
- [x] `hunk_at` edges: inside, before first, between with tie, inside long hunk near the next, EOF deletion

**Verification:**
- [x] `cargo test git::diff`

**Dependencies:** T3
**Files likely touched:** `src/git/diff.rs`
**Estimated scope:** S

## Phase 2: Browse and file staging

### T6: TUI status list and plain diff view

**Description:** ratatui app: unstaged and staged file lists, diff pane for the selected file (no syntax
colour yet), `j`/`k`, `tab` between panes, `r` refresh, `q` quit. Terminal restored on exit and panic.

**Acceptance criteria:**
- [x] Selecting a file shows its diff from the matching pane (unstaged or staged)
- [x] Panic restores the terminal (raw mode off, alternate screen left): `ratatui::run` installs a panic hook that
      calls `restore()` (ratatui 0.30.2 `src/init.rs`); not exercised by a test
- [x] Widget rendering covered by insta snapshots of a `TestBackend` buffer

**Verification:**
- [x] `cargo test ui::`
- [x] Manual: browse a repo with mixed changes

**Dependencies:** T4, T5
**Files likely touched:** `src/app.rs`, `src/ui/mod.rs`, `src/ui/status_view.rs`, `src/ui/diff_view.rs`,
`src/main.rs`
**Estimated scope:** M

### T7: File-level stage/unstage

**Description:** `space` stages or unstages the selected file. Stage: `git add -A -- <path>` (handles
untracked, deleted, binary, mode). Unstage: `git reset -q -- <paths>`, which also works on an unborn HEAD
(git 1.8.2+, commit 166ec2e), so no `update-index` fallback. A staged rename unstages both its original and
destination paths. A merge conflict is refused with a message; resolving it is left to the user's tools.

**Acceptance criteria:**
- [x] Works for modified, untracked, deleted, renamed (both index entries restored), binary and mode-only
      files, and on an unborn HEAD after the staged file was edited again
- [x] Worktree never changes; a file literally named `*.rs` stages alone, not every `.rs` file (tests)
- [x] git failures shown in the status line with git's stderr, never swallowed

**Verification:**
- [x] `cargo test --lib git::stage app::` (temp repos, real git; in-module so they share `test_support`)
- [x] Manual: stage and unstage in tmux

**Dependencies:** T6
**Files likely touched:** `src/git/stage.rs`, `src/git/mod.rs`, `src/app.rs`, `src/test_support.rs`
**Estimated scope:** S

## Checkpoint 1
- [x] All checks clean; stories 1 and 3 (file level) pass manually
- [ ] Human review

## Phase 3: The nvim loop

### T8: nvim server lifecycle

**Description:** `Server` checks `nvim --version` >= 0.11, spawns `nvim --embed --headless` in the
background, loads `gunt.lua`, waits for `v:vim_did_enter` when first needed, puts a timeout on every request
gunt blocks on, stops on exit, and runs the modified-buffer prompt before a normal quit. Closing the RPC pipe
ends nvim, so panic and signals need no handler. Until T9, "return" in the prompt only dismisses it.

**Acceptance criteria:**
- [x] nvim < 0.11 or missing: clear error and non-zero exit
- [x] No nvim process left after quit, panic, SIGTERM or SIGKILL (integration test kills gunt)
- [x] Quit with a modified buffer offers return / write all / discard; nothing is stopped until chosen
- [ ] gunt draws before nvim finishes starting; a quit before then stops nvim without asking (built, not
  tested: needs a deliberately slow nvim startup)

**Verification:**
- [x] `cargo test --test server` (uses `Config::Clean`, i.e. `nvim --clean -n`)

**Dependencies:** T6
**Files likely touched:** `src/nvim/mod.rs`, `src/nvim/gunt.lua`, `src/app.rs`, `tests/server.rs`
**Estimated scope:** M

### T9: `e` and return round trip (unstaged pane)

**Description:** `src/switch.rs`: on `e` in the unstaged pane, edit the file at the hunk target in the
server, hand the terminal to `nvim --remote-ui`, map `<leader>gg` to `:detach` (one-time notice if it
overrode a mapping), apply T2's quit mechanism, and on return select `hunk_at` for nvim's cursor line.

**Acceptance criteria:**
- [x] Cursor lands on the hunk target; returning selects the containing or nearest hunk (superseded: `e` now
  opens the file as `nvim <file>` does and places no cursor; the return selection stands)
- [x] Deleted file: `e` refused with the spec's message
- [x] Server death between switches triggers the visible `nvim restarted - LSP cold` path

**Verification:**
- [x] `cargo test switch::` (target and selection logic)
- [x] Manual: stories 4 and 5 with a real config (tmux 3.8, nvim 0.12.4: `e` onto the second hunk, `<leader>gg`
  and `:q` back, stale modified swap dialog shown in the UI; restart notice after SIGKILL checked with `--clean`)

Hunks are selected in the diff pane: `enter` moves the keys there, `j`/`k` pick a hunk, `esc` goes back.

**Dependencies:** T2, T5, T8
**Files likely touched:** `src/switch.rs`, `src/nvim/gunt.lua`, `src/app.rs`
**Estimated scope:** M

### T10: Staged-pane and dirty-buffer mapping

**Description:** Staged hunk targets map index -> worktree through the unstaged diff; modified buffers map
disk <-> buffer via `vim.text.diff or vim.diff` (`result_type = 'indices'`); return selection follows the
spec's originating-pane order. The `e` direction (index -> worktree, disk -> buffer) was removed with the
cursor placement; the return direction (buffer -> disk, worktree -> index) stays.

**Acceptance criteria:**
- [x] Staged change at line 20 with 10 unstaged lines inserted above lands on line 30 (superseded: `e` places
  no cursor)
- [x] Unsaved inserted lines in nvim do not shift the selected hunk; `unsaved changes` notice shown
- [x] Returning from a staged hunk with the cursor still inside it reselects that staged hunk

**Verification:**
- [x] `cargo test --lib git::diff switch:: nvim::` (the dirty-buffer tests are in `src/nvim/mod.rs`, which owns
  the test UI, rather than `tests/dirty_buffer.rs`)
- [x] Manual (tmux 3.8, nvim 0.12.4, user config): staged `e` lands on worktree line 30; unsaved lines above
  and `<leader>gg` show the notice with the staged pane kept; `e` again lands below the unsaved lines (the `e`
  landing parts are superseded: `e` places no cursor)

**Dependencies:** T9
**Files likely touched:** `src/switch.rs`, `src/git/diff.rs`, `src/nvim/gunt.lua`, `tests/dirty_buffer.rs`
**Estimated scope:** M

### T11: Hunk extmarks (removed)

Built, then removed at the user's request: the gunt view owns everything git, and nvim stays as plain as
`nvim <file>`. gunt puts no signs, highlights or virtual lines in nvim, and `e` places no cursor.

## Checkpoint 2
- [ ] Stories 4 and 5 pass manually with a real config; no leaks after quit, panic, SIGTERM
- [ ] Human review

## Phase 4: Highlighting

### T12: Highlight engine with the RGB-UI oracle

**Description:** Lua loads a snapshot into a scratch buffer (`vim.filetype.match { buf, filename }`),
collects treesitter captures including injections, composes them by priority, returns spans. Integration
test compares against an RGB test UI's `grid_line`/`hl_attr_define` cells.

**Acceptance criteria:**
- [x] Spans equal nvim's rendered cells for Lua and Markdown-with-fenced-Lua fixtures
- [x] Shebang-only script gets its filetype from contents
- [x] No parser: returns no spans and reports `no highlighter`

**Verification:**
- [x] `cargo test --test highlight`

**Dependencies:** T8
**Files likely touched:** `src/nvim/highlight.rs`, `src/nvim/gunt.lua`, `tests/highlight.rs`,
`tests/support/rgb_ui.rs`
**Estimated scope:** M

### T13: Highlighted diff view with overlay

**Description:** Diff pane requests spans for both sides' snapshots (per the spec's snapshot table),
overlays DiffAdd/DiffDelete backgrounds, caches per (path, snapshot contents), shows `no highlighter` in
the title.

**Acceptance criteria:**
- [x] Overlay replaces background only; foreground and attributes kept
- [x] Unstaged diff highlights the disk file, not a modified buffer
- [x] Re-selecting an unchanged file does not re-request spans; identical content in `.lua` and `.txt`
      files gets separate cache entries
- [x] Unset colours resolve against `Normal`, and `reverse` swaps the resolved colours, as nvim draws them
- [x] Composes with T15's line selection: the range takes `Visual`'s background and the cursor line's sign is
      reversed, over the DiffAdd/DiffDelete overlay

**Verification:**
- [x] `cargo test paint:: ui::`
- [ ] Manual check against nvim with 3 colourschemes

**Dependencies:** T6, T12
**Files touched:** `src/paint.rs`, `src/ui/diff_view.rs`, `src/nvim/highlight.rs`, `src/nvim/mod.rs`,
`src/app.rs`, `src/switch.rs`, `src/diff_load.rs`, `src/git/mod.rs`
**Estimated scope:** M

## Phase 5: Hunk and line staging

### T14: Patch generator and staging laws

**Description:** Given a `FileDiff` and a line selection, build a patch for `git apply --cached` (stage) or
`--cached --reverse` (unstage). Write `specs/gunt_laws.md` and proptest laws `STAGE-ROUNDTRIP`,
`STAGE-ALL`, `STAGE-ISOLATION`, `STAGE-SUBSET` per the spec.

**Acceptance criteria:**
- [x] All four laws pass; 64 cases each by default (under a minute), `PROPTEST_CASES` to search further.
      Generators cover no-newline, CRLF, adjacent and split hunks, deletion-only hunks, pre-staged changes,
      new and deleted files, and paths git quotes
- [x] Binary, mode-only, empty-file and submodule entries rejected for line staging with a message
- [x] Shrunk failures kept as regression files
- [x] Hunk starts pinned by an example among repeated lines, which the laws' unique lines cannot reach

**Verification:**
- [x] `cargo test git::patch`

**Dependencies:** T5
**Files touched:** `src/git/patch.rs`, `src/git/patch/laws.rs`, `specs/gunt_laws.md`, `src/git/mod.rs`
(`CommandExt::feed`), `src/test_support.rs`
**Estimated scope:** M

### T15: Hunk and line staging UI

**Description:** In the diff pane: `space` on a hunk stages/unstages it; `v` starts a line selection,
`space` applies it. Uses T14 only.

**Acceptance criteria:**
- [x] Hunk and line staging in both panes, selection preserved sensibly after refresh (the hunk index is
      kept, clamped; a reload returns line mode to hunk mode)
- [x] Line staging refused on binary/mode-only entries with the T14 message (such entries have no hunks to
      select, so the reachable refusal, a rename, is tested)

**Verification:**
- [x] `cargo test app::` and `cargo test ui::` (snapshots)
- [ ] Manual story 3

**Dependencies:** T13, T14 (T13 waived: built before it by choice; T13 fits around the selection style)
**Files touched:** `src/ui/diff_view.rs`, `src/ui/mod.rs`, `src/app.rs`
**Estimated scope:** S

## Checkpoint 3
- [ ] Laws green; stories 2 and 3 pass manually
- [ ] Human review

## Phase 5b: Terminal pane (SPEC "Terminal pane", story 6, criterion 8)

### T19: Shell on a pty

**Description:** Vet and add `portable-pty`, `vt100` and `tui-term`. `src/terminal.rs`: start a login shell
(`$SHELL` if executable, else the passwd shell) on a pty in the repo root with `TERM=xterm-256color`; a reader
thread feeds a `vt100::Parser` and flags new output; write bytes, resize, report exit status, kill and reap.

**Acceptance criteria:**
- [x] Output from the shell lands on the parsed screen with nothing reading it from the main thread
- [x] A resize is seen by the shell (`stty size`)
- [x] An exited shell reports its status; dropping the shell leaves no process

**Verification:**
- [x] `cargo test terminal` against a real pty running `/bin/sh`

**Dependencies:** None
**Files likely touched:** `Cargo.toml`, `src/terminal.rs`, `src/lib.rs`
**Estimated scope:** S

### T20: Pane, focus cycle and redraw on output

**Description:** Bottom strip a third of the height (at least 3 rows) rendered with `tui-term`. Tab cycles
Unstaged -> Staged -> Terminal, BackTab reverses. The event loop polls with a 16ms timeout and draws after any
event or new pty output, resizing the pty to the pane. Shell started in `App::new`.

**Acceptance criteria:**
- [x] Focus cycle and gunt keys on the focused-but-not-entered terminal (`q`, `e` on the last list file)
- [x] Output appears without a key press; resizing gunt resizes the shell

**Verification:**
- [x] `cargo test app`, live tmux check

**Dependencies:** T19
**Files likely touched:** `src/app.rs`, `src/ui/mod.rs`, `src/ui/terminal_view.rs`, `src/main.rs`
**Estimated scope:** M

### T21: Input mode

**Description:** Enter on the focused terminal enters input mode; keys are encoded as xterm sends them and
written to the pty. Esc Esc within 300ms leaves; a single Esc is held until the next key or the deadline.
Leaving refreshes status and diff. Status line hint; cursor shown only in input mode.

**Acceptance criteria:**
- [x] `q`, Tab, Ctrl-c and a single Esc reach the shell; Esc Esc leaves and refreshes
- [x] Encoding matches xterm for chars, Ctrl, Alt, Enter, Backspace, arrows (normal and application mode),
      Home/End, PgUp/PgDn, Delete, F1-F12

**Verification:**
- [x] `cargo test app terminal`, live tmux check of Esc Esc (spec: UNVERIFIED that tmux keeps a quick pair apart)

**Dependencies:** T20
**Files likely touched:** `src/app.rs`, `src/terminal.rs`, `src/ui/mod.rs`
**Estimated scope:** M

### T22: Shell lifecycle

**Description:** Shell exit shows `shell exited (<status>) - Enter to restart` and Enter restarts. Quit kills
and reaps the shell. The shell and its output survive an `e` round trip.

**Acceptance criteria:**
- [x] Spec criterion 8 walked through live in tmux, including SIGKILL of gunt leaving no shell
- [x] Switch latency (criterion 2) re-measured with the shell running

**Verification:**
- [x] `cargo test`, live tmux walk-through, switch latency timed black-box in tmux (the spike times a stand-in,
  not gunt, so it cannot show the shell's cost)

**Dependencies:** T21
**Files likely touched:** `src/app.rs`, `src/terminal.rs`, `src/ui/terminal_view.rs`
**Estimated scope:** S

## Phase 5c: LSP status (SPEC "LSP status", story 7)

### T23: LSP progress in the status line

**Description:** nvim pushes the server's LSP clients and their `$/progress` tasks to gunt, which shows them at
the right end of the status line and redraws when they change.

**Acceptance criteria:**
- [x] A client's task is shown from `begin` through `report` to `end`, then `<name> ready`
- [x] A `report` without a message or percentage keeps the previous one
- [x] Several tasks show the last begun and count the rest; a stopped client is no longer listed
- [x] A restarted server clears the display
- [x] Never calls `vim.lsp.status()`
- [x] Checked live with rust-analyzer under the user's config

**Verification:**
- [x] `cargo test` (a fake in-process LSP client drives the nvim side), status line snapshots, live run

**Dependencies:** T8
**Files likely touched:** `src/nvim/gunt.lua`, `src/nvim/mod.rs`, `src/nvim/lsp.rs`, `src/app.rs`, `src/ui/mod.rs`
**Estimated scope:** S

### T24: Warm the LSP at launch

**Description:** Once the server has started, gunt has it load the first changed file of each filetype, unlisted
and unshown, so the user's config starts that LSP client before any `e` (SPEC "LSP warm-up").

**Acceptance criteria:**
- [x] Only the first readable file of each filetype loads, and its LSP client starts without an `e`
- [x] A file with another nvim's swap file is left unloaded, so `e` still shows the swap dialog
- [x] A cursor set by `BufReadPost` while warming is where `e` opens the file
- [x] A loading error is shown at the next UI attach, and the next file is tried
- [x] Asked once per server
- [x] Checked live with rust-analyzer under the user's config

**Verification:**
- [x] `cargo test` (fake LSP client enabled for a filetype; a second nvim holding a swap file)

**Dependencies:** T23
**Files likely touched:** `src/nvim/gunt.lua`, `src/nvim/mod.rs`, `src/app.rs`
**Estimated scope:** S

## Phase 5d: Log pane (SPEC "Log pane", story 8)

### T25: Log list

**Description:** A third left-column list showing `HEAD`'s commits, paged 200 at a time from a pinned commit
id, in the Tab cycle, re-read on every status refresh keeping the selected commit.

**Acceptance criteria:**
- [x] Rows in `git log` order (abbreviated hash, subject); the next page loads near the end, with no duplicate
  or missing commit even when `HEAD` moves between pages
- [x] Tab cycles Unstaged -> Staged -> Log -> Terminal; an empty repo shows `no commits yet`
- [x] A refresh after a new commit keeps the selected commit selected, past the first page too; a commit gone
  from the history selects the top row

**Verification:**
- [x] `cargo test` (temp repos with real `git`), list snapshot; live run with Checkpoint 5d

**Dependencies:** None
**Files likely touched:** `src/git/log.rs`, `src/git/mod.rs`, `src/app.rs`, `src/ui/mod.rs`, `src/ui/log_view.rs`
**Estimated scope:** M

### T26: A commit's files and their diffs

**Description:** Enter on a commit lists its changed files against its first parent (empty tree for a root);
selecting one shows its diff in the diff pane with the usual hunk keys; Esc returns to the commit.

**Acceptance criteria:**
- [x] Root, rename, deletion and merge commits list the files `git show --first-parent` (`-m`) lists
- [x] Each file's diff matches git's patch hunk for hunk, a rename next to a new `a/c` included
- [x] Esc returns to the same commit; a refresh that loses the commit closes its files; staging keys inert

**Verification:**
- [x] `cargo test`; live run with Checkpoint 5d

**Dependencies:** T25
**Files likely touched:** `src/git/log.rs`, `src/git/diff.rs`, `src/app.rs`, `src/ui/mod.rs`, `src/ui/log_view.rs`
**Estimated scope:** M

### T27: `e` from a commit file

**Description:** `e` on a commit file opens the worktree file at the first line of the selected hunk's target,
clamped to the buffer; with no hunk it opens as `e` does elsewhere. The return keeps the commit file and hunk.

**Acceptance criteria:**
- [x] The cursor lands on the hunk's line, clamped when the file has since shrunk
- [x] A file gone from the worktree is refused; no hunk opens without a cursor
- [x] Back from nvim the same commit file and hunk are selected; `e` on a commit row says to press Enter

**Verification:**
- [x] `cargo test` (headless nvim with the test UI), live run

**Dependencies:** T26
**Files likely touched:** `src/app.rs`, `src/switch.rs`, `src/nvim/mod.rs`, `src/nvim/gunt.lua`
**Estimated scope:** S

## Phase 5e: File tree (SPEC "File tree", story 9, criterion 10)

### T28: Tree rows

**Description:** A pure model that turns a status list's entries, a set of collapsed directory paths and the
view (tree or flat) into the visible rows: directories before files, git's byte order within each, single-child
directory chains folded, collapsed directories hiding their descendants. Each row knows its depth, label and
whether it is a directory or which entry it is.

**Acceptance criteria:**
- [x] Nested, sibling and single-child directories (`src/ui` beside `src/uix`, root-level files) produce the
      spec's rows and depths; flat view gives today's rows
- [x] A collapsed directory hides every row under it; a collapsed path that is no longer a row is ignored
- [x] Non-UTF-8 and newline-bearing names split on `/` bytes and render sanitised

**Verification:**
- [x] `cargo test --lib tree`

**Dependencies:** None
**Files likely touched:** `src/tree.rs`, `src/lib.rs`
**Estimated scope:** S

### T29: Tree selection, collapse and flat toggle in the app

**Description:** The Unstaged and Staged lists draw T28's rows and select rows instead of entries. Enter on a
directory collapses or expands it; `` ` `` toggles tree and flat for both lists. A refresh keeps the selected row,
the return from nvim expands the selected file's collapsed ancestors, and `e` or `space` on a directory are
refused or inert until T31.

**Acceptance criteria:**
- [x] File rows behave exactly as before (diff, hunk keys, `space`, `e`, return from nvim)
- [x] Enter collapses and expands; the collapse and the selected row survive `r`
- [x] `` ` `` keeps the selected file, and turns a selected directory into its first file
- [x] `e` on a directory, also from the terminal pane, says `<dir>/ is a directory - select a file`

**Verification:**
- [x] `cargo test --lib` (temp repos with real `git`), list snapshots; live run

**Dependencies:** T28
**Files likely touched:** `src/app.rs`, `src/switch.rs`, `src/ui/status_view.rs`, `src/ui/mod.rs`
**Estimated scope:** M

## Phase 5f: One Files list (SPEC "Files list", story 1, criterion 11)

### T32: Status as files, and file staging with isolated pathspecs

**Description:** `Status` gains `files: Vec<File>`, one per path in git's record order, each with an optional
staged and unstaged `Entry`; a staged deletion and an untracked record of one path coalesce. `Repo::stage_file`
runs `git add -A` over the file's path, `Repo::unstage_file` `git reset -q` over its index paths, each path as
`:(literal)<path>` plus `:(exclude,literal)<path>/`, from a git command without `--literal-pathspecs`. The old
`staged`/`unstaged` fields stay until T33 moves the app over.

**Acceptance criteria:**
- [x] `MM`, staged rename then edited, untracked, conflicted and `git rm --cached` paths each give one `File`
      with the right sides, in git's order
- [x] Staging a deleted `d/p` leaves an untracked `d/p/q` untracked; staging an edited staged rename succeeds
- [x] Unstaging a staged `src/p` leaves a staged rename of `HEAD`'s `src/p/q` staged; a glob-named file and a
      conflict behave as before

**Verification:**
- [x] `cargo test --lib git::` (temp repos with real `git`)

**Dependencies:** None
**Files likely touched:** `src/git/status.rs`, `src/git/stage.rs`, `src/git/mod.rs`
**Estimated scope:** S

### T33: One Files list in the app

**Description:** The Unstaged and Staged lists become one Files list over `status.files`: one `FileList`, a
single Files focus, Tab cycling Files -> Log -> Terminal, the left column split two thirds and one third. Rows
show the two-character code (staged letter green, unstaged red, `??` and conflicts red) and a green or red name;
directory names are green when nothing under them is unstaged. `space` stages a file in full when anything is
unstaged, else unstages it. `e` and the return from nvim select the file's one row. The diff pane shows the
unstaged diff when there is one, else the staged one, until T34. The old `Status` fields and `Entry` staging go.

**Acceptance criteria:**
- [x] Each kind of file shows one row with the spec's code and colours (snapshot); fully staging turns it green
- [x] `space` on a partly staged file stages it in full; again, unstages it
- [x] Tab cycles Files -> Log -> Terminal -> Files; collapse, flat toggle and selection survive `r` as before

**Verification:**
- [x] `cargo test --lib`, snapshots reviewed; clippy

**Dependencies:** T32
**Files likely touched:** `src/app.rs`, `src/tree.rs`, `src/switch.rs`, `src/ui/mod.rs`, `src/ui/status_view.rs`
**Estimated scope:** M

### T34: Stacked diff of a partly staged file

**Description:** The diff pane holds one section per side the file changed on, each read and failing alone,
titled `Unstaged: `, `Staged: ` or `Unstaged + Staged: ` with `unstaged` and `staged` header rows when there are
two. A hunk index runs across sections; j/k and scrolling cross them. The return from nvim picks a hunk in the
spec's order: containing in unstaged, containing in staged (line mapped), nearest in unstaged, nearest in staged.

**Acceptance criteria:**
- [x] A partly staged file's rows are a header, its unstaged diff, a header, its staged diff (snapshot); one
      side failing leaves the other shown
- [x] j from the last unstaged hunk selects the first staged hunk and scrolls to it
- [x] Returning from nvim on a line in a staged-only hunk of a partly staged file selects that hunk

**Verification:**
- [x] `cargo test --lib`, snapshots reviewed; live walk-through for Checkpoint 5f

**Dependencies:** T33
**Files likely touched:** `src/app.rs`, `src/switch.rs`, `src/ui/diff_view.rs`
**Estimated scope:** M

### T35: Exact-path unstaging, and refusing an untracked nested repository

**Description:** `Repo::unstage_file` reads HEAD's entries for the file's index paths with `git ls-tree`, keeping
only blobs and gitlinks at exactly those paths, and writes them with one `git update-index`: `--cacheinfo` for
each HEAD entry, `--force-remove` for each path HEAD lacks. No pathspecs, so nothing under a directory of the
same name is touched, a submodule unstages like a file, and a rename `d/f` to `d` unstages in one index write.
`Repo::stage_file` refuses an untracked nested repository (`?? sub/`), naming `git submodule add`, instead of
silently doing nothing.

**Acceptance criteria:**
- [x] Every existing unstage test still passes (each kind, renames, nested rename, unborn HEAD, rename out of a
      directory of the file's name, magic names, symlink, submodule)
- [x] Unstaging a new submodule at `src/p` leaves a staged rename out of `src/p/q` staged
- [x] Unstaging a rename `d/e/g` to `d` leaves a staged deletion of `d/f` staged
- [x] Space on an untracked nested repository fails with a message naming `git submodule add`, index unchanged

**Verification:**
- [x] `cargo test --lib git::stage`; full suite, clippy

**Dependencies:** T32
**Files likely touched:** `src/git/stage.rs`, `src/git/log.rs`
**Estimated scope:** S

## Checkpoint 5f
- [x] Criterion 11 passes live
- [ ] Human review

## Phase 5e (continued): File tree on the Files list

### T30: Directory diff

**Description:** With a directory selected, the diff pane shows each file under it in tree order, with a header
row (its two-character code and path), its diff as selecting that file shows it (both sections for a partly
staged file), or its error. One `--no-renames` diff of the directory per side, split with `parse_path`, plus
per-file calls for renames and untracked files. Single-file diffs switch to `parse_path`.

**Acceptance criteria:**
- [x] A directory's rows equal its files' diffs concatenated, for modified, deleted, untracked, renamed-in,
      partly staged, binary and no-newline files
- [x] A deleted `d/p` beside a new `d/p/q` shows both files' diffs, alone and in the directory
- [x] Time to show a directory of 300 untracked files is measured and reported (spec Open Question 5): about
      2.7s, serial; 300 modified files about 140ms

**Verification:**
- [x] `cargo test` (temp repos with real `git`), diff snapshot

**Dependencies:** T34
**Files likely touched:** `src/git/diff.rs`, `src/app.rs`, `src/ui/diff_view.rs`
**Estimated scope:** M

### T38: Lazy untracked diffs in a directory diff

**Description:** A directory diff reads an untracked file's diff only once its header row scrolls into the
diff pane, so a directory of many untracked files opens without blocking (spec Open Question 5). Until then
the file shows its header and a one-row placeholder. Modified, staged and renamed files keep the one diff
per side from T30.

**Acceptance criteria:**
- [ ] Opening a directory of 300 untracked files reads only the diffs whose headers are visible; measured and
      reported against T30's 2.7s
- [ ] Scrolling down reads the newly visible files' diffs; rows then equal T30's for the same directory
- [ ] An unreadable untracked file shows its error once read, as selecting it does

**Verification:**
- [ ] `cargo test` (temp repos with real `git`), diff snapshot of a partly loaded directory

**Dependencies:** T30
**Files likely touched:** `src/app.rs`, `src/ui/diff_view.rs`
**Estimated scope:** M

### T31: Stage and unstage a directory

**Description:** `space` on a directory decides once: when any file under it has an unstaged change, one
`git add -A` over every file's staging pathspecs, fed on stdin; otherwise one `git update-index --index-info`
over every file's index paths (T35's). Refused with the first conflicted path when one is unmerged.
Raised the minimum git to 2.25 for `git add --pathspec-from-file`, since a directory's pathspecs can exceed
ARG_MAX. Found and fixed on the way: status in normal untracked mode left out untracked files under a path
whose file has an unstaged deletion (`d/p/q` under a deleted `d/p`), so staging `d` missed them.

**Acceptance criteria:**
- [x] With an unstaged file under it, the index equals `git add -A` of every file under it (a fully staged
      file stays staged); with none, the unstaging of every file under it
- [x] `src/uix` beside `src/ui`, and a rename out of the directory, are untouched
- [x] A conflict under the directory changes nothing and names the path

**Verification:**
- [ ] `cargo test` (temp repos with real `git`) done; live run with Checkpoint 5e pending

**Dependencies:** T32, T33
**Files likely touched:** `src/git/stage.rs`, `src/app.rs`
**Estimated scope:** S

## Checkpoint 5e
- [ ] Story 9 and criterion 10 pass live
- [ ] Human review

## Phase 6: Measure and ship

### T36: Opt-in tracing and release profiling

**Description:** Vet and add `tracing`, `tracing-subscriber` and `tracing-chrome`. With `GUNT_TRACE` naming a
directory, each run writes `gunt-<secs>-<pid>.json` there: a Chrome-format trace of spans around every git
command (by subcommand), each nvim Lua call, key handling, drawing, refresh and diff loads, and each stage of a
switch to nvim and back. gunt prints the trace's path on exit. Unset, nothing is recorded. The release profile
keeps line tables so samply can name functions.

**Acceptance criteria:**
- [x] A trace records each git command as a `git` span with its subcommand, and the file is closed with `]`
- [x] A `GUNT_TRACE` that names a file fails to start, naming the directory
- [x] Keys typed into the shell pane are not recorded, and nor is anything dependencies log (nvim RPC payloads)
- [x] A live release run writes a trace with git, draw, key and nvim Lua spans, and prints its path

**Verification:**
- [x] `cargo test --lib trace`; full suite, clippy; live run under `GUNT_TRACE`

**Dependencies:** None
**Files likely touched:** `Cargo.toml`, `src/trace.rs`, `src/main.rs`, `src/app.rs`, `src/switch.rs`,
`src/nvim/mod.rs`, `src/git/*.rs`
**Estimated scope:** S

### T37: Faster status and staging, from a real trace

**Description:** A trace of daily use in a 10k-file repo showed `git status -uall` at ~300ms per refresh. That
mode bypasses git's untracked cache, which is kept in normal mode. Read status in normal mode, expand
untracked directories with one `ls-files`, and stop `space` re-reading the log. Background refresh is
deferred until a new trace shows it is needed.

**Acceptance criteria:**
- [x] The status gunt reads equals `git status -uall`'s, including ignored, nested, empty, odd-named and
  nested-repo entries
- [x] Any number of untracked directories is listed without exceeding the argument limit
- [x] `space` runs `add`/`reset` and `status`, but not `log` or `rev-parse`
- [x] Measured on the 10k-file repo with fsmonitor and the untracked cache: status ~300ms to ~30ms

**Verification:**
- [x] `cargo test`, clippy; equivalence test mutation-checked; timings on an APFS clone of the repo

**Dependencies:** T36
**Files likely touched:** `src/git/status.rs`, `src/app.rs`
**Estimated scope:** S

### T39: Saved index stat data and an unmoved log, from a real trace

**Description:** A trace of 840s of daily use showed status at 117ms median (2.1s peak) and the log re-read on
every return from nvim (14-292ms) although HEAD had not moved. `GIT_OPTIONAL_LOCKS=0` kept status from saving
refreshed stat data, so every status rehashed files touched but unchanged. A full refresh now lets status save
it; the log is kept while HEAD is unmoved. Each pane's render gets a span, to attribute 20-88ms draws.

**Acceptance criteria:**
- [x] After `r`, `git diff-files` lists no file whose content is unchanged
- [x] `r` with HEAD unmoved runs no `git log`
- [x] Measured: 3,000 touched files, status ~330ms before, ~16ms after one saving refresh

**Verification:**
- [x] `cargo test`, clippy; both tests seen failing first

**Dependencies:** T37
**Files likely touched:** `src/git/mod.rs`, `src/git/status.rs`, `src/git/log.rs`, `src/app.rs`, `src/ui/*.rs`
**Estimated scope:** S

### T40: A busy nvim delays a switch instead of failing it

**Description:** Two traces showed nvim's main loop blocked for 15-44s; each `e` then failed after the 5s request
timeout, and the user retried until one got through. Getting nvim ready for a UI (startup, set-up,
`prepare_attach`) now has no deadline: the status line says nvim is busy, the switch happens once nvim answers,
and Esc or Ctrl-C cancels. A set-up that ran after its switch was cancelled is not reported as the user's mapping.

**Acceptance criteria:**
- [x] nvim busy for longer than the request timeout still gets the attach, once it answers
- [x] Esc while waiting returns to gunt, saying nvim is still busy (terminal glue in `switch.rs`; no unit test, as
  it needs a real terminal's events)
- [x] Repeating set-up does not report gunt's own `<leader>gg` as the user's

**Verification:**
- [x] `cargo test`, clippy; each test seen failing first

**Dependencies:** T39
**Files likely touched:** `src/nvim/mod.rs`, `src/nvim/gunt.lua`, `src/switch.rs`
**Estimated scope:** M

### T41: nvim stalls in the trace, with the autocmds that ran in them

**Description:** The traces show nvim not answering but not why. With tracing on, gunt's nvim schedules a check
every 100ms and measures the gap between checks (a uv timer stops with the main loop, so lateness of one callback
would miss a block); a gap 200ms or more over the interval is sent to gunt and recorded as an `nvim_stall` trace
event naming the delay and the autocmd events (with their match) that fired since the last check. Off when not
tracing.

**Acceptance criteria:**
- [x] A 400ms block in nvim that loads a file is recorded with its duration and the file's `BufReadPost`
- [x] Nothing is started in nvim when tracing is off

**Verification:**
- [x] `cargo test`, clippy; test seen failing first (the off test by mutation)

**Dependencies:** T40
**Files likely touched:** `src/nvim/mod.rs`, `src/nvim/gunt.lua`
**Estimated scope:** S

### T42: Diffs load in the background, dropping selections already left

**Description:** Under load each `git diff` took 100-700ms, and `j`/`k` waited on it. Diffs are now read on a
worker thread: the list moves at once, a result for a selection already left is dropped, and the worker skips to
the newest request. What needs the hunks (Enter, hunk keys, `e` at a commit's hunk, resuming at nvim's cursor)
waits for the newest diff first. The pane says when its diff is still loading.

**Acceptance criteria:**
- [x] `j` returns before the diff is read; the diff shown is always the selected row's once loaded
- [x] A result for a selection already left is never shown
- [x] Resuming from nvim still selects the hunk at nvim's cursor

**Verification:**
- [x] `cargo test`, clippy; tests seen failing first; a trace shows `handle_at` free of `git diff`

**Dependencies:** T40
**Files likely touched:** `src/app.rs`, `src/switch.rs`, `src/ui/diff_view.rs`, `src/git/mod.rs`
**Estimated scope:** M

### T43: Terminal pane scrollback

**Description:** The terminal pane kept no history, so output that scrolled off was lost. It now keeps 2,000
rows; with the pane focused, `^u`/`^d` move half a pane through them, and the title shows how far up the view
is. Typing, or entering input mode, returns to the bottom. Keyboard only: capturing the mouse for the wheel
would take native text selection away.

**Acceptance criteria:**
- [x] `^u`/`^d` on the focused terminal scroll its history, not the diff, stopping at either end
- [x] The title shows `[<n> up]` while scrolled
- [x] Entering input mode or sending a key returns the view to the bottom

**Verification:**
- [x] `cargo test terminal`, clippy; tests seen failing first, the snap-to-bottom ones by mutation

**Dependencies:** T20
**Files touched:** `src/terminal.rs`, `src/app.rs`, `src/ui/mod.rs`, `src/ui/terminal_view.rs`
**Estimated scope:** S

### T16: Latency harness and switch timing log

**Description:** Vet and add `portable-pty` and `vt100` (dev). Harness runs gunt in a pty, answers terminal
queries (DA1, OSC 10/11, DECRQM), drives `e` and `<leader>gg`, timestamps the first frame per spec criterion
2. `GUNT_LOG=switch` writes diagnostic timings including `UIEnter` and LSP client ids.

**Acceptance criteria:**
- [ ] Harness numbers within 20ms of T1's real-terminal numbers for the same machine
- [ ] Median of 20 warm switches reported per direction
- [ ] Timing log records client name, root and id per switch (criterion 3)

**Verification:**
- [ ] `cargo test --test latency -- --ignored` (needs nvim; not in default test run)

**Dependencies:** T9
**Files likely touched:** `Cargo.toml`, `tests/latency.rs`, `src/switch.rs`
**Estimated scope:** M

### T17: CI

**Description:** GitHub Actions on macOS and Ubuntu with nvim 0.11 and stable: fmt, clippy, tests, laws at
256 cases.

**Acceptance criteria:**
- [ ] Workflow green on both OSes and both nvim versions
- [ ] Law failures upload the proptest regression file as an artefact

**Verification:**
- [ ] Workflow run on a draft PR

**Dependencies:** T15
**Files likely touched:** `.github/workflows/ci.yml`
**Estimated scope:** S

### T18: Release walk-through

**Description:** Run every spec success criterion on macOS and Linux with nvim 0.11 and a LazyVim config;
record results and timings in `docs/release/v1.md`; README with install and keys.

**Acceptance criteria:**
- [ ] Every success criterion marked met with evidence, or listed as unmet
- [ ] README documents keys, nvim >= 0.11, the `<leader>gg` override, the `User GuntEdit` event for config that
  acts at `VimEnter`, and known limits

**Verification:**
- [ ] Manual, recorded in `docs/release/v1.md`

**Dependencies:** T16, T17
**Files likely touched:** `docs/release/v1.md`, `README.md`
**Estimated scope:** S

## Backlog

### T44: jj backend (parked)

**Description:** One gunt with a VCS trait; jj is picked when `.jj` exists, and the git layer (`src/git/`, ~6.4k
lines, used directly by 11 modules) moves behind the trait. jj has no index: the working copy is `@`, so
staging becomes moving hunks from `@` to `@-`. Commit cannot be `jj commit`, which acts on `@` (the unstaged
remainder); it must describe the staged change and open an empty one for the next staging, leaving `@` alone.
Push maps to `jj git push` by bookmark, and the log shows change ids.

**Spike first (risk):** against jj 0.46, prove a non-interactive hunk move with gunt as the diff editor:
`jj squash --from @ --into @- --tool <helper>`, where the helper writes the chosen hunks into `$right`
(`merge-tools.<name>.edit-args`, https://docs.jj-vcs.dev/latest/config/#editing-diffs). Also check that
`jj diff --git` parses with the existing diff parser, a `jj log -T` template for change id, commit id,
bookmarks and description, `jj git push -b`/`--change`, the commands for that commit flow (UNVERIFIED), and
detection order in a colocated repo.

**Acceptance criteria:**
- [ ] Spike findings recorded in `docs/spikes/jj.md`, each verified live or marked UNVERIFIED
- [ ] SPEC section for the trait and jj semantics
- [ ] Files list, staging, diff, log, commit and push work in a jj repo

**Dependencies:** none
**Files likely touched:** `src/git/`, `src/app.rs`, `SPEC.md`, `docs/spikes/jj.md`
**Estimated scope:** L
