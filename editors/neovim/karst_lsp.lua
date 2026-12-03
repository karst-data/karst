-- Neovim LSP setup for Karst (`karst lsp`).
-- Works out of the box on Neovim 0.11+ via `vim.lsp.config`.
-- Add to your `init.lua`: `dofile("/path/to/karst/editors/neovim/karst_lsp.lua")`
-- (or copy into `~/.config/nvim/after/plugin/karst_lsp.lua`).

vim.filetype.add({
  extension = {
    ksql = "sql",
  },
})

if vim.lsp and vim.lsp.config and vim.lsp.enable then
  vim.lsp.config.karst = {
    cmd = { vim.env.KARST_BIN or "karst", "lsp" },
    filetypes = { "sql", "karst-sql" },
    root_markers = { "karst.toml", ".git" },
  }
  vim.lsp.enable("karst")
else
  -- Fallback for Neovim 0.9 / 0.10
  vim.api.nvim_create_autocmd("FileType", {
    pattern = { "sql", "karst-sql" },
    callback = function(ev)
      local root = vim.fs.root(ev.buf, { "karst.toml", ".git" })
      if not root then
        return
      end
      vim.lsp.start({
        name = "karst",
        cmd = { vim.env.KARST_BIN or "karst", "lsp" },
        root_dir = root,
      })
    end,
  })
end
