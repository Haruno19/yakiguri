# Working on Yakiguri

Yakiguri is an experimental, purposefully stripped-down, Kuri-flavoured LLM harness for the terminal, in Rust. It is not a port of [Kuri](https://github.com/Haruno19/kuri) and not its equivalent: Kuri is a Mac app built around the Mac's own frameworks, and Yakiguri takes its engine and its `kuri` command-line client to Linux, starting with local models. One program holds both; the command and the package are still `kuri`.

Kuri's repository (`../kuri`) is the reference for everything ported: its [design](../kuri/docs/design.md), [flows](../kuri/docs/flows.html), [config reference](../kuri/docs/config.md), [decisions](../kuri/docs/decisions/) and the Swift sources themselves (`Packages/KuriKit/Sources`, `CLI/`). When in doubt about a behaviour, do what Kuri does, unless this file or a decision here says otherwise.

## Current priorities

The plan, with every design choice made so far, is [docs/plan.md](docs/plan.md). The work goes in three steps:

1. The engine, the sandbox on Docker, and the sandbox image.
2. The CLI client, with the same features, UI and UX as Kuri's.
3. Conversation commands: `/chat` lists, opens and deletes them.

## Scope

- **Linux only.** No macOS or Windows code paths.
- **In:** items and the agent loop, compaction, fallbacks, queued messages, continue and retry, the `open-responses` provider, the built-in tools (`clarify`, `tasklist`, `memory`, `conversation_search`), the `shell` tool on Docker, the CLI.
- **Not in v1:** `anthropic-messages`, MCP.
- **Never:** the Keychain (API keys are literal values in `config.json`, or `env:VAR`), the engine lock and concurrency guards between engines, generated titles (a conversation is named after its first message), config editing and hot reload, Apple's on-device model, the inspector's git status, app settings.

## Principles that shape every change

The same as Kuri's:

- **Essential.** Minimal code, few features done well, no redundancy, simple flows. Prefer removing a concept to adding one.
- **Dependencies.** The standard library first, then system libraries. Otherwise only crates from the organization behind a technology (rust-lang, tokio-rs, serde-rs, rusqlite, uuid-rs) or the de facto standard for it, never small personal ones. Every dependency has its reason in a comment in `Cargo.toml`.
- **The engine knows nothing about the terminal.** The CLI calls `Engine` methods and follows `Engine::events()`, as Kuri's app and CLI do.
- **Stateless towards providers.** The database is the source of truth; every request is rebuilt from it.
- **Derive, don't store.** No table for state that can be read from items (pending questions, the task list) or kept in memory.
- **Configuration lives in `~/.config/kuri/config.json` (JSON5); data in SQLite.** Never copy config into the database.
- **Tools go through the registry** and its allow / ask / deny policies.

## Working agreements

- Commit directly on `main`, one commit per coherent step. Commit messages say what changed and why. Push only when asked.
- Never name the author's employer or its projects in code, comments, docs or commit messages.
- `docs/flows.html` is Kuri's flows page adapted to this code: when a flow changes, update its diagram (flows are data at the bottom of the page). Every step names the line that does it (`'path:line: code'`, from the repository root); when code moves, run `python3 docs/sync-flow-refs.py`. `tests/flows.rs` fails until every reference holds its code.
- When making a decision that future work should respect, add a record in `docs/decisions/`.
- Database migrations are append-only: never edit a shipped one, add the next.
- The README stays short: the logo, a screenshot, a paragraph and a link to Kuri, then install, usage and configuration. Keep its commands and keys in step with the code.
- `Sandbox/`: bump `VERSION` with every change to the `Dockerfile`, and the default image tag in the code to match.

## Build and test

```bash
cargo build
cargo test
# Live tests: real turns against a local model (skipped unless KURI_LIVE_MODEL is set)
KURI_LIVE_MODEL=local/default cargo test --test live -- --nocapture --test-threads 1
# KURI_LIVE_BASE_URL (default http://localhost:11434/v1) and KURI_TEST_IMAGE (default python:3-slim) override the rest
```

- Docker tests (`tests/sandbox.rs`) run only when the daemon answers, and pull `python:3-slim` the first time; they need the current user in the `docker` group.
- llama.cpp's `llama-server` speaks Open Responses at `/v1/responses` and serves whatever model it loaded, whatever the request's model id.
- Try `kuri` with its own `KURI_HOME`, so real conversations aren't touched. Interactive behaviour needs a terminal: drive it through a pseudo-terminal (Python's `pty`), sending Return as `\r`.
- Local models aren't deterministic: tests assert on what the plumbing guarantees and print transcripts for the rest.

## Code conventions

- Rust 2024 edition, async on tokio.
- Shared mutable state behind a `std::sync::Mutex` that is never held across an `.await`.
- Doc comments explain *why*, not what the next line does.
- Errors meant for people are `Error` variants with readable messages, the same wording as Kuri's `KuriError`.

## Where things live

- `~/.config/kuri/` (or `KURI_HOME`, or `$XDG_CONFIG_HOME/kuri`): `config.json`, `kuri.sqlite`, `scratch/<conversation>/`.
- `src/lib.rs` and its modules: the engine. `src/main.rs` and `src/cli/`: the client.
- `Sandbox/`: the sandbox image, published to `ghcr.io/haruno19/yakiguri-sandbox` by `.github/workflows/sandbox-image.yml`.
