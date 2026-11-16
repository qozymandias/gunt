-- Spike T2, rejected candidate kept for the comparison table: rewrite typed quit commands with cmdline
-- abbreviations and remap ZZ/ZQ.

local function last_window()
    local normal = vim.tbl_filter(function(win)
        return vim.api.nvim_win_get_config(win).relative == ""
    end, vim.api.nvim_tabpage_list_wins(0))
    return #normal == 1 and #vim.api.nvim_list_tabpages() == 1
end

vim.iter({ q = "detach", wq = "write | detach", x = "update | detach" }):each(function(lhs, rhs)
    vim.keymap.set("ca", lhs, function()
        if vim.fn.getcmdtype() == ":" and vim.fn.getcmdline() == lhs and last_window() then
            return rhs
        end
        return lhs
    end, { expr = true })
end)

vim.keymap.set("n", "ZZ", function()
    return last_window() and "<Cmd>update | detach<CR>" or "ZZ"
end, { expr = true })
vim.keymap.set("n", "ZQ", function()
    return last_window() and "<Cmd>detach<CR>" or "ZQ"
end, { expr = true })
