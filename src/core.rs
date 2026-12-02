//! The domain types every part shares: items, requests and what providers
//! stream back.

use crate::{Error, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Seconds since 1970, as dates are stored.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Formats a date in the local time zone with `strftime`.
pub fn format_date(seconds: f64, format: &str) -> String {
    let time = seconds as libc::time_t;
    let format = std::ffi::CString::new(format).unwrap_or_default();
    let mut buffer = [0u8; 128];
    // SAFETY: `tm` is filled by localtime_r before strftime reads it, and
    // strftime writes at most `buffer.len()` bytes.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&time, &mut tm);
        let length = libc::strftime(buffer.as_mut_ptr().cast(), buffer.len(), format.as_ptr(), &tm);
        String::from_utf8_lossy(&buffer[..length]).into_owned()
    }
}

/// Identifies a model as `<provider>/<model>`.
///
/// The provider is everything before the first slash; the model id is
/// everything after it, slashes included (`openrouter/meta/llama-4`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        ModelRef { provider: provider.into(), model: model.into() }
    }

    pub fn parse(string: &str) -> Option<ModelRef> {
        let (provider, model) = string.split_once('/')?;
        (!provider.is_empty() && !model.is_empty()).then(|| ModelRef::new(provider, model))
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

impl Serialize for ModelRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ModelRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let string = String::deserialize(deserializer)?;
        ModelRef::parse(&string)
            .ok_or_else(|| serde::de::Error::custom(format!("expected \"<provider>/<model>\", got \"{string}\"")))
    }
}

/// One entry in a conversation.
///
/// A conversation is an ordered list of items, modelled after the Open
/// Responses item types. Every provider adapter converts to and from this
/// shape, which is what makes switching model mid-conversation possible.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: Uuid,
    pub conversation_id: Uuid,
    /// The turn that produced this item. `None` only for summaries made on
    /// request, outside a turn.
    pub turn_id: Option<Uuid>,
    pub created_at: f64,
    pub payload: Payload,
}

impl Item {
    pub fn new(conversation_id: Uuid, turn_id: Option<Uuid>, payload: Payload) -> Item {
        Item { id: Uuid::new_v4(), conversation_id, turn_id, created_at: now(), payload }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Message(Message),
    Reasoning(Reasoning),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    /// Replaces the items it covers when the next request is built.
    Compaction(Compaction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub text: String,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Message {
        Message { role: Role::User, text: text.into() }
    }

    pub fn assistant(text: impl Into<String>) -> Message {
        Message { role: Role::Assistant, text: text.into() }
    }
}

/// Stored the Open Responses way, as a list of content parts, as Kuri
/// stores messages: text parts are all there is.
#[derive(Serialize, Deserialize)]
struct StoredMessage {
    role: Role,
    content: Vec<StoredPart>,
}

#[derive(Serialize, Deserialize)]
struct StoredPart {
    #[serde(rename = "type", default = "text_type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

fn text_type() -> String {
    "text".into()
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        StoredMessage { role: self.role, content: vec![StoredPart { kind: text_type(), text: Some(self.text.clone()) }] }
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let stored = StoredMessage::deserialize(deserializer)?;
        Ok(Message { role: stored.role, text: stored.content.into_iter().filter_map(|part| part.text).collect() })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reasoning {
    /// What the provider let us read: raw reasoning or a summary of it.
    pub text: String,
    /// Provider data that must be sent back unchanged for the model to
    /// resume its reasoning. Only meaningful to the provider that produced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque: Option<String>,
    /// The provider that produced `opaque`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolCall {
    /// The provider's call id; the matching `ToolResult` carries the same one.
    pub id: String,
    pub name: String,
    /// The arguments as the model produced them: JSON text, not yet validated.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    #[serde(rename = "callID")]
    pub call_id: String,
    pub output: String,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
}

/// A summary standing in for the start of a conversation.
///
/// The item is appended at the end like any other, but it replaces only
/// the items up to and including `through_item_id`; the ones after that
/// stay verbatim. That keeps storage append-only while the latest exchange
/// survives compaction word for word.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Compaction {
    pub summary: String,
    /// The last item the summary covers. `None`: everything before this item.
    #[serde(rename = "throughItemID", default, skip_serializing_if = "Option::is_none")]
    pub through_item_id: Option<Uuid>,
}

impl Payload {
    /// The stable name of the payload's case, as stored in the database.
    pub fn kind(&self) -> &'static str {
        match self {
            Payload::Message(_) => "message",
            Payload::Reasoning(_) => "reasoning",
            Payload::ToolCall(_) => "toolCall",
            Payload::ToolResult(_) => "toolResult",
            Payload::Compaction(_) => "compaction",
        }
    }

    /// The text worth indexing for search.
    pub fn searchable_text(&self) -> String {
        match self {
            Payload::Message(message) => message.text.clone(),
            Payload::Reasoning(reasoning) => reasoning.text.clone(),
            Payload::ToolCall(call) => format!("{} {}", call.name, call.arguments),
            Payload::ToolResult(result) => result.output.clone(),
            Payload::Compaction(compaction) => compaction.summary.clone(),
        }
    }

    /// Encodes the payload alone; `kind` says how to decode it.
    pub fn encoded_body(&self) -> String {
        let value = match self {
            Payload::Message(value) => serde_json::to_string(value),
            Payload::Reasoning(value) => serde_json::to_string(value),
            Payload::ToolCall(value) => serde_json::to_string(value),
            Payload::ToolResult(value) => serde_json::to_string(value),
            Payload::Compaction(value) => serde_json::to_string(value),
        };
        value.unwrap_or_default()
    }

    pub fn decode(kind: &str, body: &str) -> Result<Payload> {
        fn parse<T: serde::de::DeserializeOwned>(body: &str) -> Result<T> {
            serde_json::from_str(body).map_err(|error| Error::Database(error.to_string()))
        }
        Ok(match kind {
            "message" => Payload::Message(parse(body)?),
            "reasoning" => Payload::Reasoning(parse(body)?),
            "toolCall" => Payload::ToolCall(parse(body)?),
            "toolResult" => Payload::ToolResult(parse(body)?),
            "compaction" => Payload::Compaction(parse(body)?),
            _ => return Err(Error::UnknownItemKind(kind.into())),
        })
    }
}

/// What a tool looks like to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
}

/// Everything a provider needs for one request.
///
/// Stateless towards providers: `items` is the full history the model
/// should see, rebuilt from the database each time.
#[derive(Debug, Clone, Default)]
pub struct InferenceRequest {
    pub model: String,
    pub instructions: String,
    pub items: Vec<Payload>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: Option<u64>,
    /// Provider-defined effort level ("low", "medium", "high"), if supported.
    pub reasoning_effort: Option<String>,
}

/// The stream every provider adapter produces, whatever its wire format.
///
/// Deltas are for display. Completed items are what gets persisted: the
/// engine never reassembles deltas itself.
#[derive(Debug, Clone, PartialEq)]
pub enum InferenceEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallStarted { call_id: String, name: String },
    ToolCallArgumentsDelta { call_id: String, delta: String },
    ItemCompleted(Payload),
    Usage(Usage),
    Finished(StopReason),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_input_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Cancelled,
    Other(String),
}

impl StopReason {
    pub fn as_str(&self) -> &str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::ToolUse => "tool_use",
            StopReason::MaxTokens => "max_tokens",
            StopReason::Cancelled => "cancelled",
            StopReason::Other(value) => value,
        }
    }

    pub fn parse(value: &str) -> StopReason {
        match value {
            "end_turn" => StopReason::EndTurn,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "cancelled" => StopReason::Cancelled,
            other => StopReason::Other(other.into()),
        }
    }
}

/// How a tool may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolPolicy {
    Allow,
    Ask,
    Deny,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_refs_split_at_the_first_slash() {
        let reference = ModelRef::parse("openrouter/meta/llama-4").unwrap();
        assert_eq!(reference.provider, "openrouter");
        assert_eq!(reference.model, "meta/llama-4");
        assert_eq!(reference.to_string(), "openrouter/meta/llama-4");
        assert!(ModelRef::parse("nope").is_none());
        assert!(ModelRef::parse("/model").is_none());
        assert!(ModelRef::parse("provider/").is_none());
    }

    #[test]
    fn payloads_round_trip_in_kuris_shapes() {
        let payloads = [
            Payload::Message(Message::user("hi")),
            Payload::Reasoning(Reasoning { text: "hmm".into(), opaque: Some("x".into()), provider: Some("p".into()) }),
            Payload::ToolCall(ToolCall { id: "c1".into(), name: "shell".into(), arguments: "{}".into() }),
            Payload::ToolResult(ToolResult { call_id: "c1".into(), output: "ok".into(), is_error: true }),
            Payload::Compaction(Compaction { summary: "s".into(), through_item_id: Some(Uuid::new_v4()) }),
        ];
        for payload in payloads {
            let body = payload.encoded_body();
            assert_eq!(Payload::decode(payload.kind(), &body).unwrap(), payload);
        }
        assert_eq!(
            Payload::Message(Message::user("hi")).encoded_body(),
            r#"{"role":"user","content":[{"type":"text","text":"hi"}]}"#
        );
        assert!(Payload::ToolResult(ToolResult { call_id: "c".into(), output: "o".into(), is_error: false })
            .encoded_body()
            .contains("\"callID\""));
    }

    #[test]
    fn messages_join_their_text_parts() {
        let body = r#"{"role":"assistant","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}"#;
        assert_eq!(Payload::decode("message", body).unwrap(), Payload::Message(Message::assistant("ab")));
    }
}
