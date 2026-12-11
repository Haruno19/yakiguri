//! `kuri models` and `kuri sandbox`, and finding the conversation and the
//! folders a session means.

use super::arguments::{Failure, Invocation, SandboxAction, usage};
use super::line_editor::{SUGGESTIONS_SHOWN, Suggester, Suggestion};
use super::terminal::{self, Style};
use kuri::Engine;
use kuri::config::{expand_tilde, home_directory};
use kuri::events::EngineEvent;
use kuri::sandbox::{SandboxStatus, ShellMode};
use kuri::store::{Conversation, ConversationFolder};
use std::cell::Cell;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Every model `-m` and `/model` accept: the declared ones and what
/// providers that discover theirs serve now.
pub async fn models(engine: &Engine) -> i32 {
    let out = terminal::out();
    let models = engine.models().await;
    if models.is_empty() {
        terminal::err().line("kuri: no models yet: add one to config.json, or start the provider that serves them");
        return 1;
    }
    let default = engine.config().default_model;
    for model in models {
        if Some(&model) == default.as_ref() {
            out.line(&format!("{model}  {}", out.style("default", &[Style::Dim])));
        } else {
            out.line(&model.to_string());
        }
    }
    0
}

pub async fn sandbox(action: SandboxAction, engine: &Engine) -> i32 {
    let out = terminal::out();
    let settings = engine.sandbox.settings();
    match action {
        SandboxAction::Status => match engine.sandbox_status() {
            SandboxStatus::Ready => {
                out.line("Ready");
                out.line(&out.style(
                    &format!(
                        "{} · {} CPUs · {} MiB · stops after {} idle minutes",
                        settings.image, settings.cpus, settings.memory_mib, settings.idle_minutes
                    ),
                    &[Style::Dim],
                ));
                0
            }
            SandboxStatus::NotInstalled => {
                out.line(&format!("Not set up: kuri sandbox setup pulls the image ({}) with Docker.", settings.image));
                0
            }
            SandboxStatus::Installing(step) => {
                out.line(&format!("Setting up: {step}"));
                0
            }
            SandboxStatus::Failed(message) => {
                out.line(&format!("Failed: {message}"));
                1
            }
        },
        SandboxAction::Setup => {
            if engine.sandbox_status() == SandboxStatus::Ready {
                out.line("The sandbox is already set up.");
                return 0;
            }
            let mut events = engine.events();
            let progress = tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    if let EngineEvent::SandboxChanged(SandboxStatus::Installing(step)) = event {
                        if out.is_terminal {
                            out.write(&format!("\r\x1b[K{step}"));
                        } else {
                            out.line(&step);
                        }
                    }
                }
            });
            let result = engine.set_up_sandbox().await;
            progress.abort();
            out.end_line();
            match result {
                Ok(()) => {
                    out.line("Ready");
                    0
                }
                Err(error) => {
                    terminal::err().line(&format!("kuri: {error}"));
                    1
                }
            }
        }
    }
}

// Suggestions

/// How often typing `/model` asks the providers again what they serve.
const MODELS_ASKED_EVERY: Duration = Duration::from_secs(10);

/// What the line could become, for the prompt: conversations after
/// `/chat open` and `/chat delete`, models after `/model`, the two modes
/// after `/mode`. Providers are
/// asked what they serve now and then, in the background: the
/// suggestions can't wait for them.
pub fn suggester(engine: Arc<Engine>) -> Suggester {
    let asked: Cell<Option<Instant>> = Cell::new(None);
    let ask = move |engine: &Arc<Engine>| {
        if asked.get().is_some_and(|at| at.elapsed() < MODELS_ASKED_EVERY) {
            return;
        }
        asked.set(Some(Instant::now()));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let engine = engine.clone();
            runtime.spawn(async move { engine.models().await });
        }
    };
    // Ready by the time `/model` is typed.
    ask(&engine);
    Box::new(move |line| {
        if line.starts_with("/model ") {
            ask(&engine);
            return model_suggestions(line, &engine);
        }
        if line.starts_with("/mode ") {
            return mode_suggestions(line);
        }
        chat_suggestions(line, &engine)
    })
}

/// What `/mode` and its suggestions say about each mode.
pub fn mode_summary(mode: ShellMode) -> &'static str {
    match mode {
        ShellMode::Sandbox => "a container with no network, seeing only the attached folders",
        ShellMode::Host => "your computer, as you, with network; each command asks first",
        ShellMode::HostAuto => "your computer, as you, with network; nothing asks first",
    }
}

/// While `/mode` is typed: the modes that start with what follows.
pub fn mode_suggestions(line: &str) -> Vec<Suggestion> {
    let Some(query) = line.strip_prefix("/mode ") else { return Vec::new() };
    let query = query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    ShellMode::ALL
        .into_iter()
        .filter(|mode| mode.name().starts_with(&query))
        .map(|mode| Suggestion {
            line: format!("/mode {}", mode.name()),
            title: mode.name().into(),
            detail: mode_summary(mode).into(),
        })
        .collect()
}

/// While `/model` is typed: the models whose name has every word that
/// follows, in the order `/model` lists them.
pub fn model_suggestions(line: &str, engine: &Engine) -> Vec<Suggestion> {
    let Some(query) = line.strip_prefix("/model ") else { return Vec::new() };
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let default = engine.config().default_model;
    engine
        .known_models()
        .into_iter()
        .filter(|model| {
            let name = model.to_string().to_lowercase();
            words.iter().all(|word| name.contains(word))
        })
        .take(SUGGESTIONS_SHOWN)
        .map(|model| Suggestion {
            line: format!("/model {model}"),
            title: model.to_string(),
            detail: if Some(&model) == default.as_ref() { "default".into() } else { String::new() },
        })
        .collect()
}

// Conversations

/// How many `-r` offers.
const RECENT: usize = 10;

/// Most recently active first, pinned or not.
pub fn recent(engine: &Engine) -> Result<Vec<Conversation>, Failure> {
    let mut all = engine.store.conversations(false)?;
    all.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    Ok(all)
}

pub fn latest(attached_to: &Path, engine: &Engine) -> Result<Option<Conversation>, Failure> {
    for conversation in recent(engine)? {
        if engine.folders(conversation.id)?.iter().any(|folder| same(Path::new(&folder.path), attached_to)) {
            return Ok(Some(conversation));
        }
    }
    Ok(None)
}

pub fn find(prefix: &str, engine: &Engine) -> Result<Conversation, Failure> {
    let mut matches: Vec<Conversation> =
        engine.store.conversations(true)?.into_iter().filter(|c| c.id.to_string().starts_with(prefix)).collect();
    match matches.len() {
        0 => usage(format!("no conversation's id starts with {prefix}")),
        1 => Ok(matches.remove(0)),
        count => usage(format!("{count} conversations' ids start with {prefix}: give more of it")),
    }
}

/// Lists the recent conversations and reads a number; `None` if none is chosen.
pub fn pick(engine: &Engine) -> Result<Option<Conversation>, Failure> {
    let out = terminal::out();
    let mut shown = recent(engine)?;
    if shown.is_empty() {
        return usage("there are no conversations yet");
    }
    shown.truncate(RECENT);
    for (index, conversation) in shown.iter().enumerate() {
        let mut details = vec![ago(conversation.updated_at)];
        details.extend(engine.folders(conversation.id)?.iter().map(|folder| display(&folder.path)));
        out.line(&format!(
            "{}  {}{}",
            out.style(&format!("{:2}", index + 1), &[Style::Dim]),
            title(conversation),
            out.style(&format!("  {}", details.join(" · ")), &[Style::Dim])
        ));
    }
    out.write(&format!("Which one? {} ", out.style("(number, or Return to cancel)", &[Style::Dim])));
    let chosen = terminal::read_line().and_then(|line| line.trim().parse::<usize>().ok());
    out.input_ended();
    Ok(chosen.and_then(|number| number.checked_sub(1)).and_then(|index| shown.get(index).cloned()))
}

/// While `/chat open` or `/chat delete` is typed: the conversations whose
/// id starts with what follows, or whose title has all its words, most
/// recent first. Each completes to the command with the id's first eight
/// characters, which `find` takes.
pub fn chat_suggestions(line: &str, engine: &Engine) -> Vec<Suggestion> {
    let Some((action, query)) = line.strip_prefix("/chat ").and_then(|rest| rest.split_once(' ')) else { return Vec::new() };
    if !matches!(action, "open" | "delete") {
        return Vec::new();
    }
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    recent(engine)
        .unwrap_or_default()
        .into_iter()
        .filter(|conversation| {
            let title = conversation.title.to_lowercase();
            conversation.id.to_string().starts_with(&query) || words.iter().all(|word| title.contains(word))
        })
        .take(SUGGESTIONS_SHOWN)
        .map(|conversation| {
            let id = &conversation.id.to_string()[..8];
            Suggestion {
                line: format!("/chat {action} {id}"),
                title: title(&conversation).into(),
                detail: format!("{id} · {}", ago(conversation.updated_at)),
            }
        })
        .collect()
}

pub fn title(conversation: &Conversation) -> &str {
    if conversation.title.is_empty() { "Untitled" } else { &conversation.title }
}

/// How long ago, as people say it: "5 minutes ago", "yesterday".
pub fn ago(seconds: f64) -> String {
    let elapsed = (kuri::core::now() - seconds).max(0.0) as u64;
    let plural = |count: u64, unit: &str| format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" });
    match elapsed {
        0..60 => "just now".into(),
        60..3_600 => plural(elapsed / 60, "minute"),
        3_600..86_400 => plural(elapsed / 3_600, "hour"),
        86_400..172_800 => "yesterday".into(),
        172_800..2_592_000 => plural(elapsed / 86_400, "day"),
        _ => kuri::core::format_date(seconds, "%b %-d, %Y"),
    }
}

// Folders

pub fn current() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

/// The current folder unless `--no-folder`, then `--add`'s. Not a whole
/// home folder or disk on its own, though: that's more than a session
/// opened by habit should get, and `--add` says it on purpose.
pub fn for_new_conversation(invocation: &Invocation) -> Result<(Vec<ConversationFolder>, Option<String>), Failure> {
    let mut folders: Vec<ConversationFolder> = Vec::new();
    let mut note = None;
    if invocation.attach_current_folder {
        let current = current();
        let root = same(&current, Path::new("/"));
        if root || same(&current, &home_directory()) {
            let whole = if root { "disk" } else { "home folder" };
            note = Some(format!(
                "{} isn't attached: it's your whole {whole}. --add attaches it anyway.",
                display(&current.to_string_lossy())
            ));
        } else {
            folders.push(ConversationFolder { path: current.to_string_lossy().into(), read_only: invocation.read_only });
        }
    }
    for path in &invocation.extra_folders {
        let resolved = resolve(path)?;
        if !folders.iter().any(|folder| same(Path::new(&folder.path), Path::new(&resolved))) {
            folders.push(ConversationFolder { path: resolved, read_only: invocation.read_only });
        }
    }
    Ok((folders, note))
}

/// An absolute path to an existing folder, from what was typed. `..` and
/// `.` are resolved by name; symbolic links are kept as written.
pub fn resolve(path: &str) -> Result<String, Failure> {
    let mut resolved = PathBuf::new();
    for component in current().join(expand_tilde(path)).components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    if !resolved.is_dir() {
        return usage(format!("no folder at {path}"));
    }
    Ok(resolved.to_string_lossy().into())
}

pub fn same(a: &Path, b: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(a) == canonical(b)
}

/// A path with the home folder as `~`.
pub fn display(path: &str) -> String {
    let home = home_directory();
    match Path::new(path).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.to_string_lossy()),
        Err(_) => path.into(),
    }
}

pub fn describe(folder: &ConversationFolder) -> String {
    display(&folder.path) + if folder.read_only { " (read-only)" } else { "" }
}
