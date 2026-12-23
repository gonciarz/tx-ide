//! tx-core plugin `remote`: remote agents over persistent stdio-over-SSH rendered natively in
//! local tmux (issue #229).

pub mod config_edit;
pub mod control;
pub mod proxy;
pub mod ssh;
pub mod sync;
pub mod verbs;

use std::sync::Arc;

pub use tx_client::remote::{parse_target, proxy_session_name};
use tx_core::{Plugin, PluginError, Registry};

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
        registry.verb(Arc::new(verbs::RemoteSyncVerb));
        registry.verb(Arc::new(verbs::RemoteArtifactFetchVerb));
        registry.verb(Arc::new(verbs::RemoteArtifactOpenVerb));
        registry.verb(Arc::new(verbs::RemoteArtifactWatchVerb));
        Ok(())
    }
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
        assert_eq!(name, "tx-assistant@studio");
        assert!(!name.contains(':'));
        assert!(!name.contains('.'));
    }
}
