# gzy v1 tasks

Plan: `tasks/plan.md`. Every task also clears: `cargo fmt --check`, `cargo clippy --all-targets -- -D
warnings`, `cargo test` (from T3 on).

## Phase 0: Prove the design

### T1: Switch latency spike in real terminals (human-run)

**Description:** A script that starts `nvim --headless --listen` with the user's config, maps `<leader>gg` to
`:detach`, and loops attach/detach in the user's real terminal, measuring proxies for spec criterion 2's end
points. The remote-ui client runs under macOS `script -r`, whose per-chunk timestamps are microsecond
resolution (checked). The gzy-to-nvim proxy runs from the cursor-positioning RPC to the first output chunk
containing the fixture's marker line: it does not prove the whole frame or the final cursor position has
been written, nor include gzy's key handling. The nvim-to-gzy end point is the detach handler to a stand-in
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
`gzy [path]` resolving the repo root via `git rev-parse --show-toplevel`. `Repo` runs every git command with
`--literal-pathspecs`, so a selected path never expands as a glob.

**Acceptance criteria:**
- [x] `cargo build` succeeds; dependencies match the spec's Tech Stack (no others)
- [x] `gzy` outside a repo exits non-zero with `not a git repository: <path>`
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
background, loads `gzy.lua`, waits for `v:vim_did_enter` when first needed, puts a timeout on every request
gzy blocks on, stops on exit, and runs the modified-buffer prompt before a normal quit. Closing the RPC pipe
ends nvim, so panic and signals need no handler. Until T9, "return" in the prompt only dismisses it.

**Acceptance criteria:**
- [x] nvim < 0.11 or missing: clear error and non-zero exit
- [x] No nvim process left after quit, panic, SIGTERM or SIGKILL (integration test kills gzy)
- [x] Quit with a modified buffer offers return / write all / discard; nothing is stopped until chosen
- [ ] gzy draws before nvim finishes starting; a quit before then stops nvim without asking (built, not
  tested: needs a deliberately slow nvim startup)

**Verification:**
- [x] `cargo test --test server` (uses `Config::Clean`, i.e. `nvim --clean -n`)

**Dependencies:** T6
**Files likely touched:** `src/nvim/mod.rs`, `src/nvim/gzy.lua`, `src/app.rs`, `tests/server.rs`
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
**Files likely touched:** `src/switch.rs`, `src/nvim/gzy.lua`, `src/app.rs`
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
**Files likely touched:** `src/switch.rs`, `src/git/diff.rs`, `src/nvim/gzy.lua`, `tests/dirty_buffer.rs`
**Estimated scope:** M

### T11: Hunk extmarks (removed)

Built, then removed at the user's request: the gzy view owns everything git, and nvim stays as plain as
`nvim <file>`. gzy puts no signs, highlights or virtual lines in nvim, and `e` places no cursor.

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
**Files likely touched:** `src/nvim/highlight.rs`, `src/nvim/gzy.lua`, `tests/highlight.rs`,
`tests/support/rgb_ui.rs`
**Estimated scope:** M

### T13: Highlighted diff view with overlay

**Description:** Diff pane requests spans for both sides' snapshots (per the spec's snapshot table),
overlays DiffAdd/DiffDelete backgrounds, caches per (blob id, resolved filetype), shows `no highlighter` in
the title.

**Acceptance criteria:**
- [ ] Overlay replaces background only; foreground and attributes kept
- [ ] Unstaged diff highlights the disk file, not a modified buffer
- [ ] Re-selecting an unchanged file does not re-request spans; identical content in `.lua` and `.txt`
      files gets separate cache entries
- [ ] Unset colours resolve against `Normal`, and `reverse` swaps the resolved colours, as nvim draws them
      (spans currently leave both to the terminal's defaults)

**Verification:**
- [ ] `cargo test ui::diff_view` (snapshots), manual check against nvim with 3 colourschemes

**Dependencies:** T6, T12
**Files likely touched:** `src/ui/diff_view.rs`, `src/nvim/highlight.rs`, `src/app.rs`
**Estimated scope:** M

## Phase 5: Hunk and line staging

### T14: Patch generator and staging laws

**Description:** Given a `FileDiff` and a line selection, build a patch for `git apply --cached` (stage) or
`--cached --reverse` (unstage). Write `specs/gzy_laws.md` and proptest laws `STAGE-ROUNDTRIP`,
`STAGE-ALL`, `STAGE-ISOLATION`, `STAGE-SUBSET` per the spec.

**Acceptance criteria:**
- [ ] All four laws pass at 256 cases; generators weighted toward no-newline, CRLF, adjacent hunks,
      deletion-only hunks, pre-staged changes and untracked files (new-file patches)
- [ ] Binary, mode-only, empty-file and submodule entries rejected for line staging with a message
- [ ] Shrunk failures kept as regression files

**Verification:**
- [ ] `cargo test --test laws`

**Dependencies:** T5
**Files likely touched:** `src/git/patch.rs`, `specs/gzy_laws.md`, `tests/laws.rs`
**Estimated scope:** M

### T15: Hunk and line staging UI

**Description:** In the diff pane: `space` on a hunk stages/unstages it; `v` starts a line selection,
`space` applies it. Uses T14 only.

**Acceptance criteria:**
- [ ] Hunk and line staging in both panes, selection preserved sensibly after refresh
- [ ] Line staging refused on binary/mode-only entries with the T14 message

**Verification:**
- [ ] `cargo test ui::` (snapshots), manual story 3

**Dependencies:** T13, T14
**Files likely touched:** `src/ui/diff_view.rs`, `src/app.rs`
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
- [x] Focus cycle and gzy keys on the focused-but-not-entered terminal (`q`, `e` on the last list file)
- [x] Output appears without a key press; resizing gzy resizes the shell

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
- [x] Spec criterion 8 walked through live in tmux, including SIGKILL of gzy leaving no shell
- [x] Switch latency (criterion 2) re-measured with the shell running

**Verification:**
- [x] `cargo test`, live tmux walk-through, switch latency timed black-box in tmux (the spike times a stand-in,
  not gzy, so it cannot show the shell's cost)

**Dependencies:** T21
**Files likely touched:** `src/app.rs`, `src/terminal.rs`, `src/ui/terminal_view.rs`
**Estimated scope:** S

## Phase 5c: LSP status (SPEC "LSP status", story 7)

### T23: LSP progress in the status line

**Description:** nvim pushes the server's LSP clients and their `$/progress` tasks to gzy, which shows them at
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
**Files likely touched:** `src/nvim/gzy.lua`, `src/nvim/mod.rs`, `src/nvim/lsp.rs`, `src/app.rs`, `src/ui/mod.rs`
**Estimated scope:** S

### T24: Warm the LSP at launch

**Description:** Once the server has started, gzy has it load the first changed file of each filetype, unlisted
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
**Files likely touched:** `src/nvim/gzy.lua`, `src/nvim/mod.rs`, `src/app.rs`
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
**Files likely touched:** `src/app.rs`, `src/switch.rs`, `src/nvim/mod.rs`, `src/nvim/gzy.lua`
**Estimated scope:** S

## Phase 6: Measure and ship

### T16: Latency harness and switch timing log

**Description:** Vet and add `portable-pty` and `vt100` (dev). Harness runs gzy in a pty, answers terminal
queries (DA1, OSC 10/11, DECRQM), drives `e` and `<leader>gg`, timestamps the first frame per spec criterion
2. `GZY_LOG=switch` writes diagnostic timings including `UIEnter` and LSP client ids.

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
- [ ] README documents keys, nvim >= 0.11, the `<leader>gg` override, the `User GzyEdit` event for config that
  acts at `VimEnter`, and known limits

**Verification:**
- [ ] Manual, recorded in `docs/release/v1.md`

**Dependencies:** T16, T17
**Files likely touched:** `docs/release/v1.md`, `README.md`
**Estimated scope:** S
