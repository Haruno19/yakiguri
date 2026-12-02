//! The Open Responses wire format (`POST /responses`), spoken by llama.cpp's
//! llama-server, Ollama, LM Studio, vLLM, OpenAI and others.
//!
//! Always stateless: `store: false`, no `previous_response_id`. Local
//! runtimes only implement the stateless flavour, and the database is the
//! source of truth anyway.

use super::event_stream;
use crate::core::{
    InferenceEvent, InferenceRequest, Message, Payload, Reasoning, Role, StopReason, ToolCall, Usage,
};
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct OpenResponses {
    pub name: String,
    url: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
}

impl OpenResponses {
    pub fn new(name: &str, base_url: &str, headers: Vec<(String, String)>, client: reqwest::Client) -> Self {
        OpenResponses { name: name.into(), url: format!("{base_url}/responses"), headers, client }
    }

    pub async fn stream(
        &self,
        request: &InferenceRequest,
        mut on_event: impl FnMut(InferenceEvent) -> Result<()>,
    ) -> Result<()> {
        let mut decoder = Decoder::new(&self.name);
        let mut done = false;
        event_stream(&self.client, &self.url, &self.headers, &body(request, &self.name), |sse| {
            if done || sse.data == "[DONE]" {
                done = true;
                return Ok(());
            }
            for event in decoder.decode(&sse.data)? {
                on_event(event)?;
            }
            Ok(())
        })
        .await
    }
}

pub fn body(request: &InferenceRequest, provider: &str) -> Value {
    let mut body = json!({
        "model": request.model,
        "instructions": request.instructions,
        "input": request.items.iter().filter_map(|item| input(item, provider)).collect::<Vec<_>>(),
        "stream": true,
        "store": false,
    });
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|tool| {
                json!({"type": "function", "name": tool.name, "description": tool.description, "parameters": tool.parameters})
            })
            .collect();
    }
    if let Some(max) = request.max_output_tokens {
        body["max_output_tokens"] = json!(max);
    }
    if let Some(effort) = &request.reasoning_effort {
        body["reasoning"] = json!({"effort": effort});
    }
    body
}

fn input(payload: &Payload, provider: &str) -> Option<Value> {
    Some(match payload {
        Payload::Message(message) => {
            let part = if message.role == Role::User { "input_text" } else { "output_text" };
            json!({"type": "message", "role": message.role.as_str(), "content": [{"type": part, "text": message.text}]})
        }
        // Only worth sending back when there's opaque state to resume from,
        // and only to the provider that produced it.
        Payload::Reasoning(reasoning) => {
            let opaque = reasoning.opaque.as_ref().filter(|_| reasoning.provider.as_deref() == Some(provider))?;
            json!({"type": "reasoning", "summary": [], "encrypted_content": opaque})
        }
        Payload::ToolCall(call) => {
            json!({"type": "function_call", "call_id": call.id, "name": call.name, "arguments": call.arguments})
        }
        Payload::ToolResult(result) => {
            json!({"type": "function_call_output", "call_id": result.call_id, "output": result.output})
        }
        Payload::Compaction(compaction) => json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": format!("Summary of the conversation so far:\n\n{}", compaction.summary)}
        ]}),
    })
}

/// Turns Open Responses stream events into `InferenceEvent`s.
pub struct Decoder {
    provider: String,
    /// Argument deltas name the output item; calls are tracked by call id.
    call_ids: HashMap<String, String>,
    saw_tool_call: bool,
}

impl Decoder {
    pub fn new(provider: &str) -> Decoder {
        Decoder { provider: provider.into(), call_ids: HashMap::new(), saw_tool_call: false }
    }

    pub fn decode(&mut self, data: &str) -> Result<Vec<InferenceEvent>> {
        let event: Value = serde_json::from_str(data)
            .map_err(|error| Error::Provider(format!("Unreadable event from the provider: {error}")))?;
        let text = |key: &str| event[key].as_str().map(String::from);
        Ok(match event["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => text("delta").map(InferenceEvent::TextDelta).into_iter().collect(),
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                text("delta").map(InferenceEvent::ReasoningDelta).into_iter().collect()
            }
            "response.output_item.added" => {
                let item = &event["item"];
                match (item["type"].as_str(), item["call_id"].as_str(), item["name"].as_str()) {
                    (Some("function_call"), Some(call_id), Some(name)) => {
                        if let Some(id) = item["id"].as_str() {
                            self.call_ids.insert(id.into(), call_id.into());
                        }
                        vec![InferenceEvent::ToolCallStarted { call_id: call_id.into(), name: name.into() }]
                    }
                    _ => vec![],
                }
            }
            "response.function_call_arguments.delta" => {
                let call_id = event["item_id"].as_str().and_then(|id| self.call_ids.get(id));
                match (call_id, text("delta")) {
                    (Some(call_id), Some(delta)) => {
                        vec![InferenceEvent::ToolCallArgumentsDelta { call_id: call_id.clone(), delta }]
                    }
                    _ => vec![],
                }
            }
            "response.output_item.done" => match self.payload(&event["item"]) {
                Some(payload) => {
                    self.saw_tool_call |= matches!(payload, Payload::ToolCall(_));
                    vec![InferenceEvent::ItemCompleted(payload)]
                }
                None => vec![],
            },
            "response.completed" => {
                let stop = if self.saw_tool_call { StopReason::ToolUse } else { StopReason::EndTurn };
                usage(&event["response"]).into_iter().chain([InferenceEvent::Finished(stop)]).collect()
            }
            "response.incomplete" => {
                let reason = event["response"]["incomplete_details"]["reason"].as_str().unwrap_or("incomplete");
                let stop =
                    if reason == "max_output_tokens" { StopReason::MaxTokens } else { StopReason::Other(reason.into()) };
                usage(&event["response"]).into_iter().chain([InferenceEvent::Finished(stop)]).collect()
            }
            "response.failed" => {
                let message = event["response"]["error"]["message"].as_str().unwrap_or("The response failed.");
                return Err(Error::Provider(message.into()));
            }
            "error" => {
                let message = text("message")
                    .or_else(|| event["error"]["message"].as_str().map(String::from))
                    .unwrap_or_else(|| "The provider reported an error.".into());
                return Err(Error::Provider(message));
            }
            _ => vec![],
        })
    }

    fn payload(&self, item: &Value) -> Option<Payload> {
        let texts = |key: &str| -> Vec<String> {
            item[key]
                .as_array()
                .map(|parts| parts.iter().filter_map(|part| part["text"].as_str().map(String::from)).collect())
                .unwrap_or_default()
        };
        match item["type"].as_str()? {
            "message" => Some(Payload::Message(Message::assistant(texts("content").concat()))),
            "function_call" => Some(Payload::ToolCall(ToolCall {
                id: item["call_id"].as_str()?.into(),
                name: item["name"].as_str()?.into(),
                arguments: item["arguments"].as_str().unwrap_or("{}").into(),
            })),
            "reasoning" => {
                let text = [texts("summary"), texts("content")].concat().join("\n\n");
                // llama.cpp sends an empty string when there's nothing to resume from.
                let opaque = item["encrypted_content"].as_str().filter(|opaque| !opaque.is_empty()).map(String::from);
                if text.is_empty() && opaque.is_none() {
                    return None;
                }
                let provider = opaque.as_ref().map(|_| self.provider.clone());
                Some(Payload::Reasoning(Reasoning { text, opaque, provider }))
            }
            _ => None,
        }
    }
}

fn usage(response: &Value) -> Option<InferenceEvent> {
    let usage = response.get("usage").filter(|usage| usage.is_object())?;
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    Some(InferenceEvent::Usage(Usage {
        input_tokens: count(&usage["input_tokens"]),
        output_tokens: count(&usage["output_tokens"]),
        reasoning_tokens: count(&usage["output_tokens_details"]["reasoning_tokens"]),
        cached_input_tokens: count(&usage["input_tokens_details"]["cached_tokens"]),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Compaction, ToolResult, ToolSpec};

    #[test]
    fn requests() {
        let request = InferenceRequest {
            model: "m".into(),
            instructions: "be brief".into(),
            items: vec![
                Payload::Compaction(Compaction { summary: "earlier".into(), through_item_id: None }),
                Payload::Message(Message::user("hi")),
                Payload::Reasoning(Reasoning { text: "t".into(), opaque: Some("o".into()), provider: Some("other".into()) }),
                Payload::Reasoning(Reasoning { text: "t".into(), opaque: Some("o".into()), provider: Some("p".into()) }),
                Payload::ToolCall(ToolCall { id: "c".into(), name: "shell".into(), arguments: "{}".into() }),
                Payload::ToolResult(ToolResult { call_id: "c".into(), output: "ok".into(), is_error: false }),
                Payload::Message(Message::assistant("done")),
            ],
            tools: vec![ToolSpec { name: "shell".into(), description: "d".into(), parameters: json!({"type": "object"}) }],
            max_output_tokens: Some(100),
            reasoning_effort: Some("low".into()),
        };
        let body = body(&request, "p");
        assert_eq!(
            body["input"],
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Summary of the conversation so far:\n\nearlier"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "reasoning", "summary": [], "encrypted_content": "o"},
                {"type": "function_call", "call_id": "c", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c", "output": "ok"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]},
            ])
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["max_output_tokens"], 100);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["store"], false);
        // Sorted keys: the same request is always the same bytes.
        assert!(body.to_string().starts_with(r#"{"input":"#));
    }

    #[test]
    fn streams() {
        let mut decoder = Decoder::new("p");
        let events: Vec<InferenceEvent> = [
            r#"{"type":"response.reasoning_text.delta","delta":"hm"}"#,
            r#"{"type":"response.output_text.delta","delta":"Hel"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"Hello"}]}}"#,
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc1","call_id":"c1","name":"shell"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"{\"a"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"shell","arguments":"{\"a\":1}"}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","summary":[],"encrypted_content":"enc"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5,"output_tokens_details":{"reasoning_tokens":2}}}}"#,
        ]
        .iter()
        .flat_map(|data| decoder.decode(data).unwrap())
        .collect();
        assert_eq!(
            events,
            vec![
                InferenceEvent::ReasoningDelta("hm".into()),
                InferenceEvent::TextDelta("Hel".into()),
                InferenceEvent::ItemCompleted(Payload::Message(Message::assistant("Hello"))),
                InferenceEvent::ToolCallStarted { call_id: "c1".into(), name: "shell".into() },
                InferenceEvent::ToolCallArgumentsDelta { call_id: "c1".into(), delta: "{\"a".into() },
                InferenceEvent::ItemCompleted(Payload::ToolCall(ToolCall {
                    id: "c1".into(),
                    name: "shell".into(),
                    arguments: "{\"a\":1}".into()
                })),
                InferenceEvent::ItemCompleted(Payload::Reasoning(Reasoning {
                    text: String::new(),
                    opaque: Some("enc".into()),
                    provider: Some("p".into())
                })),
                InferenceEvent::Usage(Usage { input_tokens: 10, output_tokens: 5, reasoning_tokens: 2, cached_input_tokens: 0 }),
                InferenceEvent::Finished(StopReason::ToolUse),
            ]
        );
    }

    #[test]
    fn stream_endings_and_errors() {
        let mut decoder = Decoder::new("p");
        assert_eq!(
            decoder.decode(r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#).unwrap(),
            vec![InferenceEvent::Finished(StopReason::MaxTokens)]
        );
        assert_eq!(
            decoder.decode(r#"{"type":"response.failed","response":{"error":{"message":"boom"}}}"#).unwrap_err(),
            Error::Provider("boom".into())
        );
        assert_eq!(decoder.decode(r#"{"type":"error","message":"nope"}"#).unwrap_err(), Error::Provider("nope".into()));
        assert!(decoder.decode(r#"{"type":"response.created"}"#).unwrap().is_empty());
        let empty = r#"{"type":"response.output_item.done","item":{"type":"reasoning","content":[{"type":"reasoning_text","text":"hm"}],"encrypted_content":""}}"#;
        assert_eq!(
            decoder.decode(empty).unwrap(),
            vec![InferenceEvent::ItemCompleted(Payload::Reasoning(Reasoning { text: "hm".into(), opaque: None, provider: None }))]
        );
    }
}
