//! A view is an attachable layout. The core `tx process` command owns programs.
use tx_client::tmux::Ui;
use tx_client::views;
use tx_core::{TxCore, VerbError, VerbIo};

use crate::install::{attach, ensure_home, install_floor};

const HELP: &str = "tx ui view — terminal layouts (prefix+s)

  attach [NAME]    Enter a view, creating it if needed
  ls               List views on this server
  open NAME        Create a view without switching to it
  close NAME       Close a view

Use tx process for shells, editors and agents.";

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

pub fn run(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
    default_view: &str,
) -> Result<i32, VerbError> {
    let ui = Ui::from_core(core);
    match argv {
        [] => writeln!(io.stdout, "{HELP}").map_err(failed)?,
        [help] if matches!(help.as_str(), "help" | "--help" | "-h") => {
            writeln!(io.stdout, "{HELP}").map_err(failed)?
        }
        [action] if action == "attach" => return attach(core, io, default_view),
        [action, name] if action == "attach" && !name.starts_with('-') => {
            return attach(core, io, name);
        }
        [action, rest @ ..] if action == "ls" && (rest.is_empty() || rest == ["--attachable"]) => {
            for view in views::list(&ui)
                .map_err(failed)?
                .into_iter()
                .filter(|view| view.kind.is_attachable())
            {
                if rest.is_empty() {
                    writeln!(io.stdout, "{}", view.name).map_err(failed)?;
                } else {
                    // Older scripts use the six-column table from ls --attachable.
                    let parent = match view.parent_id {
                        Some(id) => core.get_agent(&id)?.name,
                        None => String::new(),
                    };
                    writeln!(
                        io.stdout,
                        "{}\t{}\t{parent}\t{}\t{}\t{}",
                        view.name,
                        view.kind,
                        view.working_directory.display(),
                        view.tags.join(","),
                        view.bound.unwrap_or_default()
                    )
                    .map_err(failed)?;
                }
            }
        }
        [action, name] if action == "open" && !name.starts_with('-') => {
            if ui.has_session(name) {
                return Err(failed(views::ViewError::NameTaken(name.clone())));
            }
            ensure_home(&ui, name)?;
            install_floor(core, &ui, io, name);
            writeln!(io.stdout, "{name}").map_err(failed)?;
        }
        [action, name] if action == "close" => views::close_view(&ui, name).map_err(failed)?,
        _ => {
            let _ = writeln!(io.stderr, "{HELP}");
            return Ok(2);
        }
    }
    Ok(0)
}
