//! `tasklist`: a visible plan for multi-step work.
//!
//! The model sends the whole list on every call. There's no table: the
//! current list is the arguments of the latest successful call, which
//! `current` reads back from the conversation's items.

use super::{ToolOutput, decode};
use crate::Result;
use crate::core::{Item, Payload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub content: String,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Completed,
}

#[derive(Deserialize)]
struct Arguments {
    tasks: Vec<Entry>,
}

pub fn spec() -> (&'static str, Value) {
    (
        "Write the task list for the current work, replacing the previous one. Use it for work with \
         three or more steps. Send the whole list every time, keep exactly one task in_progress while \
         working, and mark tasks completed as soon as they're done.",
        json!({
            "type": "object",
            "properties": {
                "tasks": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "Short imperative phrase."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        },
                        "required": ["content", "status"],
                    },
                },
            },
            "required": ["tasks"],
        }),
    )
}

pub fn run(arguments: &str) -> Result<ToolOutput> {
    let tasks = decode::<Arguments>("tasklist", arguments)?.tasks;
    let in_progress = tasks.iter().filter(|task| task.status == Status::InProgress).count();
    if in_progress > 1 {
        return Ok(ToolOutput::error(format!("Only one task can be in_progress at a time; {in_progress} are.")));
    }
    let done = tasks.iter().filter(|task| task.status == Status::Completed).count();
    Ok(ToolOutput::new(format!("Task list updated: {done}/{} done.", tasks.len())))
}

/// The list carried by one call's arguments, if they're valid.
pub fn entries(arguments: &str) -> Option<Vec<Entry>> {
    serde_json::from_str::<Arguments>(arguments).ok().map(|arguments| arguments.tasks)
}

/// The latest successful task list in a conversation.
pub fn current(items: &[Item]) -> Vec<Entry> {
    let mut failed = HashSet::new();
    for item in items.iter().rev() {
        match &item.payload {
            Payload::ToolResult(result) if result.is_error => {
                failed.insert(result.call_id.as_str());
            }
            Payload::ToolCall(call) if call.name == "tasklist" && !failed.contains(call.id.as_str()) => {
                if let Some(entries) = entries(&call.arguments) {
                    return entries;
                }
            }
            _ => {}
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ToolCall, ToolResult};
    use uuid::Uuid;

    #[test]
    fn the_current_list_is_the_latest_successful_call() {
        let conversation = Uuid::new_v4();
        let call = |id: &str, content: &str| {
            Item::new(
                conversation,
                None,
                Payload::ToolCall(ToolCall {
                    id: id.into(),
                    name: "tasklist".into(),
                    arguments: format!(r#"{{"tasks": [{{"content": "{content}", "status": "in_progress"}}]}}"#),
                }),
            )
        };
        let failure = Item::new(
            conversation,
            None,
            Payload::ToolResult(ToolResult { call_id: "2".into(), output: "no".into(), is_error: true }),
        );
        let items = vec![call("1", "first"), call("2", "second"), failure];
        assert_eq!(current(&items), vec![Entry { content: "first".into(), status: Status::InProgress }]);

        let two = r#"{"tasks": [{"content": "a", "status": "in_progress"}, {"content": "b", "status": "in_progress"}]}"#;
        assert!(run(two).unwrap().is_error);
    }
}
