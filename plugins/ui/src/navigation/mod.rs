//! Navigation belongs to the IDE server that installs its keys and attach-to table.
//! Callers with a chosen session can use the same operations directly through tx-client.

pub mod screens;
pub mod sessions;
pub(crate) mod switcher;

use std::sync::Arc;

use tx_core::Registry;

pub(super) fn register(registry: &mut Registry) {
    for name in ["_show-session", "_show"] {
        registry.verb(Arc::new(sessions::ShowSession(name)));
    }
    for name in ["_attach-to-pane", "_attach-into"] {
        registry.verb(Arc::new(sessions::AttachToPane(name)));
    }
    use screens::commands::ScreenCommand::{FocusAdjacent, Legacy, RefreshTags};
    for command in [RefreshTags, FocusAdjacent, Legacy] {
        registry.verb(Arc::new(command));
    }
}
