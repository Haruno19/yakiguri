//! Turns end to end, against a stub Open Responses server.

mod stub;

use kuri::core::{ModelRef, Payload, Role, StopReason};
use kuri::events::{EngineEvent, TurnOutcome};
use kuri::interaction::{InputKind, InputResponse};
use kuri::store::TurnStatus;
use serde_json::Value;
use stub::{Reply, Stub, call, text};

fn kinds(engine: &kuri::Engine, conversation: uuid::Uuid) -> Vec<String> {
    engine
        .store
        .items(conversation)
        .unwrap()
        .iter()
        .map(|item| match &item.payload {
            Payload::Message(message) => format!("{}: {}", message.role.as_str(), message.text),
            Payload::ToolCall(call) => format!("call {}", call.name),
            Payload::ToolResult(result) => format!("result{}", if result.is_error { " (error)" } else { "" }),
            Payload::Compaction(_) => "summary".into(),
            Payload::Reasoning(_) => "reasoning".into(),
        })
        .collect()
}

fn input_texts(request: &Value) -> Vec<String> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["content"][0]["text"].as_str().map(String::from))
        .collect()
}

#[tokio::test]
async fn a_plain_reply() {
    let stub = Stub::start(vec![text("Hello!")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Hi there\nsecond line", conversation.id).await.unwrap();
    let outcome = stub::finished(&mut events).await;

    assert_eq!(outcome, TurnOutcome::Completed(StopReason::EndTurn));
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Hi there\nsecond line", "assistant: Hello!"]);
    let stored = engine.store.conversation(conversation.id).unwrap().unwrap();
    assert_eq!(stored.title, "Hi there");
    assert_eq!(stored.model, Some(ModelRef::new("stub", "m")));

    let request = &stub.requests()[0];
    assert_eq!(request["model"], "m");
    assert!(request["instructions"].as_str().unwrap().starts_with("You are Kuri"));
    let tools: Vec<&str> = request["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(tools, vec!["clarify", "conversation_search", "memory", "tasklist"]);
    let turns = engine.store.turns(conversation.id).unwrap();
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(turns[0].usage.input_tokens, 10);
}

#[tokio::test]
async fn runs_tools_until_the_model_answers() {
    let plan = r#"{"tasks": [{"content": "Look", "status": "in_progress"}]}"#;
    let stub = Stub::start(vec![call("c1", "tasklist", plan), text("Done.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Plan it", conversation.id).await.unwrap();
    assert_eq!(stub::finished(&mut events).await, TurnOutcome::Completed(StopReason::EndTurn));
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Plan it", "call tasklist", "result", "assistant: Done."]);
    let second = &stub.requests()[1];
    assert_eq!(second["input"][2]["type"], "function_call_output");
    assert_eq!(second["input"][2]["output"], "Task list updated: 0/1 done.");
}

#[tokio::test]
async fn stops_identical_repeated_calls() {
    let args = r#"{"tasks": []}"#;
    let replies = vec![call("a", "tasklist", args), call("b", "tasklist", args), call("c", "tasklist", args), call("d", "tasklist", args), text("ok")];
    let stub = Stub::start(replies).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Loop", conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    let items = engine.store.items(conversation.id).unwrap();
    let Payload::ToolResult(last) = &items[8].payload else { panic!("{:?}", items[8]) };
    assert!(last.is_error);
    assert_eq!(last.output, "This exact call was already made 3 times in this turn. Try something different.");
}

#[tokio::test]
async fn stopping_mid_answer_cancels_the_turn() {
    let stub = Stub::start(vec![Reply::Hang]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Go", conversation.id).await.unwrap();
    stub::wait_for(&mut events, |event| matches!(event, EngineEvent::Inference { .. })).await;
    engine.cancel(conversation.id);
    assert_eq!(stub::finished(&mut events).await, TurnOutcome::Cancelled);
    assert_eq!(engine.store.turns(conversation.id).unwrap()[0].status, TurnStatus::Cancelled);
    assert!(engine.running_conversations().is_empty());
}

#[tokio::test]
async fn asks_before_a_tool_whose_policy_is_ask() {
    let stub = Stub::start(vec![call("c1", "tasklist", r#"{"tasks": []}"#), text("Fine.")]).await;
    let (engine, mut events) = stub.engine(r#"tools: { tasklist: "ask" },"#).await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Plan", conversation.id).await.unwrap();
    let EngineEvent::InputRequested(request) =
        stub::wait_for(&mut events, |event| matches!(event, EngineEvent::InputRequested(_))).await
    else {
        unreachable!()
    };
    assert!(matches!(&request.kind, InputKind::Approval(approval) if approval.tool == "tasklist"));
    assert_eq!(engine.store.turns(conversation.id).unwrap()[0].status, TurnStatus::AwaitingInput);
    engine.respond(request.id, InputResponse::Approved(false));
    stub::finished(&mut events).await;
    let Payload::ToolResult(result) = &engine.store.items(conversation.id).unwrap()[2].payload else { panic!() };
    assert_eq!(result.output, "The user declined this call.");
    assert!(engine.open_input_requests().is_empty());
}

#[tokio::test]
async fn clarify_waits_for_the_answers() {
    let questions = r#"{"questions": [{"id": "lang", "question": "Which language?", "options": ["Rust", "Swift"]}]}"#;
    let stub = Stub::start(vec![call("c1", "clarify", questions), text("Rust it is.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Port it", conversation.id).await.unwrap();
    let EngineEvent::InputRequested(request) =
        stub::wait_for(&mut events, |event| matches!(event, EngineEvent::InputRequested(_))).await
    else {
        unreachable!()
    };
    engine.respond(request.id, InputResponse::Answers([("lang".to_string(), "Rust".to_string())].into()));
    stub::finished(&mut events).await;
    let Payload::ToolResult(result) = &engine.store.items(conversation.id).unwrap()[2].payload else { panic!() };
    assert_eq!(result.output, "Which language?\n→ Rust");
}

#[tokio::test]
async fn a_message_sent_while_busy_joins_after_the_tool_round() {
    let stub = Stub::start(vec![
        Reply::Delayed(400, Box::new(call("c1", "tasklist", r#"{"tasks": []}"#))),
        text("Both done."),
    ])
    .await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("First", conversation.id).await.unwrap();
    stub.wait_for_requests(1).await;
    engine.send("Also this", conversation.id).await.unwrap();
    stub::wait_for(&mut events, |event| matches!(event, EngineEvent::QueueChanged { queue, .. } if queue.len() == 1)).await;
    stub::finished(&mut events).await;
    assert_eq!(
        kinds(&engine, conversation.id),
        vec!["user: First", "call tasklist", "result", "user: Also this", "assistant: Both done."]
    );
    assert_eq!(engine.store.turns(conversation.id).unwrap().len(), 1);
}

#[tokio::test]
async fn a_message_sent_during_the_answer_keeps_the_turn_going() {
    let stub = Stub::start(vec![Reply::Delayed(400, Box::new(text("One."))), text("Two.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("First", conversation.id).await.unwrap();
    stub.wait_for_requests(1).await;
    engine.send("Second", conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    assert_eq!(
        kinds(&engine, conversation.id),
        vec!["user: First", "assistant: One.", "user: Second", "assistant: Two."]
    );
    assert_eq!(engine.store.turns(conversation.id).unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_request_goes_to_the_fallback() {
    let stub = Stub::start(vec![Reply::Status(503, r#"{"error": {"message": "overloaded"}}"#.into()), text("From backup.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(Some(ModelRef::new("stub", "primary"))).unwrap();
    engine.send("Hi", conversation.id).await.unwrap();
    let EngineEvent::ModelFallback { from, to, reason, .. } =
        stub::wait_for(&mut events, |event| matches!(event, EngineEvent::ModelFallback { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((from.model.as_str(), to.model.as_str()), ("primary", "backup"));
    assert_eq!(reason, "HTTP 503: overloaded");
    stub::finished(&mut events).await;
    assert_eq!(stub.requests()[1]["model"], "backup");
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Hi", "assistant: From backup."]);
}

#[tokio::test]
async fn a_failed_turn_can_continue_and_an_answer_be_retried() {
    let stub = Stub::start(vec![Reply::Status(500, "boom".into()), text("Better."), text("Again.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Hi", conversation.id).await.unwrap();
    assert_eq!(stub::finished(&mut events).await, TurnOutcome::Failed("HTTP 500: boom".into()));

    engine.continue_conversation(conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Hi", "assistant: Better."]);

    engine.retry(conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Hi", "assistant: Again."]);
}

#[tokio::test]
async fn compacts_automatically_when_the_context_fills_up() {
    let long = "word ".repeat(400);
    let stub = Stub::start(vec![text(&long), text("Summary: the user said hi."), text("Short answer.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(Some(ModelRef::new("stub", "small"))).unwrap();
    engine.send("Hi", conversation.id).await.unwrap();
    stub::finished(&mut events).await;

    // The next request would fill more than 75% of the model's 600 tokens:
    // the first exchange is summarized, then the model answers.
    engine.send("And now?", conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    assert_eq!(
        kinds(&engine, conversation.id),
        vec!["user: Hi".to_string(), format!("assistant: {long}"), "user: And now?".into(), "summary".into(), "assistant: Short answer.".into()]
    );
    let requests = stub.requests();
    assert!(input_texts(&requests[1])[0].starts_with("Summarize this conversation:"));
    assert_eq!(
        input_texts(&requests[2]),
        vec!["Summary of the conversation so far:\n\nSummary: the user said hi.", "And now?"]
    );
}

#[tokio::test]
async fn compacts_on_demand() {
    let stub = Stub::start(vec![text("One."), text("Two."), text("The user counted.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    assert!(engine.compact(conversation.id).await.is_err());
    for message in ["Count", "Again"] {
        engine.send(message, conversation.id).await.unwrap();
        stub::finished(&mut events).await;
    }
    engine.compact(conversation.id).await.unwrap();
    assert_eq!(kinds(&engine, conversation.id).last().unwrap(), "summary");
    let summarized = &input_texts(&stub.requests()[2])[0];
    assert!(summarized.contains("User: Count\n\nKuri: One."), "{summarized}");
    assert!(!summarized.contains("Again"));
    assert!(engine.running_conversations().is_empty());
}

#[tokio::test]
async fn conversations_are_renamed_and_deleted() {
    let stub = Stub::start(vec![text("Hi.")]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(None).unwrap();
    engine.send("Hello", conversation.id).await.unwrap();
    stub::finished(&mut events).await;
    let before = engine.store.conversation(conversation.id).unwrap().unwrap();
    engine.rename(conversation.id, "  Greetings ").unwrap();
    let after = engine.store.conversation(conversation.id).unwrap().unwrap();
    assert_eq!(after.title, "Greetings");
    assert_eq!(after.updated_at, before.updated_at);

    let usage = engine.context_usage(conversation.id).unwrap();
    assert_eq!(usage.tokens, usage.system + usage.memory + usage.messages + usage.tool_output);
    assert!(usage.messages > 0);

    engine.delete(conversation.id).await.unwrap();
    assert!(engine.store.conversation(conversation.id).unwrap().is_none());
    assert!(engine.store.items(conversation.id).unwrap().is_empty());
}

#[tokio::test]
async fn an_unreachable_provider_is_named() {
    let stub = Stub::start(vec![]).await;
    let (engine, mut events) = stub.engine("").await;
    let conversation = engine.new_conversation(Some(ModelRef::new("gone", "m"))).unwrap();
    engine.send("Hi", conversation.id).await.unwrap();
    let TurnOutcome::Failed(message) = stub::finished(&mut events).await else { panic!() };
    assert!(message.starts_with("Couldn't reach the provider at 127.0.0.1:"), "{message}");
    // The message is kept; the turn can continue once the server is back.
    assert_eq!(kinds(&engine, conversation.id), vec!["user: Hi"]);
    assert!(engine.store.items(conversation.id).unwrap().iter().all(|item| match &item.payload {
        Payload::Message(message) => message.role == Role::User,
        _ => false,
    }));
}

#[tokio::test]
async fn models_are_declared_or_discovered() {
    let stub = Stub::start(vec![]).await;
    let (engine, _) = stub.engine("").await;
    let declared: Vec<ModelRef> = ["m", "primary", "backup", "small"].map(|id| ModelRef::new("stub", id)).into();
    // Until a provider is asked, only the declared ones are known.
    assert_eq!(engine.known_models(), declared);
    let mut all = declared.clone();
    all.push(ModelRef::new("stub", "discovered"));
    assert_eq!(engine.models().await, all);
    assert_eq!(engine.known_models(), all);
}
