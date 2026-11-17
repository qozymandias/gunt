//! Syntax highlighting for a snapshot of a file, from nvim's treesitter captures under the user's colourscheme.

use std::{ops::Range, os::unix::ffi::OsStrExt, path::Path};

use nvim_rs::Value;
use rootcause::prelude::*;

use super::Server;

/// A colour as `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u32);

/// How text is drawn. `None` colours are the terminal's defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    /// Underlined in any of nvim's styles: plain, curly, double, dotted or dashed.
    pub underline: bool,
}

/// Byte columns `start..end` of 0-based `line`, drawn in `style`. Spans never overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub style: Style,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Highlight {
    /// Text outside every span is drawn in the default style.
    Spans(Vec<Span>),
    /// The file's filetype has no treesitter parser with highlights, so it is plain text.
    NoHighlighter,
}

impl Server {
    /// Highlights `lines` (0-based, end exclusive) of `text`, the contents of `path` at some revision, as nvim
    /// would draw them: the filetype comes from the path and the contents, never from a buffer open on the file.
    pub fn highlight(
        &mut self,
        path: &Path,
        text: &[u8],
        lines: &[Range<usize>],
    ) -> rootcause::Result<Highlight> {
        let ranges = lines
            .iter()
            .map(|range| Value::Array(vec![range.start.into(), range.end.into()]))
            .collect();
        let args = vec![
            Value::Binary(path.as_os_str().as_bytes().to_vec()),
            Value::Binary(text.to_vec()),
            Value::Array(ranges),
        ];
        match self.lua("return require('gzy').highlight(...)", args)? {
            Value::Nil => Ok(Highlight::NoHighlighter),
            Value::Array(spans) => spans
                .iter()
                .map(Span::from_value)
                .collect::<rootcause::Result<_>>()
                .map(Highlight::Spans),
            // An empty Lua table is ambiguous, and may come back as a map.
            Value::Map(entries) if entries.is_empty() => Ok(Highlight::Spans(Vec::new())),
            other => bail!("nvim gave highlights as {other}"),
        }
    }
}

impl Span {
    /// `[line, start, end, fg, bg, bold, italic, underline]`, with a nil colour for the default.
    fn from_value(value: &Value) -> rootcause::Result<Self> {
        let index = |field: &Value| field.as_u64().and_then(|n| usize::try_from(n).ok());
        let colour = |field: &Value| match field {
            Value::Nil => Some(None),
            field => field
                .as_u64()
                .and_then(|rgb| u32::try_from(rgb).ok())
                .map(|rgb| Some(Rgb(rgb))),
        };
        let span = match value.as_array().map(Vec::as_slice) {
            Some(
                [
                    line,
                    start,
                    end,
                    fg,
                    bg,
                    Value::Boolean(bold),
                    Value::Boolean(italic),
                    Value::Boolean(underline),
                ],
            ) => (|| {
                Some(Self {
                    line: index(line)?,
                    start: index(start)?,
                    end: index(end)?,
                    style: Style {
                        fg: colour(fg)?,
                        bg: colour(bg)?,
                        bold: *bold,
                        italic: *italic,
                        underline: *underline,
                    },
                })
            })(),
            _ => None,
        };
        span.ok_or_else(|| report!("nvim gave a span as {value}"))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{nvim::Config, test_support::TempDir};

    #[test]
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "a list of one range of lines"
    )]
    fn highlighting_fires_no_autocommands_in_the_users_nvim() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let count = "vim.g.fired = 0
            local events = { 'BufNew', 'BufAdd', 'BufCreate', 'BufReadPost', 'FileType', 'BufUnload', 'BufWipeout' }
            vim.api.nvim_create_autocmd(events, { callback = function() vim.g.fired = vim.g.fired + 1 end })";
        server.lua(count, Vec::new()).unwrap();

        server
            .highlight(Path::new("a.lua"), b"local x = 1\n", &[0..1])
            .unwrap();

        let after = "return { vim.g.fired, vim.o.eventignore }";
        assert_eq!(
            server.lua(after, Vec::new()).unwrap(),
            Value::Array(vec![0.into(), "".into()])
        );
    }
}
