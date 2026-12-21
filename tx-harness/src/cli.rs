//! Hand-rolled CLI for standalone `tx-harness`, plus reusable formatting helpers for consumers.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::sync::{ImportFilter, ImportSpec, SyncOptions, SyncReport};
use crate::{
    DefinitionChoice, Harness, HarnessError, McpServer, ProjectTrust, read_agent, read_skill,
};

pub const HARNESS_PATH_ENV: &str = "TX_HARNESS_PATH";

pub const USAGE: &str = "\
usage: tx-harness [--root DIR]... [--project DIR] [--trust] <command> ...

commands:
  ls [agents|roles|skills|mcp] [--origin] [--root DIR]... [--project DIR]
      list definitions (name<TAB>description), all kinds or one; --origin adds the winning path
  show <name> [--resolved] [--role R]... [--skill S]... [--tool T]...
              [--no-tool T]... [--mcp M]... [--json] [--root DIR]... [--project DIR]
      inspect an agent, role, skill or MCP server; with --resolved (or any override flag),
      resolve the agent with its roles, skills, tools, MCP servers and full prompt
  path <name> [--root DIR]... [--project DIR]
      print the winning file path for an agent, role, skill or MCP server
  new agent <name> [--from BASE] [--into DIR] [--force] [--root DIR]... [--project DIR]
      scaffold a starter agents/<name>.md (or clone an existing visible agent)
  ui [--writable DIR] [--tools-cmd CMD] [--nvim] [--nvim-server SOCK] [--nvim-arg ARG]...
     [--root DIR]... [--project DIR]
      open the interactive single-agent workspace (agents sidebar + capabilities panel);
      with --nvim (inside tmux) or --nvim-server, syncs a live side-by-side Neovim preview pane
  check [NAME]... [--root DIR]... [--project DIR]
      validate agents, roles, skills and mcp.json; path:line per problem, exit 1 on errors
  import <source>... [--into DIR] [--only KIND:NAME[,KIND:NAME]...] [--once] [--force] [--dry-run]
      add upstream harness root(s) to harness.yaml (unless --once) and sync into DIR (default: .)
  sync [--root DIR] [--dry-run] [--force]
      sync a harness directory from its harness.yaml using .tx-harness-lock.json provenance
  help
      print this usage

Root selection: repeatable --root DIR (lowest to highest priority), else $TX_HARNESS_PATH
(colon-separated), else `.`. --project DIR discovers <repo>/.harness (`stdio` MCP servers are
blocked unless --trust is given).
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKind {
    Agents,
    Roles,
    Skills,
    Mcp,
}

impl ListKind {
    pub const ALL: [ListKind; 4] = [
        ListKind::Agents,
        ListKind::Roles,
        ListKind::Skills,
        ListKind::Mcp,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ListKind::Agents => "agents",
            ListKind::Roles => "roles",
            ListKind::Skills => "skills",
            ListKind::Mcp => "mcp",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// Arguments for `show` (used by both standalone `tx-harness show` and `tx harness show`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShowRequest {
    pub name: String,
    pub resolved: bool,
    pub roles: Vec<String>,
    pub skills: Vec<String>,
    pub tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub json: bool,
}

impl ShowRequest {
    pub fn wants_resolved(&self) -> bool {
        self.resolved
            || !self.roles.is_empty()
            || !self.skills.is_empty()
            || !self.tools.is_empty()
            || !self.disallowed_tools.is_empty()
            || !self.mcp_servers.is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Ls {
        kind: Option<ListKind>,
        origin: bool,
    },
    Show(ShowRequest),
    Path {
        name: String,
    },
    NewAgent {
        name: String,
        from: Option<String>,
        into: Option<PathBuf>,
        force: bool,
    },
    Ui {
        writable: Option<PathBuf>,
        tools_command: Option<String>,
        nvim_pane: bool,
        nvim_server: Option<PathBuf>,
        nvim_args: Vec<String>,
    },
    Check {
        names: Vec<String>,
    },
    Import {
        sources: Vec<PathBuf>,
        into: Option<PathBuf>,
        only: Option<ImportFilter>,
        once: bool,
        options: SyncOptions,
    },
    Sync {
        options: SyncOptions,
    },
}

#[derive(Debug, Default)]
struct GlobalOptions {
    roots: Vec<PathBuf>,
    project: Option<PathBuf>,
    trust: bool,
}

/// Entry point for the `tx-harness` binary.
pub fn main_exit() -> ExitCode {
    let args: Result<Vec<String>, String> = std::env::args_os()
        .skip(1)
        .map(|argument| {
            argument
                .into_string()
                .map_err(|bad| format!("argument is not UTF-8: {bad:?}"))
        })
        .collect();
    let args = match args {
        Ok(args) => args,
        Err(error) => {
            eprintln!("tx-harness: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_with_env(
        &args,
        &|key| std::env::var_os(key),
        &mut stdout,
        &mut stderr,
    )
}

pub fn run_with_env(
    args: &[String],
    environment: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let (global, command) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = writeln!(stderr, "tx-harness: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match execute(global, command, environment, stdout, stderr) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(stderr, "tx-harness: {error}");
            ExitCode::from(1)
        }
    }
}

fn parse_args(args: &[String]) -> Result<(GlobalOptions, Command), String> {
    let mut global = GlobalOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--root needs a directory".to_owned())?;
                global.roots.push(PathBuf::from(value));
                index += 2;
            }
            "--project" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--project needs a directory".to_owned())?;
                global.project = Some(PathBuf::from(value));
                index += 2;
            }
            "--trust" => {
                global.trust = true;
                index += 1;
            }
            "-h" | "--help" | "help" => return Ok((global, Command::Help)),
            _ => break,
        }
    }
    let Some(subcommand) = args.get(index).map(String::as_str) else {
        return Err("missing command".to_owned());
    };
    let rest = &args[index + 1..];
    let command = match subcommand {
        "ls" => parse_ls(rest, &mut global)?,
        "show" => parse_show(rest, &mut global)?,
        "path" => parse_path(rest, &mut global)?,
        "new" => parse_new(rest, &mut global)?,
        "ui" => parse_ui(rest, &mut global)?,
        "check" => parse_check(rest, &mut global)?,
        "import" => parse_import(rest, &mut global)?,
        "sync" => parse_sync(rest, &mut global)?,
        other => return Err(format!("unknown command {other:?}")),
    };
    Ok((global, command))
}

fn consume_global(
    args: &[String],
    index: &mut usize,
    global: &mut GlobalOptions,
) -> Result<bool, String> {
    match args[*index].as_str() {
        "--root" => {
            let value = args
                .get(*index + 1)
                .ok_or_else(|| "--root needs a directory".to_owned())?;
            global.roots.push(PathBuf::from(value));
            *index += 2;
            Ok(true)
        }
        "--project" => {
            let value = args
                .get(*index + 1)
                .ok_or_else(|| "--project needs a directory".to_owned())?;
            global.project = Some(PathBuf::from(value));
            *index += 2;
            Ok(true)
        }
        "--trust" => {
            global.trust = true;
            *index += 1;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn parse_ls(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut kind = None;
    let mut origin = false;
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        let word = &args[index];
        if word == "--origin" {
            origin = true;
            index += 1;
            continue;
        }
        if word.starts_with('-') {
            return Err(format!("ls: unexpected flag {word:?}"));
        }
        if kind.is_some() {
            return Err(format!("ls: unexpected argument {word:?}"));
        }
        kind = Some(
            ListKind::parse(word)
                .ok_or_else(|| format!("ls lists agents, roles, skills or mcp, got {word:?}"))?,
        );
        index += 1;
    }
    Ok(Command::Ls { kind, origin })
}

fn parse_path(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut name = None;
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        let word = &args[index];
        if word.starts_with('-') {
            return Err(format!("path: unexpected flag {word:?}"));
        }
        if name.is_some() {
            return Err(format!("path: unexpected argument {word:?}"));
        }
        name = Some(word.clone());
        index += 1;
    }
    Ok(Command::Path {
        name: name.ok_or_else(|| "path needs a definition name".to_owned())?,
    })
}

fn parse_new(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut index = 0;
    while index < args.len() && consume_global(args, &mut index, global)? {}
    match args.get(index).map(String::as_str) {
        Some("agent") => index += 1,
        Some(other) => return Err(format!("new supports `agent`, got {other:?}")),
        None => return Err("new needs `agent <name>`".to_owned()),
    }
    let mut name = None;
    let mut from = None;
    let mut into = None;
    let mut force = false;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        match args[index].as_str() {
            "--from" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--from needs an agent name".to_owned())?;
                from = Some(value.clone());
                index += 2;
            }
            "--into" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--into needs a directory".to_owned())?;
                into = Some(PathBuf::from(value));
                index += 2;
            }
            "--force" => {
                force = true;
                index += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("new agent: unexpected flag {other:?}"));
            }
            other => {
                if name.is_some() {
                    return Err(format!("new agent: unexpected argument {other:?}"));
                }
                name = Some(other.to_owned());
                index += 1;
            }
        }
    }
    Ok(Command::NewAgent {
        name: name.ok_or_else(|| "new agent needs a <name>".to_owned())?,
        from,
        into,
        force,
    })
}

fn parse_ui(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut writable = None;
    let mut tools_command = None;
    let mut nvim_pane = false;
    let mut nvim_server = None;
    let mut nvim_args = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        match args[index].as_str() {
            "--writable" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--writable needs a directory".to_owned())?;
                writable = Some(PathBuf::from(value));
                index += 2;
            }
            "--tools-cmd" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--tools-cmd needs a command".to_owned())?;
                tools_command = Some(value.clone());
                index += 2;
            }
            "--nvim" => {
                nvim_pane = true;
                index += 1;
            }
            "--nvim-server" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--nvim-server needs a socket path".to_owned())?;
                nvim_server = Some(PathBuf::from(value));
                index += 2;
            }
            "--nvim-arg" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--nvim-arg needs a value".to_owned())?;
                nvim_args.push(value.clone());
                index += 2;
            }
            other => return Err(format!("ui: unexpected argument {other:?}")),
        }
    }
    Ok(Command::Ui {
        writable,
        tools_command,
        nvim_pane,
        nvim_server,
        nvim_args,
    })
}

fn parse_show(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut request = ShowRequest::default();
    let mut name: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        let word = args[index].as_str();
        let next_value = |flag: &str, position: usize| -> Result<String, String> {
            args.get(position + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match word {
            "--resolved" => {
                request.resolved = true;
                index += 1;
            }
            "--json" => {
                request.json = true;
                index += 1;
            }
            "--role" => {
                request.roles.push(next_value(word, index)?);
                index += 2;
            }
            "--skill" => {
                request.skills.push(next_value(word, index)?);
                index += 2;
            }
            "--tool" => {
                request.tools.push(next_value(word, index)?);
                index += 2;
            }
            "--no-tool" => {
                request.disallowed_tools.push(next_value(word, index)?);
                index += 2;
            }
            "--mcp" => {
                request.mcp_servers.push(next_value(word, index)?);
                index += 2;
            }
            other if other.starts_with('-') => {
                return Err(format!("show: unexpected flag {other:?}"));
            }
            other => {
                if name.is_some() {
                    return Err(format!("show: unexpected argument {other:?}"));
                }
                name = Some(other.to_owned());
                index += 1;
            }
        }
    }
    request.name = name.ok_or_else(|| "show needs a definition name".to_owned())?;
    Ok(Command::Show(request))
}

fn parse_check(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut names = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        let word = &args[index];
        if word.starts_with('-') {
            return Err(format!("check: unexpected flag {word:?}"));
        }
        names.push(word.clone());
        index += 1;
    }
    Ok(Command::Check { names })
}

fn parse_only(spec: &str, filter: &mut ImportFilter) -> Result<(), String> {
    for part in spec
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let Some((kind, name)) = part.split_once(':') else {
            return Err(format!(
                "--only expects KIND:NAME (agents, roles, skills, mcp), got {part:?}"
            ));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(format!("--only: missing name after {kind:?}"));
        }
        match kind.trim() {
            "agent" | "agents" => filter.agents.push(name.to_owned()),
            "role" | "roles" => filter.roles.push(name.to_owned()),
            "skill" | "skills" => filter.skills.push(name.to_owned()),
            "mcp" => filter.mcp.push(name.to_owned()),
            other => {
                return Err(format!(
                    "--only: unknown kind {other:?} (expected agents, roles, skills or mcp)"
                ));
            }
        }
    }
    Ok(())
}

fn parse_import(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut sources = Vec::new();
    let mut into = None;
    let mut filter = ImportFilter::default();
    let mut once = false;
    let mut options = SyncOptions::default();
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        match args[index].as_str() {
            "--into" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--into needs a directory".to_owned())?;
                into = Some(PathBuf::from(value));
                index += 2;
            }
            "--only" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--only needs a value".to_owned())?;
                parse_only(value, &mut filter)?;
                index += 2;
            }
            "--once" => {
                once = true;
                index += 1;
            }
            "--force" => {
                options.force = true;
                index += 1;
            }
            "--dry-run" => {
                options.dry_run = true;
                index += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("import: unexpected flag {other:?}"));
            }
            other => {
                sources.push(PathBuf::from(other));
                index += 1;
            }
        }
    }
    if sources.is_empty() {
        return Err("import needs at least one <source> directory".to_owned());
    }
    let only = (!filter.is_empty()).then_some(filter);
    Ok(Command::Import {
        sources,
        into,
        only,
        once,
        options,
    })
}

fn parse_sync(args: &[String], global: &mut GlobalOptions) -> Result<Command, String> {
    let mut options = SyncOptions::default();
    let mut index = 0;
    while index < args.len() {
        if consume_global(args, &mut index, global)? {
            continue;
        }
        match args[index].as_str() {
            "--dry-run" => {
                options.dry_run = true;
                index += 1;
            }
            "--force" => {
                options.force = true;
                index += 1;
            }
            other => return Err(format!("sync: unexpected argument {other:?}")),
        }
    }
    Ok(Command::Sync { options })
}

fn resolve_roots(
    global: &GlobalOptions,
    environment: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    if !global.roots.is_empty() {
        return global.roots.clone();
    }
    if let Some(variable) = environment(HARNESS_PATH_ENV) {
        let listed: Vec<PathBuf> = std::env::split_paths(&variable)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !listed.is_empty() {
            return listed;
        }
    }
    vec![PathBuf::from(".")]
}

fn build_harness(
    global: &GlobalOptions,
    environment: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Harness {
    let mut harness = Harness::new(resolve_roots(global, environment));
    if let Some(project) = &global.project {
        let trust = if global.trust {
            ProjectTrust::Trusted
        } else {
            ProjectTrust::Untrusted
        };
        harness = harness.with_project_dir(project, trust);
    }
    harness
}

fn execute(
    global: GlobalOptions,
    command: Command,
    environment: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<ExitCode, HarnessError> {
    match command {
        Command::Help => {
            let _ = write!(stdout, "{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Ls { kind, origin } => {
            let harness = build_harness(&global, environment);
            if origin {
                write_list_with_origin(&harness, kind, "(invalid: see `tx-harness check`)", stdout)?;
            } else {
                write_list(&harness, kind, "(invalid: see `tx-harness check`)", stdout)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Show(request) => {
            let harness = build_harness(&global, environment);
            write_show(&harness, &request, stdout)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Path { name } => {
            let harness = build_harness(&global, environment);
            let path = harness.path_of(&name)?;
            let _ = writeln!(stdout, "{}", path.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::NewAgent {
            name,
            from,
            into,
            force,
        } => {
            let harness = build_harness(&global, environment);
            let target = into.unwrap_or_else(|| {
                let roots = resolve_roots(&global, environment);
                roots.last().cloned().unwrap_or_else(|| PathBuf::from("."))
            });
            let written =
                crate::edit::create_agent(&harness, &target, &name, from.as_deref(), force)?;
            let _ = writeln!(stdout, "{}", written.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Ui {
            writable,
            tools_command,
            nvim_pane,
            nvim_server,
            nvim_args,
        } => {
            let harness = build_harness(&global, environment);
            let writable_root = writable.unwrap_or_else(|| {
                harness
                    .harness_roots()
                    .iter()
                    .rev()
                    .find(|root| root.trusted)
                    .map(|root| root.path.clone())
                    .unwrap_or_else(|| PathBuf::from("."))
            });
            #[cfg(feature = "ui")]
            {
                crate::ui::run(crate::ui::UiOptions {
                    harness,
                    writable_root,
                    tools_command,
                    nvim_server,
                    nvim_pane,
                    nvim_args,
                })?;
                Ok(ExitCode::SUCCESS)
            }
            #[cfg(not(feature = "ui"))]
            {
                let _ = (
                    harness,
                    writable_root,
                    tools_command,
                    nvim_pane,
                    nvim_server,
                    nvim_args,
                );
                Err(HarnessError::new(
                    Path::new(""),
                    None,
                    "tx-harness was compiled without the `ui` feature",
                ))
            }
        }
        Command::Check { names } => {
            let harness = build_harness(&global, environment);
            let report = harness.check(&names)?;
            for problem in &report.problems {
                let _ = writeln!(stdout, "{problem}");
            }
            if report.problems.is_empty() {
                let _ = writeln!(
                    stdout,
                    "ok: {} agents, {} roles, {} skills, {} MCP servers",
                    report.agents, report.roles, report.skills, report.servers
                );
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(1))
            }
        }
        Command::Import {
            sources,
            into,
            only,
            once,
            options,
        } => {
            let target = into.unwrap_or_else(|| {
                let roots = resolve_roots(&global, environment);
                roots.last().cloned().unwrap_or_else(|| PathBuf::from("."))
            });
            let specs: Vec<ImportSpec> = sources
                .into_iter()
                .map(|from| ImportSpec {
                    from,
                    only: only.clone(),
                })
                .collect();
            let report = crate::sync::import(&target, &specs, once, options)?;
            Ok(write_sync_report(&report, options.dry_run, stdout, stderr))
        }
        Command::Sync { options } => {
            let roots = resolve_roots(&global, environment);
            if roots.len() > 1 {
                return Err(HarnessError::new(
                    Path::new(""),
                    None,
                    "sync operates on a single --root directory",
                ));
            }
            let target = roots
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from("."));
            let report = crate::sync::sync(&target, options)?;
            Ok(write_sync_report(&report, options.dry_run, stdout, stderr))
        }
    }
}

fn write_sync_report(
    report: &SyncReport,
    dry_run: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    if !report.is_clean() {
        for conflict in &report.conflicts {
            let _ = writeln!(stderr, "conflict: {}: {}", conflict.target, conflict.reason);
        }
        return ExitCode::from(1);
    }
    let prefix = if dry_run { "would " } else { "" };
    for item in &report.added {
        let _ = writeln!(stdout, "{prefix}add {item}");
    }
    for item in &report.updated {
        let _ = writeln!(stdout, "{prefix}update {item}");
    }
    for item in &report.removed {
        let _ = writeln!(stdout, "{prefix}remove {item}");
    }
    if report.added.is_empty() && report.updated.is_empty() && report.removed.is_empty() {
        let _ = writeln!(stdout, "up to date ({} unchanged)", report.unchanged.len());
    }
    ExitCode::SUCCESS
}

/// Lists definitions from `harness` in `name<TAB>description<TAB>origin` format.
pub fn write_list_with_origin(
    harness: &Harness,
    kind: Option<ListKind>,
    invalid_label: &str,
    out: &mut dyn Write,
) -> Result<(), HarnessError> {
    let kinds = match kind {
        Some(kind) => vec![kind],
        None => ListKind::ALL.to_vec(),
    };
    for (index, kind) in kinds.iter().enumerate() {
        let rows = list_rows_with_origin(harness, *kind, invalid_label)?;
        if kinds.len() > 1 {
            if index > 0 {
                let _ = writeln!(out);
            }
            let _ = writeln!(out, "{}:", kind.as_str());
        }
        for (name, description, origin) in rows {
            let _ = writeln!(out, "{name}\t{description}\t{origin}");
        }
    }
    Ok(())
}

/// Returns `(name, description, origin)` rows for one kind, where `origin` is the winning path
/// followed by ` (overrides)` when an earlier root also defines it.
pub fn list_rows_with_origin(
    harness: &Harness,
    kind: ListKind,
    invalid_label: &str,
) -> Result<Vec<(String, String, String)>, HarnessError> {
    let rows = list_rows(harness, kind, invalid_label)?;
    let origins = match kind {
        ListKind::Agents => harness.agent_origins()?,
        ListKind::Roles => harness.role_origins()?,
        ListKind::Skills => harness.skill_origins()?,
        ListKind::Mcp => harness.mcp_origins()?,
    };
    Ok(rows
        .into_iter()
        .map(|(name, description)| {
            let origin = match origins.get(&name) {
                Some(paths) if !paths.is_empty() => {
                    let winning = paths.last().unwrap().display();
                    if paths.len() > 1 {
                        format!("{winning} (overrides)")
                    } else {
                        winning.to_string()
                    }
                }
                _ => String::new(),
            };
            (name, description, origin)
        })
        .collect())
}

/// Lists definitions from `harness` in `name<TAB>description` format.
pub fn write_list(
    harness: &Harness,
    kind: Option<ListKind>,
    invalid_label: &str,
    out: &mut dyn Write,
) -> Result<(), HarnessError> {
    let kinds = match kind {
        Some(kind) => vec![kind],
        None => ListKind::ALL.to_vec(),
    };
    for (index, kind) in kinds.iter().enumerate() {
        let rows = list_rows(harness, *kind, invalid_label)?;
        if kinds.len() > 1 {
            if index > 0 {
                let _ = writeln!(out);
            }
            let _ = writeln!(out, "{}:", kind.as_str());
        }
        for (name, description) in rows {
            let _ = writeln!(out, "{name}\t{description}");
        }
    }
    Ok(())
}

/// Returns `(name, description)` rows for one kind.
pub fn list_rows(
    harness: &Harness,
    kind: ListKind,
    invalid_label: &str,
) -> Result<Vec<(String, String)>, HarnessError> {
    let described = |result: Result<String, HarnessError>| match result {
        Ok(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
        Err(_) => invalid_label.to_owned(),
    };
    Ok(match kind {
        ListKind::Agents => harness
            .agent_files()?
            .into_iter()
            .map(|(name, path)| (name, described(read_agent(&path).map(|a| a.description))))
            .collect(),
        ListKind::Roles => harness
            .role_files()?
            .into_keys()
            .map(|name| {
                let summary = harness.role(&name).map(|role| role.summary_line());
                (name, described(summary))
            })
            .collect(),
        ListKind::Skills => harness
            .skill_directories()?
            .into_iter()
            .map(|(name, directory)| {
                (
                    name,
                    described(read_skill(&directory).map(|skill| skill.description)),
                )
            })
            .collect(),
        ListKind::Mcp => harness
            .mcp_servers()?
            .into_iter()
            .map(|(name, (server, _))| {
                let description = match server {
                    McpServer::Stdio { command, args, .. } => {
                        format!("stdio {}", [vec![command], args].concat().join(" "))
                    }
                    McpServer::Http { url, .. } => format!("http {url}"),
                };
                (name, description)
            })
            .collect(),
    })
}

/// Formats `show` output for one agent, role, skill, or MCP server (raw or resolved, text or JSON).
pub fn write_show(
    harness: &Harness,
    request: &ShowRequest,
    out: &mut dyn Write,
) -> Result<(), HarnessError> {
    if request.wants_resolved() {
        let choice = DefinitionChoice {
            agent: request.name.clone(),
            skills: request.skills.clone(),
            mcp_servers: request.mcp_servers.clone(),
            tools: request.tools.clone(),
            disallowed_tools: request.disallowed_tools.clone(),
        };
        let agent = harness.agent(&choice.agent)?;
        let roles = if request.roles.is_empty() {
            agent.roles.clone()
        } else {
            request.roles.clone()
        };
        let resolved = harness.resolve_agent(&choice, &request.roles)?;
        if request.json {
            let env_map: BTreeMap<&str, &str> = resolved
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            let value = serde_json::json!({
                "kind": "resolved",
                "agent": agent.name,
                "path": agent.path,
                "fragment_paths": agent.fragment_paths,
                "local_paths": agent.local_paths,
                "roles": roles,
                "tools": resolved.tools,
                "disallowed_tools": resolved.disallowed_tools,
                "skill_dirs": resolved.skill_dirs,
                "provided_skills": resolved.provided_skills,
                "mcp_servers": resolved.mcp_servers,
                "env": env_map,
                "text": resolved.text,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&value).expect("serializable JSON")
            );
            return Ok(());
        }
        let _ = writeln!(out, "agent: {}", agent.name);
        let _ = writeln!(out, "path: {}", agent.path.display());
        for fragment in &agent.fragment_paths {
            let _ = writeln!(out, "fragment: {}", fragment.display());
        }
        for local in &agent.local_paths {
            let _ = writeln!(out, "local: {}", local.display());
        }
        if !roles.is_empty() {
            let _ = writeln!(out, "roles: {}", roles.join(", "));
        }
        if let Some(tools) = &resolved.tools {
            let _ = writeln!(out, "tools: {}", tools.join(", "));
        }
        if !resolved.disallowed_tools.is_empty() {
            let _ = writeln!(
                out,
                "disallowedTools: {}",
                resolved.disallowed_tools.join(", ")
            );
        }
        if !resolved.skill_dirs.is_empty() {
            let _ = writeln!(out, "skills:");
            for dir in &resolved.skill_dirs {
                let _ = writeln!(out, "  {}", dir.display());
            }
        }
        if !resolved.provided_skills.is_empty() {
            let _ = writeln!(out, "providedSkills:");
            for (name, provider) in &resolved.provided_skills {
                let _ = writeln!(out, "  {name} ({})", provider.as_str());
            }
        }
        if !resolved.mcp_servers.is_empty() {
            let _ = writeln!(
                out,
                "mcpServers: {}",
                resolved
                    .mcp_servers
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !resolved.env.is_empty() {
            let _ = writeln!(out, "env:");
            for (key, value) in &resolved.env {
                let _ = writeln!(out, "  {key}={value}");
            }
        }
        if !resolved.text.is_empty() {
            let _ = writeln!(out, "\n{}", resolved.text);
        }
        return Ok(());
    }

    // Raw lookup: agent -> role -> skill -> mcp server
    if harness.agent_files()?.contains_key(&request.name) {
        let agent = harness.agent(&request.name)?;
        if request.json {
            let value = serde_json::json!({
                "kind": "agent",
                "name": agent.name,
                "description": agent.description,
                "path": agent.path,
                "fragment_paths": agent.fragment_paths,
                "local_paths": agent.local_paths,
                "roles": agent.roles,
                "tools": agent.tools,
                "disallowed_tools": agent.disallowed_tools,
                "skills": agent.skills,
                "mcp_servers": agent.mcp_servers,
                "env": agent.env,
                "prompt": agent.prompt,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&value).expect("serializable JSON")
            );
        } else {
            let _ = writeln!(out, "kind: agent");
            let _ = writeln!(out, "name: {}", agent.name);
            let _ = writeln!(out, "description: {}", agent.description);
            let _ = writeln!(out, "path: {}", agent.path.display());
            for fragment in &agent.fragment_paths {
                let _ = writeln!(out, "fragment: {}", fragment.display());
            }
            for local in &agent.local_paths {
                let _ = writeln!(out, "local: {}", local.display());
            }
            if !agent.roles.is_empty() {
                let _ = writeln!(out, "roles: {}", agent.roles.join(", "));
            }
            let _ = writeln!(out, "tools: {}", agent.tools.join(", "));
            if !agent.disallowed_tools.is_empty() {
                let _ = writeln!(
                    out,
                    "disallowedTools: {}",
                    agent.disallowed_tools.join(", ")
                );
            }
            if !agent.skills.is_empty() {
                let _ = writeln!(out, "skills: {}", agent.skills.join(", "));
            }
            if !agent.mcp_servers.is_empty() {
                let _ = writeln!(out, "mcpServers: {}", agent.mcp_servers.join(", "));
            }
            if !agent.env.is_empty() {
                let _ = writeln!(out, "env:");
                for (key, value) in &agent.env {
                    let _ = writeln!(out, "  {key}={value}");
                }
            }
            if !agent.prompt.is_empty() {
                let _ = writeln!(out, "\n{}", agent.prompt);
            }
        }
        return Ok(());
    }

    if harness.role_files()?.contains_key(&request.name) {
        let role = harness.role(&request.name)?;
        if request.json {
            let value = serde_json::json!({
                "kind": "role",
                "name": role.name,
                "path": role.path,
                "fragment_paths": role.fragment_paths,
                "local_paths": role.local_paths,
                "skills": role.skills,
                "body": role.body,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&value).expect("serializable JSON")
            );
        } else {
            let _ = writeln!(out, "kind: role");
            let _ = writeln!(out, "name: {}", role.name);
            let _ = writeln!(out, "path: {}", role.path.display());
            for fragment in &role.fragment_paths {
                let _ = writeln!(out, "fragment: {}", fragment.display());
            }
            for local in &role.local_paths {
                let _ = writeln!(out, "local: {}", local.display());
            }
            if !role.skills.is_empty() {
                let _ = writeln!(out, "skills: {}", role.skills.join(", "));
            }
            if !role.body.is_empty() {
                let _ = writeln!(out, "\n{}", role.body);
            }
        }
        return Ok(());
    }

    if harness.skill_directories()?.contains_key(&request.name) {
        let skill = harness.skill(&request.name)?;
        if request.json {
            let value = serde_json::json!({
                "kind": "skill",
                "name": skill.name,
                "description": skill.description,
                "directory": skill.directory,
                "provided_by": skill.provided_by,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&value).expect("serializable JSON")
            );
        } else {
            let _ = writeln!(out, "kind: skill");
            let _ = writeln!(out, "name: {}", skill.name);
            let _ = writeln!(out, "description: {}", skill.description);
            let _ = writeln!(out, "directory: {}", skill.directory.display());
            if let Some(provider) = skill.provided_by {
                let _ = writeln!(out, "providedBy: {}", provider.as_str());
            }
        }
        return Ok(());
    }

    if let Some((server, path)) = harness.mcp_servers()?.remove(&request.name) {
        if request.json {
            let value = serde_json::json!({
                "kind": "mcp",
                "name": request.name,
                "path": path,
                "server": server,
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&value).expect("serializable JSON")
            );
        } else {
            let _ = writeln!(out, "kind: mcp");
            let _ = writeln!(out, "name: {}", request.name);
            let _ = writeln!(out, "path: {}", path.display());
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&server).expect("serializable JSON")
            );
        }
        return Ok(());
    }

    Err(HarnessError::new(
        Path::new(""),
        None,
        format!(
            "no agent, role, skill or MCP server named {:?}",
            request.name
        ),
    ))
}
