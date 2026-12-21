---
name: tx-agents
description: Use when asked to create, change or inspect a tx agent definition, role, skill or MCP server — where the files live, their formats, how to check them, and how a running agent picks up a change.
---

# tx agent definitions

An agent gets **exactly** what its definition lists, plus any `--skill` / `--mcp` / `--tool`
extras given when it was created. tx adds nothing else. The one exception is Claude's named
baseline, `Skill` and `ToolSearch`, which `tx harness ls` and `tx harness check` always print.

## Where the files are: the harness

Agents, roles, skills and MCP servers together form a **harness** — every layer uses the exact
same directory layout:

| Item | Path inside a harness root |
|---|---|
| agents | `agents/<name>.md`, `agents/<name>.d/*.md`, `agents/<name>.local.md` |
| roles | `roles/<name>.md`, `roles/<name>.d/*.md`, `roles/<name>.local.md` |
| skills | `skills/<name>/SKILL.md` |
| MCP servers | `mcp.json` |
| declared imports | `harness.yaml` (optional, for `tx-harness sync`) |

Inside `tx`, roots layer from lowest to highest priority:

1. `$TX_DATA_DIR/harness/` — assembled by `tx update` from `tx-core` and every active plugin (never edit here; `tx update` rewrites it)
2. Any directories listed under `harnesses:` in `config.yaml`
3. `<repo>/.harness/` — discovered for the launch `--cwd` (`stdio` MCP servers are blocked unless the repository is listed under `trusted_projects:` in `config.yaml`)
4. `$TX_CONFIG_DIR/harness/` — your personal overrides (tx never writes here on its own; `tx tune apply` writes here when you apply changes)

A later root wins by name for base agents (`agents/<name>.md`), skills, base roles (`roles/<name>.md`), and `mcp.json`
server keys. Every root's `agents/<name>.d/*.md` (sorted by filename) and `agents/<name>.local.md`
extend the agent in root order, just as `roles/<name>.d/*.md` and `roles/<name>.local.md` extend a
role. To replace a shipped definition outright, **copy it to the same relative path under
`$TX_CONFIG_DIR/harness/`** and edit the copy; to layer extra prompt instructions, roles, skills,
tools, disallowed tools, MCP servers, or env onto an existing agent, add a fragment under
`agents/<name>.d/*.md` or `agents/<name>.local.md`.

## Formats

Templates are next to this file: `templates/agent.md`, `templates/SKILL.md`, `templates/mcp.json`.

- **Agent**, `agents/<name>.md`: YAML frontmatter, then the prompt.
  - Keys, and no others:
    - `name`: required, equal to the file name.
    - `description`: required.
    - `tools`: **required**. The built-in tools, in Claude's names; the valid names come from
      `tx harness ls tools`.
    - `mcpServers`: keys of `mcp.json`. None listed means no MCP at all.
    - `disallowedTools`: cuts, such as `mcp__<server>__<tool>`, or `mcp__<server>` for the whole
      server.
    - `skills`: skill names.
    - `roles`: role names, the shared prompt layers (such as `COMMON`) put before the prompt.
      Their skill grants join `skills`, and each skill comes once. A launch with `--role` runs
      those roles instead.
    - `env`: key-value map of environment variables for every launch of this agent.
  - Tools and MCP servers come only from the definition, never from its roles.
  - A list key takes a YAML list or a comma string.
  - Model and effort are not part of it; they are `tx create` flags.
- **Agent extension**, `agents/<name>.d/*.md` and `agents/<name>.local.md`: optional YAML
  frontmatter (`roles`, `skills`, `tools`, `disallowedTools`, `mcpServers`, `env` — additive only,
  no `name` or `description`) followed by markdown instructions appended to the agent's prompt in
  root order.
- **Role**, `roles/<name>.md` (extended by `roles/<name>.d/*.md` and `roles/<name>.local.md`):
  optional YAML frontmatter (`skills: [...]` or `tx:\n  skills: [...]`) followed by markdown
  instructions. Optional plugins contribute their skill and prompt instructions via
  `roles/COMMON.d/<plugin>.md`.
- **Skill**, `skills/<name>/SKILL.md`: the Agent Skills standard. The frontmatter has `name`
  (equal to the folder name) and `description`; the body is the instructions. The folder may hold
  scripts and templates.
- **Reference skills**: Claude's bundled skills (`loop`, `simplify`, …) and the operator's
  claude.ai-synced skills (`pdf`, `docx`, …) ship as `SKILL.md` files holding only frontmatter,
  with `metadata.provided-by: claude-bundled` or `claude-synced`. List them in `skills` like any
  skill. A synced skill arrives alone. A bundled one turns on Claude's whole bundle, since Claude
  cannot enable them one by one, and `tx harness check` and `tx create` warn about it. Codex has none of
  them, so a launch there is refused. Never copy their text into a skill.
- **MCP servers**, `mcp.json`: Claude's `.mcp.json` format.
  - `{"mcpServers": {"<name>": {...}}}`, with `"type": "stdio"` (`command`, `args`, `env`) or
    `"type": "http"` (`url`, `headers`).
  - Secrets only as a whole `${NAME}` value in `env` or `headers`, or as
    `"Authorization": "Bearer ${NAME}"`.
  - The variable is read from the environment of the `tx` that launches the agent. A launch is
    refused when it is unset.

## Check, list, inspect, sync

- `tx harness check [NAME]...`: validates agents, roles, skills, and MCP servers, or the names
  given. It prints `path:line: problem` and exits 1 on any problem. Run it after every edit.
- `tx harness check --engine claude|codex [NAME]...`: adds what that engine always carries and no flag
  removes. Then, per agent, what it gets that its file does not say: the baseline, writes through
  `Bash`, tools that are one switch on Codex. On Claude it also refuses tool names Claude does
  not know.
- `tx harness ls [agents|roles|skills|mcp]`: names and descriptions.
- `tx harness ls tools`: Claude's built-in tools, the Claude names Codex switches off, and every
  MCP server's tools. It starts the servers to ask them.
- `tx harness show <name> [--resolved] [--role R]... [--skill S]... [--tool T]... [--no-tool T]... [--mcp M]... [--json]`:
  inspect an agent, role, skill, or MCP server, or resolve an agent with its full prompt and grants.
- Standalone `tx-harness` works without `tx`: `tx-harness ls|show|check|import|sync` (`--root DIR`,
  `--project DIR`, `harness.yaml`, `.tx-harness-lock.json`).

## Use and change

- **Start an agent from a definition:**
  `tx create <name> --agent <definition> [--skill S]... [--mcp M]... [--tool T]... --cwd <dir> --prompt <text>`.
  With `--agent`, the roles are the `--role`s given, else the definition's `roles`; the config's
  default roles do not apply.
- **The definition is read again at every launch.** To apply an edit to a running agent, run
  `tx stop <agent>`, then `tx respawn <agent>`. The conversation and its cache survive, and the
  extras given at create are kept.
- Do not write into another agent's worktree to change what it gets. Edit the definition and
  respawn.
