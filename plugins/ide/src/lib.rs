//! tx-core plugin `ide`: the nested-tmux workspace layer. Its updater (run by `tx update`)
//! composes the server's config from the key fragments every active plugin publishes; `ui attach`
//! enters the IDE's server and `ui view` manages its views. It publishes the IDE's own resources:
//! theme, base keys, helper scripts, and the nvim runtime (`nvim/`) that every nvim view gets on
//! its runtimepath. The tmux and views code it runs on is the library `tx-client`.

pub mod artifacts_verb;
pub mod install;
pub mod message_verb;
mod popup_verb;
pub mod screen;
pub mod screen_verb;
pub mod show_verb;
pub mod sysres;
pub mod view_verb;

use std::sync::Arc;

use tx_core::{Plugin, PluginError, Registry};

pub const PLUGIN_ID: &str = "ide";

#[derive(Clone, Copy, Debug, Default)]
pub struct IdePlugin;

impl Plugin for IdePlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        let settings = install::Settings::from_value(r.settings())?;
        r.verb(Arc::new(install::UiVerb { settings }));
        r.updater(Arc::new(install::IdeUpdater));
        r.verb(Arc::new(install::ResourceVerb));
        r.verb(Arc::new(install::ThemeApplyVerb));
        r.verb(Arc::new(screen_verb::ScreenVerb));
        r.verb(Arc::new(show_verb::ShowVerb));
        r.verb(Arc::new(show_verb::AttachIntoVerb));
        Ok(())
    }
}
