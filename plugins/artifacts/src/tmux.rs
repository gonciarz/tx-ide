//! The tmux calls prefix+a needs beyond `tx_client::tmux::Ui` (the pane a
//! nested client paints into), ported from main's `tmux.rs`. All go through `Ui::run` / `Ui::quiet`,
//! so every call carries the core's `-S` and `-f`. Parsers are pure.

use tx_client::tmux::Ui;

pub use tx_client::tmux::DIM_FG_HEX;

/// The pane whose tty a nested client runs on (a client's name is its tty): the pane that
/// client paints into. `None` for a terminal client.
pub fn pane_hosting_client(ui: &Ui, client: &str) -> Option<String> {
    let (_, panes) = ui.quiet(&["list-panes", "-a", "-F", "#{pane_tty}\t#{pane_id}"]);
    panes
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(tty, _)| *tty == client)
        .map(|(_, pane_id)| pane_id.to_owned())
}
