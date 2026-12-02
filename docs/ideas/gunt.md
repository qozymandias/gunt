# gunt

## Problem Statement

How might we make reviewing a git change and editing it in nvim one continuous loop, with LSP warm and diff
colours matching the editor?

## Recommended Direction

A Rust TUI (ratatui) owns one persistent, hidden nvim server (`--listen`) for the session. That server loads
the user's own config, so LSP, colourscheme and treesitter are theirs unchanged. gunt drives it over
msgpack-RPC.

- `e` suspends the TUI and runs `nvim --remote-ui --server <sock>` at the hunk's line. A key that gunt maps
  over RPC at startup runs `:detach`; the TUI resumes on the hunk containing nvim's cursor.
- Diff lines are highlighted by that same nvim (treesitter captures resolved through the user's
  colourscheme), so the git view matches the editor's treesitter layer and needs no bundled grammars.
- Hunks are placed in nvim as extmarks, so the diff stays visible after switching.

Why over lazygit + delta + `nvim-remote`: delta uses its own themes, not the editor's highlighting. lazygit's
`nvim-remote` preset does open at a line (`editAtLineTemplate` in lazygit's `pkg/config/editor_presets.go`),
but nothing brings you back to the hunk under nvim's cursor. Why over an nvim plugin: the git view stays a
fast standalone TUI.

## Key Assumptions to Validate

- [ ] Switching feels instant. A spike in a fake pty (`script`) measured about 1.05s per attach+detach,
      mostly after `:detach`; likely terminal-query timeouts in the fake pty. UNVERIFIED: measure in a real
      terminal (Ghostty, kitty, iTerm2) with a real config. If over about 150ms, revisit embedding nvim's grid.
- [ ] `:q`/`ZZ` in the attached UI can be made to detach rather than kill the server (`QuitPre` or a
      cmdline abbreviation). Test against popular configs.
- [ ] Deleted lines highlight correctly by loading the old blob into a scratch buffer. Test with injections
      (Markdown fenced code).
- [ ] gunt's composed treesitter spans match what nvim renders (checked against an RGB test UI's
      `hl_attr_define` cells). Spike showed captures are retrievable in 0.28ms for a small Lua file;
      compare on 3 colourschemes.
- [x] Minimum nvim version: 0.11 (`:detach` added in 0.11 per `news-0.11.txt`; `--remote-ui` in 0.9).
- [ ] A second nvim alongside a user's existing session duplicates LSP servers. Decide whether to reuse
      `$NVIM` when launched from inside nvim.

## MVP Scope

In: status list, nvim-highlighted diff, stage/unstage file/hunk/line, `e` into nvim, return key back to the
matching hunk, hunk extmarks in nvim.

## Not Doing (and Why)

- Embedding nvim's grid in a pane: a rendering project of its own. Only if attach/detach is too slow.
- nvim-hosted UI (plugin + float): the model that fails today.
- Commit, log, branches, rebase, stash, push: outside v1; the core loop is unproven.
- Own syntax engine (syntect or tree-sitter in Rust): defeats editor-matched colours.
- LSP semantic tokens, legacy `:syntax` and plugin extmarks in the diff: snapshots are not LSP-attached
  buffers; v1 reproduces the treesitter layer only.
- Windows and keymap configuration: v1 targets macOS/Linux with fixed keys.

## Open Questions

- How does a commit message get written without commit support? (`git commit` with `GIT_EDITOR` pointing at
  the hidden server?)
