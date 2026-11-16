//! The handover between gzy and nvim: `e` picks where nvim should land, the terminal goes to `nvim --remote-ui`
//! until its UI detaches, and gzy then selects the hunk under nvim's cursor.

use std::{io::stdout, os::unix::ffi::OsStrExt, process::Command, time::Duration};

use ratatui::{
    DefaultTerminal,
    crossterm::{
        execute,
        terminal::{EnterAlternateScreen, enable_raw_mode},
    },
};
use rootcause::prelude::*;

use crate::{
    app::{App, Flow},
    git::diff::Side,
    nvim::{Attach, Place, Revival},
    ui::sanitise,
};

/// How long the first `e` waits for nvim to finish starting. A heavy config can take seconds.
const STARTUP_LIMIT: Duration = Duration::from_secs(30);

impl App {
    /// `e`: nvim at the selected hunk's target, or at the top of a file with no hunks.
    pub(crate) fn edit(&mut self) -> Flow {
        let Some(entry) = self.selected() else {
            return Flow::Continue;
        };
        let path = self.repo.root().join(&entry.path);
        if self.focus == Side::Staged {
            self.message = Some("e from the staged list is not supported yet".to_owned());
            return Flow::Continue;
        }
        // The worktree decides, not the status code: a conflict can be deleted on either side or both.
        if path.symlink_metadata().is_err() {
            let name = sanitise(entry.path.as_os_str().as_bytes());
            self.message = Some(format!("{name} is deleted - nothing to edit"));
            return Flow::Continue;
        }
        let line = self
            .hunks()
            .get(self.hunk)
            .map_or(1, |hunk| *hunk.target().start());
        Flow::Switch(Some(Place { path, line }))
    }

    /// Hands the terminal to nvim until its UI detaches, then resumes at nvim's cursor. nvim failing is shown
    /// in the status line; only failing to restore or re-enter the terminal is an error.
    pub(crate) fn switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        place: Option<Place>,
    ) -> rootcause::Result<()> {
        let attach = match self.prepare_switch(terminal, place.as_ref()) {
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
        let notices = self.message.take().into_iter().chain(attach.notices);
        let notices = notices.collect::<Vec<_>>();
        self.message = (!notices.is_empty()).then(|| notices.join("; "));
        Ok(())
    }

    /// Restarts nvim if it has exited, waits for its startup (saying so on screen), and readies it for a UI.
    fn prepare_switch(
        &mut self,
        terminal: &mut DefaultTerminal,
        place: Option<&Place>,
    ) -> rootcause::Result<Attach> {
        let revival = self.server.revive()?;
        if !self.server.started() {
            self.message = Some("waiting for nvim to start".to_owned());
            terminal.draw(|frame| self.render(frame))?;
            self.message = None;
            self.server.wait_started(STARTUP_LIMIT)?;
        }
        let mut attach = self.server.prepare_attach(place)?;
        if revival == Revival::Restarted {
            attach
                .notices
                .insert(0, "nvim restarted - LSP cold".to_owned());
        }
        Ok(attach)
    }

    /// Back from nvim: refreshes, and when nvim's cursor is in a file of the focused list, selects that file
    /// and the hunk containing or nearest the cursor line.
    pub(crate) fn resume(&mut self, place: Option<Place>) {
        self.refresh();
        let Some(place) = place else {
            return;
        };
        let Ok(path) = place.path.strip_prefix(self.repo.root()) else {
            return;
        };
        let Some(index) = self
            .entries(self.focus)
            .iter()
            .position(|entry| entry.path == path)
        else {
            return;
        };
        if self.list(self.focus).selected() != Some(index) {
            self.list_mut(self.focus).select(Some(index));
            self.diff_scroll = 0;
            self.hunk = 0;
            self.load_diff();
        }
        if let Some(Ok(diff)) = &self.diff
            && let Some(hunk) = diff.hunk_at(place.line)
        {
            self.hunk = hunk;
            self.scroll_to_hunk();
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    use super::*;
    use crate::{app::Pane, test_support::TempRepo};

    fn press(app: &mut App, code: KeyCode) -> Flow {
        app.handle(KeyEvent::from(code))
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
    fn e_lands_on_the_selected_hunks_target() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        let flow = press(&mut app, KeyCode::Char('e'));

        let place = Place {
            path: repo.path().join("f.txt"),
            line: 17,
        };
        assert_eq!(flow, Flow::Switch(Some(place)));
    }

    #[test]
    fn e_on_a_file_without_hunks_lands_on_its_first_line() {
        let repo = TempRepo::new();
        repo.write("run.sh", "echo\n");
        repo.commit_all();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), executable).unwrap();
        let mut app = repo.app();

        let flow = press(&mut app, KeyCode::Char('e'));

        let place = Place {
            path: repo.path().join("run.sh"),
            line: 1,
        };
        assert_eq!(flow, Flow::Switch(Some(place)));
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

        app.resume(Some(Place {
            path: repo.path().join("f.txt"),
            line: 17,
        }));

        assert_eq!(app.hunk, 1);
    }

    #[test]
    fn returning_outside_every_hunk_selects_the_nearest() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('j'));

        app.resume(Some(Place {
            path: repo.path().join("f.txt"),
            line: 5,
        }));

        assert_eq!(app.hunk, 0);
    }

    #[test]
    fn returning_in_another_listed_file_selects_it() {
        let repo = TempRepo::new();
        two_hunks(&repo);
        let mut app = repo.app();

        app.resume(Some(Place {
            path: repo.path().join("g.txt"),
            line: 1,
        }));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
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

        app.resume(Some(Place {
            path: repo.path().join("f.txt"),
            line: 2,
        }));

        assert_eq!(
            app.selected().map(|entry| entry.path.clone()),
            Some("g.txt".into())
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
