//! A stub Open Responses server, scripted reply by reply, and an engine
//! in a home folder of its own pointed at it.

#![allow(dead_code)]

use kuri::config::Home;
use kuri::events::{EngineEvent, TurnOutcome};
use kuri::Engine;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedReceiver;

pub enum Reply {
    /// Server-sent events, then the end of the stream.
    Events(Vec<Value>),
    Status(u16, String),
    /// A delta, then silence until the client goes away.
    Hang,
    Delayed(u64, Box<Reply>),
}

pub fn text(text: &str) -> Reply {
    Reply::Events(vec![
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.output_item.done", "item": {"type": "message", "content": [{"type": "output_text", "text": text}]}}),
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10, "output_tokens": 5}}}),
    ])
}

pub fn call(id: &str, name: &str, arguments: &str) -> Reply {
    Reply::Events(vec![
        json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name}}),
        json!({"type": "response.output_item.done", "item": {"type": "function_call", "call_id": id, "name": name, "arguments": arguments}}),
        json!({"type": "response.completed", "response": {}}),
    ])
}

pub struct Stub {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    home: PathBuf,
}

impl Stub {
    pub async fn start(replies: Vec<Reply>) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let recorded = requests.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, recorded.clone(), replies.clone()));
            }
        });
        let home = std::env::temp_dir().join(format!("kuri-test-{}", uuid::Uuid::new_v4()));
        Stub { url, requests, home }
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    /// Waits until the server has received `count` requests.
    pub async fn wait_for_requests(&self, count: usize) {
        for _ in 0..1000 {
            if self.requests.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server never got {count} requests");
    }

    /// An engine whose config.json points at this server, with `extra`
    /// keys added at the top level.
    pub async fn engine(&self, extra: &str) -> (Arc<Engine>, UnboundedReceiver<EngineEvent>) {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::create_dir_all(&self.home).unwrap();
        std::fs::write(
            self.home.join("config.json"),
            format!(
                r#"{{
                  defaultModel: "stub/m",
                  providers: {{
                    stub: {{ format: "open-responses", baseURL: "{url}/v1", discoverModels: true,
                             models: ["m", {{ id: "primary", fallbacks: ["stub/backup"] }}, "backup", {{ id: "small", contextWindow: 600 }}] }},
                    gone: {{ format: "open-responses", baseURL: "http://127.0.0.1:{closed}/v1" }},
                  }},
                  sandbox: {{ image: "kuri-test/absent:0" }},
                  {extra}
                }}"#,
                url = self.url
            ),
        )
        .unwrap();
        let engine = Engine::open(Home::new(&self.home)).await.unwrap();
        let events = engine.events();
        (engine, events)
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Waits for an event that satisfies `predicate`, failing after ten seconds.
pub async fn wait_for(
    events: &mut UnboundedReceiver<EngineEvent>,
    predicate: impl Fn(&EngineEvent) -> bool,
) -> EngineEvent {
    wait_within(Duration::from_secs(10), events, predicate).await
}

pub async fn wait_within(
    limit: Duration,
    events: &mut UnboundedReceiver<EngineEvent>,
    predicate: impl Fn(&EngineEvent) -> bool,
) -> EngineEvent {
    tokio::time::timeout(limit, async {
        loop {
            let event = events.recv().await.expect("the engine went away");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("timed out waiting for an event")
}

/// Waits for a turn to finish, and returns how.
pub async fn finished(events: &mut UnboundedReceiver<EngineEvent>) -> TurnOutcome {
    match wait_for(events, |event| matches!(event, EngineEvent::TurnFinished { .. })).await {
        EngineEvent::TurnFinished { outcome, .. } => outcome,
        _ => unreachable!(),
    }
}

async fn serve(mut socket: TcpStream, requests: Arc<Mutex<Vec<Value>>>, replies: Arc<Mutex<VecDeque<Reply>>>) {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    let header_end = loop {
        let count = socket.read(&mut buffer).await.unwrap_or(0);
        if count == 0 {
            return;
        }
        data.extend_from_slice(&buffer[..count]);
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:").map(|value| value.trim().parse().unwrap_or(0)))
        .unwrap_or(0);
    while data.len() < header_end + length {
        let count = socket.read(&mut buffer).await.unwrap_or(0);
        if count == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..count]);
    }

    if head.starts_with("get") {
        let body = json!({"data": [{"id": "m"}, {"id": "discovered"}]}).to_string();
        respond(&mut socket, 200, "application/json", &body).await;
        return;
    }
    requests.lock().unwrap().push(serde_json::from_slice(&data[header_end..]).unwrap_or(Value::Null));
    let reply = replies.lock().unwrap().pop_front();
    let mut reply = reply.unwrap_or(Reply::Status(500, "no reply scripted".into()));
    loop {
        match reply {
            Reply::Delayed(milliseconds, inner) => {
                tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                reply = *inner;
            }
            Reply::Status(status, body) => return respond(&mut socket, status, "application/json", &body).await,
            Reply::Events(events) => {
                let body: String = events.iter().map(|event| format!("data: {event}\n\n")).collect();
                return respond(&mut socket, 200, "text/event-stream", &body).await;
            }
            Reply::Hang => {
                let delta = json!({"type": "response.output_text.delta", "delta": "Thinking"});
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(format!("{head}data: {delta}\n\n").as_bytes()).await;
                tokio::time::sleep(Duration::from_secs(60)).await;
                return;
            }
        }
    }
}

async fn respond(socket: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} Stub\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}
