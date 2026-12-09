use std::{io::stdout, path::PathBuf, process::ExitCode, time::Duration};

use gunt::{
    app::App,
    git::Repo,
    nvim::{Config, Server},
    terminal::Shell,
    trace::Trace,
};
use ratatui::{
    TerminalOptions, Viewport,
    crossterm::{self, event, execute, terminal::EnterAlternateScreen},
    layout::Rect,
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    if args.next().is_some() {
        eprintln!("usage: gunt [path]");
        return ExitCode::FAILURE;
    }
    // Restored before returning, and on a panic by the hook ratatui installs.
    let result = Trace::from_env().and_then(|trace| {
        let result = Repo::discover(&path)
            .and_then(|repo| {
                let server = Server::start(repo.root(), Config::from_env())?;
                let shell = Shell::login(repo.root());
                App::new(repo, server, shell)
            })
            .and_then(|mut app| {
                let result = run_fullscreen(&mut app);
                ratatui::restore();
                result.map(|()| app.quit_nvim())
            });
        if let Some(trace) = trace {
            eprintln!("gunt: trace written to {}", trace.finish().display());
        }
        result
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(report) => {
            // The message can carry the path argument and git's stderr.
            let message = report.format_current_context().to_string();
            let message = message
                .lines()
                .map(|line| gunt::ui::sanitise(line.as_bytes()))
                .collect::<Vec<_>>();
            eprintln!("gunt: {}", message.join("\n"));
            ExitCode::FAILURE
        }
    }
}

/// Runs `app` on the alternate screen in a viewport fixed to the terminal's size, which the app resizes when told
/// the terminal was. A fullscreen viewport asks for the size before every frame, crossterm opening `/dev/tty` for
/// each ask, and traced frames stalled up to 100ms there while keys repeated. Why the ask blocks is UNVERIFIED.
fn run_fullscreen(app: &mut App) -> rootcause::Result<()> {
    // Starts crossterm's event reader, which only then catches resizes, so none between the size read and the first
    // poll is lost. It takes no event.
    event::poll(Duration::ZERO)?;
    let (width, height) = crossterm::terminal::size()?;
    let mut terminal = ratatui::try_init_with_options(TerminalOptions {
        viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
    })?;
    execute!(stdout(), EnterAlternateScreen)?;
    app.run(&mut terminal)
}
