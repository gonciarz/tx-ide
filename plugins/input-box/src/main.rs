//! `tx-input-box`: the `input-box` plugin as its own program.

fn main() -> std::process::ExitCode {
    tx_core::sdk::main(vec![Box::new(tx_input_box::InputBoxPlugin)])
}
