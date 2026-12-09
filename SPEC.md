# Spec: gunt

Idea one-pager: `docs/ideas/gunt.md`.

## Objective

A lazygit-style terminal git UI for nvim users, where editing in nvim is the main action and moving between
the git view and the editor is seamless. gunt stands for Git Unified Nvim TUI.

User: an nvim user who reviews and stages changes many times a day and wants LSP, their config and their
colourscheme available the instant they jump from the git view to the code, and wants to land back on the
hunk under their cursor when they return. gunt owns everything git (hunks, diffs, their highlighting); nvim stays
plain, exactly as `nvim <file>` would show the file.

### User stories

1. I open `gunt` in a repo and see every changed file in one Files list, as lazygit shows them: red while it
   has unstaged changes, green once it is fully staged.
2. I select a file and see its diff, with the same treesitter highlighting and colourscheme my nvim uses for
   that language.
3. I stage or unstage a whole file, a hunk, or a selection of lines.
4. I press `e` on a file and I am in nvim, with my config, in that file as `nvim <file>` opens it (the top, or
   where nvim last left the cursor in it), with LSP already attached (warm once a client has attached for
   that project root). gunt puts nothing of its own into the buffer.
5. I press `<leader>gg` in nvim, or `:q` / `ZZ` on the last window, and I am back in gunt with the hunk under
   my nvim cursor selected and the status and diff refreshed.
6. I press `t` to show the terminal pane along the bottom, with the keys in my shell, and run commands in the
   repo root (tests, `git log`, a build). Esc Esc hands the keys back to gunt, which refreshes the status; `t`
   hides the pane again. The shell, its history and anything still running survive hiding the pane and a trip
   into nvim and back.
7. Back in gunt after `e`, I see in the status line what the server's language servers are doing (for example
   rust-analyzer indexing, with its percentage), and when they are ready, so I know whether the next `e`
   lands in a warm LSP.
8. I Tab to the Log list and browse the current branch's commits. Enter on one lists the files it changed in
   the Files list's place, grouped by directory as the Files list is; selecting a file shows that commit's
   diff of it in the diff pane, as gunt shows any diff. `e` opens the file in nvim at the selected hunk's line,
   and I come back to the same commit file. Esc returns to the Files list and the log.
9. The Files list groups files by directory, as lazygit's file tree does. Enter on a directory collapses or
   expands it, `space` stages or unstages everything under it, and the diff pane shows every file under it.
   `` ` `` switches the list between the tree and a flat list of full paths.
10. I press `c` anywhere in gunt, type a one-line message and press Enter, and what I staged is committed with
   my hooks run. If git or a hook refuses, I read everything it printed in the diff pane, and `c` brings my
   message back to fix and retry.

### Core flows

**Coordinates.** Unstaged diffs are index -> worktree; staged diffs are HEAD -> index. nvim edits the
worktree, so the return maps nvim's cursor through worktree (disk) lines, and from buffer lines when the buffer
has unsaved changes. Buffer -> disk mapping uses nvim's own line diff (`vim.text.diff`, named `vim.diff` in
0.11) with `result_type = 'indices'`.

**gunt to nvim (`e`)**
1. Take the selected file. A file missing from the worktree is refused with
   `<path> is deleted - nothing to edit`.
2. Over RPC: queue the edit for the attaching UI's `UIEnter`, scheduled out of the autocmd so filetype
   detection still runs when plugins load on the file's `BufReadPre`. The edit is `:buffer` on the file's
   buffer (not `:edit`, which refuses the current modified buffer with E37) and sets no cursor: a newly loaded
   file opens as the user's config opens it, and a loaded one keeps its last cursor in that window (a file the
   LSP warm-up loaded first shows where its `BufReadPost` put the cursor). Running at
   `UIEnter` puts a swap file dialog (E325) in the user's UI rather than blocking gunt's request.
   With the file current, gunt then fires `User GuntEdit`. The server reached `VimEnter` with no file (`argc()`
   is 0), so config that acts at `VimEnter` for `nvim <file>` (opening a file explorer, say) hooks this
   event instead.
3. Restore the terminal (leave alternate screen, disable raw mode).
4. Spawn `nvim --remote-ui --server <sock>` on the inherited TTY and await its exit.
5. On exit: re-enter the TUI at the terminal's current size (it may have been resized in nvim) and draw the
   frame from before the switch, so the screen is back while git is read. Then read the server's current
   buffer path and cursor line over RPC. If the buffer is modified, map
   the buffer line to a disk line and show `<path>: unsaved changes in nvim`. Ask for a refresh (see Files
   list, Refresh), which leaves the keys live. When it lands, and once the selected row's diff is read,
   when the Files list has that file, select its row (expanding its collapsed directories) and a hunk for
   that line, in this order: a hunk containing it in the unstaged section; a hunk containing it in the staged
   section (the line mapped to index coordinates); the nearest hunk (`FileDiff::hunk_at`) in the unstaged
   section, else in the staged section. The row is selected even when its diff fails, so the diff pane shows
   why. Draw again. A key pressed before then cancels this placement, so it does not move the selection the
   key made.

**nvim to gunt**
- `<leader>gg` (normal mode) runs `:detach`. Mapped by gunt over RPC after the server reaches `VimEnter`, so
  the user's `mapleader` is in effect. Overrides any existing user mapping on that key, and gunt says so once
  in its status line. gunt's nvim runs with `g:gunt` set to `1`, so a config can leave the key to gunt there.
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
  works. The snapshot is read as nvim reads a file: without a UTF-8 byte order mark when `fileencodings`
  includes `ucs-bom` (span columns still count it), and without CRs when `fileformat=dos` applies (forced by a
  lone `dos` in `fileformats`, or detected when every line ends in CRLF); otherwise CRs are kept. UTF-16 and
  UTF-32 snapshots are not decoded.
- A Lua module embedded in the binary (`include_str!`) and executed over `nvim_exec_lua` returns spans
  `(line, start_col, end_col, fg, bg, bold, italic, underline)` for requested line ranges, from treesitter
  captures including injections. Overlapping captures are composed the way nvim composes them: applied in
  order of priority, then tree (an injection after its parent), then capture order; colours override where
  set and bold/italic/underline add up unless the group is `nocombine` (nvim's `hl_combine_attr`). Any of
  nvim's underline styles (curly, double, dotted, dashed) counts as an underline. On nvim 0.12 a capture is
  clipped to its tree's included regions, as 0.12's highlighter does; 0.11's highlighter clips only to the rows
  of the tree's root, and so does gunt there. Overlapping requested ranges are merged, so each span comes once.
  A span's unset colours resolve against `Normal`, which also fills the diff pane, and a `reverse` span is
  drawn reversed by the terminal, as nvim's TUI asks it to. Plain text when the filetype has no parser; gunt
  shows `no highlighter` in the diff title, or a directory's file header, so the degradation is visible. The
  scratch buffer is created and wiped with every autocommand ignored, so no plugin or LSP client attaches to
  it.
- Highlighting runs on a worker thread after the diff is shown, which draws plain until its spans arrive. Only
  lines whose snapshot holds them byte for byte as the diff shows them are highlighted (a clean/smudge filter,
  or a change since the diff was read, leaves the rest plain). Spans are cached per (path, snapshot contents),
  so re-selecting an unchanged file asks nvim only for lines not asked for before, and the same contents under
  another filetype are highlighted afresh. The cache and colours are dropped on every return from nvim, where
  the colourscheme or parsers may have changed. A failure leaves the diff plain and says why in the status
  line. A highlight request in flight delays an `e` until nvim answers it. Every snapshot held in git (`HEAD`'s
  or the index's) that a diff shows is read in one `git cat-file --batch`, a directory's included.
- Hunk headers show the hunk's enclosing scopes after the `@@ ... @@`: the first line of each definition
  around its first changed line (removed lines in the old snapshot, the rest in the new) that starts above it,
  outermost first, trimmed of an opening `{` and joined by ` > `, e.g. `@@ -5,7 +5,7 @@ impl A > fn outer()`;
  inside an injected language (a fenced code block), the host's scopes come first, then the innermost injected
  language's. They come from the same treesitter parse as the spans, and are cached with them. Until they
  arrive, and when treesitter has no parser or finds no scope, the header shows git's funcname context instead
  (what `git diff` prints there: `diff.<driver>.xfuncname`, or by default the nearest line above starting with
  a letter, `_` or `$`, per `def_ff` in git's `xdiff/xemit.c`).
- A hunk in test code has its header tinted yellow, not cyan, with `[test]` after the `@@ ... @@`. Test code is
  a file under a `test`, `tests`, `__tests__` or `spec` directory, or named `test`, `tests`, `conftest`,
  `test_*`, or `*_test`, `*_tests`, `*_spec`, `*.test`, `*.spec`, `*Test` or `*Tests` before its extension; or a
  hunk whose first changed line is in a definition (as for scopes, including one starting on that line) named
  `test` or `tests`, or `test`/`Test` then `_` or a capital, by the last part of its name.
- Scope of "matches the editor": the treesitter layer under the user's colourscheme. LSP semantic tokens,
  legacy `:syntax` and other plugins' extmarks are not reproduced, so a config that relies on them will look
  different in gunt.
- gunt then overlays diff colours: on added and deleted lines, the DiffAdd or DiffDelete background from the
  user's colourscheme replaces the syntax background across the whole row; foregrounds and attributes are
  kept, and a reversed span takes the background as its foreground, so it still shows it once swapped.
  Truecolour terminals only.

**Server lifecycle**
- One server per gunt process: `nvim --embed --headless` with the user's normal config, its RPC channel on
  the child's stdin and stdout. nvim exits when that channel closes, so gunt dying any way (panic, SIGTERM,
  SIGKILL) takes the server with it, and nvim removes its own `v:servername` socket. gunt owns no socket.
  The remote UI attaches through `v:servername`.
- The server starts in the background: gunt draws at once, and the first `e` waits for nvim to finish
  startup (`v:vim_did_enter`). A quit does not wait (see below).
- Every other RPC request gunt blocks on has a timeout. A server that does not answer (a plugin blocked on a
  prompt) is reported in the status line, never a hung gunt. The startup requests run in the background
  without one, since a heavy config can hold nvim past it.
- `e` has no deadline: nvim answers only once its main loop is free, so a busy nvim delays the switch rather
  than failing it. Past a quarter of a second the status line says what it waits for (`waiting for nvim to
  start - Esc cancels`, `nvim is busy - waiting, Esc cancels`); Esc or Ctrl-c gives up with `nvim is still
  busy - e tries again` (or `still starting`), and other keys are dropped. nvim exiting meanwhile ends the
  wait. A cancelled request still runs in nvim later; the next `e` supersedes its edit, and its set-up
  (`<leader>gg`) is not then mistaken for the user's mapping.
- Quitting gunt first asks the server for modified buffers. If any exist, gunt lists them and offers: return
  to nvim, write all, or discard and quit. Only then is the server stopped, after gunt has restored the
  terminal, so the screen is the user's again while nvim exits. A server never readied for an `e` holds no
  edits and is stopped without asking, even while busy with startup or warm-up. The question has no deadline,
  as for `e`: past a quarter of a second the status line says `nvim is busy - waiting to quit, Esc cancels`,
  and Esc or Ctrl-c opens the prompt with `nvim is still busy - its unsaved buffers are unknown`.
- On panic or a signal (but SIGINT, which gunt ignores once its TUI is up) the server exits without that
  check; unsaved edits are then recoverable only through the user's swap files.
- If the server dies unexpectedly, gunt restarts it on the next `e` and shows `nvim restarted - LSP cold`.
  Never a silent restart.
- nvim missing from PATH ends gunt with `gunt needs nvim 0.11 or newer, and found none on PATH`. The version
  is checked over RPC (`nvim_get_api_info`) before gunt's Lua loads, not with a separate `nvim --version`;
  an older nvim, like any failed startup, shows `nvim failed to start: <why>` in the status line as soon as
  it fails (`gunt needs nvim 0.11 or newer, found <x.y>`), and again on each `e`.

**LSP status**
- The right end of the status line shows each language server client of the server, ordered by client id and
  joined by ` | `: `<name>: <title>[ <n>%][ <message>][ (+<k>)]` while it has work in progress, else
  `<name> ready`. A message keeps its width and the LSP text gets the rest, cut at its end so the first name
  stays; otherwise the key hints give way to the LSP text. Nothing is shown before a client attaches, which is
  at launch for a filetype gunt warms (below), else only after an `e`.
- A client's work is its `$/progress` tasks (`LspProgress` autocmds: `begin`, `report`, `end`). The one shown
  is the last begun; `+<k>` counts the others still running. A `report` without a message or percentage keeps
  the previous one, as the LSP specification has it (`WorkDoneProgressReport`). `end` drops the task.
- Clients are listed from `vim.lsp.get_clients()` on each change (`LspAttach`, `LspDetach`, `LspProgress`, and
  a client's exit), leaving out stopped ones (`Client:is_stopped()`), as the client object outlives its
  `LspDetach`. A client exiting with no buffer attached fires no event, so gunt joins a copy of its private
  `_on_exit_cbs` list for each client it lists (present in 0.11 and 0.12); without that list nvim warns once and
  such an exit shows only at the next LSP event. gunt never calls `vim.lsp.status()`: it drains each client's
  progress messages, which would steal them from the user's statusline plugins.
- nvim pushes each change as a `gunt_lsp` notification; gunt keeps only the latest and redraws when it changed,
  including while it waits for keys. A restarted server clears the display.
- A notification gunt cannot read shows `lsp: <why>` in that place instead.

**LSP warm-up**
- Once the server has started, gunt asks it once (again after a restart) to load the changed files, unstaged
  then staged: the first readable file of each filetype (`vim.filetype.match` on the name, else on the first
  4 KiB for a script known by its `#!` line) is loaded unlisted and unshown
  with `bufload()`, so the user's `FileType` autocmds start its LSP client before any `e`. A clean repo starts
  nothing until `e`. nvim answers at once and loads one file per scheduled step, so gunt's requests run between.
- `bufload()` opens a file past an existing swap file. gunt loads with `shortmess` `A` (the ATTENTION message
  would wait at a more-prompt with no UI) and unloads the file again when nvim had to take a swap name other
  than `.swp`, even when a hook failed while loading it, trying the next file of that filetype; the swap dialog
  then shows on `e` as usual.
- `bufload()` reads in nvim's autocmd window, so a cursor the user's `BufReadPost` sets (restoring the `'"`
  mark, say) would be lost; gunt takes it at the `BufWinEnter` that `bufload()` fires in that window after every
  `BufReadPost` autocmd, and puts it back when the buffer is first shown in a window.
- The user's `BufRead` and `FileType` hooks run at launch for these files. An error while loading one is shown
  in nvim at the next UI attach (it would otherwise sit unseen in `:messages`), and the next file of that
  filetype is tried. A request that fails shows in gunt's message line.

**Terminal pane**
- Layout: hidden at launch. Shown, a full-width strip along the bottom, above the status line, a third of the
  height (at least 3 rows); the lists and diff share the rest, and all of the height while it is hidden.
- Showing and hiding: `t`, outside input mode, shows the pane with the keys in the shell (input mode; a shell
  that exited or never started is restarted first, as Enter does). `t` again hides it, the focus moving to
  Files if the terminal had it. The shell runs on while hidden.
- Shell: a login shell, `$SHELL` if executable, else the passwd entry's shell, cwd the repo root,
  `TERM=xterm-256color`, started on a pty at gunt launch alongside the nvim server. One shell per gunt process.
  A reader thread drains the pty into a `vt100` parser continuously, including while gunt is suspended in nvim,
  so the shell never blocks on a full pty buffer and its output is on screen on return. A writer thread feeds
  it keys, so a program that is not reading its input cannot block gunt.
- Focus: Tab cycles Files -> Log -> Terminal -> Files; BackTab reverses; a hidden terminal is skipped. While a
  commit is open, Tab and BackTab go between its files and the terminal, as the Files list is hidden. The pane
  with the keys has a thick bold cyan outline and every other pane a thin dark grey one; while the quit prompt
  is open it has the thick outline and every pane the thin one. Focusing the terminal
  only highlights it: gunt keys (`q`, `e`, `r`, Tab) still act, `e` on the file last selected in a list.
  Ctrl-c never quits gunt: on the focused terminal it enters input mode and goes to the shell, as it does in
  input mode; it cancels the nvim waits above, and otherwise does nothing. Once the TUI is up gunt also
  catches SIGINT and ignores it, as the terminal sends one for Ctrl-c in the moments around handing itself
  to nvim; children it starts get the default back. Enter on the focused terminal enters input mode.
- Input mode: every key goes to the shell, encoded as xterm sends it (Tab, `q`, Ctrl-c, arrows honouring
  the application cursor mode the program set, Alt as an Esc prefix). Esc Esc within 300ms leaves input
  mode and sends neither Esc. A single Esc is held until the next key (sent before it) or the 300ms deadline
  (sent then), so Esc reaches vi-mode shells and TUIs up to 300ms late. crossterm 0.29 parses `ESC ESC` read
  in one chunk as a single Esc (`event/sys/unix/parse.rs`), so a pair that arrives together (tmux holding
  the first for its `escape-time`, or gunt busy for a moment) does not leave input mode. Checked live through a
  nested tmux client with `escape-time 10`: Esc Esc typed 100ms apart leaves; a pair written in one go is one
  Esc, sent at its deadline, and the next Esc Esc leaves. Leaving input mode refreshes status
  and diff, as `r` does. The status line shows `TERMINAL - Esc Esc to leave` while in input mode, and the
  cursor is drawn in the pane only then.
- Redraw: the event loop stops blocking on `event::read` and polls crossterm with a 16ms timeout, drawing
  after any crossterm event (keys and resizes) and when the pty produced output since the last draw. It
  stays on the main thread: a background stdin reader would steal keys from the nvim client that inherits
  the TTY.
- Resize: on each draw where the pane's inner size changed, the pty and the parser are resized to it (at least
  2 columns by 1 row, the smallest vt100 handles), so the shell gets SIGWINCH.
- Shell exit: the pane shows `shell exited (<status>) - Enter to restart`, where status is `code <n>` or the
  signal's name, input mode ends, and Enter starts a new shell at the pane's size. A shell that fails to start
  shows `no shell: <reason> - Enter to retry`. gunt itself keeps running.
- Quit: gunt kills the shell and reaps it. On panic or a signal, the closing pty master hangs the shell up.
  Checked live on macOS: after `kill -9` of gunt, neither the shell nor a `sleep 300` running in it survive.
- Scrollback: the screen keeps 2,000 rows of history. With the terminal focused (not in input mode), `^u`/`^d`
  move the view half the pane's height up or down through it, stopping at either end, and the title shows
  `terminal [<n> up]` while the view is off the bottom. Output arriving while scrolled leaves the view where
  it is. Entering input mode, or any key sent to the shell, returns it to the bottom. A full-screen program's
  alternate screen keeps no history, so there is nothing to scroll while one runs. No mouse wheel: capturing
  the mouse would take native text selection away from the whole gunt screen.
- Not doing in this slice: mouse, bracketed paste (a paste arrives as keystrokes), a
  prompt on quit when a job is still running in the shell.

**Log pane**
- Layout: a second list in the left column under Files; Files takes two thirds of the column's height, the
  log one third. The left column takes a fifth of the width, the diff the rest. Tab cycles Files -> Log ->
  Terminal -> Files; BackTab reverses. While a commit is open its files take the Files list's slot, with the
  keys, and the log stays below with the open commit selected; Tab and BackTab go between the commit's files
  and the terminal.
- Commits: the history of `HEAD` in `git log --date-order` order (newest first, but never a parent before its
  children, which the branch-colour walk relies on), one row each: abbreviated hash, the refs pointing at it,
  then subject. Read with `git log -z --decorate=full` and a NUL-separated `--format` (full hash, abbreviated
  hash, parents, `%D`, subject), 200 at a time (`--skip`). Explicit `--decorate-refs` for `HEAD`, `refs/heads/`,
  `refs/remotes/` and `refs/tags/` keep stash and notes out and override `log.excludeDecoration`; the `grafted`
  git adds at a shallow clone's boundary is no label. The first page resolves `HEAD` to a full commit id and
  every later page walks from that id, so a commit or branch switch between pages cannot duplicate, skip or mix
  rows. A page read after any ref moved reads every page again with them, from the same id, so labels and
  colours agree across pages. The next page loads when the selection comes within a screen of the last loaded
  row. A repo with no commits shows `no commits yet`.
- Labels: as `git log --decorate`, e.g. `(HEAD -> main, origin/main, tag: v1)`; `HEAD` bold cyan, branches bold
  green, remotes bold red, tags bold yellow, punctuation dim. A detached `HEAD` is labelled `HEAD`. In the narrow
  left column labels can take the whole row, hiding the subject.
- Hash colour, as lazygit: green when merged (reachable from a main branch), yellow when pushed (else reachable
  from `HEAD`'s upstream), red when local (neither). The main branches are `main` and `master`, each resolved to
  its upstream, else `refs/remotes/origin/<name>`, else `refs/heads/<name>`, whichever exists first; with none,
  nothing is merged. Read once per log read from one `git for-each-ref` (every ref, as an upstream can be
  fetched outside `refs/remotes/`) and two `git rev-list <head> --not <refs>`, and reused for later pages while
  no ref moves. With no upstream (detached, unset or gone), unmerged commits are local, where lazygit shows them
  as pushed.
- Branch colour: a commit's subject takes the colour of the branch owning it; commits `HEAD`'s branch owns,
  and commits no branch reaches, stay plain, and commits a main branch owns are dimmed (dark grey). Owners are
  the local branches plus each main branch resolved outside them (e.g. `origin/main`, so the base still shows
  without a local `main`); `main`, `master` and those are main. The owner is the branch whose route to the
  commit is smallest by, in turn: fewest merges stepped into (a second or later parent); a main branch; fewest
  commits; `HEAD`'s branch; local before remote, then by name. So a branch nested in another's history owns its
  own stretch, a merged branch keeps its commits while it exists, and once deleted they fall to the branch that
  merged them; on `main` level with `origin/main`, nothing is dimmed. Colours (blue, magenta, light blue, light
  magenta, light cyan, clear of the hash colours and `HEAD`'s cyan) go round, main branches aside, in the order
  branches first own a loaded commit, so they can shift when a branch appears above. Read per log read with one
  `git rev-list --parents --stdin` from every branch tip, stopped at the loaded history's parents; an unrelated
  (orphan) branch is walked in full.
- Forks: walking `HEAD`'s first parents down the loaded history, a dim `-- <branch> --` row goes above each
  commit where the owner changes to another branch, so a stack shows `-- feat1 --` then `-- main --`. The rows
  are not selectable: `j`/`k` move by commit.
- Refresh: whenever the status refreshes (`r`, a return from nvim, leaving terminal input mode), the log is
  read again from the current `HEAD`, as many pages as were loaded, and one more if the selected commit is
  not among them. It is kept as is when neither `HEAD` nor any ref (the whole `for-each-ref` output, upstreams
  included) moved. The selected commit stays selected by full hash; when it is no longer among them (a reset
  or branch switch), the top row is selected and an open commit's files are closed back to the log. The log
  is read with the status, on the refresh worker (see Files list, Refresh). A log read with fewer pages than
  have been loaded since it was asked for, or lacking a commit selected since, is dropped and read again.
  Staging or unstaging (`space`) re-reads the status only: it cannot move `HEAD`, so a commit made outside
  gunt appears in the log on the next refresh.
- Enter on a commit lists that commit's changed files in the Files list's slot (title: abbreviated hash and
  subject), as a tree like the Files list's (see File tree), each file with its status letter in yellow
  (renames `old -> new`); directory rows are uncoloured. Esc puts the Files list back and returns to the log
  with the commit still selected. The files and diffs compare the commit with its first parent (a merge shows
  what it brought into the branch); a root commit compares with the empty tree, whose id comes from
  `git hash-object -t tree /dev/null` so SHA-256 repos work. The parent comes from the log's own `%P`, so
  Enter runs no `rev-list`. Files: `git diff-tree -r -z -M --name-status <parent> <commit>`, read on a
  worker thread (traced as `changes`): until it answers the title ends `(loading)`, the list is empty, and
  keys typed meanwhile act once it lands. A file's diff:
  `git diff -M <parent> <commit> -- <paths>` with the same format-pinning flags as the other diffs
  (`DIFF_FLAGS`: no colour, external or textconv drivers, short submodules, fixed context), both paths for a
  rename and the selected file's section picked out as `FileDiff::parse_rename` does (a pathspec also matches
  a directory's contents, so `a` can bring in `a/c`). It is shown and navigated in the diff pane exactly as
  the Files list's diffs (hunk keys, scrolling). Highlighting takes old from the parent and new from the
  commit. A directory row's diff is every file under it, in tree order, each under a header of its yellow
  letter and full path, as the Files list's directory diff is: one `git diff --no-renames <parent> <commit>
  -- <dir>` split per file, and a rename's diff read on its own as above. `e` on a directory row says
  `<dir>/ is a directory - select a file`.
- `e` on a commit file opens the worktree file as `e` does elsewhere (refused when the worktree no longer has
  it). When the diff has a hunk (binary, mode-only, empty and pure-rename changes have none), gunt then puts
  the cursor on the first line of the selected hunk's target in the commit, clamped to the buffer's last
  line; the file may have changed since the commit, so the line is where it was then. This is the one `e`
  that sets a cursor. Back from nvim, the same commit file and hunk stay selected; nothing is remapped, as
  the commit's diff cannot change. `e` on a commit row says `Enter to list the commit's files`.
- `^j`/`^k` in the Files list, the log or a commit's files move the selection half the list's visible rows
  (at least one), clamped to the list, and show the newly selected row's diff as `j`/`k` do.
- Read-only: staging keys do nothing in the log or a commit's files.
- A failing git command shows its error in the diff pane (for a file) or in place of the list (for the log or
  a commit's files), never a crash.

**Commit (`c`)**
- `c` in any pane, outside the terminal's input mode, opens a one-line `Commit message` prompt over the panes,
  which all lose their focused outline, with the terminal cursor after the message. Typed characters append,
  Backspace deletes the last one, Esc closes the prompt; a key held with Ctrl, Alt or Super does nothing, so
  Ctrl-c neither quits nor types. A message wider than the prompt shows its end.
- Enter runs `git commit -m <message>` on a thread of its own (hooks can be slow) with stdin closed, so a hook
  cannot read gunt's terminal, and stdout and stderr in one pipe: git says `nothing to commit` on stdout
  (`builtin/commit.c` runs the status on stdout) and runs hooks with their stdout sent to stderr (`hook.c` sets
  `stdout_to_stderr`; git master, 2026-12-04). The status line says `committing...` meanwhile,
  and `c` again says `a commit is already running`. Traced as a `git` span, subcommand `commit`, with an
  `outcome` of `made` or `refused`; the message is not recorded.
- Either way, both lists are refreshed, as a hook may change files. On success the message is cleared and the
  new commit is at the top of the log. On a refusal (a non-zero exit) the diff pane is titled
  `Commit refused` and shows everything git and its hooks printed, from the top, long lines wrapped, scrolled
  with `^d`/`^u` in any pane (the Terminal pane's included); the next other key returns it to the diff. The
  message is kept for the next `c`, as it is across Esc.
- `q` while a commit runs says `a commit is running - quit once it finishes` and stays: quitting would close
  the pipe git and its hooks write to, and a hook that then prints dies of SIGPIPE.
- An empty message is git's to refuse (`Aborting commit due to empty commit message.`).
- Known limits: pasting several lines commits at the first newline, as bracketed paste is off; a GPG signing
  prompt in the terminal (pinentry-curses) has no terminal to draw on (UNVERIFIED); staging while a commit runs
  can fail on `index.lock`, and says so.

**Push (`P`)**
- `P` in any pane, outside the terminal's input mode, runs `git push --porcelain` for the current branch on a
  thread of its own, stdin closed and stdout and stderr in one pipe, as commit does. The branch and its remote
  are read on that thread too, so `P` never waits on git. The status line says
  `pushing...` meanwhile; `P` again says `a push is already running`, and `q` says `a push is running - quit
  once it finishes` and stays. Traced as a `git` span, subcommand `push`, with an `outcome` of `pushed`,
  `rejected` or `refused`.
- Where: only the current branch, as `refs/heads/<b>:refs/heads/<b>`, so `push.default` (`matching` among them)
  never moves another branch, and a branch tracking a differently named one (`feat` on `origin/main`) pushes to
  its own name. The remote is the first of `branch.<b>.pushRemote`, `remote.pushDefault` and `branch.<b>.remote`,
  git's order; with none configured, the only remote, else `origin`, else the status line says there is no remote
  to push to. A branch with no `branch.<b>.merge` is pushed with `--set-upstream`. On a detached `HEAD` the status
  line says `HEAD is detached; check out a branch to push it`.
- No prompts: `GIT_TERMINAL_PROMPT=0`, and ssh with `-o BatchMode=yes` appended to the command git would run
  (`GIT_SSH_COMMAND`, else `core.sshCommand`, else `ssh`; git's order in `connect.c`). Credentials must come from
  a credential helper or ssh-agent. `GIT_SSH` alone is left as it is, as it may not take ssh's options.
- Pushed: both lists are refreshed, so the log shows the remote-tracking ref at the new commit.
- Refused: the diff pane is titled `Push refused` and shows everything git, its hooks and the remote printed,
  as for a refused commit.
- Rejected for want of force (a porcelain line `!<tab><from>:<to><tab>[rejected] (non-fast-forward)`, after an
  amend or a rebase): shown as a refusal, and the status line asks `push rejected as not a fast-forward - force
  it with lease? y/n`, over any message. While keys go to the commit message or the shell, the question waits
  until they no longer do, so a `y` typed there forces nothing. `y` pushes the rejected branch again with
  `--force-with-lease`, even if
  `HEAD` has moved since; `^d`/`^u` scroll and keep asking; any other key is a no and does nothing else. A
  refused commit arriving meanwhile replaces the question. A rejection for `fetch first` (remote commits never
  fetched) is not offered force, as `--force-with-lease` would refuse it too.
- Known limits: a `GIT_SSH_COMMAND` or `core.sshCommand` that is not OpenSSH-compatible (plink) fails on the
  appended `-o`; a `GIT_SSH` program, or an explicit `-o BatchMode=no` in the ssh command, can still ask on the
  terminal; that `GIT_TERMINAL_PROMPT=0` stops an HTTPS username prompt is UNVERIFIED by test.

**Files list**
- One list, titled `Files (<n>)` with `n` the number of paths, replaces the Unstaged and Staged lists: one
  row per path git's status reports, in its order. A row's code is two characters, as lazygit and porcelain
  show them: the staged change's letter in green (a space when the index matches `HEAD`), then the unstaged
  change's letter in red (a space when the worktree matches the index). Untracked is `??` and a conflict its
  two-letter code (`UU`), both red. Records for the same path coalesce into one row at the first one's
  place: a staged deletion with the path untracked again (`git rm --cached`) is green `D`, red `?`, with
  both diff sections; `??` is only for an untracked path with no staged change. The name is green when the
  file has no unstaged change, else red; a rename shows `<from> -> <name>`, `<from>` being the staged
  rename's full original path.
- Diff: a file changed on one side shows that side's diff as before, titled `Unstaged: <path>` or
  `Staged: <path>`. A file changed on both is titled `Unstaged + Staged: <path>` and stacks two sections,
  each opened by a header row (`unstaged`, `staged`): its unstaged diff, then its staged diff, each read,
  highlighted and failing exactly as alone. The staged section's header, its `+`/`-` signs and, unhighlighted, its
  changed lines' text are yellow; highlighted, its changed lines keep their syntax colours on the `DiffAdd` and
  `DiffDelete` backgrounds mixed a quarter of the way to yellow. So it reads apart from the unstaged one (magenta
  header, green and red) once its header is scrolled off; the same holds for such a file in a directory's diff.
  j/k walk the hunks of both sections in order; `^d`/`^u` scroll.
  While rows are below the view, the pane's bottom border shows U+25BC (a down triangle), centred; this holds
  for every diff, a directory's and a refusal's too.
- Hunk and line staging, in the focused diff pane: `space` stages the selected hunk of the unstaged section,
  or unstages one of the staged section; the cursor then stays at the same hunk index, clamped. `v` enters
  line mode with an anchor at the hunk's first changed line: j/k move a line cursor through the section,
  across its hunks but never into the other section, and the range from anchor to cursor is shaded (nvim's
  `Visual` background once highlighted, keeping the syntax colours), the cursor line's +/- sign reversed;
  `^d`/`^u` move the cursor half a page with the view, and the view always keeps the
  cursor in sight, a resize included. `v` in line mode drops the anchor (or sets it at the cursor), so the
  cursor line alone is the selection; `space` stages or unstages the selected changed lines, then returns to
  hunk mode. Esc leaves line mode, then the diff. A commit's diff is refused (`a commit's diff cannot be
  staged`), and entries T14 rejects are refused with its message. A reload (a refresh, the return from nvim)
  returns the pane to hunk mode, since a line selection may not fit the new diff. `space` while a newer diff
  is loading waits for it, and stages nothing, saying `the diff changed; select again`, when it dropped the
  line selection or the selected hunk is no longer the same hunk of the same file on the same side.
- Diffs are read on a worker thread, so moving through a list never waits on git. Until the selected row's
  diff is read, the pane keeps the last diff, titled `Diff (loading)`. The worker skips requests already
  superseded, and a diff for a row already left is never shown. Keys that act on the hunks (Enter, the hunk
  keys, `e` at a commit's hunk) and the return from nvim wait for the selected row's diff first. Traced, the
  reads appear on the worker's thread.
- `space`: a file with an unstaged change (untracked included) is staged in full; a file with only staged
  changes is unstaged. A conflicted file is refused as before, and so is an untracked nested repository.
  Staging is `git add -A` over the file's path alone (a staged rename's original path is in neither the index
  nor the worktree, its deletion already staged, and `git add` fails on a pathspec matching nothing), as
  `:(literal)<path>` followed by `:(exclude,literal)<path>/`: a pathspec also matches entries under a
  directory of that name (an untracked `d/p/q` beside a deleted `d/p`), and the exclude keeps them out
  (checked live with git 2.56.0). A submodule or symlink gets no exclude: `sub/` excludes the submodule
  itself, and git refuses a pathspec beyond a symlink. The
  pathspecs go on stdin (`--pathspec-from-file=- --pathspec-file-nul`), without `--literal-pathspecs`, which
  turns the exclude off, and with `GIT_LITERAL_PATHSPECS` unset. Unstaging uses exact paths, never
  pathspecs: the file's index paths (its path, and a staged rename's original path) are read from `HEAD`
  with `git ls-tree` and written in one `git update-index --index-info`, each restored to `HEAD`'s blob or
  gitlink, or removed where `HEAD` has none.
- A submodule's row stays red while its contents are modified or untracked: `space` can stage only its
  commit (the gitlink), and the rest is done inside the submodule (git-scm.com/docs/git-status: such content
  "cannot be added via git add in the superproject").
- `e` from the Files list, and the return from nvim, behave as in the flows above.

**File tree**
- Applies to the Files list and an open commit's files, which share one view. The tree is the default view.
  `` ` `` in either switches both between tree and flat (git's order, full-path rows), for this run of gunt
  only; each keeps its own collapsed directories and selection.
- Rows: the paths (a rename's new path) build a tree of directories and files. A directory comes
  before the files beside it; directories, and files, are each in git's byte order of their paths. A
  directory whose only child is a directory shares its row with it (`src/ui`), repeatedly. Each row is
  indented two columns per level. A directory row is a glyph, U+25BE when expanded and U+25B8 when
  collapsed, then its name (the folded chain relative to its parent row), green when no file under it has
  an unstaged change, else red. A file row is as above.
- Collapse: Enter on a directory row collapses or expands it, hiding or showing every row under it. The
  list keeps its set of collapsed directories by full path across refreshes. A path that stops being a
  directory row is forgotten, so it comes back expanded.
- Selection is a row: a file by path or a directory by path. A refresh keeps the selected row where it is
  still listed, else the same index clamped. Switching to flat keeps a selected file and turns a selected
  directory into its first file in tree order; switching to the tree keeps the file and expands its
  collapsed ancestors. Selecting a file for gunt's own reasons (the return from nvim) expands its collapsed
  ancestors first.
- Refresh: the status (and, for a full refresh, the log) is read on a worker thread named `refresh`, so keys
  never wait on it. The first read at startup goes there too, so gunt draws before git answers: until it
  lands the Files list and the log are empty and titled `Files (loading)` and `Log (loading)`, LSP warm-up
  waits for it, and a failing read shows in the status line rather than ending gunt. Until it answers, both
  lists stay as they were and keys act on them; the answer is
  applied to the selection and focus as they are when it lands. Refreshes asked for meanwhile merge into
  one: the log is read if any asked for it, and the index's stat data is saved if any asked to save it.
  After 250ms the status line says `refreshing...` (below a message and `committing...`). `space`, in the
  Files list or the diff, waits for a pending refresh first, so it decides on the status git now reports.
  The staging it decides on then runs on the same worker, in the order asked for and never merged away, before
  the status read that follows it, so keys never wait on git there either; a failure is shown in the status
  line when that read lands. A commit waits for staging still queued, so it commits what was staged before it,
  and so does `q`, which stays to show a failure instead of quitting.
  Traced as `refresh` and `refresh_log` spans on the worker's thread, and each staging as a `stage` span.
- Directory diff: the diff pane, titled `<dir>/ (<n> files)` (`1 file` for one), shows each file under the directory
  (collapsed ones too) in tree order: a header row with its two-character code and full path, then its diff
  exactly as selecting that file shows it (both sections for a file changed on both), or its error. It is
  read with one diff of the directory per side through the existing side-aware command (`DIFF_FLAGS`,
  `--cached --diff-filter=u` for staged, renames off), split per file as `FileDiff::parse_path` does, plus the existing
  per-file call for each rename and each untracked file. A single file's diff picks its section out with
  `parse_path` too, as a commit file's does: a deleted file `d/p` beside a new `d/p/q` otherwise fails as
  more than one file, since a pathspec matches a directory's contents. Hunk keys do not apply (Enter
  collapses); `^d`/`^u` scroll.
- `space` on a directory: decides once for the whole directory, then applies that to every file under it.
  When any file under it has an unstaged change, stages every file under it in one `git add -A`; otherwise
  unstages every file under it in one `git update-index --index-info`. Each file gets the pathspecs or paths
  a single file's `space` uses for that operation, except that a file with another selected file under its
  path (a deleted `d/p` beside an untracked `d/p/q`) gets no exclude, and the files under it are left to its
  pathspec: an exclude applies to the whole command, and git refuses a path beyond a symlink. A fully staged
  file beside an unstaged one is therefore left staged, not unstaged as its own `space` would. The directory
  itself is not a pathspec: it would also reset the source of a rename out of the directory, listed
  elsewhere. With a merge conflict or an untracked nested repository under it, nothing changes and the
  status line names the first such path, as `space` on that file would.
- `e` on a directory row says `<dir>/ is a directory - select a file`; so does `e` from the terminal pane
  when the Files list was the last focused list and has a directory selected.

## Tech Stack

- Rust 2024 edition, stable toolchain.
- ratatui 0.30 with crossterm 0.29 (TUI).
- tokio 1 (async runtime, child processes).
- nvim-rs 0.10, tokio feature (msgpack-RPC over the embedded child's stdio).
- rootcause 0.13 (errors).
- Tests: proptest 1, insta 1 (snapshots of rendered TUI buffers only).
- Terminal pane: portable-pty 0.9, vt100 0.16 (the version tui-term renders), tui-term 0.3 (ratatui widget
  over a `vt100::Screen`). Each vetted when added. Also used by the latency harness. Key encoding to xterm
  sequences is hand-rolled: none of these crates encodes input.
- External: `git` >= 2.25 (porcelain v2 `-z`, `GIT_OPTIONAL_LOCKS` so reads never take `index.lock`, and
  `git add --pathspec-from-file`, which stages a directory of any size in one command; checked at startup),
  `nvim` >= 0.11. The exception is the status of a full refresh (`r`, back from nvim, out
  of the terminal pane): it runs under git's default (or the user's own `GIT_OPTIONAL_LOCKS`), saving the stat
  data it refreshed, else every later status rehashes each file touched but unchanged since the index was last
  written. Measured: 3,000 such files, ~330ms per status before, ~16ms after. A git command the user runs at
  that instant can fail on `index.lock`. Status is read with `--untracked-files=normal`, so git's untracked
  cache (stored in that mode by default) is used. The untracked directories it reports are expanded with
  `git ls-files --others --exclude-standard`, batched under 256 KiB of pathspecs per call, giving the same
  file list as `--untracked-files=all`. So is each path whose file has an unstaged deletion and which is now
  a directory: normal mode lists nothing under it (`d/p/q` under a deleted `d/p`), and `-uall` does. Such
  files are put among the untracked ones in byte order, as `-uall` lists them.
- Licence: MIT OR Apache-2.0.

Git operations shell out to the `git` CLI so the user's config, hooks, filters, attributes and fsmonitor
apply. Line staging generates a patch and runs `git apply --cached` (unstaging: `--reverse`). The patch carries
lines only: a mode change on the same file stays unstaged until the whole file is staged. A diff prints each
run of changed lines as its `-` lines then its `+` lines, so unstaging a `-` line of a run whose `+` lines stay
staged puts it back before them, wherever it was; lazygit's line staging has the same limit.

## Commands

```
Build:    cargo build
Run:      cargo run -- [path-to-repo]
Test:     cargo test
Lint:     cargo clippy --all-targets -- -D warnings
Format:   cargo fmt --check
Timing:   GUNT_LOG=switch cargo run -- [path]   (writes switch timings to the gunt log file)
Trace:    GUNT_TRACE=<dir> gunt [path]   (writes a Chrome-format trace of gunt's spans to <dir>; open in
          ui.perfetto.dev)
          (also nvim_stall events: nvim's main loop 200ms+ late, with the autocmds that fired meanwhile)
          (git spans name the subcommand and the output's size in bytes, never paths; nvim_wait spans name
          what a switch or quit waited on nvim for: Start, Answer or Quit)
Profile:  samply record gunt [path]     (release builds keep line tables, so samples name functions and lines)
```

## Project Structure

```
Cargo.toml
src/main.rs            -> thin entry: args, terminal setup, run App
src/lib.rs             -> library root so integration tests drive real code
src/app.rs             -> App state, event loop, key dispatch
src/switch.rs          -> gunt <-> nvim handover (terminal restore, remote-ui spawn, resume)
src/git/mod.rs         -> Repo (git CLI wrapper)
src/git/status.rs      -> porcelain v2 parsing
src/git/diff.rs        -> unified diff parsing: FileDiff, Hunk, DiffLine
src/git/log.rs         -> commit log pages and a commit's changed files
src/git/commit.rs      -> git commit of the index, with git's and its hooks' output
src/git/patch.rs       -> patch generation for hunk/line (un)staging
src/nvim/mod.rs        -> Server lifecycle and RPC handle
src/nvim/highlight.rs  -> span requests and caching
src/nvim/gunt.lua      -> Lua run inside the server (keymap, quit override, highlight)
src/terminal.rs        -> shell on a pty, reader thread, vt100 parser, key encoding
src/ui/                -> status list, diff view, terminal pane, status line widgets
tests/                 -> integration tests (temp git repos, headless nvim)
specs/gunt_laws.md     -> laws referenced by property tests
docs/ideas/gunt.md     -> idea one-pager
```

## Code Style

ASCII-only source. Australian English in identifiers, comments and messages. Comments only where the code
cannot speak, wrapped at 120. Member functions on the owning type, iterator chains over loops, rootcause
for errors, no `unwrap`/`expect` in production code without a justifying comment.

```rust
use std::ops::RangeInclusive;

use rootcause::prelude::*;

pub struct Hunk {
    /// New-side lines gunt navigates to and matches against: the added lines, or for a deletion-only hunk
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
  hunk near the next one, pure-deletion hunks). Worktree-to-index and buffer-to-disk line mapping.
- **Laws** (proptest, IDs in `specs/gunt_laws.md`), generated file contents and edits, run against real
  `git` in a temp repo. Index state is compared as `git ls-files --stage -z` (mode, blob id, stage, path),
  never as raw `.git/index` bytes, which carry cache metadata. Line laws apply to text files with at least
  one hunk; mode-only changes, empty files, binary files and submodules are file-level only and covered by
  example tests.
  - `STAGE-ROUNDTRIP`: staging any line selection then unstaging the lines it changed restores the
    `ls-files --stage` entries exactly, wherever the staged diff can show those lines in their order (the
    exceptions are listed with the law).
  - `STAGE-ALL`: staging every line of every hunk of a file whose mode is unchanged produces the same entry
    for that file as `git add <path>`.
  - `STAGE-ISOLATION`: staging a selection never changes the worktree, and never changes the entries of
    other files.
  - `STAGE-SUBSET`: diffing the file's index blob before and after staging selection S yields exactly the
    lines in S, whatever was already staged.
- **Integration** (`tests/`): against `nvim --clean --embed --headless`, with no user config:
  highlight spans for a Lua fixture (bundled parser), before the diff overlay, equal what nvim itself
  renders for the same snapshot buffer. The oracle is an RGB test UI attached with
  `nvim_ui_attach(w, h, { rgb = true, ext_linegrid = true })`, reading each cell's attributes from
  `grid_line` and `hl_attr_define` events. The diff overlay is checked separately: changed lines carry the
  DiffAdd/DiffDelete background with syntax foregrounds and attributes unchanged. Also: `e` places no
  cursor; the return keymap exists after `VimEnter`; the quit override detaches rather than exits; quitting
  gunt with a modified buffer prompts instead of stopping the server.
- **Terminal pane**: unit tests for the focus cycle, input-mode routing (gunt keys inert in input mode, Esc
  Esc leaves, a held Esc is sent before the next key or at its deadline, with time passed in rather than
  slept) and key encoding against xterm's documented sequences. Integration tests on a real pty running
  `/bin/sh`: output appears on the parsed screen without a key press; a resize is seen by `stty size`; an
  exited shell is reported and restarts; output written while nothing draws is on screen afterwards.
- **Manual, per release**: switch timing in Ghostty, kitty and iTerm2 with a real config, recorded in the
  PR.
- No tests that restate the implementation or assert library behaviour. Snapshot tests only for rendered
  widgets, not for logic.

## Boundaries

- Always: run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` before
  calling work done; mark claims about nvim, git or terminal behaviour UNVERIFIED until backed by their docs
  or a live run; keep the user's working tree and index untouched except through an explicit stage/unstage
  action.
- Ask first: adding a dependency not listed above; changing the minimum nvim version; any change to how gunt
  handles the user's nvim config (e.g. `--clean`, extra `-u`); writing to user files or global git config.
- Never: run git commands that move HEAD, rewrite history, or discard changes, except `git commit` of the
  index on the user's `c` and Enter; bundle syntax grammars; leave a server or socket behind after gunt exits.

## Success Criteria

1. Every user story above passes as a manual walk-through on macOS and Linux with nvim 0.11 and a
   lazy.nvim-based config with an LSP attached.
2. Switch latency at most 100ms in each direction, median of 20 warm switches (LSP client already attached
   to the target workspace), in Ghostty, kitty and iTerm2:
   - gunt to nvim: from gunt reading the `e` key event to the first complete nvim frame (buffer text and
     cursor in the opened file) being written to the terminal.
   - nvim to gunt: from the `<leader>gg` handler running to gunt completing its first draw.
   The gunt-to-nvim end point is measured by a harness that runs gunt in a pty and timestamps the first output
   that parses to that frame. This excludes the terminal's own paint time (about one display frame).
   UNVERIFIED that the harness is feasible; see Open Questions. `UIEnter` timings in the `GUNT_LOG=switch`
   log are diagnostics only, not the acceptance measure.
3. When the LSP clients that apply to the target buffer (by filetype and root directory) are all client
   name and root pairs that have attached before in this session, the switch shows those same clients (same
   client ids) attached at `UIEnter` and starts no new client. Checked with `vim.lsp.get_clients { bufnr = 0 }`
   in the timing log. A switch that attaches any new pair, even under an already visited directory, is cold
   and excluded from criterion 2.
4. For every cell of the integration fixtures, gunt's pre-overlay style equals nvim's rendered style, and the
   overlay matches its rule, as defined in Testing Strategy.
5. All laws pass at 256 cases each in CI; any shrunk failure is kept as a regression case.
6. Quitting gunt with no modified buffers leaves no `nvim` process and no socket behind; with modified buffers
   it prompts first. On panic, SIGTERM or SIGKILL, no process or socket is left behind either.
7. On the last return, nvim's cursor line maps to the hunk containing it, or to the nearest hunk when the
   line is outside all hunks.
8. Terminal pane, walked through live in tmux:
   - With the terminal shown, Tab from Log focuses it; Tab again focuses Files. Focused but not in input mode, `q`
     and `e` act as gunt keys.
   - After Enter, `q`, Tab, Ctrl-c and a single Esc reach the shell; Esc Esc returns to gunt keys and the
     status shows a file created from the shell.
   - `sleep 1; echo done` shows `done` with no key pressed.
   - `cd` in the shell and a running `sleep 30` survive an `e` round trip; output written while in nvim is
     visible on return.
   - Resizing the terminal changes what `tput cols` reports in the shell.
   - `exit` shows the exit message, and Enter starts a new shell.
   - Quitting gunt, normally or by SIGKILL, leaves no shell process.
   - Criterion 2 still holds with the shell running. Checked black-box in tmux 3.8 only (send `e` or `\gg`,
     poll `capture-pane`, so about 12ms of tmux overhead is included), 20 warm switches, `--clean` nvim:
     median to nvim / back 59/79ms with the shell exited, 50/77ms idle, 50/73ms printing every 50ms.
9. Log pane, by tests against temp repos with real `git`, then walked through live:
   - The log lists `HEAD`'s commits in `git log` order; scrolling past 200 loads the next page with no
     duplicate or missing commit; an empty repo shows `no commits yet`.
   - A commit made in the terminal pane appears at the top after leaving input mode, with the previously
     selected commit still selected.
   - Enter on a root commit, a rename, a deletion and a merge lists the files `git show --first-parent`
     (`-m` for the merge) lists for it, and each file's diff matches its patch hunk for hunk.
   - `e` on a hunk in a commit file opens nvim on that file at the hunk's line; returning selects the same
     commit file and hunk. Esc returns to the log on the same commit.
10. File tree, by tests against temp repos with real `git`, then walked through live:
   - A repo with nested, single-child and sibling directories (including `src/ui` beside `src/uix`) renders
     the rows above; Enter collapses and expands, and the collapse survives `r`.
   - A directory's diff equals the concatenation of its files' diffs as each is shown alone, for a mix of
     modified, deleted, untracked, renamed-in, partly staged, binary and no-newline files.
   - `space` on a directory with an unstaged file leaves `git ls-files --stage` as `git add -A` of every file
     under it; with none, as unstaging each file under it alone. It touches no index entry but theirs and
     their rename sources (not `src/uix` beside `src/ui`, nor the source of a rename out of the directory),
     and changes nothing when one is conflicted.
   - `` ` `` toggles the list between tree and flat, keeping the selected file.
11. Files list, by tests against temp repos with real `git`, then walked through live:
   - Unstaged, staged, partly staged (`MM`), untracked, conflicted, staged-rename and `git rm --cached`
     files each show one row with the code and colours above; staging a file in full turns its name green.
   - `space` stages a staged rename that was edited again, and unstaging a file `src/p` leaves a staged
     rename of `HEAD`'s `src/p/q` staged.
   - A partly staged file's diff shows its unstaged then its staged section, each equal to that side's diff
     alone; j/k cross from the last unstaged hunk to the first staged one.
   - `space` on a partly staged file leaves the index as `git add -A <path>`; `space` again leaves it as
     `git reset -q <path>`.
   - Returning from nvim with the cursor in a staged-only hunk of a partly staged file selects that hunk.
12. Commit, by tests against temp repos with real `git`, then walked through live:
   - `c`, a message and Enter commit only the staged changes under that subject; the Files list keeps the
     unstaged ones and the log shows the new commit at the top.
   - With nothing staged, and with a pre-commit hook that prints and exits 1, nothing is committed, the diff
     pane shows git's or the hook's output, `^d` keeps it shown, and `c` reopens the prompt with the message.

## Decisions (2026-11-14)

- If no quit override is robust, the fallback is accepted: detect the server exiting, restart it on the next
  `e`, and show `nvim restarted - LSP cold`.
- Overriding an existing `<leader>gg` mapping with a one-time status-line notice is accepted.
- Commit was planned for v1.1 as `git commit` with `GIT_EDITOR` pointed at the hidden server. Replaced
  2026-12-04 by an inline one-line prompt (lazygit's `c`), chosen by the user with no amend and git's full
  output in the diff pane on a refusal: `GIT_EDITOR` needs an editor that blocks until the message is written,
  and nvim's `--remote-wait` is "Not yet supported by Nvim" (`doc/remote.txt`, nvim 0.12.4).
- Launched from inside nvim, v1 starts its own server; duplicate LSP servers are accepted for v1.
- `portable-pty` and `vt100` are approved as dev-dependencies for the latency harness, subject to vetting
  when added.
- 2026-11-16, terminal pane: bottom strip, shell started at launch, Esc Esc leaves input mode;
  `portable-pty`, `vt100` and `tui-term` approved as runtime dependencies, subject to vetting.
- 2026-11-17, log pane: a third left-column list in the Tab cycle; `HEAD` only, paged; Enter lists the
  commit's files (lazygit-style) rather than stacking every file's diff; `e` opens the worktree file at the
  hunk's line in the commit.
- 2026-11-17, file tree: lazygit-style tree in both status lists, single-child chains folded, Enter collapses,
  `space` stages a directory, a directory's diff shows every file under it, `` ` `` toggles tree and flat.
- 2026-11-17, files list: Unstaged and Staged merge into one Files list (lazygit's two-character code, name
  green once fully staged); a partly staged file's diff stacks unstaged then staged; `space` stages in full
  when anything is unstaged, else unstages; done before the directory diff and directory staging, which
  then build on it.
- 2026-11-24, open commit: its files take the Files list's slot as a tree like the Files list's (one shared
  tree/flat view, Enter folds, a directory row shows every file's diff); Tab skips the hidden Files list.
- 2026-11-24, log branches: ref labels after the hash (as `git log --decorate`) and lazygit's hash colour by
  reach, `HEAD`'s history only. Reach semantics taken from lazygit's `pkg/commands/git_commands/
  commit_loader.go` and `main_branches.go` (master); unlike lazygit, no upstream means local, not pushed.
- 2026-11-25, branch colour: subjects coloured by the owning local branch, computed in process (shortest route
  by merges, trunk, distance). `git name-rev` rejected: it prefers the shortest distance at equal merge hops,
  so a stale branch next to trunk history claims it, and `--annotate-stdin` turns off its date cutoff (git
  `builtin/name-rev.c`, master). The log moved to `--date-order` so that no loaded commit has an unloaded
  descendant (`rev-list-options.adoc`); without a commit-graph git then walks all of `HEAD`'s history for each
  page (`revision.c` sets `limited`), cost on very large repos UNVERIFIED.
- 2026-11-25, base and forks: own commits plain, main branches dimmed, a separator at each fork down `HEAD`'s
  first parents (each, for stacked branches). The fork point comes from ownership, as git records no branch's
  parent branch; remote mains count as owners so a repo with only `origin/main` still has a base.
- 2026-12-02, hunk scopes: shown in the hunk header (as git does), from treesitter with git's funcname context
  as the fallback; both chosen by the user. A scope is a node whose type ends in `_item`, `_definition` or
  `_declaration` and has a word such as function, method, class, impl, trait, struct, enum, interface, module or
  namespace: a heuristic, as no query nvim ships names definitions for every language. Known misses: grammars
  that name them otherwise (Ruby's `method`, JavaScript's arrow functions), and only a signature's first line is
  shown when it spans several.
- 2026-12-02, test code: by path conventions and treesitter definition names, shown as a tag and a tint; all
  chosen by the user. Names, not attributes, because clean nvim (the tests' config) ships no Rust, Python or Go
  parser to test attribute rules against. Known misses: a Rust `#[test]` fn neither named as a test nor in a
  `tests` module, test helpers with other names, and C, whose function definitions have no `name` field.
- 2026-12-03, fixed viewport: the terminal is a viewport fixed to the terminal's size, resized on crossterm's
  resize events and on the return from nvim. A fullscreen viewport asks for the size before every frame, and
  traces of key-repeat scrolling put frames of 30-113ms there, before rendering; why the ask blocks is
  UNVERIFIED.
- 2026-12-04, refresh off the main thread: a trace showed keys frozen for 1.5-6.8s while status and log were
  read on the main thread (`r`, the return from nvim, staging). Reads now run on a worker; `space` waits for
  a pending one, as staging decides on the status. The startup read stays on the main thread, as there is
  nothing to show before it. (Superseded 2026-12-09.)
- 2026-12-08, push: `P` pushes the current branch, setting an upstream (the only remote, else `origin`) where
  there is none; a non-fast-forward rejection asks y/n to force with lease; git and ssh never prompt. All three
  chosen by the user. Force is offered only for `non-fast-forward`, never for `fetch first`.
- 2026-12-08, terminal hidden by default: `t` shows it with the keys in the shell and hides it again; Tab skips
  it while hidden. Chosen by the user.
- 2026-12-08, staging and push off the main thread, one blob read per diff: a trace showed git spawns of
  230-300ms under load, paid on the key thread by `space` (`git add`, `git apply`) and `P` (`symbolic-ref`),
  and once per blob by highlighting. Untracked files' diffs stay one `git diff --no-index` each: git diffs one
  pair of paths per `--no-index` call, and diffing in gunt would lose git's binary detection and attributes.
- 2026-12-09, startup, Enter and quit latency, from traces: the first status and log read moved to the refresh
  worker, so gunt draws first (lists say `(loading)`); `discover` checks git's version beside `rev-parse`;
  nvim's version comes over RPC rather than from `nvim --version`; the log reads what is merged and pushed
  beside the commits; Enter on a commit takes the parent from the log and reads its files on a worker; quit
  asks nvim for unsaved buffers only once a UI was readied, and stops nvim after restoring the terminal.
  nvim still starts after `discover`, as it runs in the repository's root.

## Open Questions

1. Quit override mechanism: answered by spike T2. `ExitPre` plus a window swap cancels the quit, checked
   against `--clean`, LazyVim and the author's config (`docs/spikes/quit-override.md`).
2. Switch latency: the fake-pty spike measured about 1.05s per round trip, mostly after `:detach`. A fake pty
   that answers terminal queries brings it to about 80ms each way, so the 1s was query timeouts. Real
   terminals are still unmeasured (T1); if the target is unreachable, embedding nvim's grid (Not Doing in
   the one-pager) comes back.
3. Terminal pane: is holding a single Esc for up to 300ms acceptable in your shell (zsh vi-mode would feel
   it), or should a single Esc go through at once, accepting that the first of an Esc Esc pair also reaches
   the shell? And if tmux turns a quick Esc Esc into one read, is a second leave key (Ctrl-g) acceptable, or
   should the pair become Ctrl-g alone?
4. Terminal pane: the 16ms poll wakes gunt about 60 times a second while idle. Acceptable, or should the
   tick slow down when nothing has happened for a while?
5. File tree: answered. A directory's diff reads every untracked file under it, one git process each.
   Measured (release build, Apple silicon, git 2.56, serial): 300 untracked one-line files take about 2.7s,
   during which gunt does not respond to keys; 300 modified files of 300 changed lines each take about 140ms.
   Decided: read an untracked file's diff only once its header scrolls into view (T38).
6. Files list: answered. The left column splits two thirds Files, one third Log.
