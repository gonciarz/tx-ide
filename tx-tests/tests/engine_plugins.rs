//! Multi-engine `harness ls`, `harness ls tools`, and `harness check` across all shipped engines.

use tx_tests::Cli;

/// Answers `claude --version`, and the probe's headless run with its `system/init` event.
const PROBED_CLAUDE: &str = r#"case "$1" in
  --version) echo '2.1.999 (Claude Code)' ;;
  -p) echo '{"type":"system","subtype":"init","tools":["Bash","Read","Task","Write"]}'; exec sleep 60 ;;
  *) exec sleep 600 ;;
esac"#;

/// `codex app-server` that answers `initialize` and lists one tool for the server asked about.
const LISTING_CODEX: &str = r#"[ "$1" = app-server ] || exec sleep 600
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"id":0,"result":{}}' ;;
    *'"method":"mcpServerStatus/list"'*)
      id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
      echo "{\"id\":$id,\"result\":{\"data\":[{\"name\":\"docs\",\"tools\":{\"find\":{\"description\":\"Finds  a page.\"}}}]}}" ;;
  esac
done"#;

/// `codex app-server` as the QA machine's stand-in has it: refused.
const REFUSING_CODEX: &str = r#"[ "$1" = app-server ] && exit 1
exec sleep 600"#;

/// An agent definition of the operator's that lists a bundled skill and a tool Claude does not
/// know, the bundled skill's reference, and one MCP server.
fn definitions(cli: &Cli) {
    let root = cli.state().join("harness");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(
        root.join("agents/mine.md"),
        "---\nname: mine\ndescription: test\ntools: Read, Nope\nskills: [pdf]\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("skills/pdf")).unwrap();
    std::fs::write(
        root.join("skills/pdf/SKILL.md"),
        "---\nname: pdf\ndescription: PDFs.\nmetadata:\n  provided-by: claude-bundled\n---\n",
    )
    .unwrap();
    std::fs::write(
        root.join("mcp.json"),
        r#"{"mcpServers": {"docs": {"type": "stdio", "command": "docs-mcp"}}}"#,
    )
    .unwrap();
}

/// What `tx <args>` printed, with `codex` behaving as `codex`, the sandbox's directory as
/// `<sandbox>`: exit code, standard output, standard error.
fn reported(cli: &Cli, args: &[&str], codex: &str, env: &[(&str, &str)]) -> (i32, String, String) {
    let path = cli.shim_path(&[("claude", PROBED_CLAUDE), ("codex", codex)]);
    let mut env = env.to_vec();
    env.push(("PATH", path.as_str()));
    let output = cli.run(args, &env, "");
    let sandbox = cli.dir.path().to_str().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(sandbox, "<sandbox>");
    (
        output.status.code().unwrap(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

#[test]
fn what_the_engines_add_is_what_their_programs_report() {
    let as_programs = Cli::shipped();
    definitions(&as_programs);
    let mine = "<sandbox>/state/harness/agents/mine.md";

    let (code, out, _) = reported(&as_programs, &["harness", "ls"], LISTING_CODEX, &[]);
    assert_eq!(code, 0);
    assert!(
        out.contains(
            "mine\ttest\n# antigravity: name a base model (gemini-4-neon) and let the effort pick its tier; a model id \
             with a tier (gemini-4-neon-low) and a different effort make agy fall back to high, and max \
             is high on gemini 4 neon\n\
             # antigravity runs the Claude models too (claude-opus-5-5), billed per token through \
             Antigravity: set a Gemini model when agent.model names a Claude one\n\
             # claude adds Skill when the launch has skills, and ToolSearch when it has MCP servers\n\
             # cursor ignores the effort option: pick it with the model id (gpt-5.3-codex-high)\n\
             # neywa runs Claude Code against a local model server (Nativ, or `mlx_vlm server`): address in plugins.engine-neywa.settings.base_url or --option base_url=URL\n\
             # neywa sets APC-safe env vars (CLAUDE_CODE_ATTRIBUTION_HEADER=0, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1, --exclude-dynamic-system-prompt-sections) and bounds max_output_tokens\n\
             # neywa: pass --model ID or set plugins.engine-neywa.settings.default_model / models aliases; one server holds one text model at a time\n\
             \nroles:\nCOMMON\tstand-in role\nREVIEWER\tstand-in role\n\nskills:"
        ),
        "{out}"
    );

    let (code, out, _) = reported(
        &as_programs,
        &["harness", "ls", "tools"],
        LISTING_CODEX,
        &[],
    );
    assert_eq!(code, 0);
    assert!(
        out.starts_with("claude (Claude Code 2.1.999):\nAgent\tbuilt-in\nAskUserQuestion\tbuilt-in, interactive only\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "Write\tbuilt-in\n# claude adds Skill when the launch has skills, and ToolSearch when it has MCP servers\n\n\
             codex (the Claude names it switches off when left out):\nBash\t--disable shell_tool\n"
        ),
        "{out}"
    );
    assert!(
        out.ends_with(
            "ScheduleWakeup\t--disable sleep_tool\n\nneywa (Claude Code 2.1.999):\n\
             Agent\tbuilt-in\nAskUserQuestion\tbuilt-in, interactive only\nBash\tbuilt-in\n\
             EnterPlanMode\tbuilt-in, interactive only\nExitPlanMode\tbuilt-in, interactive only\n\
             Read\tbuilt-in\nWrite\tbuilt-in\n\
             # claude adds Skill when the launch has skills, and ToolSearch when it has MCP servers\n\n\
             mcp docs:\nmcp__docs__find\tFinds a page.\n"
        ),
        "{out}"
    );

    let (code, out, _) = reported(
        &as_programs,
        &["harness", "check", "mine"],
        LISTING_CODEX,
        &[],
    );
    assert_eq!(code, 0);
    assert_eq!(
        out,
        format!(
            "# antigravity: name a base model (gemini-4-neon) and let the effort pick its tier; a model id \
             with a tier (gemini-4-neon-low) and a different effort make agy fall back to high, and max \
             is high on gemini 4 neon\n\
             # antigravity runs the Claude models too (claude-opus-5-5), billed per token through \
             Antigravity: set a Gemini model when agent.model names a Claude one\n\
             # claude adds Skill when the launch has skills, and ToolSearch when it has MCP servers\n\
             # cursor ignores the effort option: pick it with the model id (gpt-5.3-codex-high)\n\
             # neywa runs Claude Code against a local model server (Nativ, or `mlx_vlm server`): address in plugins.engine-neywa.settings.base_url or --option base_url=URL\n\
             # neywa sets APC-safe env vars (CLAUDE_CODE_ATTRIBUTION_HEADER=0, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1, --exclude-dynamic-system-prompt-sections) and bounds max_output_tokens\n\
             # neywa: pass --model ID or set plugins.engine-neywa.settings.default_model / models aliases; one server holds one text model at a time\n\
             {mine}:5: warning: bundled skill pdf brings in all bundled skills: pdf, and any \
             others this Claude version ships\nok: 1 agents, 0 roles, 0 skills, 0 MCP servers\n"
        )
    );

    let (code, out, _) = reported(
        &as_programs,
        &["harness", "check", "--engine", "claude", "mine"],
        LISTING_CODEX,
        &[],
    );
    assert_eq!(code, 1, "Nope fails the check");
    assert!(
        out.contains("\nclaude: always present: the tools EndConversation, advisor and DeferredToolPlaceholder\n"),
        "{out}"
    );
    assert!(
        out.ends_with(&format!(
            "{mine}:4: not a Claude Code 2.1.999 tool, which it would drop silently: Nope\n\
             {mine}: claude: gets the baseline tool Skill\n"
        )),
        "{out}"
    );

    let (code, out, _) = reported(
        &as_programs,
        &["harness", "check", "--engine", "codex", "mine"],
        LISTING_CODEX,
        &[],
    );
    assert_eq!(code, 1, "codex has no bundled skills");
    assert!(out.starts_with("codex: always present: "), "{out}");
    assert!(!out.contains("# claude adds"), "{out}");
    assert!(
        out.contains(&format!(
            "{mine}:5: skill \"pdf\" is provided by claude-bundled: not on codex\n"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!("{mine}: codex: no codex counterpart: Nope\n")),
        "{out}"
    );
}

/// The trace of one `tx` run of the bundle sandbox: the plugin programs it started.
fn started(cli: &Cli, args: &[&str]) -> Vec<String> {
    let trace = cli.dir.path().join("trace");
    std::fs::write(&trace, "").unwrap();
    reported(
        cli,
        args,
        LISTING_CODEX,
        &[("TX_PLUGIN_TRACE", trace.to_str().unwrap())],
    );
    std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| line.split('\t').take(2).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn listing_definitions_starts_no_engine_and_a_check_starts_the_one_it_asks() {
    let cli = Cli::shipped();
    definitions(&cli);
    assert_eq!(started(&cli, &["harness", "ls"]), Vec::<String>::new());
    assert_eq!(
        started(&cli, &["harness", "check", "mine"]),
        ["engine engine-claude"]
    );
    assert_eq!(
        started(&cli, &["harness", "check", "--engine", "claude", "mine"]),
        ["engine engine-claude"]
    );
    assert_eq!(
        started(&cli, &["harness", "check", "--engine", "codex", "mine"]),
        ["engine engine-codex"]
    );
}

#[test]
fn without_codex_no_engine_lists_mcp_tools_and_codex_cannot_be_checked() {
    let cli = Cli::shipped();
    definitions(&cli);
    cli.write_yaml("plugins:\n  engine-codex: { enabled: false }\n");
    let (code, out, _) = reported(&cli, &["harness", "ls", "tools"], LISTING_CODEX, &[]);
    assert_eq!(code, 0);
    assert!(
        out.ends_with(
            "and ToolSearch when it has MCP servers\n\n# no MCP tools listed: no active engine can list them\n"
        ),
        "{out}"
    );
    assert_eq!(
        reported(
            &cli,
            &["harness", "check", "--engine", "codex"],
            LISTING_CODEX,
            &[]
        ),
        (
            1,
            String::new(),
            "tx: engine codex is not enabled (enabled: antigravity, claude, cursor, neywa)\n"
                .to_owned()
        )
    );
}

/// The QA machine's stand-in `codex` refuses `app-server`: both engines' sections are printed,
/// then the listing fails as a whole.
#[test]
fn an_mcp_listing_that_fails_as_a_whole_fails_after_every_engines_section() {
    let cli = Cli::shipped();
    definitions(&cli);
    let (code, out, err) = reported(&cli, &["harness", "ls", "tools"], REFUSING_CODEX, &[]);
    assert_eq!(code, 1);
    assert!(
        out.ends_with(
            "ScheduleWakeup\t--disable sleep_tool\n\nneywa (Claude Code 2.1.999):\n\
             Agent\tbuilt-in\nAskUserQuestion\tbuilt-in, interactive only\nBash\tbuilt-in\n\
             EnterPlanMode\tbuilt-in, interactive only\nExitPlanMode\tbuilt-in, interactive only\n\
             Read\tbuilt-in\nWrite\tbuilt-in\n\
             # claude adds Skill when the launch has skills, and ToolSearch when it has MCP servers\n"
        ),
        "{out}"
    );
    assert_eq!(err, "tx: <sandbox>/state: codex app-server: no answer\n");
}
