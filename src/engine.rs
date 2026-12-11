//! The whole engine behind one facade: configuration, storage, providers,
//! tools and running turns. The client calls its methods and follows
//! `events()`; nothing here knows about the terminal.

mod compactor;
mod instructions;
mod turn;

pub use turn::TurnLimits;

use crate::config::{Config, Home};
use crate::core::{Item, Message, ModelRef, Payload, Role};
use crate::events::{Emitter, EngineEvent, QueuedMessage};
use crate::inference::{self, Provider};
use crate::interaction::{Broker, InputRequest, InputResponse, Interaction};
use crate::sandbox::{self, Sandbox, SandboxStatus, Settings, ShellMode};
use crate::store::{Conversation, ConversationFolder, Memory, MemoryChange, MemorySource, Store};
use crate::tools::{Registry, Tool};
use crate::{Error, Result};
use compactor::Compactor;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use turn::{ModelChoice, TurnRunner};
use uuid::Uuid;

/// How long `models()` waits for a provider to list what it serves.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Engine {
    pub home: Home,
    pub store: Arc<Store>,
    pub sandbox: Arc<Sandbox>,
    broker: Arc<Broker>,
    emitter: Emitter,
    client: reqwest::Client,
    state: Mutex<State>,
}

struct State {
    config: Config,
    limits: TurnLimits,
    /// Conversations with a turn or a compaction in progress, and what stops it.
    running: HashMap<Uuid, CancellationToken>,
    /// Messages sent while their conversation was busy, oldest first.
    queues: HashMap<Uuid, Vec<QueuedMessage>>,
    /// What providers served when `models()` last asked them.
    discovered: Vec<ModelRef>,
    /// Conversations the user switched to host mode. Kept in memory only:
    /// reopened later, a conversation starts in the sandbox again.
    on_host: HashSet<Uuid>,
}

/// How a turn starts.
enum Start {
    Messages(Vec<String>),
    /// Without a new message, where a failed, stopped or interrupted turn left off.
    Continue,
    /// From the last user message again, removing what came after it.
    Retry,
}

/// An estimate of what fills a conversation's context, in tokens.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextUsage {
    pub tokens: usize,
    /// `None` when config.json doesn't say.
    pub window: Option<u64>,
    /// Instructions and tool definitions.
    pub system: usize,
    /// The user's memory, part of the instructions.
    pub memory: usize,
    /// Messages, reasoning and summaries.
    pub messages: usize,
    /// Tool calls and their results.
    pub tool_output: usize,
}

impl Engine {
    /// Opens the home folder (creating it on first launch), loads the
    /// config and the database, and checks the sandbox.
    pub async fn open(home: Home) -> Result<Arc<Engine>> {
        home.prepare()?;
        let config = Config::load(&home)?;
        let store = Store::open(Some(&home.database()))?;
        store.recover_interrupted_turns()?;
        let emitter = Emitter::default();
        let sandbox = Arc::new(Sandbox::new(Settings::new(&config.sandbox), emitter.clone()));
        let engine = Arc::new(Engine {
            home,
            store: Arc::new(store),
            sandbox: sandbox.clone(),
            broker: Arc::new(Broker::new(emitter.clone())),
            emitter,
            client: inference::client(),
            state: Mutex::new(State {
                config,
                limits: TurnLimits::default(),
                running: HashMap::new(),
                queues: HashMap::new(),
                discovered: Vec::new(),
                on_host: HashSet::new(),
            }),
        });
        sandbox.reap_orphans().await;
        sandbox.refresh_status().await;
        Ok(engine)
    }

    /// Stops running turns and the sandbox's containers. Call on quit.
    pub async fn shutdown(&self) {
        for token in self.lock().running.values() {
            token.cancel();
        }
        self.sandbox.stop_all().await;
    }

    pub fn events(&self) -> mpsc::UnboundedReceiver<EngineEvent> {
        self.emitter.subscribe()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // Configuration

    pub fn config(&self) -> Config {
        self.lock().config.clone()
    }

    pub fn set_limits(&self, limits: TurnLimits) {
        self.lock().limits = limits;
    }

    /// Reads config.json again. Called before each turn, in place of a file
    /// watcher: an invalid file is reported and the previous config stays.
    pub async fn reload_config(&self) {
        match Config::load(&self.home) {
            Ok(config) => {
                if config == self.config() {
                    return;
                }
                let settings = Settings::new(&config.sandbox);
                self.lock().config = config;
                self.sandbox.update(settings).await;
                self.emitter.emit(EngineEvent::ConfigReloaded);
            }
            Err(error) => self.emitter.emit(EngineEvent::ConfigFailed(error.to_string())),
        }
    }

    fn provider(&self, model: &ModelRef) -> Result<Provider> {
        let config = self.config();
        let provider = config.providers.get(&model.provider).ok_or_else(|| Error::UnknownProvider(model.provider.clone()))?;
        Provider::make(&model.provider, provider, &self.client)
    }

    /// Every model the user can pick: the ones declared in config.json,
    /// plus the ones served by providers with `discoverModels: true`. A
    /// provider that's offline contributes nothing.
    pub async fn models(&self) -> Vec<ModelRef> {
        let config = self.config();
        let mut discovered = Vec::new();
        for (name, provider) in config.providers.iter().filter(|(_, provider)| provider.discover_models) {
            let listed = tokio::time::timeout(DISCOVERY_TIMEOUT, inference::discover_models(name, provider, &self.client));
            for id in listed.await.ok().and_then(|result| result.ok()).unwrap_or_default() {
                discovered.push(ModelRef::new(name, id));
            }
        }
        self.lock().discovered = discovered;
        self.known_models()
    }

    /// `models()` without asking the providers: the declared models and what
    /// they served last time. For offering models as they're typed.
    pub fn known_models(&self) -> Vec<ModelRef> {
        let state = self.lock();
        let mut models = state.config.declared_models();
        for model in &state.discovered {
            let discovering = state.config.providers.get(&model.provider).is_some_and(|provider| provider.discover_models);
            if discovering && !models.contains(model) {
                models.push(model.clone());
            }
        }
        models
    }

    /// Asks a provider which models it serves.
    pub async fn available_models(&self, provider: &str) -> Result<Vec<String>> {
        let config = self.config();
        let provider_config = config.providers.get(provider).ok_or_else(|| Error::UnknownProvider(provider.into()))?;
        inference::discover_models(provider, provider_config, &self.client).await
    }

    // Sandbox and folders

    pub fn sandbox_status(&self) -> SandboxStatus {
        self.sandbox.status()
    }

    /// Pulls the sandbox's image. Progress arrives as `SandboxChanged` events.
    pub async fn set_up_sandbox(&self) -> Result<()> {
        self.sandbox.install().await
    }

    pub fn folders(&self, conversation_id: Uuid) -> Result<Vec<ConversationFolder>> {
        self.store.folders(conversation_id)
    }

    /// Changes the folders the model works in. The conversation's container
    /// restarts with the new mounts on its next command.
    pub async fn set_folders(&self, folders: Vec<ConversationFolder>, conversation_id: Uuid) -> Result<()> {
        self.store.set_folders(&folders, conversation_id)?;
        self.sandbox.stop(conversation_id).await;
        self.emitter.emit(EngineEvent::FoldersChanged { conversation_id, folders });
        Ok(())
    }

    /// The tools a turn may use: the built-ins, and the shell once the
    /// sandbox is ready.
    /// The tools a conversation's turn may use. The host needs no image,
    /// so in host mode the shell is there whether or not the sandbox is.
    fn registry(&self, conversation_id: Uuid) -> Registry {
        let mut tools = Tool::built_ins();
        match self.shell_mode(conversation_id) {
            ShellMode::Host => tools.push(Tool::Shell(self.sandbox.clone(), ShellMode::Host)),
            ShellMode::Sandbox if self.sandbox.status() == SandboxStatus::Ready => {
                tools.push(Tool::Shell(self.sandbox.clone(), ShellMode::Sandbox))
            }
            ShellMode::Sandbox => {}
        }
        Registry::new(tools, self.config().tools)
    }

    /// Where a conversation's shell commands run (decision 0007).
    pub fn shell_mode(&self, conversation_id: Uuid) -> ShellMode {
        if self.lock().on_host.contains(&conversation_id) { ShellMode::Host } else { ShellMode::Sandbox }
    }

    /// Switches where a conversation's shell commands run, from its next
    /// turn: a running one keeps the tools it started with. Only the user
    /// calls this, never a tool.
    pub fn set_shell_mode(&self, mode: ShellMode, conversation_id: Uuid) {
        let changed = {
            let mut state = self.lock();
            match mode {
                ShellMode::Host => state.on_host.insert(conversation_id),
                ShellMode::Sandbox => state.on_host.remove(&conversation_id),
            }
        };
        if changed {
            self.emitter.emit(EngineEvent::ShellModeChanged { conversation_id, mode });
        }
    }

    // Memory

    pub fn memories(&self) -> Result<Vec<Memory>> {
        self.store.memories()
    }

    /// The user's own changes. Same rules as the tool, except the size
    /// budget: the user decides what's worth keeping.
    pub fn change_memories(&self, changes: &[MemoryChange]) -> Result<()> {
        self.store.apply_memory_changes(changes, MemorySource::User, None, None)?;
        self.emitter.emit(EngineEvent::MemoriesChanged);
        Ok(())
    }

    // Conversations

    pub fn new_conversation(&self, model: Option<ModelRef>) -> Result<Conversation> {
        let conversation = Conversation::new(model.or_else(|| self.config().default_model));
        self.store.create_conversation(&conversation)?;
        self.emitter.emit(EngineEvent::ConversationUpdated(conversation.clone()));
        Ok(conversation)
    }

    pub fn update(&self, conversation: &Conversation) -> Result<()> {
        let mut conversation = conversation.clone();
        conversation.updated_at = crate::core::now();
        self.store.update_conversation(&conversation)?;
        self.emitter.emit(EngineEvent::ConversationUpdated(conversation));
        Ok(())
    }

    /// Renaming isn't activity, so `updated_at` (and the order) stays.
    pub fn rename(&self, conversation_id: Uuid, title: &str) -> Result<()> {
        let title = title.trim();
        let Some(mut conversation) = self.store.conversation(conversation_id)? else { return Ok(()) };
        if title.is_empty() || conversation.title == title {
            return Ok(());
        }
        conversation.title = title.into();
        self.store.update_conversation(&conversation)?;
        self.emitter.emit(EngineEvent::ConversationUpdated(conversation));
        Ok(())
    }

    pub async fn delete(&self, conversation_id: Uuid) -> Result<()> {
        self.cancel(conversation_id);
        self.sandbox.stop(conversation_id).await;
        self.lock().on_host.remove(&conversation_id);
        let _ = std::fs::remove_dir_all(self.home.scratch_folder(conversation_id));
        self.store.delete_conversation(conversation_id)?;
        self.emitter.emit(EngineEvent::ConversationDeleted(conversation_id));
        Ok(())
    }

    // Turns

    /// Adds the user's message and starts a turn. Returns once the turn is
    /// running; follow it through `events()`. While the conversation is
    /// busy, the message is queued instead: it joins the running turn at
    /// its next step, or starts the next turn.
    pub async fn send(self: &Arc<Self>, text: &str, conversation_id: Uuid) -> Result<()> {
        let token = {
            let mut state = self.lock();
            if state.running.contains_key(&conversation_id) {
                let queue = state.queues.entry(conversation_id).or_default();
                queue.push(QueuedMessage { id: Uuid::new_v4(), text: text.into() });
                let queue = queue.clone();
                drop(state);
                self.emitter.emit(EngineEvent::QueueChanged { conversation_id, queue });
                return Ok(());
            }
            let token = CancellationToken::new();
            state.running.insert(conversation_id, token.clone());
            token
        };
        self.begin(conversation_id, token, Start::Messages(vec![text.into()])).await
    }

    /// Removes a queued message before it's delivered.
    pub fn unqueue(&self, message_id: Uuid, conversation_id: Uuid) {
        let queue = {
            let mut state = self.lock();
            let Some(queue) = state.queues.get_mut(&conversation_id) else { return };
            let before = queue.len();
            queue.retain(|message| message.id != message_id);
            if queue.len() == before {
                return;
            }
            queue.clone()
        };
        self.emitter.emit(EngineEvent::QueueChanged { conversation_id, queue });
    }

    /// Starts a turn without a new message, so the model picks up where a
    /// failed, stopped or interrupted turn left off.
    pub async fn continue_conversation(self: &Arc<Self>, conversation_id: Uuid) -> Result<()> {
        let token = self.reserve(conversation_id)?;
        self.begin(conversation_id, token, Start::Continue).await
    }

    /// Answers the last user message again: everything after it is
    /// removed, and a new turn starts from it.
    pub async fn retry(self: &Arc<Self>, conversation_id: Uuid) -> Result<()> {
        let token = self.reserve(conversation_id)?;
        self.begin(conversation_id, token, Start::Retry).await
    }

    pub fn cancel(&self, conversation_id: Uuid) {
        if let Some(token) = self.lock().running.get(&conversation_id) {
            token.cancel();
        }
    }

    pub fn respond(&self, request_id: Uuid, response: InputResponse) {
        self.broker.respond(request_id, response);
    }

    pub fn open_input_requests(&self) -> Vec<InputRequest> {
        self.broker.open_requests()
    }

    pub fn running_conversations(&self) -> Vec<Uuid> {
        self.lock().running.keys().copied().collect()
    }

    /// Marks a conversation as busy, so messages queue and Stop reaches it.
    fn reserve(&self, conversation_id: Uuid) -> Result<CancellationToken> {
        let mut state = self.lock();
        if state.running.contains_key(&conversation_id) {
            return Err(Error::Provider("This conversation is already running.".into()));
        }
        let token = CancellationToken::new();
        state.running.insert(conversation_id, token.clone());
        Ok(token)
    }

    /// Prepares and starts a turn on a reserved conversation, releasing it
    /// if the turn can't start.
    async fn begin(self: &Arc<Self>, conversation_id: Uuid, token: CancellationToken, start: Start) -> Result<()> {
        match self.prepare(conversation_id, start).await {
            Ok(Some(runner)) => {
                self.spawn(runner, token, conversation_id);
                Ok(())
            }
            Ok(None) => {
                self.lock().running.remove(&conversation_id);
                Ok(())
            }
            Err(error) => {
                self.lock().running.remove(&conversation_id);
                Err(error)
            }
        }
    }

    /// Runs the turn in a task of its own. Not inline in `begin`: the task
    /// ends in `turn_ended`, which may call `begin` again, and the compiler
    /// can only prove that cycle `Send` from a function that isn't async.
    fn spawn(self: &Arc<Self>, runner: TurnRunner, token: CancellationToken, conversation_id: Uuid) {
        let engine = self.clone();
        tokio::spawn(async move {
            runner.run(token).await;
            engine.turn_ended(conversation_id).await;
        });
    }

    /// Everything before the turn runs: its messages, its row and its
    /// runner. `None` when there's nothing to do (a retry with no message).
    async fn prepare(self: &Arc<Self>, conversation_id: Uuid, start: Start) -> Result<Option<TurnRunner>> {
        self.reload_config().await;
        let mut conversation = self
            .store
            .conversation(conversation_id)?
            .ok_or_else(|| Error::Database(format!("No conversation with id {conversation_id}.")))?;
        let model = conversation.model.clone().or_else(|| self.config().default_model).ok_or_else(|| {
            Error::InvalidConfig { file: "config.json".into(), reason: "no model selected and no defaultModel set".into() }
        })?;
        let provider = self.provider(&model)?;

        match start {
            Start::Messages(texts) => {
                for text in &texts {
                    let item = Item::new(conversation_id, None, Payload::Message(Message::user(text)));
                    self.store.append(&item)?;
                    self.emitter.emit(EngineEvent::ItemAdded(item));
                }
                // Titles aren't generated: the first message names the conversation.
                if conversation.title.is_empty() {
                    conversation.title = provisional_title(&texts[0]);
                }
                conversation.model = Some(model.clone());
                self.update(&conversation)?;
            }
            Start::Continue => {}
            Start::Retry => {
                let items = self.store.items(conversation_id)?;
                let Some(message) = items
                    .iter()
                    .rev()
                    .find(|item| matches!(&item.payload, Payload::Message(m) if m.role == Role::User))
                else {
                    return Ok(None);
                };
                let ids = self.store.remove_items_after(message.id, conversation_id)?;
                if !ids.is_empty() {
                    self.emitter.emit(EngineEvent::ItemsRemoved { conversation_id, ids });
                }
            }
        }

        let turn = self.store.begin_turn(conversation_id, &model)?;
        self.emitter.emit(EngineEvent::TurnStarted(turn.clone()));
        self.runner(turn, &conversation, provider).map(Some)
    }

    fn runner(self: &Arc<Self>, turn: crate::store::Turn, conversation: &Conversation, provider: Provider) -> Result<TurnRunner> {
        let config = self.config();
        let folders = self.store.folders(conversation.id)?;
        let mounts = sandbox::plan(&folders, &self.home.scratch_folder(conversation.id));
        let memories = self.store.memories()?;
        let registry = self.registry(conversation.id);
        let mode = self.shell_mode(conversation.id);
        let image = Settings::new(&config.sandbox).image;
        let choice = |model: &ModelRef, provider: Provider| {
            let model_config = config.model_config(model);
            let use_tools = provider.supports_tools();
            let tools: Vec<String> =
                if use_tools { registry.specs().into_iter().map(|spec| spec.name).collect() } else { Vec::new() };
            ModelChoice {
                model: model.clone(),
                max_output_tokens: model_config.and_then(|m| m.max_output_tokens),
                reasoning_effort: model_config.and_then(|m| m.reasoning_effort.clone()),
                context_window: config.context_window(model),
                instructions: instructions::build(conversation, &folders, &mounts, mode, &image, &memories, &tools),
                use_tools,
                provider,
            }
        };
        let mut choices = vec![choice(&turn.model, provider.clone())];
        for fallback in config.model_config(&turn.model).map(|m| m.fallbacks.clone()).unwrap_or_default() {
            // A fallback whose provider isn't configured can't help; skip it.
            if fallback != turn.model
                && let Ok(provider) = self.provider(&fallback) {
                    choices.push(choice(&fallback, provider));
                }
        }
        let mut limits = self.lock().limits;
        limits.compaction_threshold = config.compaction_threshold();
        Ok(TurnRunner {
            engine: self.clone(),
            conversation_id: conversation.id,
            interaction: Interaction { broker: self.broker.clone(), store: self.store.clone(), turn_id: turn.id },
            compactor: self.compactor(&turn.model, provider),
            turn,
            choices,
            folders,
            registry,
            limits,
        })
    }

    /// Hands the queue to the running turn and empties it.
    fn take_queued(&self, conversation_id: Uuid) -> Vec<String> {
        let queue = self.lock().queues.remove(&conversation_id).unwrap_or_default();
        if queue.is_empty() {
            return Vec::new();
        }
        self.emitter.emit(EngineEvent::QueueChanged { conversation_id, queue: Vec::new() });
        queue.into_iter().map(|message| message.text).collect()
    }

    /// Frees the conversation, then starts a turn for anything queued too
    /// late to join (or queued before Stop: probably a redirection).
    async fn turn_ended(self: &Arc<Self>, conversation_id: Uuid) {
        self.lock().running.remove(&conversation_id);
        let queued = self.take_queued(conversation_id);
        if queued.is_empty() {
            return;
        }
        let Ok(token) = self.reserve(conversation_id) else { return };
        if let Err(error) = self.begin(conversation_id, token, Start::Messages(queued)).await {
            self.emitter.emit(EngineEvent::ConfigFailed(error.to_string()));
        }
    }

    // Compaction and context

    /// Summarizes the conversation up to its latest exchange, which stays
    /// verbatim. Returns when done; Stop cancels it.
    pub async fn compact(self: &Arc<Self>, conversation_id: Uuid) -> Result<()> {
        let token = self.reserve(conversation_id)?;
        let result = async {
            let conversation = self
                .store
                .conversation(conversation_id)?
                .ok_or_else(|| Error::Database(format!("No conversation with id {conversation_id}.")))?;
            let model = conversation.model.or_else(|| self.config().default_model).ok_or_else(|| {
                Error::InvalidConfig { file: "config.json".into(), reason: "no model selected and no defaultModel set".into() }
            })?;
            let compactor = self.compactor(&model, self.provider(&model)?);
            let items = self.store.items(conversation_id)?;
            let cut = compactor::cut(&items, usize::MAX).ok_or_else(|| {
                Error::Provider("Nothing to summarize yet: the conversation is a single exchange.".into())
            })?;
            let _compacting = turn::Compacting::start(self, conversation_id);
            let item = tokio::select! {
                item = compactor.compact(&items, cut, conversation_id, None, &self.store) => item?,
                _ = token.cancelled() => return Err(Error::Cancelled),
            };
            self.emitter.emit(EngineEvent::ItemAdded(item));
            Ok(())
        }
        .await;
        self.turn_ended(conversation_id).await;
        result
    }

    /// Summaries come from the utility model when one is set, otherwise
    /// from the conversation's own model.
    fn compactor(&self, model: &ModelRef, provider: Provider) -> Compactor {
        if let Some(utility) = self.config().utility_model
            && let Ok(provider) = self.provider(&utility) {
                return Compactor { provider, model: utility.model };
            }
        Compactor { provider, model: model.model.clone() }
    }

    /// An estimate of how much of the model's context the conversation
    /// fills, in tokens, and what fills it.
    pub fn context_usage(&self, conversation_id: Uuid) -> Result<ContextUsage> {
        let Some(conversation) = self.store.conversation(conversation_id)? else { return Ok(ContextUsage::default()) };
        let config = self.config();
        let model = conversation.model.clone().or(config.default_model.clone());
        let items = self.store.items(conversation_id)?;
        let folders = self.store.folders(conversation_id)?;
        let memories = self.store.memories()?;
        let uses_tools = model.as_ref().and_then(|model| self.provider(model).ok()).is_none_or(|p| p.supports_tools());
        let tools = if uses_tools { self.registry(conversation_id).specs() } else { Vec::new() };
        let names: Vec<String> = tools.iter().map(|spec| spec.name.clone()).collect();
        let mounts = sandbox::plan(&folders, &self.home.scratch_folder(conversation_id));
        let image = Settings::new(&config.sandbox).image;
        let history = turn::history(&items);
        let request = crate::core::InferenceRequest {
            model: model.as_ref().map(|model| model.model.clone()).unwrap_or_default(),
            instructions: instructions::build(
                &conversation,
                &folders,
                &mounts,
                self.shell_mode(conversation_id),
                &image,
                &memories,
                &names,
            ),
            items: history.clone(),
            tools,
            ..Default::default()
        };
        let total = compactor::request_tokens(&request);
        let memory = memories.iter().map(|m| m.handle().len() + m.content.len() + 3).sum::<usize>() / 4;
        let tool_output = compactor::tokens(
            history.iter().filter(|payload| matches!(payload, Payload::ToolCall(_) | Payload::ToolResult(_))),
        );
        let messages = compactor::tokens(&history) - tool_output;
        Ok(ContextUsage {
            tokens: total,
            window: model.and_then(|model| config.context_window(&model)),
            system: total.saturating_sub(messages + tool_output + memory),
            memory,
            messages,
            tool_output,
        })
    }
}

/// The first line of the first message, at most 60 characters.
pub fn provisional_title(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or(text).trim();
    if line.chars().count() > 60 { format!("{}…", crate::tools::prefix(line, 57)) } else { line.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisional_titles() {
        assert_eq!(provisional_title("Hello there\nsecond line"), "Hello there");
        assert_eq!(provisional_title(&"a".repeat(70)), format!("{}…", "a".repeat(57)));
    }
}
