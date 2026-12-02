//! Summarizes the start of a conversation into a `compaction` item, so it
//! can go on within the model's context window.

use super::turn::history;
use crate::core::{Compaction, InferenceEvent, InferenceRequest, Item, Message, Payload, Role};
use crate::inference::Provider;
use crate::store::Store;
use crate::tools::prefix;
use crate::{Error, Result};
use uuid::Uuid;

/// Characters of each tool result shown to the summarizer.
const TOOL_RESULT_CHARACTERS: usize = 2_000;

const INSTRUCTIONS: &str = "You are compacting a conversation between a user and Kuri, an AI assistant, so it can \
continue within a limited context. Write the summary that will replace the transcript you're given.

Keep: what the user wants, especially the latest request that's still open; decisions and preferences they \
stated; facts and results established, with names, numbers, paths and code identifiers verbatim; tool calls that \
mattered and what they returned; the current state of any plan; open questions. Drop pleasantries, repetition, and \
dead ends unless they explain a decision.

Write compact notes in the third person (\"The user asked…\", \"Kuri found…\"), in the language of the \
conversation. No preamble.";

pub struct Compactor {
    pub provider: Provider,
    pub model: String,
}

impl Compactor {
    /// Summarizes `items[..cut]` (with any earlier summary they contain)
    /// and stores the result. Returns the compaction item.
    pub async fn compact(
        &self,
        items: &[Item],
        cut: usize,
        conversation_id: Uuid,
        turn_id: Option<Uuid>,
        store: &Store,
    ) -> Result<Item> {
        let request = InferenceRequest {
            model: self.model.clone(),
            instructions: INSTRUCTIONS.into(),
            items: vec![Payload::Message(Message::user(format!(
                "Summarize this conversation:\n\n{}",
                transcript(&history(&items[..cut]))
            )))],
            ..InferenceRequest::default()
        };
        let (mut summary, mut streamed) = (String::new(), String::new());
        self.provider
            .stream(&request, |event| {
                match event {
                    InferenceEvent::TextDelta(delta) => streamed.push_str(&delta),
                    InferenceEvent::ItemCompleted(Payload::Message(message)) => summary.push_str(&message.text),
                    _ => {}
                }
                Ok(())
            })
            .await?;
        if summary.is_empty() {
            summary = streamed;
        }
        let summary = summary.trim();
        if summary.is_empty() {
            return Err(Error::Provider("The model returned an empty summary.".into()));
        }
        let compaction = Compaction { summary: summary.into(), through_item_id: Some(items[cut - 1].id) };
        let item = Item::new(conversation_id, turn_id, Payload::Compaction(compaction));
        store.append(&item)?;
        Ok(item)
    }
}

/// Where to cut so that what's kept fits in `budget` tokens: from the
/// latest user message if possible, so the current exchange stays
/// verbatim; otherwise from the latest point that doesn't separate a tool
/// call from its result. `None` when there's nothing to summarize.
pub fn cut(items: &[Item], budget: usize) -> Option<usize> {
    let start = active_start(items);
    let latest_user = items
        .iter()
        .rposition(|item| matches!(&item.payload, Payload::Message(message) if message.role == Role::User))?;
    let fallback = (latest_user > start).then_some(latest_user);
    if tokens(items[latest_user..].iter().map(|item| &item.payload)) <= budget {
        return fallback;
    }
    // The current exchange alone is too big: keep only its tail.
    let lower = (latest_user + 1).max(start + 1);
    (lower..items.len())
        .find(|&index| {
            !matches!(items[index].payload, Payload::ToolResult(_))
                && tokens(items[index..].iter().map(|item| &item.payload)) <= budget
        })
        .or(fallback)
}

/// The index of the first item not yet covered by a summary.
pub fn active_start(items: &[Item]) -> usize {
    let Some(last) = items.iter().rposition(|item| matches!(item.payload, Payload::Compaction(_))) else { return 0 };
    let Payload::Compaction(compaction) = &items[last].payload else { return 0 };
    compaction
        .through_item_id
        .and_then(|through| items.iter().position(|item| item.id == through))
        .map_or(last, |index| index + 1)
}

/// Plain text for the summarizer: no tool-calling format to trip on.
fn transcript(payloads: &[Payload]) -> String {
    payloads
        .iter()
        .filter_map(|payload| match payload {
            Payload::Message(message) => {
                Some(format!("{}: {}", if message.role == Role::User { "User" } else { "Kuri" }, message.text))
            }
            Payload::ToolCall(call) => Some(format!("Kuri called {} {}", call.name, call.arguments)),
            Payload::ToolResult(result) => {
                let output = if result.output.chars().count() > TOOL_RESULT_CHARACTERS {
                    format!("{} […]", prefix(&result.output, TOOL_RESULT_CHARACTERS))
                } else {
                    result.output.clone()
                };
                Some(format!("{}: {output}", if result.is_error { "Tool error" } else { "Tool result" }))
            }
            Payload::Compaction(compaction) => {
                Some(format!("Summary of the conversation before this point:\n{}", compaction.summary))
            }
            Payload::Reasoning(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A rough token count: about four bytes per token. Good enough to decide
/// when to compact, with margin to spare.
pub fn tokens<'a>(payloads: impl IntoIterator<Item = &'a Payload>) -> usize {
    payloads.into_iter().map(|payload| payload.encoded_body().len()).sum::<usize>() / 4
}

pub fn request_tokens(request: &InferenceRequest) -> usize {
    let tools: usize = request
        .tools
        .iter()
        .map(|tool| tool.name.len() + tool.description.len() + tool.parameters.to_string().len())
        .sum();
    tokens(&request.items) + (request.instructions.len() + tools) / 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ToolCall, ToolResult};

    fn item(payload: Payload) -> Item {
        Item::new(Uuid::nil(), None, payload)
    }

    fn user(text: &str) -> Item {
        item(Payload::Message(Message::user(text)))
    }

    fn assistant(text: &str) -> Item {
        item(Payload::Message(Message::assistant(text)))
    }

    #[test]
    fn cuts_at_the_latest_exchange() {
        let items = vec![user("one"), assistant("two"), user("three"), assistant("four")];
        assert_eq!(cut(&items, usize::MAX), Some(2));
        assert_eq!(cut(&items[..2], usize::MAX), None);
    }

    #[test]
    fn a_huge_exchange_keeps_only_its_tail_without_splitting_calls() {
        let call = ToolCall { id: "c".into(), name: "shell".into(), arguments: "{}".into() };
        let items = vec![
            user("earlier"),
            assistant("ok"),
            user("big"),
            item(Payload::ToolCall(call)),
            item(Payload::ToolResult(ToolResult { call_id: "c".into(), output: "x".repeat(4000), is_error: false })),
            assistant("done"),
        ];
        assert_eq!(cut(&items, 20), Some(5));
    }

    #[test]
    fn summaries_move_the_start() {
        let first = user("a");
        let compaction = item(Payload::Compaction(Compaction { summary: "s".into(), through_item_id: Some(first.id) }));
        let items = vec![first, user("b"), compaction];
        assert_eq!(active_start(&items), 1);
    }
}
