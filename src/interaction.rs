//! Questions for the user that block a turn: `clarify`, and approvals for
//! tools whose policy is `ask`.
//!
//! A tool asks and waits; the broker publishes an `InputRequest`, and
//! `Engine::respond` resumes the waiting call. Stopping the turn drops the
//! wait, and the request with it.

use crate::events::{Emitter, EngineEvent};
use crate::store::{Store, TurnStatus};
use crate::{Error, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct ClarifyRequest {
    pub conversation_id: Uuid,
    pub call_id: String,
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub id: String,
    pub question: String,
    /// Suggested answers. The user may still write their own.
    pub options: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub conversation_id: Uuid,
    pub call_id: String,
    pub tool: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputKind {
    Clarify(ClarifyRequest),
    Approval(ApprovalRequest),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InputRequest {
    pub id: Uuid,
    pub kind: InputKind,
}

impl InputRequest {
    pub fn conversation_id(&self) -> Uuid {
        match &self.kind {
            InputKind::Clarify(request) => request.conversation_id,
            InputKind::Approval(request) => request.conversation_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputResponse {
    /// Answers keyed by question id.
    Answers(HashMap<String, String>),
    Approved(bool),
}

type Waiting = HashMap<Uuid, (InputRequest, oneshot::Sender<InputResponse>)>;

/// Parks tool calls that need the user until someone answers.
pub struct Broker {
    waiting: Mutex<Waiting>,
    emitter: Emitter,
}

impl Broker {
    pub fn new(emitter: Emitter) -> Broker {
        Broker { waiting: Mutex::new(HashMap::new()), emitter }
    }

    pub fn open_requests(&self) -> Vec<InputRequest> {
        self.lock().values().map(|(request, _)| request.clone()).collect()
    }

    pub fn respond(&self, id: Uuid, response: InputResponse) {
        let Some((_, sender)) = self.lock().remove(&id) else { return };
        self.emitter.emit(EngineEvent::InputResolved(id));
        let _ = sender.send(response);
    }

    pub async fn ask(&self, kind: InputKind) -> Result<InputResponse> {
        let request = InputRequest { id: Uuid::new_v4(), kind };
        let (sender, receiver) = oneshot::channel();
        self.lock().insert(request.id, (request.clone(), sender));
        // Withdraws the request if the wait is dropped (the turn stopped).
        let _withdraw = Withdraw { broker: self, id: request.id };
        self.emitter.emit(EngineEvent::InputRequested(request));
        receiver.await.map_err(|_| Error::Cancelled)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct Withdraw<'a> {
    broker: &'a Broker,
    id: Uuid,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        if self.broker.lock().remove(&self.id).is_some() {
            self.broker.emitter.emit(EngineEvent::InputResolved(self.id));
        }
    }
}

/// The bridge between a turn's tools and the user. Marks the turn as
/// awaiting input while a tool waits.
pub struct Interaction {
    pub broker: Arc<Broker>,
    pub store: Arc<Store>,
    pub turn_id: Uuid,
}

impl Interaction {
    /// Asks and waits. Returns answers keyed by question id.
    pub async fn clarify(&self, request: ClarifyRequest) -> Result<HashMap<String, String>> {
        match self.waiting(InputKind::Clarify(request)).await? {
            InputResponse::Answers(answers) => Ok(answers),
            InputResponse::Approved(_) => Ok(HashMap::new()),
        }
    }

    /// Asks whether a tool call may run.
    pub async fn approve(&self, request: ApprovalRequest) -> Result<bool> {
        Ok(matches!(self.waiting(InputKind::Approval(request)).await?, InputResponse::Approved(true)))
    }

    async fn waiting(&self, kind: InputKind) -> Result<InputResponse> {
        self.store.set_turn_status(self.turn_id, TurnStatus::AwaitingInput)?;
        let response = self.broker.ask(kind).await?;
        self.store.set_turn_status(self.turn_id, TurnStatus::Running)?;
        Ok(response)
    }
}
