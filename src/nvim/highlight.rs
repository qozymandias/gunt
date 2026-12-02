//! Syntax highlighting for a snapshot of a file, from nvim's treesitter captures under the user's colourscheme.

use std::{collections::HashMap, ops::Range, os::unix::ffi::OsStrExt, path::Path};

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
    Parsed(Parsed),
    /// The file's filetype has no treesitter parser with highlights, so it is plain text.
    NoHighlighter,
}

/// What nvim's treesitter gave for a snapshot.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// Text outside every span is drawn in the default style.
    pub spans: Vec<Span>,
    /// What encloses each 0-based row asked about that is in any definition or in test code.
    pub enclosing: HashMap<usize, Enclosing>,
}

/// The definitions around a row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Enclosing {
    /// The first line of each definition (function, method, class, impl and the like) enclosing the row and
    /// starting above it, outermost first, trimmed of an opening `{`.
    pub scopes: Vec<Vec<u8>>,
    pub code: Code,
}

/// Whether code is test code, by the name of a definition it is in, or its file's path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Code {
    Test,
    #[default]
    Other,
}

impl Code {
    /// A file's, by its path relative to the root: test code when under a `test`, `tests`, `__tests__` or `spec`
    /// directory, or named `test`, `tests` or `conftest`, `test_*`, or `*_test`, `*_tests`, `*_spec`, `*.test`,
    /// `*.spec`, `*Test` or `*Tests` before its extension.
    pub fn of(path: &Path) -> Self {
        let directory = path
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .any(|part| {
                matches!(
                    part.as_os_str().as_bytes(),
                    b"test" | b"tests" | b"__tests__" | b"spec"
                )
            });
        let stem = path.file_stem().map_or(&b""[..], OsStrExt::as_bytes);
        let suffixes = [
            &b"_test"[..],
            b"_tests",
            b"_spec",
            b".test",
            b".spec",
            b"Test",
            b"Tests",
        ];
        let named = matches!(stem, b"test" | b"tests" | b"conftest")
            || stem.starts_with(b"test_")
            || suffixes.iter().any(|suffix| stem.ends_with(suffix));
        match directory || named {
            true => Self::Test,
            false => Self::Other,
        }
    }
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
        scopes: &[usize],
    ) -> rootcause::Result<Highlight> {
        self.client()?.highlight(path, text, lines, scopes)
    }

    /// `Client::theme`.
    pub fn theme(&mut self) -> rootcause::Result<Theme> {
        self.client()?.theme()
    }
}

impl Client {
    /// Highlights `lines` (0-based, end exclusive) of `text`, the contents of `path` at some revision, as nvim
    /// would draw them, with the scopes enclosing 0-based rows `scopes`: the filetype comes from the path and the
    /// contents, never from a buffer open on the file.
    pub fn highlight(
        &self,
        path: &Path,
        text: &[u8],
        lines: &[Range<usize>],
        scopes: &[usize],
    ) -> rootcause::Result<Highlight> {
        let ranges = lines
            .iter()
            .map(|range| Value::Array(vec![range.start.into(), range.end.into()]))
            .collect();
        let args = vec![
            Value::Binary(path.as_os_str().as_bytes().to_vec()),
            Value::Binary(text.to_vec()),
            Value::Array(ranges),
            Value::Array(scopes.iter().map(|&row| row.into()).collect()),
        ];
        match self.lua("return require('gunt').highlight(...)", args)? {
            Value::Nil => Ok(Highlight::NoHighlighter),
            value => Parsed::from_value(&value).map(Highlight::Parsed),
        }
    }

    /// The colours the user's colourscheme draws the diff pane in.
    pub fn theme(&self) -> rootcause::Result<Theme> {
        let value = self.lua("return require('gunt').theme()", Vec::new())?;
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

impl Parsed {
    /// `{spans, enclosing}`: a list of spans, then a list of `{row, {line, ...}, test}`.
    fn from_value(value: &Value) -> rootcause::Result<Self> {
        // An empty Lua table is ambiguous, and may come back as a map.
        let list = |value: &Value| match value {
            Value::Array(items) => Some(items.clone()),
            Value::Map(entries) if entries.is_empty() => Some(Vec::new()),
            _ => None,
        };
        let bytes = |value: &Value| match value {
            Value::String(text) => Some(text.as_bytes().to_vec()),
            Value::Binary(bytes) => Some(bytes.clone()),
            _ => None,
        };
        let enclosing = |value: &Value| -> Option<(usize, Enclosing)> {
            let [row, lines, Value::Boolean(test)] = value.as_array()?.as_slice() else {
                return None;
            };
            let enclosing = Enclosing {
                scopes: list(lines)?.iter().map(bytes).collect::<Option<_>>()?,
                code: match test {
                    true => Code::Test,
                    false => Code::Other,
                },
            };
            Some((usize::try_from(row.as_u64()?).ok()?, enclosing))
        };
        let parsed = (|| {
            let [spans, rows] = list(value)?.try_into().ok()?;
            let spans = list(&spans)?
                .iter()
                .map(Span::from_value)
                .collect::<rootcause::Result<Vec<_>>>();
            let rows = list(&rows)?.iter().map(enclosing).collect::<Option<_>>()?;
            Some((spans, rows))
        })();
        let (spans, enclosing) =
            parsed.ok_or_else(|| report!("nvim gave highlights as {value}"))?;
        Ok(Self {
            spans: spans?,
            enclosing,
        })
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

    /// What encloses `rows` of `text` as the contents of `path`.
    fn enclosing(
        server: &mut Server,
        path: &str,
        text: &str,
        rows: &[usize],
    ) -> HashMap<usize, Enclosing> {
        match server
            .highlight(Path::new(path), text.as_bytes(), &[], rows)
            .unwrap()
        {
            Highlight::Parsed(parsed) => parsed.enclosing,
            Highlight::NoHighlighter => panic!("{path} has no highlighter"),
        }
    }

    fn scopes(code: Code, lines: &[&str]) -> Enclosing {
        Enclosing {
            scopes: lines.iter().map(|line| line.as_bytes().to_vec()).collect(),
            code,
        }
    }

    #[test]
    fn a_rows_scopes_are_the_definitions_enclosing_it_outermost_first() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let lua = [
            "local M = {}",
            "",
            "function M.outer()",
            "  local function inner()",
            "    return 1",
            "  end",
            "  return inner()",
            "end",
            "",
        ]
        .join("\n");
        let c = "int main(void) {\n  return 0;\n}\n";

        let lua = enclosing(&mut server, "a.lua", &lua, &[0, 3, 4]);
        let c = enclosing(&mut server, "a.c", c, &[1]);

        assert_eq!(
            lua,
            HashMap::from([
                (3, scopes(Code::Other, &["function M.outer()"])),
                (
                    4,
                    scopes(
                        Code::Other,
                        &["function M.outer()", "local function inner()"]
                    )
                ),
            ])
        );
        assert_eq!(
            c,
            HashMap::from([(1, scopes(Code::Other, &["int main(void)"]))])
        );
    }

    #[test]
    fn a_row_in_a_definition_named_as_a_test_is_test_code() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let lua = [
            "local function attest()",
            "  return 1",
            "end",
            "",
            "local function test_attest()",
            "  assert(attest() == 1)",
            "end",
            "",
            "function M:testAttest()",
            "  return 1",
            "end",
            "",
        ]
        .join("\n");

        let rows = enclosing(&mut server, "a.lua", &lua, &[1, 3, 4, 5, 9]);

        assert_eq!(
            rows,
            HashMap::from([
                (1, scopes(Code::Other, &["local function attest()"])),
                (4, scopes(Code::Test, &[])),
                (5, scopes(Code::Test, &["local function test_attest()"])),
                (9, scopes(Code::Test, &["function M:testAttest()"])),
            ])
        );
    }

    #[test]
    fn a_file_is_test_code_by_its_directory_or_name() {
        let code = |path: &str| Code::of(Path::new(path));
        let tests = [
            "tests/a.rs",
            "src/tests.rs",
            "src/foo_test.go",
            "src/foo_tests.rs",
            "test_x.py",
            "conftest.py",
            "a.spec.ts",
            "a.test.js",
            "src/__tests__/a.js",
            "spec/a_spec.rb",
            "FooTest.java",
            "FooTests.cs",
        ];
        let others = [
            "src/latest.rs",
            "src/attest.rs",
            "src/testing.rs",
            "docs/specs/a.md",
            "src/contest/a.rs",
        ];

        assert_eq!(
            (tests.map(code), others.map(code)),
            (tests.map(|_| Code::Test), others.map(|_| Code::Other))
        );
    }

    #[test]
    fn a_scope_in_an_injected_language_is_found() {
        let dir = TempDir::new();
        let mut server = Server::start(dir.path(), Config::Clean).unwrap();
        server.wait_started(Duration::from_secs(10)).unwrap();
        let markdown = "# Notes\n\n```lua\nfunction f()\n  return 1\nend\n```\n";

        let rows = enclosing(&mut server, "a.md", markdown, &[4]);

        assert_eq!(
            rows,
            HashMap::from([(4, scopes(Code::Other, &["function f()"]))])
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
            .highlight(Path::new("a.lua"), b"local x = 1\n", &[0..1], &[])
            .unwrap();

        let after = "return { vim.g.fired, vim.o.eventignore }";
        assert_eq!(
            server.lua(after, Vec::new()).unwrap(),
            Value::Array(vec![0.into(), "".into()])
        );
    }
}
