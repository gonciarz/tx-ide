//! `tx`: the thin CLI over the core. Exit 0 on success, 1 on a core error (`tx: <error>` on
//! stderr), 2 on misuse (the usage line on stderr). `attach` replaces the process with tmux.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use crate::cli::args::{self, HarnessKind, Invocation, Verb};
use crate::cli::config_view;
use crate::cli::harness::Engines;
use crate::host::args::{Global, UsageError};
use crate::host::user_config::ConfigError;
use crate::plugin::external::TRACE_VERB;
use crate::plugin::{Index, MANIFEST_FILE};
use crate::program::on_path;
use crate::{
    Agent, AgentId, CoreError, CreateOptions, ForkOptions, ListFilter, LlmEngineState,
    PluginStatus, SendOptions, Sender, TxCore, WaitingOn, state_display,
};

use crate::cli::plugins::warn_if_shipped_differ;
use crate::host::setup::{Failure, Installation, config_file, core_config, load_config};

pub fn tx() -> ExitCode {
    // First thing: the plugin programs and the sessions this run starts are told which `tx`
    // this is.
    if let Ok(exe) = std::env::current_exe() {
        crate::sdk::set_tx_bin(exe);
    }
    let args: Result<Vec<String>, UsageError> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|bad| UsageError(format!("argument is not UTF-8: {bad:?}")))
        })
        .collect();
    let invocation = match args.and_then(|args| args::parse(&args)) {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("tx: {error}\n{}", args::USAGE);
            return ExitCode::from(2);
        }
    };
    match run(invocation) {
        Ok(code) => code,
        Err(Failure::Usage(error)) => {
            eprintln!("tx: {error}\n{}", args::USAGE);
            ExitCode::from(2)
        }
        Err(Failure::Config(error)) => {
            eprintln!("tx: {error}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("tx: {error}");
            ExitCode::from(1)
        }
    }
}

/// Who `send` speaks as. Inside tx's tmux server (`$TMUX` names its socket): the agent whose
/// `$TX_SESSION_ID` `create_agent` set, when core knows it; else the user from the view this
/// pane belongs to. Otherwise a remote peer agent when `--from-agent` is given, else the user
/// from `--via` when given.
fn sender_from_env(
    core: &TxCore,
    via: Option<String>,
    from_agent: Option<String>,
) -> Result<Sender, CoreError> {
    let inside = std::env::var("TMUX")
        .ok()
        .and_then(|value| value.split(',').next().map(str::to_owned))
        .is_some_and(|socket| !socket.is_empty() && Path::new(&socket) == core.socket_path());
    if !inside {
        if let Some(name) = from_agent {
            return Ok(Sender::RemoteAgent { name });
        }
        return Ok(Sender::User { via });
    }
    if let Some(id) = std::env::var("TX_SESSION_ID")
        .ok()
        .and_then(|id| id.parse::<AgentId>().ok())
    {
        match core.get_agent(&id) {
            Ok(_) => return Ok(Sender::Agent { id }),
            Err(CoreError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    if let Some(name) = from_agent {
        return Ok(Sender::RemoteAgent { name });
    }
    let view = std::env::var("TMUX_PANE")
        .ok()
        .and_then(|pane| core.view_of_pane(&pane));
    Ok(Sender::User { via: view.or(via) })
}

/// `tx help`: the built-in usage, the config file this run would read, then one line per verb
/// of an active plugin, by verb name. A `config.yaml` that cannot be read still gets the
/// built-in usage.
fn help(global: &Global) {
    print!("{}", args::USAGE);
    let Ok(config) = core_config(global) else {
        return;
    };
    println!(
        "Config file here: {}",
        config_file(global, &config).display()
    );
    let Ok(installation) = Installation::read_with(global, config) else {
        return;
    };
    warn_if_shipped_differ(&installation.index, &installation.config.directories);
    let verbs = &installation.activation.verbs;
    if !verbs.is_empty() {
        println!("\nplugin verbs:");
        for verb in verbs.values() {
            println!("  {}", verb.usage);
        }
    }
}

/// A verb that is not built in: an active plugin's, or unknown. `tx` becomes that plugin's
/// program: its standard streams, terminal, signals and exit code are the plugin's own, and
/// neither a plugin nor the core is set up here. When a verb belongs to a plugin that is in error
/// or disabled, that is reported directly without the usage text.
fn plugin_verb(global: &Global, name: &str, argv: &[String]) -> Result<ExitCode, Failure> {
    let installation = Installation::read(global)?;
    let Some(verb) = installation.activation.verbs.get(name) else {
        if let Some(message) = inactive_verb(&installation, name) {
            eprintln!("tx: {message}");
            return Ok(ExitCode::from(2));
        }
        return Err(Failure::Usage(UsageError(format!("unknown verb {name:?}"))));
    };
    // The internal `_…` verbs run from tmux hooks, where a warning is noise.
    if !name.starts_with('_') {
        crate::cli::update::warn_if_behind(&installation.config.directories);
        warn_if_shipped_differ(&installation.index, &installation.config.directories);
    }
    installation.cache();
    let error = installation
        .launcher(global, &verb.plugin)
        .command(TRACE_VERB, &verb.program, &verb.args)
        .args(argv)
        .exec();
    eprintln!("tx: {name}: cannot run {}: {error}", verb.program.display());
    Ok(ExitCode::from(1))
}

/// If `name` is declared by an installed plugin whose manifest loaded, but that plugin is in error
/// or disabled, the message naming the plugin and its state.
fn inactive_verb(installation: &Installation, name: &str) -> Option<String> {
    for state in &installation.activation.plugins {
        let Some(position) = state.installed else {
            continue;
        };
        let Ok(manifest) = &installation.index.plugins[position].manifest else {
            continue;
        };
        if !manifest.verbs.iter().any(|verb| verb.name == name) {
            continue;
        }
        return match &state.status {
            PluginStatus::Error(reason) => Some(format!(
                "verb {name:?} belongs to plugin {:?}, which is in error: {reason}",
                state.id
            )),
            PluginStatus::Disabled => Some(format!(
                "verb {name:?} belongs to plugin {:?}, which is disabled",
                state.id
            )),
            PluginStatus::Active | PluginStatus::Missing => None,
        };
    }
    None
}

/// `tx plugins [--json]`: every plugin and its status. The index and `config.yaml` say it all,
/// so no core is opened.
fn plugins(global: &Global, json: bool) -> Result<ExitCode, Failure> {
    let installation = Installation::read(global)?;
    crate::cli::update::warn_if_behind(&installation.config.directories);
    warn_if_shipped_differ(&installation.index, &installation.config.directories);
    installation.cache();
    let rows = crate::cli::plugins::rows(&installation);
    let mut out = std::io::stdout().lock();
    if json {
        let rows = rows.iter().map(|row| row.json()).collect();
        writeln!(out, "{}", serde_json::Value::Array(rows)).ok();
    } else {
        for row in rows {
            writeln!(out, "{}", row.line()).ok();
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `tx config [--defaults|--path|--minimize]`: the config as tx reads it. The config file, the
/// index and the manifests say it all, so no core is opened; only `--minimize` writes, and only
/// the user's file, after a backup. The merged view ends with a warning for each entry that looks
/// like a slip ([`crate::cli::check::config_warnings`]). A plugin in error, by its settings in
/// the file or by a manifest that does not read, is named on stderr and in the view, and the
/// exit code is 1.
fn config(global: &Global, view: args::ConfigView) -> Result<ExitCode, Failure> {
    let core = core_config(global)?;
    let path = config_file(global, &core);
    if view == args::ConfigView::Path {
        println!("{}", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    // What every other verb reads first: the file parses, and each plugin's settings are checked
    // against its manifest (refused ones are marked in error below).
    let installation = Installation::read_with(global, core)?;
    // A plugin whose manifest does not read is in error in both views, and the exit code says so.
    let unreadable = installation.index.unreadable();
    for (installed, reason) in &unreadable {
        let manifest = installed.directory.join(MANIFEST_FILE);
        eprintln!("tx: config: {}: {reason}", manifest.display());
    }
    if view == args::ConfigView::Defaults {
        print!("{}", config_view::defaults_text(&installation.index));
        return Ok(failed_if(!unreadable.is_empty()));
    }
    let user = config_view::read_user(&path).map_err(Failure::Config)?;
    let defaults = config_view::defaults_value(&installation.index);
    if view == args::ConfigView::Minimize {
        return minimize(&path, user, &defaults, &installation.config);
    }
    let mut errors: BTreeMap<&str, String> = unreadable
        .iter()
        .map(|(installed, reason)| (installed.id.as_str(), config_view::manifest_error(reason)))
        .collect();
    for (id, entry) in &installation.entries {
        if let Some(reason) = &entry.refused {
            eprintln!("tx: config: {}: plugins.{id}.{reason}", path.display());
            errors.insert(id, format!("config.yaml: plugins.{id}.{reason}"));
        }
    }
    let user_plugins = installation.index.user_plugin_ids();
    print!(
        "{}",
        config_view::effective_text(&defaults, user, &path, &errors, &user_plugins)
    );
    // After the text, where a terminal leaves them in sight.
    for warning in crate::cli::check::config_warnings(&installation, &path) {
        eprintln!("tx: config: {}: warning: {warning}", path.display());
    }
    Ok(failed_if(!errors.is_empty()))
}

/// Exit 1 when the command printed an error, 0 otherwise.
fn failed_if(failed: bool) -> ExitCode {
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// `tx config --minimize`: the user's file without the values equal to today's defaults, so what
/// tx does stays the same. The file before is kept beside it as `<file>.bak.<seconds>`, comments
/// and all. A value an older install wrote that today's default no longer is stays too, and is
/// named after the summary ([`config_view::seeded_lines`]): whether to follow tx there is the
/// user's call, unless the value names a role that is gone ([`missing_roles`]).
fn minimize(
    path: &Path,
    user: serde_json::Value,
    defaults: &serde_json::Value,
    config: &crate::CoreConfig,
) -> Result<ExitCode, Failure> {
    let before = config_view::count(&user);
    let minimized = config_view::minimized(user, defaults);
    let kept = config_view::count(&minimized);
    if kept == before {
        println!(
            "{}: none of its values repeats a default of tx's; nothing to drop",
            path.display()
        );
    } else {
        write_minimized(path, &minimized, before - kept, kept)?;
    }
    let breaks = missing_roles(config, &minimized);
    for line in config_view::seeded_lines(&minimized, defaults, &breaks) {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// What the `agent.roles` of a config file break, for [`config_view::seeded_lines`]: every
/// `tx create` without `--role` or `--agent` launches with them, and a role with no file under
/// the profile directories refuses the launch. An older install wrote `[COMMON, DEVELOPER]`
/// there, and `DEVELOPER` has since become an agent definition. Empty when every role resolves.
fn missing_roles(
    config: &crate::CoreConfig,
    file: &serde_json::Value,
) -> BTreeMap<&'static str, String> {
    let harness = config.harness(None);
    let missing: Vec<&str> = file["agent"]["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|role| !harness.has_role(role))
        .collect();
    if missing.is_empty() {
        return BTreeMap::new();
    }
    BTreeMap::from([(
        "agent.roles",
        format!("breaks tx create: there is no role {}", missing.join(", ")),
    )])
}

/// Replaces the user's file with `minimized` after a backup beside it, and says what went.
fn write_minimized(
    path: &Path,
    minimized: &serde_json::Value,
    dropped: usize,
    kept: usize,
) -> Result<(), Failure> {
    let failed = |error: std::io::Error| {
        Failure::Config(ConfigError(format!("{}: {error}", path.display())))
    };
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs();
    let mut backup = path.as_os_str().to_owned();
    backup.push(format!(".bak.{seconds}"));
    let backup = std::path::PathBuf::from(backup);
    std::fs::copy(path, &backup).map_err(failed)?;
    std::fs::write(path, config_view::minimized_text(minimized, &backup)).map_err(failed)?;
    println!(
        "{}: dropped {dropped} values equal to tx's defaults, kept {kept} that differ; the file \
         before is {}",
        path.display(),
        backup.display()
    );
    Ok(())
}

/// `tx harness check`: the harness, the plugins, or one of the two. Neither opens a core, and
/// nothing is written, the plugin index included.
fn harness_check(
    global: &Global,
    engine: Option<crate::EngineKind>,
    plugins_only: bool,
    names: &[String],
) -> Result<ExitCode, Failure> {
    let installation = crate::host::setup::Installation::read_with(global, core_config(global)?)?;
    let mut out = std::io::stdout().lock();
    let mut clean = true;
    let mut summary = None;
    if !plugins_only {
        let engines = Engines::read(global, &installation);
        // The engine asked about is named next to the active ones before anything is printed.
        if let Some(kind) = engine
            && !engines.all().contains_key(&kind)
        {
            let enabled: Vec<String> = engines.all().keys().map(ToString::to_string).collect();
            eprintln!(
                "tx: {} (enabled: {})",
                CoreError::EngineDisabled(kind),
                enabled.join(", ")
            );
            return Ok(ExitCode::from(1));
        }
        let config = &installation.config;
        let checked = crate::cli::harness::check(config, &engines, engine, names, &mut out)
            .map_err(Failure::Harness)?;
        clean = checked.clean;
        summary = Some(checked.summary);
    }
    let mut closing = summary.clone();
    if plugins_only || (engine.is_none() && names.is_empty()) {
        let ids = if plugins_only { names } else { &[] };
        if let Some(id) = crate::cli::check::unknown(&installation, ids) {
            eprintln!("tx harness check: no plugin {id:?}");
            return Ok(ExitCode::from(1));
        }
        let file = crate::host::setup::config_file(global, &installation.config);
        let report = crate::cli::check::plugins(&installation, &file, ids, &mut out)?;
        clean &= report.problems == 0;
        let loaded = format!("{} plugins", report.loaded);
        closing = Some(match summary {
            Some(summary) => format!("{summary}, {loaded}"),
            None => loaded,
        });
    }
    if clean && let Some(closing) = closing {
        writeln!(out, "ok: {closing}").ok();
    }
    Ok(if clean {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// `tx harness ls [KIND] [--origin]`. What the active engines add is read only for the kinds that
/// show it, agents and tools: those read `config.yaml`, which says which engines are active.
fn harness_ls(
    global: &Global,
    kind: Option<HarnessKind>,
    origin: bool,
) -> Result<ExitCode, Failure> {
    let config = core_config(global)?;
    let mut out = std::io::stdout().lock();
    match kind {
        Some(HarnessKind::Roles | HarnessKind::Skills | HarnessKind::Mcp) => {
            let installation = crate::host::setup::Installation::read_with(global, config)?;
            crate::cli::harness::list(&installation.config, kind, origin, &[], &mut out)
        }
        _ => {
            let installation = crate::host::setup::Installation::read_with(global, config)?;
            let engines = Engines::read(global, &installation);
            match kind {
                Some(HarnessKind::Tools) => {
                    crate::cli::tools::list(&installation.config, &engines, &mut out)
                }
                _ => crate::cli::harness::list(
                    &installation.config,
                    kind,
                    origin,
                    &engines.notes(),
                    &mut out,
                ),
            }
        }
    }
    .map_err(Failure::Harness)?;
    Ok(ExitCode::SUCCESS)
}

/// `tx harness path <name>`: print the winning file path for a harness definition.
fn harness_path(global: &Global, name: &str) -> Result<ExitCode, Failure> {
    let installation = crate::host::setup::Installation::read_with(global, core_config(global)?)?;
    let cwd = std::env::current_dir().ok();
    let harness = installation.config.harness(cwd.as_deref());
    let path = harness.path_of(name).map_err(Failure::Harness)?;
    println!("{}", path.display());
    Ok(ExitCode::SUCCESS)
}

/// `tx harness new agent <name> [--from BASE] [--project] [--force]`.
fn harness_new_agent(
    global: &Global,
    name: &str,
    from: Option<&str>,
    project: bool,
    force: bool,
) -> Result<ExitCode, Failure> {
    let installation = crate::host::setup::Installation::read_with(global, core_config(global)?)?;
    let cwd = std::env::current_dir().ok();
    let harness = installation.config.harness(cwd.as_deref());
    let writable_root = if project {
        project_harness_target(cwd.as_deref())?
    } else {
        installation.config.directories.user_harness_dir()
    };
    let written = tx_harness::edit::create_agent(&harness, &writable_root, name, from, force)
        .map_err(Failure::Harness)?;
    println!("{}", written.display());
    Ok(ExitCode::SUCCESS)
}

/// `tx harness ui [--project] [--no-nvim]`: launches the standalone `tx-harness ui` binary
/// pre-wired with `tx`'s layered roots, live Neovim preview (with `tx-ask.lua` loaded when inside
/// tmux), and engine tools discovery.
fn harness_ui(global: &Global, project: bool, no_nvim: bool) -> Result<ExitCode, Failure> {
    let installation = crate::host::setup::Installation::read_with(global, core_config(global)?)?;
    let cwd = std::env::current_dir().ok();
    let harness = installation.config.harness(cwd.as_deref());
    let writable_root = if project {
        project_harness_target(cwd.as_deref())?
    } else {
        installation.config.directories.user_harness_dir()
    };

    let binary = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("tx-harness")))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("tx-harness"));

    let mut command = Command::new(&binary);
    command.arg("ui");
    for root in harness.harness_roots() {
        command.arg("--root").arg(&root.path);
    }
    if project && !harness.harness_roots().iter().any(|root| root.path == writable_root) {
        command.arg("--root").arg(&writable_root);
    }
    command.arg("--writable").arg(&writable_root);

    let tx_exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "tx".to_owned());
    let tools_cmd = format!("'{}' harness ls tools", tx_exe.replace('\'', "'\\''"));
    command.arg("--tools-cmd").arg(tools_cmd);

    if !no_nvim && std::env::var_os("TMUX").is_some() {
        command.arg("--nvim");
        let nvim_runtime = installation.config.directories.data.join("nvim");
        let nvim_user_file = installation.config.directories.config.join("nvim/tx.lua");
        let startup = crate::host::nvim::startup(&nvim_runtime, &nvim_user_file);
        command.args(["--nvim-arg", "-c", "--nvim-arg", &startup]);
    }

    let status = command.status().map_err(|error| {
        Failure::Harness(tx_harness::HarnessError::new(
            &binary,
            None,
            format!("failed to launch `{}`: {error}", binary.display()),
        ))
    })?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

fn project_harness_target(cwd: Option<&Path>) -> Result<std::path::PathBuf, Failure> {
    let dir = cwd.ok_or_else(|| {
        Failure::Harness(tx_harness::HarnessError::new(
            Path::new(""),
            None,
            "cannot determine current working directory for --project",
        ))
    })?;
    // Walk up to the enclosing `.git` root if present, else use `cwd`.
    let mut cursor = dir;
    let base = loop {
        if cursor.join(".git").exists() {
            break cursor;
        }
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break dir,
        }
    };
    Ok(base.join(tx_harness::PROJECT_HARNESS_DIR))
}

/// `tx harness show <name> ...`.
fn harness_show(
    global: &Global,
    request: &tx_harness::cli::ShowRequest,
) -> Result<ExitCode, Failure> {
    let installation = crate::host::setup::Installation::read_with(global, core_config(global)?)?;
    let mut out = std::io::stdout().lock();
    crate::cli::harness::show(&installation.config, request, &mut out).map_err(Failure::Harness)?;
    Ok(ExitCode::SUCCESS)
}

fn run(invocation: Invocation) -> Result<ExitCode, Failure> {
    match &invocation.verb {
        Verb::Help => {
            help(&invocation.global);
            return Ok(ExitCode::SUCCESS);
        }
        Verb::Version => {
            let commit = crate::COMMIT.unwrap_or("unknown");
            println!("tx {} (commit {commit})", crate::VERSION);
            return Ok(ExitCode::SUCCESS);
        }
        // `update` runs its steps before anything opens the core.
        Verb::Update { arguments } => {
            return crate::cli::update::run(&invocation.global, arguments);
        }
        Verb::Plugin { name, argv } => return plugin_verb(&invocation.global, name, argv),
        Verb::Plugins { json } => return plugins(&invocation.global, *json),
        Verb::Config { view } => return config(&invocation.global, *view),
        _ => {}
    }
    let config = core_config(&invocation.global)?;
    crate::cli::update::warn_if_behind(&config.directories);
    // The harness is files under two roots: no core to open, nothing created. Neither
    // verb needs `config.yaml` for the warning: the index alone holds the shipped stamp.
    if matches!(
        invocation.verb,
        Verb::HarnessList { .. }
            | Verb::HarnessShow(_)
            | Verb::HarnessPath { .. }
            | Verb::HarnessNewAgent { .. }
            | Verb::HarnessUi { .. }
            | Verb::HarnessCheck { .. }
    ) {
        let index = Index::read(&config, crate::VERSION);
        warn_if_shipped_differ(&index, &config.directories);
    }
    match &invocation.verb {
        Verb::HarnessList { kind, origin } => {
            return harness_ls(&invocation.global, *kind, *origin);
        }
        Verb::HarnessShow(request) => {
            return harness_show(&invocation.global, request);
        }
        Verb::HarnessPath { name } => {
            return harness_path(&invocation.global, name);
        }
        Verb::HarnessNewAgent {
            name,
            from,
            project,
            force,
        } => {
            return harness_new_agent(
                &invocation.global,
                name,
                from.as_deref(),
                *project,
                *force,
            );
        }
        Verb::HarnessUi { project, no_nvim } => {
            return harness_ui(&invocation.global, *project, *no_nvim);
        }
        Verb::HarnessCheck {
            engine,
            plugins,
            names,
        } => return harness_check(&invocation.global, *engine, *plugins, names),
        _ => {}
    }
    let installation = Installation::read_with(&invocation.global, config)?;
    warn_if_shipped_differ(&installation.index, &installation.config.directories);
    let core = installation.open_hosted(&invocation.global, Vec::new())?;
    built_in(&core, invocation).or_else(|failure| match failure {
        // An engine kind nothing here provides is named next to the kinds that are provided.
        Failure::Core(error @ CoreError::EngineDisabled(_)) => {
            let enabled: Vec<String> = core
                .engine_kinds()
                .iter()
                .map(ToString::to_string)
                .collect();
            eprintln!("tx: {error} (enabled: {})", enabled.join(", "));
            Ok(ExitCode::from(1))
        }
        failure => Err(failure),
    })
}

/// A built-in verb that runs on the opened core.
fn built_in(core: &TxCore, invocation: Invocation) -> Result<ExitCode, Failure> {
    let mut out = std::io::stdout().lock();
    match invocation.verb {
        Verb::Help
        | Verb::Version
        | Verb::Update { .. }
        | Verb::Plugin { .. }
        | Verb::Plugins { .. }
        | Verb::Config { .. }
        | Verb::HarnessList { .. }
        | Verb::HarnessShow(_)
        | Verb::HarnessPath { .. }
        | Verb::HarnessNewAgent { .. }
        | Verb::HarnessUi { .. }
        | Verb::HarnessCheck { .. } => {
            unreachable!()
        }
        Verb::Engines => {
            for kind in core.engine_kinds() {
                let engine = core.engine(kind).expect("a registered kind");
                let installed = engine.needs().iter().all(|program| on_path(program));
                match installed {
                    true => writeln!(out, "{kind}").ok(),
                    false => writeln!(out, "{kind} (not installed)").ok(),
                };
            }
        }
        Verb::Process(arguments) => return crate::cli::process::run(core, &arguments),
        Verb::Create {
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
        } => {
            // Records whose session vanished without a hook (a crash, a `kill -9`, a reboot)
            // read `ended` before they are listed.
            core.refresh_all()?;
            let parent = match parent {
                Some(parent) => Some(core.resolve(&parent)?),
                None => None,
            };
            // `config.yaml`'s `agent:` block fills in every flag not given.
            let defaults = &core.config().agent_defaults;
            // What the launch engine would do with the agent that its file does not let one
            // expect (Claude's whole bundle for one bundled skill): said before the launch, by
            // the engine that then launches it.
            let directories = &core.config().directories;
            if let Some(choice) = &definition
                && let Some(launch_engine) = core.engine(engine.unwrap_or(defaults.engine))
                && let Ok(agent) = core.config().harness(Some(&cwd)).agent(&choice.agent)
            {
                let mut summary = agent.summary();
                summary.skills.extend(choice.skills.iter().cloned());
                let provided = core
                    .config()
                    .harness(Some(&cwd))
                    .provided_skills()
                    .map_err(Failure::Harness)?;
                let request = crate::engine::DefinitionsRequest {
                    agents: std::slice::from_ref(&summary),
                    provided_skills: &provided,
                    cache: &directories.cache,
                };
                for warning in launch_engine.warnings(&request) {
                    eprintln!("tx: warning: {}", warning.message);
                }
            }
            let definition = definition.map(|choice| *choice);
            // Without --role and --agent the roles are `agent.roles` of the config file.
            let configured_roles = roles.is_empty() && definition.is_none();
            let mut launch = defaults.launch(engine, roles, definition, options, prompt);
            if !engine_args.is_empty() {
                launch = launch.option(crate::ENGINE_ARGS_OPTION, engine_args);
            }
            let mut opts = CreateOptions::new(name, cwd, launch).tags(tags);
            if let Some(parent) = parent {
                opts = opts.parent(parent);
            }
            for (key, value) in env {
                opts = opts.env(key, value);
            }
            let id = match core.create_agent(opts) {
                // A role nobody named on the command line: the error says where it is from.
                Err(CoreError::Harness(error)) if configured_roles && error.is_unknown_role() => {
                    let file = config_file(&invocation.global, core.config());
                    eprintln!(
                        "tx: {error}: the role is from agent.roles in {}",
                        file.display()
                    );
                    return Ok(ExitCode::from(1));
                }
                created => created?,
            };
            writeln!(out, "{id}").ok();
        }
        Verb::Fork {
            source,
            name,
            prompt,
            tags,
            options: engine_options,
            engine_args,
        } => {
            let mut options = ForkOptions::new(prompt);
            if let Some(name) = name {
                options = options.name(name);
            }
            if !tags.is_empty() {
                options = options.tags(tags);
            }
            for (key, value) in engine_options {
                options = options.option(key, value);
            }
            if !engine_args.is_empty() {
                options = options.option(crate::ENGINE_ARGS_OPTION, engine_args);
            }
            let id = core.fork_agent(&core.resolve(&source)?, options)?;
            writeln!(out, "{id}").ok();
        }
        Verb::Ls {
            parent,
            tag,
            ended,
            all,
            json,
        } => {
            // Records whose session vanished without a hook (a crash, a `kill -9`, a reboot)
            // read `ended` before they are listed, in one store pass.
            let (records, skipped) = core.refresh_all_records()?;
            for (id, reason) in skipped {
                eprintln!("tx: skipped record {id}: {reason}");
            }
            let parent = match parent {
                Some(parent) => Some(core.resolve(&parent)?),
                None => None,
            };
            let mut filter = ListFilter::new();
            if let Some(parent) = &parent {
                filter = filter.parent(parent.clone());
            }
            if let Some(tag) = &tag {
                filter = filter.tag(tag.clone());
            }
            filter = if ended {
                filter.ended()
            } else {
                filter.running()
            };
            let sessions: Vec<_> = records
                .into_iter()
                .filter(|session| filter.matches(session))
                .collect();
            let remote_rows = if all && !ended && parent.is_none() {
                cached_remote_agents(core, tag.as_deref())
            } else {
                Vec::new()
            };
            if json {
                let mut entries: Vec<_> = sessions
                    .into_iter()
                    .map(|session| {
                        if all {
                            serde_json::json!({
                                "id": session.id.as_str(),
                                "name": session.name,
                                "target": session.id.as_str(),
                                "host": serde_json::Value::Null,
                                "remote": false,
                                "state": session.state.as_str(),
                                "waiting_on": session.waiting_on,
                                "working_directory": session.working_directory,
                                "tags": session.tags,
                            })
                        } else {
                            serde_json::json!({
                                "id": session.id.as_str(),
                                "name": session.name,
                                "state": session.state.as_str(),
                                "waiting_on": session.waiting_on,
                                "working_directory": session.working_directory,
                                "tags": session.tags,
                            })
                        }
                    })
                    .collect();
                for remote in remote_rows {
                    entries.push(serde_json::json!({
                        "id": remote.id,
                        "name": remote.name,
                        "target": remote.target,
                        "host": remote.host,
                        "remote": true,
                        "state": remote.state.as_str(),
                        "waiting_on": remote.waiting_on,
                        "working_directory": remote.working_directory,
                        "tags": remote.tags,
                    }));
                }
                writeln!(out, "{}", serde_json::Value::Array(entries)).ok();
            } else {
                for session in sessions {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}",
                        session.id,
                        session.name,
                        state_display(session.state, session.waiting_on),
                        session.working_directory.display()
                    )
                    .ok();
                }
                for remote in remote_rows {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}",
                        remote.target,
                        remote.name,
                        state_display(remote.state, remote.waiting_on),
                        remote.working_directory.display()
                    )
                    .ok();
                }
            }
        }
        Verb::Show { target } => {
            let session = core.refresh_agent(&core.resolve(&target)?)?.agent().clone();
            let text = session.to_json().map_err(|error| {
                CoreError::Store(crate::StoreError::Encode {
                    id: session.id.clone(),
                    source: error,
                })
            })?;
            write!(out, "{text}").ok();
        }
        Verb::Rename { target, name } => {
            let session = core.rename_agent(&core.resolve(&target)?, &name)?;
            writeln!(out, "{}\t{}", session.id, session.name).ok();
        }
        Verb::Tag { target, tags } => {
            let session = core.set_agent_tags(&core.resolve(&target)?, tags)?;
            writeln!(out, "{}\t{}", session.id, session.tags.join(",")).ok();
        }
        Verb::Send {
            target,
            text,
            via,
            from_agent,
            no_wait,
        } => {
            let sender = sender_from_env(core, via, from_agent)?;
            if target.contains(':') {
                let mut remote_arguments = Vec::with_capacity(7);
                remote_arguments.push("send".to_owned());
                match sender {
                    Sender::User { via: Some(label) } => {
                        remote_arguments.push("--via".to_owned());
                        remote_arguments.push(label);
                    }
                    Sender::User { via: None } => {}
                    Sender::Agent { id } => {
                        let sender_name = core.get_agent(&id)?.name;
                        remote_arguments.push("--from-agent".to_owned());
                        remote_arguments.push(sender_name);
                    }
                    Sender::RemoteAgent { name } => {
                        remote_arguments.push("--from-agent".to_owned());
                        remote_arguments.push(name);
                    }
                }
                if no_wait {
                    remote_arguments.push("--no-wait".to_owned());
                }
                drop(out);
                remote_arguments.push(target);
                remote_arguments.push("--".to_owned());
                remote_arguments.push(text);
                return plugin_verb(&invocation.global, "remote", &remote_arguments);
            }
            let mut options = SendOptions::from(sender);
            if no_wait {
                options = options.shell_wait(None).start_wait(Duration::ZERO);
            }
            let receipt = core.send_message(&core.resolve(&target)?, &text, options)?;
            writeln!(out, "{}\t{}", receipt.recipient, receipt.pane).ok();
        }
        Verb::Where { target } => {
            let location = match core.resolve(&target) {
                Ok(id) => core.get_execution_location(&id)?,
                Err(CoreError::NotFound(_)) => {
                    let server = crate::host::sessions::Server::from_core(core);
                    crate::host::sessions::location(&server, &target)
                        .map_err(|error| {
                            Failure::Verb(crate::VerbError::Failed(error.to_string()))
                        })?
                        .ok_or_else(|| CoreError::NotFound(target.clone()))?
                }
                Err(error) => return Err(error.into()),
            };
            writeln!(
                out,
                "{}\t{}\t{}",
                location.socket.display(),
                location.session_target,
                location.pane_target
            )
            .ok();
        }
        Verb::Attach { target } => {
            let location = core.get_execution_location(&core.resolve(&target)?)?;
            drop(out);
            let error = Command::new("tmux")
                .arg("-S")
                .arg(&location.socket)
                .arg("-f")
                .arg(core.config().tmux_conf_path())
                .args(["attach-session", "-t", &location.session_target])
                .env_remove("TMUX")
                .exec();
            return Err(Failure::Core(CoreError::Tmux(crate::TmuxError::Spawn {
                binary: "tmux".into(),
                source: error,
            })));
        }
        Verb::Stop { target } => {
            let session = core.stop_agent(&core.resolve(&target)?)?;
            writeln!(out, "{}\t{}", session.id, session.state.as_str()).ok();
        }
        Verb::Interrupt { target } => {
            let id = core.resolve(&target)?;
            core.interrupt_agent(&id)?;
            writeln!(out, "{id}\tinterrupted").ok();
        }
        Verb::Respawn { target } => {
            let id = core.resolve(&target)?;
            // The resume needs the engine, and core asks it under the session lock: an engine
            // that runs as its own program is started before the lock is taken.
            if let Some(engine) = core.engine(core.get_agent(&id)?.engine) {
                engine.warm();
            }
            let session = core.respawn_agent(&id)?;
            writeln!(out, "{}\t{}", session.id, session.name).ok();
        }
        Verb::Gc {
            older_than,
            dry_run,
            prune_worktrees,
        } => {
            let build_outputs = load_config(&invocation.global, core.config())?
                .worktree
                .build_outputs;
            let worktrees_dir = core.config().worktrees_dir();
            let snapshot = crate::cli::gc::GcSnapshot::collect(core, older_than)?;
            let worktrees = snapshot.ended_worktrees(core);
            let results = crate::cli::gc::process_worktrees(
                worktrees,
                &build_outputs,
                &worktrees_dir,
                dry_run,
                prune_worktrees,
            );
            let mut total = 0;
            let mut failed = false;
            let mut repositories_to_prune = std::collections::HashSet::new();
            for item in results {
                let label = if item.worktree.agents.is_empty() {
                    "(orphan)".to_owned()
                } else {
                    item.worktree.agents.join(",")
                };
                for failure in &item.clean.failures {
                    eprintln!("tx: gc: {failure}");
                }
                failed |= !item.clean.failures.is_empty();
                for refusal in &item.clean.refusals {
                    eprintln!(
                        "tx: gc: left {}: {}",
                        refusal.path.display(),
                        refusal.reason
                    );
                }
                let mut reported = item.clean.found;
                let mut bytes = item.clean.bytes;
                if let Some(prune_result) = item.prune {
                    match prune_result {
                        Ok(crate::cli::gc::PruneOutcome::Missing) => {}
                        Ok(crate::cli::gc::PruneOutcome::Refused(reason)) => {
                            eprintln!(
                                "tx: gc: kept worktree {}: {reason}",
                                item.worktree.directory.display()
                            );
                        }
                        Ok(crate::cli::gc::PruneOutcome::Pruned {
                            bytes: pruned_bytes,
                            common_directory,
                        }) => {
                            reported = true;
                            bytes = if dry_run {
                                // `pruned_bytes` already covers the whole worktree, including any
                                // build outputs that were only measured on a dry run.
                                pruned_bytes
                            } else {
                                bytes + pruned_bytes
                            };
                            repositories_to_prune.insert(common_directory);
                        }
                        Err(failure) => {
                            eprintln!("tx: gc: {failure}");
                            failed = true;
                        }
                    }
                }
                if reported {
                    total += bytes;
                    writeln!(
                        out,
                        "{}\t{label}\t{}",
                        crate::cli::gc::human_size(bytes),
                        item.worktree.directory.display()
                    )
                    .ok();
                }
            }
            if prune_worktrees && !dry_run {
                for common_directory in repositories_to_prune {
                    if let Err(failure) = crate::cli::gc::prune_git_metadata(&common_directory) {
                        eprintln!("tx: gc: {failure}");
                        failed = true;
                    }
                }
            }
            crate::cli::gc::prune_stale_locks(core, &snapshot, dry_run)?;
            crate::cli::gc::prune_stale_profiles(core, &snapshot, dry_run)?;
            let compressed = crate::cli::gc::compress_ended_archives(core, &snapshot, dry_run);
            if compressed.files > 0 && !dry_run {
                eprintln!(
                    "tx: gc: compressed {} archived transcript(s) ({} saved)",
                    compressed.files,
                    crate::cli::gc::human_size(compressed.bytes_saved)
                );
            }
            let label = if dry_run { "total, dry run" } else { "total" };
            writeln!(out, "{}\t{label}", crate::cli::gc::human_size(total)).ok();
            if failed {
                return Ok(ExitCode::from(1));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(serde::Deserialize)]
struct RemoteHostCacheFile {
    agents: Vec<RemoteHostCacheEntry>,
}

#[derive(serde::Deserialize)]
struct RemoteHostCacheEntry {
    agent: Agent,
}

struct CachedRemoteRow {
    id: String,
    name: String,
    target: String,
    host: String,
    state: LlmEngineState,
    waiting_on: Option<WaitingOn>,
    working_directory: std::path::PathBuf,
    tags: Vec<String>,
}

/// Pure local-disk read of cached running agents from `<cache>/remotes/<host>.json` for all
/// enabled remote hosts (when the `remote` plugin is active). Zero SSH, zero network I/O.
fn cached_remote_agents(core: &TxCore, filter_tag: Option<&str>) -> Vec<CachedRemoteRow> {
    if core.verb("remote").is_none() {
        return Vec::new();
    }
    let directory = core.config().directories.cache.join("remotes");
    let mut rows = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        let path = directory.join(format!("{host_name}.json"));
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(cache) = serde_json::from_slice::<RemoteHostCacheFile>(&bytes) else {
            continue;
        };
        let effective_tag = host.effective_tag(host_name);
        for entry in cache.agents {
            let agent = entry.agent;
            if agent.state == LlmEngineState::Ended {
                continue;
            }
            let tags = agent.tags;
            if let Some(required) = filter_tag
                && required != effective_tag
                && !tags.iter().any(|candidate| candidate == required)
            {
                continue;
            }
            let qualified = format!("{host_name}:{}", agent.name);
            rows.push(CachedRemoteRow {
                id: format!("remote:{qualified}"),
                name: qualified.clone(),
                target: qualified,
                host: host_name.clone(),
                state: agent.state,
                waiting_on: agent.waiting_on,
                working_directory: agent.working_directory,
                tags,
            });
        }
    }
    rows
}
