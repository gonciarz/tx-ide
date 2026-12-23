//! `tx ui message <agent>`: shared bottom-drawer message prompt that delivers as `<from-user>`
//! without leaving or moving focus.

use tx_client::message::{MessageMode, compose};
use tx_core::{TxCore, VerbError, VerbIo};

const USAGE: &str = "usage: tx ui message <agent>";

pub(crate) fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let [target] = argv else {
        let _ = writeln!(io.stderr, "{USAGE}");
        return Ok(2);
    };
    if target.starts_with('-') {
        let _ = writeln!(io.stderr, "{USAGE}");
        return Ok(2);
    }
    match compose(core, target, MessageMode::Text) {
        Ok(Some(_)) => Ok(0),
        Ok(None) => Ok(1),
        Err(error) => Err(VerbError::Failed(error)),
    }
}
