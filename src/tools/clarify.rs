//! `clarify`: asks the user what the model can't find out by itself, and
//! waits.
//!
//! The answers are the tool's return value, not a new user message: the
//! model continues the same turn, and the transcript stays an ordinary
//! sequence of tool calls and results.

use super::{ToolContext, ToolOutput};
use crate::interaction::{ClarifyRequest, Question};
use crate::{Error, Result};
use serde_json::{Value, json};

pub fn spec() -> (&'static str, Value) {
    (
        "Ask the user one or more questions and wait for the answers. Use it when the request is \
         ambiguous in a way that would change the result and you can't resolve it yourself. Don't use \
         it for things you can find out with other tools. Offer likely answers as options when you can.",
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Short identifier for the answer."},
                            "question": {"type": "string"},
                            "options": {"type": "array", "items": {"type": "string"}},
                        },
                        "required": ["id", "question"],
                    },
                },
            },
            "required": ["questions"],
        }),
    )
}

pub async fn run(arguments: &str, context: &ToolContext<'_>) -> Result<ToolOutput> {
    let questions = questions(arguments)?;
    if questions.is_empty() {
        return Ok(ToolOutput::error("Provide at least one question."));
    }
    let request =
        ClarifyRequest { conversation_id: context.conversation_id, call_id: context.call_id.into(), questions };
    let answers = context.interaction.clarify(request.clone()).await?;
    let lines: Vec<String> = request
        .questions
        .iter()
        .map(|question| {
            let answer = answers.get(&question.id).map(|a| a.trim()).filter(|a| !a.is_empty()).unwrap_or("(no answer)");
            format!("{}\n→ {}", question.question, answer)
        })
        .collect();
    Ok(ToolOutput::new(lines.join("\n\n")))
}

/// Lenient on purpose: small models often send the questions as a JSON
/// string, options as objects, or no ids. The meaning is clear, so take it
/// rather than bouncing the call.
fn questions(arguments: &str) -> Result<Vec<Question>> {
    let invalid = |reason: &str| Error::InvalidToolArguments { tool: "clarify".into(), reason: reason.into() };
    let value: Value = serde_json::from_str(if arguments.trim().is_empty() { "{}" } else { arguments })
        .map_err(|error| invalid(&error.to_string()))?;
    let list = match &value["questions"] {
        Value::String(text) => serde_json::from_str(text).map_err(|error| invalid(&error.to_string()))?,
        other => other.clone(),
    };
    let list = list.as_array().ok_or_else(|| invalid("`questions` must be an array"))?;
    list.iter()
        .enumerate()
        .map(|(index, entry)| {
            let question = entry["question"].as_str().ok_or_else(|| invalid("each question needs `question`"))?;
            Ok(Question {
                id: entry["id"].as_str().map_or_else(|| format!("q{}", index + 1), String::from),
                question: question.into(),
                options: entry["options"].as_array().and_then(|options| options.iter().map(option).collect()),
            })
        })
        .collect()
}

fn option(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.into());
    }
    ["label", "name", "text", "value", "title"].iter().find_map(|key| value[*key].as_str().map(String::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_arguments() {
        let parsed = questions(r#"{"questions": "[{\"question\": \"Which?\", \"options\": [{\"label\": \"A\"}, \"B\"]}]"}"#)
            .unwrap();
        assert_eq!(
            parsed,
            vec![Question { id: "q1".into(), question: "Which?".into(), options: Some(vec!["A".into(), "B".into()]) }]
        );
        let parsed = questions(r#"{"questions": [{"id": "x", "question": "Why?", "options": [1]}]}"#).unwrap();
        assert_eq!(parsed[0].id, "x");
        assert_eq!(parsed[0].options, None);
        assert!(questions(r#"{"questions": [{"id": "x"}]}"#).is_err());
    }
}
