//! The `ui` plugin manages terminal layouts through `tx ui view` and `tx view`.
//! Its updater composes the tmux configuration from active plugins and publishes
//! the theme, navigation keys and helper scripts.

pub mod artifacts_verb;
pub mod install;
pub mod message_verb;
pub mod navigation;
mod popup_verb;
pub mod sysres;
pub mod view_verb;

use std::sync::Arc;

use tx_core::{Plugin, PluginError, Registry};

pub const PLUGIN_ID: &str = "ui";

#[derive(Clone, Copy, Debug, Default)]
pub struct UiPlugin;

impl Plugin for UiPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        let settings = install::Settings::from_value(r.settings())?;
        r.verb(Arc::new(install::ViewVerb {
            default_view: settings.default_view.clone(),
        }));
        r.verb(Arc::new(install::UiVerb { settings }));
        r.updater(Arc::new(install::UiUpdater));
        r.verb(Arc::new(install::ResourceVerb));
        r.verb(Arc::new(install::ThemeApplyVerb));
        navigation::register(r);
        Ok(())
    }
}
