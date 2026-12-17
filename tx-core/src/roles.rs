//! What the core ships, published by `tx update` ahead of every plugin's resources; a plugin
//! that publishes a resource of the same name replaces the core's (except `harness/mcp.json`,
//! which is merged server-key by server-key).
//! - Core's harness slice lives under `tx-core/harness/` (`roles/COMMON.md`, `skills/tx-sessions/`,
//!   `skills/tx-agents/`), published under `<data>/harness/`.

/// The `plugin` field of every shipped core resource.
pub const PLUGIN_ID: &str = "tx-core";

/// Every file of `tx-core/harness/`, named `harness/<path>`.
pub const SHIPPED: &[(&str, &[u8])] = &[
    (
        "harness/roles/COMMON.md",
        include_bytes!("../harness/roles/COMMON.md"),
    ),
    (
        "harness/skills/tx-agents/SKILL.md",
        include_bytes!("../harness/skills/tx-agents/SKILL.md"),
    ),
    (
        "harness/skills/tx-agents/templates/SKILL.md",
        include_bytes!("../harness/skills/tx-agents/templates/SKILL.md"),
    ),
    (
        "harness/skills/tx-agents/templates/agent.md",
        include_bytes!("../harness/skills/tx-agents/templates/agent.md"),
    ),
    (
        "harness/skills/tx-agents/templates/mcp.json",
        include_bytes!("../harness/skills/tx-agents/templates/mcp.json"),
    ),
    (
        "harness/skills/tx-sessions/SKILL.md",
        include_bytes!("../harness/skills/tx-sessions/SKILL.md"),
    ),
];
