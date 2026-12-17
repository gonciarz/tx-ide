//! tx-core plugin `remote`: remote agents over persistent stdio-over-SSH rendered natively in
//! local tmux (issue #229).

pub mod config_edit;
pub mod control;
pub mod proxy;
pub mod ssh;
pub mod verbs;

use std::sync::Arc;

use tx_core::{Plugin, PluginError, Registry, validate_remote_name};

pub const PLUGIN_ID: &str = "remote";

#[derive(Clone, Copy, Debug, Default)]
pub struct RemotePlugin;

impl Plugin for RemotePlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        registry.verb(Arc::new(verbs::RemoteVerb));
        registry.verb(Arc::new(verbs::RemoteProxyVerb));
        Ok(())
    }
}

/// Parses a `<host>:<agent>` target token.
pub fn parse_target(token: &str) -> Result<(&str, &str), String> {
    let Some((host, agent)) = token.split_once(':') else {
        return Err(format!(
            "remote target {token:?} must have the form <host>:<agent> (e.g. studio:tx-assistant)"
        ));
    };
    validate_remote_name(host)?;
    if agent.is_empty()
        || agent.contains(':')
        || agent
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("invalid remote agent name in {token:?}"));
    }
    Ok((host, agent))
}

/// tmux-safe local proxy session name for `<host>:<agent>` (tmux forbids `:` in session names).
pub fn proxy_session_name(host: &str, agent: &str) -> String {
    format!("remote--{host}--{agent}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_agent_targets() {
        assert_eq!(
            parse_target("studio:tx-assistant").unwrap(),
            ("studio", "tx-assistant")
        );
        assert!(parse_target("tx-assistant").is_err());
        assert!(parse_target(":tx-assistant").is_err());
        assert!(parse_target("studio:").is_err());
        assert!(parse_target("studio:a:b").is_err());
    }

    #[test]
    fn proxy_session_name_is_tmux_safe() {
        let name = proxy_session_name("studio", "tx-assistant");
        assert_eq!(name, "remote--studio--tx-assistant");
        assert!(!name.contains(':'));
        assert!(!name.contains('.'));
    }
}
