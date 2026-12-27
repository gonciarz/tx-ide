//! Hand-rolled argument parsing: no dependency, exact error texts, exit code 2 on misuse.

use std::path::PathBuf;
use std::time::Duration;

use crate::host::args::{Global, UsageError, env_pair, parse_global};
use crate::{CoreError, EngineKind};

pub const USAGE: &str = "\
usage: tx [--config-dir DIR] [--data-dir DIR] [--state-dir DIR] [--cache-dir DIR] [--run-dir DIR] [--socket PATH]
           [--config FILE] [--profile-dir DIR]... [--skill-dir DIR]... [--plugin-dir DIR]... [--env KEY=VALUE]...
           <verb> ...

verbs:
  create NAME --cwd DIR --prompt T [--engine ENGINE] [--role R]... [--option KEY=VALUE]... [--model M]
                [--effort E] [--parent ID] [--tag T]... [--env KEY=VALUE]...
                [--agent A [--skill S]... [--mcp M]... [--tool T]... [--no-tool T]...] [--engine-args ARGS]
                                                                    start an agent; prints its id. It runs in its own
                                                                    worktree of the checkout DIR (name NAME, else NAME-2 …).
                                                                    --model M and --effort E are --option model=M / effort=E;
                                                                    effort is 1-5 (or the engine's own word);
                                                                    the engine validates every option. A flag not given
                                                                    comes from `agent:` in the config file.
                                                                    --agent A runs the agent definition A (see
                                                                    `harness ls`): its prompt, tools, MCP servers and
                                                                    skills, plus the --skill/--mcp/--tool extras and
                                                                    minus the --no-tool ones, all kept on the record
                                                                    and resolved again at every respawn;
                                                                    with --agent, the roles are the --roles given, else
                                                                    the definition's `roles:`.
                                                                    --engine-args ARGS: arguments passed to the engine
                                                                    after tx's own flags, so they win (`--engine-args
                                                                    --chrome`: Claude in Chrome); split like a shell
                                                                    line, quotes kept together; the option `args`, kept
                                                                    for respawn and fork
  fork SOURCE --prompt T [--name NAME] [--tag T]... [--option KEY=VALUE]... [--model M] [--effort E]
                [--engine-args ARGS]
                                                                    a new agent continuing SOURCE's conversation in a branch,
                                                                    in its own worktree at SOURCE's committed HEAD (uncommitted
                                                                    changes are not carried over); SOURCE's engine, roles and
                                                                    engine options unless an option says otherwise; name NAME,
                                                                    else SOURCE-fork; tags default to SOURCE's; prints its id;
                                                                    --engine-args ARGS replaces SOURCE's, as on create
  process ls | open NAME --kind KIND [options] [-- COMMAND…] | close NAME
                                                                    list agents and programs, open or close a program
                                                                    (tx process lists commands and options)
  ls [--all] [--parent ID] [--tag T] [--running|--ended] [--json]
                                                                    id, name, state, working directory per line
                                                                    of the running agents (the default, --running),
                                                                    or of the ended ones (--ended); --all also
                                                                    includes cached agents on enabled remote hosts;
                                                                    --json: one array of {id, name, state,
                                                                    waiting_on, working_directory, tags} (plus
                                                                    target, host, remote with --all), where
                                                                    waiting_on gives {operator, shells, subagents}
                                                                    while waiting (or null)
  show TARGET                                                       the record as JSON
  rename TARGET NAME
  tag TARGET [TAG]...                                               replace the tag list
  send [--via NAME | --from-agent NAME] [--no-wait] TARGET [--] TEXT...
                                                                    deliver a message into the session; as the
                                                                    agent this runs in, else as you from the
                                                                    view this runs in, else as you from NAME
                                                                    (or as a remote peer agent with --from-agent);
                                                                    peer sends wait for a running shell command
                                                                    on TARGET to finish. A just created or forked
                                                                    TARGET still `starting` is waited for up to
                                                                    30s, if its engine says when it takes input;
                                                                    then the send fails, nothing delivered.
                                                                    --no-wait waits for neither: such a TARGET
                                                                    fails at once;
                                                                    a `<host>:<agent>` TARGET routes through `remote`
  where TARGET                                                      socket, session target, pane target
  attach TARGET                                                     attach the terminal to the session
  stop TARGET                                                       mark the agent ended and kill its tmux session
  interrupt TARGET                                                  abort the agent's running turn
  respawn TARGET                                                    start an ended agent again: same record, worktree
                                                                    and conversation; prints its id and name
  gc [--older-than DURATION] [--dry-run] [--prune-worktrees]        delete the build output (`worktree.build_outputs`)
                                                                    in the worktrees of agents ended longer ago than
                                                                    DURATION (default 1d; 30m, 2h, 90s, 1.5d, bare
                                                                    minutes) and orphaned worktrees; size freed per
                                                                    worktree, then the total. --prune-worktrees also
                                                                    removes clean, merged ended/orphaned worktrees.
                                                                    --dry-run: the same, nothing deleted
  version                                                           tx's version and the git commit it is built from
                                                                    (also --version, -V)
  engines                                                           the kinds of the active engines, one per line;
                                                                    `(not installed)` after one whose CLI is not on PATH
  harness ls [agents|roles|skills|mcp|tools] [--origin]             name and description of each agent, role, skill and
                                                                    MCP server of the harness, every kind or one; yours
                                                                    (<config>/harness) win by name over the shipped ones
                                                                    (<data>/harness). --origin adds the winning path.
                                                                    tools (only when asked): the names `tools` can use,
                                                                    from the engines, and each MCP server's tools
  harness show NAME [--resolved] [--role R]... [--skill S]... [--tool T]... [--no-tool T]... [--mcp M]... [--json]
                                                                    inspect an agent, role, skill or MCP server; with
                                                                    --resolved (or any override flag), resolve the agent
                                                                    with its roles, skills, tools, MCP servers and prompt
  harness path NAME                                                 print the winning file path for NAME
  harness new agent NAME [--from BASE] [--project] [--force]        create a starter agents/NAME.md (or clone BASE) in
                                                                    <config>/harness (or <repo>/.harness with --project)
  harness ui [--project] [--no-nvim]                                open the standalone `tx-harness ui` capability matrix
                                                                    with a live Neovim preview pane (inside tmux, with
                                                                    tx-ask `<leader>aq` support) and engine tools
  harness check [--engine ENGINE | --plugins] [NAME|ID]...          validate the harness (agents, roles, skills, MCP servers),
                                                                    all of it or those named, and with no name the
                                                                    installed plugins too; path:line per problem, exit 1;
                                                                    --engine: also what ENGINE adds to each agent and what
                                                                    it carries that no flag removes; --plugins [ID]...:
                                                                    only the plugins, all or those named (manifests, bins,
                                                                    resources, clashes, requires, the config, the shipped
                                                                    stamp), warnings apart
  plugins [--json]                                                  id and status per plugin, and why for one in error:
                                                                    active | disabled | error | missing (an entry of the
                                                                    config file that names no plugin); --json: one array
                                                                    of {id, status, detail, origin, directory, description,
                                                                    tier, requires, needs, verbs, engine}, origin being
                                                                    shipped or user
  config [--defaults | --path | --minimize]                         the config in use: your config.yaml laid over tx's
                                                                    defaults, your values marked; --defaults: every
                                                                    default with its documentation (the core's, and the
                                                                    settings of each installed plugin's manifest);
                                                                    --path: your file; --minimize: drop from your file the
                                                                    values equal to tx's defaults, keeping a backup, and
                                                                    list those an older install wrote that differ
  update [--bundles DIR --binaries DIR [--link]]                    bring this machine up to this tx: run the update steps
                                                                    it has not had yet (<data>/update-version), then each
                                                                    plugin's updater (the IDE's tmux config, keys, shipped
                                                                    roles and harness); one line per step, and whether
                                                                    running agents need a respawn. Other verbs warn while
                                                                    one is pending. --bundles, --binaries: lay the shipped
                                                                    plugins of DIR out under <data>/shipped, their programs
                                                                    taken from DIR/<id>/bin or the binaries DIR; --link:
                                                                    as links, not copies

TARGET is a session id or name. Files live in five directories named after the application,
$TX_APPNAME, else tx-ide; each is its flag, else $TX_<NAME>_DIR (every session carries these),
else the XDG variable, else the XDG default:
  config  $XDG_CONFIG_HOME/<app>, ~/.config/<app>           config.yaml, roles/, harness/ (your own)
  data    $XDG_DATA_HOME/<app>, ~/.local/share/<app>        records, log, plugin data, roles/, harness/ (shipped)
  state   $XDG_STATE_HOME/<app>, ~/.local/state/<app>       locks, profiles
  cache   $XDG_CACHE_HOME/<app>, ~/.cache/<app>
  run     $XDG_RUNTIME_DIR/<app>, $TMPDIR/<app>.<user>      tmux.sock
Roles resolve from --profile-dir, else <data>/roles (written by `tx update`), then <config>/roles;
skills from --skill-dir, else <data>/harness/skills (written by `tx update`), then
<config>/harness/skills; plugins are the directories under --plugin-dir, else <data>/shipped
(written by `tx update`), then <config>/plugins (your own).
A flag left out is read from its variable: $TX_PROFILE_PATH, $TX_SKILL_PATH, $TX_PLUGIN_PATH
(colon-separated), $TX_CONFIG_FILE, $TX_SESSION_ENV (a JSON object, for --env).
The config file is <config>/config.yaml (--config FILE overrides). It is yours: tx never writes
it on its own, only when you run `switch` (prefix+P), a settings panel such as the timeline's C,
or `config --minimize`. It holds only the keys you change. Every other key keeps tx's default,
which comes with the binary and the installed plugins (`config --defaults` prints them all), so
a default tx changes later reaches you:
  agent:                        defaults for create; a flag given replaces its key
    engine: claude              an engine kind (see `engines`)
    roles: []                   empty: the definition's `roles`; any --role replaces the list
    definition: developer       the agent definition without --agent (null: roles alone)
    model: opus                 null: the engine's own default
    effort: 3                   1-5 (or the engine's own word); null: the engine's own default
  worktree:
    build_outputs: [target, node_modules, .venv, dist, .next]
                                paths in a worktree `gc` may delete; relative, no `..`, not tracked by git
    copy: [target]              directories a new worktree starts with a copy of (macOS only; [] for none);
                                only what git ignores, never outside the checkout. Not for directories that
                                hold absolute paths, such as Python's .venv
  theme:                        colours of everything tx draws (`update` applies a change); or a name alone
    name: terminal              terminal | tokyo-night | <themes/name>
    glyphs: unicode             unicode | ascii
  plugins:                      one entry per plugin id (see `plugins`)
    <id>: { enabled: true, settings: {...} }    settings are laid over the plugin's own, key by key
";

/// What `config` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigView {
    /// The user's file laid over the defaults, the user's values marked.
    Effective,
    /// Every default, with the comments that document each key.
    Defaults,
    /// Where the user's file is.
    Path,
    /// Not a view: the user's file rewritten without the values that are tx's.
    Minimize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verb {
    Create {
        name: String,
        cwd: PathBuf,
        parent: Option<String>,
        tags: Vec<String>,
        env: Vec<(String, String)>,
        /// `None`: the config file's `agent.engine`.
        engine: Option<EngineKind>,
        /// Empty: the config file's `agent.roles`, or with `--agent` the definition's `roles:`.
        roles: Vec<String>,
        /// `--agent A` and its `--skill`/`--mcp`/`--tool` extras. Boxed: it is the one large
        /// field, and most invocations have none.
        definition: Option<Box<crate::DefinitionChoice>>,
        /// Engine options in command-line order (`--option KEY=VALUE`, `--model`, `--effort`);
        /// a repeated key is settled by the engine's options object, last one wins.
        options: Vec<(String, String)>,
        /// `--engine-args ARGS`, split: arguments the engine appends after its own flags.
        engine_args: Vec<String>,
        prompt: String,
    },
    Fork {
        source: String,
        name: Option<String>,
        prompt: String,
        tags: Vec<String>,
        /// Engine options in command-line order, as `Create` carries them.
        options: Vec<(String, String)>,
        /// `--engine-args ARGS`, as `Create` carries them.
        engine_args: Vec<String>,
    },
    Process(Vec<String>),
    Ls {
        parent: Option<String>,
        tag: Option<String>,
        /// `--ended`: the ended agents instead of the running ones.
        ended: bool,
        /// `--all`: also include cached running agents on enabled remote hosts.
        all: bool,
        json: bool,
    },
    Show {
        target: String,
    },
    Rename {
        target: String,
        name: String,
    },
    Tag {
        target: String,
        tags: Vec<String>,
    },
    Send {
        target: String,
        text: String,
        /// Where the operator typed, when the CLI cannot tell (an nvim buffer).
        via: Option<String>,
        /// Peer agent name forwarded across hosts (`--from-agent NAME`).
        from_agent: Option<String>,
        /// Wait neither for a running shell command on the recipient nor for its first start.
        no_wait: bool,
    },
    Where {
        target: String,
    },
    Attach {
        target: String,
    },
    Stop {
        target: String,
    },
    Interrupt {
        target: String,
    },
    Respawn {
        target: String,
    },
    /// Delete the configured build output in the worktrees of agents ended longer ago than
    /// `older_than` (and orphaned worktrees), optionally pruning clean merged worktrees.
    Gc {
        older_than: Duration,
        dry_run: bool,
        prune_worktrees: bool,
    },
    Engines,
    /// `plugins [--json]`: every plugin and its status.
    Plugins {
        json: bool,
    },
    /// `config [--defaults|--path]`: the config as tx reads it.
    Config {
        view: ConfigView,
    },
    /// `update`: the pending update steps, then every plugin's updater. Its arguments are
    /// `update`'s own to read.
    Update {
        arguments: Vec<String>,
    },
    /// `harness ls [agents|roles|skills|mcp|tools] [--origin]`: list the harness, every kind or one.
    HarnessList {
        kind: Option<HarnessKind>,
        origin: bool,
    },
    /// `harness show NAME [--resolved] [--role R]... [--skill S]... [--tool T]... [--no-tool T]... [--mcp M]... [--json]`.
    HarnessShow(Box<tx_harness::cli::ShowRequest>),
    /// `harness path NAME`: print the winning file path for a harness definition.
    HarnessPath {
        name: String,
    },
    /// `harness new agent NAME [--from BASE] [--project] [--force]`.
    HarnessNewAgent {
        name: String,
        from: Option<String>,
        project: bool,
        force: bool,
    },
    /// `harness ui [--project] [--no-nvim]`: open the standalone `tx-harness ui` matrix over tx's roots.
    HarnessUi {
        project: bool,
        no_nvim: bool,
    },
    /// `harness check [--engine E | --plugins] [NAME]...`: validate the harness, all of it or
    /// the entries named, and with no name the plugins too; with an engine, also what it adds or
    /// cannot remove. With `--plugins`, only the plugins, and `names` are plugin ids.
    HarnessCheck {
        engine: Option<EngineKind>,
        plugins: bool,
        names: Vec<String>,
    },
    /// Anything the built-ins do not know: looked up among the plugin verbs at run time.
    Plugin {
        name: String,
        argv: Vec<String>,
    },
    Help,
    Version,
}

/// What `tx harness ls` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessKind {
    Agents,
    Roles,
    Skills,
    Mcp,
    /// Only when asked for: it starts the engines and the MCP servers to ask them.
    Tools,
}

impl HarnessKind {
    pub const ALL: [HarnessKind; 4] = [
        HarnessKind::Agents,
        HarnessKind::Roles,
        HarnessKind::Skills,
        HarnessKind::Mcp,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HarnessKind::Agents => "agents",
            HarnessKind::Roles => "roles",
            HarnessKind::Skills => "skills",
            HarnessKind::Mcp => "mcp",
            HarnessKind::Tools => "tools",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub global: Global,
    pub verb: Verb,
}

fn usage(text: impl Into<String>) -> UsageError {
    UsageError(text.into())
}

/// `--engine ENGINE`: the name of an engine kind; anything that cannot be one is a misuse.
/// Whether an active engine provides the kind is settled when something is launched with it.
fn engine_kind(text: &str) -> Result<EngineKind, UsageError> {
    text.parse()
        .map_err(|error: CoreError| usage(format!("--engine: {error}")))
}

/// `--model M` / `--effort E` as the engine option they stand for; an empty value is a misuse
/// (the engine would otherwise see a key with nothing in it).
fn option_value(key: &str, flag: &str, value: &str) -> Result<(String, String), UsageError> {
    if value.is_empty() {
        return Err(usage(format!("{flag} needs a non-empty value")));
    }
    Ok((key.to_owned(), value.to_owned()))
}

/// `KEY=VALUE` of `--option`; the key is a bare name and the value is not empty.
fn option_pair(text: &str) -> Result<(String, String), UsageError> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| usage(format!("--option expects KEY=VALUE, got {text:?}")))?;
    if key.is_empty()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(usage(format!(
            "--option key {key:?} is not a bare name ([A-Za-z0-9_-]+)"
        )));
    }
    if value.is_empty() {
        return Err(usage(format!("--option {key} needs a non-empty value")));
    }
    Ok((key.to_owned(), value.to_owned()))
}

/// `--engine-args ARGS` as the words a shell would split it into: `--chrome -c "a b"` is three.
fn engine_args_words(text: &str) -> Result<Vec<String>, UsageError> {
    shlex::split(text).ok_or_else(|| usage(format!("--engine-args: unbalanced quotes in {text:?}")))
}

/// `--via NAME` goes verbatim into the envelope's `session="…"` attribute, so it may not be
/// empty or hold a character that would end or forge the attribute or the tag.
fn via_name(text: &str) -> Result<String, UsageError> {
    if text.is_empty()
        || text
            .chars()
            .any(|character| matches!(character, '"' | '<' | '>' | '&') || character.is_control())
    {
        return Err(usage(format!(
            "--via needs a name without quotes, <, >, & or control characters, got {text:?}"
        )));
    }
    Ok(text.to_owned())
}

/// A cursor over argv with "flag needs a value" bookkeeping.
struct Cursor<'a> {
    args: &'a [String],
    index: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.args.get(self.index).map(String::as_str)
    }

    fn next(&mut self) -> Option<&'a str> {
        let arg = self.peek()?;
        self.index += 1;
        Some(arg)
    }

    fn value(&mut self, flag: &str) -> Result<&'a str, UsageError> {
        self.next()
            .ok_or_else(|| usage(format!("{flag} needs a value")))
    }

    fn rest(&mut self) -> Vec<String> {
        let rest = self.args[self.index..].to_vec();
        self.index = self.args.len();
        rest
    }
}

pub fn parse(args: &[String]) -> Result<Invocation, UsageError> {
    let (global, index) = parse_global(args)?;
    let mut cursor = Cursor { args, index };
    let verb = match cursor.next() {
        None => return Err(usage("missing verb")),
        Some("help" | "--help" | "-h") => Verb::Help,
        Some("version" | "--version" | "-V") => Verb::Version,
        Some("engines") => Verb::Engines,
        Some("plugins") => {
            let json = cursor.peek() == Some("--json");
            if json {
                cursor.next();
            }
            Verb::Plugins { json }
        }
        Some("config") => Verb::Config {
            view: match cursor.next() {
                None => ConfigView::Effective,
                Some("--defaults") => ConfigView::Defaults,
                Some("--path") => ConfigView::Path,
                Some("--minimize") => ConfigView::Minimize,
                Some(other) => {
                    return Err(usage(format!(
                        "config takes --defaults, --path or --minimize, got {other:?}"
                    )));
                }
            },
        },
        Some("update") => Verb::Update {
            arguments: cursor.rest(),
        },
        Some("create") => parse_create(&mut cursor)?,
        Some("fork") => parse_fork(&mut cursor)?,
        Some("process") => Verb::Process(cursor.rest()),
        Some("ls") => parse_ls(&mut cursor)?,
        Some("show") => Verb::Show {
            target: target(&mut cursor, "show")?,
        },
        Some("rename") => {
            let target = target(&mut cursor, "rename")?;
            let name = cursor
                .next()
                .ok_or_else(|| usage("rename needs a new name"))?
                .to_owned();
            Verb::Rename { target, name }
        }
        Some("tag") => {
            let target = target(&mut cursor, "tag")?;
            Verb::Tag {
                target,
                tags: cursor.rest(),
            }
        }
        Some("send") => {
            let mut via = None;
            let mut from_agent = None;
            let mut no_wait = false;
            loop {
                match cursor.peek() {
                    Some("--via") => {
                        cursor.next();
                        if from_agent.is_some() {
                            return Err(usage("send: --via and --from-agent cannot both be given"));
                        }
                        via = Some(via_name(cursor.value("--via")?)?);
                    }
                    Some("--from-agent") => {
                        cursor.next();
                        if via.is_some() {
                            return Err(usage("send: --via and --from-agent cannot both be given"));
                        }
                        from_agent = Some(via_name(cursor.value("--from-agent")?)?);
                    }
                    Some("--no-wait") => {
                        cursor.next();
                        no_wait = true;
                    }
                    _ => break,
                }
            }
            let target = target(&mut cursor, "send")?;
            if cursor.peek() == Some("--") {
                cursor.next();
            }
            let words = cursor.rest();
            if words.is_empty() {
                return Err(usage("send needs the message text"));
            }
            Verb::Send {
                target,
                text: words.join(" "),
                via,
                from_agent,
                no_wait,
            }
        }
        Some("where") => Verb::Where {
            target: target(&mut cursor, "where")?,
        },
        Some("attach") => Verb::Attach {
            target: target(&mut cursor, "attach")?,
        },
        Some("stop") => Verb::Stop {
            target: target(&mut cursor, "stop")?,
        },
        Some("interrupt") => Verb::Interrupt {
            target: target(&mut cursor, "interrupt")?,
        },
        Some("respawn") => Verb::Respawn {
            target: target(&mut cursor, "respawn")?,
        },
        Some("gc") => parse_gc(&mut cursor)?,
        Some("harness") => match cursor.next() {
            Some("ls") => parse_harness_ls(&mut cursor)?,
            Some("show") => parse_harness_show(&mut cursor)?,
            Some("path") => Verb::HarnessPath {
                name: cursor
                    .next()
                    .map(str::to_owned)
                    .ok_or_else(|| usage("harness path needs a definition name"))?,
            },
            Some("new") => parse_harness_new(&mut cursor)?,
            Some("ui") => parse_harness_ui(&mut cursor)?,
            Some("check") => parse_check(&mut cursor)?,
            other => {
                return Err(usage(format!(
                    "harness takes ls, show, path, new, ui or check, got {}",
                    other.map_or("nothing".to_owned(), |text| format!("{text:?}"))
                )));
            }
        },
        Some(other) => Verb::Plugin {
            name: other.to_owned(),
            argv: cursor.rest(),
        },
    };
    if let Some(extra) = cursor.peek() {
        return Err(usage(format!("unexpected argument {extra:?}")));
    }
    Ok(Invocation { global, verb })
}

fn target(cursor: &mut Cursor<'_>, verb: &str) -> Result<String, UsageError> {
    cursor
        .next()
        .map(str::to_owned)
        .ok_or_else(|| usage(format!("{verb} needs a session id or name")))
}

/// `harness ls [agents|roles|skills|mcp|tools] [--origin]`.
fn parse_harness_ls(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut kind = None;
    let mut origin = false;
    while let Some(word) = cursor.next() {
        match word {
            "--origin" => origin = true,
            other if other.starts_with('-') => {
                return Err(usage(format!("harness ls: unexpected flag {other:?}")));
            }
            other => {
                if kind.is_some() {
                    return Err(usage(format!("harness ls: unexpected argument {other:?}")));
                }
                kind = Some(
                    HarnessKind::ALL
                        .into_iter()
                        .chain([HarnessKind::Tools])
                        .find(|candidate| candidate.as_str() == other)
                        .ok_or_else(|| {
                            usage(format!(
                                "harness ls lists agents, roles, skills, mcp or tools, got {other:?}"
                            ))
                        })?,
                );
            }
        }
    }
    Ok(Verb::HarnessList { kind, origin })
}

/// `harness new agent NAME [--from BASE] [--project] [--force]`.
fn parse_harness_new(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    match cursor.next() {
        Some("agent") => {}
        Some(other) => return Err(usage(format!("harness new supports `agent`, got {other:?}"))),
        None => return Err(usage("harness new needs `agent <name>`")),
    }
    let mut name = None;
    let mut from = None;
    let mut project = false;
    let mut force = false;
    while let Some(word) = cursor.next() {
        match word {
            "--from" => from = Some(cursor.value(word)?.to_owned()),
            "--project" => project = true,
            "--force" => force = true,
            other if other.starts_with('-') => {
                return Err(usage(format!("harness new agent: unexpected flag {other:?}")));
            }
            other => {
                if name.is_some() {
                    return Err(usage(format!(
                        "harness new agent: unexpected argument {other:?}"
                    )));
                }
                name = Some(other.to_owned());
            }
        }
    }
    Ok(Verb::HarnessNewAgent {
        name: name.ok_or_else(|| usage("harness new agent needs a name"))?,
        from,
        project,
        force,
    })
}

/// `harness ui [--project] [--no-nvim]`.
fn parse_harness_ui(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut project = false;
    let mut no_nvim = false;
    while let Some(word) = cursor.next() {
        match word {
            "--project" => project = true,
            "--no-nvim" => no_nvim = true,
            other => return Err(usage(format!("harness ui: unexpected argument {other:?}"))),
        }
    }
    Ok(Verb::HarnessUi { project, no_nvim })
}

/// `harness show NAME [--resolved] [--role R]... [--skill S]... [--tool T]... [--no-tool T]... [--mcp M]... [--json]`.
fn parse_harness_show(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut request = tx_harness::cli::ShowRequest::default();
    let mut name: Option<String> = None;
    while let Some(word) = cursor.next() {
        match word {
            "--resolved" => request.resolved = true,
            "--json" => request.json = true,
            "--role" => request.roles.push(cursor.value(word)?.to_owned()),
            "--skill" => request.skills.push(cursor.value(word)?.to_owned()),
            "--tool" => request.tools.push(cursor.value(word)?.to_owned()),
            "--no-tool" => request
                .disallowed_tools
                .push(cursor.value(word)?.to_owned()),
            "--mcp" => request.mcp_servers.push(cursor.value(word)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(usage(format!("harness show: unexpected flag {other:?}")));
            }
            other => {
                if name.is_some() {
                    return Err(usage(format!(
                        "harness show: unexpected argument {other:?}"
                    )));
                }
                name = Some(other.to_owned());
            }
        }
    }
    request.name = name.ok_or_else(|| usage("harness show needs a definition name"))?;
    Ok(Verb::HarnessShow(Box::new(request)))
}

/// `harness check [--engine E | --plugins] [NAME]...`.
fn parse_check(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut engine = None;
    let mut plugins = false;
    loop {
        match cursor.peek() {
            Some("--engine") => {
                cursor.next();
                engine = Some(engine_kind(cursor.value("--engine")?)?);
            }
            Some("--plugins") => {
                cursor.next();
                plugins = true;
            }
            _ => break,
        }
    }
    if plugins && engine.is_some() {
        return Err(usage("--plugins takes no --engine"));
    }
    Ok(Verb::HarnessCheck {
        engine,
        plugins,
        names: cursor.rest(),
    })
}

fn parse_create(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let name = cursor
        .next()
        .filter(|arg| !arg.starts_with("--"))
        .ok_or_else(|| usage("create needs a session name"))?
        .to_owned();
    let mut cwd: Option<PathBuf> = None;
    let mut parent = None;
    let mut tags = Vec::new();
    let mut env = Vec::new();
    let mut engine: Option<EngineKind> = None;
    let mut roles = Vec::new();
    let mut options = Vec::new();
    let mut prompt = None;
    let mut agent = None;
    let mut extras = crate::DefinitionChoice::default();
    let mut engine_args = Vec::new();
    while let Some(flag) = cursor.next() {
        match flag {
            "--cwd" => cwd = Some(cursor.value(flag)?.into()),
            "--agent" => agent = Some(cursor.value(flag)?.to_owned()),
            "--skill" => extras.skills.push(cursor.value(flag)?.to_owned()),
            "--mcp" => extras.mcp_servers.push(cursor.value(flag)?.to_owned()),
            "--tool" => extras.tools.push(cursor.value(flag)?.to_owned()),
            "--no-tool" => extras.disallowed_tools.push(cursor.value(flag)?.to_owned()),
            "--parent" => parent = Some(cursor.value(flag)?.to_owned()),
            "--tag" => tags.push(cursor.value(flag)?.to_owned()),
            "--env" => env.push(env_pair(cursor.value(flag)?)?),
            "--engine" => engine = Some(engine_kind(cursor.value(flag)?)?),
            "--role" => roles.push(cursor.value(flag)?.to_owned()),
            "--model" => options.push(option_value("model", flag, cursor.value(flag)?)?),
            "--effort" => options.push(option_value("effort", flag, cursor.value(flag)?)?),
            "--option" => options.push(option_pair(cursor.value(flag)?)?),
            "--prompt" => prompt = Some(cursor.value(flag)?.to_owned()),
            "--engine-args" => engine_args.extend(engine_args_words(cursor.value(flag)?)?),
            other => return Err(usage(format!("create: unexpected argument {other:?}"))),
        }
    }
    let cwd = cwd.ok_or_else(|| usage("create needs --cwd DIR"))?;
    let prompt = prompt.ok_or_else(|| usage("create needs --prompt T"))?;
    let definition = match agent {
        Some(agent) => Some(Box::new(crate::DefinitionChoice { agent, ..extras })),
        None if extras == crate::DefinitionChoice::default() => None,
        None => {
            return Err(usage(
                "--skill, --mcp, --tool and --no-tool extend an --agent",
            ));
        }
    };
    Ok(Verb::Create {
        name,
        cwd,
        parent,
        tags,
        env,
        engine,
        roles,
        definition,
        options,
        engine_args,
        prompt,
    })
}

fn parse_fork(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let source = cursor
        .next()
        .filter(|arg| !arg.starts_with("--"))
        .ok_or_else(|| usage("fork needs a source session id or name"))?
        .to_owned();
    let mut name = None;
    let mut prompt = None;
    let mut tags = Vec::new();
    let mut options = Vec::new();
    let mut engine_args = Vec::new();
    while let Some(flag) = cursor.next() {
        match flag {
            "--name" => name = Some(cursor.value(flag)?.to_owned()),
            "--prompt" => prompt = Some(cursor.value(flag)?.to_owned()),
            "--tag" => tags.push(cursor.value(flag)?.to_owned()),
            "--model" => options.push(option_value("model", flag, cursor.value(flag)?)?),
            "--effort" => options.push(option_value("effort", flag, cursor.value(flag)?)?),
            "--option" => options.push(option_pair(cursor.value(flag)?)?),
            "--engine-args" => engine_args.extend(engine_args_words(cursor.value(flag)?)?),
            other => return Err(usage(format!("fork: unexpected argument {other:?}"))),
        }
    }
    let prompt = prompt.ok_or_else(|| usage("fork needs --prompt T"))?;
    Ok(Verb::Fork {
        source,
        name,
        prompt,
        tags,
        options,
        engine_args,
    })
}

fn parse_ls(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut parent = None;
    let mut tag = None;
    let mut ended = false;
    let mut all = false;
    let mut json = false;
    while let Some(flag) = cursor.next() {
        match flag {
            "--parent" => parent = Some(cursor.value(flag)?.to_owned()),
            "--tag" => tag = Some(cursor.value(flag)?.to_owned()),
            "--running" => ended = false,
            "--ended" => ended = true,
            "--all" => all = true,
            "--json" => json = true,
            other => return Err(usage(format!("ls: unexpected argument {other:?}"))),
        }
    }
    Ok(Verb::Ls {
        parent,
        tag,
        ended,
        all,
        json,
    })
}

/// `gc` without `--older-than`: agents ended more than a day ago.
pub const GC_OLDER_THAN: Duration = Duration::from_secs(24 * 60 * 60);

fn parse_gc(cursor: &mut Cursor<'_>) -> Result<Verb, UsageError> {
    let mut older_than = GC_OLDER_THAN;
    let mut dry_run = false;
    let mut prune_worktrees = false;
    while let Some(flag) = cursor.next() {
        match flag {
            "--older-than" => {
                let raw = cursor.value(flag)?;
                let minutes = crate::cli::gc::parse_duration_minutes(raw).ok_or_else(|| {
                    usage(format!(
                        "--older-than takes a duration such as 30m, 2h or 1d, got {raw:?}"
                    ))
                })?;
                older_than = Duration::from_secs_f64(minutes * 60.0);
            }
            "--dry-run" => dry_run = true,
            "--prune-worktrees" => prune_worktrees = true,
            other => return Err(usage(format!("gc: unexpected argument {other:?}"))),
        }
    }
    Ok(Verb::Gc {
        older_than,
        dry_run,
        prune_worktrees,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse_str(line: &str) -> Result<Invocation, UsageError> {
        parse(
            &line
                .split(' ')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn config_flag_and_unknown_verbs_go_to_plugins() {
        let invocation = parse_str("--config p.yaml frob a b").unwrap();
        assert_eq!(
            invocation.global.config,
            Some(Path::new("p.yaml").to_owned())
        );
        assert_eq!(
            invocation.verb,
            Verb::Plugin {
                name: "frob".into(),
                argv: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(
            parse_str("plugins").unwrap().verb,
            Verb::Plugins { json: false }
        );
        assert_eq!(
            parse_str("plugins --json").unwrap().verb,
            Verb::Plugins { json: true }
        );
        for bad in ["plugins --yaml", "plugins --json x", "plugins x"] {
            assert!(
                parse_str(bad)
                    .unwrap_err()
                    .0
                    .contains("unexpected argument"),
                "{bad}"
            );
        }
    }

    #[test]
    fn every_directory_has_a_flag() {
        let inv = parse_str(
            "--config-dir /c --data-dir /d --state-dir /s --cache-dir /k --run-dir /r ls",
        )
        .unwrap();
        assert_eq!(inv.global.config_dir.as_deref(), Some(Path::new("/c")));
        assert_eq!(inv.global.data_dir.as_deref(), Some(Path::new("/d")));
        assert_eq!(inv.global.state_dir.as_deref(), Some(Path::new("/s")));
        assert_eq!(inv.global.cache_dir.as_deref(), Some(Path::new("/k")));
        assert_eq!(inv.global.run_dir.as_deref(), Some(Path::new("/r")));
    }

    #[test]
    fn global_options_in_any_order() {
        let inv = parse_str("--state-dir /s --socket /k.sock --profile-dir /p1 --profile-dir /p2 --skill-dir /sk --env A=1 --env B=x=y ls").unwrap();
        assert_eq!(inv.global.state_dir.as_deref(), Some(Path::new("/s")));
        assert_eq!(inv.global.socket.as_deref(), Some(Path::new("/k.sock")));
        assert_eq!(
            inv.global.profile_dirs,
            [PathBuf::from("/p1"), PathBuf::from("/p2")]
        );
        assert_eq!(inv.global.skill_dirs, [PathBuf::from("/sk")]);
        assert_eq!(
            inv.global.env,
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned())
            ]
        );
        assert!(matches!(inv.verb, Verb::Ls { .. }));
        let inv = parse_str("--plugin-dir /shipped --plugin-dir /mine ls").unwrap();
        assert_eq!(
            inv.global.plugin_dirs,
            [PathBuf::from("/shipped"), PathBuf::from("/mine")]
        );
        let inv = parse_str("ls").unwrap();
        assert!(inv.global.state_dir.is_none() && inv.global.env.is_empty());
        assert!(inv.global.plugin_dirs.is_empty());
    }

    #[test]
    fn create_agent() {
        let inv = parse_str("create w1 --cwd /w --engine claude --role dev --role ops --model opus --effort xhigh --option model=sonnet --option thinking=on --prompt go --parent p-1 --tag a --tag b --env K=V").unwrap();
        let Verb::Create {
            name,
            cwd,
            parent,
            tags,
            env,
            engine,
            roles,
            definition,
            options,
            engine_args,
            prompt,
        } = inv.verb
        else {
            panic!()
        };
        assert_eq!(engine_args, Vec::<String>::new());
        assert_eq!(definition, None);
        assert_eq!(name, "w1");
        assert_eq!(cwd, Path::new("/w"));
        assert_eq!(parent.as_deref(), Some("p-1"));
        assert_eq!(tags, ["a", "b"]);
        assert_eq!(env, [("K".to_owned(), "V".to_owned())]);
        assert_eq!(engine, Some(EngineKind::CLAUDE));
        assert_eq!(roles, ["dev", "ops"]);
        assert_eq!(
            options,
            [
                ("model".to_owned(), "opus".to_owned()),
                ("effort".to_owned(), "xhigh".to_owned()),
                ("model".to_owned(), "sonnet".to_owned()),
                ("thinking".to_owned(), "on".to_owned()),
            ]
        );
        assert_eq!(prompt, "go");
    }

    #[test]
    fn create_splits_engine_args_like_a_shell() {
        let argv = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let create = |engine_args: &str| {
            parse(&argv(&[
                "create",
                "w",
                "--cwd",
                "/w",
                "--engine-args",
                engine_args,
                "--prompt",
                "go",
            ]))
        };
        let Verb::Create {
            engine_args,
            prompt,
            ..
        } = create(r#"--chrome -c "a b""#).unwrap().verb
        else {
            panic!()
        };
        assert_eq!(prompt, "go");
        assert_eq!(engine_args, ["--chrome", "-c", "a b"]);
        let error = create(r#"-c "a"#).unwrap_err();
        assert!(error.0.contains("unbalanced quotes"), "{error}");
        let error = parse_str("create w --cwd /w --prompt go --engine-args").unwrap_err();
        assert!(error.0.contains("--engine-args needs a value"), "{error}");
    }

    #[test]
    fn create_with_an_agent_definition_and_extras() {
        let Verb::Create { definition, .. } = parse_str(
            "create w --cwd /w --prompt go --agent pm --skill s1 --mcp probe --tool WebFetch --skill s2 --no-tool Agent",
        )
        .unwrap()
        .verb
        else {
            panic!()
        };
        assert_eq!(
            definition,
            Some(Box::new(crate::DefinitionChoice {
                agent: "pm".into(),
                skills: vec!["s1".into(), "s2".into()],
                mcp_servers: vec!["probe".into()],
                tools: vec!["WebFetch".into()],
                disallowed_tools: vec!["Agent".into()],
            }))
        );
        assert_eq!(
            parse_str("create w --cwd /w --prompt go --skill s")
                .unwrap_err()
                .0,
            "--skill, --mcp, --tool and --no-tool extend an --agent"
        );
    }

    #[test]
    fn create_without_engine_or_roles_leaves_them_to_the_config_file() {
        let Verb::Create { engine, roles, .. } =
            parse_str("create w --cwd /w --prompt go").unwrap().verb
        else {
            panic!()
        };
        assert_eq!(engine, None);
        assert!(roles.is_empty());
    }

    #[test]
    fn empty_model_and_effort_values_are_a_misuse() {
        for (flag, needle) in [
            ("--effort", "--effort needs a non-empty value"),
            ("--model", "--model needs a non-empty value"),
        ] {
            let args: Vec<String> = ["create", "n", "--cwd", "/w", "--engine", "claude", flag, ""]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let error = parse(&args).unwrap_err();
            assert!(error.0.contains(needle), "{flag}: {error}");
        }
    }

    #[test]
    fn fork() {
        assert_eq!(
            parse_str("fork src --prompt go").unwrap().verb,
            Verb::Fork {
                source: "src".into(),
                name: None,
                prompt: "go".into(),
                tags: vec![],
                options: vec![],
                engine_args: vec![],
            }
        );
        assert_eq!(
            parse_str(
                "fork src --name twig --tag a --prompt go --tag b --model m --option k=v --effort low"
            )
            .unwrap()
            .verb,
            Verb::Fork {
                source: "src".into(),
                name: Some("twig".into()),
                prompt: "go".into(),
                tags: vec!["a".into(), "b".into()],
                options: vec![
                    ("model".into(), "m".into()),
                    ("k".into(), "v".into()),
                    ("effort".into(), "low".into()),
                ],
                engine_args: vec![],
            }
        );
        let Verb::Fork { engine_args, .. } =
            parse_str("fork src --prompt go --engine-args --chrome")
                .unwrap()
                .verb
        else {
            panic!()
        };
        assert_eq!(engine_args, ["--chrome"]);
        for (line, needle) in [
            ("fork", "source"),
            ("fork --prompt go", "source"),
            ("fork src", "--prompt"),
            ("fork src --name n", "--prompt"),
            ("fork src --prompt", "--prompt needs a value"),
            ("fork src --prompt go --cwd /w", "--cwd"),
            ("fork src --prompt go --option novalue", "KEY=VALUE"),
            ("fork src --prompt go --model", "--model needs a value"),
            ("fork src extra --prompt go", "extra"),
        ] {
            let error = parse_str(line).unwrap_err();
            assert!(error.0.contains(needle), "{line}: {error}");
        }
    }

    #[test]
    fn create_usage_errors() {
        for (line, needle) in [
            ("create", "name"),
            ("create n", "--cwd"),
            ("create n --cwd /w", "--prompt"),
            (
                "create n --cwd /w --engine claude --option model",
                "KEY=VALUE",
            ),
            ("create n --cwd /w --engine claude --option =x", "bare name"),
            (
                "create n --cwd /w --engine claude --option a.b=x",
                "bare name",
            ),
            (
                "create n --cwd /w --engine claude --option model=",
                "needs a non-empty value",
            ),
            (
                "create n --cwd /w --engine claude --role",
                "--role needs a value",
            ),
            (
                "create n --cwd /w --engine claude --prompt go --resume x",
                "--resume",
            ),
            (
                "create n --cwd /w --engine claude --model m",
                "create needs --prompt T",
            ),
            ("create n --cwd /w --bogus --engine claude", "--bogus"),
            ("create n extra --cwd /w --engine claude", "extra"),
        ] {
            let error = parse_str(line).unwrap_err();
            assert!(error.0.contains(needle), "{line}: {error}");
        }
    }

    #[test]
    fn other_verbs() {
        assert_eq!(
            parse_str("ls --parent p --tag t --ended").unwrap().verb,
            Verb::Ls {
                parent: Some("p".into()),
                tag: Some("t".into()),
                ended: true,
                all: false,
                json: false
            }
        );
        assert_eq!(
            parse_str("ls --all --json").unwrap().verb,
            Verb::Ls {
                parent: None,
                tag: None,
                ended: false,
                all: true,
                json: true
            }
        );
        assert!(matches!(
            parse_str("ls --running").unwrap().verb,
            Verb::Ls {
                ended: false,
                json: false,
                ..
            }
        ));
        assert!(matches!(
            parse_str("ls").unwrap().verb,
            Verb::Ls { ended: false, .. }
        ));
        assert!(parse_str("ls --archived").is_err());
        assert!(matches!(
            parse_str("ls --json").unwrap().verb,
            Verb::Ls {
                ended: false,
                json: true,
                ..
            }
        ));
        assert!(matches!(
            parse_str("ls --json --ended").unwrap().verb,
            Verb::Ls {
                ended: true,
                json: true,
                ..
            }
        ));
        assert!(parse_str("ls --lifecycle running").is_err());
        assert_eq!(
            parse_str("show x").unwrap().verb,
            Verb::Show { target: "x".into() }
        );
        assert_eq!(
            parse_str("rename x y").unwrap().verb,
            Verb::Rename {
                target: "x".into(),
                name: "y".into()
            }
        );
        assert_eq!(
            parse_str("tag x").unwrap().verb,
            Verb::Tag {
                target: "x".into(),
                tags: vec![]
            }
        );
        assert_eq!(
            parse_str("tag x a b").unwrap().verb,
            Verb::Tag {
                target: "x".into(),
                tags: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(
            parse_str("send x hello big world").unwrap().verb,
            Verb::Send {
                target: "x".into(),
                text: "hello big world".into(),
                via: None,
                from_agent: None,
                no_wait: false,
            }
        );
        assert_eq!(
            parse_str("send x -- --flag").unwrap().verb,
            Verb::Send {
                target: "x".into(),
                text: "--flag".into(),
                via: None,
                from_agent: None,
                no_wait: false,
            }
        );
        assert_eq!(
            parse_str("send --via plan.md x hi").unwrap().verb,
            Verb::Send {
                target: "x".into(),
                text: "hi".into(),
                via: Some("plan.md".into()),
                from_agent: None,
                no_wait: false,
            }
        );
        assert_eq!(
            parse_str("send --from-agent worker-1 x hi").unwrap().verb,
            Verb::Send {
                target: "x".into(),
                text: "hi".into(),
                via: None,
                from_agent: Some("worker-1".into()),
                no_wait: false,
            }
        );
        assert_eq!(
            parse_str("send --no-wait --from-agent worker-1 x hi")
                .unwrap()
                .verb,
            Verb::Send {
                target: "x".into(),
                text: "hi".into(),
                via: None,
                from_agent: Some("worker-1".into()),
                no_wait: true,
            }
        );
        assert_eq!(
            parse_str("send x --via plan.md").unwrap().verb,
            Verb::Send {
                target: "x".into(),
                text: "--via plan.md".into(),
                via: None,
                from_agent: None,
                no_wait: false,
            }
        );
        assert!(parse_str("send --via").unwrap_err().0.contains("--via"));
        for bad in ["", "a\"b", "<x>", "a&b", "a\nb"] {
            let args = vec![
                "send".to_owned(),
                "--via".to_owned(),
                bad.to_owned(),
                "x".to_owned(),
                "hi".to_owned(),
            ];
            assert!(parse(&args).unwrap_err().0.contains("--via"), "{bad:?}");
        }
        assert_eq!(
            parse_str("where x").unwrap().verb,
            Verb::Where { target: "x".into() }
        );
        assert_eq!(
            parse_str("attach x").unwrap().verb,
            Verb::Attach { target: "x".into() }
        );
        assert_eq!(
            parse_str("stop x").unwrap().verb,
            Verb::Stop { target: "x".into() }
        );
        assert_eq!(
            parse_str("interrupt x").unwrap().verb,
            Verb::Interrupt { target: "x".into() }
        );
        assert_eq!(
            parse_str("respawn x").unwrap().verb,
            Verb::Respawn { target: "x".into() }
        );
        assert_eq!(
            parse_str("gc").unwrap().verb,
            Verb::Gc {
                older_than: GC_OLDER_THAN,
                dry_run: false,
                prune_worktrees: false,
            }
        );
        assert_eq!(
            parse_str("gc --older-than 2h --dry-run --prune-worktrees")
                .unwrap()
                .verb,
            Verb::Gc {
                older_than: Duration::from_secs(2 * 60 * 60),
                dry_run: true,
                prune_worktrees: true,
            }
        );
        for bad in [
            "gc --older-than",
            "gc --older-than soon",
            "gc --older-than 0",
            "gc x",
        ] {
            assert!(parse_str(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_str("engines").unwrap().verb, Verb::Engines);
        assert_eq!(
            parse_str("update").unwrap().verb,
            Verb::Update { arguments: vec![] }
        );
        // `update` reads its own arguments.
        assert_eq!(
            parse_str("update --bundles b now").unwrap().verb,
            Verb::Update {
                arguments: vec!["--bundles".into(), "b".into(), "now".into()]
            }
        );
        assert_eq!(
            parse_str("harness check pm linear").unwrap().verb,
            Verb::HarnessCheck {
                engine: None,
                plugins: false,
                names: vec!["pm".into(), "linear".into()]
            }
        );
        assert_eq!(
            parse_str("harness check --engine codex pm").unwrap().verb,
            Verb::HarnessCheck {
                engine: Some(EngineKind::CODEX),
                plugins: false,
                names: vec!["pm".into()]
            }
        );
        assert_eq!(
            parse_str("harness check --plugins mockup nope")
                .unwrap()
                .verb,
            Verb::HarnessCheck {
                engine: None,
                plugins: true,
                names: vec!["mockup".into(), "nope".into()]
            }
        );
        assert_eq!(
            parse_str("harness check --plugins").unwrap().verb,
            Verb::HarnessCheck {
                engine: None,
                plugins: true,
                names: vec![]
            }
        );
        for bad in [
            "harness check --plugins --engine claude",
            "harness check --engine claude --plugins",
        ] {
            assert_eq!(
                parse_str(bad).unwrap_err().0,
                "--plugins takes no --engine",
                "{bad}"
            );
        }
        assert_eq!(
            parse_str("harness ls mcp").unwrap().verb,
            Verb::HarnessList {
                kind: Some(HarnessKind::Mcp),
                origin: false,
            }
        );
        assert_eq!(
            parse_str("harness ls --origin").unwrap().verb,
            Verb::HarnessList {
                kind: None,
                origin: true,
            }
        );
        assert_eq!(
            parse_str("harness ls").unwrap().verb,
            Verb::HarnessList {
                kind: None,
                origin: false,
            }
        );
        assert_eq!(
            parse_str("harness ls roles").unwrap().verb,
            Verb::HarnessList {
                kind: Some(HarnessKind::Roles),
                origin: false,
            }
        );
        assert_eq!(
            parse_str("harness path developer").unwrap().verb,
            Verb::HarnessPath {
                name: "developer".into(),
            }
        );
        assert_eq!(
            parse_str("harness new agent researcher --from developer --project --force")
                .unwrap()
                .verb,
            Verb::HarnessNewAgent {
                name: "researcher".into(),
                from: Some("developer".into()),
                project: true,
                force: true,
            }
        );
        assert_eq!(
            parse_str("harness ui --project").unwrap().verb,
            Verb::HarnessUi {
                project: true,
                no_nvim: false,
            }
        );
        assert_eq!(
            parse_str("harness ui --no-nvim").unwrap().verb,
            Verb::HarnessUi {
                project: false,
                no_nvim: true,
            }
        );
        assert!(parse_str("harness ls bogus").is_err());
        assert_eq!(
            parse_str("harness show developer --resolved --json")
                .unwrap()
                .verb,
            Verb::HarnessShow(Box::new(tx_harness::cli::ShowRequest {
                name: "developer".into(),
                resolved: true,
                json: true,
                ..tx_harness::cli::ShowRequest::default()
            }))
        );
        assert!(
            parse_str("harness")
                .unwrap_err()
                .0
                .contains("ls, show, path, new, ui or check")
        );
        assert!(
            parse_str("harness list")
                .unwrap_err()
                .0
                .contains("\"list\"")
        );
        assert!(matches!(
            parse_str("definitions").unwrap().verb,
            Verb::Plugin { ref name, .. } if name == "definitions"
        ));
        assert_eq!(parse_str("help").unwrap().verb, Verb::Help);
        assert_eq!(parse_str("--help").unwrap().verb, Verb::Help);
        assert_eq!(parse_str("").unwrap_err().0, "missing verb");
        // Unknown verbs parse as plugin candidates; dispatch rejects them (exit 2).
        assert!(
            matches!(parse_str("bogus").unwrap().verb, Verb::Plugin { ref name, .. } if name == "bogus")
        );
        assert!(parse_str("show").unwrap_err().0.contains("show"));
        assert!(parse_str("show a b").unwrap_err().0.contains("b"));
        assert!(parse_str("send x").unwrap_err().0.contains("text"));
        assert!(parse_str("rename x").unwrap_err().0.contains("name"));
        assert!(
            parse_str("--state-dir")
                .unwrap_err()
                .0
                .contains("--state-dir")
        );
        assert!(
            parse_str("--env NOEQ ls")
                .unwrap_err()
                .0
                .contains("KEY=VALUE")
        );
    }
}
