# Spec: gzy

Idea one-pager: `docs/ideas/gzy.md`.

## Objective

A lazygit-style terminal git UI for nvim users, where editing in nvim is the main action and moving between
the git view and the editor is seamless.

User: an nvim user who reviews and stages changes many times a day and wants LSP, their config and their
colourscheme available the instant they jump from a hunk to the code, and wants to land back on the same
hunk when they return.

### User stories

1. I open `gzy` in a repo and see unstaged and staged files.
2. I select a file and see its diff, with the same treesitter highlighting and colourscheme my nvim uses for
   that language.
3. I stage or unstage a whole file, a hunk, or a selection of lines.
4. I press `e` on a hunk and I am in nvim, with my config, on that hunk's first changed line, with LSP
   already attached (warm once a client has attached for that project root).
5. I press `<leader>gg` in nvim, or `:q` / `ZZ` on the last window, and I am back in gzy with the hunk under
   my nvim cursor selected and the status and diff refreshed.

### Core flows

**Coordinates.** Unstaged diffs are index -> worktree; staged diffs are HEAD -> index. nvim edits the
worktree, so every jump goes through worktree (disk) lines, and through buffer lines when the buffer has
unsaved changes. Disk <-> buffer mapping uses nvim's own line diff (`vim.text.diff`, named `vim.diff` in
0.11) with `result_type = 'indices'`.

**gzy to nvim (`e`)**
1. Resolve the target worktree line from the hunk's target (`Hunk::target`, computed once at parse time and
   shared by navigation, extmarks and `FileDiff::hunk_at`):
   - Hunk with added lines: the span of its added new-side lines; navigation uses the first.
   - Deletion-only hunk (no added lines, detected from the parsed lines, not from the header length, since
     context lines count towards it): the first surviving line after the last deleted line, clamped to the
     last line of the file (line 1 for an empty file).
   - Staged hunk: the target above, in index coordinates, mapped to the worktree through the current
     unstaged diff (shifted by lines added or removed above it; a line itself changed in the worktree maps
     to the start of that unstaged hunk).
   - Deleted file (missing from the worktree): `e` is refused with `<path> is deleted - nothing to edit`.
2. Over RPC: queue the edit for the attaching UI's `UIEnter`, scheduled out of the autocmd so filetype
   detection still runs when plugins load on the file's `BufReadPre` (`:buffer`, so the current modified buffer is
   not refused with E37), then set the cursor, clamped to the buffer; map the disk line to a buffer line if
   the buffer is modified, and refresh gzy's hunk extmarks in that buffer. Running at `UIEnter` puts a swap
   file dialog (E325) in the user's UI rather than blocking gzy's request.
3. Restore the terminal (leave alternate screen, disable raw mode).
4. Spawn `nvim --remote-ui --server <sock>` on the inherited TTY and await its exit.
5. On exit: read the server's current buffer path and cursor line over RPC. If the buffer is modified, map
   the buffer line to a disk line and show `<path>: unsaved changes in nvim`. Refresh status and diff, then
   select a hunk for that line, in this order: a hunk containing it in the pane `e` was pressed from
   (unstaged or staged, mapping the line to index coordinates for the staged pane); a hunk containing it in
   the other pane; the nearest hunk (`FileDiff::hunk_at`) in the originating pane. Re-enter the TUI and draw.

**nvim to gzy**
- `<leader>gg` (normal mode) runs `:detach`. Mapped by gzy over RPC after the server reaches `VimEnter`, so
  the user's `mapleader` is in effect. Overrides any existing user mapping on that key, and gzy says so once
  in its status line.
- `:q` / `:wq` / `:x` / `ZZ` / `ZQ` on the last window detach instead of exiting the server, via `ExitPre`
  (see `docs/spikes/quit-override.md`). With modified buffers, nvim's own rules are reproduced (refuse,
  `'confirm'` dialog, `'autowriteall'`, `!` discards) and the UI detaches only once none is left modified.
  A quit whose command cannot be identified (`vim.cmd("q!")`, a user's own `ZZ`/`ZQ` mapping, a quit inside
  `:if ... | ... | endif`, a line with several quits or commands after its quit) with modified buffers is left
  to nvim: it refuses, or for a forced quit stops the server and takes the fallback below.

**Highlighting**
- Each side is highlighted from the exact snapshot being diffed, never from a live buffer that may hold
  unsaved edits: unstaged diff = index (old) and worktree file on disk (new); staged diff = HEAD (old) and
  index (new). Each snapshot is loaded into a scratch buffer with `filetype` from
  `vim.filetype.match { buf = snapshot, filename = path }`, so content-based detection (shebangs) still
  works.
- A Lua module embedded in the binary (`include_str!`) and executed over `nvim_exec_lua` returns spans
  `(line, start_col, end_col, fg, bg, bold, italic, underline)` for requested line ranges, from treesitter
  captures including injections. Overlapping captures are composed the way nvim composes them: applied in
  priority order, later attributes overriding earlier ones only where set. Plain text when the filetype
  has no parser; gzy shows `no highlighter` for that file in the diff title so the degradation is visible.
- Scope of "matches the editor": the treesitter layer under the user's colourscheme. LSP semantic tokens,
  legacy `:syntax` and other plugins' extmarks are not reproduced, so a config that relies on them will look
  different in gzy.
- gzy then overlays diff colours: on added and deleted lines, the DiffAdd or DiffDelete background from the
  user's colourscheme replaces the syntax background; foregrounds and attributes are kept. Truecolour
  terminals only.

**Hunk extmarks in nvim**
- Namespace `gzy`. Added and changed lines get a sign and line highlight; deleted lines are shown as
  `virt_lines` with DiffDelete. Refreshed on each `e`. Cleared from a buffer when it has no hunks.

**Server lifecycle**
- One server per gzy process: `nvim --embed --headless` with the user's normal config, its RPC channel on
  the child's stdin and stdout. nvim exits when that channel closes, so gzy dying any way (panic, SIGTERM,
  SIGKILL) takes the server with it, and nvim removes its own `v:servername` socket. gzy owns no socket.
  The remote UI attaches through `v:servername`.
- The server starts in the background: gzy draws at once, and the first `e` waits for nvim to finish
  startup (`v:vim_did_enter`), showing that it is waiting. A quit does not wait (see below).
- Every RPC request gzy blocks on has a timeout. A server that does not answer (a plugin blocked on a
  prompt) is reported in the status line, never a hung gzy. The startup requests run in the background
  without one, since a heavy config can hold nvim past it; waiting on startup has its own limit instead.
- Quitting gzy first asks the server for modified buffers. If any exist, gzy lists them and offers: return
  to nvim, write all, or discard and quit. Only then is the server stopped. A server that never finished
  starting has had no `e`, so it holds no edits and is stopped without asking.
- On panic or a signal the server exits without that check; unsaved edits are then recoverable only
  through the user's swap files.
- If the server dies unexpectedly, gzy restarts it on the next `e` and shows `nvim restarted - LSP cold`.
  Never a silent restart.
- Startup checks `nvim --version` is at least 0.11 and fails with a clear message otherwise.

## Tech Stack

- Rust 2024 edition, stable toolchain.
- ratatui 0.30 with crossterm 0.29 (TUI).
- tokio 1 (async runtime, child processes).
- nvim-rs 0.10, tokio feature (msgpack-RPC over the embedded child's stdio).
- rootcause 0.13 (errors).
- Tests: proptest 1, insta 1 (snapshots of rendered TUI buffers only).
- Latency harness dev-dependencies: portable-pty, vt100 (vetted when added).
- External: `git` >= 2.15 (porcelain v2 `-z`, and `GIT_OPTIONAL_LOCKS` so status never takes `index.lock`;
  checked at startup), `nvim` >= 0.11.
- Licence: MIT OR Apache-2.0.

Git operations shell out to the `git` CLI so the user's config, hooks, filters, attributes and fsmonitor
apply. Line staging generates a patch and runs `git apply --cached` (unstaging: `--reverse`).

## Commands

```
Build:    cargo build
Run:      cargo run -- [path-to-repo]
Test:     cargo test
Lint:     cargo clippy --all-targets -- -D warnings
Format:   cargo fmt --check
Timing:   GZY_LOG=switch cargo run -- [path]   (writes switch timings to the gzy log file)
```

## Project Structure

```
Cargo.toml
src/main.rs            -> thin entry: args, terminal setup, run App
src/lib.rs             -> library root so integration tests drive real code
src/app.rs             -> App state, event loop, key dispatch
src/switch.rs          -> gzy <-> nvim handover (terminal restore, remote-ui spawn, resume)
src/git/mod.rs         -> Repo (git CLI wrapper)
src/git/status.rs      -> porcelain v2 parsing
src/git/diff.rs        -> unified diff parsing: FileDiff, Hunk, DiffLine
src/git/patch.rs       -> patch generation for hunk/line (un)staging
src/nvim/mod.rs        -> Server lifecycle and RPC handle
src/nvim/highlight.rs  -> span requests and caching
src/nvim/marks.rs      -> hunk extmarks
src/nvim/gzy.lua       -> Lua run inside the server (keymap, quit override, highlight, marks)
src/ui/                -> status list, diff view, status line widgets
tests/                 -> integration tests (temp git repos, headless nvim)
specs/gzy_laws.md      -> laws referenced by property tests
docs/ideas/gzy.md      -> idea one-pager
```

## Code Style

ASCII-only source. Australian English in identifiers, comments and messages. Comments only where the code
cannot speak, wrapped at 120. Member functions on the owning type, iterator chains over loops, rootcause
for errors, no `unwrap`/`expect` in production code without a justifying comment.

```rust
use std::ops::RangeInclusive;

use rootcause::prelude::*;

pub struct Hunk {
    /// New-side lines gzy navigates to and matches against: the added lines, or for a deletion-only hunk
    /// the first surviving line after it, clamped to the file's last line. Set once by `FileDiff::parse`.
    target: RangeInclusive<u32>,
}

impl Hunk {
    /// Lines between `line` and this hunk's target; 0 when inside.
    pub fn distance_to(&self, line: u32) -> u32 {
        if line < *self.target.start() {
            self.target.start() - line
        } else {
            line.saturating_sub(*self.target.end())
        }
    }
}

impl FileDiff {
    /// The index of the hunk whose target contains `line`, else of the nearest one; ties go to the earlier hunk.
    pub fn hunk_at(&self, line: u32) -> Option<usize> {
        self.hunks.iter().enumerate().min_by_key(|(_, hunk)| hunk.distance_to(line)).map(|(index, _)| index)
    }
}

fn git_stdout(args: &[&str]) -> rootcause::Result<Vec<u8>> {
    let output = std::process::Command::new("git")
        .args(args)
        .output()
        .context("spawning git")
        .attach(args.join(" "))?;
    if !output.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr));
    }
    Ok(output.stdout)
}
```

## Testing Strategy

- **Unit** (in-module `#[cfg(test)]`): status and diff parsers on real git output fixtures captured from
  `git` (not hand-written), including renames, deletions, untracked, binary, `\ No newline at end of file`,
  CRLF and empty files. `FileDiff::hunk_at` edges (before first hunk, between hunks with ties, inside a long
  hunk near the next one, pure-deletion hunks). Staged-to-worktree and disk-to-buffer line mapping.
- **Laws** (proptest, IDs in `specs/gzy_laws.md`), generated file contents and edits, run against real
  `git` in a temp repo. Index state is compared as `git ls-files --stage -z` (mode, blob id, stage, path),
  never as raw `.git/index` bytes, which carry cache metadata. Line laws apply to text files with at least
  one hunk; mode-only changes, empty files, binary files and submodules are file-level only and covered by
  example tests.
  - `STAGE-ROUNDTRIP`: staging any line selection then unstaging the same selection restores the
    `ls-files --stage` entries exactly.
  - `STAGE-ALL`: staging every line of every hunk of a file produces the same entry for that file as
    `git add <path>`.
  - `STAGE-ISOLATION`: staging a selection never changes the worktree, and never changes the entries of
    other files.
  - `STAGE-SUBSET`: diffing the file's index blob before and after staging selection S yields exactly the
    lines in S, whatever was already staged.
- **Integration** (`tests/`): against `nvim --clean --embed --headless`, with no user config:
  highlight spans for a Lua fixture (bundled parser), before the diff overlay, equal what nvim itself
  renders for the same snapshot buffer. The oracle is an RGB test UI attached with
  `nvim_ui_attach(w, h, { rgb = true, ext_linegrid = true })`, reading each cell's attributes from
  `grid_line` and `hl_attr_define` events. The diff overlay is checked separately: changed lines carry the
  DiffAdd/DiffDelete background with syntax foregrounds and attributes unchanged. Also: extmarks placed and
  cleared; the return keymap exists after `VimEnter`; the quit override detaches rather than exits; quitting
  gzy with a modified buffer prompts instead of stopping the server.
- **Manual, per release**: switch timing in Ghostty, kitty and iTerm2 with a real config, recorded in the
  PR.
- No tests that restate the implementation or assert library behaviour. Snapshot tests only for rendered
  widgets, not for logic.

## Boundaries

- Always: run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` before
  calling work done; mark claims about nvim, git or terminal behaviour UNVERIFIED until backed by their docs
  or a live run; keep the user's working tree and index untouched except through an explicit stage/unstage
  action.
- Ask first: adding a dependency not listed above; changing the minimum nvim version; any change to how gzy
  handles the user's nvim config (e.g. `--clean`, extra `-u`); writing to user files or global git config.
- Never: run git commands that move HEAD, rewrite history, or discard changes; `git commit` on the user's
  behalf; bundle syntax grammars; leave a server or socket behind after gzy exits.

## Success Criteria

1. Every user story above passes as a manual walk-through on macOS and Linux with nvim 0.11 and a
   lazy.nvim-based config with an LSP attached.
2. Switch latency at most 100ms in each direction, median of 20 warm switches (LSP client already attached
   to the target workspace), in Ghostty, kitty and iTerm2:
   - gzy to nvim: from gzy reading the `e` key event to the first complete nvim frame (buffer text and
     cursor at the target line) being written to the terminal.
   - nvim to gzy: from the `<leader>gg` handler running to gzy completing its first draw.
   The gzy-to-nvim end point is measured by a harness that runs gzy in a pty and timestamps the first output
   that parses to that frame. This excludes the terminal's own paint time (about one display frame).
   UNVERIFIED that the harness is feasible; see Open Questions. `UIEnter` timings in the `GZY_LOG=switch`
   log are diagnostics only, not the acceptance measure.
3. When the LSP clients that apply to the target buffer (by filetype and root directory) are all client
   name and root pairs that have attached before in this session, the switch shows those same clients (same
   client ids) attached at `UIEnter` and starts no new client. Checked with `vim.lsp.get_clients { bufnr = 0 }`
   in the timing log. A switch that attaches any new pair, even under an already visited directory, is cold
   and excluded from criterion 2.
4. For every cell of the integration fixtures, gzy's pre-overlay style equals nvim's rendered style, and the
   overlay matches its rule, as defined in Testing Strategy.
5. All laws pass at 256 cases each in CI; any shrunk failure is kept as a regression case.
6. Quitting gzy with no modified buffers leaves no `nvim` process and no socket behind; with modified buffers
   it prompts first. On panic, SIGTERM or SIGKILL, no process or socket is left behind either.
7. On the last return, nvim's cursor line maps to the hunk containing it, or to the nearest hunk when the
   line is outside all hunks.

## Decisions (2026-11-14)

- If no quit override is robust, the fallback is accepted: detect the server exiting, restart it on the next
  `e`, and show `nvim restarted - LSP cold`.
- Overriding an existing `<leader>gg` mapping with a one-time status-line notice is accepted.
- Commit is a v1.1 item: `git commit` with `GIT_EDITOR` pointed at the hidden server. Out of v1.
- Launched from inside nvim, v1 starts its own server; duplicate LSP servers are accepted for v1.
- `portable-pty` and `vt100` are approved as dev-dependencies for the latency harness, subject to vetting
  when added.

## Open Questions

1. Quit override mechanism: answered by spike T2. `ExitPre` plus a window swap cancels the quit, checked
   against `--clean`, LazyVim and the author's config (`docs/spikes/quit-override.md`).
2. Switch latency: the fake-pty spike measured about 1.05s per round trip, mostly after `:detach`. A fake pty
   that answers terminal queries brings it to about 80ms each way, so the 1s was query timeouts. Real
   terminals are still unmeasured (T1); if the target is unreachable, embedding nvim's grid (Not Doing in
   the one-pager) comes back.
