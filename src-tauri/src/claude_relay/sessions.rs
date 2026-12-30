//! Session and polling interfaces adapted from softcery/claude-code-voice-relay (MIT).
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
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

struct QueueState {
    pending: VecDeque<Command>,
    last_poll: Instant,
    polls: usize,
    history_wanted: bool,
    reserved: bool,
    closed: bool,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            last_poll: Instant::now(),
            polls: 0,
            history_wanted: false,
            reserved: false,
            closed: false,
        }
    }
}

impl QueueState {
    fn stale(&self) -> bool {
        self.polls == 0 && self.last_poll.elapsed() > STALE
    }

    fn close(&mut self) {
        self.closed = true;
        self.pending.clear();
        self.history_wanted = false;
    }
}

/// Clone the Arc under the registry lock, then await next outside it.
#[derive(Default)]
pub struct CommandQueue {
    state: Mutex<QueueState>,
    ready: Notify,
}

/// A reservation of the FIFO head. Dropping it makes the command available again.
pub struct Delivery {
    queue: Arc<CommandQueue>,
    command: Command,
    committed: bool,
}

impl Delivery {
    pub fn command(&self) -> &Command {
        &self.command
    }

    /// Commit at HTTP body handoff. A closed queue cannot deliver an old command.
    pub fn commit(mut self) -> bool {
        {
            let mut state = self.queue.lock();
            if state.closed {
                return false;
            }
            state.pending.pop_front();
            if self.command.kind == CONTEXT {
                state.history_wanted = false;
            }
            state.reserved = false;
            self.committed = true;
        }
        self.queue.ready.notify_waiters();
        true
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if !self.committed {
            self.queue.lock().reserved = false;
            self.queue.ready.notify_waiters();
        }
    }
}

/// Update liveness even when the request future is cancelled.
struct Poll<'a>(&'a CommandQueue);

impl Drop for Poll<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.polls -= 1;
        state.last_poll = Instant::now();
    }
}

impl CommandQueue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close(&self) {
        self.lock().close();
        self.ready.notify_waiters();
    }

    fn close_if_stale(&self) -> bool {
        let mut state = self.lock();
        if !state.stale() {
            return false;
        }
        state.close();
        drop(state);
        self.ready.notify_waiters();
        true
    }

    #[cfg(test)]
    pub(super) fn is_polling(&self) -> bool {
        self.lock().polls != 0
    }

    /// None means timeout or closure. Only commit removes the reserved head.
    pub async fn next(self: &Arc<Self>, wait: Duration) -> Option<Delivery> {
        self.lock().polls += 1;
        let _poll = Poll(self);
        tokio::time::timeout(wait, async {
            loop {
                let ready = self.ready.notified();
                tokio::pin!(ready);
                ready.as_mut().enable();
                {
                    let mut state = self.lock();
                    if state.closed {
                        return None;
                    }
                    if !state.reserved {
                        if let Some(command) = state.pending.front().cloned() {
                            state.reserved = true;
                            return Some(Delivery {
                                queue: self.clone(),
                                command,
                                committed: false,
                            });
                        }
                    }
                }
                ready.await;
            }
        })
        .await
        .ok()
        .flatten()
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
        let state = self.queue.lock();
        state.polls > 0 || state.last_poll.elapsed() < LIVE
    }

    pub fn stale(&self) -> bool {
        self.queue.lock().stale()
    }

    pub fn send(&self, kind: CommandKind, text: &str) {
        let mut state = self.queue.lock();
        if state.closed || (kind == CONTEXT && state.history_wanted) {
            return;
        }
        if kind == CONTEXT {
            state.history_wanted = true;
        }
        state.pending.push_back(Command {
            kind,
            text: text.to_owned(),
        });
        drop(state);
        self.queue.ready.notify_waiters();
    }

    /// Shared with the delivery lease so commit can clear it outside the registry.
    pub fn history_wanted(&self) -> bool {
        self.queue.lock().history_wanted
    }

    pub fn want_history(&self) {
        self.send(CONTEXT, "");
    }
}

struct HeldTask {
    text: String,
    since: Instant,
    launch: Option<PendingLaunch>,
}

struct PendingLaunch {
    ticket: Arc<()>,
    linked: Option<(String, Arc<CommandQueue>)>,
}

/// Sessions appear in link order. Their ids also identify their current queue.
#[derive(Default)]
pub struct Sessions {
    linked: Vec<Session>,
    held: HashMap<PathBuf, HeldTask>,
    generation: u64,
}

impl Sessions {
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.linked.iter().find(|session| session.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.linked.iter_mut().find(|session| session.id == id)
    }

    /// Link without a shared lock held when resolving a raw cwd.
    pub fn link(&mut self, id: &str, name: &str, cwd: &str) -> (&mut Session, bool) {
        self.link_resolved(id, name, resolve_cwd(cwd))
    }

    /// The caller resolves cwd before taking the shared lock.
    pub(super) fn link_resolved(
        &mut self,
        id: &str,
        name: &str,
        folder: Option<PathBuf>,
    ) -> (&mut Session, bool) {
        if let Some(index) = self.linked.iter().position(|session| session.id == id) {
            let session = &mut self.linked[index];
            session.queue.lock().last_poll = Instant::now();
            return (session, false);
        }
        let name: String = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(40)
            .collect();
        let name = self.unique(if name.is_empty() { "session" } else { &name });
        let index = self.linked.len();
        self.linked.push(Session {
            id: id.to_owned(),
            name,
            folder,
            ..Session::default()
        });
        (&mut self.linked[index], true)
    }

    pub fn unlink(&mut self, id: &str) -> bool {
        let Some(index) = self.linked.iter().position(|session| session.id == id) else {
            return false;
        };
        self.linked.remove(index).queue.close();
        true
    }

    /// Close every queue and discard every held command.
    pub(super) fn clear(&mut self) -> Vec<String> {
        self.generation = self.generation.wrapping_add(1);
        self.held.clear();
        self.linked
            .drain(..)
            .map(|session| {
                session.queue.close();
                session.id
            })
            .collect()
    }

    /// Distinguish a launch being prepared from the next set of links after a clear.
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// Keep an already quoted task for the next new link from this folder.
    pub fn hold(&mut self, folder: &Path, task: String) {
        self.held.insert(
            resolve_folder(folder),
            HeldTask {
                text: task,
                since: Instant::now(),
                launch: None,
            },
        );
    }

    /// Register before spawning. A link during spawn reserves the task until success.
    pub(super) fn hold_for_launch(&mut self, folder: &Path, text: String) -> Arc<()> {
        let ticket = Arc::new(());
        self.held.insert(
            folder.to_path_buf(),
            HeldTask {
                text,
                since: Instant::now(),
                launch: Some(PendingLaunch {
                    ticket: ticket.clone(),
                    linked: None,
                }),
            },
        );
        ticket
    }

    /// Settle only this launch. On failure, even an early link receives no task.
    pub(super) fn finish_launch(&mut self, folder: &Path, ticket: &Arc<()>, success: bool) -> bool {
        let Some(held) = self.held.get_mut(folder) else {
            return false;
        };
        if !held
            .launch
            .as_ref()
            .is_some_and(|launch| Arc::ptr_eq(&launch.ticket, ticket))
        {
            return false;
        }
        if !success || held.since.elapsed() >= HOLD {
            self.held.remove(folder);
            return false;
        }
        let Some((id, queue)) = held.launch.take().and_then(|launch| launch.linked) else {
            return false;
        };
        let Some(held) = self.held.remove(folder) else {
            return false;
        };
        let Some(session) = self.get_mut(&id).filter(|s| Arc::ptr_eq(&queue, &s.queue)) else {
            return false;
        };
        session.running = true;
        session.send(TASK, &held.text);
        true
    }

    /// Consume a matching hold after any history request has been queued.
    pub fn release(&mut self, id: &str) {
        let Some(session) = self.get(id) else {
            return;
        };
        let Some(folder) = session.folder.clone() else {
            return;
        };
        let queue = session.queue.clone();
        let Some(held) = self.held.get_mut(&folder) else {
            return;
        };
        if held.since.elapsed() >= HOLD {
            self.held.remove(&folder);
            return;
        }
        if let Some(launch) = &mut held.launch {
            launch.linked.get_or_insert_with(|| (id.to_owned(), queue));
            return;
        }
        if let Some(held) = self.held.remove(&folder) {
            if let Some(session) = self.get_mut(id) {
                session.running = true;
                session.send(TASK, &held.text);
            }
        }
    }

    /// Whether a proposal's session is still the link it was made for.
    pub(super) fn same_link(&self, target: &super::confirm::Target) -> bool {
        self.get(&target.id).is_some_and(|session| {
            session.name == target.name && Arc::ptr_eq(&session.queue, &target.queue)
        })
    }

    /// Removed ids let the caller discard associated progress and refresh status.
    pub fn prune(&mut self) -> Vec<String> {
        self.held.retain(|_, held| held.since.elapsed() < HOLD);
        let mut removed = Vec::new();
        self.linked.retain(|session| {
            if session.queue.close_if_stale() {
                removed.push(session.id.clone());
                false
            } else {
                true
            }
        });
        removed
    }

    pub fn all(&self) -> Vec<&Session> {
        self.linked.iter().collect()
    }

    pub fn live(&self) -> Vec<&Session> {
        self.linked
            .iter()
            .filter(|session| session.live())
            .collect()
    }

    pub fn folders(&self) -> Vec<PathBuf> {
        self.linked
            .iter()
            .filter_map(|session| session.folder.clone())
            .collect()
    }

    /// Resolve a spoken name, or the sole live session when omitted.
    pub fn find(&mut self, name: &str) -> Result<&mut Session, String> {
        let mut live: Vec<_> = self
            .linked
            .iter_mut()
            .filter(|session| session.live())
            .collect();
        if live.is_empty() {
            return Err(
                "no Claude Code session polls the bridge. Tell the operator to run /voice-relay."
                    .into(),
            );
        }
        let unnamed = name.trim().is_empty();
        if unnamed && live.len() == 1 {
            return Ok(live.remove(0));
        }
        let names = live
            .iter()
            .map(|session| session.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if unnamed {
            return Err(format!(
                "{} sessions are linked: {names}. Ask the operator which one.",
                live.len()
            ));
        }
        let wanted = key(name);
        live.into_iter()
            .find(|session| key(&session.name) == wanted)
            .ok_or_else(|| {
                format!("no linked session is named {name}. The linked sessions: {names}.")
            })
    }

    pub fn unique(&self, name: &str) -> String {
        let mut unique = name.to_owned();
        let mut count = 1;
        while self.linked.iter().any(|session| session.name == unique) {
            count += 1;
            unique = format!("{name} {count}");
        }
        unique
    }
}

/// Shared spoken-name normalization for sessions and project folders.
pub fn key(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect()
}

pub(super) fn resolve_cwd(cwd: &str) -> Option<PathBuf> {
    (!cwd.is_empty()).then(|| resolve_folder(Path::new(cwd)))
}

fn resolve_folder(folder: &Path) -> PathBuf {
    if let Ok(real) = folder.canonicalize() {
        return real;
    }
    let Ok(absolute) = std::path::absolute(folder) else {
        return folder.to_path_buf();
    };
    // Preserve a missing suffix while resolving existing ancestors and '..'.
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if let Ok(real) = resolved.canonicalize() {
                    resolved = real;
                }
            }
            _ => resolved.push(component),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll as FuturePoll;

    const SHORT: Duration = Duration::from_millis(15);

    #[test]
    fn links_preserve_order_and_unique_names_and_relinks_keep_identity() {
        let mut sessions = Sessions::default();
        let (shop, new) = sessions.link("z", "  Shop\n  Démo ", "");
        assert!(new);
        let queue = shop.queue.clone();
        assert_eq!(shop.name, "Shop Démo");
        assert_eq!(sessions.link("a", "Shop Démo", "").0.name, "Shop Démo 2");
        assert_eq!(sessions.link("x", "   ", "").0.name, "session");
        assert_eq!(
            sessions
                .link("t", &"界".repeat(45), "")
                .0
                .name
                .chars()
                .count(),
            40
        );
        let (shop, new) = sessions.link("z", "Ignored", "/unused");
        assert!(!new);
        assert_eq!(shop.name, "Shop Démo");
        assert!(shop.folder.is_none());
        assert!(Arc::ptr_eq(&queue, &shop.queue));
        assert_eq!(
            sessions
                .all()
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "x", "t"]
        );
        assert_eq!(
            sessions.find("shop DÉMO 2").ok().map(|s| s.id.as_str()),
            Some("a")
        );
    }

    #[tokio::test]
    async fn cancelled_poll_keeps_the_command_and_refreshes_liveness() {
        let session = Session::default();
        session.queue.lock().last_poll = Instant::now() - STALE - LIVE;
        assert!(session.stale());
        let mut poll = Box::pin(session.queue.next(STALE));
        assert!(matches!(
            futures_util::poll!(&mut poll),
            FuturePoll::Pending
        ));
        assert!(session.live());
        assert!(!session.stale());
        session.send(TASK, "first");
        drop(poll);
        assert!(session.live());
        assert!(!session.queue.is_polling());
        let lease = session.queue.next(SHORT).await.unwrap();
        assert_eq!(lease.command().text, "first");
        assert!(lease.commit());
    }

    #[tokio::test]
    async fn a_dropped_lease_wakes_another_poller_and_keeps_fifo_and_history() {
        let session = Session::default();
        session.want_history();
        session.want_history();
        session.send(TASK, "next");
        let delivery = session.queue.next(SHORT).await.unwrap();
        session.want_history();
        assert!(session.history_wanted());
        let mut waiting = Box::pin(session.queue.next(STALE));
        assert!(matches!(
            futures_util::poll!(&mut waiting),
            FuturePoll::Pending
        ));
        drop(delivery);
        let delivery = tokio::time::timeout(SHORT, waiting).await.unwrap().unwrap();
        assert_eq!(delivery.command().kind, CONTEXT);
        assert!(delivery.commit());
        assert!(!session.history_wanted());
        let task = session.queue.next(SHORT).await.unwrap();
        assert_eq!(task.command().text, "next");
        assert!(task.commit());
        assert!(session.queue.next(SHORT).await.is_none());
    }

    #[tokio::test]
    async fn a_held_task_expires_before_the_folder_links() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().canonicalize().unwrap();
        let mut sessions = Sessions::default();
        sessions.hold(&folder, "run the tests".into());
        sessions.held.get_mut(&folder).unwrap().since = Instant::now() - HOLD;

        let (late, _) = sessions.link("late", "late", folder.to_str().unwrap());
        late.want_history();
        sessions.release("late");
        let late = sessions.get("late").unwrap();
        let context = late.queue.next(SHORT).await.unwrap();
        assert_eq!(context.command().kind, CONTEXT);
        assert!(context.commit());
        assert!(!late.running);
        assert!(late.queue.next(SHORT).await.is_none());
        assert!(sessions.held.is_empty());
    }

    #[tokio::test]
    async fn prune_removes_stale_sessions_and_holds_and_closes_old_deliveries() {
        let mut sessions = Sessions::default();
        let queue = sessions.link("old", "old", "").0.queue.clone();
        let fresh = sessions.link("fresh", "fresh", "").0.queue.clone();
        let dead = sessions.get("old").unwrap();
        dead.send(TASK, "old");
        let reserved = queue.next(SHORT).await.unwrap();
        queue.lock().last_poll = Instant::now() - STALE - LIVE;
        sessions.held.insert(
            PathBuf::from("expired"),
            HeldTask {
                text: "expired".into(),
                since: Instant::now() - HOLD,
                launch: None,
            },
        );
        assert_eq!(sessions.prune(), ["old"]);
        assert!(sessions.held.is_empty());
        assert!(!reserved.commit());
        assert!(queue.next(STALE).await.is_none());
        assert!(Arc::ptr_eq(&sessions.get("fresh").unwrap().queue, &fresh));
    }
}
