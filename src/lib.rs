//! The engine: configuration, storage, providers, tools, the sandbox and
//! running turns, behind `Engine`. The client calls its methods and follows
//! its events; nothing here knows about the terminal.

pub mod config;
pub mod core;
pub mod engine;
pub mod events;
pub mod inference;
pub mod interaction;
mod json5;
pub mod sandbox;
pub mod store;
pub mod tools;

pub use engine::Engine;
pub use events::EngineEvent;

use std::fmt;

/// Errors meant for people, worded as Kuri's `KuriError`.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    UnknownItemKind(String),
    UnknownProvider(String),
    UnsupportedWireFormat(String),
    MissingSecret(String),
    InvalidConfig { file: String, reason: String },
    Http { status: u16, body: String },
    /// The provider's server couldn't be reached, or went away mid-reply
    /// (`midway`): usually a local server that isn't running or was stopped.
    ProviderUnreachable { endpoint: String, midway: bool },
    /// The provider stayed silent for longer than a request may wait.
    ProviderTimedOut { endpoint: String },
    Provider(String),
    Database(String),
    ToolNotFound(String),
    InvalidToolArguments { tool: String, reason: String },
    MemoryNotFound(i64),
    MemoryFull { total: usize, limit: usize },
    Sandbox(String),
    Io(String),
    /// A wait ended because the turn was stopped.
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownItemKind(kind) => write!(f, "Unknown item kind “{kind}”."),
            Error::UnknownProvider(name) => write!(f, "No provider named “{name}” in config.json."),
            Error::UnsupportedWireFormat(feature) => write!(f, "“{feature}” isn't implemented yet."),
            Error::MissingSecret(reference) => write!(f, "Secret “{reference}” not found."),
            Error::InvalidConfig { file, reason } => write!(f, "{file}: {reason}"),
            Error::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            Error::ProviderUnreachable { endpoint, midway: false } => {
                write!(f, "Couldn't reach the provider at {endpoint}. Make sure it's running.")
            }
            Error::ProviderUnreachable { endpoint, midway: true } => write!(
                f,
                "The provider at {endpoint} stopped partway through the reply. Make sure it's still running, then continue."
            ),
            Error::ProviderTimedOut { endpoint } => write!(f, "The provider at {endpoint} stopped answering."),
            Error::Provider(message) => write!(f, "{message}"),
            Error::Database(message) => write!(f, "Database error: {message}"),
            Error::ToolNotFound(name) => write!(f, "No tool named “{name}”."),
            Error::InvalidToolArguments { tool, reason } => write!(f, "Invalid arguments for {tool}: {reason}"),
            Error::MemoryNotFound(number) => write!(f, "There is no active memory m{number}."),
            Error::MemoryFull { total, limit } => write!(
                f,
                "Memory would hold {total} characters, over the {limit} limit. Remove or shorten entries in the same call."
            ),
            Error::Sandbox(message) => write!(f, "{message}"),
            Error::Io(message) => write!(f, "{message}"),
            Error::Cancelled => write!(f, "Cancelled."),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Database(error.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error.to_string())
    }
}
