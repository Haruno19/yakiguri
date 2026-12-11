<p align="center">
  <img src="docs/images/logo.png" width="128" alt="Yakiguri's hero: a roasted chestnut burr, split open">
</p>

<h1 align="center">Yakiguri</h1>

Yakiguri is a **[Kuri](https://github.com/Haruno19/kuri)-flavored** LLM harness, written in Rust, designed for compatibility.  
   
Built around the same essential design principles, Yakiguri aims to bring the basic features and minimal experience of Kuri's **CLI client** to other systems. 

For the real thing, see [Kuri](https://github.com/Haruno19/kuri).

<!-- Screenshot: to come. -->

## Install

Yakiguri runs on Linux, x86_64. Download `kuri-<version>-x86_64-linux.tar.gz` from [Releases](https://github.com/Haruno19/yakiguri/releases) and put `kuri` on your `PATH`:

```bash
tar xzf kuri-*-x86_64-linux.tar.gz
sudo install kuri /usr/local/bin/
```

The binary carries its own OpenSSL and needs glibc 2.39 or later, as current distributions have. Or build it with [Rust](https://rustup.rs), against your system's OpenSSL:

```bash
cargo install --git https://github.com/Haruno19/yakiguri
```

It goes in `~/.cargo/bin`, which rustup's installer puts on your `PATH`; with Rust from your distribution's packages, add it yourself.

**A model.** Yakiguri talks to anything that speaks the Open Responses API: [llama.cpp](https://github.com/ggml-org/llama.cpp)'s `llama-server`, Ollama, LM Studio, vLLM, or a hosted provider. The first run writes `~/.config/kuri/config.json`, set up for a `llama-server` on its default port:

```bash
llama-server -m <model.gguf> --jinja --port 8080
```

**The sandbox.** The model runs its shell commands in a Docker container, with no network, seeing only the folders you attach. With Docker installed and your user in the `docker` group, pull its image once:

```bash
kuri sandbox setup
```

Without it, the model has every tool but the shell.

**Host mode.** In a session, `/mode host` lets the model run its commands on your computer instead: as you, with your programs and network, in the conversation's first folder. Each command asks you first, unless you choose `/mode host auto`, and read-only folders aren't protected there. Every conversation starts in the sandbox, and `/mode sandbox` goes back.

## Usage

```bash
kuri                      # a session in this folder
kuri "explain this repo"  # the same, starting with a message
kuri -p "summarise"       # one turn: the answer on stdout; piped input joins the prompt
kuri -c                   # continue this folder's latest conversation
kuri -r [id]              # choose a recent conversation, or open one by id
kuri models               # the models you can use
kuri sandbox [status|setup]
```

`-m provider/model` picks the model, `--add <path>` attaches another folder, `--read-only` attaches them read-only, `--no-folder` attaches none. `kuri --help` has the rest.

In a session, Ctrl-C stops a turn and Ctrl-D quits; Ctrl-J starts a new line in a message, and a message sent during a turn joins it at its next step. Commands:

| | |
|---|---|
| `/chat [ls\|open\|delete <id>]` | list the conversations, or open or delete one; while typing `open` or `delete`, matching ones show under the line |
| `/model [provider/model]` | show the models, or switch to one; while typing one, matching ones show under the line |
| `/mode [sandbox\|host [auto]]` | show where the model's commands run, or switch: in the sandbox, or on your computer, asking first or, with `auto`, not |
| `/folders [add\|remove <path>]` | show the attached folders, or change them |
| `/context` | show what fills the context window |
| `/shell <command>` | run a command in your own shell, in this folder |
| `/compact` | summarise the conversation to make room |
| `/retry` | answer the last message again |
| `/new` · `/clear` · `/exit` | a new conversation · a clean screen · quit |

## Configuration

Everything lives in `~/.config/kuri/` (or `$KURI_HOME`): `config.json`, the conversations in `kuri.sqlite`, and each conversation's scratch folder. `config.json` is JSON5 and is read again before every turn:

```json5
{
  defaultModel: "local/qwen3.5-9b",
  compactAt: 75,   // summarise at 75% of the context window
  providers: {
    local: {
      format: "open-responses",
      baseURL: "http://localhost:8080/v1",
      discoverModels: true,
      models: [{ id: "qwen3.5-9b", contextWindow: 65536 }],
    },
    openai: {
      format: "open-responses",
      baseURL: "https://api.openai.com/v1",
      apiKey: "env:OPENAI_API_KEY",   // or the key itself
      models: [{ id: "gpt-5", reasoningEffort: "medium", fallbacks: ["local/qwen3.5-9b"] }],
    },
  },
  tools: { shell: "ask" },   // "allow", "ask" or "deny"; globs work
  sandbox: { cpus: 4, memoryMiB: 2048, idleMinutes: 10 },
}
```

The model has five tools: `shell`, `clarify` (asks you), `tasklist`, `memory` (notes kept across conversations) and `conversation_search`.

## License

Yakiguri is licensed under the [Apache License 2.0](LICENSE).
