//! Navigation belongs to the IDE server that installs its keys and attach-to table.
//! Callers with a chosen session can use the same operations directly through tx-client.

pub mod screens;
pub mod sessions;

use std::sync::Arc;

use tx_core::Registry;

pub(super) fn register(registry: &mut Registry) {
    registry.verb(Arc::new(screens::commands::ScreenVerb));
    registry.verb(Arc::new(sessions::ShowVerb));
    registry.verb(Arc::new(sessions::AttachIntoVerb));
}
