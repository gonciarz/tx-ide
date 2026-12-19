-- tx-diffview-focus: put a diff artifact's view on the working tree, not diffview's file panel.
--
-- Diffview opens with the file panel focused, and the panel maps `i` (stock: toggle the
-- listing style), so `i` in a fresh diff view never reaches insert mode. Spawned on VimEnter
-- by `tx artifact open` on a diff. An operator's own
-- `:DiffviewOpen` keeps diffview's focus.
--
-- The panel takes focus when the layout is created, and the files load later, asynchronously,
-- ending in the view's `files_updated` event. Focus moves once they have: to the layout's main
-- window, the working-tree side.
return function(base, patch)
  if vim.fn.exists(":DiffviewOpen") ~= 2 then
    vim.cmd.edit(vim.fn.fnameescape(patch))
    return
  end
  vim.cmd.DiffviewOpen(base)
  local view = require("diffview.lib").get_current_view()
  local function focus_main_window()
    view.cur_layout:get_main_win():focus()
  end
  if view.initialized then
    focus_main_window()
  else
    view.emitter:once("files_updated", vim.schedule_wrap(focus_main_window))
  end
end
