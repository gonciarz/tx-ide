//! `tx-ui`: the `ui` plugin as its own program: its verbs, and its updater (`--tx-update`).

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--tx-sysres") {
        return match tx_ui::sysres::print_status() {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("tx-ui: sysres: {error}");
                std::process::ExitCode::from(1)
            }
        };
    }
    tx_core::sdk::main(vec![Box::new(tx_ui::UiPlugin)])
}
