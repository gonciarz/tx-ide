//! The toggles: named switches over what shapes an agent, for one agent or one agent definition.
//!
//! A toggle is off at a scope exactly when its mechanism is present there (a definition's
//! `disallowedTools` or `env`, an agent's own `--no-tool` or `--env`), so its value and where
//! the value comes from are read from those two places and nothing else is kept. A change is
//! first only recorded as pending ([`set`]); [`apply`] writes it, and nothing here restarts an
//! agent: a change takes effect at the agent's next launch.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;
use tx_core::engine::EngineKind;
use tx_core::harness::{AgentDefinition, read_agent};
use tx_core::{Agent, AgentId, CoreError, TxCore, VerbError, VerbIo, effort_word};

use crate::output::{self, Align, Table, thousands};
use crate::probe::anthropic;
use crate::probe::launch::Choice;
use crate::probe::report::{Size, estimate};

const USAGE: &str = "usage: tx tune ls <agent> | --definition <name> [--measure] [--json]\n       tx tune set <agent> | --definition <name> <toggle> on|off [--json]\n       tx tune apply | discard <agent> | --definition <name> [--json]\n";

/// How a toggle is switched off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// These tools are disallowed.
    Tools(&'static [&'static str]),
    /// This variable has this value.
    Environment(&'static str, &'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub name: &'static str,
    /// What the operator has while it is on.
    pub gives: &'static str,
    /// What goes wrong while it is off.
    pub when_off: &'static str,
    pub mechanism: Mechanism,
    /// The engines, by kind, that switch it off themselves in every launch: their plan is laid
    /// over an agent's own environment, so there is nothing to switch and it is not offered.
    pub fixed_by: &'static [&'static str],
}

/// Every toggle. One enters only when `tx tune probe` shows what it changes.
pub const CATALOGUE: [Toggle; 6] = [
    Toggle {
        name: "subagents",
        gives: "the agent can start subagents of its own",
        when_off: "it cannot delegate; a definition that tells it to will be ignored",
        mechanism: Mechanism::Tools(&["Agent"]),
        fixed_by: &[],
    },
    Toggle {
        name: "ask-user",
        gives: "structured questions to the operator",
        when_off: "it asks in plain chat instead",
        mechanism: Mechanism::Tools(&["AskUserQuestion"]),
        fixed_by: &[],
    },
    Toggle {
        name: "web",
        gives: "web search and fetch",
        when_off: "it cannot look anything up on the web",
        mechanism: Mechanism::Tools(&["WebFetch", "WebSearch"]),
        fixed_by: &[],
    },
    Toggle {
        name: "git-context",
        gives: "the git status snapshot and commit instructions at the start",
        when_off: "it has to run git itself to see the state, and gets no commit conventions",
        mechanism: Mechanism::Environment("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS", "1"),
        fixed_by: &[],
    },
    Toggle {
        name: "thinking",
        gives: "the model thinks before it answers or calls a tool",
        when_off: "every step is answered at once: quicker, and weaker where a step takes working out",
        mechanism: Mechanism::Environment("CLAUDE_CODE_DISABLE_THINKING", "1"),
        fixed_by: &[],
    },
    Toggle {
        name: "attribution-header",
        gives: "Claude Code's billing line, the first part of the system prompt",
        when_off: "requests go without it: for a model server other than Anthropic's, whose prefix cache the line breaks",
        mechanism: Mechanism::Environment("CLAUDE_CODE_ATTRIBUTION_HEADER", "0"),
        fixed_by: &["neywa"],
    },
];

impl Toggle {
    /// Whether an agent of `engine` has it to switch. A tool is named the same for every
    /// engine; a variable is Claude Code's own.
    fn offered_for(&self, engine: EngineKind) -> bool {
        match self.mechanism {
            Mechanism::Tools(_) => true,
            Mechanism::Environment(..) => {
                anthropic::speaks(engine) && !self.fixed_by.contains(&engine.as_str())
            }
        }
    }
}

/// What is being tuned: one agent, or an agent definition, which every agent of it shares.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Agent(Box<Agent>),
    Definition(String),
}

/// Where a toggle's value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Agent,
    Definition,
    /// Nothing switched it off.
    Default,
}

/// A change asked for and not yet applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Pending {
    pub on: bool,
    /// The agent that asked, by name; `operator` when no agent did.
    pub by: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToggleState {
    pub name: &'static str,
    pub on: bool,
    pub source: Source,
    pub pending: Option<Pending>,
    /// The characters having it on adds to every step, measured by [`measure`]; `None`: not
    /// measured.
    pub cost_characters: Option<i64>,
    pub gives: &'static str,
    pub when_off: &'static str,
}

/// One target's toggles, beside the knobs tx already has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listing {
    /// The agent's name, or the definition's.
    pub target: String,
    /// `agent` or `definition`.
    pub scope: &'static str,
    pub definition: String,
    pub engine: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub tools: Vec<String>,
    /// What every step carries as things are, measured by [`measure`]; `None`: not measured.
    pub fixed: Option<Size>,
    pub toggles: Vec<ToggleState>,
}

fn failed(message: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(format!("tune: {message}"))
}

impl Target {
    fn definition(&self) -> &str {
        match self {
            // `agent` refuses an agent without a definition.
            Target::Agent(agent) => &agent.definition.as_ref().unwrap().agent,
            Target::Definition(name) => name,
        }
    }

    fn name(&self) -> &str {
        match self {
            Target::Agent(agent) => &agent.name,
            Target::Definition(name) => name,
        }
    }

    /// `<data>/plugins/tune/pending/<agent-ID | definition-NAME>.json`.
    fn pending_file(&self, core: &TxCore) -> PathBuf {
        let stem = match self {
            Target::Agent(agent) => format!("agent-{}", agent.id),
            Target::Definition(name) => format!("definition-{name}"),
        };
        core.config()
            .plugin_data_dir(crate::PLUGIN_ID)
            .join("pending")
            .join(format!("{stem}.json"))
    }
}

/// The agent `name` as a target.
pub fn agent(core: &TxCore, name: &str) -> Result<Target, VerbError> {
    let agent = core.get_agent(&core.resolve(name)?)?;
    if agent.definition.is_none() {
        return Err(failed(format!("{name} runs no agent definition")));
    }
    Ok(Target::Agent(Box::new(agent)))
}

fn read_definition(core: &TxCore, name: &str) -> Result<AgentDefinition, VerbError> {
    core.config()
        .harness(None)
        .agent(name)
        .map_err(|error| CoreError::from(error).into())
}

fn read_pending(core: &TxCore, target: &Target) -> BTreeMap<String, Pending> {
    std::fs::read(target.pending_file(core))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default()
}

fn write_pending(
    core: &TxCore,
    target: &Target,
    pending: &BTreeMap<String, Pending>,
) -> Result<(), VerbError> {
    let file = target.pending_file(core);
    let written = if pending.is_empty() {
        std::fs::remove_file(&file).or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        })
    } else {
        std::fs::create_dir_all(file.parent().unwrap())
            .and_then(|()| std::fs::write(&file, serde_json::to_vec(pending).unwrap()))
    };
    written.map_err(|error| failed(format!("{}: {error}", file.display())))
}

/// The agent that runs this command, by name: the one whose session it is in.
fn calling_agent(core: &TxCore) -> Option<String> {
    let id: AgentId = std::env::var("TX_SESSION_ID").ok()?.parse().ok()?;
    Some(core.get_agent(&id).ok()?.name)
}

impl Mechanism {
    /// Off in a definition: every one of the tools is not listed or disallowed, or the variable
    /// has the value.
    fn off_in_definition(self, definition: &AgentDefinition) -> bool {
        let has = |list: &[String], tool: &str| list.iter().any(|listed| listed == tool);
        match self {
            Mechanism::Tools(tools) => tools.iter().all(|tool| {
                !has(&definition.tools, tool) || has(&definition.disallowed_tools, tool)
            }),
            Mechanism::Environment(key, value) => {
                definition.env.get(key).is_some_and(|set| set == value)
            }
        }
    }

    /// Off in what one agent adds: its own disallowed tools and environment.
    fn off_in(self, disallowed_tools: &[String], environment: &[(String, String)]) -> bool {
        match self {
            Mechanism::Tools(tools) => tools
                .iter()
                .all(|tool| disallowed_tools.iter().any(|listed| listed == tool)),
            Mechanism::Environment(key, value) => environment
                .iter()
                .any(|(set_key, set_value)| set_key == key && set_value == value),
        }
    }

    /// Switches it in what one agent, or one definition, adds.
    fn switch(
        self,
        on: bool,
        disallowed_tools: &mut Vec<String>,
        environment: &mut Vec<(String, String)>,
    ) {
        match self {
            Mechanism::Tools(tools) => {
                disallowed_tools.retain(|listed| !tools.contains(&listed.as_str()));
                if !on {
                    disallowed_tools.extend(tools.iter().map(|tool| (*tool).to_owned()));
                }
            }
            Mechanism::Environment(key, value) => {
                environment.retain(|(set_key, _)| set_key != key);
                if !on {
                    environment.push((key.to_owned(), value.to_owned()));
                }
            }
        }
    }
}

/// The target's toggles as they are, with what is pending.
pub fn list(core: &TxCore, target: &Target) -> Result<Listing, VerbError> {
    let definition = read_definition(core, target.definition())?;
    let defaults = &core.config().agent_defaults;
    let (scope, engine, model, effort) = match target {
        Target::Agent(agent) => {
            let data = agent.ext.get(agent.engine.as_str());
            let option = |key: &str| data.and_then(|data| data[key].as_str()).map(str::to_owned);
            ("agent", agent.engine, option("model"), option("effort"))
        }
        Target::Definition(_) => (
            "definition",
            defaults.engine,
            defaults.model.clone(),
            defaults
                .effort
                .as_deref()
                .map(|effort| effort_word(effort).unwrap_or(effort).to_owned()),
        ),
    };
    let mut pending = read_pending(core, target);
    let toggles = CATALOGUE
        .iter()
        .filter(|toggle| toggle.offered_for(engine))
        .map(|toggle| {
            let off_in_agent = match target {
                Target::Agent(agent) => toggle.mechanism.off_in(
                    &agent.definition.as_ref().unwrap().disallowed_tools,
                    &agent.env,
                ),
                Target::Definition(_) => false,
            };
            let source = if off_in_agent {
                Source::Agent
            } else if toggle.mechanism.off_in_definition(&definition) {
                Source::Definition
            } else {
                Source::Default
            };
            ToggleState {
                name: toggle.name,
                on: source == Source::Default,
                source,
                pending: pending.remove(toggle.name),
                cost_characters: None,
                gives: toggle.gives,
                when_off: toggle.when_off,
            }
        })
        .collect();
    Ok(Listing {
        target: target.name().to_owned(),
        scope,
        definition: definition.name,
        engine: engine.to_string(),
        model,
        effort,
        tools: definition.tools,
        fixed: None,
        toggles,
    })
}

/// Fills in `listing.fixed` and each toggle's cost by probing: once as things are and once per
/// toggle switched the other way. Takes a few seconds per probe. A toggle that is off in the
/// definition cannot be switched on from an agent, so its cost stays unmeasured there.
pub fn measure(core: &TxCore, target: &Target, listing: &mut Listing) -> Result<(), VerbError> {
    let mut choice = Choice {
        definition: listing.definition.clone(),
        ..Choice::default()
    };
    if let Target::Agent(agent) = target {
        choice.engine = Some(agent.engine);
        choice.model.clone_from(&listing.model);
        choice.effort.clone_from(&listing.effort);
        choice.disallowed_tools = agent.definition.as_ref().unwrap().disallowed_tools.clone();
        choice.environment.clone_from(&agent.env);
    }
    let fixed = crate::probe::probe(core, &choice)?.fixed;
    listing.fixed = Some(fixed);
    for state in &mut listing.toggles {
        if state.source == Source::Definition {
            continue;
        }
        let toggle = CATALOGUE
            .iter()
            .find(|toggle| toggle.name == state.name)
            .unwrap();
        let mut other = choice.clone();
        toggle.mechanism.switch(
            !state.on,
            &mut other.disallowed_tools,
            &mut other.environment,
        );
        let switched = crate::probe::probe(core, &other)?.fixed.characters as i64;
        let (on, off) = if state.on {
            (fixed.characters as i64, switched)
        } else {
            (switched, fixed.characters as i64)
        };
        state.cost_characters = Some(on - off);
    }
    Ok(())
}

/// Records the change of `toggle` to `on` as pending; a change to the value it already has
/// drops what was pending for it.
pub fn set(core: &TxCore, target: &Target, toggle: &str, on: bool) -> Result<(), VerbError> {
    let listing = list(core, target)?;
    let Some(state) = listing.toggles.iter().find(|state| state.name == toggle) else {
        let names: Vec<&str> = listing.toggles.iter().map(|state| state.name).collect();
        return Err(failed(format!(
            "no toggle {toggle} for the engine {}; its toggles are {}",
            listing.engine,
            names.join(", ")
        )));
    };
    let mut pending = read_pending(core, target);
    if state.on == on {
        pending.remove(toggle);
    } else {
        if on && state.source == Source::Definition {
            // An agent adds to its definition and cannot undo it; a definition can undo what its
            // `disallowedTools` or `env` switched off, not a tool it does not list.
            let refusal = match target {
                Target::Agent(_) => Some(format!(
                    "{toggle} is off in the definition {0}: change it there (--definition {0})",
                    listing.definition
                )),
                Target::Definition(name) => {
                    let mut definition = read_definition(core, name)?;
                    let mut environment = definition.env.clone().into_iter().collect();
                    let mechanism = CATALOGUE
                        .iter()
                        .find(|listed| listed.name == toggle)
                        .unwrap()
                        .mechanism;
                    mechanism.switch(true, &mut definition.disallowed_tools, &mut environment);
                    definition.env = environment.into_iter().collect();
                    mechanism.off_in_definition(&definition).then(|| {
                        format!(
                            "{name}.md does not list the tools of {toggle}: add them to its tools"
                        )
                    })
                }
            };
            if let Some(refusal) = refusal {
                return Err(failed(refusal));
            }
        }
        let by = calling_agent(core).unwrap_or_else(|| "operator".to_owned());
        pending.insert(toggle.to_owned(), Pending { on, by });
    }
    write_pending(core, target, &pending)
}

/// `text`, a definition file, with the frontmatter key `key` set to the one-line `value`.
fn with_key(text: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    // The file was read as a definition, so it opens with `---` and has a closing one.
    let end = 1 + lines[1..].iter().position(|line| line == "---").unwrap();
    let is_key = |line: &String| {
        line.strip_prefix(key)
            .is_some_and(|rest| rest.starts_with(':'))
    };
    let line = format!("{key}: {value}");
    match lines[..end].iter().position(is_key) {
        Some(start) => {
            // The key's value may continue on indented lines or list items below it.
            let stop = (start + 1..end)
                .find(|&index| !lines[index].starts_with([' ', '\t', '-']))
                .unwrap_or(end);
            lines.splice(start..stop, [line]);
        }
        None => lines.insert(end, line),
    }
    lines.join("\n") + "\n"
}

/// Writes the pending changes and forgets them; what it changed, a line each. Never restarts
/// an agent. Called by an agent, it refuses a definition's changes.
pub fn apply(core: &TxCore, target: &Target) -> Result<Vec<String>, VerbError> {
    let pending = read_pending(core, target);
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let mechanism = |name: &str| {
        CATALOGUE
            .iter()
            .find(|toggle| toggle.name == name)
            .map(|toggle| toggle.mechanism)
    };
    let changes = pending
        .iter()
        .filter_map(|(name, change)| Some((mechanism(name)?, change.on)));
    match target {
        Target::Agent(agent) => {
            let agent = core.get_agent(&agent.id)?;
            let (mut choice, mut environment) = (agent.definition.unwrap(), agent.env);
            for (mechanism, on) in changes {
                mechanism.switch(on, &mut choice.disallowed_tools, &mut environment);
            }
            core.set_launch_overrides(&agent.id, environment, Some(choice))?;
        }
        Target::Definition(name) => {
            if let Some(agent) = calling_agent(core) {
                return Err(failed(format!(
                    "a definition is shared: its changes are the operator's to apply, not {agent}'s"
                )));
            }
            let definition = read_definition(core, name)?;
            let mut disallowed_tools = definition.disallowed_tools.clone();
            let mut environment: Vec<(String, String)> =
                definition.env.clone().into_iter().collect();
            for (mechanism, on) in changes {
                mechanism.switch(on, &mut disallowed_tools, &mut environment);
            }
            let environment: BTreeMap<String, String> = environment.into_iter().collect();
            let mut text = std::fs::read_to_string(&definition.path)
                .map_err(|error| failed(format!("{}: {error}", definition.path.display())))?;
            // JSON is YAML: a list of names, and a map of strings.
            if disallowed_tools != definition.disallowed_tools {
                let list = serde_json::to_string(&disallowed_tools).unwrap();
                text = with_key(&text, "disallowedTools", &list);
            }
            if environment != definition.env {
                let map = serde_json::to_string(&environment).unwrap();
                text = with_key(&text, "env", &map);
            }
            // The operator's layer, which wins over the shipped one `tx update` rewrites. The
            // new text is read back as a definition before it replaces anything.
            let user = core.config().directories.user_harness_dir();
            let file = user.join("agents").join(format!("{name}.md"));
            let checked = tempfile::tempdir().map_err(failed)?;
            let draft = checked.path().join(format!("{name}.md"));
            std::fs::write(&draft, &text).map_err(failed)?;
            read_agent(&draft).map_err(|error| failed(error.to_string()))?;
            std::fs::create_dir_all(file.parent().unwrap())
                .and_then(|()| std::fs::write(&file, text))
                .map_err(|error| failed(format!("{}: {error}", file.display())))?;
        }
    }
    write_pending(core, target, &BTreeMap::new())?;
    Ok(pending
        .iter()
        .map(|(name, change)| {
            format!(
                "{name} {} for {} (asked by {}); applies at the next launch",
                if change.on { "on" } else { "off" },
                target.name(),
                change.by
            )
        })
        .collect())
}

/// Forgets the pending changes.
pub fn discard(core: &TxCore, target: &Target) -> Result<(), VerbError> {
    write_pending(core, target, &BTreeMap::new())
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The listing as text.
pub fn render(listing: &Listing) -> String {
    let head: Vec<String> = [
        Some(match listing.scope {
            "agent" => format!("{} · agent of {}", listing.target, listing.definition),
            _ => format!("{} · definition", listing.target),
        }),
        Some(listing.engine.clone()),
        listing.model.clone(),
        listing
            .effort
            .as_ref()
            .map(|effort| format!("effort {effort}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut text = head.join(" · ") + "\n";
    text.push_str(&format!("tools: {}\n", listing.tools.join(", ")));
    if let Some(fixed) = listing.fixed {
        text.push_str(&format!(
            "every step carries {} characters (~{} tokens, an estimate)\n",
            thousands(fixed.characters),
            thousands(fixed.tokens_estimate)
        ));
    }
    text.push('\n');
    let mut table = Table::new([
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Right,
        Align::Left,
    ]);
    table.row(["toggle", "value", "from", "costs", "pending"]);
    for toggle in &listing.toggles {
        let cost = match toggle.cost_characters {
            Some(cost) => format!(
                "{}{} (~{})",
                if cost < 0 { "-" } else { "" },
                thousands(cost.unsigned_abs()),
                thousands(estimate(cost.unsigned_abs()))
            ),
            None => "not measured".to_owned(),
        };
        let pending = toggle.pending.as_ref().map_or_else(String::new, |change| {
            format!("→ {} ({})", on_off(change.on), change.by)
        });
        table.row([
            toggle.name.to_owned(),
            on_off(toggle.on).to_owned(),
            format!("{:?}", toggle.source).to_lowercase(),
            cost,
            pending,
        ]);
    }
    text.push_str(&table.render());
    if listing
        .toggles
        .iter()
        .any(|toggle| toggle.pending.is_some())
    {
        text.push_str("\npending changes are written by `tx tune apply`, and take effect at the next launch\n");
    }
    text
}

/// `tx tune ls | set | apply | discard`.
pub fn run(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    subcommand: &str,
    argv: &[String],
) -> Result<i32, VerbError> {
    let (json, measured) = (
        argv.iter().any(|word| word == "--json"),
        argv.iter().any(|word| word == "--measure"),
    );
    let words: Vec<&str> = argv
        .iter()
        .map(String::as_str)
        .filter(|word| !["--json", "--measure"].contains(word))
        .collect();
    let (target, rest) = match words.as_slice() {
        ["--definition", name, rest @ ..] => (Target::Definition((*name).to_owned()), rest),
        [name, rest @ ..] if !name.starts_with('-') => (agent(core, name)?, rest),
        _ => {
            let _ = io.stderr.write_all(USAGE.as_bytes());
            return Ok(2);
        }
    };
    match (subcommand, rest) {
        ("ls", []) | ("discard", []) | ("apply", []) => {}
        ("set", [_, "on" | "off"]) => {}
        _ => {
            let _ = io.stderr.write_all(USAGE.as_bytes());
            return Ok(2);
        }
    }
    let mut applied = Vec::new();
    match (subcommand, rest) {
        ("set", [toggle, value]) => set(core, &target, toggle, *value == "on")?,
        ("apply", _) => applied = apply(core, &target)?,
        ("discard", _) => discard(core, &target)?,
        _ => {}
    }
    // The target again: an applied change is in the record now.
    let target = match &target {
        Target::Agent(agent) => Target::Agent(Box::new(core.get_agent(&agent.id)?)),
        definition => definition.clone(),
    };
    let mut listing = list(core, &target)?;
    if measured && subcommand == "ls" {
        measure(core, &target, &mut listing)?;
    }
    if json {
        output::json(io, &listing)?;
    } else {
        let mut text: String = applied.iter().map(|line| format!("{line}\n")).collect();
        text.push_str(&render(&listing));
        output::text(io, &text)?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frontmatter_key_is_replaced_whole_or_added_before_the_end() {
        let text = "---\nname: pm\ndisallowedTools:\n  - A\n  - B\ntools: Bash\n---\nBody: x\n";
        assert_eq!(
            with_key(text, "disallowedTools", "[\"C\"]"),
            "---\nname: pm\ndisallowedTools: [\"C\"]\ntools: Bash\n---\nBody: x\n"
        );
        assert_eq!(
            with_key(text, "env", "{}"),
            "---\nname: pm\ndisallowedTools:\n  - A\n  - B\ntools: Bash\nenv: {}\n---\nBody: x\n"
        );
    }

    #[test]
    fn a_variable_is_offered_to_claude_code_alone_and_not_where_its_engine_fixes_it() {
        let offered = |engine: &str| -> Vec<&str> {
            let engine: EngineKind = engine.parse().unwrap();
            CATALOGUE
                .iter()
                .filter(|toggle| toggle.offered_for(engine))
                .map(|toggle| toggle.name)
                .collect()
        };
        let tools = ["subagents", "ask-user", "web"];
        assert_eq!(offered("codex"), tools);
        assert_eq!(
            offered("claude"),
            [
                &tools[..],
                &["git-context", "thinking", "attribution-header"]
            ]
            .concat()
        );
        assert_eq!(
            offered("neywa"),
            [&tools[..], &["git-context", "thinking"]].concat()
        );
    }

    #[test]
    fn a_mechanism_switches_off_and_back_on_and_says_which_it_is() {
        let (mut tools, mut environment) = (vec!["Read".to_owned()], Vec::new());
        let web = CATALOGUE[2].mechanism;
        let git = CATALOGUE[3].mechanism;
        assert!(!web.off_in(&tools, &environment));
        web.switch(false, &mut tools, &mut environment);
        git.switch(false, &mut tools, &mut environment);
        assert_eq!(tools, ["Read", "WebFetch", "WebSearch"]);
        assert!(web.off_in(&tools, &environment) && git.off_in(&tools, &environment));
        web.switch(true, &mut tools, &mut environment);
        git.switch(true, &mut tools, &mut environment);
        assert_eq!((tools, environment), (vec!["Read".to_owned()], Vec::new()));
    }
}
