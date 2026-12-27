//! Fallback screen backend on non-macOS platforms: it finds no window, so a hop past a screen's
//! outer edge is the desktop's own command there (`commands::desktop_hop`) or the operator's
//! `screen_hop`. Under X11 a backend could find and raise windows through `_NET_WM_NAME` and
//! `_NET_ACTIVE_WINDOW`; Wayland lets no program do so.

use super::{PlatformBackend, Screen, WindowQuery};

pub struct UnsupportedBackend;

impl PlatformBackend for UnsupportedBackend {
    type Handle = ();

    fn resolve_application_pid(&self, _client_pid: u32, _tmux_server_pid: u32) -> Option<u32> {
        None
    }

    fn list_windows(
        &self,
        _application_pids: &[u32],
        _distinct_applications: bool,
    ) -> WindowQuery<Self::Handle> {
        WindowQuery::Windows(Vec::new())
    }

    fn focus(&self, _screen: &Screen<Self::Handle>) -> bool {
        false
    }

    fn prompt_permission(&self) {}
}
