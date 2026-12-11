//! Everything the engine tells its observers. The CLI subscribes to these;
//! a server would forward the same stream.

use crate::core::{InferenceEvent, Item, ModelRef, StopReason, ToolCall};
use crate::interaction::InputRequest;
use crate::sandbox::{SandboxStatus, ShellMode};
use crate::store::{Conversation, ConversationFolder, Turn};
use crate::tools::ToolOutput;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    ConversationUpdated(Conversation),
    ConversationDeleted(Uuid),
    ItemAdded(Item),
    /// Items deleted by a retry: everything after the last user message.
    ItemsRemoved { conversation_id: Uuid, ids: Vec<Uuid> },
    /// Live output of the model, for display only. The finished items
    /// arrive separately as `ItemAdded`.
    Inference { conversation_id: Uuid, event: InferenceEvent },
    TurnStarted(Turn),
    TurnFinished { conversation_id: Uuid, turn_id: Uuid, outcome: TurnOutcome },
    /// A request to the turn's model failed before it produced anything, so
    /// the turn goes on with the next of its fallbacks.
    ModelFallback { conversation_id: Uuid, from: ModelRef, to: ModelRef, reason: String },
    /// A summary of the conversation is being written (true) or done (false).
    Compacting { conversation_id: Uuid, active: bool },
    /// What a running tool prints as it goes (a shell command's output), for
    /// display only: the result arrives as `ItemAdded`.
    ToolOutput { conversation_id: Uuid, call_id: String, text: String },
    /// A tool call finished; its result also arrives as `ItemAdded`.
    ToolFinished { conversation_id: Uuid, call: ToolCall, output: ToolOutput },
    InputRequested(InputRequest),
    InputResolved(Uuid),
    ConfigReloaded,
    ConfigFailed(String),
    MemoriesChanged,
    SandboxChanged(SandboxStatus),
    /// A conversation's container started (true) or stopped (false).
    SandboxContainer { conversation_id: Uuid, running: bool },
    /// Messages waiting for a running turn's next step.
    QueueChanged { conversation_id: Uuid, queue: Vec<QueuedMessage> },
    FoldersChanged { conversation_id: Uuid, folders: Vec<ConversationFolder> },
    /// The user switched where a conversation's shell commands run.
    ShellModeChanged { conversation_id: Uuid, mode: ShellMode },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutcome {
    Completed(StopReason),
    Failed(String),
    Cancelled,
}

/// A message sent while its conversation was busy.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedMessage {
    pub id: Uuid,
    pub text: String,
}

/// Fans events out to any number of subscribers. Unbounded, as Kuri's
/// streams are: a slow subscriber never loses an event.
#[derive(Clone, Default)]
pub struct Emitter {
    subscribers: Arc<Mutex<Vec<mpsc::UnboundedSender<EngineEvent>>>>,
}

impl Emitter {
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<EngineEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.lock().push(sender);
        receiver
    }

    pub fn emit(&self, event: EngineEvent) {
        self.lock().retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<mpsc::UnboundedSender<EngineEvent>>> {
        self.subscribers.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
