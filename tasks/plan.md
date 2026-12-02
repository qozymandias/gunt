# Implementation Plan: gunt v1

Spec: `SPEC.md`. Idea: `docs/ideas/gunt.md`. Tasks: `tasks/todo.md`.

## Overview

A Rust TUI over the `git` CLI, plus one persistent nvim server driven over RPC. v1 delivers: status list,
nvim-highlighted diff, stage/unstage by file, hunk and line, and a seamless `e` / `<leader>gg` round trip:
`e` opens the file as `nvim <file>` does, and the return lands on the hunk under nvim's cursor.

## Architecture Decisions

- **Spikes before code.** The two unverified assumptions the design rests on (switch latency, quit
  override) are tested first. A failed latency spike stops the plan: embedding nvim's grid replaces
  attach/detach and the plan is redone.
- **Library crate with a thin `main.rs`.** Integration tests and the latency harness drive the real code.
- **One line-selection patch generator.** Hunk staging is line staging with every line selected, so there is
  one code path and the laws cover both.
- **`Hunk::target` computed once at parse time** (needs the new-side line count) and shared by navigation and
  `hunk_at`, so the two cannot disagree.
- **All Lua lives in `src/nvim/gunt.lua`**, sent once per server start with `nvim_exec_lua`; Rust calls named
  functions in it. No plugin install.
- **Highlighting reads snapshots, never live buffers.** Unsaved edits cannot shift colours.
- **One row per path.** `Status` holds `files`, each with an optional staged and an optional unstaged
  `Entry`, coalesced by path in git's record order. The diff pane holds one section per changed side; a
  hunk index runs across sections, so hunk staging (T14/T15) stages a hunk in the unstaged section and
  unstages one in the staged section.

## Dependency Graph

```
T1 latency spike (gate) ----+
T2 quit-override spike -----+
                            v
T3 scaffold --> T4 status --> T6 TUI browse --> T7 file staging
            \-> T5 diff ----/        |
                                     v
                T8 server lifecycle --> T9 switch round trip --> T10 staged/dirty mapping
                        \-> T12 highlight engine --> T13 highlighted diff view
T5 --> T14 patch generator + laws --> T15 hunk/line staging UI
T9 --> T16 latency harness + timing log
all --> T17 CI --> T18 release walk-through
```

## Task List

### Phase 0: Prove the design (gate)
- [ ] T1: Switch latency spike in real terminals (human-run)
- [ ] T2: Quit override spike

### Checkpoint 0
- [ ] Median switch under 100ms in each direction in at least one real terminal, else stop and replan
- [ ] Quit mechanism chosen, or the restart fallback confirmed

### Phase 1: Foundation
- [ ] T3: Crate scaffold
- [ ] T4: Status parsing
- [ ] T5: Diff parsing, hunk targets, `hunk_at`

### Phase 2: Browse and file staging
- [ ] T6: TUI status list and plain diff view
- [ ] T7: File-level stage/unstage

### Checkpoint 1
- [ ] fmt, clippy, tests clean; stories 1 and 3 (file level) pass manually

### Phase 3: The nvim loop
- [ ] T8: nvim server lifecycle
- [ ] T9: `e` and return round trip (unstaged pane)
- [ ] T10: Staged-pane and dirty-buffer mapping
- [ ] T11: Hunk extmarks (removed: nvim stays plain)

### Checkpoint 2
- [ ] Stories 4 and 5 pass manually with a real config; no leaked nvim or socket after quit, panic, SIGTERM

### Phase 4: Highlighting
- [x] T12: Highlight engine with the RGB-UI oracle
- [x] T13: Highlighted diff view with overlay (manual check with 3 colourschemes pending)

### Phase 5: Hunk and line staging
- [x] T14: Patch generator and staging laws
- [x] T15: Hunk and line staging UI (manual story 3 pending)

### Checkpoint 3
- [ ] Laws pass at 256 cases; stories 2 and 3 pass manually

### Phase 5b: Terminal pane
- [x] T19: Shell on a pty
- [x] T20: Pane, focus cycle and redraw on output
- [x] T21: Input mode
- [x] T22: Shell lifecycle

### Phase 5c: LSP status
- [x] T23: LSP progress in the status line
- [x] T24: Warm the LSP at launch

### Phase 5d: Log pane
- [x] T25: Log list
- [x] T26: A commit's files and their diffs
- [x] T27: `e` from a commit file

### Checkpoint 5d
- [x] Story 8 and criterion 9 pass live

### Phase 5e: File tree
- [x] T28: Tree rows
- [x] T29: Tree selection, collapse and flat toggle in the app

### Phase 5f: One Files list (SPEC "Files list", story 1, criterion 11)
- [x] T32: Status as files, and file staging with isolated pathspecs
- [x] T33: One Files list in the app
- [x] T34: Stacked diff of a partly staged file
- [x] T35: Exact-path unstaging, and refusing an untracked nested repository

### Checkpoint 5f
- [x] Criterion 11 passes live

### Phase 5e (continued): File tree on the Files list
- [x] T30: Directory diff
- [ ] T38: Lazy untracked diffs in a directory diff
- [ ] T31: Stage and unstage a directory

### Checkpoint 5e
- [ ] Story 9 and criterion 10 pass live

### Phase 6: Measure and ship
- [ ] T16: Latency harness and switch timing log
- [ ] T17: CI
- [ ] T18: Release walk-through
- [x] T36: Opt-in tracing and release profiling
- [x] T37: Faster status and staging, from a real trace
- [x] T39: Saved index stat data and an unmoved log, from a real trace
- [x] T40: A busy nvim delays a switch instead of failing it
- [x] T41: nvim stalls in the trace, with the autocmds that ran in them
- [x] T42: Diffs load in the background, dropping selections already left
- [x] T43: Terminal pane scrollback

### Checkpoint: Complete
- [ ] Every success criterion in `SPEC.md` met and recorded

## Parallelisation

After T3: T4 and T5 in parallel. After T8: T9 and T12 in parallel. T14 needs only T5 and can run alongside
Phase 3. Everything touching `src/app.rs` is sequential.

## Risks and Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| Attach/detach slower than 100ms in real terminals | High | T1 gates the plan; fallback is embedding nvim's grid (replan) |
| No robust quit override | Medium | T2; accepted fallback is a visible restart with LSP cold |
| Latency harness reproduces the fake-pty artefact (unanswered terminal queries) | Medium | T16 harness answers DA1, OSC 10/11 and DECRQM queries; validated against T1's real-terminal numbers |
| User configs fight gunt (own `<leader>gg`, session plugins, auto-quit plugins) | Medium | T2 and T18 test against a lazy.nvim config, e.g. LazyVim |
| `git apply --cached` rejects generated patches on edge cases (no-newline, CRLF) | Medium | Laws in T14 with generators weighted toward those cases |
| `vim.diff` renamed to `vim.text.diff` in 0.12 | Low | Lua uses `vim.text.diff or vim.diff`; CI covers 0.11 and stable |
| A pathspec for a file also matches entries under a directory of the same name | Medium | T32: `:(exclude,literal)<path>/` beside each path, without `--literal-pathspecs`; tests stage `d/p` beside `d/p/q` and unstage beside a rename out |
| T33 leaves a partly staged file showing only its unstaged diff until T34 | Low | T33 and T34 land in the same turn; Checkpoint 5f checks both |
| Excluding `<path>/` also excludes a submodule `<path>`, and splits a rename `d/f` to `d` into two resets | Medium | T35: unstaging writes HEAD's exact entries with one `update-index`, no pathspecs |

## Open Questions

- None blocking. Spec Open Questions 1 and 2 are answered by T2 and T1.
