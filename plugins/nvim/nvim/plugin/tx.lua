-- Both the linked config and tx views can load this entry point.
if vim.g.tx_runtime_loaded then
  return
end
vim.g.tx_runtime_loaded = true

if not package.loaded["config.diffview-return"] and vim.fn.exists(":DiffviewOpen") == 2 then
  require("tx-diffview-return").setup()
end

if not (vim.g.tx_ask_loaded or package.loaded["config.tx-ask"]) then
  vim.g.tx_ask_loaded = true
  require("tx-ask")
end
