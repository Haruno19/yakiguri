//! `kuri`, the command-line client: a session in the terminal, one turn
//! with `-p`, or one of the commands. It runs its own engine, on the same
//! home folder as any other.

mod cli {
    pub mod arguments;
    pub mod commands;
    pub mod line_editor;
    pub mod session;
    pub mod terminal;
}

use cli::arguments::{Command, HELP, Invocation};
use cli::session::Session;
use cli::{commands, terminal};
use std::io::Read;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() {
    let code = run(std::env::args().skip(1).collect()).await;
    // Exits without waiting for the input thread, or a question still
    // waiting on the terminal.
    std::process::exit(code);
}

async fn run(arguments: Vec<String>) -> i32 {
    let invocation = match Invocation::parse(&arguments) {
        Ok(invocation) => invocation,
        Err(failure) => {
            terminal::err().line(&format!("kuri: {failure}"));
            terminal::err().line("Run kuri --help for usage.");
            return 2;
        }
    };
    match invocation.command {
        Command::Help => {
            terminal::out().line(HELP);
            return 0;
        }
        Command::Version => {
            terminal::out().line(&format!("kuri {VERSION}"));
            return 0;
        }
        _ => {}
    }

    let mut prompt = invocation.prompt.clone();
    if invocation.print {
        // Piped stdin joins the prompt: `git diff | kuri -p "review this"`.
        let mut piped = String::new();
        if !terminal::stdin_is_terminal() && std::io::stdin().read_to_string(&mut piped).is_ok() && !piped.trim().is_empty() {
            let piped = piped.trim();
            prompt = Some(match prompt {
                Some(prompt) => format!("{prompt}\n\n{piped}"),
                None => piped.into(),
            });
        }
        if prompt.as_deref().is_none_or(str::is_empty) {
            terminal::err().line("kuri: -p needs a prompt, as words or on stdin");
            return 2;
        }
    }

    let engine = match kuri::Engine::open(kuri::config::Home::resolve()).await {
        Ok(engine) => engine,
        Err(error) => {
            terminal::err().line(&format!("kuri: {error}"));
            return 1;
        }
    };
    let code = match invocation.command {
        Command::Models => commands::models(&engine).await,
        Command::Sandbox(action) => commands::sandbox(action, &engine).await,
        _ => Session::new(engine.clone(), invocation, prompt).run().await,
    };
    engine.shutdown().await;
    code
}
