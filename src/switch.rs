//! The handover between gzy and nvim: `e` picks the file nvim should open, the terminal goes to `nvim --remote-ui`
//! until its UI detaches, and gzy then selects the hunk under nvim's cursor.

use std::{io::stdout, os::unix::ffi::OsStrExt, path::Path, process::Command, time::Duration};

use ratatui::{
    DefaultTerminal,
    crossterm::{
        execute,
        terminal::{EnterAlternateScreen, enable_raw_mode},
    },
};
use rootcause::prelude::*;

use crate::{
    app::{App, Flow, Focus},
    git::diff::{FileDiff, Side},
    nvim::{Attach, Buffer, Cursor, Edit, Revival},
    ui::sanitise,
};

/// How long the first `e` waits for nvim to finish starting. A heavy config can take seconds.
const STARTUP_LIMIT: Duration = Duration::from_secs(30);

impl App {
    /// `e`: nvim with the selected file open, as `nvim <file>` opens it. A commit's file opens at the selected
    /// hunk, at its line in that commit.
    pub(crate) fn edit(&mut self) -> Flow {
        let (entry, line) = match (self.focus, &self.log.files) {
            (Focus::Status(_), _) => (self.selected(), None),
            (Focus::Log, Some(_)) => (
                self.commit_file(),
                self.hunks()
                    .get(self.hunk)
                    .map(|hunk| *hunk.target().start()),
            ),
            (Focus::Log, None) => {
                self.message = Some("Enter to list the commit's files".to_owned());
                return Flow::Continue;
            }
        };
        let Some(entry) = entry else {
            return Flow::Continue;
        };
        let path = self.repo.root().join(&entry.path);
        // The worktree decides, not the status code: a conflict can be deleted on either side or both.
        if path.symlink_metadata().is_err() {
            let name = sanitise(entry.path.as_os_str().as_bytes());
            self.message = Some(format!("{name} is deleted - nothing to edit"));
            return Flow::Continue;
        }
        Flow::Switch(Some(Edit { path, line }))
    }

    /// Hands the terminal to nvim until its UI detaches, then resumes at nvim's cursor. nvim failing is shown
    /// in the status line; only failing to restore or re-enter the terminal is an error.
    pub(crate) fn switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        edit: Option<Edit>,
    ) -> rootcause::Result<()> {
        let attach = match self.prepare_switch(terminal, edit.as_ref()) {
            Ok(attach) => attach,
            Err(report) => {
                self.message = Some(report.format_current_context().to_string());
                return Ok(());
            }
        };
        ratatui::try_restore()?;
        let client = Command::new("nvim")
            .arg("--remote-ui")
            .arg("--server")
            .arg(&attach.server_name)
            .status();
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        terminal.clear()?;
        let place = match client {
            Err(err) => Err(report!("running nvim --remote-ui: {err}")),
            Ok(_) if !self.server.alive() => Err(report!("nvim exited; e starts it again")),
            // Its own message went to the screen gzy has just redrawn over.
            Ok(status) if !status.success() => Err(report!("nvim --remote-ui failed ({status})")),
            Ok(_) => self.server.place(),
        };
        match place {
            Ok(place) => self.resume(place),
            Err(report) => {
                self.refresh();
                self.message = Some(report.format_current_context().to_string());
                return Ok(());
            }
        }
        attach
            .notices
            .into_iter()
            .for_each(|notice| self.notify(notice));
        Ok(())
    }

    /// Restarts nvim if it has exited, waits for its startup (saying so on screen), and readies it for a UI.
    fn prepare_switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        edit: Option<&Edit>,
    ) -> rootcause::Result<Attach> {
        let revival = self.server.revive()?;
        if !self.server.started() {
            self.message = Some("waiting for nvim to start".to_owned());
            terminal.draw(|frame| self.render(frame))?;
            self.message = None;
            self.server.wait_started(STARTUP_LIMIT)?;
        }
        let mut attach = self.server.prepare_attach(edit)?;
        if revival == Revival::Restarted {
            attach
                .notices
                .insert(0, "nvim restarted - LSP cold".to_owned());
        }
        Ok(attach)
    }

    /// Back from nvim: refreshes, then selects the file at nvim's cursor and a hunk for its line: one containing
    /// the line in the focused list, else in the other list, else the nearest in the focused list, or in the
    /// other list when only that one has the file.
    pub(crate) fn resume(&mut self, cursor: Option<Cursor>) {
        self.refresh();
        let Some(cursor) = cursor else {
            return;
        };
        let place = cursor.place;
        let relative = place.path.strip_prefix(self.repo.root()).ok();
        if cursor.buffer == Buffer::Unsaved {
            let name = sanitise(relative.unwrap_or(&place.path).as_os_str().as_bytes());
            self.notify(format!("{name}: unsaved changes in nvim"));
        }
        let Some(path) = relative else {
            return;
        };
        // Only the status lists hold worktree files to find the cursor in.
        let Focus::Status(origin) = self.focus else {
            return;
        };
        let containing = [origin, origin.other()].into_iter().find_map(|side| {
            let located = self.locate(side, path, place.line)?;
            let hunk = located.diff.hunk_containing(located.line?)?;
            Some((side, located.index, Some(hunk)))
        });
        let chosen = containing.or_else(|| {
            [origin, origin.other()].into_iter().find_map(|side| {
                let index = self
                    .entries(side)
                    .iter()
                    .position(|entry| entry.path == path)?;
                // Selected even when its diff fails, so the diff pane says why.
                let hunk = self
                    .locate(side, path, place.line)
                    .and_then(|located| located.diff.hunk_at(located.line?));
                Some((side, index, hunk))
            })
        });
        let Some((side, index, hunk)) = chosen else {
            return;
        };
        if self.focus != Focus::Status(side) || self.list(side).selected() != Some(index) {
            self.focus = Focus::Status(side);
            self.list_mut(side).select(Some(index));
            self.diff_scroll = 0;
            self.hunk = 0;
            self.load_diff();
        }
        if let Some(hunk) = hunk {
            self.hunk = hunk;
            self.scroll_to_hunk();
        }
    }

    /// `path` in the `side` list, with its diff and worktree `line` in that diff's new-side coordinates. `None`
    /// when it is not listed or a diff fails.
    fn locate(&self, side: Side, path: &Path, line: u32) -> Option<Located> {
        let entries = self.entries(side);
        let index = entries.iter().position(|entry| entry.path == path)?;
        let diff = self.diff_of(side, &entries[index]).ok()?;
        let line = match side {
            Side::Unstaged => Some(line),
            // The unstaged list is current, as resume refreshes first; an untracked file's all-added diff leaves
            // it no index lines.
            Side::Staged => match self
                .entries(Side::Unstaged)
                .iter()
                .find(|entry| entry.path == path)
            {
                Some(entry) => self.diff_of(Side::Unstaged, entry).ok()?.to_old(line),
                None => Some(line),
            },
        };
        Some(Located { index, diff, line })
    }
}

/// A file found in one of the lists.
struct Located {
    index: usize,
    diff: FileDiff,
    /// nvim's cursor line on that list's side; `None` for a line only in the worktree, which the index lacks.
    line: Option<u32>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    use super::*;
    use crate::{app::Pane, nvim::Place, test_support::TempRepo};

    fn press(app: &mut App, code: KeyCode) -> Flow {
        app.handle(KeyEvent::from(code))
    }

    fn saved(path: PathBuf, line: u32) -> Option<Cursor> {
        Some(Cursor {
            place: Place { path, line },
            buffer: Buffer::Saved,
        })
    }

    fn edit_of(repo: &TempRepo, path: &str, line: Option<u32>) -> Edit {
        Edit {
            path: repo.path().join(path),
            line,
        }
    }

    /// 20 numbered lines in f.txt, committed; then a commit changing lines 2 and 17 and adding g.txt, opened in the
    /// focused log.
    fn open_commit(repo: &TempRepo) -> App {
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", &lines);
        repo.commit_all();
        repo.write(
            "f.txt",
            lines
                .replace("\n2\n", "\ntwo\n")
                .replace("17\n", "seventeen\n"),
        );
        repo.write("g.txt", "g\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);
        app
    }

    #[test]
    fn e_on_a_commit_file_opens_it_at_the_selected_hunks_first_target_line() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "f.txt", Some(17)))));
    }

    #[test]
    fn e_on_a_commit_file_without_hunks_opens_it_as_nvim_left_it() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;
        press(&mut app, KeyCode::Enter);

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "run.sh", None))));
    }

    #[test]
    fn e_on_a_commit_file_gone_from_the_worktree_is_refused() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        std::fs::remove_file(repo.path().join("g.txt")).unwrap();
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (Flow::Continue, Some("g.txt is deleted - nothing to edit"))
        );
    }

    #[test]
    fn e_on_a_commit_says_to_list_its_files_first() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        repo.commit_all();
        let mut app = repo.app();
        app.focus = Focus::Log;

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (Flow::Continue, Some("Enter to list the commit's files"))
        );
    }

    #[test]
    fn returning_from_a_commit_file_keeps_it_and_its_hunk_wherever_nvims_cursor_is() {
        let repo = TempRepo::new();
        let mut app = open_commit(&repo);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        app.resume(saved(repo.path().join("f.txt"), 2));

        assert_eq!(
            (
                app.focus,
                app.commit_file().map(|entry| entry.path.clone()),
                app.hunk
            ),
            (Focus::Log, Some("f.txt".into()), 1)
        );
    }

    /// 20 numbered lines, committed, then lines 2 and 17 changed in the worktree: two hunks, targets 2 and 17.
    fn two_hunks(repo: &TempRepo) {
        let lines = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        repo.write("f.txt", &lines);
        repo.write("g.txt", "g\n");
        repo.commit_all();
        repo.write(
            "f.txt",
            lines
                .replace("\n2\n", "\ntwo\n")
                .replace("17\n", "seventeen\n"),
        );
        repo.write("g.txt", "G\n");
    }

    #[test]
    fn e_opens_the_selected_file() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(flow, Flow::Switch(Some(edit_of(&repo, "g.txt", None))));
    }

    #[test]
    fn e_on_a_deleted_file_is_refused() {
        let repo = TempRepo::new();
        repo.write("gone.txt", "x\n");
        repo.commit_all();
        std::fs::remove_file(repo.path().join("gone.txt")).unwrap();
        let mut app = repo.app();

        let flow = press(&mut app, KeyCode::Char('e'));

        assert_eq!(
            (flow, app.message.as_deref()),
            (
                Flow::Continue,
                Some("gone.txt is deleted - nothing to edit")
            )
        );
    }

    #[test]
    fn j_and_k_in_the_diff_move_between_hunks_within_bounds() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        press(&mut app, KeyCode::Enter);
        let first = (app.pane, app.hunk);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        let last = app.hunk;
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('k'));
        let back = app.hunk;
        press(&mut app, KeyCode::Esc);

        assert_eq!((first, last, back), ((Pane::Diff, 0), 1, 0));
        assert_eq!(
            (app.pane, app.selected().map(|entry| entry.path.clone())),
            (Pane::Files, Some("f.txt".into()))
        );
    }

    #[test]
    fn enter_on_a_file_without_hunks_keeps_keys_on_the_list() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        let mut app = repo.app();

        press(&mut app, KeyCode::Enter);

        assert_eq!(app.pane, Pane::Files);
    }

    #[test]
    fn returning_selects_the_hunk_containing_nvims_cursor() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(saved(repo.path().join("f.txt"), 17));

        assert_eq!(app.hunk, 1);
    }

    #[test]
    fn returning_outside_every_hunk_selects_the_nearest() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        app.resume(saved(repo.path().join("f.txt"), 5));

        assert_eq!(app.hunk, 0);
    }

    #[test]
    fn returning_in_another_listed_file_selects_it() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(saved(repo.path().join("g.txt"), 1));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
        );
    }

    #[test]
    fn returning_from_an_unsaved_buffer_says_so() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(Some(Cursor {
            place: Place {
                path: repo.path().join("f.txt"),
                line: 17,
            },
            buffer: Buffer::Unsaved,
        }));

        assert_eq!(
            (app.hunk, app.message.as_deref()),
            (1, Some("f.txt: unsaved changes in nvim"))
        );
    }

    #[test]
    fn returning_picks_up_changes_made_in_nvim() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        repo.write(
            "f.txt",
            (1..=20).map(|n| format!("{n}\n")).collect::<String>(),
        );

        app.resume(saved(repo.path().join("f.txt"), 2));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
        );
    }

    /// 40 numbered lines, committed; lines 20 and 35 changed and staged; then 10 lines inserted at the top of the
    /// worktree. Staged targets 20 and 35 are worktree lines 30 and 45.
    fn staged_under_unstaged(repo: &TempRepo) {
        let lines = (1..=40).map(|n| format!("{n}\n")).collect::<Vec<_>>();
        repo.write("f.txt", lines.concat());
        repo.commit_all();
        let mut staged = lines;
        staged[19] = "twenty\n".to_owned();
        staged[34] = "thirty-five\n".to_owned();
        repo.write("f.txt", staged.concat());
        repo.git(["add", "f.txt"]);
        let inserted = (1..=10).map(|n| format!("new {n}\n")).collect::<String>();
        repo.write("f.txt", inserted + &staged.concat());
    }

    #[test]
    fn returning_inside_a_staged_hunk_reselects_it() {
        let repo = TempRepo::new();
        staged_under_unstaged(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        // Index line 20; unmapped, line 30 is nearer the second staged hunk.
        app.resume(saved(repo.path().join("f.txt"), 30));

        assert_eq!((app.focus, app.hunk), (Focus::Status(Side::Staged), 0));
    }

    #[test]
    fn returning_inside_a_hunk_of_the_other_list_selects_it() {
        let repo = TempRepo::new();
        staged_under_unstaged(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Tab);

        app.resume(saved(repo.path().join("f.txt"), 3));

        assert_eq!(
            (
                app.focus,
                app.hunk,
                app.selected().map(|entry| entry.path.clone())
            ),
            (Focus::Status(Side::Unstaged), 0, Some("f.txt".into()))
        );
    }

    #[test]
    fn returning_to_a_file_whose_diff_fails_selects_it() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        repo.write("a.txt", "a\n");
        let mut app = repo.app();
        press(&mut app, KeyCode::Char('j'));

        app.resume(saved(repo.path().join("f.txt"), 1));

        assert_eq!(
            (
                app.selected().map(|entry| entry.path.clone()),
                matches!(app.diff, Some(Err(_)))
            ),
            (Some("f.txt".into()), true)
        );
    }

    #[test]
    fn returning_to_a_file_untracked_since_its_staged_deletion_selects_it_in_the_unstaged_list() {
        let repo = TempRepo::new();
        repo.write("f.txt", "1\n2\n3\n");
        repo.commit_all();
        repo.git(["rm", "-q", "--cached", "f.txt"]);
        let mut app = repo.app();
        press(&mut app, KeyCode::Tab);

        app.resume(saved(repo.path().join("f.txt"), 1));

        assert_eq!((app.focus, app.hunk), (Focus::Status(Side::Unstaged), 0));
    }

    #[test]
    fn returning_to_a_file_listed_only_in_the_other_list_selects_it_there() {
        let repo = TempRepo::new();
        repo.conflict("f.txt");
        repo.write("s.txt", "s\n");
        repo.git(["add", "s.txt"]);
        let mut app = repo.app();
        press(&mut app, KeyCode::Tab);

        app.resume(saved(repo.path().join("f.txt"), 1));

        assert_eq!(
            (
                app.focus,
                app.selected().map(|entry| entry.path.clone()),
                matches!(app.diff, Some(Err(_)))
            ),
            (Focus::Status(Side::Unstaged), Some("f.txt".into()), true)
        );
    }

    #[test]
    fn return_from_the_quit_prompt_switches_to_nvim() {
        let repo = TempRepo::new();
        repo.write("f.txt", "x\n");
        let mut app = repo.app();
        app.quit_prompt = Some(crate::app::QuitPrompt {
            buffers: vec![repo.path().join("f.txt")],
            error: None,
        });

        let flow = press(&mut app, KeyCode::Char('r'));

        assert_eq!(
            (flow, app.quit_prompt.is_none()),
            (Flow::Switch(None), true)
        );
    }
}
