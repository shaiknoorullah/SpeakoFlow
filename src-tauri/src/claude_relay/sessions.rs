//! Session and polling interfaces adapted from softcery/claude-code-voice-relay (MIT).
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

pub const LIVE: Duration = Duration::from_secs(5);
pub const STALE: Duration = Duration::from_secs(90);
pub const HOLD: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandKind {
    Task,
    Abort,
    Context,
}

pub const TASK: CommandKind = CommandKind::Task;
pub const ABORT: CommandKind = CommandKind::Abort;
pub const CONTEXT: CommandKind = CommandKind::Context;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Command {
    pub kind: CommandKind,
    pub text: String,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<Command>,
    history_wanted: bool,
}

/// Clone the Arc under the registry lock, then await next outside it.
#[derive(Default)]
pub struct CommandQueue {
    state: Mutex<QueueState>,
    ready: Notify,
}

/// A reservation of the FIFO head. Drop before commit must release it for redelivery.
pub struct Delivery {
    queue: Arc<CommandQueue>,
    command: Command,
}

impl Delivery {
    pub fn command(&self) -> &Command {
        &self.command
    }

    pub fn commit(self) {}
}

impl CommandQueue {
    /// None means a timeout or closure. Only commit removes a reserved command.
    pub async fn next(self: &Arc<Self>, _wait: Duration) -> Option<Delivery> {
        None
    }
}

/// Mutable flags are protected by RelayData. Poll bookkeeping belongs to the queue.
#[derive(Default)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub folder: Option<PathBuf>,
    pub running: bool,
    pub waiting: bool,
    pub stopping: bool,
    pub restarting: bool,
    pub queue: Arc<CommandQueue>,
}

impl Session {
    pub fn live(&self) -> bool {
        false
    }

    pub fn stale(&self) -> bool {
        false
    }

    pub fn send(&self, _kind: CommandKind, _text: &str) {}

    /// Shared with the delivery lease so commit can clear it outside the registry.
    pub fn history_wanted(&self) -> bool {
        self.queue
            .state
            .lock()
            .is_ok_and(|state| state.history_wanted)
    }

    pub fn want_history(&self) {}
}

/// Keyed by the plugin's session id. Names are display and voice labels only.
#[derive(Default)]
pub struct Sessions {
    by_id: HashMap<String, Session>,
}

impl Sessions {
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.by_id.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.by_id.get_mut(id)
    }

    /// Returns the session and whether this link is new.
    pub fn link(&mut self, id: &str, name: &str, cwd: &str) -> (&mut Session, bool) {
        let new = !self.by_id.contains_key(id);
        let session = self.by_id.entry(id.to_owned()).or_insert_with(|| Session {
            id: id.to_owned(),
            name: name.to_owned(),
            folder: (!cwd.is_empty()).then(|| PathBuf::from(cwd)),
            ..Session::default()
        });
        (session, new)
    }

    pub fn unlink(&mut self, id: &str) -> bool {
        self.by_id.remove(id).is_some()
    }

    /// Keep an already quoted task for the next new link from this folder.
    pub fn hold(&mut self, _folder: &Path, _task: String) {}

    /// Consume a matching hold after any history request has been queued.
    pub fn release(&mut self, _id: &str) {}

    /// Removed ids let the caller discard associated progress and refresh status.
    pub fn prune(&mut self) -> Vec<String> {
        Vec::new()
    }

    pub fn all(&self) -> Vec<&Session> {
        self.by_id.values().collect()
    }

    pub fn live(&self) -> Vec<&Session> {
        Vec::new()
    }

    pub fn folders(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Resolve a spoken name, or the sole live session when omitted.
    pub fn find(&mut self, _name: &str) -> Result<&mut Session, String> {
        Err(
            "no Claude Code session polls the bridge. Tell the operator to run /voice-relay."
                .into(),
        )
    }

    pub fn unique(&self, name: &str) -> String {
        name.to_owned()
    }
}

/// Shared spoken-name normalization for sessions and project folders.
pub fn key(name: &str) -> String {
    name.to_owned()
}
