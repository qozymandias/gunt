# Spike T2: quit override

Question: can `:q`, `:wq`, `:x`, `ZZ`, `ZQ` on the last window detach the UI instead of stopping the shared
server, without breaking those commands elsewhere?

Answer: yes. `spikes/quit-override.lua` (`ExitPre`), checked with nvim 0.12.4 against a real `nvim
--remote-ui` client in a pty by `spikes/quit-override-test.py`.

## Mechanism

- **`ExitPre`** fires on every path that would stop the server: typed, mapped (`:wq!<CR>`), `<Cmd>`, a
  plugin's `vim.cmd("q")`, `:qa`, `:wqa`, `ZZ`, `ZQ`. It does not fire for `:q` in a non-last window or in
  the cmdline window.
- **Cancelling**: nvim abandons the quit when an autocmd closed the quitting window
  (`before_quit_autocmds`, src/nvim/ex_docmd.c at v0.12.4). The handler splits the window, closes the
  original, then schedules `:detach`. `equalalways` is off and `winminheight`/`winminwidth` are 0 for the
  swap (restored even if it throws), so the split fits however the user set them; turning `equalalways`
  back on equalises, so the `winrestcmd()` taken first is replayed last. The buffer, cursor and window
  options carry over; the window id changes.
- **Modified buffers**: `ExitPre` runs before nvim's modified checks, before `:wqa`/`:xa` write (`:wq`/`:x`
  have already written), and cannot see `!`. `CmdlineLeave` + `nvim_parse_cmd` record the typed line's
  quit when it is the only quit and the last command (following `|` chains), and pass-through `ZZ`/`ZQ` maps
  record theirs (not installed over a user's own mapping). Every `:` line replaces the record. `QuitPre`,
  which nvim runs just before `ExitPre` on every quit, takes it for that quit only; the next `SafeState`
  also clears it. nvim's `check_changed_any()` is then reproduced:

| Command, modified buffers present | Result |
|-----------------------------------|--------|
| `:qa!`                            | all reverted (`:edit!`; unnamed buffers emptied), then detach |
| `:wqa`, `:xa`                     | `:wall` (keeping `:confirm`), then detach; a failed or declined write stays |
| `:q!`, `ZQ`, `:wq!`, `:x!`        | shown buffers reverted; hidden ones follow the rows below (nvim checks them) |
| `'autowriteall'`, `'confirm'`, `:confirm` | per buffer (see below): autowrite if set, then nvim's dialog |
| otherwise (`:q`, `:qa`, `:x`, ...) | left alone: nvim refuses (E37/E162), UI stays |
| quit not identified (see below)   | left alone: server may stop, gunt restarts it cold (accepted fallback) |

  Per buffer means nvim's order (current, this tab page, other tab pages, the rest), the dialog only for one
  still modified and only when confirming, stopping at the first left modified. Dialog answers as nvim: Yes
  writes without the `'readonly'` check and saves an unnamed buffer as `Untitled` (both put back if the
  write fails); No reverts; Save All writes the named, non-read-only buffers and the loop goes on to any
  left; Discard All reverts all; Cancel stays.

  Not identified: `vim.cmd("q!")`, a user's own `ZZ`/`ZQ` mapping, a quit inside `:if 1 | wqa | endif`, a
  line with several quits (`:q! | q`) or commands after its quit (`:qa | echo 1`). The UI detaches only once
  no modified writable buffer is left. Writes are `:silent` (errors and nvim's dialogs still show): a
  "written" message after a dialog otherwise holds a hit-enter prompt that delays the detach.

- **No UI attached** (gunt stopping the server over RPC): not intercepted.

## Results

Detached = client exited with status 0, server still answers RPC and has no UI attached; the harness first
checks the client attached. Each case starts a fresh server.

| Case | `--clean` | LazyVim starter | Author's config |
|------|-----------|-----------------|-----------------|
| `:q` / `:quit` unmodified | detach | detach | detach |
| `:q` modified | refuses E162 | refuses | refuses E162 |
| `:q!` / `ZQ` / `:qa!` modified | discard, detach | discard, detach | discard, detach |
| `:lua vim.cmd('q!')` modified | server stops | server stops | server stops |
| `:wq` / `:x` / `ZZ` modified | written, detach | written, detach | written, detach |
| `ZQ` / `:qa` unmodified | detach | detach | detach |
| `:qa` modified | refuses E162 | refuses | refuses E162 |
| `:wqa` / `:xa` modified | written, detach | written, detach | written, detach |
| `:wqa` / `:wq` write fails (read-only dir) | refuses E212 | refuses | refuses E212 |
| `:qa` with two windows | detach, both kept | detach, both kept | detach, both kept |
| `:q` with two windows | closes one, stays | closes one, stays | closes one, stays |
| `:q` in cmdline window | closes it, stays | closes it, stays | closes it, stays |
| `:q!` with a hidden modified buffer | refuses E162 | refuses | refuses E162 |
| `:q!` modified unnamed buffer | emptied, detach | emptied, detach | emptied, detach |
| `:echo 0 \| wqa` modified | written, detach | written, detach | written, detach |
| `'autowriteall'` `:q` / `:qa` / `ZZ` (hidden) modified | written, detach | written, detach | written, detach |
| `'autowriteall'` + `'confirm'` `:q` modified | written, no dialog, detach | same | same |
| `:confirm q` modified, Yes / Cancel | written, detach / stays | same | same |
| `'confirm'` `:qa` modified, No | reverted, detach | same | same |
| `'confirm'` `:wqa` read-only buffer, No | stays, still modified | same | same |
| `:confirm wqa` / `:confirm q` read-only buffer, Yes | written, detach | same | same |
| `:confirm q` unnamed buffer, Yes | saved as `Untitled`, detach | same | same |
| `:confirm qa` two modified, Save All | both written, detach | same | same |
| `:confirm qa`, Save All skipping a hidden read-only buffer, No on it | one written, detach | same | same |
| `'autowriteall'` + `'confirm'` `:q`, unnamed current, Cancel | stays, hidden buffer not written | same | same |
| `:q! \| q` over a modified buffer | refuses | refuses | refuses |
| mapped `:q!` (closing a split) then `vim.cmd('q')` | refuses | refuses | refuses |
| `:qa` with a window resized to 5 lines | detach, layout kept | same | same |
| `:q` with `winheight=winminheight=30` (split would hit E36) | detach | detach | detach |
| `<leader>q` (`vim.cmd("q")`) | - | - | detach |
| `<leader>wq` (`:wq!` map) | - | - | written, detach |
| `ZX` (`:qa` map) | - | - | detach |

LazyVim leaves `v:errmsg` empty because it routes errors through its notifier, and sets `'confirm'` by default
(which is how the autowrite-before-dialog order was caught). Its `auto_create_dir` autocmd creates missing
directories on write, so the write-failure cases use a read-only directory.

Rejected: cmdline abbreviations plus `ZZ`/`ZQ` maps (`spikes/quit-override-abbrev.lua`) failed 9 of 20
`--clean` cases. They miss `:quit`, `:qa`, `:wqa`, `:xa`, mapped and `vim.cmd` quits, detach on a modified
`:q` instead of refusing, and reject `:q!` with E477.

## Not covered

- Window sizes are checked only for one resized split under `:qa`.
- `:2q` where the counted window is not the current one (only possible alongside a help window). From the
  source, the swap would close the current window instead, the quit would go through and the server would
  stop (fallback). Untested.
- `E173` (more files in the argument list) is bypassed for unmodified quits.
- Plugins keyed by window id see a new window.
- If the swap itself throws (window too small even with zero minimums), the error shows and the quit goes
  ahead: the server stops and gunt restarts it cold.
- Undo history survives a revert (`:edit!` and emptying are undoable), so discarded text is recoverable with
  `u`, unlike after a real exit.
- Commands after a quit on the same line (`:qa | echo 1`) still run when the quit is cancelled or refused, as
  natively; the quit itself is not identified, so it is left to nvim.
- Yes on an unnamed buffer when a file `Untitled` exists: nvim asks to overwrite under `'confirm'`; here the
  write is expected to fail with E13 and leave the buffer unnamed and modified. UNVERIFIED, untested.

## Reproduce

```
spikes/quit-override-test.py spikes/quit-override.lua clean
spikes/quit-override-test.py spikes/quit-override.lua user
NVIM_APPNAME=lazyvim XDG_CONFIG_HOME=... XDG_DATA_HOME=... spikes/quit-override-test.py spikes/quit-override.lua lazyvim
```
