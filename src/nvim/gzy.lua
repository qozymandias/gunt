-- gzy's helpers inside its nvim server, loaded over RPC as the `gzy` module.

local M = {}

-- Buffer types nvim never writes, as in its bt_dontwrite().
local unwritable = { nofile = true, nowrite = true, terminal = true, prompt = true }

-- Bumped by each prepare_attach, so an edit already scheduled for an earlier attach can tell it is stale.
local attach_generation = 0

-- Sends the `gzy_entered` notification on channel `chan` once startup has finished (VimEnter).
function M.notify_entered(chan)
  local function notify()
    vim.rpcnotify(chan, 'gzy_entered')
  end
  if vim.v.vim_did_enter == 1 then
    notify()
  else
    vim.api.nvim_create_autocmd('VimEnter', { once = true, callback = notify })
  end
end

-- Names of buffers with unsaved changes that :wall would write; an unnamed buffer is ''.
function M.modified_buffers()
  return vim
    .iter(vim.api.nvim_list_bufs())
    :filter(function(buf)
      return vim.bo[buf].modified and not unwritable[vim.bo[buf].buftype]
    end)
    :map(vim.api.nvim_buf_get_name)
    :totable()
end

-- Writes every modified buffer; returns nil, or nvim's message for the first one that failed.
function M.write_all()
  local ok, err = pcall(vim.cmd.wall)
  if not ok then
    return (tostring(err):gsub('^Vim:', ''))
  end
end

-- Maps <leader>gg back to gzy and runs the quit override. Returns whether <leader>gg was already mapped.
function M.set_up(quit_override)
  local replaced = next(vim.fn.maparg('<leader>gg', 'n', false, true)) ~= nil
  vim.keymap.set('n', '<leader>gg', '<Cmd>detach<CR>', { desc = 'gzy: back to gzy' })
  assert(loadstring(quit_override, '=quit.lua'))()
  return replaced
end

-- Opens `path` at `line` (clamped to the buffer) once the next UI attaches, so a swap file prompt shows in that
-- UI rather than blocking gzy's request. Returns the address the UI attaches to.
function M.prepare_attach(path, line)
  -- Cleared each time, so an attach that never happened leaves no edit behind for a later one.
  local group = vim.api.nvim_create_augroup('gzy_edit', { clear = true })
  attach_generation = attach_generation + 1
  local generation = attach_generation
  if path then
    vim.api.nvim_create_autocmd('UIEnter', {
      group = group,
      once = true,
      -- Scheduled out of the autocmd: nested inside it, a FileType event during the file's BufReadPre (lazy.nvim
      -- loading plugins) leaves did_filetype() set through BufRead, so detection, ftplugins and LSP skip the file.
      callback = function()
        vim.schedule(function()
          -- Dropped once superseded, or with no UI left: a swap file dialog would then block gzy's next request.
          if generation == attach_generation and #vim.api.nvim_list_uis() > 0 then
            M.edit(path, line)
          end
        end)
      end,
    })
  end
  return vim.v.servername
end

function M.edit(path, line)
  local buf = vim.fn.bufadd(path)
  -- bufadd() leaves the buffer unlisted, and :buffer keeps it so; :edit would list it.
  vim.bo[buf].buflisted = true
  if buf ~= vim.api.nvim_get_current_buf() then
    -- :buffer rather than :edit, which refuses (E37) when the file is the current, modified buffer.
    local ok, err = pcall(vim.cmd.buffer, buf)
    -- E325 means nvim has already shown its swap file dialog, and the user's choice stands.
    if not ok and not tostring(err):find('E325') then
      vim.notify(tostring(err), vim.log.levels.ERROR)
    end
  end
  if buf == vim.api.nvim_get_current_buf() then
    vim.api.nvim_win_set_cursor(0, { math.min(line, vim.api.nvim_buf_line_count(buf)), 0 })
  end
end

-- The current file and cursor line, or nil outside a file.
function M.place()
  local name = vim.api.nvim_buf_get_name(0)
  if vim.bo.buftype ~= '' or name == '' then
    return nil
  end
  return { name, vim.api.nvim_win_get_cursor(0)[1] }
end

return M
