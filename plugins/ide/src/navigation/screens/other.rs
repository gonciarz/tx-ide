//! Fallback screen backend on non-macOS platforms (placeholder for a future Linux/X11
//! `_NET_WM_NAME` + `_NET_ACTIVE_WINDOW` implementation).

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
