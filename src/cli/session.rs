//! A conversation in the terminal: a session of many turns, or one turn
//! with `-p`. Engine events, typed input and signals all arrive on one
//! channel and are handled in order, so nothing races.

use super::arguments::{Failure, Invocation, Resume, usage};
use super::commands;
use super::line_editor::{Action, LineEditor, Prompt};
use super::terminal::{self, Ending, InputReader, Mode, Stream, Style, Typed, header, tty};
use kuri::Engine;
use kuri::core::{InferenceEvent, Item, ModelRef, Payload, Role, StopReason, ToolCall};
use kuri::sandbox::{SandboxStatus, ShellMode};
use kuri::events::{EngineEvent, TurnOutcome};
use kuri::interaction::{ApprovalRequest, InputKind, InputRequest, InputResponse, Question};
use kuri::store::{Conversation, ConversationFolder};
use kuri::tools::ToolOutput;
use kuri::tools::tasklist::{self, Status};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use uuid::Uuid;

enum Input {
    Event(EngineEvent),
    Line(String),
    Keys(Vec<u8>),
    End,
    Interrupt,
    Terminate(i32),
}

/// Lines of a command's output shown as it runs; the rest are counted.
const OUTPUT_LINES: usize = 8;
/// How much of a tool call's arguments an approval shows.
const ARGUMENTS_SHOWN: usize = 240;
/// How wide `/context`'s bar is, at most.
const CONTEXT_BAR_WIDTH: usize = 60;
/// The bar's cells: squares, a row of them read as one bar.
const CONTEXT_BAR_CELL: &str = "■";
/// Narrower than this, `/help`'s summaries wrap anyway rather than
/// stacking a word per line.
const HELP_MINIMUM_ROOM: usize = 20;

/// How many conversations `/chat` lists, most recent first.
const CHAT_ROWS: usize = 15;
const CHAT_USAGE: &str = "Usage: /chat [ls], /chat open <id>, /chat delete <id>";

/// Name, arguments, what it does: as `/help` lists them.
const COMMANDS: [(&str, &str, &str); 11] = [
    ("/chat", "[ls|open|delete <id>]", "list the conversations, or open or delete one"),
    ("/model", "[provider/model]", "show the models, or switch to one"),
    ("/mode", "[sandbox|host [auto]]", "show where the model's commands run, or switch"),
    ("/folders", "[add|remove <path>]", "show the attached folders, or change them"),
    ("/context", "", "show what fills the context window"),
    ("/shell", "<command>", "run a command in your shell, in this folder"),
    ("/compact", "", "summarise the conversation to make room"),
    ("/retry", "", "answer the last message again"),
    ("/new", "", "start a new conversation"),
    ("/clear", "", "clear the screen; the conversation goes on"),
    ("/exit", "", "quit (Ctrl-D does too)"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Answer,
    Activity,
}

pub struct Session {
    engine: Arc<Engine>,
    invocation: Invocation,
    prompt: Option<String>,
    one_turn: bool,
    /// The answer: stdout.
    answer: &'static Stream,
    /// Tool calls, notes and questions: stdout in a session. With `-p`,
    /// stdout carries only the answer, so they go to stderr, and only when
    /// it's a terminal.
    activity: Option<&'static Stream>,
    typing: bool,
    inputs: mpsc::UnboundedReceiver<Input>,
    feed: mpsc::UnboundedSender<Input>,
    /// Subscribed before anything starts, so no event is missed.
    events: Option<mpsc::UnboundedReceiver<EngineEvent>>,
    /// What's typed, in a session; paused while a `/shell` command runs.
    reader: Option<InputReader>,
    /// Draws what's typed while kuri waits for it, when both ends are a terminal.
    editor: Option<LineEditor>,
    /// A `/shell` command has the terminal: Ctrl-C is its, not the session's.
    shell_running: Arc<AtomicBool>,

    conversation: Option<Conversation>,
    /// For the conversation made on the first message.
    new_model: Option<ModelRef>,
    new_mode: ShellMode,
    new_folders: Vec<ConversationFolder>,
    notes: Vec<String>,

    running: bool,
    queued: usize,
    stopping: bool,
    quit_after_turn: bool,
    done: bool,
    exit_code: i32,

    last_block: Option<Block>,
    thinking_shown: bool,
    answer_streamed: bool,
    /// Whether the model has answered since the turn started or its last
    /// tool call: a model may end a turn with only its thinking.
    answered: bool,
    partial_output: HashMap<String, String>,
    shown_output: HashMap<String, usize>,
    hidden_output: HashMap<String, usize>,

    /// The question being answered from stdin, in a session.
    request: Option<InputRequest>,
    answers: HashMap<String, String>,
    question_index: usize,
    /// The conversation `/chat delete` asks about, until it's answered.
    deleting: Option<Conversation>,
}

impl Session {
    pub fn new(engine: Arc<Engine>, invocation: Invocation, prompt: Option<String>) -> Session {
        let (feed, inputs) = mpsc::unbounded_channel();
        let events = Some(engine.events());
        let one_turn = invocation.print;
        let activity = if one_turn { Some(terminal::err()).filter(|err| err.is_terminal) } else { Some(terminal::out()) };
        Session {
            engine,
            invocation,
            prompt,
            one_turn,
            answer: terminal::out(),
            activity,
            typing: terminal::stdin_is_terminal(),
            inputs,
            feed,
            events,
            reader: None,
            editor: None,
            shell_running: Arc::new(AtomicBool::new(false)),
            conversation: None,
            new_model: None,
            new_mode: ShellMode::Sandbox,
            new_folders: Vec::new(),
            notes: Vec::new(),
            running: false,
            queued: 0,
            stopping: false,
            quit_after_turn: false,
            done: false,
            exit_code: 0,
            last_block: None,
            thinking_shown: false,
            answer_streamed: false,
            answered: false,
            partial_output: HashMap::new(),
            shown_output: HashMap::new(),
            hidden_output: HashMap::new(),
            request: None,
            answers: HashMap::new(),
            question_index: 0,
            deleting: None,
        }
    }

    pub async fn run(mut self) -> i32 {
        if let Some(mut events) = self.events.take() {
            let feed = self.feed.clone();
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    if feed.send(Input::Event(event)).is_err() {
                        break;
                    }
                }
            });
        }
        self.watch_signals();

        match self.prepare() {
            Ok(()) => {}
            Err(Failure::Cancelled) => return 0,
            Err(failure) => {
                terminal::err().line(&format!("kuri: {failure}"));
                return if matches!(failure, Failure::Usage(_)) { 2 } else { 1 };
            }
        }

        if self.one_turn {
            for note in self.notes.clone() {
                self.note(&note);
            }
            let prompt = self.prompt.clone().unwrap_or_default();
            self.submit(&prompt).await;
        } else {
            self.show_header(true);
            if self.typing && self.answer.is_terminal {
                terminal::save_terminal();
                let names = COMMANDS.iter().map(|command| command.0).chain(["/help", "/quit"]);
                let mut editor = LineEditor::new(self.answer, names.map(String::from).collect::<HashSet<_>>());
                editor.suggest_with(commands::suggester(self.engine.clone()));
                self.editor = Some(editor);
            }
            let feed = self.feed.clone();
            self.reader = Some(InputReader::start(move |typed| {
                feed.send(match typed {
                    Typed::Line(line) => Input::Line(line),
                    Typed::Keys(keys) => Input::Keys(keys),
                    Typed::End => Input::End,
                })
                .is_ok()
            }));
            if let Some(prompt) = self.prompt.clone() {
                self.answer.blank_line();
                self.answer.write(&format!("{} {prompt}\n", self.answer.style("›", &[Style::Bold])));
                self.submit(&prompt).await;
            } else {
                self.show_prompt();
            }
        }

        while let Some(input) = self.inputs.recv().await {
            self.handle(input).await;
            if self.done {
                break;
            }
        }
        if let Some(editor) = self.editor.as_mut() {
            editor.finish();
        }
        self.stop_listening();
        self.farewell();
        self.exit_code
    }

    /// Ctrl-C stops a turn instead of killing the process mid-write; it
    /// reaches every process in the terminal's foreground group, a `/shell`
    /// command and this one alike, and while the command runs it's the
    /// command's, so it's dropped here rather than acted on after.
    fn watch_signals(&self) {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut interrupts) = signal(SignalKind::interrupt()) {
            let feed = self.feed.clone();
            let shell_running = self.shell_running.clone();
            tokio::spawn(async move {
                while interrupts.recv().await.is_some() {
                    if !shell_running.load(Ordering::Relaxed) && feed.send(Input::Interrupt).is_err() {
                        break;
                    }
                }
            });
        }
        for (kind, code) in [(SignalKind::terminate(), 143), (SignalKind::hangup(), 129)] {
            if let Ok(mut signals) = signal(kind) {
                let feed = self.feed.clone();
                tokio::spawn(async move {
                    if signals.recv().await.is_some() {
                        let _ = feed.send(Input::Terminate(code));
                    }
                });
            }
        }
    }

    // Starting

    fn prepare(&mut self) -> Result<(), Failure> {
        if let Some(model) = &self.invocation.model
            && !self.engine.config().providers.contains_key(&model.provider)
        {
            return Err(kuri::Error::UnknownProvider(model.provider.clone()).into());
        }
        match self.invocation.resume.clone() {
            None => {}
            Some(Resume::LatestHere) => {
                self.conversation = commands::latest(&commands::current(), &self.engine)?;
                if self.conversation.is_none() {
                    self.notes.push("No conversation is attached to this folder yet: starting a new one.".into());
                }
            }
            Some(Resume::Pick) => {
                if !self.typing {
                    return usage("-r without an id needs a terminal to choose in");
                }
                self.conversation = Some(commands::pick(&self.engine)?.ok_or(Failure::Cancelled)?);
            }
            Some(Resume::Id(prefix)) => self.conversation = Some(commands::find(&prefix, &self.engine)?),
        }
        if let (Some(conversation), Some(model)) = (self.conversation.as_mut(), &self.invocation.model)
            && conversation.model.as_ref() != Some(model)
        {
            conversation.model = Some(model.clone());
            self.engine.update(conversation)?;
        }
        if self.conversation.is_none() {
            self.new_model = self.invocation.model.clone();
            let (folders, note) = commands::for_new_conversation(&self.invocation)?;
            self.new_folders = folders;
            self.notes.extend(note);
        }
        Ok(())
    }

    fn current_mode(&self) -> ShellMode {
        self.conversation_id().map_or(self.new_mode, |id| self.engine.shell_mode(id))
    }

    fn current_model(&self) -> Option<ModelRef> {
        self.conversation
            .as_ref()
            .and_then(|conversation| conversation.model.clone())
            .or_else(|| self.new_model.clone())
            .or_else(|| self.engine.config().default_model)
    }

    /// On a clean screen: the session starts there, and `/clear` goes back
    /// to it. Only the start shows a resumed conversation's last exchange.
    fn show_header(&mut self, last_exchange: bool) {
        let answer = self.answer;
        if answer.is_terminal {
            let folders = self.current_folders().unwrap_or_default();
            let mut place = if folders.is_empty() {
                "no folder".to_string()
            } else {
                folders.iter().map(commands::describe).collect::<Vec<_>>().join(", ")
            };
            let model_name =
                self.current_model().map_or("no model: set defaultModel in config.json".into(), |model| model.to_string());
            // Kept on its line: wrapped, it would run back under the hero.
            let room = answer.columns() as isize - header::indent() as isize - model_name.chars().count() as isize - 3;
            let count = place.chars().count();
            if count as isize > room {
                let keep = (room - 1).max(1) as usize;
                place = format!("…{}", place.chars().skip(count.saturating_sub(keep)).collect::<String>());
            }
            answer.clear_screen();
            answer.write(&header::text(
                &[
                    format!("{} {}", answer.style("Yakiguri", &[Style::Bold]), answer.style(crate::VERSION, &[Style::Dim])),
                    format!("{model_name}{}{place}", answer.style(" · ", &[Style::Dim])),
                    format!(
                        "{}{}",
                        self.command_name("/help"),
                        answer.style(" for commands · Ctrl-C stops a turn · Ctrl-D quits", &[Style::Dim])
                    ),
                ],
                answer,
            ));
        }
        if !last_exchange {
            return;
        }
        for note in self.notes.clone() {
            self.note(&note);
        }
        if let Some(conversation) = self.conversation.clone() {
            self.show_last_exchange(&conversation);
        }
    }

    /// A command's name, as `/help` and the header show it.
    fn command_name(&self, name: &str) -> String {
        self.answer.style(name, &[Style::Bold, Style::Accent])
    }

    /// What a resumed conversation was last about: its last message and the answer to it.
    fn show_last_exchange(&self, conversation: &Conversation) {
        let answer = self.answer;
        answer.blank_line();
        answer.line(&answer.style(&format!("Continuing “{}”", commands::title(conversation)), &[Style::Dim]));
        let Ok(items) = self.engine.store.items(conversation.id) else { return };
        let message = |item: &Item, role: Role| match &item.payload {
            Payload::Message(message) if message.role == role => Some(message.text.clone()),
            _ => None,
        };
        let Some(last) = items.iter().rposition(|item| message(item, Role::User).is_some()) else { return };
        let question = message(&items[last], Role::User).unwrap_or_default();
        let reply: Vec<String> = items[last + 1..].iter().filter_map(|item| message(item, Role::Assistant)).collect();
        answer.blank_line();
        answer.line(&format!("{} {question}", answer.style("›", &[Style::Bold])));
        if !reply.is_empty() {
            answer.blank_line();
            answer.line(&reply.join("\n\n"));
        }
    }

    // Inputs

    async fn handle(&mut self, input: Input) {
        match input {
            Input::Event(event) => {
                // Output goes where the prompt was, and the prompt under it.
                if let Some(editor) = self.editor.as_mut() {
                    editor.hide();
                }
                self.handle_event(event).await;
                if let Some(editor) = self.editor.as_mut() {
                    editor.show();
                }
            }
            Input::Line(line) => {
                if self.typing {
                    self.answer.input_ended();
                }
                self.handle_line(&line).await;
            }
            Input::Keys(keys) => {
                let Some(action) = self.editor.as_mut().and_then(|editor| editor.feed(&keys)) else { return };
                self.stop_listening();
                match action {
                    Action::Submit(line) => self.handle_line(&line).await,
                    Action::Interrupt => self.interrupt(),
                    Action::EndOfInput => self.end_of_input(),
                }
            }
            Input::End => self.end_of_input(),
            Input::Interrupt => {
                if self.typing {
                    self.answer.control_echoed();
                }
                self.interrupt();
            }
            Input::Terminate(code) => {
                self.exit_code = code;
                self.done = true;
            }
        }
    }

    fn end_of_input(&mut self) {
        self.deleting = None;
        if let Some(asked) = self.request.take() {
            // Quitting declines the question, so the turn can end.
            self.engine.respond(asked.id, declined(&asked.kind, ""));
        }
        if self.running {
            self.quit_after_turn = true;
            self.note("Finishing this turn first; Ctrl-C stops it.");
        } else {
            self.done = true;
        }
    }

    fn interrupt(&mut self) {
        if let (true, Some(id)) = (self.running, self.conversation_id()) {
            if self.stopping {
                // A second Ctrl-C while the first is still stopping: leave now.
                self.exit_code = 130;
                self.done = true;
            } else {
                self.stopping = true;
                self.engine.cancel(id);
            }
        } else if self.one_turn {
            self.exit_code = 130;
            self.done = true;
        } else {
            self.answer.end_line();
            if self.deleting.take().is_some() {
                self.note("Kept.");
            } else {
                self.note("Ctrl-D quits.");
            }
            self.show_prompt();
        }
    }

    async fn handle_line(&mut self, line: &str) {
        if self.request.is_some() {
            self.answer_question(line);
            return;
        }
        if let Some(conversation) = self.deleting.take() {
            if is_yes(line.trim()) {
                if let Err(failure) = self.delete(conversation).await {
                    self.failure(&failure.to_string());
                }
            } else {
                self.note("Kept.");
            }
            self.show_prompt();
            return;
        }
        let text = line.trim();
        if text.is_empty() {
            self.show_prompt();
            return;
        }
        let word = text.split(' ').next().unwrap_or("");
        if word.len() > 1 && word.starts_with('/') && word[1..].bytes().all(|byte| byte.is_ascii_lowercase()) {
            self.command(text).await;
        } else {
            self.submit(text).await;
        }
    }

    async fn submit(&mut self, text: &str) {
        let sent = match self.conversation_for_sending().await {
            Ok(id) => {
                let busy = self.engine.running_conversations().contains(&id);
                self.engine.send(text, id).await.map(|()| busy).map_err(Failure::from)
            }
            Err(failure) => Err(failure),
        };
        match sent {
            Ok(true) => self.note("Queued: it joins the turn at its next step."),
            Ok(false) => {}
            Err(failure) => {
                self.failure(&failure.to_string());
                if self.one_turn {
                    self.exit_code = 1;
                    self.done = true;
                } else {
                    self.show_prompt();
                }
            }
        }
    }

    fn conversation_id(&self) -> Option<Uuid> {
        self.conversation.as_ref().map(|conversation| conversation.id)
    }

    /// The conversation is made with the first message, so a session left
    /// without one leaves nothing behind.
    async fn conversation_for_sending(&mut self) -> Result<Uuid, Failure> {
        if let Some(id) = self.conversation_id() {
            return Ok(id);
        }
        let created = self.engine.new_conversation(self.new_model.clone())?;
        if !self.new_folders.is_empty() {
            self.engine.set_folders(self.new_folders.clone(), created.id).await?;
        }
        self.engine.set_shell_mode(std::mem::take(&mut self.new_mode), created.id);
        let id = created.id;
        self.conversation = Some(created);
        Ok(id)
    }

    fn current_folders(&self) -> Result<Vec<ConversationFolder>, Failure> {
        match self.conversation_id() {
            Some(id) => Ok(self.engine.folders(id)?),
            None => Ok(self.new_folders.clone()),
        }
    }

    // Events

    async fn handle_event(&mut self, event: EngineEvent) {
        let ours = |id: Uuid| Some(id) == self.conversation_id();
        match event {
            EngineEvent::ConversationUpdated(updated) if ours(updated.id) => self.conversation = Some(updated),
            EngineEvent::TurnStarted(turn) if ours(turn.conversation_id) => {
                self.running = true;
                self.stopping = false;
                self.thinking_shown = false;
                self.answer_streamed = false;
                self.answered = false;
            }
            EngineEvent::Inference { conversation_id, event } if ours(conversation_id) => self.render_inference(event),
            EngineEvent::ItemAdded(item) if ours(item.conversation_id) => self.render_item(item),
            EngineEvent::ToolOutput { conversation_id, call_id, text } if ours(conversation_id) => self.output(&text, &call_id),
            EngineEvent::ToolFinished { conversation_id, call, output } if ours(conversation_id) => self.finished(&call, &output),
            EngineEvent::InputRequested(asked) if ours(asked.conversation_id()) => self.ask(asked),
            EngineEvent::InputResolved(id) if Some(id) == self.request.as_ref().map(|request| request.id) => {
                // Answered elsewhere, or the turn was stopped.
                self.request = None;
                if let Some(editor) = self.editor.as_mut() {
                    editor.finish();
                }
                self.stop_listening();
            }
            EngineEvent::ModelFallback { conversation_id, from, to, reason } if ours(conversation_id) => {
                self.note(&format!("{from} failed ({reason}); {to} takes over."));
            }
            EngineEvent::Compacting { conversation_id, active } if ours(conversation_id) && self.running => {
                self.note(if active { "Summarising the conversation to make room…" } else { "Summarised." });
            }
            EngineEvent::QueueChanged { conversation_id, queue } if ours(conversation_id) => self.queued = queue.len(),
            EngineEvent::TurnFinished { conversation_id, outcome, .. } if ours(conversation_id) => self.finish(outcome),
            EngineEvent::ConfigFailed(message) => self.note(&message),
            _ => {}
        }
    }

    fn render_inference(&mut self, event: InferenceEvent) {
        match event {
            InferenceEvent::TextDelta(text) => {
                self.begin(Block::Answer, self.answer);
                self.answer.write(&text);
                self.answer_streamed = true;
                self.thinking_shown = false;
            }
            InferenceEvent::ReasoningDelta(_) => {
                let Some(activity) = self.activity else { return };
                if self.thinking_shown {
                    return;
                }
                self.thinking_shown = true;
                self.begin(Block::Activity, activity);
                activity.line(&activity.style("thinking…", &[Style::Dim, Style::Italic]));
            }
            _ => {}
        }
    }

    fn render_item(&mut self, item: Item) {
        match item.payload {
            Payload::Message(message) if message.role == Role::Assistant => {
                // Some providers send the whole text at once, with no deltas.
                if !self.answer_streamed && !message.text.is_empty() {
                    self.begin(Block::Answer, self.answer);
                    self.answer.write(&message.text);
                }
                self.answer_streamed = false;
                self.answered |= !message.text.trim().is_empty();
            }
            Payload::ToolCall(call) => {
                self.answered = false;
                self.show(&call);
            }
            _ => {}
        }
        self.thinking_shown = false;
    }

    fn show(&mut self, call: &ToolCall) {
        let Some(activity) = self.activity else { return };
        let arguments: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let dim = |text: &str| activity.style(text, &[Style::Dim]);
        let line = match call.name.as_str() {
            "shell" => {
                let mut lines = arguments["command"].as_str().unwrap_or("").lines();
                let first = lines.next().unwrap_or("");
                let more = if lines.next().is_some() { dim(" …") } else { String::new() };
                format!("{} {first}{more}", dim("$"))
            }
            "tasklist" => {
                self.begin(Block::Activity, activity);
                for entry in tasklist::entries(&call.arguments).unwrap_or_default() {
                    activity.line(&match entry.status {
                        Status::Pending => format!("{} {}", dim("○"), entry.content),
                        Status::InProgress => format!("{} {}", activity.style("◐", &[Style::Yellow]), entry.content),
                        Status::Completed => dim(&format!("● {}", entry.content)),
                    });
                }
                return;
            }
            "clarify" => return,
            "memory" => format!("{} Change memory", dim("•")),
            "conversation_search" => {
                let query = arguments["query"].as_str().map(|query| format!(" for “{query}”")).unwrap_or_default();
                format!("{} Search conversations{query}", dim("•"))
            }
            name => format!("{} {name}", dim("•")),
        };
        self.begin(Block::Activity, activity);
        activity.line(&line);
    }

    /// A running command's output, line by line: a chunk can end mid-line.
    fn output(&mut self, text: &str, call_id: &str) {
        let mut buffer = self.partial_output.remove(call_id).unwrap_or_default() + text;
        while let Some(end) = buffer.find('\n') {
            let line: String = buffer.drain(..=end).collect();
            self.output_line(line.trim_end_matches(['\n', '\r']), call_id);
        }
        self.partial_output.insert(call_id.into(), buffer);
    }

    fn output_line(&mut self, text: &str, call_id: &str) {
        let Some(activity) = self.activity else { return };
        let shown = self.shown_output.get(call_id).copied().unwrap_or(0);
        if shown >= OUTPUT_LINES {
            *self.hidden_output.entry(call_id.into()).or_default() += 1;
            return;
        }
        self.shown_output.insert(call_id.into(), shown + 1);
        self.begin(Block::Activity, activity);
        activity.line(&format!("{}{}", activity.style("  │ ", &[Style::Dim]), activity.style(text, &[Style::Dim])));
    }

    fn finished(&mut self, call: &ToolCall, result: &ToolOutput) {
        if let Some(rest) = self.partial_output.remove(&call.id)
            && !rest.is_empty()
        {
            self.output_line(&rest, &call.id);
        }
        let lines: Vec<&str> = result.text.lines().collect();
        let red = |stream: &Stream, text: &str| stream.style(text, &[Style::Red]);
        if call.name == "shell" {
            // A quick command may print nothing live; its result still has the output.
            if !self.shown_output.contains_key(&call.id) {
                for line in lines.iter().skip(1).filter(|line| **line != "(no output)") {
                    self.output_line(line, &call.id);
                }
            }
            let hidden = self.hidden_output.remove(&call.id);
            self.shown_output.remove(&call.id);
            let Some(activity) = self.activity else { return };
            if let Some(hidden) = hidden {
                let plural = if hidden == 1 { "" } else { "s" };
                activity.line(&activity.style(&format!("  │ … {hidden} more line{plural}"), &[Style::Dim]));
            }
            if let Some(status) = lines.first() {
                let code = status.strip_prefix("Exit code ").and_then(|rest| rest.strip_suffix('.'));
                match code {
                    Some(code) if code != "0" => activity.line(&red(activity, &format!("  ✗ exit {code}"))),
                    Some(_) => {}
                    None if result.is_error => activity.line(&red(activity, &format!("  ✗ {status}"))),
                    None => {}
                }
            }
        } else if result.is_error
            && let Some(activity) = self.activity
        {
            activity.line(&red(activity, &format!("  ✗ {}", lines.first().unwrap_or(&"failed"))));
        }
    }

    fn finish(&mut self, outcome: TurnOutcome) {
        self.running = false;
        self.stopping = false;
        self.answer.end_line();
        match outcome {
            TurnOutcome::Completed(StopReason::MaxTokens) => self.note("The answer reached the model's output limit."),
            // Local models now and then write their answer without closing
            // their thinking, and the server files it all as reasoning.
            TurnOutcome::Completed(_) if !self.answered => {
                if self.one_turn {
                    self.note("The model only thought, and gave no answer.");
                    self.exit_code = 1;
                } else {
                    self.note("The model only thought, and gave no answer: /retry asks again.");
                }
            }
            TurnOutcome::Completed(_) => {}
            TurnOutcome::Failed(message) => {
                self.failure(&message);
                if self.one_turn {
                    self.exit_code = 1;
                }
            }
            TurnOutcome::Cancelled => {
                self.note("Stopped.");
                if self.one_turn {
                    self.exit_code = 130;
                }
            }
        }
        if self.one_turn || self.quit_after_turn {
            self.done = true;
        } else if self.queued == 0 {
            self.show_prompt();
        }
    }

    // Questions

    fn ask(&mut self, asked: InputRequest) {
        if self.one_turn {
            self.ask_on_tty(asked);
            return;
        }
        let answer = self.answer;
        match &asked.kind {
            InputKind::Approval(approval) => {
                let line = format!(
                    "{} Allow {}? {}",
                    answer.style("?", &[Style::Yellow]),
                    describe(approval, self.engine.shell_mode(approval.conversation_id)),
                    answer.style("[y/N]", &[Style::Dim])
                );
                self.request = Some(asked);
                self.begin(Block::Activity, answer);
                answer.line(&line);
                self.listen_for_answer();
            }
            InputKind::Clarify(clarify) => {
                let Some(first) = clarify.questions.first().cloned() else {
                    self.engine.respond(asked.id, InputResponse::Answers(HashMap::new()));
                    return;
                };
                self.request = Some(asked);
                self.answers.clear();
                self.question_index = 0;
                self.show_question(&first);
            }
        }
    }

    fn show_question(&mut self, question: &Question) {
        let answer = self.answer;
        self.begin(Block::Activity, answer);
        answer.line(&format!("{} {}", answer.style("?", &[Style::Yellow]), question.question));
        for (index, option) in question.options.iter().flatten().enumerate() {
            answer.line(&format!("{} {option}", answer.style(&format!("  {}.", index + 1), &[Style::Dim])));
        }
        self.listen_for_answer();
    }

    fn listen_for_answer(&mut self) {
        let styled = format!("{} ", self.answer.style("  ›", &[Style::Bold]));
        self.listen(Prompt { text: "  › ".into(), styled }, false);
    }

    fn answer_question(&mut self, line: &str) {
        let Some(asked) = self.request.clone() else { return };
        let text = line.trim();
        match &asked.kind {
            InputKind::Approval(_) => {
                self.request = None;
                self.engine.respond(asked.id, InputResponse::Approved(is_yes(text)));
            }
            InputKind::Clarify(clarify) => {
                let question = &clarify.questions[self.question_index];
                self.answers.insert(question.id.clone(), choice(text, &question.options));
                self.question_index += 1;
                if let Some(next) = clarify.questions.get(self.question_index) {
                    self.show_question(next);
                } else {
                    self.request = None;
                    self.engine.respond(asked.id, InputResponse::Answers(std::mem::take(&mut self.answers)));
                }
            }
        }
    }

    /// `-p` has stdin and stdout taken, so it asks on the terminal itself,
    /// or, with none, declines. Asked on a thread of its own: Ctrl-C must
    /// still reach the session while the question waits.
    fn ask_on_tty(&mut self, asked: InputRequest) {
        let engine = self.engine.clone();
        let mode = engine.shell_mode(asked.conversation_id());
        if !tty::is_available() {
            if let InputKind::Approval(approval) = &asked.kind {
                self.note(&format!("Declined {}: there's no terminal to ask on.", describe(approval, mode)));
            }
            engine.respond(asked.id, declined(&asked.kind, "(No answer: kuri -p had no terminal to ask on.)"));
            return;
        }
        tokio::task::spawn_blocking(move || {
            let response = match &asked.kind {
                InputKind::Approval(approval) => {
                    let reply = tty::ask(&format!("Allow {}? [y/N] ", describe(approval, mode))).unwrap_or_default();
                    InputResponse::Approved(is_yes(reply.trim()))
                }
                InputKind::Clarify(clarify) => InputResponse::Answers(
                    clarify
                        .questions
                        .iter()
                        .map(|question| {
                            let options: String = question
                                .options
                                .iter()
                                .flatten()
                                .enumerate()
                                .map(|(index, option)| format!("  {}. {option}\n", index + 1))
                                .collect();
                            let reply = tty::ask(&format!("? {}\n{options}  › ", question.question)).unwrap_or_default();
                            (question.id.clone(), choice(reply.trim(), &question.options))
                        })
                        .collect(),
                ),
            };
            engine.respond(asked.id, response);
        });
    }

    // Commands

    async fn command(&mut self, text: &str) {
        let (name, argument) = match text.split_once(' ') {
            Some((name, rest)) => (name, Some(rest.trim()).filter(|rest| !rest.is_empty())),
            None => (text, None),
        };
        let mut starts_turn = false;
        let result = match name {
            "/help" => {
                self.help();
                Ok(())
            }
            "/clear" => {
                self.show_header(false);
                Ok(())
            }
            "/shell" => match argument {
                Some(command) => {
                    self.run_shell(command).await;
                    Ok(())
                }
                None => usage("Usage: /shell <command>"),
            },
            "/exit" | "/quit" => {
                self.done = true;
                return;
            }
            "/new" => self.new_conversation(),
            "/chat" => self.chat(argument),
            "/model" => self.model(argument).await,
            "/mode" => self.mode(argument),
            "/context" => self.context(),
            "/folders" => self.folders(argument).await,
            "/compact" => self.compact().await,
            "/retry" => match self.conversation_id() {
                Some(id) => {
                    let result = self.engine.retry(id).await;
                    starts_turn = result.is_ok();
                    result.map_err(Failure::from)
                }
                None => usage("Nothing to retry yet."),
            },
            _ => usage(format!("Unknown command {name}. /help lists them.")),
        };
        if let Err(failure) = result {
            self.failure(&failure.to_string());
        }
        if !starts_turn {
            self.show_prompt();
        }
    }

    fn help(&mut self) {
        let answer = self.answer;
        self.begin(Block::Activity, answer);
        // Summaries line up in a column, and wrap within it in a narrow window.
        let column = COMMANDS.iter().map(|(name, arguments, _)| name.len() + 1 + arguments.chars().count()).max().unwrap_or(0) + 3;
        let room = HELP_MINIMUM_ROOM.max(answer.columns().saturating_sub(column + 1));
        for (name, arguments, summary) in COMMANDS {
            let padding = " ".repeat(column - name.len() - 1 - arguments.chars().count());
            let lines = wrap(summary, room);
            answer.line(&format!("{} {arguments}{padding}{}", self.command_name(name), answer.style(&lines[0], &[Style::Dim])));
            for line in &lines[1..] {
                answer.line(&format!("{}{}", " ".repeat(column), answer.style(line, &[Style::Dim])));
            }
        }
    }

    /// Lists the conversations, or opens or deletes one, by id prefix as
    /// `-r` takes them.
    fn chat(&mut self, argument: Option<&str>) -> Result<(), Failure> {
        let mut words = argument.unwrap_or("ls").split_whitespace();
        let action = words.next().unwrap_or("ls");
        let prefix = words.next().map(str::to_lowercase);
        if words.next().is_some() {
            return usage(CHAT_USAGE);
        }
        match (action, prefix) {
            ("ls", None) => self.list_chats(),
            ("open", Some(prefix)) => {
                if self.running {
                    return usage("Stop this turn first (Ctrl-C).");
                }
                let conversation = commands::find(&prefix, &self.engine)?;
                self.conversation = Some(conversation);
                self.new_model = None;
                self.new_folders.clear();
                self.notes.clear();
                self.queued = 0;
                self.show_header(true);
                Ok(())
            }
            ("delete", Some(prefix)) => {
                let conversation = commands::find(&prefix, &self.engine)?;
                if self.running && Some(conversation.id) == self.conversation_id() {
                    return usage("Stop this turn first (Ctrl-C).");
                }
                let answer = self.answer;
                self.begin(Block::Activity, answer);
                answer.line(&format!(
                    "{} Delete “{}”? It can't be undone. {}",
                    answer.style("?", &[Style::Yellow]),
                    commands::title(&conversation),
                    answer.style("[y/N]", &[Style::Dim])
                ));
                self.deleting = Some(conversation);
                self.listen_for_answer();
                Ok(())
            }
            _ => usage(CHAT_USAGE),
        }
    }

    /// The most recent conversations, the open one marked: its id prefix,
    /// title, when it was last active and its folders.
    fn list_chats(&mut self) -> Result<(), Failure> {
        let answer = self.answer;
        let all = commands::recent(&self.engine)?;
        self.begin(Block::Activity, answer);
        if all.is_empty() {
            answer.line("No conversations yet.");
            return Ok(());
        }
        for conversation in all.iter().take(CHAT_ROWS) {
            let open = Some(conversation.id) == self.conversation_id();
            let mut details = vec![commands::ago(conversation.updated_at)];
            details.extend(self.engine.folders(conversation.id)?.iter().map(|folder| commands::display(&folder.path)));
            let title = commands::title(conversation);
            answer.line(&format!(
                "{} {}  {}{}",
                if open { answer.style("●", &[Style::Accent]) } else { " ".into() },
                answer.style(&conversation.id.to_string()[..8], &[Style::Dim]),
                if open { answer.style(title, &[Style::Bold]) } else { title.into() },
                answer.style(&format!("  {}", details.join(" · ")), &[Style::Dim])
            ));
        }
        if all.len() > CHAT_ROWS {
            answer.line(&answer.style(&format!("  … and {} older", all.len() - CHAT_ROWS), &[Style::Dim]));
        }
        Ok(())
    }

    /// Deletes a conversation; the open one leaves a new one in its place,
    /// with its folders and model, as `/new` does.
    async fn delete(&mut self, conversation: Conversation) -> Result<(), Failure> {
        let open = Some(conversation.id) == self.conversation_id();
        let folders = self.engine.folders(conversation.id)?;
        self.engine.delete(conversation.id).await?;
        if open {
            self.conversation = None;
            self.new_folders = folders;
            self.new_model = conversation.model.clone();
            self.new_mode = ShellMode::Sandbox;
        }
        self.note(&format!("Deleted “{}”.", commands::title(&conversation)));
        Ok(())
    }

    fn new_conversation(&mut self) -> Result<(), Failure> {
        if self.running {
            return usage("Stop this turn first (Ctrl-C).");
        }
        // Every conversation starts in the sandbox (decision 0007).
        let was_on_host = self.current_mode().is_host();
        self.new_mode = ShellMode::Sandbox;
        if let Some(previous) = self.conversation.take() {
            self.new_folders = self.engine.folders(previous.id)?;
            self.new_model = previous.model;
        }
        self.note(if was_on_host { "New conversation, with commands in the sandbox again." } else { "New conversation." });
        Ok(())
    }

    async fn model(&mut self, argument: Option<&str>) -> Result<(), Failure> {
        let current = self.current_model();
        let Some(argument) = argument else {
            let answer = self.answer;
            self.begin(Block::Activity, answer);
            let models = self.engine.models().await;
            if models.is_empty() {
                answer.line("No models yet: add one to config.json.");
            }
            for model in models {
                if Some(&model) == current.as_ref() {
                    answer.line(&answer.style(&format!("● {model}"), &[Style::Bold]));
                } else {
                    answer.line(&format!("{} {model}", answer.style("○", &[Style::Dim])));
                }
            }
            return Ok(());
        };
        let Some(model) = ModelRef::parse(argument) else { return usage("A model is provider/model, as in config.json.") };
        if !self.engine.config().providers.contains_key(&model.provider) {
            return Err(kuri::Error::UnknownProvider(model.provider).into());
        }
        if let Some(conversation) = self.conversation.as_mut() {
            conversation.model = Some(model.clone());
            self.engine.update(conversation)?;
        } else {
            self.new_model = Some(model.clone());
        }
        self.note(&format!("Model: {model}"));
        Ok(())
    }

    /// Where the model's commands run: only the user switches it, and only
    /// between turns, so an approval always says where its command runs.
    fn mode(&mut self, argument: Option<&str>) -> Result<(), Failure> {
        let current = self.current_mode();
        let Some(argument) = argument else {
            let answer = self.answer;
            self.begin(Block::Activity, answer);
            for mode in ShellMode::ALL {
                let summary = answer.style(&format!("  {}", commands::mode_summary(mode)), &[Style::Dim]);
                if mode == current {
                    answer.line(&format!("{}{summary}", answer.style(&format!("● {}", mode.name()), &[Style::Bold])));
                } else {
                    answer.line(&format!("{} {}{summary}", answer.style("○", &[Style::Dim]), mode.name()));
                }
            }
            return Ok(());
        };
        let Some(mode) = ShellMode::parse(argument) else { return usage("Usage: /mode [sandbox|host [auto]]") };
        if self.running {
            return usage("Switch when the turn is over, or stop it first (Ctrl-C).");
        }
        match self.conversation_id() {
            Some(id) => self.engine.set_shell_mode(mode, id),
            None => self.new_mode = mode,
        }
        let note = match mode {
            ShellMode::Host | ShellMode::HostAuto => {
                let asking = if mode == ShellMode::Host { "; each one asks first" } else { ", without asking" };
                let mut note = format!("Commands run on your computer now, as you and with network access{asking}.");
                if self.current_folders()?.iter().any(|folder| folder.read_only) {
                    note += " Read-only folders aren't protected there.";
                }
                note
            }
            ShellMode::Sandbox if self.engine.sandbox_status() != SandboxStatus::Ready => {
                "Commands run in the sandbox now, once it's set up: kuri sandbox setup pulls its image.".into()
            }
            ShellMode::Sandbox => "Commands run in the sandbox now.".into(),
        };
        self.note(&note);
        Ok(())
    }

    async fn folders(&mut self, argument: Option<&str>) -> Result<(), Failure> {
        let mut folders = self.current_folders()?;
        let Some(argument) = argument else {
            let answer = self.answer;
            self.begin(Block::Activity, answer);
            if folders.is_empty() {
                answer.line("No folders attached.");
            }
            for folder in &folders {
                answer.line(&commands::describe(folder));
            }
            return Ok(());
        };
        if self.running {
            return usage("Stop this turn first (Ctrl-C).");
        }
        const USAGE: &str = "Usage: /folders add [--read-only] <path>, /folders remove <path>";
        let (action, mut path) = argument.split_once(' ').unwrap_or((argument, ""));
        let mut read_only = false;
        if let Some(rest) = path.strip_prefix("--read-only") {
            read_only = true;
            path = rest.trim();
        }
        if path.is_empty() {
            return usage(USAGE);
        }
        let resolved = commands::resolve(path)?;
        let same = |folder: &ConversationFolder| commands::same(folder.path.as_ref(), resolved.as_ref());
        match action {
            "add" => {
                folders.retain(|folder| !same(folder));
                folders.push(ConversationFolder { path: resolved.clone(), read_only });
            }
            "remove" => {
                let before = folders.len();
                folders.retain(|folder| !same(folder));
                if folders.len() == before {
                    return usage(format!("{} isn't attached.", commands::display(&resolved)));
                }
            }
            _ => return usage(USAGE),
        }
        match self.conversation_id() {
            Some(id) => self.engine.set_folders(folders.clone(), id).await?,
            None => self.new_folders = folders.clone(),
        }
        self.note(&if folders.is_empty() {
            "No folders attached.".to_string()
        } else {
            format!("Folders: {}", folders.iter().map(commands::describe).collect::<Vec<_>>().join(", "))
        });
        Ok(())
    }

    async fn compact(&mut self) -> Result<(), Failure> {
        let Some(id) = self.conversation_id() else { return usage("Nothing to summarise yet.") };
        self.note("Summarising…");
        self.engine.compact(id).await?;
        self.note("Summarised.");
        Ok(())
    }

    /// What fills the context window: the total, a bar of its parts with
    /// the point where compaction starts, and the parts by name.
    fn context(&mut self) -> Result<(), Failure> {
        let Some(id) = self.conversation_id() else {
            self.note("Fills up as the conversation goes.");
            return Ok(());
        };
        let usage = self.engine.context_usage(id)?;
        let threshold = self.engine.config().compaction_threshold();
        let parts = [
            ("System", usage.system, Style::Grey),
            ("Memory", usage.memory, Style::Yellow),
            ("Messages", usage.messages, Style::AccentLight),
            ("Tool output", usage.tool_output, Style::Accent),
        ];
        let answer = self.answer;
        self.begin(Block::Activity, answer);
        match usage.window.filter(|window| *window > 0) {
            Some(window) => {
                let share = (usage.tokens as f64 / window as f64 * 100.0).round();
                answer.line(&format!(
                    "{}{}",
                    answer.style(&format!("{share}% used"), &[Style::Bold]),
                    answer.style(&format!(" · {} of {} tokens", tokens(usage.tokens), tokens(window as usize)), &[Style::Dim])
                ));
                answer.line(&self.context_bar(&parts.map(|(_, tokens, style)| (tokens, style)), window as usize, threshold));
            }
            None => answer.line(&format!(
                "{}{}",
                answer.style(&format!("≈ {}", tokens(usage.tokens)), &[Style::Bold]),
                answer.style(" tokens", &[Style::Dim])
            )),
        }
        let legend: Vec<String> = parts
            .iter()
            .map(|(name, count, style)| format!("{} {name} {}", answer.style("■", &[*style]), answer.style(&tokens(*count), &[Style::Dim])))
            .collect();
        answer.line(&legend.join("   "));
        answer.blank_line();
        answer.line(&answer.style(
            &if usage.window.is_none() {
                "Set contextWindow in config.json to compact automatically.".to_string()
            } else {
                format!("Compacts at {}% · /compact summarises now.", (threshold * 100.0).round())
            },
            &[Style::Dim],
        ));
        Ok(())
    }

    /// Each part as a run of its colour, in proportion to the window, then
    /// what's left, faint; a mark where compaction starts.
    fn context_bar(&self, parts: &[(usize, Style)], window: usize, threshold: f64) -> String {
        let answer = self.answer;
        let width = CONTEXT_BAR_WIDTH.min(answer.columns().saturating_sub(2)).max(1);
        let mut cells: Vec<Option<Style>> = Vec::new();
        for (count, style) in parts.iter().filter(|(count, _)| *count > 0) {
            let share = *count as f64 / window as f64 * width as f64;
            // A part too small to show still gets a cell.
            cells.extend(std::iter::repeat_n(Some(*style), (share.round() as usize).max(1)));
        }
        cells.truncate(width);
        cells.resize(width, None);
        let mark = (width - 1).min((width as f64 * threshold) as usize);
        cells
            .iter()
            .enumerate()
            .map(|(index, style)| match style {
                None if index == mark => answer.style("┃", &[Style::Dim]),
                None => answer.style(CONTEXT_BAR_CELL, &[Style::Dim, Style::Grey]),
                Some(style) => answer.style(CONTEXT_BAR_CELL, &[*style]),
            })
            .collect()
    }

    /// Runs `command` with your login shell's binary, in this folder, on the
    /// terminal itself: its output isn't captured and it can be interactive
    /// (an editor, a pager). Nothing of it goes into the conversation.
    /// Engine events wait meanwhile, so a running turn's output can't land
    /// in the middle of the command's.
    async fn run_shell(&mut self, command: &str) {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        self.answer.blank_line();
        if let Some(reader) = &self.reader {
            reader.switch_to(Mode::Paused, || {});
        }
        self.shell_running.store(true, Ordering::Relaxed);
        let ending = terminal::run_in_foreground(&shell, command, &commands::current()).await;
        self.shell_running.store(false, Ordering::Relaxed);
        if let Some(reader) = &self.reader {
            reader.switch_to(Mode::Lines, || {});
        }
        self.answer.others_wrote();
        match ending {
            None => self.failure(&format!("Couldn't start {shell}.")),
            Some(Ending::Signalled(libc::SIGINT)) => self.note("Interrupted."),
            Some(Ending::Signalled(signal)) => self.failure(&format!("Ended by signal {signal}.")),
            Some(Ending::Exited(status)) if status != 0 => self.failure(&format!("exit {status}")),
            Some(Ending::Exited(_)) => {}
        }
    }

    // Output

    /// A blank line between an answer and the activity around it.
    fn begin(&mut self, block: Block, stream: &Stream) {
        if self.last_block != Some(block) {
            stream.blank_line();
        }
        self.last_block = Some(block);
    }

    fn note(&mut self, text: &str) {
        let stream = self.activity.unwrap_or(terminal::err());
        if self.activity.is_none() && !self.one_turn {
            return;
        }
        self.begin(Block::Activity, stream);
        stream.line(&stream.style(text, &[Style::Dim]));
    }

    fn failure(&mut self, message: &str) {
        let stream = self.activity.unwrap_or(terminal::err());
        if !stream.is_terminal {
            // A log or a pipe reads it like any command's error.
            stream.line(&format!("kuri: {message}"));
            return;
        }
        self.begin(Block::Activity, stream);
        stream.line(&stream.style(&format!("✗ {message}"), &[Style::Red]));
    }

    fn show_prompt(&mut self) {
        // During a turn its end shows the prompt.
        if self.one_turn || !self.typing || self.done || self.running || self.deleting.is_some() {
            return;
        }
        self.answer.blank_line();
        self.last_block = None;
        let styled = format!("{} ", self.answer.style("›", &[Style::Bold]));
        self.listen(Prompt { text: "› ".into(), styled }, true);
    }

    /// Waits for a line after `prompt`: in the line editor, or, when it
    /// can't draw, with the terminal echoing as it does.
    fn listen(&mut self, prompt: Prompt, commands: bool) {
        let (Some(editor), Some(reader)) = (self.editor.as_mut(), self.reader.as_ref()) else {
            self.answer.write(&prompt.styled);
            return;
        };
        reader.switch_to(Mode::Keys, terminal::raw_keys);
        editor.begin(prompt, commands);
        if let Some(keys) = editor.take_typeahead() {
            let _ = self.feed.send(Input::Keys(keys));
        }
    }

    /// The terminal back to its own line editing, as kuri found it.
    fn stop_listening(&self) {
        if let Some(reader) = &self.reader {
            reader.switch_to(Mode::Lines, terminal::lines);
        }
    }

    fn farewell(&self) {
        let Some(id) = self.conversation_id().filter(|_| !self.one_turn && self.answer.is_terminal) else { return };
        self.answer.blank_line();
        self.answer.line(&self.answer.style(&format!("Resume with kuri -r {}", &id.to_string()[..8]), &[Style::Dim]));
    }
}

fn describe(approval: &ApprovalRequest, mode: ShellMode) -> String {
    if approval.tool == "shell"
        && let Some(command) = serde_json::from_str::<Value>(&approval.arguments).ok().and_then(|v| v["command"].as_str().map(String::from))
    {
        let place = if mode.is_host() { " on your computer" } else { "" };
        return format!("running `{command}`{place}");
    }
    let mut arguments = approval.arguments.clone();
    if arguments.chars().count() > ARGUMENTS_SHOWN {
        arguments = arguments.chars().take(ARGUMENTS_SHOWN).collect::<String>() + "…";
    }
    format!("{} {arguments}", approval.tool)
}

/// The response that turns a question down: no approval, or `answer` to
/// every question.
fn declined(kind: &InputKind, answer: &str) -> InputResponse {
    match kind {
        InputKind::Approval(_) => InputResponse::Approved(false),
        InputKind::Clarify(clarify) => {
            InputResponse::Answers(clarify.questions.iter().map(|question| (question.id.clone(), answer.to_string())).collect())
        }
    }
}

fn is_yes(text: &str) -> bool {
    matches!(text.to_lowercase().as_str(), "y" | "yes")
}

/// An option's number picks it; anything else is the answer as written.
fn choice(text: &str, options: &Option<Vec<String>>) -> String {
    let picked = text.parse::<usize>().ok().and_then(|number| number.checked_sub(1)).and_then(|index| options.as_ref()?.get(index));
    picked.cloned().unwrap_or_else(|| text.to_string())
}

/// Words into lines of at most `width` characters.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    lines.push(current);
    lines
}

/// As Kuri writes token counts: 840, 12.3k.
fn tokens(count: usize) -> String {
    if count < 1_000 { count.to_string() } else { format!("{:.1}k", count as f64 / 1_000.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_counts() {
        assert_eq!(wrap("show the attached folders", 10), ["show the", "attached", "folders"]);
        assert_eq!(tokens(840), "840");
        assert_eq!(tokens(12_345), "12.3k");
        let options = Some(vec!["tea".to_string(), "coffee".to_string()]);
        assert_eq!(choice("2", &options), "coffee");
        assert_eq!(choice("3", &options), "3");
        assert_eq!(choice("milk", &None), "milk");
    }
}
