//! `tx ui artifacts <agent> [--client <client>] [--pane <pane>]`: opens the `artifacts`
//! plugin's shared artifact popup for `<agent>` without switching to it.

use std::io::Read;
use std::process::{Command, Stdio};

use tx_core::{TxCore, VerbError, VerbIo};

const ARTIFACT_MENU_VERB: &str = "_artifact-menu";
const USAGE: &str = "usage: tx ui artifacts <agent> [--client <client>] [--pane <pane>] [--overlay] [--after-popup]";

#[derive(Debug, PartialEq, Eq)]
struct Arguments {
    agent: String,
    client: Option<String>,
    pane: Option<String>,
    overlay: bool,
    after_popup: bool,
}

fn parse(argv: &[String]) -> Option<Arguments> {
    let mut agent = None;
    let mut client = None;
    let mut pane = None;
    let mut overlay = false;
    let mut after_popup = false;
    let mut rest = argv;
    while let Some((word, after)) = rest.split_first() {
        match word.as_str() {
            "--client" => {
                let (value, after) = after.split_first()?;
                client = Some(value.clone());
                rest = after;
            }
            "--pane" => {
                let (value, after) = after.split_first()?;
                pane = Some(value.clone());
                rest = after;
            }
            "--overlay" => {
                overlay = true;
                rest = after;
            }
            "--after-popup" => {
                after_popup = true;
                rest = after;
            }
            other if other.starts_with('-') => return None,
            other => {
                if agent.is_some() {
                    return None;
                }
                agent = Some(other.to_owned());
                rest = after;
            }
        }
    }
    Some(Arguments {
        agent: agent?,
        client,
        pane,
        overlay,
        after_popup,
    })
}

pub(crate) fn run(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let Some(arguments) = parse(argv) else {
        let _ = writeln!(io.stderr, "{USAGE}");
        return Ok(2);
    };
    let Some(verb) = core.verb(ARTIFACT_MENU_VERB) else {
        let _ = writeln!(io.stderr, "tx ui artifacts: artifacts plugin is not active");
        return Ok(1);
    };
    let mut forwarded = vec!["--agent".to_owned(), arguments.agent];
    if let Some(client) = arguments.client {
        forwarded.extend(["--client".to_owned(), client]);
    }
    if let Some(pane) = arguments.pane {
        forwarded.extend(["--pane".to_owned(), pane]);
    }
    if arguments.overlay {
        forwarded.push("--overlay".to_owned());
    }
    if arguments.after_popup {
        forwarded.push("--after-popup".to_owned());
    }
    if arguments.overlay {
        // `--overlay` draws directly on the caller's tty; `ExternalVerb::run` pipes stdio, so
        // invoke `tx _artifact-menu` inheriting stdin/stdout instead.
        let mut child = Command::new(tx_core::sdk::tx_bin())
            .args(core.config().cli_arguments())
            .arg(ARTIFACT_MENU_VERB)
            .args(&forwarded)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let mut stderr = Vec::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_end(&mut stderr);
        }
        let status = child
            .wait()
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let _ = io.stderr.write_all(&stderr);
        return Ok(status.code().unwrap_or(1));
    }
    verb.run(core, io, &forwarded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn parses_agent_and_optional_client_and_pane() {
        assert_eq!(
            parse(&words(&["worker"])),
            Some(Arguments {
                agent: "worker".to_owned(),
                client: None,
                pane: None,
                overlay: false,
                after_popup: false,
            })
        );
        assert_eq!(
            parse(&words(&[
                "worker",
                "--client",
                "/dev/ttys1",
                "--pane",
                "%3",
                "--overlay",
                "--after-popup",
            ])),
            Some(Arguments {
                agent: "worker".to_owned(),
                client: Some("/dev/ttys1".to_owned()),
                pane: Some("%3".to_owned()),
                overlay: true,
                after_popup: true,
            })
        );
    }

    #[test]
    fn rejects_missing_agent_extra_positionals_or_unknown_flags() {
        for bad in [
            &[][..],
            &["--client", "/dev/ttys1"],
            &["worker", "extra"],
            &["worker", "--client"],
            &["worker", "--pane"],
            &["worker", "--bogus", "x"],
            &["-h"],
        ] {
            assert_eq!(parse(&words(bad)), None, "{bad:?}");
        }
    }
}
