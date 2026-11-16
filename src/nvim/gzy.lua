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

-- Opens `path` once the next UI attaches, so a swap file prompt shows in that UI rather than blocking gzy's
-- request. Returns the address the UI attaches to.
function M.prepare_attach(path)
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
            M.edit(path)
          end
        end)
      end,
    })
  end
  return vim.v.servername
end

-- Lines as text for vim.text.diff, which compares newline-terminated lines.
local function joined(lines)
  return #lines == 0 and '' or table.concat(lines, '\n') .. '\n'
end

-- The lines of `buf`'s file as nvim would load them now, or nil when it cannot be read. Read by nvim itself, so
-- line endings, encoding and BOM are detected as on loading, not taken from the buffer's options.
local function disk_lines(buf)
  local path = vim.fn.fnameescape(vim.api.nvim_buf_get_name(buf))
  local scratch = vim.api.nvim_create_buf(false, true)
  local ok = pcall(vim.api.nvim_buf_call, scratch, function()
    vim.cmd('silent noautocmd keepalt read ++edit ' .. path)
  end)
  -- :read puts the file below the scratch buffer's one empty line.
  local lines = vim.api.nvim_buf_get_lines(scratch, 1, -1, false)
  vim.api.nvim_buf_delete(scratch, { force = true })
  return ok and lines or nil
end

-- Maps lines of buffer `buf` to the file on disk. Unchanged when the file cannot be read; then the line is merely
-- off by the unsaved changes.
local function disk_line_mapper(buf)
  local disk = disk_lines(buf)
  if not disk then
    return function(line)
      return line
    end
  end
  local buffer = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  -- Named vim.diff before nvim 0.12. Each hunk is {start_disk, count_disk, start_buffer, count_buffer}; an empty
  -- side's start is the line before the change.
  local hunks = (vim.text.diff or vim.diff)(joined(disk), joined(buffer), { result_type = 'indices' })
  local function last(start, length)
    return length == 0 and start or start + length - 1
  end
  return function(line)
    local mapped = line
    for _, hunk in ipairs(hunks) do
      local disk_start, disk_count, buffer_start, buffer_count = unpack(hunk)
      local first = buffer_count == 0 and buffer_start + 1 or buffer_start
      if line < first then
        break
      end
      -- A changed line lands where its change starts on disk, or on the line after a removal.
      if line < first + buffer_count then
        mapped = disk_count == 0 and disk_start + 1 or disk_start
        break
      end
      mapped = line + last(disk_start, disk_count) - last(buffer_start, buffer_count)
    end
    -- Past the end after a change at the end, which has no line after it.
    return math.max(1, math.min(mapped, #disk))
  end
end

-- Opens `path` as :edit would, keeping the cursor nvim remembers for it; :buffer rather than :edit, which refuses
-- (E37) when the file is the current, modified buffer. Then fires `User GzyEdit` with the file current, for
-- config that would run at VimEnter for `nvim <file>`: gzy's nvim reached VimEnter with no file.
function M.edit(path)
  local buf = vim.fn.bufadd(path)
  -- bufadd() leaves the buffer unlisted, and :buffer keeps it so; :edit would list it.
  vim.bo[buf].buflisted = true
  if buf ~= vim.api.nvim_get_current_buf() then
    local ok, err = pcall(vim.cmd.buffer, buf)
    -- E325 means nvim has already shown its swap file dialog, and the user's choice stands.
    if not ok and not tostring(err):find('E325') then
      vim.notify(tostring(err), vim.log.levels.ERROR)
    end
  end
  if buf == vim.api.nvim_get_current_buf() then
    vim.api.nvim_exec_autocmds('User', { pattern = 'GzyEdit', modeline = false })
  end
end

-- The current file, cursor line on disk and whether the buffer is modified, or nil outside a file.
function M.place()
  local name = vim.api.nvim_buf_get_name(0)
  if vim.bo.buftype ~= '' or name == '' then
    return nil
  end
  local line = vim.api.nvim_win_get_cursor(0)[1]
  if vim.bo.modified then
    line = disk_line_mapper(0)(line)
  end
  return { name, line, vim.bo.modified }
end

return M
