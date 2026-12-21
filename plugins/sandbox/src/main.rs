//! `tx-sandbox`: manages isolated `tx-ide` sandbox instances without opening the live `TxCore`.

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Result<Vec<String>, OsString> = std::env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect();
    let arguments = match arguments {
        Ok(arguments) => arguments,
        Err(bad) => {
            eprintln!("tx-sandbox: argument is not UTF-8: {bad:?}");
            return ExitCode::from(2);
        }
    };
    if arguments.first().map(String::as_str) == Some("--tx-probe") {
        return ExitCode::SUCCESS;
    }
    let slice = match arguments.first().map(String::as_str) {
        Some("sandbox") => &arguments[1..],
        _ => &arguments[..],
    };
    ExitCode::from(tx_sandbox::run(slice))
}
