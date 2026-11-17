//! The nvim server's LSP clients, at the right of the status line.

use ratatui::{
    style::Style,
    text::{Line, Span},
};

use super::sanitise;
use crate::{
    app::App,
    nvim::{ClientState, LspClient},
};

impl App {
    /// Each LSP client, joined by ` | `, or why nvim's report of them could not be read. Empty without clients.
    pub(super) fn lsp_line(&self) -> Line<'static> {
        match &self.lsp {
            Err(why) => Line::styled(
                sanitise(format!("lsp: {why}").as_bytes()),
                Style::new().red(),
            ),
            Ok(clients) => clients
                .iter()
                .enumerate()
                .flat_map(|(index, client)| {
                    let separator =
                        (index > 0).then(|| Span::styled(" | ", Style::new().dark_gray()));
                    separator.into_iter().chain([client.span()])
                })
                .collect(),
        }
    }
}

impl LspClient {
    /// `<name> ready`, or `<name>: <title>[ <n>%][ <message>][ (+<others>)]` with work in progress.
    fn span(&self) -> Span<'static> {
        match &self.state {
            ClientState::Ready => Span::styled(
                sanitise(format!("{} ready", self.name).as_bytes()),
                Style::new().dark_gray(),
            ),
            ClientState::Working(task) => {
                let text = [
                    Some(format!("{}: {}", self.name, task.title)),
                    task.percentage.map(|percentage| format!("{percentage}%")),
                    task.message.clone().filter(|message| !message.is_empty()),
                    (task.others > 0).then(|| format!("(+{})", task.others)),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
                Span::styled(sanitise(text.as_bytes()), Style::new().yellow())
            }
        }
    }
}
