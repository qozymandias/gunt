-- gunt's helpers inside its nvim server, loaded over RPC as the `gunt` module.

local M = {}

-- Buffer types nvim never writes, as in its bt_dontwrite().
local unwritable = { nofile = true, nowrite = true, terminal = true, prompt = true }

-- Bumped by each prepare_attach, so an edit already scheduled for an earlier attach can tell it is stale.
local attach_generation = 0

-- Sends the `gunt_entered` notification on channel `chan` once startup has finished (VimEnter).
function M.notify_entered(chan)
  local function notify()
    vim.rpcnotify(chan, 'gunt_entered')
  end
  if vim.v.vim_did_enter == 1 then
    notify()
  else
    vim.api.nvim_create_autocmd('VimEnter', { once = true, callback = notify })
  end
end

-- Running `$/progress` tasks by client id, then token: { title, message, percentage, begun }.
local lsp_tasks = {}
-- Counts task begins, ordering them.
local lsp_begun = 0

-- An LSP percentage, which some servers send as a fraction.
local function percent(value)
  return type(value) == 'number' and math.floor(value) or nil
end

-- Records one `LspProgress` event; returns whether it was a task's begin, report or end.
local function record_progress(data)
  local value = data.params.value
  if type(value) ~= 'table' then
    return false
  end
  local tasks = lsp_tasks[data.client_id] or {}
  lsp_tasks[data.client_id] = tasks
  local token = data.params.token
  if value.kind == 'begin' or (value.kind == 'report' and not tasks[token]) then
    -- A report for an unknown token began before gunt listened; nvim carries the begin's title over to it.
    lsp_begun = lsp_begun + 1
    tasks[token] = { title = value.title or '', begun = lsp_begun }
  end
  if value.kind == 'end' then
    tasks[token] = nil
  elseif value.kind == 'begin' or value.kind == 'report' then
    -- A report without a message or percentage keeps the previous one (LSP WorkDoneProgressReport).
    tasks[token].message = value.message or tasks[token].message
    tasks[token].percentage = percent(value.percentage) or tasks[token].percentage
  else
    return false
  end
  return true
end

-- The running LSP clients by id, each with its last begun task and a count of its others. Forgets the tasks of
-- clients no longer running.
-- The listed clients and their latest work; `on_listed` is called with each client listed.
local function lsp_summary(on_listed)
  local clients = vim.tbl_filter(function(client)
    -- A client is still listed during its LspDetach on exit, but already stopped.
    return not client:is_stopped()
  end, vim.lsp.get_clients())
  table.sort(clients, function(a, b)
    return a.id < b.id
  end)
  local running = {}
  local summary = vim
    .iter(clients)
    :map(function(client)
      on_listed(client)
      running[client.id] = lsp_tasks[client.id]
      local tasks = vim.tbl_values(lsp_tasks[client.id] or {})
      table.sort(tasks, function(a, b)
        return a.begun > b.begun
      end)
      local last = tasks[1]
      return {
        name = client.name,
        task = last and {
          title = last.title,
          message = last.message,
          percentage = last.percentage,
          others = #tasks - 1,
        },
      }
    end)
    :totable()
  lsp_tasks = running
  return summary
end

-- Sends `gunt_lsp` with the LSP summary on channel `chan` now and whenever a client attaches, detaches, reports
-- progress or exits. Never calls vim.lsp.status(), which would take the progress messages from the user's statusline.
function M.watch_lsp(chan)
  local notify
  -- Clients whose exit is hooked; weak, so a deleted client is not kept alive.
  local hooked = setmetatable({}, { __mode = 'k' })
  local warned = false
  -- A client that exits with no buffer attached fires no LspDetach, and no public event marks an exit, so this
  -- joins the private on_exit callback list (nvim 0.11 and 0.12) of every client listed, attached or not (a
  -- restart re-attaches only the buffers it had). The callback runs in a fast event, hence the schedule; the
  -- client is already stopped by then.
  local function hook_exit(client)
    if hooked[client] then
      return
    end
    hooked[client] = true
    if type(client._on_exit_cbs) ~= 'table' then
      if not warned then
        warned = true
        vim.notify(
          'gunt: this nvim has no Client._on_exit_cbs, so a stopped LSP client can stay in gunt until the next LSP '
            .. 'event',
          vim.log.levels.WARN
        )
      end
      return
    end
    -- A copy: the list can be the user's `on_exit` table, which a restart reuses for the next client.
    client._on_exit_cbs = vim.list_extend({}, client._on_exit_cbs)
    table.insert(client._on_exit_cbs, function()
      vim.schedule(notify)
    end)
  end
  notify = function()
    vim.rpcnotify(chan, 'gunt_lsp', lsp_summary(hook_exit))
  end
  local group = vim.api.nvim_create_augroup('gunt_lsp', {})
  vim.api.nvim_create_autocmd({ 'LspAttach', 'LspDetach' }, { group = group, callback = notify })
  vim.api.nvim_create_autocmd('LspProgress', {
    group = group,
    callback = function(event)
      if record_progress(event.data) then
        notify()
      end
    end,
  })
  notify()
end

-- The autocmd events a stall lists, to show what nvim was doing meanwhile.
local stall_events = {
  'BufReadPre',
  'BufReadPost',
  'BufWritePre',
  'BufWritePost',
  'BufEnter',
  'BufLeave',
  'BufWinEnter',
  'FileType',
  'LspAttach',
  'LspDetach',
  'UIEnter',
  'UILeave',
  'FocusGained',
  'FocusLost',
  'SourcePost',
  'User',
}
-- How often the main loop is checked, and how late a check must run to count as a stall, in ms.
local stall_interval, stall_threshold = 100, 200
-- The most events one stall lists, keeping the latest.
local stall_events_kept = 50
-- Held so the timer is never collected.
local stall_timer

-- Sends `gunt_stall` on channel `chan`, with the delay in ms and the autocmd events since the last check (event,
-- match, ms after that check), whenever a check scheduled every 100ms runs 200ms or more late. The uv timer stops
-- along with the main loop it runs on, so the delay is the gap between checks less the interval.
function M.watch_stalls(chan)
  local events = {}
  local last = vim.uv.hrtime()
  local function since_last(now)
    return math.floor((now - last) / 1e6)
  end
  vim.api.nvim_create_autocmd(stall_events, {
    group = vim.api.nvim_create_augroup('gunt_stall', {}),
    callback = function(args)
      table.insert(events, string.format('%s %s +%dms', args.event, args.match, since_last(vim.uv.hrtime())))
      if #events > stall_events_kept then
        table.remove(events, 1)
      end
    end,
  })
  stall_timer = vim.uv.new_timer()
  stall_timer:start(stall_interval, stall_interval, function()
    vim.schedule(function()
      local now = vim.uv.hrtime()
      local late = since_last(now) - stall_interval
      if late >= stall_threshold then
        vim.rpcnotify(chan, 'gunt_stall', late, events)
      end
      events = {}
      last = now
    end)
  end)
end

-- Loads the first readable file of each filetype among `paths` into a hidden, unlisted buffer, so the user's
-- FileType autocmds start its LSP before any `e`. Returns at once; each file loads in its own scheduled step, so
-- gunt's requests run in between. A file with an existing swap file is unloaded again for `e` to show the swap
-- dialog, which bufload() skips.
function M.warm(paths)
  local group = vim.api.nvim_create_augroup('gunt_warm', { clear = false })
  -- With no UI attached an error would land unseen in :messages, so it waits for the next UI, as `nvim <file>`
  -- would show it.
  local function report(message)
    local function notify()
      vim.notify(message, vim.log.levels.ERROR)
    end
    if #vim.api.nvim_list_uis() > 0 then
      notify()
    else
      vim.api.nvim_create_autocmd('UIEnter', { group = group, once = true, callback = vim.schedule_wrap(notify) })
    end
  end
  -- Returns whether `path` was loaded and kept.
  local function load(path)
    local buf = vim.fn.bufadd(path)
    -- bufload() reads the file in nvim's autocmd window, so a cursor that BufReadPost restores there (from the
    -- '" mark, say) would be lost. bufload() then fires BufWinEnter in that window, after every BufReadPost
    -- autocmd, including any a plugin defined on BufReadPre; this takes the cursor there.
    local cursor
    vim.api.nvim_create_autocmd('BufWinEnter', {
      group = group,
      buffer = buf,
      once = true,
      callback = function()
        cursor = vim.api.nvim_win_get_cursor(0)
      end,
    })
    -- 'shortmess' A skips the ATTENTION message for an existing swap file, which under --embed fills the screen
    -- and waits at a more-prompt. nvim then takes the next swap name. Silent for other messages likewise.
    local shortmess = vim.go.shortmess
    vim.go.shortmess = shortmess .. 'A'
    local ok, err = pcall(vim.cmd, 'silent call bufload(' .. buf .. ')')
    vim.go.shortmess = shortmess
    vim.api.nvim_clear_autocmds({ group = group, buffer = buf })
    local swap = vim.fn.swapname(buf)
    -- Checked after an error too: a failing autocmd leaves the buffer loaded all the same. Forced, as a hook may
    -- have changed it; it was unloaded before, so only changes made while warming are dropped.
    local taken = swap ~= '' and not swap:find('%.swp$')
    if taken then
      local unloaded, unload_err = pcall(vim.cmd.bunload, { args = { buf }, bang = true })
      if not unloaded then
        report('gunt: unloading ' .. path .. ': ' .. tostring(unload_err))
      end
    end
    if not ok then
      report('gunt: warming ' .. path .. ': ' .. tostring(err))
    end
    if taken or not ok then
      return false
    end
    -- Registered only now, as bufload() fired BufWinEnter already.
    if cursor and (cursor[1] ~= 1 or cursor[2] ~= 0) then
      vim.api.nvim_create_autocmd('BufWinEnter', {
        group = group,
        buffer = buf,
        once = true,
        callback = function()
          pcall(vim.api.nvim_win_set_cursor, 0, cursor)
        end,
      })
    end
    return true
  end
  local function filetype(path)
    local ft = vim.filetype.match({ filename = path })
    if ft then
      return ft
    end
    -- A script with no extension is known by its first line. Read in part: the file may be large or binary.
    local file = io.open(path, 'rb')
    if not file then
      return nil
    end
    local head = file:read(4096) or ''
    file:close()
    return vim.filetype.match({ filename = path, contents = vim.split(head, '\n') })
  end
  local done = {}
  local function step(i)
    local path = paths[i]
    if not path then
      return
    end
    local ft = vim.fn.filereadable(path) == 1 and filetype(path)
    if ft and not done[ft] then
      done[ft] = vim.fn.bufloaded(path) == 1 or load(path)
    end
    vim.schedule(function()
      step(i + 1)
    end)
  end
  vim.schedule(function()
    step(1)
  end)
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

-- Maps <leader>gg back to gunt and runs the quit override. Returns whether <leader>gg was already mapped.
function M.set_up(quit_override)
  local desc = 'gunt: back to gunt'
  local existing = vim.fn.maparg('<leader>gg', 'n', false, true)
  -- gunt's own from an earlier set-up gunt never heard back from, when a cancelled switch left it to run late.
  local replaced = next(existing) ~= nil and existing.desc ~= desc
  vim.keymap.set('n', '<leader>gg', '<Cmd>detach<CR>', { desc = desc })
  assert(loadstring(quit_override, '=quit.lua'))()
  return replaced
end

-- Opens `path` once the next UI attaches, with the cursor on `line` when given, so a swap file prompt shows in that
-- UI rather than blocking gunt's request. Returns the address the UI attaches to.
function M.prepare_attach(path, line)
  -- Cleared each time, so an attach that never happened leaves no edit behind for a later one.
  local group = vim.api.nvim_create_augroup('gunt_edit', { clear = true })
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
          -- Dropped once superseded, or with no UI left: a swap file dialog would then block gunt's next request.
          if generation == attach_generation and #vim.api.nvim_list_uis() > 0 then
            M.edit(path, line)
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

-- Opens `path` as :edit would, keeping the cursor nvim remembers for it unless `line` is given, which is clamped to
-- the buffer; :buffer rather than :edit, which refuses (E37) when the file is the current, modified buffer. Then
-- fires `User GuntEdit` with the file current, for config that would run at VimEnter for `nvim <file>`: gunt's nvim
-- reached VimEnter with no file.
function M.edit(path, line)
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
    -- Set before GuntEdit, which may open a window (a file explorer) and move into it.
    if line then
      local last = vim.api.nvim_buf_line_count(buf)
      vim.api.nvim_win_set_cursor(0, { math.min(line, last), 0 })
    end
    vim.api.nvim_exec_autocmds('User', { pattern = 'GuntEdit', modeline = false })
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

-- Whether position (r1, c1) comes before (r2, c2).
local function before(r1, c1, r2, c2)
  return r1 < r2 or (r1 == r2 and c1 < c2)
end

-- The overlap of two {start_row, start_col, end_row, end_col} ranges, or nil when they do not overlap.
local function intersection(a, b)
  local start = before(a[1], a[2], b[1], b[2]) and b or a
  local finish = before(b[3], b[4], a[3], a[4]) and b or a
  if before(start[1], start[2], finish[3], finish[4]) then
    return { start[1], start[2], finish[3], finish[4] }
  end
end

-- The highlights nvim's treesitter highlighter would add to rows first..last-1 of `buf`, in the order nvim applies
-- them: by priority, then by tree (an injection after its parent), then as added.
local function marks(parser, buf, first, last)
  -- nvim 0.12 draws a capture only where it overlaps its tree's regions and the buffer; 0.11 draws it on every row
  -- of its tree's root.
  local clips = vim.fn.has('nvim-0.12') == 1
  local found = {}
  local trees = 0
  local line_count = vim.api.nvim_buf_line_count(buf)
  parser:for_each_tree(function(tstree, tree)
    local lang = tree:lang()
    local query = vim.treesitter.query.get(lang, 'highlights')
    if not tstree or not query then
      return
    end
    trees = trees + 1
    local root_start, _, root_end = tstree:root():range()
    local regions = clips and tstree:included_ranges(false) or { { root_start, 0, root_end + 1, 0 } }
    for capture, node, metadata in query:iter_captures(tstree:root(), buf, first, last) do
      local name = query.captures[capture]
      -- Names starting with an underscore are only for predicates.
      if not vim.startswith(name, '_') then
        local group = vim.api.nvim_get_hl_id_by_name('@' .. name .. '.' .. lang)
        local priority = tonumber(metadata.priority or metadata[capture] and metadata[capture].priority)
          or vim.hl.priorities.treesitter
        -- As nvim does, so that nospell overrides spell.
        if name == 'nospell' then
          priority = priority + 1
        end
        local range = vim.treesitter.get_range(node, buf, metadata[capture])
        for _, region in ipairs(regions) do
          local overlap = intersection(region, { range[1], range[2], range[4], range[5] })
          -- nvim 0.12 drops a highlight that ends past the buffer.
          if overlap and (not clips or overlap[3] + (overlap[4] > 0 and 1 or 0) <= line_count) then
            table.insert(found, {
              range = overlap,
              group = group,
              -- nvim's decorations order by priority, then subpriority (the tree), in its upper and lower 16 bits.
              rank = priority * 65536 + trees,
              order = #found,
            })
          end
        end
      end
    end
  end)
  table.sort(found, function(a, b)
    if a.rank ~= b.rank then
      return a.rank < b.rank
    end
    return a.order < b.order
  end)
  return found
end

-- Whether highlight group attributes `attrs` underline, in any of nvim's styles.
local function underlined(attrs)
  return attrs.underline or attrs.undercurl or attrs.underdouble or attrs.underdotted or attrs.underdashed or false
end

-- Applies highlight group attributes `attrs` over `style`, as nvim's hl_combine_attr does: colours replace where
-- set, and attributes add up unless the group is `nocombine`. A later underline style replaces an earlier one, so
-- the text stays underlined either way.
local function combine(style, attrs)
  local nocombine = attrs.nocombine
  return {
    fg = attrs.fg or style.fg,
    bg = attrs.bg or style.bg,
    bold = (attrs.bold or false) or (not nocombine and style.bold),
    italic = (attrs.italic or false) or (not nocombine and style.italic),
    underline = underlined(attrs) or (not nocombine and style.underline),
    reverse = (attrs.reverse or false) or (not nocombine and style.reverse),
  }
end

local function same(a, b)
  return a.fg == b.fg
    and a.bg == b.bg
    and a.bold == b.bold
    and a.italic == b.italic
    and a.underline == b.underline
    and a.reverse == b.reverse
end

local plain = { bold = false, italic = false, underline = false, reverse = false }

-- Spans for `row` (0-based) of `text`, from `marks` sorted as nvim applies them; `attrs` caches group attributes.
local function line_spans(row, text, marks_on_line, attrs, spans)
  local cuts = { 0, #text }
  local covering = vim
    .iter(marks_on_line)
    :map(function(mark)
      local start = mark.range[1] == row and mark.range[2] or 0
      local finish = math.min(mark.range[3] == row and mark.range[4] or #text, #text)
      table.insert(cuts, start)
      table.insert(cuts, finish)
      return { start = start, finish = finish, group = mark.group }
    end)
    :totable()
  table.sort(cuts)
  local previous
  for i = 1, #cuts - 1 do
    local start, finish = cuts[i], cuts[i + 1]
    if start < finish then
      local style = vim.iter(covering):fold(plain, function(style, mark)
        if mark.start <= start and finish <= mark.finish then
          attrs[mark.group] = attrs[mark.group] or vim.api.nvim_get_hl(0, { id = mark.group, link = false })
          return combine(style, attrs[mark.group])
        end
        return style
      end)
      if previous and previous[3] == start and same(previous.style, style) then
        previous[3] = finish
      elseif not same(style, plain) then
        previous = { row, start, finish, style = style }
        table.insert(spans, previous)
      end
    end
  end
end

-- `ranges` ({first, last} rows) sorted, with overlapping and touching ones merged, so each row is covered once.
local function merged(ranges)
  table.sort(ranges, function(a, b)
    return a[1] < b[1]
  end)
  return vim.iter(ranges):fold({}, function(result, range)
    local previous = result[#result]
    if previous and range[1] <= previous[2] then
      previous[2] = math.max(previous[2], range[2])
    else
      table.insert(result, { range[1], range[2] })
    end
    return result
  end)
end

-- Whether nvim reads `text` with 'fileformat' dos: forced when 'fileformats' names only dos (or is empty and
-- 'fileformat' is dos), otherwise detected when 'fileformats' includes dos and every line ends in CRLF.
local function dos(text)
  local formats = vim.split(vim.go.fileformats, ',', { trimempty = true })
  if #formats <= 1 then
    return (formats[1] or vim.go.fileformat) == 'dos'
  end
  return vim.tbl_contains(formats, 'dos')
    and text:find('\n') ~= nil
    and not text:find('^\n')
    and not text:find('[^\r]\n')
end

local utf8_bom = '\239\187\191'

-- Words in a node type, such as function_item or class_definition, that make it a scope.
local scope_words = {
  ['function'] = true,
  method = true,
  class = true,
  impl = true,
  trait = true,
  struct = true,
  enum = true,
  interface = true,
  module = true,
  mod = true,
  namespace = true,
}

-- Whether a node of `type` is a definition a hunk can be inside: grammars name these <words>_item,
-- <words>_definition or <words>_declaration, with a word such as function or class among the words. A heuristic,
-- not a query, as no query nvim ships names them for every language.
local function is_scope(type)
  local words = vim.split(type, '_', { plain = true })
  local last = table.remove(words)
  return (last == 'item' or last == 'definition' or last == 'declaration')
    and vim.iter(words):any(function(word)
      return scope_words[word] == true
    end)
end

-- Whether a definition named `name` is test code by the usual conventions: named test or tests (a Rust test module),
-- or test then _ or a capital (test_x in Python and Rust, TestX in Go, testX in JUnit 3). Only the name's last part
-- counts, so M.test_x and M:test_x are tests too.
local function is_test_name(name)
  local last = name:match('[%w_]+$') or ''
  local lower = last:lower()
  return lower == 'test' or lower == 'tests' or last:match('^[Tt]est[_%u]') ~= nil
end

-- What encloses `row` (0-based) of `lines` in `buf`: {lines, test}, the first line of each scope enclosing it and
-- starting above it, outermost first, trimmed of an opening brace (the host language's, then those of the innermost
-- language injected there), and whether any scope around it, including one starting on it, is named as a test.
local function enclosing(parser, buf, lines, row)
  local line = lines[row + 1] or ''
  local col = (line:find('%S') or 1) - 1
  local range = { row, col, row, col }
  local found, test = {}, false
  local function walk(tree)
    local node = tree:named_node_for_range(range, { ignore_injections = true })
    local scopes = {}
    while node do
      local start = node:start()
      if is_scope(node:type()) then
        if start < row then
          table.insert(scopes, 1, (vim.trim(lines[start + 1]):gsub('%s*{$', '')))
        end
        local name = node:field('name')[1]
        test = test or (name ~= nil and is_test_name(vim.treesitter.get_node_text(name, buf)))
      end
      node = node:parent()
    end
    vim.list_extend(found, scopes)
  end
  walk(parser)
  local injected = parser:language_for_range(range)
  if injected ~= parser then
    walk(injected)
  end
  return { found, test }
end

-- Highlights `ranges` ({first, last} rows, 0-based, last exclusive) of `text` as the contents of `path`, as nvim's
-- treesitter highlighter draws them under the current colourscheme, with the scopes enclosing each of `scope_rows`.
-- Returns {spans, scopes}: a list of {row, start_col, end_col, fg, bg, bold, italic, underline, reverse} spans with
-- byte columns into `text` and nil for a default colour, then a list of {row, lines} for the rows inside any scope
-- (see `scopes`). nil when the file's filetype has no parser with highlights.
local function highlight(path, text, ranges, scope_rows)
  local buf = vim.api.nvim_create_buf(false, true)
  local ok, result = pcall(function()
    -- nvim reads a file without its UTF-8 byte order mark when 'fileencodings' includes ucs-bom.
    local skipped = 0
    if vim.startswith(text, utf8_bom) and vim.tbl_contains(vim.split(vim.go.fileencodings, ','), 'ucs-bom') then
      text = text:sub(#utf8_bom + 1)
      skipped = #utf8_bom
    end
    -- Removing a CR at the end of a line leaves the columns before it as they were.
    if dos(text) then
      text = text:gsub('\r\n', '\n')
    end
    local lines = vim.split(text, '\n', { plain = true })
    if #lines > 1 and lines[#lines] == '' then
      table.remove(lines)
    end
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    -- From the contents too, so a shebang decides when the name does not.
    local filetype = vim.filetype.match({ buf = buf, filename = path })
    local lang = filetype and vim.treesitter.language.get_lang(filetype)
    local parser = lang and vim.treesitter.get_parser(buf, lang, { error = false })
    if not parser or not vim.treesitter.query.get(lang, 'highlights') then
      return nil
    end
    parser:parse(true)
    local attrs = {}
    local spans = {}
    for _, range in ipairs(merged(ranges)) do
      local first, last = range[1], math.min(range[2], #lines)
      local by_row = {}
      for _, mark in ipairs(marks(parser, buf, first, last)) do
        for row = math.max(mark.range[1], first), math.min(mark.range[3], last - 1) do
          by_row[row] = by_row[row] or {}
          table.insert(by_row[row], mark)
        end
      end
      for row = first, last - 1 do
        line_spans(row, lines[row + 1], by_row[row] or {}, attrs, spans)
      end
    end
    local enclosing = vim
      .iter(scope_rows or {})
      :filter(function(row)
        return row < #lines
      end)
      :map(function(row)
        local around = enclosing(parser, buf, lines, row)
        return { row, around[1], around[2] }
      end)
      :filter(function(row)
        return #row[2] > 0 or row[3]
      end)
      :totable()
    return {
      vim
        .iter(spans)
        :map(function(span)
          local style = span.style
          local shift = span[1] == 0 and skipped or 0
          return {
            span[1],
            span[2] + shift,
            span[3] + shift,
            style.fg or vim.NIL,
            style.bg or vim.NIL,
            style.bold,
            style.italic,
            style.underline,
            style.reverse,
          }
        end)
        :totable(),
      enclosing,
    }
  end)
  vim.api.nvim_buf_delete(buf, { force = true })
  if not ok then
    error(result, 0)
  end
  return result
end

-- `highlight` with every autocommand ignored, so the scratch buffer starts no plugin or LSP client.
function M.highlight(path, text, ranges, scope_rows)
  local eventignore = vim.o.eventignore
  vim.o.eventignore = 'all'
  local ok, result = pcall(highlight, path, text, ranges, scope_rows)
  vim.o.eventignore = eventignore
  if not ok then
    error(result, 0)
  end
  return result
end

-- {fg, bg} of Normal, then the backgrounds nvim draws DiffAdd, DiffDelete and Visual with: a reversed group's is its
-- foreground, or Normal's when it sets none. nil where the terminal's default colour shows.
function M.theme()
  local normal = vim.api.nvim_get_hl(0, { name = 'Normal', link = false })
  local function background(name)
    local attrs = vim.api.nvim_get_hl(0, { name = name, link = false })
    if attrs.reverse then
      return attrs.fg or normal.fg or vim.NIL
    end
    return attrs.bg or vim.NIL
  end
  return {
    normal.fg or vim.NIL,
    normal.bg or vim.NIL,
    background('DiffAdd'),
    background('DiffDelete'),
    background('Visual'),
  }
end

return M
