//! Opt-in Claude Code bridge. Protocol adapted from softcery/claude-code-voice-relay (MIT).
// The parallel ports will consume the private interfaces below.
#![allow(dead_code)]

pub mod news;
pub mod server;
pub mod sessions;
pub mod tools;

use crate::settings::{get_settings, write_settings, AppSettings};
use serde::Serialize;
use specta::Type;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};

pub const STATUS_EVENT: &str = "claude-relay-status";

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
    lifecycle: tokio::sync::Mutex<Option<server::ServerHandle>>,
}

impl ClaudeRelay {
    pub fn new(port: u16) -> Self {
        Self {
            shared: Arc::new(Mutex::new(RelayData::new(port))),
            edits: Mutex::new(()),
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
        let mut server = relay.lifecycle.lock().await;
        if let Some(handle) = server.take() {
            handle.stop().await;
        }
    }
}

/// Serialize reconciliation and read the latest settings after taking the lock.
/// The server skeleton fails closed, so no listener or prune task is started.
pub async fn apply_settings(app: &AppHandle) {
    let relay = app.state::<ClaudeRelay>();
    let mut server = relay.lifecycle.lock().await;
    let settings = get_settings(app);
    let port = settings.claude_relay_port;
    {
        let mut data = relay.shared.lock().unwrap_or_else(|e| e.into_inner());
        data.progress_seconds = settings.claude_relay_progress_seconds.clamp(10, 300);
    }
    if let Some(handle) = server.as_ref() {
        if settings.claude_relay_enabled && handle.port() == port {
            emit_status(app);
            return;
        }
    }
    if let Some(handle) = server.take() {
        handle.stop().await;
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
    }
    emit_status(app);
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
