//! The nvim server's language server clients and their `$/progress` work, as gunt.lua's `watch_lsp` reports them.

use nvim_rs::Value;
use rootcause::prelude::*;

/// A language server client of the nvim server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspClient {
    pub name: String,
    pub state: ClientState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    /// No work in progress.
    Ready,
    Working(Task),
}

/// The client's last begun `$/progress` task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub title: String,
    pub message: Option<String>,
    pub percentage: Option<u32>,
    /// The client's other tasks still running.
    pub others: usize,
}

impl LspClient {
    /// Reads the arguments of a `gunt_lsp` notification: one list of clients.
    pub(super) fn list(args: &[Value]) -> rootcause::Result<Vec<Self>> {
        match args {
            [Value::Array(clients)] => clients.iter().map(Self::read).collect(),
            // An empty Lua table is ambiguous, and may come as a map.
            [Value::Map(entries)] if entries.is_empty() => Ok(Vec::new()),
            other => bail!("nvim reported LSP clients as {other:?}"),
        }
    }

    fn read(client: &Value) -> rootcause::Result<Self> {
        let client = Table::read(client)?;
        Ok(Self {
            name: client
                .string("name")?
                .ok_or_else(|| report!("an LSP client has no name"))?,
            state: match client.get("task") {
                None => ClientState::Ready,
                Some(task) => ClientState::Working(Task::read(task)?),
            },
        })
    }
}

impl Task {
    fn read(task: &Value) -> rootcause::Result<Self> {
        let task = Table::read(task)?;
        Ok(Self {
            title: task
                .string("title")?
                .ok_or_else(|| report!("an LSP task has no title"))?,
            message: task.string("message")?,
            percentage: task.integer("percentage")?,
            others: task
                .integer("others")?
                .ok_or_else(|| report!("an LSP task has no count of others"))?,
        })
    }
}

/// A Lua table with string keys, as nvim sends it.
pub(super) struct Table<'a>(&'a [(Value, Value)]);

impl<'a> Table<'a> {
    pub(super) fn read(value: &'a Value) -> rootcause::Result<Self> {
        match value {
            Value::Map(entries) => Ok(Self(entries)),
            other => bail!("expected a Lua table, got {other}"),
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&'a Value> {
        self.0
            .iter()
            .find(|(name, _)| name.as_str() == Some(key))
            .map(|(_, value)| value)
    }

    fn string(&self, key: &str) -> rootcause::Result<Option<String>> {
        self.get(key)
            .map(|value| match value {
                Value::String(text) => Ok(String::from_utf8_lossy(text.as_bytes()).into_owned()),
                other => Err(report!("{key} is {other}, not a string")),
            })
            .transpose()
    }

    pub(super) fn integer<T: TryFrom<u64>>(&self, key: &str) -> rootcause::Result<Option<T>> {
        self.get(key)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|number| T::try_from(number).ok())
                    .ok_or_else(|| report!("{key} is {value}, not a count"))
            })
            .transpose()
    }
}
