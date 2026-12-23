//! `tx-dev`: manages isolated `tx-ide` dev instances without opening the live `TxCore`.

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
            eprintln!("tx-dev: argument is not UTF-8: {bad:?}");
            return ExitCode::from(2);
        }
    };
    match arguments.first().map(String::as_str) {
        Some("--tx-probe") => return ExitCode::SUCCESS,
        Some(tx_dev::fake_engine::SERVER_FLAG) => {
            return ExitCode::from(tx_dev::fake_engine::run_server());
        }
        Some(tx_dev::fake_engine::SESSION_FLAG) => {
            return ExitCode::from(tx_dev::fake_engine::run_session(&arguments[1..]));
        }
        Some(tx_dev::fake_engine::CAPTURE_FLAG) => {
            return ExitCode::from(tx_dev::fake_engine::run_capture(&arguments[1..]));
        }
        _ => {}
    }
    let slice = match arguments.first().map(String::as_str) {
        Some("dev") => &arguments[1..],
        _ => &arguments[..],
    };
    ExitCode::from(tx_dev::run(slice))
}
