//! `tx harness ls`, `tx harness show`, and `tx harness check`: thin wrappers over
//! [`tx_harness`] that layer engine-specific notes, warnings, and checks on top. None opens the
//! core's state; an engine that runs as its own program is asked over the protocol.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use crate::engine::{AgentSummary, DefinitionsRequest, Finding};
use crate::harness::{AgentDefinition, HarnessError};
use crate::plugin::external::{ProcessEngine, engine_proxies};
use crate::{CoreConfig, EngineKind, LlmEngine};

use crate::cli::args::HarnessKind;
use crate::host::args::Global;
use crate::host::setup::{Installation, exec_context};

const INVALID: &str = "(invalid: see `tx harness check`)";

/// The engines a core of this installation would have, without opening one: a proxy for the
/// engine of every active plugin.
pub struct Engines {
    installed: Vec<ProcessEngine>,
}

impl Engines {
    pub fn read(global: &Global, installation: &Installation) -> Self {
        let context = Arc::new(exec_context(global, &installation.config));
        let installed = engine_proxies(
            &installation.index,
            &installation.activation,
            &context,
            &installation.config,
            &[],
        )
        .into_iter()
        .map(|(_, engine)| engine)
        .collect();
        Self { installed }
    }

    /// Every active engine, in kind order.
    pub fn all(&self) -> BTreeMap<EngineKind, &dyn LlmEngine> {
        self.installed
            .iter()
            .map(|engine| (engine.kind(), engine as &dyn LlmEngine))
            .collect()
    }

    /// What every active engine adds to every agent, in kind order.
    pub fn notes(&self) -> Vec<String> {
        self.all()
            .values()
            .flat_map(|engine| engine.notes())
            .collect()
    }
}

/// `<path>:<line>`, or `<path>` for a finding without a line.
fn place(finding: &Finding) -> String {
    match finding.line {
        Some(line) => format!("{}:{line}", finding.path.display()),
        None => finding.path.display().to_string(),
    }
}

fn to_list_kind(kind: HarnessKind) -> tx_harness::cli::ListKind {
    match kind {
        HarnessKind::Agents => tx_harness::cli::ListKind::Agents,
        HarnessKind::Roles => tx_harness::cli::ListKind::Roles,
        HarnessKind::Skills => tx_harness::cli::ListKind::Skills,
        HarnessKind::Mcp => tx_harness::cli::ListKind::Mcp,
        HarnessKind::Tools => unreachable!("listed by crate::cli::tools"),
    }
}

/// `name<TAB>description` (plus `<TAB>origin` when `origin` is true) per definition (for a server:
/// its type and URL or command). One kind prints bare rows; every kind prints each under a
/// `<kind>:` heading, empty kinds included. An agent, role or skill that does not read is listed
/// as invalid; a broken `mcp.json` fails the listing.
pub fn list(
    config: &CoreConfig,
    kind: Option<HarnessKind>,
    origin: bool,
    notes: &[String],
    out: &mut dyn Write,
) -> Result<(), HarnessError> {
    let cwd = std::env::current_dir().ok();
    let harness = config.harness(cwd.as_deref());
    let kinds = match kind {
        Some(kind) => vec![kind],
        None => HarnessKind::ALL.to_vec(),
    };
    for (index, kind) in kinds.iter().enumerate() {
        if kinds.len() > 1 {
            if index > 0 {
                writeln!(out).ok();
            }
            writeln!(out, "{}:", kind.as_str()).ok();
        }
        if origin {
            let rows = tx_harness::cli::list_rows_with_origin(&harness, to_list_kind(*kind), INVALID)?;
            for (name, description, source) in rows {
                writeln!(out, "{name}\t{description}\t{source}").ok();
            }
        } else {
            let rows = tx_harness::cli::list_rows(&harness, to_list_kind(*kind), INVALID)?;
            for (name, description) in rows {
                writeln!(out, "{name}\t{description}").ok();
            }
        }
        if *kind == HarnessKind::Agents {
            for note in notes {
                writeln!(out, "# {note}").ok();
            }
        }
    }
    Ok(())
}

/// `tx harness show <name> ...`: thin wrapper over [`tx_harness::cli::write_show`].
pub fn show(
    config: &CoreConfig,
    request: &tx_harness::cli::ShowRequest,
    out: &mut dyn Write,
) -> Result<(), HarnessError> {
    let cwd = std::env::current_dir().ok();
    let harness = config.harness(cwd.as_deref());
    tx_harness::cli::write_show(&harness, request, out)
}

/// What [`check`] found: whether there were no problems, and what was checked, for the caller to
/// close with `ok: <summary>` (and more, when it checked more).
pub struct Checked {
    pub clean: bool,
    /// `<a> agents, <r> roles, <s> skills, <m> MCP servers`.
    pub summary: String,
}

/// Prints `path:line: message` per problem and returns whether there were none, with what was
/// checked; the caller prints the closing line. Then what the consulted engines say.
pub fn check(
    config: &CoreConfig,
    engines: &Engines,
    engine: Option<EngineKind>,
    names: &[String],
    out: &mut dyn Write,
) -> Result<Checked, HarnessError> {
    let cwd = std::env::current_dir().ok();
    let harness = config.harness(cwd.as_deref());
    let report = harness.check(names)?;
    for problem in &report.problems {
        writeln!(out, "{problem}").ok();
    }
    let consulted: Vec<(EngineKind, &dyn LlmEngine)> = engines
        .all()
        .into_iter()
        .filter(|(kind, _)| engine.is_none_or(|wanted| wanted == *kind))
        .collect();
    let agents: Vec<AgentSummary> = report
        .agent_definitions
        .iter()
        .map(AgentDefinition::summary)
        .collect();
    let provided = harness.provided_skills()?;
    let request = DefinitionsRequest {
        agents: &agents,
        provided_skills: &provided,
        cache: &config.directories.cache,
    };
    for (_, consulted) in &consulted {
        for note in consulted.notes() {
            writeln!(out, "# {note}").ok();
        }
    }
    for (_, consulted) in &consulted {
        for warning in consulted.warnings(&request) {
            writeln!(out, "{}: warning: {}", place(&warning), warning.message).ok();
        }
    }
    let mut engine_problems = 0;
    if let Some((kind, consulted)) = consulted.first()
        && engine.is_some()
    {
        let checked = consulted.check(&request).map_err(|error| {
            HarnessError::new(&config.directories.cache, None, error.to_string())
        })?;
        for item in &checked.always_present {
            writeln!(out, "{kind}: always present: {item}").ok();
        }
        for problem in &checked.problems {
            writeln!(out, "{}: {}", place(problem), problem.message).ok();
        }
        engine_problems = checked.problems.len();
        for note in &checked.notes {
            writeln!(out, "{}: {kind}: {}", note.path.display(), note.message).ok();
        }
    }
    let clean = report.problems.is_empty() && engine_problems == 0;
    Ok(Checked {
        clean,
        summary: format!(
            "{} agents, {} roles, {} skills, {} MCP servers",
            report.agents, report.roles, report.skills, report.servers
        ),
    })
}
