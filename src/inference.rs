//! Providers: one adapter per wire format, mapping the shared item model to
//! its format on the way out and its stream back to `InferenceEvent`s.

mod open_responses;

pub use open_responses::OpenResponses;

use crate::config::ProviderConfig;
use crate::core::{InferenceEvent, InferenceRequest};
use crate::{Error, Result};
use serde_json::Value;
use std::time::Duration;

/// How long a stream may stay silent. Local servers queue requests and can
/// take minutes over a long prompt before the first byte; a stalled turn
/// can always be stopped.
const SILENCE: Duration = Duration::from_secs(600);

/// The HTTP client every provider shares.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder().read_timeout(SILENCE).build().unwrap_or_default()
}

/// The adapter for a provider in `config.json`. One wire format for now;
/// `anthropic-messages` would be the next variant.
#[derive(Debug, Clone)]
pub enum Provider {
    OpenResponses(OpenResponses),
}

impl Provider {
    pub fn make(name: &str, config: &ProviderConfig, client: &reqwest::Client) -> Result<Provider> {
        match config.format.as_str() {
            "open-responses" => {
                let base_url = base_url(name, config)?;
                Ok(Provider::OpenResponses(OpenResponses::new(name, &base_url, headers(config)?, client.clone())))
            }
            other => Err(Error::UnsupportedWireFormat(other.into())),
        }
    }

    /// Streams one request, calling `on_event` for each event in order.
    /// An error from `on_event` ends the stream with it.
    pub async fn stream(
        &self,
        request: &InferenceRequest,
        on_event: impl FnMut(InferenceEvent) -> Result<()>,
    ) -> Result<()> {
        match self {
            Provider::OpenResponses(provider) => provider.stream(request, on_event).await,
        }
    }

    /// Whether the model can be offered tools. When it can't, requests
    /// carry none and the instructions don't mention any.
    pub fn supports_tools(&self) -> bool {
        true
    }
}

/// The models a provider says it serves (`GET <baseURL>/models`), which
/// every OpenAI-style server answers.
pub async fn discover_models(name: &str, config: &ProviderConfig, client: &reqwest::Client) -> Result<Vec<String>> {
    if config.format != "open-responses" {
        return Err(Error::UnsupportedWireFormat(format!("{} model discovery", config.format)));
    }
    let url = format!("{}/models", base_url(name, config)?);
    let list = get_json(client, &url, &headers(config)?).await?;
    let mut ids: Vec<String> = list["data"]
        .as_array()
        .map(|models| models.iter().filter_map(|model| model["id"].as_str().map(String::from)).collect())
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn base_url(name: &str, config: &ProviderConfig) -> Result<String> {
    config.base_url.as_ref().map(|url| url.trim_end_matches('/').to_string()).ok_or_else(|| Error::InvalidConfig {
        file: "config.json".into(),
        reason: format!("provider “{name}” needs a baseURL"),
    })
}

fn headers(config: &ProviderConfig) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    for (name, value) in &config.headers {
        headers.push((name.clone(), value.resolve()?));
    }
    if let Some(key) = &config.api_key {
        headers.push(("Authorization".into(), format!("Bearer {}", key.resolve()?)));
    }
    Ok(headers)
}

/// One server-sent event.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental parser for `text/event-stream`, fed one byte at a time:
/// the blank lines that end an event are significant.
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<String>,
    event: Option<String>,
}

impl SseParser {
    /// Returns an event when `byte` completes one.
    pub fn feed(&mut self, byte: u8) -> Option<SseEvent> {
        if byte != b'\n' {
            self.line.push(byte);
            return None;
        }
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        let line = String::from_utf8_lossy(&self.line).into_owned();
        self.line.clear();
        self.process(&line)
    }

    /// Flushes an event left unterminated when the stream ends.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.line.is_empty() {
            if let Some(event) = self.feed(b'\n') {
                return Some(event);
            }
        }
        self.process("")
    }

    fn process(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            let event = self.event.take();
            if self.data.is_empty() {
                return None;
            }
            let data = std::mem::take(&mut self.data).join("\n");
            return Some(SseEvent { event, data });
        }
        if line.starts_with(':') {
            return None; // a comment, or a keep-alive
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => self.data.push(value.into()),
            "event" => self.event = Some(value.into()),
            _ => {} // id, retry: not needed
        }
        None
    }
}

/// POSTs `body` and calls `on_event` with each server-sent event.
pub async fn event_stream(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    mut on_event: impl FnMut(SseEvent) -> Result<()>,
) -> Result<()> {
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        // serde_json's maps are sorted, so the same history always encodes
        // to the same bytes, which keeps providers' prompt caches warm.
        .body(body.to_string());
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let mut response = request.send().await.map_err(|error| translate(error, url, false))?;
    check(&mut response).await?;

    let mut parser = SseParser::default();
    while let Some(chunk) = response.chunk().await.map_err(|error| translate(error, url, true))? {
        for &byte in chunk.iter() {
            if let Some(event) = parser.feed(byte) {
                on_event(event)?;
            }
        }
    }
    if let Some(event) = parser.finish() {
        on_event(event)?;
    }
    Ok(())
}

pub async fn get_json(client: &reqwest::Client, url: &str, headers: &[(String, String)]) -> Result<Value> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let mut response = request.send().await.map_err(|error| translate(error, url, false))?;
    check(&mut response).await?;
    let bytes = response.bytes().await.map_err(|error| translate(error, url, true))?;
    serde_json::from_slice(&bytes).map_err(|error| Error::Provider(format!("Unexpected answer from {url}: {error}")))
}

/// Fails with the server's own message when the status isn't a success.
async fn check(response: &mut reqwest::Response) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let mut body = Vec::new();
    while body.len() < 4000 {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    Err(Error::Http { status: status.as_u16(), body: describe(&body) })
}

/// The message inside a JSON error body (`{"error": {"message": …}}`, the
/// shape OpenAI-style servers share), or the raw text.
pub fn describe(body: &[u8]) -> String {
    let message = serde_json::from_slice::<Value>(body).ok().and_then(|value| match &value["error"] {
        Value::String(message) => Some(message.clone()),
        error => error["message"].as_str().map(String::from),
    });
    message.unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(2000)]).into_owned())
}

/// Says which provider stopped answering, rather than the HTTP client's
/// networking terms: most providers are local servers.
fn translate(error: reqwest::Error, url: &str, midway: bool) -> Error {
    let endpoint = endpoint(url);
    if error.is_timeout() {
        Error::ProviderTimedOut { endpoint }
    } else if error.is_connect() || error.is_request() || error.is_body() || error.is_decode() {
        Error::ProviderUnreachable { endpoint, midway }
    } else {
        Error::Provider(error.to_string())
    }
}

/// `host:port` of a URL.
fn endpoint(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<SseEvent> {
        let mut parser = SseParser::default();
        let mut events: Vec<SseEvent> = text.bytes().filter_map(|byte| parser.feed(byte)).collect();
        events.extend(parser.finish());
        events
    }

    #[test]
    fn sse_events() {
        let events = parse(": keep-alive\r\nevent: a\r\ndata: one\r\ndata:two\r\n\r\ndata: {\"x\":1}\n\n\ndata: tail");
        assert_eq!(
            events,
            vec![
                SseEvent { event: Some("a".into()), data: "one\ntwo".into() },
                SseEvent { event: None, data: "{\"x\":1}".into() },
                SseEvent { event: None, data: "tail".into() },
            ]
        );
    }

    #[test]
    fn error_bodies() {
        assert_eq!(describe(br#"{"error": {"message": "model not found"}}"#), "model not found");
        assert_eq!(describe(br#"{"error": "bad"}"#), "bad");
        assert_eq!(describe(b"plain"), "plain");
    }

    #[test]
    fn endpoints() {
        assert_eq!(endpoint("http://localhost:8080/v1/responses"), "localhost:8080");
        assert_eq!(endpoint("https://api.openai.com/v1/models"), "api.openai.com");
    }

    #[tokio::test]
    async fn an_absent_server_is_unreachable() {
        // A port nothing listens on: bind one, then let it go.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/v1/responses");
        let error = event_stream(&client(), &url, &[], &Value::Null, |_| Ok(())).await.unwrap_err();
        assert_eq!(error, Error::ProviderUnreachable { endpoint: format!("127.0.0.1:{port}"), midway: false });
        assert_eq!(
            error.to_string(),
            format!("Couldn't reach the provider at 127.0.0.1:{port}. Make sure it's running.")
        );
    }
}
