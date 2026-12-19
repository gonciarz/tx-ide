//! Shared Neovim startup for IDE views and the harness preview.

use std::path::Path;

/// Run after the operator's init, since lazy.nvim resets runtimepath. A plugin such as
/// tour can contribute Lua files even when the base runtime is switched off.
pub fn startup(runtime: &Path, user_file: &Path) -> String {
    let runtime = serde_json::to_string(&runtime.to_string_lossy()).unwrap();
    let user = serde_json::to_string(&user_file.to_string_lossy()).unwrap();
    format!(
        "lua local root = {runtime}; local entry = root .. '/plugin/tx.lua'; \
         if vim.fn.filereadable(entry) == 1 then vim.opt.runtimepath:prepend(root); dofile(entry) end; \
         local user = {user}; if vim.fn.filereadable(user) == 1 then dofile(user) end"
    )
}
