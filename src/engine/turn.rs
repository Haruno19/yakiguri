//! One turn: ask the model, run the tools it calls, repeat until it answers
//! without calling any.

use super::Engine;
use super::compactor::{self, Compactor};
use crate::core::{InferenceRequest, Item, ModelRef, Payload, StopReason, ToolCall, ToolResult, Usage};
use crate::events::{EngineEvent, TurnOutcome};
use crate::inference::Provider;
use crate::interaction::{ApprovalRequest, Interaction};
use crate::store::{ConversationFolder, Turn, TurnStatus};
use crate::tools::{Registry, ToolContext, ToolOutput, prefix};
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Limits that keep a turn from running away.
#[derive(Debug, Clone, Copy)]
pub struct TurnLimits {
    /// Model requests per turn.
    pub max_rounds: usize,
    /// The same tool with the same arguments, within one turn.
    pub max_identical_calls: usize,
    /// Characters of tool output passed back to the model.
    pub max_tool_output_characters: usize,
    /// Compact when a request would fill this share of the context window
    /// (`compactAt` in config.json).
    pub compaction_threshold: f64,
}

impl Default for TurnLimits {
    fn default() -> Self {
        TurnLimits {
            max_rounds: 40,
            max_identical_calls: 3,
            max_tool_output_characters: 30_000,
            compaction_threshold: 0.75,
        }
    }
}

impl TurnLimits {
    /// After compacting, what's kept verbatim should fit in two thirds of
    /// the threshold, so the summary and the instructions fit under it and
    /// the next request doesn't compact again.
    fn compaction_keep_share(&self) -> f64 {
        self.compaction_threshold * 2.0 / 3.0
    }
}

/// A model a turn can run on, with what depends on it: its provider, its
/// settings, and instructions that mention tools only if it can use them.
pub struct ModelChoice {
    pub model: ModelRef,
    pub provider: Provider,
    pub max_output_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<u64>,
    pub instructions: String,
    pub use_tools: bool,
}

pub struct TurnRunner {
    pub engine: Arc<Engine>,
    pub conversation_id: Uuid,
    pub turn: Turn,
    /// The conversation's model, then its fallbacks: when a request fails
    /// before producing anything, the next one takes over the rest of the turn.
    pub choices: Vec<ModelChoice>,
    pub folders: Vec<ConversationFolder>,
    pub registry: Registry,
    pub interaction: Interaction,
    pub limits: TurnLimits,
    /// Summarizes the conversation when it outgrows the context window.
    pub compactor: Compactor,
}

impl TurnRunner {
    /// Runs the turn until it ends or `cancel` fires, which drops the loop
    /// at its next await, then records how it ended.
    pub async fn run(self, cancel: CancellationToken) -> TurnOutcome {
        let mut usage = Usage::default();
        let result = tokio::select! {
            result = self.run_loop(&mut usage) => result,
            _ = cancel.cancelled() => Err(Error::Cancelled),
        };
        let store = &self.engine.store;
        let outcome = match result {
            Ok(stop) => {
                let _ = store.finish_turn(self.turn.id, TurnStatus::Completed, Some(&stop), usage, None);
                TurnOutcome::Completed(stop)
            }
            Err(Error::Cancelled) => {
                let _ = store.finish_turn(self.turn.id, TurnStatus::Cancelled, Some(&StopReason::Cancelled), usage, None);
                TurnOutcome::Cancelled
            }
            Err(error) => {
                let message = error.to_string();
                let _ = store.finish_turn(self.turn.id, TurnStatus::Failed, None, usage, Some(&message));
                TurnOutcome::Failed(message)
            }
        };
        self.emit(EngineEvent::TurnFinished {
            conversation_id: self.conversation_id,
            turn_id: self.turn.id,
            outcome: outcome.clone(),
        });
        outcome
    }

    async fn run_loop(&self, usage: &mut Usage) -> Result<StopReason> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut active = 0;
        let mut compaction_failed = false;
        for _ in 0..self.limits.max_rounds {
            self.deliver_queued()?;
            let mut items = self.engine.store.items(self.conversation_id)?;
            let mut request = self.request(&items, &self.choices[active]);

            if let Some(window) = self.choices[active].context_window {
                let over = compactor::request_tokens(&request) as f64 > window as f64 * self.limits.compaction_threshold;
                let budget = (window as f64 * self.limits.compaction_keep_share()) as usize;
                if over && !compaction_failed {
                    if let Some(cut) = compactor::cut(&items, budget) {
                        let _compacting = Compacting::start(&self.engine, self.conversation_id);
                        let compacted = self
                            .compactor
                            .compact(&items, cut, self.conversation_id, Some(self.turn.id), &self.engine.store)
                            .await;
                        match compacted {
                            Ok(item) => {
                                self.emit(EngineEvent::ItemAdded(item));
                                items = self.engine.store.items(self.conversation_id)?;
                                request = self.request(&items, &self.choices[active]);
                            }
                            // Carry on uncompacted; the provider may still cope.
                            Err(_) => compaction_failed = true,
                        }
                    }
                }
            }

            let (calls, stop) = loop {
                let mut produced = false;
                match self.stream(&request, &self.choices[active], usage, &mut produced).await {
                    Ok(result) => break result,
                    // Only a request that stored nothing can be sent again
                    // elsewhere; it would be stored twice otherwise.
                    Err(error) if !produced && active + 1 < self.choices.len() => {
                        active += 1;
                        self.emit(EngineEvent::ModelFallback {
                            conversation_id: self.conversation_id,
                            from: self.choices[active - 1].model.clone(),
                            to: self.choices[active].model.clone(),
                            reason: error.to_string(),
                        });
                        request = self.request(&items, &self.choices[active]);
                    }
                    Err(error) => return Err(error),
                }
            };

            if calls.is_empty() {
                // Messages that arrived during the answer keep the turn going.
                if !self.deliver_queued()? {
                    return Ok(stop);
                }
                continue;
            }
            self.run_calls(&calls, &mut counts).await?;
        }
        Ok(StopReason::Other("max_rounds".into()))
    }

    /// Appends messages the user sent while the turn ran, between steps
    /// where a call and its result can't be split. Returns whether there
    /// were any.
    fn deliver_queued(&self) -> Result<bool> {
        let texts = self.engine.take_queued(self.conversation_id);
        for text in &texts {
            self.append(Payload::Message(crate::core::Message::user(text)))?;
        }
        Ok(!texts.is_empty())
    }

    /// Streams one request, storing what it completes. `produced` says
    /// whether anything was stored, even when the stream then fails.
    async fn stream(
        &self,
        request: &InferenceRequest,
        choice: &ModelChoice,
        usage: &mut Usage,
        produced: &mut bool,
    ) -> Result<(Vec<ToolCall>, StopReason)> {
        let mut calls = Vec::new();
        let mut stop = StopReason::EndTurn;
        choice
            .provider
            .stream(request, |event| {
                self.emit(EngineEvent::Inference { conversation_id: self.conversation_id, event: event.clone() });
                match event {
                    crate::core::InferenceEvent::ItemCompleted(payload) => {
                        if let Payload::ToolCall(call) = &payload {
                            calls.push(call.clone());
                        }
                        self.append(payload)?;
                        *produced = true;
                    }
                    crate::core::InferenceEvent::Usage(delta) => *usage += delta,
                    crate::core::InferenceEvent::Finished(reason) => stop = reason,
                    _ => {}
                }
                Ok(())
            })
            .await?;
        Ok((calls, stop))
    }

    fn request(&self, items: &[Item], choice: &ModelChoice) -> InferenceRequest {
        InferenceRequest {
            model: choice.model.model.clone(),
            instructions: choice.instructions.clone(),
            items: history(items),
            tools: if choice.use_tools { self.registry.specs() } else { Vec::new() },
            max_output_tokens: choice.max_output_tokens,
            reasoning_effort: choice.reasoning_effort.clone(),
        }
    }

    /// Runs a round's calls in order and stores their results in call
    /// order. Kuri runs consecutive read-only calls concurrently; the
    /// built-in read-only tools here answer at once, so there's nothing to
    /// gain until MCP brings slow ones.
    async fn run_calls(&self, calls: &[ToolCall], counts: &mut HashMap<String, usize>) -> Result<()> {
        for call in calls {
            let count = counts.entry(format!("{}\0{}", call.name, call.arguments)).or_insert(0);
            *count += 1;
            let output = self.execute(call, *count).await;
            self.append(Payload::ToolResult(ToolResult {
                call_id: call.id.clone(),
                output: output.text.clone(),
                is_error: output.is_error,
            }))?;
            if call.name == "memory" && !output.is_error {
                self.emit(EngineEvent::MemoriesChanged);
            }
            self.emit(EngineEvent::ToolFinished { conversation_id: self.conversation_id, call: call.clone(), output });
        }
        Ok(())
    }

    async fn execute(&self, call: &ToolCall, repeat_count: usize) -> ToolOutput {
        let Some(tool) = self.registry.tool(&call.name) else {
            return ToolOutput::error(format!("There is no tool named “{}”.", call.name));
        };
        if repeat_count > self.limits.max_identical_calls {
            return ToolOutput::error(format!(
                "This exact call was already made {} times in this turn. Try something different.",
                repeat_count - 1
            ));
        }
        match self.registry.policy(tool) {
            crate::core::ToolPolicy::Deny => return ToolOutput::error("The user's settings don't allow this tool."),
            crate::core::ToolPolicy::Ask => {
                let request = ApprovalRequest {
                    conversation_id: self.conversation_id,
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    arguments: call.arguments.clone(),
                };
                match self.interaction.approve(request).await {
                    Ok(true) => {}
                    Ok(false) => return ToolOutput::error("The user declined this call."),
                    Err(error) => return ToolOutput::error(error.to_string()),
                }
            }
            crate::core::ToolPolicy::Allow => {}
        }
        let progress = |text: &str| {
            self.emit(EngineEvent::ToolOutput {
                conversation_id: self.conversation_id,
                call_id: call.id.clone(),
                text: text.into(),
            })
        };
        let context = ToolContext {
            conversation_id: self.conversation_id,
            turn_id: self.turn.id,
            call_id: &call.id,
            folders: &self.folders,
            scratch: self.engine.home.scratch_folder(self.conversation_id),
            store: &self.engine.store,
            interaction: &self.interaction,
            progress: &progress,
        };
        match tool.run(&call.arguments, &context).await {
            Ok(output) => cap(output, self.limits.max_tool_output_characters),
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }

    fn append(&self, payload: Payload) -> Result<()> {
        let item = Item::new(self.conversation_id, Some(self.turn.id), payload);
        self.engine.store.append(&item)?;
        self.emit(EngineEvent::ItemAdded(item));
        Ok(())
    }

    fn emit(&self, event: EngineEvent) {
        self.engine.emitter.emit(event);
    }
}

/// Says a summary is being written, and that it's done when dropped, even
/// when Stop drops it halfway.
pub struct Compacting<'a> {
    engine: &'a Engine,
    conversation_id: Uuid,
}

impl<'a> Compacting<'a> {
    pub fn start(engine: &'a Engine, conversation_id: Uuid) -> Compacting<'a> {
        engine.emitter.emit(EngineEvent::Compacting { conversation_id, active: true });
        Compacting { engine, conversation_id }
    }
}

impl Drop for Compacting<'_> {
    fn drop(&mut self) {
        self.engine.emitter.emit(EngineEvent::Compacting { conversation_id: self.conversation_id, active: false });
    }
}

/// The items a request should carry: the latest summary, then every item
/// after what it covers. A call left unanswered by an interrupted turn gets
/// a placeholder result; providers reject histories with dangling calls.
pub fn history(items: &[Item]) -> Vec<Payload> {
    let mut payloads: Vec<Payload> = match items.iter().rposition(|item| matches!(item.payload, Payload::Compaction(_))) {
        None => items.iter().map(|item| item.payload.clone()).collect(),
        Some(last) => {
            let start = compactor::active_start(items);
            let kept = items[start..].iter().enumerate().filter_map(|(offset, item)| match &item.payload {
                Payload::Compaction(_) => None,
                // Its opaque state belongs to the history the summary
                // replaced; providers that check it would refuse it.
                Payload::Reasoning(reasoning) if start + offset < last => {
                    let mut reasoning = reasoning.clone();
                    reasoning.opaque = None;
                    reasoning.provider = None;
                    Some(Payload::Reasoning(reasoning))
                }
                payload => Some(payload.clone()),
            });
            std::iter::once(items[last].payload.clone()).chain(kept).collect()
        }
    };
    let answered: HashSet<String> = payloads
        .iter()
        .filter_map(|payload| match payload {
            Payload::ToolResult(result) => Some(result.call_id.clone()),
            _ => None,
        })
        .collect();
    let mut result = Vec::with_capacity(payloads.len());
    for payload in payloads.drain(..) {
        let dangling = match &payload {
            Payload::ToolCall(call) if !answered.contains(&call.id) => Some(call.id.clone()),
            _ => None,
        };
        result.push(payload);
        if let Some(call_id) = dangling {
            result.push(Payload::ToolResult(ToolResult {
                call_id,
                output: "Interrupted before completing.".into(),
                is_error: true,
            }));
        }
    }
    result
}

pub fn cap(output: ToolOutput, limit: usize) -> ToolOutput {
    let count = output.text.chars().count();
    if count <= limit {
        return output;
    }
    ToolOutput {
        text: format!("{}\n\n[Output truncated: {} more characters.]", prefix(&output.text, limit), count - limit),
        is_error: output.is_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Compaction, Message, Reasoning};

    fn item(payload: Payload) -> Item {
        Item::new(Uuid::nil(), None, payload)
    }

    #[test]
    fn history_starts_at_the_latest_summary_and_answers_dangling_calls() {
        let old = item(Payload::Message(Message::user("old")));
        let reasoning = item(Payload::Reasoning(Reasoning { text: "r".into(), opaque: Some("o".into()), provider: Some("p".into()) }));
        let call = item(Payload::ToolCall(ToolCall { id: "c".into(), name: "shell".into(), arguments: "{}".into() }));
        let summary = item(Payload::Compaction(Compaction { summary: "s".into(), through_item_id: Some(old.id) }));
        let items = vec![old, reasoning, call, summary.clone()];
        assert_eq!(
            history(&items),
            vec![
                summary.payload,
                Payload::Reasoning(Reasoning { text: "r".into(), opaque: None, provider: None }),
                Payload::ToolCall(ToolCall { id: "c".into(), name: "shell".into(), arguments: "{}".into() }),
                Payload::ToolResult(ToolResult { call_id: "c".into(), output: "Interrupted before completing.".into(), is_error: true }),
            ]
        );
    }

    #[test]
    fn caps_long_output() {
        let output = cap(ToolOutput::new("abcdef"), 4);
        assert_eq!(output.text, "abcd\n\n[Output truncated: 2 more characters.]");
    }
}
