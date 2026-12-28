//! The tx client: the tmux and nvim library the IDE's plugins share: the socket-bound tmux
//! helper, the picker renderer and palette, the modal editor, the fzf prompt and the `views`
//! store. Views are the non-LLM tmux sessions on the core's private server (`views`). It
//! registers no plugin: the `ui` plugin, which composes the server's config and owns
//! `ui attach` and `ui view`, is the package `tx-ui` (`plugins/ui`).

mod background;
pub mod browser;
pub mod editor;
pub mod message;
pub mod palette;
pub mod prompt;
pub mod remote;
pub mod render;
pub mod settings;
pub mod settings_panel;
pub mod show;
pub mod stop;
pub mod theme;
pub mod tmux;
pub mod views;
mod voice;
