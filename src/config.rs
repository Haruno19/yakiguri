//! `~/.config/kuri`: where it is, and `config.json`, the only configuration.

use crate::core::{ModelRef, ToolPolicy};
use crate::{Error, Result, json5};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use uuid::Uuid;

/// The folder holding the configuration and data, `~/.config/kuri` by default.
#[derive(Debug, Clone)]
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Home {
        Home { root: root.into() }
    }

    /// `KURI_HOME`, then `$XDG_CONFIG_HOME/kuri`, then `~/.config/kuri`.
    pub fn resolve() -> Home {
        let variable = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        if let Some(custom) = variable("KURI_HOME") {
            return Home::new(expand_tilde(&custom));
        }
        let config = match variable("XDG_CONFIG_HOME") {
            Some(xdg) => expand_tilde(&xdg),
            None => home_directory().join(".config"),
        };
        Home::new(config.join("kuri"))
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    pub fn database(&self) -> PathBuf {
        self.root.join("kuri.sqlite")
    }

    pub fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }

    pub fn scratch_folder(&self, conversation_id: Uuid) -> PathBuf {
        self.scratch().join(conversation_id.to_string())
    }

    /// Creates the folder structure if it doesn't exist yet.
    pub fn prepare(&self) -> Result<()> {
        std::fs::create_dir_all(self.scratch())?;
        Ok(())
    }
}

pub fn home_directory() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => home_directory().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

/// The contents of `config.json`. Keys it doesn't know (Kuri's app
/// settings, say) are ignored.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// The model new conversations start with.
    pub default_model: Option<ModelRef>,
    /// A small, fast model for compaction summaries.
    pub utility_model: Option<ModelRef>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Tool name or `*` glob → policy, by the name the model sees.
    #[serde(default)]
    pub tools: BTreeMap<String, ToolPolicy>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// Summarize earlier messages when a request would fill this share of
    /// the model's context window, in percent. Default 75.
    pub compact_at: Option<i64>,
}

impl Config {
    pub const DEFAULT_COMPACT_AT: i64 = 75;

    /// `compact_at` as a share of the window. It can't go below half the
    /// window (the summary and what's kept verbatim need room) or above 95%
    /// (the answer needs room too).
    pub fn compaction_threshold(&self) -> f64 {
        self.compact_at.unwrap_or(Self::DEFAULT_COMPACT_AT).clamp(50, 95) as f64 / 100.0
    }

    /// Every model declared in the file, in a stable order.
    pub fn declared_models(&self) -> Vec<ModelRef> {
        self.providers
            .iter()
            .flat_map(|(name, provider)| provider.models.iter().map(move |model| ModelRef::new(name, &model.id)))
            .collect()
    }

    pub fn model_config(&self, reference: &ModelRef) -> Option<&ModelConfig> {
        self.providers.get(&reference.provider)?.models.iter().find(|model| model.id == reference.model)
    }

    pub fn context_window(&self, reference: &ModelRef) -> Option<u64> {
        self.model_config(reference)?.context_window
    }

    /// Reads `config.json`, writing the commented template first if there
    /// isn't one.
    pub fn load(home: &Home) -> Result<Config> {
        let path = home.config_file();
        if !path.exists() {
            home.prepare()?;
            std::fs::write(&path, TEMPLATE)?;
        }
        Config::parse(&std::fs::read_to_string(&path)?)
    }

    pub fn parse(source: &str) -> Result<Config> {
        serde_json::from_str(&json5::to_json(source))
            .map_err(|error| Error::InvalidConfig { file: "config.json".into(), reason: error.to_string() })
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    /// The wire format, which picks the adapter: only `open-responses` for now.
    pub format: String,
    #[serde(rename = "baseURL")]
    pub base_url: Option<String>,
    pub api_key: Option<Secret>,
    /// Extra HTTP headers on every request.
    #[serde(default)]
    pub headers: BTreeMap<String, Secret>,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// Also offer every model the provider lists at `<baseURL>/models`.
    #[serde(default)]
    pub discover_models: bool,
}

/// A secret as written in the file: `env:<VAR>` reads an environment
/// variable, anything else is the value itself.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl Secret {
    pub fn resolve(&self) -> Result<String> {
        match self.0.strip_prefix("env:") {
            Some(name) => std::env::var(name).map_err(|_| Error::MissingSecret(self.0.clone())),
            None => Ok(self.0.clone()),
        }
    }
}

/// A model entry: in the file, either a bare id or an object.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelConfig {
    pub id: String,
    pub name: Option<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    /// Models to try, in order, when a request to this one fails before
    /// producing anything.
    pub fallbacks: Vec<ModelRef>,
}

impl<'de> Deserialize<'de> for ModelConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Object {
            id: String,
            name: Option<String>,
            context_window: Option<u64>,
            max_output_tokens: Option<u64>,
            reasoning_effort: Option<String>,
            #[serde(default)]
            fallbacks: Vec<ModelRef>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Entry {
            Id(String),
            Object(Object),
        }
        Ok(match Entry::deserialize(deserializer)? {
            Entry::Id(id) => ModelConfig { id, ..ModelConfig::default() },
            Entry::Object(o) => ModelConfig {
                id: o.id,
                name: o.name,
                context_window: o.context_window,
                max_output_tokens: o.max_output_tokens,
                reasoning_effort: o.reasoning_effort,
                fallbacks: o.fallbacks,
            },
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxConfig {
    /// The image conversation containers start from.
    pub image: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    /// Minutes without a command before a conversation's container stops.
    pub idle_minutes: Option<u64>,
}

/// Written on first launch.
pub const TEMPLATE: &str = r#"// Yakiguri's configuration. JSON5: comments, unquoted keys and trailing commas are fine.
// It's read when kuri starts and before each turn.
{
  // "<provider>/<model>". Everything after the first slash is the model id.
  // llama.cpp's llama-server answers with the model it loaded, whatever the id.
  defaultModel: "local/default",

  // A small, fast model for compaction summaries. Without it, the conversation's own model writes them.
  // utilityModel: "local/default",

  // Summarize earlier messages when a request would fill this much of the
  // model's context window, in percent (50 to 95). Needs the model's contextWindow.
  compactAt: 75,

  providers: {
    // Anything that speaks Open Responses: llama.cpp's llama-server, Ollama, LM Studio, vLLM, OpenAI…
    local: {
      format: "open-responses",
      baseURL: "http://localhost:8080/v1",
      discoverModels: true,
      // models: [{ id: "default", contextWindow: 32768 }],
    },

    // ollama: {
    //   format: "open-responses",
    //   baseURL: "http://localhost:11434/v1",
    //   discoverModels: true,
    // },

    // API keys are written here, or read from the environment with "env:<VAR>".
    // openai: {
    //   format: "open-responses",
    //   baseURL: "https://api.openai.com/v1",
    //   apiKey: "env:OPENAI_API_KEY",
    //   models: [{ id: "gpt-5", reasoningEffort: "medium", contextWindow: 400000 }],
    // },
  },

  // Tool policies: "allow", "ask" or "deny", by the name the model sees. "*" globs work.
  // tools: { memory: "deny", shell: "ask" },

  // The Docker sandbox behind the shell tool (set it up with `kuri sandbox setup`).
  // sandbox: { image: "ghcr.io/haruno19/yakiguri-sandbox:1", cpus: 4, memoryMiB: 2048, idleMinutes: 10 },
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_loads() {
        let config = Config::parse(TEMPLATE).unwrap();
        assert_eq!(config.default_model, ModelRef::parse("local/default"));
        assert_eq!(config.providers["local"].base_url.as_deref(), Some("http://localhost:8080/v1"));
        assert!(config.providers["local"].discover_models);
        assert_eq!(config.compaction_threshold(), 0.75);
    }

    #[test]
    fn models_are_ids_or_objects() {
        let config = Config::parse(
            r#"{ providers: { p: { format: "open-responses", baseURL: "http://x/v1",
                models: ["a", { id: "b", contextWindow: 1000, fallbacks: ["p/a"] }] } },
                compactAt: 120, meadow: true }"#,
        )
        .unwrap();
        assert_eq!(config.declared_models(), vec![ModelRef::new("p", "a"), ModelRef::new("p", "b")]);
        assert_eq!(config.context_window(&ModelRef::new("p", "b")), Some(1000));
        assert_eq!(config.model_config(&ModelRef::new("p", "b")).unwrap().fallbacks, vec![ModelRef::new("p", "a")]);
        assert_eq!(config.compaction_threshold(), 0.95);
    }

    #[test]
    fn errors_name_the_file() {
        let error = Config::parse("{ defaultModel: \"nope\" }").unwrap_err();
        assert!(error.to_string().starts_with("config.json: expected \"<provider>/<model>\""), "{error}");
    }

    #[test]
    fn secrets_read_the_environment() {
        assert_eq!(Secret("literal".into()).resolve().unwrap(), "literal");
        assert_eq!(Secret("env:HOME".into()).resolve().unwrap(), std::env::var("HOME").unwrap());
        assert!(Secret("env:KURI_SURELY_UNSET_VARIABLE".into()).resolve().is_err());
    }
}
