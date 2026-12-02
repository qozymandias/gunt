-- Spike T2: quitting the last window detaches the UI instead of stopping the shared nvim server.
--
-- ExitPre fires for every path that would stop the server (typed, mapped, `vim.cmd("q")`, :qa, :wqa, ZZ,
-- ZQ). nvim aborts the quit when an autocmd has closed the quitting window (`before_quit_autocmds` in
-- src/nvim/ex_docmd.c, v0.12.4), so the window is swapped for a split of itself and the UI detaches.
--
-- ExitPre fires before nvim's modified-buffer checks, before :wqa/:xa write (:wq and :x have already written)
-- and cannot see `!`, so the quit command is captured as typed (or from ZZ/ZQ) and nvim's checks
-- (check_changed_any in src/nvim/ex_cmds2.c) are reproduced. With modified buffers:
--   :qa!                     all discarded
--   :wqa :xa                 written, keeping :confirm
--   :q! ZQ :wq! :x!          shown buffers discarded; hidden ones go through the rules below
--   'autowriteall'           written
--   'confirm' or :confirm    nvim's save dialog for any the autowrite did not save, one buffer at a time in
--                            nvim's order
--   otherwise                left alone, so nvim refuses with E37/E162 as usual
--   vim.cmd("q!") etc.       command unknown, left alone: nvim stops the server and gunt restarts it cold
-- A command line counts only when its quit is the last command and the only quit; `:q! | q` is unknown.
-- The UI detaches only once no modified buffer is left; a failed write or a cancelled dialog stays attached.

local group = vim.api.nvim_create_augroup("gunt_quit_override", { clear = true })

-- The quit command about to run, when it came from the command line, ZZ or ZQ.
local pending
-- The same, handed over by QuitPre to the ExitPre of the quit that is running.
local current

local quit_cmds = {
    quit = true,
    qall = true,
    quitall = true,
    exit = true,
    xit = true,
    wq = true,
    wqall = true,
    xall = true,
}

-- Mirrors bufIsChanged(): buffers whose type cannot be written never block a quit.
local function modified_bufs()
    return vim.iter(vim.api.nvim_list_bufs())
        :filter(function(buf)
            local buftype = vim.bo[buf].buftype
            return vim.bo[buf].modified and (buftype == "" or buftype == "acwrite")
        end)
        :totable()
end

local function discard(buf)
    if vim.api.nvim_buf_get_name(buf) == "" then
        -- No file to reload; emptying it is the closest a living server gets to the text going with the process.
        vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
        vim.bo[buf].modified = false
    else
        vim.api.nvim_buf_call(buf, function()
            vim.cmd("edit!")
        end)
    end
end

local function write(buf)
    vim.api.nvim_buf_call(buf, function()
        -- Silent (errors still show): a "written" message after the dialog holds a hit-enter prompt that delays
        -- the detach until dismissed, where nvim would have just exited.
        vim.cmd("silent write")
    end)
end

local function named(buf)
    return vim.api.nvim_buf_get_name(buf) ~= ""
end

-- As dialog_changed()'s Yes: written without the 'readonly' check, and an unnamed buffer saved as "Untitled".
-- Both are put back if the write fails.
local function save(buf)
    local readonly, unnamed = vim.bo[buf].readonly, not named(buf)
    vim.bo[buf].readonly = false
    if unnamed then
        vim.api.nvim_buf_set_name(buf, "Untitled")
    end
    local ok, err = pcall(write, buf)
    if not ok then
        vim.bo[buf].readonly = readonly
        if unnamed then
            vim.api.nvim_buf_call(buf, function()
                vim.cmd("silent 0file")
            end)
        end
        error(err, 0)
    end
end

-- Mirrors dialog_changed() (src/nvim/ex_cmds2.c). nvim's "No" only marks the buffer unchanged before the process
-- exits; the server lives on here, so it reverts. Cancel leaves the buffer modified.
local function ask(buf)
    local all = #vim.tbl_filter(named, modified_bufs()) > 1
    local name = named(buf) and vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buf), ":~:.") or "Untitled"
    local choice = vim.fn.confirm(
        ('Save changes to "%s"?'):format(name),
        all and "&Yes\n&No\n&Save All\n&Discard All\n&Cancel" or "&Yes\n&No\n&Cancel",
        1,
        "Question"
    )
    if choice == 1 then
        save(buf)
    elseif choice == 2 then
        discard(buf)
    elseif all and choice == 3 then
        -- As nvim: unnamed and read-only buffers are skipped, so one asked about here stops the quit.
        vim.iter(modified_bufs())
            :filter(function(b)
                return named(b) and not vim.bo[b].readonly
            end)
            :each(write)
    elseif all and choice == 4 then
        vim.iter(modified_bufs()):each(discard)
    end
end

-- Mirrors check_changed_any(): buffer by buffer, the autowrite and then the dialog, stopping at the first one
-- left modified.
local function check_each(bufs, confirm)
    for _, buf in ipairs(bufs) do
        if vim.bo[buf].modified and vim.o.autowriteall then
            -- As check_changed(): a buffer the autowrite could not save goes to the dialog instead.
            local ok, err = pcall(write, buf)
            if not ok and not confirm then
                error(err, 0)
            end
        end
        if vim.bo[buf].modified and confirm then
            ask(buf)
        end
        if vim.bo[buf].modified then
            return
        end
    end
end

-- check_changed_any()'s order: the current buffer, buffers shown in this tab page, then other tab pages, then
-- the rest.
local function native_order(bufs)
    local wanted = vim.iter(bufs):fold({}, function(set, buf)
        set[buf] = true
        return set
    end)
    local function shown_in(tab)
        return vim.iter(vim.api.nvim_tabpage_list_wins(tab)):map(vim.api.nvim_win_get_buf):totable()
    end
    local order = vim.iter({
        { vim.api.nvim_get_current_buf() },
        shown_in(0),
        vim.iter(vim.api.nvim_list_tabpages()):map(shown_in):flatten():totable(),
        vim.api.nvim_list_bufs(),
    }):flatten():totable()
    local seen = {}
    return vim.iter(order)
        :filter(function(buf)
            local first = wanted[buf] and not seen[buf]
            seen[buf] = true
            return first
        end)
        :totable()
end

-- What to run before detaching, or nil to leave the quit to nvim.
local function plan(cmd, modified)
    if #modified == 0 then
        return function() end
    end
    if not quit_cmds[cmd.name] then
        return nil
    end
    if cmd.name == "wqall" or cmd.name == "xall" then
        return function()
            -- Silent as in write(); nvim's dialogs show regardless (msg_silent is reset in do_dialog, message.c).
            vim.cmd((cmd.confirm and "confirm " or "") .. "silent " .. (cmd.bang and "wall!" or "wall"))
        end
    end
    if cmd.bang and (cmd.name == "qall" or cmd.name == "quitall") then
        return function()
            vim.iter(modified):each(discard)
        end
    end
    -- A forced :q, :wq or :x checks only hidden buffers; the shown ones are abandoned with the window.
    local function shown(buf)
        return cmd.bang and #vim.fn.win_findbuf(buf) > 0
    end
    local checked = native_order(vim.iter(modified)
        :filter(function(buf)
            return not shown(buf)
        end)
        :totable())
    local confirm = (vim.o.confirm or cmd.confirm) and vim.o.write
    if #checked > 0 and not confirm and not vim.o.autowriteall then
        return nil
    end
    return function()
        vim.iter(modified):filter(shown):each(discard)
        check_each(checked, confirm)
    end
end

-- Closing the quitting window cancels the quit. The minimums are dropped so the split fits however the user
-- set them (E36), and equalalways so closing the window does not re-equalise. Turning equalalways back on
-- equalises anyway, so the sizes are put back last.
local function swap_window()
    local win = vim.api.nvim_get_current_win()
    local layout = vim.fn.winrestcmd()
    local saved = {
        equalalways = vim.o.equalalways,
        winminheight = vim.o.winminheight,
        winminwidth = vim.o.winminwidth,
    }
    vim.o.equalalways = false
    vim.o.winminheight = 0
    vim.o.winminwidth = 0
    local ok, err = pcall(function()
        vim.cmd.split()
        vim.api.nvim_win_close(win, true)
    end)
    vim.iter(saved):each(function(name, value)
        vim.o[name] = value
    end)
    if not ok then
        -- The quit goes ahead and stops the server; the error is the only sign before gunt restarts it cold.
        error(err, 0)
    end
    vim.cmd(layout)
end

-- Clears a remembered quit when nvim next waits for input, so a later quit through vim.cmd() is never mistaken
-- for it. Not vim.schedule: a QuitPre handler calling vim.wait() would run it before ExitPre.
local function remember(cmd)
    pending = cmd
    if cmd then
        vim.api.nvim_create_autocmd("SafeState", {
            group = group,
            once = true,
            callback = function()
                pending = nil
            end,
        })
    end
end

-- The quit a command line runs, when it is the line's only quit and its last command; anything else is unknown.
-- Commands that take `|` as an argument (:if, :normal) hide what follows.
local function quit_in(line)
    local ok, parsed = pcall(vim.api.nvim_parse_cmd, line, {})
    if not ok then
        return nil
    end
    if quit_cmds[parsed.cmd] then
        return parsed.nextcmd == "" and { name = parsed.cmd, bang = parsed.bang, confirm = parsed.mods.confirm }
            or nil
    end
    if parsed.nextcmd ~= "" then
        return quit_in(parsed.nextcmd)
    end
end

vim.api.nvim_create_autocmd("CmdlineLeave", {
    group = group,
    pattern = ":",
    callback = function()
        -- Always replaced, so a mapping's earlier quit line is not taken for a later `vim.cmd("q")`.
        remember(not vim.v.event.abort and quit_in(vim.fn.getcmdline()) or nil)
    end,
})

-- ZZ and ZQ run `x` and `q!` without the command line. noremap, so the builtin still runs; a user's own
-- mapping is left alone and its quits count as unknown.
vim.iter({ ZZ = { name = "xit", bang = false }, ZQ = { name = "quit", bang = true } }):each(function(lhs, cmd)
    if vim.fn.maparg(lhs, "n") == "" then
        vim.keymap.set("n", lhs, function()
            remember(cmd)
            return lhs
        end, { expr = true, desc = "gunt: detach instead of stopping the server on the last window" })
    end
end)

-- QuitPre runs just before ExitPre in before_quit_autocmds() (src/nvim/ex_docmd.c) and for every quit, so the
-- remembered command belongs to this quit and no later one.
vim.api.nvim_create_autocmd("QuitPre", {
    group = group,
    callback = function()
        current, pending = pending, nil
    end,
})

vim.api.nvim_create_autocmd("ExitPre", {
    group = group,
    callback = function()
        local cmd = current or {}
        current = nil
        -- gunt stops the server over RPC with no UI attached; that quit must go through.
        if #vim.api.nvim_list_uis() == 0 then
            return
        end
        local finish = plan(cmd, modified_bufs())
        if not finish then
            return
        end
        swap_window()
        vim.schedule(function()
            local ok, err = pcall(finish)
            if not ok then
                vim.notify(tostring(err), vim.log.levels.ERROR)
            elseif #modified_bufs() == 0 then
                vim.cmd.detach()
            end
        end)
    end,
})
