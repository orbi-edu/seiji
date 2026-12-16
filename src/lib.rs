pub mod actions;
pub mod admin;
pub mod backup;
pub mod ca;
pub mod client;
pub mod cluster;
pub mod config;
pub mod container;
pub mod devices;
pub mod evidence;
pub mod exec;
pub mod forward;
pub mod host;
pub mod http;
pub mod ios;
pub mod join;
pub mod jpeg;
pub mod maestro;
pub mod mcp;
pub mod node_api;
pub mod pool;
pub mod release;
pub mod rollout;
pub mod routing;
pub mod runs;
#[cfg(target_os = "macos")]
pub mod simprefs;
pub mod storage;
pub mod store;
pub mod tenant;
pub mod updater;
pub mod viewer;

pub(crate) const USER_AGENT: &str = concat!("seiji/", env!("CARGO_PKG_VERSION"));
/// The git commit this binary is built from (`build.rs`); `None` when the build does not know it.
pub const COMMIT: Option<&str> = option_env!("SEIJI_COMMIT");
