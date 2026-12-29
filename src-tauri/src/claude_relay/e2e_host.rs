//! Server half of `scripts/claude-relay-e2e.ts`: the real listener and the real
//! send and stop tool bodies, driven over stdin. Runs only when asked for.
use super::{send, stop, SendArgs, StopArgs};
use crate::claude_relay::{server, RelayData};
use serde_json::{json, Value};
use std::{
    io::BufRead,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

#[derive(Default)]
struct Host {
    opened: AtomicUsize,
}

impl server::Host for Host {
    fn call_live(&self) -> bool {
        false
    }
    fn show_panel(&self) {}
    fn open_call(&self) {
        self.opened.fetch_add(1, Ordering::SeqCst);
    }
    fn show_settings(&self) {}
    fn status_changed(&self) {}
}

fn reply(value: Value) {
    println!("\nE2E {value}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "driven by scripts/claude-relay-e2e.ts"]
async fn claude_relay_e2e_host() {
    let port: u16 = std::env::var("CLAUDE_RELAY_E2E_PORT")
        .expect("port")
        .parse()
        .expect("numeric port");
    let token = PathBuf::from(std::env::var_os("CLAUDE_RELAY_E2E_TOKEN").expect("token path"));
    let host = Arc::new(Host::default());
    let shared = Arc::new(Mutex::new(RelayData::new(port)));
    let router = server::RouterState {
        shared: shared.clone(),
        host: host.clone(),
    };
    let handle = server::start(router, port, token).await.expect("start");
    reply(json!({"ready": handle.port()}));

    let (lines, mut commands) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    while let Some(line) = commands.recv().await {
        let command: Value = serde_json::from_str(&line).expect("command");
        let field = |name: &str| command[name].as_str().unwrap_or_default().to_owned();
        let result = match field("op").as_str() {
            "send" => send(
                &shared,
                SendArgs {
                    text: field("text"),
                    session: field("session"),
                },
            ),
            "stop" => stop(
                &shared,
                StopArgs {
                    session: field("session"),
                    then: field("then"),
                },
            ),
            "history" => {
                let data = shared.lock().unwrap();
                data.sessions.all().iter().for_each(|s| s.want_history());
                Ok("history wanted".into())
            }
            "state" => Ok(String::new()),
            "exit" => break,
            other => Err(format!("unknown op {other}")),
        };
        let sessions = shared.lock().unwrap().status().sessions;
        reply(json!({
            "ok": result.is_ok(),
            "text": result.unwrap_or_else(|e| e),
            "sessions": sessions,
            "opened": host.opened.load(Ordering::SeqCst),
        }));
    }
    handle.stop().await;
}
