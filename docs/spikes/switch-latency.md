# Spike T1: switch latency

Gate for Phase 1 (spec success criterion 2): both directions under 100ms median in real terminals, or stop and
replan around embedding nvim's grid.

## Method

`spikes/switch-latency.sh` (macOS only; needs nvim >= 0.11, `script`, perl and a POSIX shell, all of which
ship with macOS except nvim):

- Starts `nvim --headless --listen` with your config (`NVIM_ARGS=--clean` for a baseline) and maps
  `<leader>gg` to `:detach`.
- Each round sets the cursor over RPC, then runs `nvim --remote-ui` under `script -r`.
- **to nvim**: RPC sent to the first recorded output chunk by which the fixture's marker line has been
  written. `script -r` records microsecond timestamps per chunk (checked: chunks 59ms apart were recorded
  as 59.3ms apart).
- **back**: `<leader>gg` handler runs to a stand-in full-screen redraw finishing after the client exits.
  gunt's real resume also refreshes git status, so this is a floor.
- `UIEnter` is logged as a diagnostic only.

Run it outside tmux in each terminal; inside tmux it measures tmux's relay as well. Press `<leader>gg` each
time nvim appears, 20 times.

```
spikes/switch-latency.sh
```

## Dry run in a fake pty (not a result)

Python `pty`, nvim 0.12.4, `--clean`, 5 rounds:

| Fake pty                         | to nvim median / p90 | back median / p90 |
|----------------------------------|----------------------|-------------------|
| Answers no terminal queries      | 78.6 / 285.1 ms      | 1043.8 / 1110.3 ms |
| Answers DA1, OSC 10/11, DSR, DECRQM, kitty `?u` | 78.2 / 140.1 ms | 82.8 / 205.2 ms |

The ~1s detach cost seen in the earlier spike was nvim's TUI client waiting on unanswered terminal queries,
not detach itself. Real terminals answer them; the T16 harness must too.

## Results

| Terminal | Version | Config | to nvim median / p90 | back median / p90 | UIEnter median (diag) |
|----------|---------|--------|----------------------|-------------------|-----------------------|
| Ghostty  |         | user   |                      |                   |                       |
| Ghostty  |         | clean  |                      |                   |                       |
| kitty    |         | user   |                      |                   |                       |
| kitty    |         | clean  |                      |                   |                       |
| iTerm2   |         | user   |                      |                   |                       |
| iTerm2   |         | clean  |                      |                   |                       |

Frame observation worked in each terminal: (yes/no per terminal; a round with no marker frame is not counted,
and a terminal where none are counted fails the gate as unmeasurable)

### Inside tmux (2026-11-16)

tmux 3.8, nvim 0.12.4, 20 rounds each; the outer terminal was not recorded. Frame observation worked in every
round of all three runs.

| Run | to nvim median / p90 | back median / p90 | UIEnter median (diag) |
|-----|----------------------|-------------------|-----------------------|
| clean | 38.4 / 45.5 ms | 35.7 / 38.3 ms | 30.8 ms |
| user, normal pace | 82.1 / 569.9 ms | 43.3 / 590.7 ms | 73.7 ms |
| user, about 30s in nvim before the first return | 63.9 / 66.5 ms | 38.5 / 54.4 ms | 55.0 ms |

- **clean**: flat, every round 33-49 ms to nvim and 29-41 ms back.
- **user, normal pace**: round 1 took 2.5 s to nvim; rounds 2-7 took 440-630 ms each way; from round 10 on
  58-85 ms to nvim and 26-71 ms back. The medians hide this.
- **user, 30s wait**: round 1 took 520 ms to nvim; every later round 53-76 ms to nvim and 25-55 ms back.

The slow phase appears with the author's config but not with `--clean` in these tmux runs; whether it also
appears outside tmux is not measured. It passes with time rather than with the number of attaches (waiting
30 s with the UI attached removed it from round 2 on). A headless server with the same config and no UI
answered `--remote-expr 1` in under 100 ms from its second second, but that does not establish whether the
switch delays come from work a UI triggers. Which part of the config causes it is unknown.

For gunt: the server starts at gunt launch, which may allow it to warm before the first `e`; this has not been
measured, since the wait run waited with a UI attached. The first to-nvim measurement was about 2.5 s at
normal pace and 0.52 s in the wait run. T16 measures switches in gunt itself.

## Decision

Proceed (2026-11-16). The author works inside tmux, so the three tmux runs above stand in for the planned
per-terminal runs outside tmux, which were not done. All three medians are under 100 ms both ways. The slow
first phase with the author's config is left for T16 to measure in gunt itself.
