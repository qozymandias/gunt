use std::{path::PathBuf, process::ExitCode};

use gzy::{
    app::App,
    git::Repo,
    nvim::{Config, Server},
    terminal::Shell,
    trace::Trace,
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    if args.next().is_some() {
        eprintln!("usage: gzy [path]");
        return ExitCode::FAILURE;
    }
    // ratatui::run restores the terminal before returning, and its panic hook restores it on a panic.
    let result = Trace::from_env().and_then(|trace| {
        let result = Repo::discover(&path)
            .and_then(|repo| {
                let server = Server::start(repo.root(), Config::from_env())?;
                let shell = Shell::login(repo.root());
                App::new(repo, server, shell)
            })
            .and_then(|mut app| ratatui::run(|terminal| app.run(terminal)));
        if let Some(trace) = trace {
            eprintln!("gzy: trace written to {}", trace.finish().display());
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
                .map(|line| gzy::ui::sanitise(line.as_bytes()))
                .collect::<Vec<_>>();
            eprintln!("gzy: {}", message.join("\n"));
            ExitCode::FAILURE
        }
    }
}
