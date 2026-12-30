//! Loopback protocol from softcery/claude-code-voice-relay (MIT).
// The error side of these handlers is the HTTP response itself.
#![allow(clippy::result_large_err)]
use super::{
    news::{ContextNote, NewsItem, NewsKind, STOPPED},
    sessions::{self, CommandQueue, Delivery},
    RelayData, Shared,
};
use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN},
        HeaderMap, HeaderName, HeaderValue, StatusCode,
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

pub const SESSION_HEADER: &str = "x-claude-session";
pub const POLL: Duration = Duration::from_secs(25);
pub const REOPEN: Duration = Duration::from_secs(60);
pub const BODY_LIMIT: usize = 256 * 1024;
const PRUNE_INTERVAL: Duration = Duration::from_secs(15);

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
    shutdown: watch::Sender<bool>,
    serve: JoinHandle<()>,
    prune: JoinHandle<()>,
}

impl ServerHandle {
    /// Actual bound port, including when tests request an ephemeral port.
    pub fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn generation(&self) -> tokio::task::Id {
        self.serve.id()
    }

    pub(super) fn stopping(&self) -> bool {
        *self.shutdown.borrow()
    }

    pub(super) fn subscribe_to_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Wake long-polls before joining the listener and pruner.
    pub async fn stop(mut self) {
        self.shutdown.send_replace(true);
        let _ = tokio::join!(&mut self.serve, &mut self.prune);
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

struct ServerState {
    router: RouterState,
    authorization: HeaderValue,
    hosts: [String; 2],
    origins: [String; 2],
    poll: Duration,
    shutdown: watch::Receiver<bool>,
    last_opened: Mutex<Option<Instant>>,
    /// Sessions disconnected by another session's `/voice-relay quit`, and
    /// whether each one's last request was a command poll. The unchanged plugin
    /// relinks by itself right after a poll is refused; `/voice-relay` run again
    /// links without one.
    quit: Mutex<HashMap<String, bool>>,
}

type StateRef = Arc<ServerState>;

/// Bind only 127.0.0.1. Tests supply port zero and a temporary token path.
pub async fn start(
    state: RouterState,
    port: u16,
    token_path: PathBuf,
) -> Result<ServerHandle, StartError> {
    start_with_poll(state, port, token_path, POLL).await
}

pub(crate) async fn start_with_poll(
    state: RouterState,
    port: u16,
    token_path: PathBuf,
    poll: Duration,
) -> Result<ServerHandle, StartError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => StartError::PortInUse,
            _ => StartError::Other("Could not bind the Claude Code relay listener".into()),
        })?;
    let port = listener
        .local_addr()
        .map_err(|_| StartError::Other("Could not read the Claude Code relay port".into()))?
        .port();
    let authorization = tokio::task::spawn_blocking(move || read_or_create_token(&token_path))
        .await
        .map_err(|_| StartError::Other("Could not load the Claude Code relay token".into()))??;
    let (shutdown, stopped) = watch::channel(false);
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let origins = hosts.each_ref().map(|host| format!("http://{host}"));
    let service = Arc::new(ServerState {
        router: state.clone(),
        authorization,
        hosts,
        origins,
        poll,
        shutdown: stopped.clone(),
        last_opened: Mutex::new(None),
        quit: Mutex::new(HashMap::new()),
    });
    let routes = Router::new()
        .route("/claude/health", get(health))
        .route("/claude/link", post(link))
        .route("/claude/unlink", post(unlink))
        .route("/claude/next", get(next_command))
        .route("/claude/progress", post(notice))
        .route("/claude/context", post(notice))
        .route("/claude/typed", post(notice))
        .route("/claude/waiting", post(notice))
        .route("/claude/answer", post(notice))
        .route("/desktop/state", get(desktop_state))
        .route("/desktop/open", post(desktop_open))
        .route("/desktop/quit", post(desktop_quit))
        .layer(middleware::from_fn_with_state(service.clone(), guard))
        .with_state(service);
    let prune = tokio::spawn(prune_sessions(state.clone(), stopped.clone()));
    let serve_shutdown = shutdown.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, routes)
            .with_graceful_shutdown(wait_for_shutdown(stopped))
            .await;
        serve_shutdown.send_replace(true);
        clear_sessions(&state);
    });
    Ok(ServerHandle {
        port,
        shutdown,
        serve,
        prune,
    })
}

async fn wait_for_shutdown(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stopped| *stopped).await;
}

async fn prune_sessions(state: RouterState, stopped: watch::Receiver<bool>) {
    let mut timer =
        tokio::time::interval_at(tokio::time::Instant::now() + PRUNE_INTERVAL, PRUNE_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let shutdown = wait_for_shutdown(stopped);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => return,
            _ = timer.tick() => {
                let changed = {
                    let mut data = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    let removed = data.sessions.prune();
                    refresh_linked(&mut data, &removed)
                };
                if changed {
                    state.host.status_changed();
                }
            }
        }
    }
}

fn read_or_create_token(path: &Path) -> Result<HeaderValue, StartError> {
    let unreadable = || StartError::Other("Could not read the Claude Code relay token".into());
    let read = || {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::other("expected a token file"));
        }
        fs::read_to_string(path)
    };
    let token = match read() {
        Ok(token) => token,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let create_error =
                || StartError::Other("Could not create the Claude Code relay token".into());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|_| create_error())?;
            }
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random).map_err(|_| create_error())?;
            let token = random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path) {
                Ok(mut file) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        file.set_permissions(fs::Permissions::from_mode(0o600))
                            .map_err(|_| create_error())?;
                    }
                    file.write_all(token.as_bytes())
                        .map_err(|_| create_error())?;
                    token
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    read().map_err(|_| unreadable())?
                }
                Err(_) => return Err(create_error()),
            }
        }
        Err(_) => return Err(unreadable()),
    };
    let token = token.trim();
    if token.is_empty() {
        return Err(StartError::Other(
            "The Claude Code relay token is empty".into(),
        ));
    }
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        StartError::Other("The Claude Code relay token cannot be used in an HTTP header".into())
    })?;
    authorization.set_sensitive(true);
    Ok(authorization)
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Option<&[u8]> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let first = values.next()?;
    values.next().is_none().then(|| first.as_bytes())
}

async fn guard(State(state): State<StateRef>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let local_host = single_header(headers, HOST)
        .is_some_and(|given| state.hosts.iter().any(|host| given == host.as_bytes()));
    let local_origin = !headers.contains_key(ORIGIN)
        || single_header(headers, ORIGIN).is_some_and(|given| {
            state
                .origins
                .iter()
                .any(|origin| given == origin.as_bytes())
        });
    if !local_host || !local_origin {
        return (
            StatusCode::FORBIDDEN,
            "expected a request from this computer",
        )
            .into_response();
    }
    if request.uri().path() != "/claude/health" {
        let given = single_header(headers, AUTHORIZATION).unwrap_or_default();
        if !bool::from(given.ct_eq(state.authorization.as_bytes())) {
            return error(
                StatusCode::UNAUTHORIZED,
                "authorization: expected 'Bearer <the token file>'",
            );
        }
    }
    // Cancel waits and unfinished request bodies before graceful HTTP shutdown joins them.
    tokio::select! {
        biased;
        _ = wait_for_shutdown(state.shutdown.clone()) => StatusCode::NO_CONTENT.into_response(),
        response = next.run(request) => response,
    }
}

fn error(status: StatusCode, detail: impl AsRef<str>) -> Response {
    (status, Json(json!({"detail": detail.as_ref()}))).into_response()
}

fn session_id(headers: &HeaderMap) -> Result<String, Response> {
    headers
        .get(SESSION_HEADER)
        .and_then(|id| id.to_str().ok())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "x-claude-session: expected a Claude Code session id",
            )
        })
}

fn unlinked() -> Response {
    error(
        StatusCode::CONFLICT,
        "x-claude-session: expected a linked session",
    )
}

fn linked(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<(String, Arc<CommandQueue>), Response> {
    let id = session_id(headers)?;
    let data = state
        .router
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let queue = data
        .sessions
        .get(&id)
        .map(|session| session.queue.clone())
        .ok_or_else(unlinked)?;
    Ok((id, queue))
}

async fn read_body(body: Body) -> Result<Vec<u8>, Response> {
    let too_large = || error(StatusCode::PAYLOAD_TOO_LARGE, "body: exceeds 256 KiB");
    if body.size_hint().lower() > BODY_LIMIT as u64 {
        return Err(too_large());
    }
    let mut data = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| error(StatusCode::BAD_REQUEST, "body: expected JSON"))?;
        if chunk.len() > BODY_LIMIT - data.len() {
            return Err(too_large());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

async fn object(body: Body) -> Result<Map<String, Value>, Response> {
    let bytes = read_body(body).await?;
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(value) => Err(error(
            StatusCode::BAD_REQUEST,
            format!("body: expected a JSON object, got {}", python_type(&value)),
        )),
        Err(_) => Err(error(StatusCode::BAD_REQUEST, "body: expected JSON")),
    }
}

fn text<'a>(
    body: &'a Map<String, Value>,
    field: &str,
    default: Option<&'a str>,
) -> Result<&'a str, Response> {
    match body.get(field) {
        None if default.is_some() => Ok(default.unwrap_or_default()),
        Some(Value::String(text)) => Ok(text),
        value => Err(error(
            StatusCode::BAD_REQUEST,
            format!(
                "{field}: expected a string, got {}",
                value.map_or("NoneType", python_type)
            ),
        )),
    }
}

fn refresh_linked(data: &mut RelayData, removed: &[String]) -> bool {
    if removed.is_empty() {
        return false;
    }
    for id in removed {
        data.news.drop_for_session(id);
    }
    note_linked(data);
    true
}

fn note_linked(data: &mut RelayData) {
    data.news.note(ContextNote::Linked {
        names: data
            .sessions
            .all()
            .into_iter()
            .map(|s| s.name.clone())
            .collect(),
    });
}

fn clear_sessions(state: &RouterState) {
    {
        let mut data = state.shared.lock().unwrap_or_else(|e| e.into_inner());
        let removed = data.sessions.clear();
        data.confirm.clear();
        if !refresh_linked(&mut data, &removed) {
            note_linked(&mut data);
        }
    }
    state.host.status_changed();
}

async fn health(request: Request) -> Result<Json<Value>, Response> {
    read_body(request.into_body()).await?;
    Ok(Json(json!({"service": "voice-relay", "problems": []})))
}

async fn link(State(state): State<StateRef>, request: Request) -> Result<Json<Value>, Response> {
    let (parts, body) = request.into_parts();
    let body = object(body).await?;
    let id = session_id(&parts.headers)?;
    let name = text(&body, "name", None)?;
    let cwd = text(&body, "cwd", Some(""))?.to_owned();
    let folder = if cwd.is_empty() {
        None
    } else {
        tokio::task::spawn_blocking(move || sessions::resolve_cwd(&cwd))
            .await
            .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "could not resolve cwd"))?
    };
    {
        let mut quit = state.quit.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(polled) = quit.get_mut(&id) {
            if std::mem::take(polled) {
                return Err(error(
                    StatusCode::CONFLICT,
                    "voice link quit: run /voice-relay to link again",
                ));
            }
            quit.remove(&id);
        }
    }
    let (name, new) = {
        let mut data = state
            .router
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let call_live = data.news.delivered();
        let (session, new) = data.sessions.link_resolved(&id, name, folder);
        let name = session.name.clone();
        if new {
            if call_live {
                session.want_history();
            }
            note_linked(&mut data);
            data.sessions.release(&id);
        }
        (name, new)
    };
    if new {
        state.router.host.status_changed();
    }
    Ok(Json(json!({"name": name})))
}

async fn unlink(State(state): State<StateRef>, request: Request) -> Result<StatusCode, Response> {
    let id = session_id(request.headers())?;
    state
        .quit
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    let queue = state
        .router
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sessions
        .get(&id)
        .map(|session| session.queue.clone());
    read_body(request.into_body()).await?;
    let removed = {
        let mut data = state
            .router
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let same_link = queue.is_some_and(|queue| {
            data.sessions
                .get(&id)
                .is_some_and(|session| Arc::ptr_eq(&session.queue, &queue))
        });
        if same_link && data.sessions.unlink(&id) {
            data.news.drop_for_session(&id);
            note_linked(&mut data);
            true
        } else {
            false
        }
    };
    if removed {
        state.router.host.status_changed();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn next_command(
    State(state): State<StateRef>,
    request: Request,
) -> Result<Response, Response> {
    if let Ok(id) = session_id(request.headers()) {
        let mut quit = state.quit.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(polled) = quit.get_mut(&id) {
            *polled = true;
        }
    }
    let (id, queue) = linked(&state, request.headers())?;
    read_body(request.into_body()).await?;
    let delivery = queue.next(state.poll).await;
    let still_linked = state
        .router
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sessions
        .get(&id)
        .is_some_and(|session| Arc::ptr_eq(&session.queue, &queue));
    if !still_linked {
        return Err(unlinked());
    }
    match delivery {
        Some(delivery) => delivery_response(delivery),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

fn delivery_response(delivery: Delivery) -> Result<Response, Response> {
    let bytes = serde_json::to_vec(delivery.command()).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not encode command",
        )
    })?;
    // Dropping the response before HTTP polls the body releases the reservation.
    let body = Body::from_stream(stream::once(async move {
        if delivery.commit() {
            Ok(Bytes::from(bytes))
        } else {
            Err(io::Error::other(
                "Claude Code session unlinked before delivery",
            ))
        }
    }));
    Ok(([(CONTENT_TYPE, "application/json")], body).into_response())
}

enum Notice {
    Progress,
    Context,
    Typed,
    Waiting,
    Answer,
}

async fn notice(State(state): State<StateRef>, request: Request) -> Result<StatusCode, Response> {
    let (id, queue) = linked(&state, request.headers())?;
    let (kind, field) = match request.uri().path() {
        "/claude/progress" => (Notice::Progress, "line"),
        "/claude/context" => (Notice::Context, "history"),
        "/claude/typed" => (Notice::Typed, "text"),
        "/claude/waiting" => (Notice::Waiting, "action"),
        "/claude/answer" => (Notice::Answer, "answer"),
        _ => return Err(StatusCode::NOT_FOUND.into_response()),
    };
    let body = object(request.into_body()).await;
    let (accepted, changed) = {
        let mut data = state
            .router
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let session = data
            .sessions
            .get_mut(&id)
            .filter(|session| Arc::ptr_eq(&session.queue, &queue))
            .ok_or_else(unlinked)?;
        let text = text(&body?, field, None)?.to_owned();
        let name = session.name.clone();
        let previous = (session.running, session.waiting);
        let stopped = matches!(kind, Notice::Answer) && session.stopping && text == STOPPED;
        match kind {
            Notice::Progress => {
                session.running = true;
                session.waiting = false;
            }
            Notice::Typed => session.running = true,
            Notice::Waiting => session.waiting = true,
            Notice::Answer => {
                session.running = stopped && session.restarting;
                session.waiting = false;
                session.stopping = false;
                session.restarting = false;
            }
            Notice::Context => {}
        }
        let changed = previous != (session.running, session.waiting);
        let news = &mut data.news;
        if matches!(kind, Notice::Waiting | Notice::Answer) {
            news.drop_for_session(&id);
        }
        let accepted = match kind {
            Notice::Context => news.note(ContextNote::History {
                session_id: id,
                name,
                text,
            }),
            Notice::Typed => news.note(ContextNote::Typed {
                session_id: id,
                name,
                text,
            }),
            Notice::Answer if stopped => true,
            Notice::Progress | Notice::Waiting | Notice::Answer => {
                let progress = matches!(kind, Notice::Progress);
                let kind = match kind {
                    Notice::Progress => NewsKind::Progress,
                    Notice::Waiting => NewsKind::Waiting,
                    _ => NewsKind::Answer,
                };
                let delivered = news.push(NewsItem {
                    session_id: id,
                    name,
                    kind,
                    text,
                });
                progress || delivered
            }
        };
        (accepted, changed)
    };
    if changed {
        state.router.host.status_changed();
    }
    Ok(if accepted {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::ACCEPTED
    })
}

async fn desktop_state(
    State(state): State<StateRef>,
    request: Request,
) -> Result<Json<Value>, Response> {
    read_body(request.into_body()).await?;
    let voice = state.router.host.call_live();
    let sessions = state
        .router
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .status()
        .sessions;
    Ok(Json(json!({
        "voice": voice, "muted": false, "sessions": sessions, "problems": 0, "config": ""
    })))
}

async fn desktop_open(
    State(state): State<StateRef>,
    request: Request,
) -> Result<StatusCode, Response> {
    let from_plugin = request.headers().contains_key(SESSION_HEADER);
    let body = object(request.into_body()).await?;
    match text(&body, "page", None)? {
        "settings" => state.router.host.show_settings(),
        "client" => {
            {
                let mut opened = state.last_opened.lock().unwrap_or_else(|e| e.into_inner());
                if from_plugin && opened.is_some_and(|last| last.elapsed() < REOPEN) {
                    return Ok(StatusCode::NO_CONTENT);
                }
                *opened = Some(Instant::now());
            }
            if state.router.host.call_live() {
                state.router.host.show_panel();
            } else {
                state.router.host.open_call();
            }
        }
        _ => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "page: expected client or settings",
            ))
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn desktop_quit(
    State(state): State<StateRef>,
    request: Request,
) -> Result<StatusCode, Response> {
    // The session that asked has turned its own link off already.
    let asking = session_id(request.headers()).ok();
    read_body(request.into_body()).await?;
    {
        let data = state
            .router
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut quit = state.quit.lock().unwrap_or_else(|e| e.into_inner());
        for session in data.sessions.all() {
            if Some(&session.id) != asking.as_ref() {
                quit.insert(session.id.clone(), true);
            }
        }
        if let Some(asking) = &asking {
            quit.remove(asking);
        }
    }
    clear_sessions(&state.router);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_relay::sessions::{CONTEXT, TASK};
    use reqwest::{Client, Method, RequestBuilder};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tempfile::TempDir;

    const TOKEN: &str = "test-relay-token";
    const SHORT: Duration = Duration::from_millis(25);
    const PROMPT: Duration = Duration::from_secs(2);
    const ID: &str = "session-1";

    #[derive(Default)]
    struct FakeHost {
        live: AtomicBool,
        panels: AtomicUsize,
        calls: AtomicUsize,
        settings: AtomicUsize,
        status: AtomicUsize,
    }

    impl Host for FakeHost {
        fn call_live(&self) -> bool {
            self.live.load(Ordering::SeqCst)
        }
        fn show_panel(&self) {
            self.panels.fetch_add(1, Ordering::SeqCst);
        }
        fn open_call(&self) {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
        fn show_settings(&self) {
            self.settings.fetch_add(1, Ordering::SeqCst);
        }
        fn status_changed(&self) {
            self.status.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn router(host: Arc<FakeHost>) -> RouterState {
        RouterState {
            shared: Arc::new(Mutex::new(RelayData::new(0))),
            host,
        }
    }

    struct Fixture {
        _temp: TempDir,
        handle: ServerHandle,
        state: RouterState,
        host: Arc<FakeHost>,
        client: Client,
    }

    impl Fixture {
        async fn start(poll: Duration) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("token");
            fs::write(&path, TOKEN).unwrap();
            let host = Arc::new(FakeHost::default());
            let state = router(host.clone());
            let handle = start_with_poll(state.clone(), 0, path, poll).await.unwrap();
            Self {
                _temp: temp,
                handle,
                state,
                host,
                client: Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
            }
        }

        fn request(&self, method: Method, path: &str) -> RequestBuilder {
            let port = self.handle.port();
            self.client
                .request(method, format!("http://127.0.0.1:{port}{path}"))
                .header(HOST, format!("localhost:{port}"))
        }

        fn claude(&self, method: Method, path: &str, id: &str) -> RequestBuilder {
            self.request(method, path)
                .bearer_auth(TOKEN)
                .header(SESSION_HEADER, id)
        }

        async fn link(&self, id: &str, name: &str) -> Value {
            let response = self
                .claude(Method::POST, "/claude/link", id)
                .json(&json!({"name": name}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            response.json().await.unwrap()
        }

        fn queue(&self, id: &str) -> Arc<CommandQueue> {
            self.state
                .shared
                .lock()
                .unwrap()
                .sessions
                .get(id)
                .unwrap()
                .queue
                .clone()
        }

        async fn waiting_poll(&self) -> JoinHandle<reqwest::Result<reqwest::Response>> {
            let request = self.claude(Method::GET, "/claude/next", ID);
            let poll = tokio::spawn(request.send());
            let queue = self.queue(ID);
            tokio::time::timeout(PROMPT, async {
                while !queue.is_polling() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            poll
        }
    }

    #[tokio::test]
    async fn refuses_untrusted_hosts_and_origins_on_health_and_routes() {
        let relay = Fixture::start(SHORT).await;
        let url = format!("http://127.0.0.1:{}/claude/health", relay.handle.port());
        let invalid_host = relay
            .client
            .get(url)
            .header(HOST, "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_host.status(), 403);
        assert_eq!(
            invalid_host.text().await.unwrap(),
            "expected a request from this computer"
        );
        let evil = relay
            .claude(Method::POST, "/claude/link", ID)
            .header(ORIGIN, "https://evil.example")
            .json(&json!({"name": "shop"}))
            .send()
            .await
            .unwrap();
        assert_eq!(evil.status(), 403);
        let origin = format!("http://localhost:{}", relay.handle.port());
        let health = relay
            .request(Method::GET, "/claude/health")
            .header(ORIGIN, origin)
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), 200);
        assert_eq!(
            health.json::<Value>().await.unwrap(),
            json!({"service": "voice-relay", "problems": []})
        );
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn every_non_health_route_requires_the_full_bearer_value() {
        let relay = Fixture::start(SHORT).await;
        for (method, path) in [
            (Method::POST, "/claude/link"),
            (Method::POST, "/claude/unlink"),
            (Method::GET, "/claude/next"),
            (Method::POST, "/claude/progress"),
            (Method::POST, "/claude/context"),
            (Method::POST, "/claude/typed"),
            (Method::POST, "/claude/waiting"),
            (Method::POST, "/claude/answer"),
            (Method::GET, "/desktop/state"),
            (Method::POST, "/desktop/open"),
            (Method::POST, "/desktop/quit"),
        ] {
            for auth in [
                None,
                Some("Bearer xest-relay-token"),
                Some("Basic test-relay-token"),
            ] {
                let mut request = relay.request(method.clone(), path);
                if let Some(auth) = auth {
                    request = request.header(AUTHORIZATION, auth);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), 401, "{path}");
                assert_eq!(
                    response.json::<Value>().await.unwrap(),
                    json!({"detail": "authorization: expected 'Bearer <the token file>'"}),
                );
            }
        }
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn creates_and_reuses_only_the_supplied_token_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config/token");
        let state = router(Arc::new(FakeHost::default()));
        let first = start(state.clone(), 0, path.clone()).await.unwrap();
        let token = fs::read_to_string(&path).unwrap();
        assert_eq!(token.len(), 32);
        assert!(token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        first.stop().await;

        let original = format!("  {token}\n");
        fs::write(&path, &original).unwrap();
        let second = start(state.clone(), 0, path.clone()).await.unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let response = client
            .get(format!("http://127.0.0.1:{}/desktop/state", second.port()))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        second.stop().await;

        for invalid in [&b" \n"[..], &[0xff][..]] {
            fs::write(&path, invalid).unwrap();
            assert!(matches!(
                start(state.clone(), 0, path.clone()).await,
                Err(StartError::Other(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
        assert!(matches!(
            start(state, 0, temp.path().to_path_buf()).await,
            Err(StartError::Other(_))
        ));
    }

    #[tokio::test]
    async fn unknown_session_relinks_and_only_known_sessions_accept_notices() {
        let relay = Fixture::start(SHORT).await;
        for (method, path) in [
            (Method::GET, "/claude/next"),
            (Method::POST, "/claude/progress"),
            (Method::POST, "/claude/context"),
            (Method::POST, "/claude/typed"),
            (Method::POST, "/claude/waiting"),
            (Method::POST, "/claude/answer"),
        ] {
            let response = relay
                .claude(method, path, ID)
                .body("{broken")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 409, "{path}");
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({
                    "detail": "x-claude-session: expected a linked session"
                })
            );
        }
        assert_eq!(relay.link(ID, "shop").await, json!({"name":"shop"}));
        assert_eq!(relay.link("other", "shop").await, json!({"name":"shop 2"}));
        assert_eq!(relay.link(ID, "new name").await, json!({"name":"shop"}));
        for (path, field, status) in [
            ("/claude/context", "history", 202),
            ("/claude/typed", "text", 202),
            ("/claude/progress", "line", 204),
            ("/claude/waiting", "action", 202),
            ("/claude/answer", "answer", 202),
        ] {
            let response = relay
                .claude(Method::POST, path, ID)
                .body(json!({field: "ok"}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert!(response.bytes().await.unwrap().is_empty());
        }
        let unlink = || {
            relay
                .claude(Method::POST, "/claude/unlink", ID)
                .body("ignored")
        };
        assert_eq!(unlink().send().await.unwrap().status(), 204);
        assert_eq!(unlink().send().await.unwrap().status(), 204);
        assert_eq!(
            relay
                .claude(Method::GET, "/claude/next", ID)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        assert_eq!(relay.link(ID, "relinked").await, json!({"name":"relinked"}));
        assert_eq!(
            relay
                .claude(Method::GET, "/claude/next", ID)
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn invalid_bodies_are_400_and_oversized_streams_are_413() {
        let relay = Fixture::start(SHORT).await;
        assert_eq!(relay.link(ID, "shop").await, json!({"name": "shop"}));
        for (body, detail) in [
            ("{not json", "body: expected JSON"),
            ("null", "body: expected a JSON object, got NoneType"),
            ("[]", "body: expected a JSON object, got list"),
            ("", "answer: expected a string, got NoneType"),
            (r#"{"answer":false}"#, "answer: expected a string, got bool"),
            (r#"{"answer":123}"#, "answer: expected a string, got int"),
            (r#"{"answer":1.5}"#, "answer: expected a string, got float"),
            (r#"{"answer":{}}"#, "answer: expected a string, got dict"),
        ] {
            let response = relay
                .claude(Method::POST, "/claude/answer", ID)
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"detail": detail})
            );
        }
        let response = relay
            .request(Method::POST, "/claude/link")
            .bearer_auth(TOKEN)
            .body("{broken")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"detail": "body: expected JSON"})
        );
        let response = relay
            .request(Method::POST, "/claude/link")
            .bearer_auth(TOKEN)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({
                "detail": "x-claude-session: expected a Claude Code session id"
            })
        );

        let chunks = stream::iter([
            Ok::<_, io::Error>(vec![b' '; BODY_LIMIT / 2]),
            Ok(vec![b' '; BODY_LIMIT / 2 + 1]),
        ]);
        let response = relay
            .claude(Method::POST, "/claude/answer", ID)
            .body(reqwest::Body::wrap_stream(chunks))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn an_old_request_body_cannot_update_a_relinked_session() {
        let state = Arc::new(ServerState {
            router: router(Arc::new(FakeHost::default())),
            authorization: HeaderValue::from_static("Bearer unused"),
            hosts: ["".into(), "".into()],
            origins: ["".into(), "".into()],
            poll: SHORT,
            shutdown: watch::channel(false).1,
            last_opened: Mutex::new(None),
            quit: Mutex::default(),
        });
        state
            .router
            .shared
            .lock()
            .unwrap()
            .sessions
            .link(ID, "old", "");
        let (send, chunk) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(stream::once(async move {
            Ok::<_, io::Error>(chunk.await.unwrap())
        }));
        let request = Request::builder()
            .uri("/claude/progress")
            .header(SESSION_HEADER, ID)
            .body(body)
            .unwrap();
        let mut pending = Box::pin(notice(State(state.clone()), request));
        assert!(futures_util::poll!(&mut pending).is_pending());
        {
            let mut data = state.router.shared.lock().unwrap();
            assert!(data.sessions.unlink(ID));
            data.sessions.link(ID, "new", "");
        }
        send.send(Bytes::from_static(br#"{"line":"stale"}"#))
            .unwrap();
        let result = pending.await.unwrap_err();
        assert_eq!(result.status(), 409);
        assert!(
            !state
                .router
                .shared
                .lock()
                .unwrap()
                .sessions
                .get(ID)
                .unwrap()
                .running
        );
    }

    #[tokio::test]
    async fn stopped_answer_keeps_a_replacement_running_and_accepts_without_a_call() {
        let relay = Fixture::start(SHORT).await;
        relay.link(ID, "shop").await;
        {
            let mut data = relay.state.shared.lock().unwrap();
            let session = data.sessions.get_mut(ID).unwrap();
            session.running = true;
            session.stopping = true;
            session.waiting = true;
            session.restarting = true;
        }
        let answer = || {
            relay
                .claude(Method::POST, "/claude/answer", ID)
                .json(&json!({"answer": STOPPED}))
        };
        assert_eq!(answer().send().await.unwrap().status(), 204);
        {
            let mut data = relay.state.shared.lock().unwrap();
            let session = data.sessions.get(ID).unwrap();
            assert!(session.running);
            assert!(!session.waiting && !session.stopping && !session.restarting);
            data.news.on_call_started(1);
        }
        assert_eq!(answer().send().await.unwrap().status(), 204);
        assert!(
            !relay
                .state
                .shared
                .lock()
                .unwrap()
                .sessions
                .get(ID)
                .unwrap()
                .running
        );
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn live_link_queues_context_before_a_held_task() {
        let relay = Fixture::start(SHORT).await;
        let cwd = relay._temp.path();
        {
            let mut data = relay.state.shared.lock().unwrap();
            data.news.on_call_started(1);
            data.sessions.hold(cwd, "held quote".into());
        }
        let link = relay
            .claude(Method::POST, "/claude/link", ID)
            .json(&json!({"name": "shop", "cwd": cwd}))
            .send()
            .await
            .unwrap();
        assert_eq!(link.status(), 200);
        for (kind, text) in [(CONTEXT, ""), (TASK, "held quote")] {
            let response = relay
                .claude(Method::GET, "/claude/next", ID)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"kind":kind, "text":text})
            );
        }
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn timeout_returns_an_empty_204_and_dropping_the_http_body_redelivers() {
        let relay = Fixture::start(SHORT).await;
        relay.link(ID, "shop").await;
        let poll = || relay.claude(Method::GET, "/claude/next", ID);
        let empty = poll().send().await.unwrap();
        assert_eq!(empty.status(), 204);
        assert!(empty.bytes().await.unwrap().is_empty());

        let queue = relay.queue(ID);
        relay
            .state
            .shared
            .lock()
            .unwrap()
            .sessions
            .get(ID)
            .unwrap()
            .send(TASK, "retry me");
        let delivery = queue.next(SHORT).await.unwrap();
        drop(delivery_response(delivery).unwrap());
        let response = poll().send().await.unwrap();
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"kind":"task", "text":"retry me"})
        );
        assert_eq!(poll().send().await.unwrap().status(), 204);
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn unlink_wakes_a_waiting_poll() {
        let relay = Fixture::start(POLL).await;
        relay.link(ID, "shop").await;
        let poll = relay.waiting_poll().await;
        assert_eq!(
            relay
                .claude(Method::POST, "/claude/unlink", ID)
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        let response = tokio::time::timeout(PROMPT, poll)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 409);
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn stop_returns_promptly_with_a_poll_waiting() {
        let relay = Fixture::start(POLL).await;
        relay.link(ID, "shop").await;
        let poll = relay.waiting_poll().await;
        tokio::time::timeout(PROMPT, relay.handle.stop())
            .await
            .unwrap();
        let response = tokio::time::timeout(PROMPT, poll)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 204);
        assert!(relay.state.shared.lock().unwrap().sessions.all().is_empty());
    }

    #[tokio::test]
    async fn occupied_port_is_left_alone_and_no_token_is_created() {
        let owner = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = owner.local_addr().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("token");
        let result = start(
            router(Arc::new(FakeHost::default())),
            address.port(),
            path.clone(),
        )
        .await;
        assert!(matches!(result, Err(StartError::PortInUse)));
        assert!(!path.exists());
        let _client = tokio::net::TcpStream::connect(address).await.unwrap();
        assert!(tokio::time::timeout(PROMPT, owner.accept())
            .await
            .unwrap()
            .is_ok());
    }

    #[tokio::test]
    async fn desktop_open_state_and_quit_use_the_host_and_keep_the_listener() {
        let relay = Fixture::start(POLL).await;
        relay.link(ID, "shop").await;
        let open = || {
            relay
                .request(Method::POST, "/desktop/open")
                .bearer_auth(TOKEN)
        };
        assert_eq!(
            open()
                .json(&json!({"page": "client"}))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            open()
                .header(SESSION_HEADER, ID)
                .json(&json!({"page": "client"}))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(relay.host.calls.load(Ordering::SeqCst), 1);
        relay.host.live.store(true, Ordering::SeqCst);
        assert_eq!(
            open()
                .json(&json!({"page": "client"}))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(relay.host.panels.load(Ordering::SeqCst), 1);
        assert_eq!(
            open()
                .json(&json!({"page": "settings"}))
                .send()
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(relay.host.settings.load(Ordering::SeqCst), 1);
        assert_eq!(
            open()
                .json(&json!({"page": "other"}))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        let state = || {
            relay
                .request(Method::GET, "/desktop/state")
                .bearer_auth(TOKEN)
        };
        assert_eq!(
            state().send().await.unwrap().json::<Value>().await.unwrap(),
            json!({
                "voice": true, "muted": false, "sessions": [{"name": "shop", "running": false, "waiting": false}],
                "problems": 0, "config": ""
            })
        );

        let poll = relay.waiting_poll().await;
        let quit = relay
            .request(Method::POST, "/desktop/quit")
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(quit.status(), 204);
        assert_eq!(
            tokio::time::timeout(PROMPT, poll)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .status(),
            409
        );
        let latest: Value = state().send().await.unwrap().json().await.unwrap();
        assert_eq!(latest["voice"], true);
        assert_eq!(latest["sessions"], json!([]));
        relay.handle.stop().await;
    }

    #[tokio::test]
    async fn quit_holds_for_the_other_sessions_until_their_operator_links_again() {
        let relay = Fixture::start(SHORT).await;
        relay.link("asking", "one").await;
        relay.link("other", "two").await;
        let quit = relay
            .claude(Method::POST, "/desktop/quit", "asking")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(quit.status(), 204);
        let poll = || relay.claude(Method::GET, "/claude/next", "other").send();
        let link = || {
            relay
                .claude(Method::POST, "/claude/link", "other")
                .json(&json!({"name": "two"}))
                .send()
        };
        // The plugin's own loop: a refused poll, then a relink, over and over.
        for _ in 0..3 {
            assert_eq!(poll().await.unwrap().status(), 409);
            assert_eq!(link().await.unwrap().status(), 409);
        }
        // /voice-relay links without a poll before it.
        assert_eq!(link().await.unwrap().status(), 200);
        assert_eq!(poll().await.unwrap().status(), 204);
        // The session that asked was never held.
        relay.link("asking", "one").await;
    }
}
