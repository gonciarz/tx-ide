//! The process CLI runs without the IDE. Agents keep their own lifecycle in core.
use std::path::PathBuf;
use std::process::ExitCode;

use crate::host::sessions::{self, Server, SessionKind, SessionRequest};
use crate::host::setup::Failure;
use crate::{AgentId, LlmEngineState, TxCore, VerbError};

const HELP: &str = "tx process — running agents and programs

  ls                  List processes on this server
  open NAME --kind KIND [--parent AGENT] [--cwd DIR] [--tag TAG]… [--bound VALUE] [-- COMMAND…]
                      Start a program in a detached session
                      Kinds include shell, editor, diff, tour, timeline, graph, tutor, mockup, board and remote
  close NAME          Close a program

Examples
  tx process open build --kind shell -- cargo build
  tx process open notes --kind editor -- nvim notes.md

Use tx create and tx stop for LLM agents. Use tx ui view for terminal layouts.";

fn failed(error: impl std::fmt::Display) -> Failure {
    Failure::Verb(VerbError::Failed(error.to_string()))
}

pub fn run(core: &TxCore, arguments: &[String]) -> Result<ExitCode, Failure> {
    let server = Server::from_core(core);
    match arguments {
        [] => println!("{HELP}"),
        [help] if matches!(help.as_str(), "help" | "--help" | "-h") => println!("{HELP}"),
        [action] if action == "ls" => list(core, &server)?,
        [action, name] if action == "close" => {
            sessions::close_process(&server, name).map_err(failed)?;
        }
        [action, rest @ ..] if action == "open" => {
            let Some(request) = parse_open(rest).filter(|request| !request.kind.is_attachable())
            else {
                eprintln!("{HELP}");
                return Ok(ExitCode::from(2));
            };
            open(core, &server, request)?;
        }
        _ => {
            eprintln!("{HELP}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Six tab-separated columns retain the parent, working directory, tags and binding
/// used by scripts. A running agent has kind llm and no artifact binding.
fn list(core: &TxCore, server: &Server) -> Result<(), Failure> {
    let (agents, _) = core.refresh_all_records()?;
    let names: std::collections::HashMap<_, _> = agents
        .iter()
        .map(|agent| (&agent.id, agent.name.as_str()))
        .collect();
    let parent_name = |parent: Option<&AgentId>| {
        parent
            .and_then(|id| names.get(id).copied())
            .unwrap_or_default()
    };
    for agent in agents
        .iter()
        .filter(|agent| agent.state != LlmEngineState::Ended)
    {
        println!(
            "{}\tllm\t{}\t{}\t{}\t",
            agent.name,
            parent_name(agent.parent_id.as_ref()),
            agent.working_directory.display(),
            agent.tags.join(",")
        );
    }
    for closed in sessions::close_orphans(server, core).map_err(failed)? {
        eprintln!("closed orphaned process '{closed}'");
    }
    for process in sessions::list(server)
        .map_err(failed)?
        .into_iter()
        .filter(|session| !session.kind.is_attachable())
    {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            process.name,
            process.kind,
            parent_name(process.parent_id.as_ref()),
            process.working_directory.display(),
            process.tags.join(","),
            process.bound.unwrap_or_default()
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct OpenArguments {
    name: String,
    kind: SessionKind,
    parent: Option<String>,
    working_directory: Option<PathBuf>,
    tags: Vec<String>,
    bound: Option<String>,
    command: Vec<String>,
}

/// `None` on a malformed command line (the caller prints the usage).
fn parse_open(argv: &[String]) -> Option<OpenArguments> {
    let (name, mut rest) = argv.split_first()?;
    if name.starts_with("--") {
        return None;
    }
    let mut kind = None;
    let mut parent = None;
    let mut working_directory = None;
    let mut tags = Vec::new();
    let mut bound = None;
    let mut command = Vec::new();
    while let Some((flag, after)) = rest.split_first() {
        if flag == "--" {
            command = after.to_vec();
            break;
        }
        let (value, after) = after.split_first()?;
        match flag.as_str() {
            "--kind" => kind = Some(value.parse().ok()?),
            "--parent" => parent = Some(value.clone()),
            "--cwd" => working_directory = Some(PathBuf::from(value)),
            "--tag" => tags.push(value.clone()),
            "--bound" => bound = Some(value.clone()),
            _ => return None,
        }
        rest = after;
    }
    Some(OpenArguments {
        name: name.clone(),
        kind: kind?,
        parent,
        working_directory,
        tags,
        bound,
        command,
    })
}

fn open(core: &TxCore, server: &Server, arguments: OpenArguments) -> Result<(), Failure> {
    crate::validate_name(&arguments.name)?;
    let parent: Option<AgentId> = match &arguments.parent {
        Some(token) => Some(core.resolve(token)?),
        None => None,
    };
    let working_directory = match arguments.working_directory {
        Some(directory) => std::path::absolute(&directory)
            .map_err(|error| failed(format!("{}: {error}", directory.display())))?,
        None => std::env::current_dir().map_err(failed)?,
    };
    let (program, program_arguments) = match arguments.command.split_first() {
        Some((program, program_arguments)) => (program.clone(), program_arguments.to_vec()),
        None => (sessions::default_shell(), Vec::new()),
    };
    let process = sessions::open(
        server,
        &SessionRequest {
            name: &arguments.name,
            kind: arguments.kind,
            program: &program,
            arguments: &program_arguments,
            working_directory: &working_directory,
            tags: &arguments.tags,
            parent_id: parent.as_ref(),
            bound: arguments.bound.as_deref(),
        },
    )
    .map_err(failed)?;
    println!("{}", process.name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn open_parses_every_flag_and_the_command_after_the_dashes() {
        let parsed = parse_open(&words(&[
            "qa-shell",
            "--kind",
            "shell",
            "--parent",
            "qa-agent",
            "--cwd",
            "/tmp/repo",
            "--tag",
            "qa",
            "--tag",
            "x",
            "--bound",
            "a50727bb",
            "--",
            "zsh",
            "-l",
            "--kind",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            OpenArguments {
                name: "qa-shell".to_owned(),
                kind: SessionKind::Shell,
                parent: Some("qa-agent".to_owned()),
                working_directory: Some(PathBuf::from("/tmp/repo")),
                tags: words(&["qa", "x"]),
                bound: Some("a50727bb".to_owned()),
                command: words(&["zsh", "-l", "--kind"]),
            }
        );
        let minimal = parse_open(&words(&["s", "--kind", "editor"])).unwrap();
        assert_eq!(minimal.kind, SessionKind::Editor);
        assert!(minimal.command.is_empty());
    }

    #[test]
    fn open_rejects_a_missing_kind_an_unknown_kind_or_flag_and_a_flagless_name() {
        for bad in [
            &["s"][..],
            &["s", "--kind"],
            &["s", "--kind", "agent"],
            &["s", "--kind", "shell", "--size", "3"],
            &["--kind", "shell"],
            &[],
        ] {
            assert!(parse_open(&words(bad)).is_none(), "{bad:?}");
        }
    }
}
