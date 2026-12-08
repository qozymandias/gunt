# gunt

Git Unified Nvim TUI: a lazygit-style terminal git UI for nvim users, where editing in nvim is the main action.

gunt keeps one nvim running in the background for as long as it is open. Press `e` on a file and you are in that
nvim, with your config and colourscheme, and language servers that stay running between trips. Leave nvim and
you are back in gunt with the status refreshed and, in the Files list, the hunk under your cursor (or the nearest
one) selected.

- Files list grouped by directory, as lazygit's tree; stage or unstage a file, a directory, a hunk or single lines.
- Diffs highlighted by your nvim's treesitter parsers under your colourscheme, with the enclosing scopes in hunk
  headers where treesitter finds them, and the headers of test-code hunks tinted.
- A commit log that marks which commits are on your branch and which are on the branch it was based on; open a
  commit to browse its files and diffs the same way.
- A shell pane along the bottom, shown and hidden with `t`, that survives trips into nvim and back.
- The status line shows what nvim's language servers are doing, so you know whether the next `e` lands warm.

## Install

```
cargo install gunt
```

Needs `git` 2.25 or newer and `nvim` 0.11 or newer on `PATH`. Highlighting needs nvim's treesitter parsers for
the languages you diff; without one the diff is shown plain and its title says `no highlighter`. Unix only.

## Usage

```
gunt [path]
```

Opens the repository containing the directory `path` (default: the current directory).

### Keys

"Any pane" excludes typing into the shell, where every key goes to the shell except a quick `Esc Esc`.

| Key | Where | Action |
|---|---|---|
| `Tab` / `Shift-Tab` | any pane | cycle Files, Log and a shown Terminal (with a commit open: its files and Terminal) |
| `t` | any pane | show the Terminal, with the keys in the shell; again, hide it (hidden at launch) |
| `e` | any pane | edit the selected file in nvim, where `nvim <file>` would open it; from a commit, at the hunk |
| `r` | any pane | refresh |
| `q` | any pane | quit; with unsaved nvim buffers, asks first (see below) |
| `c` | any pane | commit what is staged, with a one-line message (see below) |
| `P` | any pane | push the current branch (see below) |
| `Ctrl-d` / `Ctrl-u` | any pane | scroll the diff (the shell's scrollback in the Terminal pane) |
| `j` / `k`, arrows | Files, Log | move |
| `Ctrl-j` / `Ctrl-k` | Files, Log | move half a page |
| `Enter` | Files, Log | collapse or expand a directory; open a commit's files; select hunks in the diff |
| `Esc` | Log | close the open commit |
| `space` | Files | stage or unstage the file or directory |
| `` ` `` | Files, open commit | switch between the tree and a flat list |
| `j` / `k` | diff | move between hunks, or lines once `v` is pressed |
| `v` | diff | select lines from the hunk's first change; again, drop the range or start one at the cursor |
| `space` | diff | stage or unstage the hunk or the selected lines (not in a commit's diff) |
| `Esc` | diff | leave line selection, then back to the list |
| `Enter` | Terminal | type into the shell |
| `Ctrl-c` | Terminal | type into the shell, sending it the `Ctrl-c` |
| `Esc Esc` | Terminal, typing | press quickly to hand the keys back to gunt |

The quit prompt takes `w` (write all and quit), `d` (discard and quit), `r` (return to nvim) or `Esc` (cancel).
While gunt waits to enter nvim or to check its unsaved buffers, `Esc` or `Ctrl-c` stops waiting.

The commit prompt takes the message, `Enter` to commit and `Esc` to close it; the message is kept for the next
`c` until a commit succeeds. Your hooks run, and gunt will not quit until they finish. If git or a hook refuses,
the diff pane shows everything they printed, scrolled with `Ctrl-d` / `Ctrl-u` from any pane, until the next
other key. Pasting several lines commits at the first newline. GPG signing that asks for a passphrase in the
terminal (pinentry-curses) is likely to hang, as the prompt has no terminal to draw on (UNVERIFIED); use a GUI
pinentry or a cached passphrase.

`P` pushes the current branch, and only it, to the same-named branch on its push remote (`branch.<b>.pushRemote`,
else `remote.pushDefault`, else its upstream's remote). A branch without an upstream is pushed to the only remote,
else to `origin`, and that becomes its upstream. Neither git nor ssh may prompt, so credentials must come from a
credential helper or ssh-agent. A refused push is shown in the diff pane as a refused commit is. If the remote has
commits you rewrote (an amend or a rebase), gunt asks whether to force it: `y` pushes with `--force-with-lease`,
any other key leaves it.

In nvim, `<leader>gg` (normal mode), or `:q`, `:wq`, `ZZ` and the like on the last window, return to gunt.
Quitting with unsaved buffers follows nvim's own rules.

### nvim configuration

gunt's nvim loads your normal config and starts with no file. It sets `g:gunt` to `1`, so a config can check for
it, for example to leave `<leader>gg` to gunt. Config that acts on `VimEnter` for `nvim <file>` (opening a file
explorer, say) can hook the `User GuntEdit` autocmd instead, which fires once `e` has made the file current.

For example, with snacks.nvim:

```lua
-- Outside gunt, <leader>gg opens gunt in a float; inside gunt's nvim, gunt maps it to return.
if not vim.g.gunt then
    vim.keymap.set("n", "<leader>gg", function()
        Snacks.terminal("gunt", { win = { style = "float" } })
    end, { desc = "gunt" })
end

-- gunt's nvim reaches VimEnter with no file, so open the explorer when gunt opens one.
vim.api.nvim_create_autocmd("User", {
    pattern = "GuntEdit",
    callback = function()
        vim.schedule(function()
            if not Snacks.picker.get({ source = "explorer" })[1] then
                Snacks.explorer({ focus = false })
            end
        end)
    end,
})
```

If your config maps `<leader>gg` inside gunt's nvim, gunt overrides it and says so in its status line.

### Tracing

```
GUNT_TRACE=<dir> gunt
```

Writes a Chrome-format trace of gunt's spans to `<dir>` on exit; open it in https://ui.perfetto.dev. Git spans
name the subcommand and output size, not paths, but nvim stall events list the autocmds that fired, which can
include file names.

## Licence

MIT OR Apache-2.0, at your option.
