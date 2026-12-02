//! Real turns against a model. Skipped unless `KURI_LIVE_MODEL` names one
//! (`<provider>/<model>`), served at `KURI_LIVE_BASE_URL` (default
//! `http://localhost:11434/v1`). Small local models aren't deterministic:
//! these assert on what the plumbing guarantees and print transcripts.
//!
//! KURI_LIVE_MODEL=local/default cargo test --test live -- --nocapture --test-threads 1

mod stub;

use kuri::Engine;
use kuri::config::Home;
use kuri::core::{ModelRef, Payload};
use kuri::events::{EngineEvent, TurnOutcome};
use kuri::interaction::{InputKind, InputResponse};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

struct Live {
    engine: Arc<Engine>,
    events: UnboundedReceiver<EngineEvent>,
    home: std::path::PathBuf,
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn live() -> Option<Live> {
    let model = ModelRef::parse(&std::env::var("KURI_LIVE_MODEL").ok()?)?;
    let base_url = std::env::var("KURI_LIVE_BASE_URL").unwrap_or_else(|_| "http://localhost:11434/v1".into());
    let image = std::env::var("KURI_TEST_IMAGE").unwrap_or_else(|_| "docker.io/library/python:3-slim".into());
    let home = std::env::temp_dir().join(format!("kuri-live-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        format!(
            r#"{{ defaultModel: "{model}",
                 providers: {{ {provider}: {{ format: "open-responses", baseURL: "{base_url}" }} }},
                 sandbox: {{ image: "{image}" }} }}"#,
            provider = model.provider
        ),
    )
    .unwrap();
    let engine = Engine::open(Home::new(&home)).await.unwrap();
    let events = engine.events();
    Some(Live { engine, events, home })
}

/// Sends a message and prints the turn as it goes, answering questions
/// and approvals with `answer`.
async fn turn(live: &mut Live, conversation: Uuid, text: &str, answer: &str) -> TurnOutcome {
    println!("\n> {text}");
    live.engine.send(text, conversation).await.unwrap();
    loop {
        // Local models can take minutes over a long prompt.
        match stub::wait_within(std::time::Duration::from_secs(900), &mut live.events, |_| true).await {
            EngineEvent::ItemAdded(item) => match item.payload {
                Payload::Message(message) => println!("[{}] {}", message.role.as_str(), message.text),
                Payload::ToolCall(call) => println!("[call] {} {}", call.name, call.arguments),
                Payload::ToolResult(result) => println!("[result] {}", result.output),
                Payload::Reasoning(reasoning) => println!("[reasoning] {}", reasoning.text),
                Payload::Compaction(compaction) => println!("[summary] {}", compaction.summary),
            },
            EngineEvent::InputRequested(request) => {
                let response = match &request.kind {
                    InputKind::Clarify(clarify) => InputResponse::Answers(
                        clarify.questions.iter().map(|question| (question.id.clone(), answer.to_string())).collect(),
                    ),
                    InputKind::Approval(_) => InputResponse::Approved(true),
                };
                println!("[asked] answering {answer:?}");
                live.engine.respond(request.id, response);
            }
            EngineEvent::TurnFinished { outcome, .. } => {
                println!("[{outcome:?}]");
                return outcome;
            }
            _ => {}
        }
    }
}

fn tool_calls(engine: &Engine, conversation: Uuid) -> Vec<String> {
    engine
        .store
        .items(conversation)
        .unwrap()
        .into_iter()
        .filter_map(|item| match item.payload {
            Payload::ToolCall(call) => Some(call.name),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_plain_reply() {
    let Some(mut live) = live().await else { return };
    let conversation = live.engine.new_conversation(None).unwrap().id;
    let outcome = turn(&mut live, conversation, "Say hello in five words or fewer.", "").await;
    assert!(matches!(outcome, TurnOutcome::Completed(_)), "{outcome:?}");
    let items = live.engine.store.items(conversation).unwrap();
    assert!(items.iter().any(|item| matches!(&item.payload, Payload::Message(m) if m.role == kuri::core::Role::Assistant)));
}

#[tokio::test]
async fn remembers_a_fact() {
    let Some(mut live) = live().await else { return };
    let conversation = live.engine.new_conversation(None).unwrap().id;
    let outcome = turn(&mut live, conversation, "Please remember that my favourite tea is genmaicha.", "").await;
    assert!(matches!(outcome, TurnOutcome::Completed(_)), "{outcome:?}");
    println!("memories: {:?}", live.engine.memories().unwrap().iter().map(|m| &m.content).collect::<Vec<_>>());
    println!("calls: {:?}", tool_calls(&live.engine, conversation));
}

#[tokio::test]
async fn uses_the_shell() {
    let Some(mut live) = live().await else { return };
    if live.engine.sandbox_status() != kuri::sandbox::SandboxStatus::Ready {
        println!("Skipped: the sandbox isn't ready ({:?})", live.engine.sandbox_status());
        return;
    }
    let conversation = live.engine.new_conversation(None).unwrap().id;
    let outcome = turn(
        &mut live,
        conversation,
        "Use the shell tool to create a file named hello.txt containing the word chestnut, then show me its contents.",
        "",
    )
    .await;
    assert!(matches!(outcome, TurnOutcome::Completed(_)), "{outcome:?}");
    println!("calls: {:?}", tool_calls(&live.engine, conversation));
    let scratch = live.engine.home.scratch_folder(conversation);
    println!("hello.txt: {:?}", std::fs::read_to_string(scratch.join("hello.txt")).ok());
    live.engine.shutdown().await;
}
