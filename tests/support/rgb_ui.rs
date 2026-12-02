//! An RGB test UI that records what nvim draws, with each cell's attributes: the oracle for gunt's highlight
//! spans.

use std::{
    collections::HashMap,
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use gunt::nvim::{Rgb, Style};
use nvim_rs::{
    Handler, Neovim, UiAttachOptions, Value, compat::tokio::Compat, create::tokio::new_path,
};
use tokio::{io::WriteHalf, net::UnixStream, sync::Notify};

type Writer = Compat<WriteHalf<UnixStream>>;

/// Shows `text` in a scratch buffer of the current window, with the filetype nvim detects for it as `path`
/// and nvim's own treesitter highlighter, parsed up front so the first redraw is already highlighted.
const SHOW: &str = r#"
local path, text = ...
local buf = vim.api.nvim_create_buf(false, true)
local lines = vim.split(text, '\n', { plain = true })
if lines[#lines] == '' then
  table.remove(lines)
end
vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
local lang = vim.treesitter.language.get_lang(assert(vim.filetype.match({ buf = buf, filename = path })))
vim.api.nvim_set_current_buf(buf)
pcall(vim.cmd.NoMatchParen)
vim.treesitter.start(buf, lang)
vim.treesitter.get_parser(buf):parse(true)
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub style: Style,
}

#[derive(Default)]
struct Screen {
    rows: Vec<Vec<Cell>>,
    styles: HashMap<u64, Style>,
}

#[derive(Clone, Default)]
struct Recorder {
    screen: Arc<Mutex<Screen>>,
    flushed: Arc<Notify>,
}

impl Handler for Recorder {
    type Writer = Writer;

    async fn handle_notify(&self, name: String, args: Vec<Value>, _nvim: Neovim<Writer>) {
        if name != "redraw" {
            return;
        }
        let flushes = {
            let mut screen = self.screen.lock().unwrap();
            args.iter()
                .map(|event| screen.apply(event))
                .collect::<Vec<_>>()
        };
        if flushes.contains(&true) {
            self.flushed.notify_one();
        }
    }
}

impl Screen {
    /// Applies one redraw event, `[name, args...]`. Returns whether it was a flush.
    fn apply(&mut self, event: &Value) -> bool {
        let event = event.as_array().unwrap();
        let name = event[0].as_str().unwrap();
        let calls = event[1..].iter().map(|call| call.as_array().unwrap());
        match name {
            "grid_resize" => calls.for_each(|call| {
                let width = call[1].as_u64().unwrap() as usize;
                let height = call[2].as_u64().unwrap() as usize;
                self.rows = vec![vec![Cell::blank(); width]; height];
            }),
            "grid_clear" => self
                .rows
                .iter_mut()
                .flatten()
                .for_each(|cell| *cell = Cell::blank()),
            "hl_attr_define" => calls.for_each(|call| {
                let style = Self::style(call[1].as_map().unwrap());
                self.styles.insert(call[0].as_u64().unwrap(), style);
            }),
            "grid_line" => calls.for_each(|call| self.line(call)),
            "grid_scroll" => panic!("the RGB UI does not handle grid_scroll"),
            "flush" => return true,
            _ => {}
        }
        false
    }

    /// `[grid, row, col_start, cells, wrap]`, each cell `[text, hl_id?, repeat?]`; a missing hl_id is the
    /// previous cell's.
    fn line(&mut self, call: &[Value]) {
        let row = call[1].as_u64().unwrap() as usize;
        let start = call[2].as_u64().unwrap() as usize;
        let cells = call[3]
            .as_array()
            .unwrap()
            .iter()
            .scan(0, |id, cell| {
                let cell = cell.as_array().unwrap();
                if let Some(next) = cell.get(1) {
                    *id = next.as_u64().unwrap();
                }
                let repeat = cell.get(2).map_or(1, |repeat| repeat.as_u64().unwrap());
                Some((cell[0].as_str().unwrap().to_owned(), *id, repeat))
            })
            .flat_map(|(text, id, repeat)| {
                let style = self.styles.get(&id).copied().unwrap_or_default();
                (0..repeat).map(move |_| Cell {
                    text: text.clone(),
                    style,
                })
            })
            .collect::<Vec<_>>();
        self.rows[row][start..start + cells.len()].clone_from_slice(&cells);
    }

    fn style(attrs: &[(Value, Value)]) -> Style {
        let get = |key: &str| {
            attrs
                .iter()
                .find(|(name, _)| name.as_str() == Some(key))
                .map(|(_, value)| value)
        };
        let colour = |key| get(key).map(|value| Rgb(value.as_u64().unwrap() as u32));
        let flag = |key| get(key).is_some_and(|value| value.as_bool() == Some(true));
        Style {
            fg: colour("foreground"),
            bg: colour("background"),
            bold: flag("bold"),
            italic: flag("italic"),
            underline: [
                "underline",
                "undercurl",
                "underdouble",
                "underdotted",
                "underdashed",
            ]
            .into_iter()
            .any(flag),
            reverse: flag("reverse"),
        }
    }
}

impl Cell {
    fn blank() -> Self {
        Self {
            text: " ".to_owned(),
            style: Style::default(),
        }
    }
}

/// What nvim draws for `text` shown as `path` in the nvim at `server_name`: one row of cells per line of `text`.
/// The text must have no tabs or wide characters, so that a cell is a byte.
pub fn render(server_name: &OsStr, path: &Path, text: &str) -> Vec<Vec<Cell>> {
    let lines = text.lines().count();
    let width = text.lines().map(str::len).max().unwrap_or(0) + 10;
    let recorder = Recorder::default();
    runtime().block_on(async {
        let (nvim, io) = new_path(server_name, recorder.clone()).await.unwrap();
        let path = Value::Binary(path.as_os_str().as_bytes().to_vec());
        nvim.exec_lua(SHOW, vec![path, text.into()]).await.unwrap();
        let mut options = UiAttachOptions::new();
        options.set_rgb(true).set_linegrid_external(true);
        nvim.ui_attach(width as i64, lines as i64 + 3, &options)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), recorder.flushed.notified())
            .await
            .expect("nvim never flushed a redraw");
        nvim.ui_detach().await.unwrap();
        io.abort();
    });
    let screen = recorder.screen.lock().unwrap();
    screen.rows[..lines].to_vec()
}

/// Runs `code` in the nvim at `server_name`.
pub fn lua(server_name: &OsStr, code: &str) {
    runtime().block_on(async {
        let (nvim, io) = new_path(server_name, Recorder::default()).await.unwrap();
        nvim.exec_lua(code, vec![]).await.unwrap();
        io.abort();
    });
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
