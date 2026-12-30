//! Opt-in Claude Code bridge. Protocol adapted from softcery/claude-code-voice-relay (MIT).

pub mod confirm;
pub mod news;
pub mod server;
// Some registry operations are used only by the protocol and queue tests.
#[allow(dead_code)]
pub mod sessions;
pub mod tools;
pub mod trust;

use crate::settings::{get_settings, write_settings, AppSettings};
use serde::Serialize;
use specta::Type;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};

pub const STATUS_EVENT: &str = "claude-relay-status";
/// Carries the work waiting for the operator, or `null` when none does.
pub const CONFIRM_EVENT: &str = "claude-relay-confirm";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
pub enum ClaudeRelayState {
    Off,
    Listening,
    PortInUse,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct ClaudeRelaySession {
    pub name: String,
    pub running: bool,
    pub waiting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct ClaudeRelayStatus {
    pub state: ClaudeRelayState,
    pub port: u16,
    pub detail: Option<String>,
    pub sessions: Vec<ClaudeRelaySession>,
}

/// One short critical section for session flags and their associated news.
/// Never wait for a command, a host callback or a model with this lock held.
pub struct RelayData {
    pub sessions: sessions::Sessions,
    pub news: news::News,
    pub confirm: confirm::Confirmations,
    pub progress_seconds: u32,
    state: ClaudeRelayState,
    port: u16,
    detail: Option<String>,
}

pub type Shared = Arc<Mutex<RelayData>>;

impl RelayData {
    pub fn new(port: u16) -> Self {
        Self {
            sessions: sessions::Sessions::default(),
            news: news::News::default(),
            confirm: confirm::Confirmations::default(),
            progress_seconds: crate::settings::default_claude_relay_progress_seconds(),
            state: ClaudeRelayState::Off,
            port,
            detail: None,
        }
    }

    /// A quiet check need not clone every session or read the settings file.
    pub fn listening(&self) -> bool {
        self.state == ClaudeRelayState::Listening
    }

    /// Unit tests drive the confirmation without a listener.
    fn listening_or_test(&self) -> bool {
        self.listening() || cfg!(test)
    }

    /// Record even a disabled call, so links made after enabling request history.
    pub(crate) fn attach_call(&mut self, session: u32) {
        self.news.on_call_started(session);
        if self.listening() {
            self.request_history();
        }
    }

    fn request_history(&mut self) {
        let mut names = Vec::new();
        for session in self.sessions.all() {
            session.want_history();
            names.push(session.name.clone());
        }
        self.news.note(news::ContextNote::Linked { names });
    }

    fn stop_news(&mut self) {
        self.state = ClaudeRelayState::Off;
        self.news.stop_listener();
        self.confirm.clear();
    }

    /// The proposal to show, dropped once the link it was made for is gone.
    pub(crate) fn confirm_view(&mut self, now: Instant) -> Option<confirm::ConfirmView> {
        let stale = match self.confirm.current(now).map(|p| &p.action) {
            Some(confirm::PendingAction::Send(t) | confirm::PendingAction::Replace(t)) => {
                !self.sessions.same_link(t)
            }
            Some(confirm::PendingAction::Open { generation, .. }) => {
                *generation != self.sessions.generation()
            }
            None => false,
        };
        if stale {
            self.confirm.clear();
        }
        self.confirm.view(now)
    }

    pub fn status(&self) -> ClaudeRelayStatus {
        ClaudeRelayStatus {
            state: self.state,
            port: self.port,
            detail: self.detail.clone(),
            sessions: self
                .sessions
                .all()
                .into_iter()
                .map(|s| ClaudeRelaySession {
                    name: s.name.clone(),
                    running: s.running,
                    waiting: s.waiting,
                })
                .collect(),
        }
    }
}

/// Process-wide state. Only the lifecycle lock may span a server start or stop.
pub struct ClaudeRelay {
    pub shared: Shared,
    edits: Mutex<()>,
    exiting: AtomicBool,
    lifecycle: tokio::sync::Mutex<Option<server::ServerHandle>>,
}

impl ClaudeRelay {
    pub fn new(port: u16) -> Self {
        Self {
            shared: Arc::new(Mutex::new(RelayData::new(port))),
            edits: Mutex::new(()),
            exiting: AtomicBool::new(false),
            lifecycle: tokio::sync::Mutex::new(None),
        }
    }
}

struct AppHost(AppHandle);

impl server::Host for AppHost {
    fn call_live(&self) -> bool {
        crate::voice_conversation::is_active(&self.0)
    }

    fn show_panel(&self) {
        crate::assistant::show_assistant_panel(&self.0);
    }

    fn open_call(&self) {
        crate::assistant::open_assistant_call(&self.0, None);
    }

    fn show_settings(&self) {
        crate::show_main_window(&self.0);
    }

    fn status_changed(&self) {
        emit_status(&self.0);
    }
}

/// Publish a fresh snapshot after releasing the registry lock.
pub fn emit_status(app: &AppHandle) {
    let _ = app.emit(STATUS_EVENT, claude_relay_status(app.clone()));
    emit_confirm(app);
}

fn emit_confirm(app: &AppHandle) {
    let _ = app.emit(CONFIRM_EVENT, claude_relay_pending_confirm(app.clone()));
}

/// Put a proposal away when the surface or conversation it belongs to ends.
pub(crate) fn drop_confirmation(app: &AppHandle) {
    let Some(relay) = app.try_state::<ClaudeRelay>() else {
        return;
    };
    let cleared = relay
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .confirm
        .clear();
    if cleared {
        emit_confirm(app);
    }
}

/// The work waiting for the operator's confirmation, if any.
#[tauri::command]
#[specta::specta]
pub fn claude_relay_pending_confirm(app: AppHandle) -> Option<confirm::ConfirmView> {
    let relay = app.try_state::<ClaudeRelay>()?;
    let mut data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
    data.confirm_view(Instant::now())
}

/// The operator's Send button: queue exactly the stored text that was shown.
#[tauri::command]
#[specta::specta]
pub async fn claude_relay_confirm(app: AppHandle, id: u32, task: String) -> Result<(), String> {
    let result = tools::confirm(&app, id, &task).await;
    emit_status(&app);
    result.map(|_| ())
}

/// The operator's Cancel button.
#[tauri::command]
#[specta::specta]
pub fn claude_relay_cancel_confirm(app: AppHandle, id: u32) {
    if let Some(relay) = app.try_state::<ClaudeRelay>() {
        relay
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .confirm
            .cancel(id);
    }
    emit_confirm(&app);
}

/// Start only after the voice and assistant states are managed.
pub fn init(app: &AppHandle) {
    if get_settings(app).claude_relay_enabled {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { apply_settings(&app).await });
    }
}

/// Release this process's listener without changing the saved preference.
pub async fn shutdown(app: &AppHandle) {
    if let Some(relay) = app.try_state::<ClaudeRelay>() {
        relay.exiting.store(true, Ordering::SeqCst);
        let mut server = relay.lifecycle.lock().await;
        relay
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_news();
        if let Some(handle) = server.take() {
            handle.stop().await;
        }
    }
}

/// Serialize reconciliation and read the latest settings after taking the lock.
pub async fn apply_settings(app: &AppHandle) {
    let relay = app.state::<ClaudeRelay>();
    let mut server = relay.lifecycle.lock().await;
    if relay.exiting.load(Ordering::SeqCst) {
        return;
    }
    let settings = get_settings(app);
    let port = settings.claude_relay_port;
    {
        let mut data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
        data.progress_seconds = settings.claude_relay_progress_seconds.clamp(10, 300);
    }
    if let Some(handle) = server.as_ref() {
        if settings.claude_relay_enabled && handle.port() == port && !handle.stopping() {
            emit_status(app);
            return;
        }
    }
    // Close the claim gate before waiting for in-flight HTTP handlers.
    relay
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .stop_news();
    if let Some(handle) = server.take() {
        handle.stop().await;
        // An HTTP handler already past its shutdown check may have accepted
        // a notice while the old listener drained.
        relay
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_news();
    }
    if relay.exiting.load(Ordering::SeqCst) {
        return;
    }
    let (state, detail) = if !settings.claude_relay_enabled {
        (ClaudeRelayState::Off, None)
    } else {
        let result = match app.path().home_dir() {
            Ok(home) if port >= 1024 => {
                let router = server::RouterState {
                    shared: relay.shared.clone(),
                    host: Arc::new(AppHost(app.clone())),
                };
                server::start(router, port, home.join(".config/voice-relay/token")).await
            }
            Ok(_) => Err(server::StartError::Other("Invalid relay port".into())),
            Err(_) => Err(server::StartError::Other(
                "Home directory unavailable".into(),
            )),
        };
        match result {
            Ok(handle) => {
                monitor_listener(app.clone(), &handle);
                *server = Some(handle);
                (ClaudeRelayState::Listening, None)
            }
            Err(server::StartError::PortInUse) => (ClaudeRelayState::PortInUse, None),
            Err(server::StartError::Other(message)) => (ClaudeRelayState::Error, Some(message)),
        }
    };
    {
        let mut data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
        data.state = state;
        data.port = port;
        data.detail = detail;
        if data.listening() && data.news.delivered() {
            data.request_history();
        } else if !data.listening() {
            data.news.stop_listener();
        }
    }
    emit_status(app);
}

fn monitor_listener(app: AppHandle, handle: &server::ServerHandle) {
    let generation = handle.generation();
    let mut stopped = handle.subscribe_to_shutdown();
    tauri::async_runtime::spawn(async move {
        if stopped.wait_for(|value| *value).await.is_err() {
            return;
        }
        let relay = app.state::<ClaudeRelay>();
        let mut server = relay.lifecycle.lock().await;
        // Apply and shutdown take the old handle before signalling it.
        if relay.exiting.load(Ordering::SeqCst)
            || !server
                .as_ref()
                .is_some_and(|handle| handle.generation() == generation)
        {
            return;
        }
        if let Some(handle) = server.take() {
            handle.stop().await;
        }
        {
            let mut data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
            data.news.stop_listener();
            data.state = ClaudeRelayState::Error;
            data.detail = Some("Claude Code relay listener stopped".to_owned());
        }
        emit_status(&app);
    });
}

async fn update(app: AppHandle, edit: impl FnOnce(&mut AppSettings) + Send) -> Result<(), String> {
    {
        let relay = app.state::<ClaudeRelay>();
        let _edit = relay
            .edits
            .lock()
            .map_err(|_| "Relay settings lock unavailable")?;
        let mut settings = get_settings(&app);
        edit(&mut settings);
        write_settings(&app, settings);
    }
    apply_settings(&app).await;
    let _ = app.emit("assistant-settings-changed", ());
    Ok(())
}

/// Read the relay state and the linked sessions.
#[tauri::command]
#[specta::specta]
pub fn claude_relay_status(app: AppHandle) -> ClaudeRelayStatus {
    let relay = app.state::<ClaudeRelay>();
    let data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
    data.status()
}

/// Enable or disable the Claude Code relay.
#[tauri::command]
#[specta::specta]
pub async fn set_claude_relay_enabled(app: AppHandle, enabled: bool) -> Result<(), String> {
    update(app, |s| s.claude_relay_enabled = enabled).await
}

/// Set the loopback port for the Claude Code relay.
#[tauri::command]
#[specta::specta]
pub async fn set_claude_relay_port(app: AppHandle, port: u16) -> Result<(), String> {
    if port < 1024 {
        return Err("Relay port must be between 1024 and 65535".into());
    }
    update(app, |s| s.claude_relay_port = port).await
}

/// Set the optional parent directory of Claude Code projects.
#[tauri::command]
#[specta::specta]
pub async fn set_claude_relay_projects_dir(
    app: AppHandle,
    projects_dir: Option<String>,
) -> Result<(), String> {
    update(app, |s| s.claude_relay_projects_dir = projects_dir).await
}

/// Set the optional terminal command used to open Claude Code.
#[tauri::command]
#[specta::specta]
pub async fn set_claude_relay_terminal(
    app: AppHandle,
    terminal: Option<String>,
) -> Result<(), String> {
    update(app, |s| s.claude_relay_terminal = terminal).await
}

/// Set the minimum interval between spoken progress updates.
#[tauri::command]
#[specta::specta]
pub async fn set_claude_relay_progress_seconds(app: AppHandle, seconds: u32) -> Result<(), String> {
    if !(10..=300).contains(&seconds) {
        return Err("Relay progress interval must be between 10 and 300 seconds".into());
    }
    update(app, |s| s.claude_relay_progress_seconds = seconds).await
}
