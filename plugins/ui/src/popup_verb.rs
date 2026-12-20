//! Internal launcher for keys and scripts that run a tx verb in a popup.

use tx_client::theme::popup_title;
use tx_client::tmux::{Ui, shell_quote};
use tx_core::{TxCore, VerbError, VerbIo};

pub(crate) fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let [client, width, height, position, title, verb, arguments @ ..] = argv else {
        let _ = writeln!(
            io.stderr,
            "usage: tx ui _popup <client> <width> <height> <1|C|%pane> <title> <verb> [args...]"
        );
        return Ok(2);
    };
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments());
    words.push(verb.clone());
    words.extend_from_slice(arguments);
    let command = words
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ");
    let title = popup_title(title);
    let mut options: Vec<&str> = vec!["-E", "-T", &title];
    let ui = Ui::from_core(core);
    let pane_bottom;
    let y = match position.as_str() {
        "C" | "1" => position.as_str(),
        pane if pane.starts_with('%') => {
            options.extend([
                "-t",
                pane,
                "-x",
                "#{e|+:#{popup_pane_left},#{e|/:#{e|-:#{pane_width},#{popup_width}},2}}",
            ]);
            pane_bottom = ui
                .run(&["display-message", "-p", "-t", pane, "#{e|+:#{pane_top},1}"])
                .map_err(|error| VerbError::Failed(error.to_string()))?;
            pane_bottom.trim()
        }
        _ => {
            return Err(VerbError::Failed(format!(
                "unknown popup position: {position}"
            )));
        }
    };
    options.push(&command);
    ui.popup(client, width, height, y, &options)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    Ok(0)
}
