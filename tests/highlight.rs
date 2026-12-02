//! Highlight spans match what nvim itself draws for the same text, checked against an RGB test UI.
#![expect(
    clippy::single_range_in_vec_init,
    reason = "lists of one range of lines"
)]

#[path = "support/rgb_ui.rs"]
mod rgb_ui;

use std::{collections::HashSet, ffi::OsString, ops::Range, path::Path, time::Duration};

use gunt::nvim::{Config, Highlight, Server, Span, Style};

const LUA: &str = r#"-- A comment
local M = {}

--[[ a block comment
spanning lines ]]
function M.greet(name, count)
  local text = string.format('hello %s', name)
  if count > 1 and not M.quiet then
    return text:rep(count)
  end
  vim.cmd([[set number]])
  return nil, true, 42, 3.5
end

return M
"#;

const MARKDOWN: &str = r#"# A heading with `code`

Some **bold** and *italic* text, and a [link](https://example.com).

- a list item

```lua
local x = 'fenced'
print(x)
```

> A quote with **bold
> across lines** in it
"#;

const SHEBANG: &str = "#!/usr/bin/env lua\nlocal answer = 42\nprint(answer)\n";

/// A started nvim with no user config, and the address an RGB UI attaches to.
fn started_server() -> (Server, OsString) {
    let mut server = Server::start(&std::env::temp_dir(), Config::Clean).unwrap();
    server.wait_started(Duration::from_secs(10)).unwrap();
    let mut preparing = server.prepare_attach(None).unwrap();
    let address = server
        .poll_attach(&mut preparing, Duration::from_secs(10))
        .unwrap()
        .unwrap()
        .server_name;
    (server, address)
}

fn spans(server: &mut Server, path: &Path, text: &str, lines: &[Range<usize>]) -> Vec<Span> {
    match server.highlight(path, text.as_bytes(), lines, &[]).unwrap() {
        Highlight::Parsed(parsed) => parsed.spans,
        Highlight::NoHighlighter => panic!("{} has no highlighter", path.display()),
    }
}

fn style_at(spans: &[Span], line: usize, col: usize) -> Style {
    spans
        .iter()
        .find(|span| span.line == line && (span.start..span.end).contains(&col))
        .map(|span| span.style)
        .unwrap_or_default()
}

/// gunt's spans for all of `text` give every cell the attributes nvim draws it with, once `colours` (Lua) has
/// run in the server.
fn assert_draws_like_nvim(path: &str, text: &str, colours: &str) {
    assert!(
        text.is_ascii() && !text.contains('\t'),
        "a cell must be a byte"
    );
    let path = Path::new(path);
    let (mut server, address) = started_server();
    rgb_ui::lua(&address, colours);

    let ours = spans(&mut server, path, text, &[0..text.lines().count()]);
    let drawn = rgb_ui::render(&address, path, text);

    let shown = drawn
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    let mismatches = text
        .lines()
        .enumerate()
        .flat_map(|(line, content)| {
            let ours = &ours;
            let drawn = &drawn;
            (0..content.len()).filter_map(move |col| {
                let theirs = drawn[line][col].style;
                let mine = style_at(ours, line, col);
                (mine != theirs).then(|| {
                    format!(
                        "line {line} col {col} {:?} in {content:?}: gunt {mine:?}, nvim {theirs:?}",
                        &content[col..=col]
                    )
                })
            })
        })
        .collect::<Vec<_>>();
    let styles = drawn
        .iter()
        .flatten()
        .map(|cell| cell.style)
        .filter(|style| *style != Style::default())
        .collect::<HashSet<_>>();

    assert_eq!(
        shown.iter().map(|row| row.trim_end()).collect::<Vec<_>>(),
        text.lines().map(str::trim_end).collect::<Vec<_>>(),
        "the RGB UI shows another buffer"
    );
    assert!(
        styles.len() >= 3,
        "nvim drew too few styles to test against: {styles:?}"
    );
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn lua_is_highlighted_as_nvim_draws_it() {
    assert_draws_like_nvim("fixture.lua", LUA, "");
}

#[test]
fn markdown_with_fenced_lua_is_highlighted_as_nvim_draws_it() {
    assert_draws_like_nvim("fixture.md", MARKDOWN, "");
}

#[test]
fn a_script_without_an_extension_is_highlighted_by_its_shebang() {
    assert_draws_like_nvim("tool", SHEBANG, "");
}

#[test]
fn every_underline_style_is_an_underline_as_nvim_draws_it() {
    // A later underline style replaces an earlier one in nvim: calls are both variables and functions.
    let colours = r#"
        vim.api.nvim_set_hl(0, '@variable.lua', { underline = true })
        vim.api.nvim_set_hl(0, '@function.call.lua', { undercurl = true })
        vim.api.nvim_set_hl(0, '@function.method.call.lua', { underdouble = true })
        vim.api.nvim_set_hl(0, '@number.lua', { underdotted = true })
        vim.api.nvim_set_hl(0, '@keyword.lua', { underdashed = true, bold = true })
    "#;
    assert_draws_like_nvim("fixture.lua", LUA, colours);
}

#[test]
fn a_reversed_group_is_reversed_as_nvim_draws_it() {
    let colours = r#"
        vim.api.nvim_set_hl(0, '@keyword.lua', { reverse = true, fg = '#112233' })
        vim.api.nvim_set_hl(0, '@string.lua', { reverse = true })
        vim.api.nvim_set_hl(0, '@comment.lua', { reverse = true, nocombine = true })
    "#;
    assert_draws_like_nvim("fixture.lua", LUA, colours);
}

#[test]
fn an_offset_capture_in_an_injection_is_drawn_only_on_its_rows_as_nvim_draws_it() {
    // The comment's highlight reaches two rows down, past the fenced block's last row.
    let colours = "vim.treesitter.query.set('lua', 'highlights', '((comment) @comment (#offset! @comment 0 0 2 0))')";
    let text = "# Title\n\n```lua\n-- comment\n```\nafter the block\n";
    assert_draws_like_nvim("offset.md", text, colours);
}

#[test]
fn a_file_with_crlf_line_endings_is_highlighted_as_with_lf() {
    // nvim reads a file whose every line ends in CRLF with 'fileformat' dos, so its lines hold no CR.
    let path = Path::new("fixture.lua");
    let (mut server, _) = started_server();
    let lines = [0..LUA.lines().count()];

    let crlf = spans(&mut server, path, &LUA.replace('\n', "\r\n"), &lines);

    assert_eq!(crlf, spans(&mut server, path, LUA, &lines));
}

#[test]
fn a_file_with_some_lf_line_endings_keeps_its_carriage_returns() {
    let (mut server, _) = started_server();

    let spans = spans(
        &mut server,
        Path::new("fixture.lua"),
        "--[[ dos\r\nunix ]]\n",
        &[0..2],
    );

    let comment = spans
        .iter()
        .find(|span| span.line == 0)
        .map(|span| span.end);
    assert_eq!(comment, Some("--[[ dos\r".len()));
}

#[test]
fn a_file_read_only_as_dos_loses_every_carriage_return() {
    let (mut server, address) = started_server();
    rgb_ui::lua(&address, "vim.o.fileformats = 'dos'");

    let spans = spans(
        &mut server,
        Path::new("fixture.lua"),
        "--[[ dos\r\nunix ]]\n",
        &[0..2],
    );

    let comment = spans
        .iter()
        .find(|span| span.line == 0)
        .map(|span| span.end);
    assert_eq!(comment, Some("--[[ dos".len()));
}

#[test]
fn a_utf8_bom_is_skipped_as_nvim_reads_it_with_columns_still_counting_it() {
    let path = Path::new("tool");
    let (mut server, _) = started_server();
    let bom = "\u{feff}";

    let with_bom = spans(&mut server, path, &format!("{bom}{SHEBANG}"), &[0..3]);

    let shifted = spans(&mut server, path, SHEBANG, &[0..3])
        .into_iter()
        .map(|span| match span.line {
            0 => Span {
                start: span.start + bom.len(),
                end: span.end + bom.len(),
                ..span
            },
            _ => span,
        })
        .collect::<Vec<_>>();
    assert_eq!(with_bom, shifted);
}

#[test]
fn overlapping_ranges_give_each_span_once_in_order() {
    let path = Path::new("fixture.lua");
    let (mut server, _) = started_server();

    let overlapping = spans(&mut server, path, LUA, &[3..7, 0..5]);

    assert_eq!(overlapping, spans(&mut server, path, LUA, &[0..7]));
}

#[test]
fn a_file_with_no_parser_has_no_highlighter() {
    let (mut server, _) = started_server();

    let highlight = server
        .highlight(Path::new("notes.txt"), b"plain words\n", &[0..1], &[])
        .unwrap();

    assert_eq!(highlight, Highlight::NoHighlighter);
}

#[test]
fn spans_for_some_lines_are_those_of_the_whole_file_on_those_lines() {
    let path = Path::new("fixture.lua");
    let (mut server, _) = started_server();
    // From the second line of the block comment, which starts on line 3, to the function's first statement.
    let lines = 4..7;

    let some = spans(&mut server, path, LUA, std::slice::from_ref(&lines));
    let all = spans(&mut server, path, LUA, &[0..LUA.lines().count()]);

    assert!(!some.is_empty());
    assert_eq!(
        some,
        all.into_iter()
            .filter(|span| lines.contains(&span.line))
            .collect::<Vec<_>>()
    );
}
