//! What `kuri` was asked to do.

use kuri::core::ModelRef;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Invocation {
    pub command: Command,
    /// The words after the options, joined: the first message.
    pub prompt: Option<String>,
    pub print: bool,
    pub resume: Option<Resume>,
    pub model: Option<ModelRef>,
    pub attach_current_folder: bool,
    pub read_only: bool,
    pub extra_folders: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Command {
    /// Interactive, or one turn with `-p`.
    #[default]
    Session,
    Models,
    Sandbox(SandboxAction),
    Help,
    Version,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SandboxAction {
    Status,
    Setup,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resume {
    /// `-c`: the latest conversation attached to this folder.
    LatestHere,
    /// `-r` alone: choose from the recent ones.
    Pick,
    /// `-r <id>`: by id prefix.
    Id(String),
}

/// Why the client stopped short: a usage mistake (exit 2), the user backing
/// out of a choice (not an error), or the engine's error.
#[derive(Debug)]
pub enum Failure {
    Usage(String),
    Cancelled,
    Engine(kuri::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Usage(message) => f.write_str(message),
            Failure::Cancelled => f.write_str("cancelled"),
            Failure::Engine(error) => write!(f, "{error}"),
        }
    }
}

impl From<kuri::Error> for Failure {
    fn from(error: kuri::Error) -> Failure {
        Failure::Engine(error)
    }
}

pub fn usage<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure::Usage(message.into()))
}

impl Invocation {
    pub fn parse(arguments: &[String]) -> Result<Invocation, Failure> {
        let mut invocation = Invocation { attach_current_folder: true, ..Invocation::default() };
        let mut args = arguments.iter().cloned().peekable();

        // Subcommands only as the first word, so `kuri explain models` is a prompt.
        match args.peek().map(String::as_str) {
            Some("models") => {
                if arguments.len() > 1 {
                    return usage("`kuri models` takes no arguments");
                }
                invocation.command = Command::Models;
                return Ok(invocation);
            }
            Some("sandbox") => {
                let action = match arguments[1..].iter().map(String::as_str).collect::<Vec<_>>()[..] {
                    [] | ["status"] => SandboxAction::Status,
                    ["setup"] => SandboxAction::Setup,
                    _ => return usage("use `kuri sandbox status` or `kuri sandbox setup`"),
                };
                invocation.command = Command::Sandbox(action);
                return Ok(invocation);
            }
            _ => {}
        }

        let mut words: Vec<String> = Vec::new();
        let mut only_words = false;
        while let Some(arg) = args.next() {
            if only_words || !arg.starts_with('-') || arg == "-" {
                words.push(arg);
                continue;
            }
            match arg.as_str() {
                "--" => only_words = true,
                "-p" | "--print" => invocation.print = true,
                "-c" | "--continue" => set_resume(&mut invocation, Resume::LatestHere)?,
                "-r" | "--resume" => {
                    // An id prefix is hex (and dashes); anything else is the prompt.
                    match args.next_if(|next| is_id_prefix(next)) {
                        Some(prefix) => set_resume(&mut invocation, Resume::Id(prefix.to_lowercase()))?,
                        None => set_resume(&mut invocation, Resume::Pick)?,
                    }
                }
                "-m" | "--model" => {
                    let Some(text) = args.next() else { return usage(format!("{arg} needs a value")) };
                    let Some(model) = ModelRef::parse(&text) else {
                        return usage(format!("a model is provider/model, as in config.json (got “{text}”)"));
                    };
                    invocation.model = Some(model);
                }
                "--no-folder" => invocation.attach_current_folder = false,
                "--read-only" => invocation.read_only = true,
                "--add" => {
                    let Some(path) = args.next() else { return usage(format!("{arg} needs a value")) };
                    invocation.extra_folders.push(path);
                }
                "-h" | "--help" => return Ok(Invocation { command: Command::Help, ..Invocation::default() }),
                "--version" => return Ok(Invocation { command: Command::Version, ..Invocation::default() }),
                _ => return usage(format!("unknown option {arg}")),
            }
        }

        invocation.prompt = (!words.is_empty()).then(|| words.join(" "));
        let folders_chosen = !invocation.attach_current_folder || invocation.read_only || !invocation.extra_folders.is_empty();
        if invocation.resume.is_some() && folders_chosen {
            return usage("--no-folder, --read-only and --add only apply to a new conversation");
        }
        if invocation.read_only && !invocation.attach_current_folder && invocation.extra_folders.is_empty() {
            return usage("--read-only with --no-folder leaves nothing to attach");
        }
        if invocation.print && invocation.resume == Some(Resume::Pick) {
            return usage("-p can't ask which conversation: give -r an id");
        }
        Ok(invocation)
    }
}

fn set_resume(invocation: &mut Invocation, resume: Resume) -> Result<(), Failure> {
    if invocation.resume.is_some() {
        return usage("-c and -r can't be used together");
    }
    invocation.resume = Some(resume);
    Ok(())
}

fn is_id_prefix(text: &str) -> bool {
    (4..=36).contains(&text.len()) && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

pub const HELP: &str = "\
Yakiguri: a Kuri-flavoured harness for language models, in the terminal.

Usage:
  kuri [options] [prompt]       a session in this folder; the prompt is its first message
  kuri -p [options] <prompt>    one turn: print the answer and exit
  kuri models                   list the models you can use
  kuri sandbox [status|setup]   show or set up the sandbox

Options:
  -p, --print            one turn, the answer on stdout; piped stdin is added to the prompt
  -c, --continue         continue the latest conversation attached to this folder
  -r, --resume [id]      choose a recent conversation, or open one by id prefix
  -m, --model <ref>      provider/model, as in config.json
      --no-folder        don't attach this folder
      --read-only        attach folders read-only
      --add <path>       attach another folder (repeatable)
  -h, --help             show this help
      --version          show the version

In a session, /help lists its commands. Ctrl-C stops a turn, Ctrl-D quits.
Models and the sandbox are set in ~/.config/kuri/config.json.";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Invocation, Failure> {
        Invocation::parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn words_are_the_prompt_and_subcommands_only_lead() {
        let invocation = parse("explain models please").unwrap();
        assert_eq!(invocation.command, Command::Session);
        assert_eq!(invocation.prompt.as_deref(), Some("explain models please"));
        assert_eq!(parse("models").unwrap().command, Command::Models);
        assert_eq!(parse("sandbox").unwrap().command, Command::Sandbox(SandboxAction::Status));
        assert_eq!(parse("sandbox setup").unwrap().command, Command::Sandbox(SandboxAction::Setup));
        assert!(parse("sandbox wipe").is_err());
    }

    #[test]
    fn resume_takes_an_id_prefix_or_asks() {
        assert_eq!(parse("-r 1A2b3c").unwrap().resume, Some(Resume::Id("1a2b3c".into())));
        let pick = parse("-r what now").unwrap();
        assert_eq!(pick.resume, Some(Resume::Pick));
        assert_eq!(pick.prompt.as_deref(), Some("what now"));
        assert!(parse("-c -r").is_err());
        assert!(parse("-p -r hello").is_err());
    }

    #[test]
    fn folders_only_for_a_new_conversation() {
        assert!(parse("-c --no-folder").is_err());
        assert!(parse("--no-folder --read-only").is_err());
        let invocation = parse("--add ../x --read-only -m local/qwen -- -not-an-option").unwrap();
        assert_eq!(invocation.extra_folders, ["../x"]);
        assert!(invocation.read_only);
        assert_eq!(invocation.model, ModelRef::parse("local/qwen"));
        assert_eq!(invocation.prompt.as_deref(), Some("-not-an-option"));
        assert!(parse("-m nonsense").is_err());
    }
}
