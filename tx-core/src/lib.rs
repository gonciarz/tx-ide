//! tx-core: run and manage a swarm of interactive agents, each a process in a detached session
//! on tx's own tmux server.
//!
//! For a plugin author: implement [`Plugin`] (its [`Verb`]s, [`Updater`], [`LlmEngine`]) and make
//! [`sdk::main`] the whole `main` of the plugin's program; [`testing`] keeps its bundle honest.

pub mod agent;
/// The `tx` and `txi` binaries; internal.
#[doc(hidden)]
pub mod cli;
pub mod config;
pub mod core;
pub mod effort;
pub mod engine;
pub mod error;
pub mod events;
pub mod harness;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod host;
pub mod keys;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod locks;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod messaging;
pub mod mirror;
pub mod plugin;
pub mod profile;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod program;
pub mod roles;
pub mod sdk;
pub mod state;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod store;
pub mod testing;
/// Internal; no stability promise for plugin authors.
#[doc(hidden)]
pub mod tmux;
pub mod updates;
pub mod worktree;

/// The version of this tx. The plugin index is trusted only by the version that wrote it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The git commit this tx is built from, as the build was told in `TX_BUILD_COMMIT`. `install`
/// tells it; a plain `cargo build` does not. A build script that asked git would compile every
/// crate of the workspace again after each commit.
pub const COMMIT: Option<&str> = option_env!("TX_BUILD_COMMIT");

pub use agent::{Agent, AgentId, DefinitionChoice, RecordError, validate_name};
pub use config::{
    AgentDefaults, CoreConfig, Directories, MAX_SOCKET_PATH_BYTES, RemoteHost,
    validate_remote_name,
};
pub use core::{
    CreateOptions, DeliveryReceipt, ExecutionLocation, ForkOptions, LaunchOptions, ListFilter,
    RefreshResult, SendOptions, Sender, TxCore,
};
pub use effort::{EFFORT_SCALE, deserialize_effort, deserialize_optional_effort, effort_word};
pub use engine::{
    Conversation, ENGINE_ARGS_OPTION, EngineError, Input, Key, LaunchPlan, LaunchRequest,
    LlmEngine, WorkspaceAction, engine_data, hook_shell_command,
};
#[doc(hidden)]
pub use engine::{EngineKind, EngineRegistry};
pub use error::CoreError;
#[doc(hidden)]
pub use events::EventLog;
pub use events::{Event, EventSink, EventType};
#[doc(hidden)]
pub use locks::{LockGuard, Locks};
#[doc(hidden)]
pub use messaging::DELIVERY_PAUSE;
/// The default envelope; an `LlmEngine::envelope` override may wrap it.
pub use messaging::{EnvelopeSender, build_envelope};
pub use mirror::{mirror_file, mirror_file_exact, mirror_tree};
pub use plugin::{
    Plugin, PluginConfig, PluginError, PluginStatus, Registry, Updater, Verb, VerbError, VerbIo,
    merge_settings,
};
pub use profile::{Profile, Profiles, ResolvedProfile, RoleError, SkillProvider};
pub use state::{
    LlmEngineChange, LlmEngineHook, LlmEngineState, WaitingOn, state_display, state_label,
};
#[doc(hidden)]
pub use store::AgentStore;
/// Stable: they are the payload of `CoreError::Store`.
pub use store::{ReadError, SkippedRecord, StoreError};
/// Stable: it is the payload of `CoreError::Tmux`.
pub use tmux::TmuxError;
#[doc(hidden)]
pub use tmux::{Live, LiveTable, Tmux};
/// Stable: `WorktreeError` is the payload of `CoreError::Worktree`.
pub use worktree::{WorktreeError, WorktreeManager};
