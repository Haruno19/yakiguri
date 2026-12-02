//! `conversation_search`: full-text search over the user's conversations.
//!
//! Two uses: the user refers to something discussed in another
//! conversation, or, after compaction, the model needs an exact detail of
//! this conversation that is no longer in its context.

use super::{ToolContext, ToolOutput, decode};
use crate::Result;
use crate::core::format_date;
use crate::store::{SearchHit, words};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 10;
/// Characters of the matching message, around the first matched word.
const MATCH_CHARACTERS: usize = 1_200;
/// Characters of each neighbouring message.
const CONTEXT_CHARACTERS: usize = 400;

#[derive(Deserialize)]
struct Arguments {
    query: String,
    scope: Option<String>,
    limit: Option<i64>,
}

pub fn spec() -> (&'static str, Value) {
    (
        "Searches the user's other conversations with you and returns each matching message with the \
         messages around it. Use it when the user refers to something discussed before (\"as we said last \
         week\", \"in an earlier conversation\"). Only if this conversation was summarized and you need an \
         exact detail from before the summary, search it with scope this_chat.",
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Words to look for: names, numbers, topics. Any of them can match; messages with more of them come first.",
                },
                "scope": {
                    "type": "string",
                    "enum": ["other_chats", "this_chat"],
                    "description": "other_chats: every other conversation (default, use this almost always). this_chat: only the summarized part of this conversation.",
                },
                "limit": {"type": "integer", "minimum": 1, "maximum": 10, "description": "Matches to return. Default 5."},
            },
            "required": ["query"],
        }),
    )
}

pub fn run(arguments: &str, context: &ToolContext<'_>) -> Result<ToolOutput> {
    let arguments = decode::<Arguments>("conversation_search", arguments)?;
    let limit = arguments.limit.map_or(DEFAULT_LIMIT, |limit| limit.clamp(1, MAX_LIMIT as i64) as usize);
    let words = words(&arguments.query);
    let store = context.store;

    // What's after the last summary is already in the model's context, so
    // this_chat only searches before it. A conversation that was never
    // summarized has nothing to recover: search the others.
    let this_chat = arguments.scope.as_deref() == Some("this_chat");
    let summarized = if this_chat { store.compacted_through_seq(context.conversation_id)? } else { None };
    let mut note = "";
    let (hits, boundary) = match summarized {
        Some(through) => {
            (store.search(&arguments.query, Some(context.conversation_id), Some(through + 1), None, limit)?, Some(through + 1))
        }
        None => {
            if this_chat {
                note = "This conversation hasn't been summarized, so all of it is already in your context. Searched your other conversations instead.\n";
            }
            (store.search(&arguments.query, None, None, Some(context.conversation_id), limit)?, None)
        }
    };
    if hits.is_empty() {
        return Ok(ToolOutput::new(format!("{note}No matches for “{}”.", arguments.query)));
    }

    // Grouped by conversation, in the rank order of each one's best hit.
    let mut groups: Vec<(Uuid, Vec<&SearchHit>)> = Vec::new();
    for hit in &hits {
        match groups.iter_mut().find(|(id, _)| *id == hit.conversation_id) {
            Some((_, group)) => group.push(hit),
            None => groups.push((hit.conversation_id, vec![hit])),
        }
    }

    let mut sections = Vec::new();
    for (conversation_id, mut group) in groups {
        group.sort_by_key(|hit| hit.seq);
        let title = if group[0].conversation_title.is_empty() { "Untitled" } else { &group[0].conversation_title };
        let mut excerpts = Vec::new();
        for hit in &group {
            let (before, after) = store.neighbours(hit.seq, conversation_id, boundary)?;
            let mut lines = Vec::new();
            lines.extend(before.map(|before| line(&before, CONTEXT_CHARACTERS, &words)));
            lines.push(line(hit, MATCH_CHARACTERS, &words));
            lines.extend(after.map(|after| line(&after, CONTEXT_CHARACTERS, &words)));
            excerpts.push(format!("<excerpt>\n{}\n</excerpt>", lines.join("\n")));
        }
        sections.push(format!(
            "<conversation title=\"{title}\" date=\"{}\">\n{}\n</conversation>",
            format_date(group[0].created_at, "%Y-%m-%d"),
            excerpts.join("\n")
        ));
    }
    Ok(ToolOutput::new(format!("{note}{}", sections.join("\n"))))
}

fn line(hit: &SearchHit, limit: usize, words: &[String]) -> String {
    format!("{}: {}", hit.role.as_deref().unwrap_or("summary"), excerpt(&hit.text, limit, words))
}

/// At most `limit` characters of `text`, centred on the first matched
/// word: in a long answer the relevant part is rarely at the start.
fn excerpt(text: &str, limit: usize, words: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.into();
    }
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    let centre = words
        .iter()
        .filter_map(|word| {
            let word: Vec<char> = word.chars().collect();
            lower.windows(word.len().max(1)).position(|window| window == word.as_slice())
        })
        .min()
        .unwrap_or(0);
    let start = centre.saturating_sub(limit / 3).min(chars.len() - limit);
    let end = start + limit;
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        chars[start..end].iter().collect::<String>(),
        if end < chars.len() { "…" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_centre_on_the_match() {
        let text = format!("{}needle{}", "a".repeat(100), "b".repeat(100));
        let cut = excerpt(&text, 30, &["needle".into()]);
        assert!(cut.starts_with('…') && cut.ends_with('…'));
        assert!(cut.contains("needle"));
        assert_eq!(excerpt("short", 30, &[]), "short");
        assert_eq!(excerpt(&"x".repeat(40), 30, &[]), format!("{}…", "x".repeat(30)));
    }
}
