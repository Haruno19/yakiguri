//! The tools the model can call, and the policies that gate them.

mod clarify;
mod memory;
mod search;
pub mod tasklist;

use crate::core::{ToolPolicy, ToolSpec};
use crate::interaction::Interaction;
use crate::sandbox::{self, Sandbox, ShellMode};
use crate::store::{ConversationFolder, Store};
use crate::{Error, Result};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

pub use memory::{MAX_ENTRY_CHARACTERS, MAX_TOTAL_CHARACTERS};

/// Every tool there is. The set is closed while there's no MCP: a variant
/// per tool keeps dispatch plain.
#[derive(Clone)]
pub enum Tool {
    Clarify,
    TaskList,
    Memory,
    ConversationSearch,
    /// In the sandbox while it's ready, or on the host when the user
    /// switched the conversation there.
    Shell(Arc<Sandbox>, ShellMode),
}

impl Tool {
    pub fn built_ins() -> Vec<Tool> {
        vec![Tool::Clarify, Tool::TaskList, Tool::Memory, Tool::ConversationSearch]
    }

    pub fn name(&self) -> &'static str {
        match self {
            Tool::Clarify => "clarify",
            Tool::TaskList => "tasklist",
            Tool::Memory => "memory",
            Tool::ConversationSearch => "conversation_search",
            Tool::Shell(..) => sandbox::SHELL,
        }
    }

    pub fn spec(&self) -> ToolSpec {
        let (description, parameters) = match self {
            Tool::Clarify => clarify::spec(),
            Tool::TaskList => tasklist::spec(),
            Tool::Memory => memory::spec(),
            Tool::ConversationSearch => search::spec(),
            Tool::Shell(_, mode) => sandbox::shell_spec(*mode),
        };
        ToolSpec { name: self.name().into(), description: description.into(), parameters }
    }

    /// The policy when `config.json` doesn't say. Every built-in tool
    /// runs without asking while the shell is sandboxed; on the host, it
    /// asks unless the user switched to `host auto`.
    pub fn default_policy(&self) -> ToolPolicy {
        match self {
            Tool::Shell(_, ShellMode::Host) => ToolPolicy::Ask,
            _ => ToolPolicy::Allow,
        }
    }

    /// Whether running it can't change anything.
    pub fn is_read_only(&self) -> bool {
        matches!(self, Tool::TaskList | Tool::ConversationSearch)
    }

    pub async fn run(&self, arguments: &str, context: &ToolContext<'_>) -> Result<ToolOutput> {
        match self {
            Tool::Clarify => clarify::run(arguments, context).await,
            Tool::TaskList => tasklist::run(arguments),
            Tool::Memory => memory::run(arguments, context),
            Tool::ConversationSearch => search::run(arguments, context),
            Tool::Shell(sandbox, mode) => sandbox::run_shell(sandbox, *mode, arguments, context).await,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn new(text: impl Into<String>) -> ToolOutput {
        ToolOutput { text: text.into(), is_error: false }
    }

    pub fn error(text: impl Into<String>) -> ToolOutput {
        ToolOutput { text: text.into(), is_error: true }
    }
}

/// What a tool knows about the call it's serving.
pub struct ToolContext<'a> {
    pub conversation_id: Uuid,
    pub turn_id: Uuid,
    pub call_id: &'a str,
    pub folders: &'a [ConversationFolder],
    /// The conversation's scratch folder, mounted when no folder is attached.
    pub scratch: PathBuf,
    pub store: &'a Store,
    pub interaction: &'a Interaction,
    /// Output as it comes, for tools that print over time (the shell).
    pub progress: &'a (dyn Fn(&str) + Send + Sync),
}

/// Decodes the model's JSON arguments, turning failures into an error the
/// model can act on.
pub fn decode<T: DeserializeOwned>(tool: &str, arguments: &str) -> Result<T> {
    let arguments = if arguments.trim().is_empty() { "{}" } else { arguments };
    serde_json::from_str(arguments)
        .map_err(|error| Error::InvalidToolArguments { tool: tool.into(), reason: error.to_string() })
}

/// The tools a turn may use and their policies, as they were when it started.
pub struct Registry {
    tools: Vec<Tool>,
    policies: BTreeMap<String, ToolPolicy>,
}

impl Registry {
    pub fn new(tools: Vec<Tool>, policies: BTreeMap<String, ToolPolicy>) -> Registry {
        Registry { tools, policies }
    }

    pub fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|tool| tool.name() == name)
    }

    /// On the host, the mode the user picked in the session decides, not
    /// `config.json`, whose `shell: "allow"` or `"ask"` was written for the
    /// sandbox; only `deny` holds everywhere.
    pub fn policy(&self, tool: &Tool) -> ToolPolicy {
        let policy = resolve(tool.name(), &self.policies).unwrap_or_else(|| tool.default_policy());
        match tool {
            _ if policy == ToolPolicy::Deny => policy,
            Tool::Shell(_, ShellMode::Host) => ToolPolicy::Ask,
            Tool::Shell(_, ShellMode::HostAuto) => ToolPolicy::Allow,
            _ => policy,
        }
    }

    /// Specs for every tool the model may see, by name. Denied tools are
    /// left out entirely.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> =
            self.tools.iter().filter(|tool| self.policy(tool) != ToolPolicy::Deny).map(Tool::spec).collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }
}

/// An exact name wins over globs; among globs, the longest pattern wins.
fn resolve(name: &str, policies: &BTreeMap<String, ToolPolicy>) -> Option<ToolPolicy> {
    if let Some(policy) = policies.get(name) {
        return Some(*policy);
    }
    policies
        .iter()
        .filter(|(pattern, _)| pattern.contains('*') && matches(pattern, name))
        .max_by_key(|(pattern, _)| pattern.chars().count())
        .map(|(_, policy)| *policy)
}

fn matches(pattern: &str, name: &str) -> bool {
    let (Ok(pattern), Ok(name)) = (CString::new(pattern), CString::new(name)) else { return false };
    // SAFETY: both are valid NUL-terminated strings for the call's duration.
    unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), 0) == 0 }
}

/// At most `limit` characters of `text`, cut at a character boundary.
pub fn prefix(text: &str, limit: usize) -> &str {
    text.char_indices().nth(limit).map_or(text, |(index, _)| &text[..index])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies() {
        let policies: BTreeMap<String, ToolPolicy> = [
            ("memory".to_string(), ToolPolicy::Deny),
            ("*".to_string(), ToolPolicy::Ask),
            ("conversation_*".to_string(), ToolPolicy::Allow),
        ]
        .into();
        assert_eq!(resolve("memory", &policies), Some(ToolPolicy::Deny));
        assert_eq!(resolve("conversation_search", &policies), Some(ToolPolicy::Allow));
        assert_eq!(resolve("clarify", &policies), Some(ToolPolicy::Ask));
        assert_eq!(resolve("clarify", &BTreeMap::new()), None);

        let registry = Registry::new(Tool::built_ins(), policies);
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(names, vec!["clarify", "conversation_search", "tasklist"]);
    }

    #[test]
    fn host_commands_ask() {
        let sandbox = Arc::new(Sandbox::new(
            sandbox::Settings::new(&Default::default()),
            crate::events::Emitter::default(),
        ));
        let shells = ShellMode::ALL.map(|mode| Tool::Shell(sandbox.clone(), mode));
        let policies = |policy| BTreeMap::from([("shell".to_string(), policy)]);
        use ToolPolicy::{Allow, Ask, Deny};
        // In the sandbox, on the host, on the host with auto.
        for (configured, expected) in [
            (None, [Allow, Ask, Allow]),
            (Some(Allow), [Allow, Ask, Allow]),
            (Some(Ask), [Ask, Ask, Allow]),
            (Some(Deny), [Deny, Deny, Deny]),
        ] {
            let registry = Registry::new(vec![], configured.map(policies).unwrap_or_default());
            assert_eq!(shells.each_ref().map(|shell| registry.policy(shell)), expected, "{configured:?}");
        }
    }

    #[test]
    fn arguments() {
        #[derive(serde::Deserialize, Debug)]
        struct Arguments {
            #[allow(dead_code)]
            query: String,
        }
        assert!(decode::<Arguments>("t", r#"{"query": "x"}"#).is_ok());
        let error = decode::<Arguments>("t", "").unwrap_err();
        assert!(error.to_string().starts_with("Invalid arguments for t: missing field `query`"), "{error}");
    }

    #[test]
    fn prefixes() {
        assert_eq!(prefix("héllo", 2), "hé");
        assert_eq!(prefix("hi", 5), "hi");
    }
}
