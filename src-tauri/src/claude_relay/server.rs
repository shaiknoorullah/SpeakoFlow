//! Loopback protocol from softcery/claude-code-voice-relay (MIT).
//! See docs/claude-relay-design.md for the route and shutdown contracts.
use super::Shared;
use std::{path::PathBuf, sync::Arc, time::Duration};

pub const SESSION_HEADER: &str = "x-claude-session";
pub const POLL: Duration = Duration::from_secs(25);
pub const REOPEN: Duration = Duration::from_secs(60);
pub const BODY_LIMIT: usize = 256 * 1024;

/// Host actions are synchronous requests. The desktop host queues window work.
pub trait Host: Send + Sync {
    fn call_live(&self) -> bool;
    fn show_panel(&self);
    fn open_call(&self);
    fn show_settings(&self);
    fn status_changed(&self);
}

#[derive(Clone)]
pub struct RouterState {
    pub shared: Shared,
    pub host: Arc<dyn Host>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartError {
    PortInUse,
    Other(String),
}

/// Owns the listener and the prune task for exactly one server generation.
pub struct ServerHandle {
    port: u16,
}

impl ServerHandle {
    /// Actual bound port, including when tests request an ephemeral port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wake long-polls before joining the listener and pruner.
    pub async fn stop(self) {}
}

/// Bind only 127.0.0.1. Tests supply port zero and a temporary token path.
pub async fn start(
    _state: RouterState,
    _port: u16,
    _token_path: PathBuf,
) -> Result<ServerHandle, StartError> {
    Err(StartError::Other(
        "Claude Code relay is unavailable in this build".into(),
    ))
}
