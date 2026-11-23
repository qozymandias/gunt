//! Syntax highlighting for a snapshot of a file, from nvim's treesitter captures under the user's colourscheme.

use std::{ops::Range, os::unix::ffi::OsStrExt, path::Path};

use nvim_rs::Value;
use rootcause::prelude::*;

use super::{Client, Server};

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
    /// Drawn with `fg` and `bg` swapped, by the terminal, as nvim's TUI asks it to.
    pub reverse: bool,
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

/// The colours the diff pane is drawn in, from the user's colourscheme. `None` is the terminal's default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Theme {
    /// `Normal`'s, which a span's unset colours are.
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    /// The backgrounds nvim draws `DiffAdd`, `DiffDelete` and `Visual` with: a reversed group's foreground.
    pub added: Option<Rgb>,
    pub removed: Option<Rgb>,
    pub visual: Option<Rgb>,
}

impl Server {
    /// `Client::highlight`.
    pub fn highlight(
        &mut self,
        path: &Path,
        text: &[u8],
        lines: &[Range<usize>],
    ) -> rootcause::Result<Highlight> {
        self.client()?.highlight(path, text, lines)
    }

    /// `Client::theme`.
    pub fn theme(&mut self) -> rootcause::Result<Theme> {
        self.client()?.theme()
    }
}

impl Client {
    /// Highlights `lines` (0-based, end exclusive) of `text`, the contents of `path` at some revision, as nvim
    /// would draw them: the filetype comes from the path and the contents, never from a buffer open on the file.
    pub fn highlight(
        &self,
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

    /// The colours the user's colourscheme draws the diff pane in.
    pub fn theme(&self) -> rootcause::Result<Theme> {
        let value = self.lua("return require('gzy').theme()", Vec::new())?;
        Theme::from_value(&value)
    }
}

impl Theme {
    /// `[fg, bg, added, removed, visual]`, with a nil colour for the default.
    fn from_value(value: &Value) -> rootcause::Result<Self> {
        let colours = value.as_array().map(|fields| {
            fields
                .iter()
                .map(Rgb::from_value)
                .collect::<Option<Vec<_>>>()
        });
        match colours.flatten().as_deref() {
            Some(&[fg, bg, added, removed, visual]) => Ok(Self {
                fg,
                bg,
                added,
                removed,
                visual,
            }),
            _ => bail!("nvim gave the theme as {value}"),
        }
    }
}

impl Rgb {
    /// `Some(None)` for nil, the default colour; `None` when it is not a colour.
    fn from_value(value: &Value) -> Option<Option<Self>> {
        match value {
            Value::Nil => Some(None),
            value => value
                .as_u64()
                .and_then(|rgb| u32::try_from(rgb).ok())
                .map(|rgb| Some(Self(rgb))),
        }
    }
}

impl Span {
    /// `[line, start, end, fg, bg, bold, italic, underline, reverse]`, with a nil colour for the default.
    fn from_value(value: &Value) -> rootcause::Result<Self> {
        let index = |field: &Value| field.as_u64().and_then(|n| usize::try_from(n).ok());
        let colour = Rgb::from_value;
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
                    Value::Boolean(reverse),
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
                        reverse: *reverse,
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
    fn the_theme_is_normals_colours_and_the_backgrounds_nvim_draws_diffs_and_visual_with() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let colours = "vim.api.nvim_set_hl(0, 'Normal', { fg = '#010203', bg = '#040506' })
            vim.api.nvim_set_hl(0, 'DiffAdd', { fg = '#0a0b0c', reverse = true })
            vim.api.nvim_set_hl(0, 'Removed', { bg = '#0d0e0f' })
            vim.api.nvim_set_hl(0, 'DiffDelete', { link = 'Removed' })
            vim.api.nvim_set_hl(0, 'Visual', { reverse = true })";
        server.lua(colours, Vec::new()).unwrap();

        let theme = server.theme().unwrap();

        assert_eq!(
            theme,
            Theme {
                fg: Some(Rgb(0x010203)),
                bg: Some(Rgb(0x040506)),
                added: Some(Rgb(0x0a0b0c)),
                removed: Some(Rgb(0x0d0e0f)),
                visual: Some(Rgb(0x010203)),
            }
        );
    }

    #[test]
    fn a_theme_colour_nvim_leaves_to_the_terminal_is_none() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let colours = "vim.cmd('highlight clear Normal')
            vim.cmd('highlight clear DiffAdd')
            vim.api.nvim_set_hl(0, 'DiffDelete', { reverse = true })";
        server.lua(colours, Vec::new()).unwrap();

        let theme = server.theme().unwrap();

        assert_eq!(
            (theme.fg, theme.bg, theme.added, theme.removed),
            (None, None, None, None)
        );
    }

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
