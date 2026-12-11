# Plan

How Yakiguri gets built, and the design choices made before any code. Each choice maps something in Kuri's Swift code to what it becomes here; the Swift file named is the one to port from (`../kuri/Packages/KuriKit/Sources/...`, `../kuri/CLI/...`). Choices that future work should respect become records in `docs/decisions/` as they're implemented.

## Before starting

- **Docker.** `docker.socket` is enabled but not started, and the user isn't in the `docker` group yet:
  ```bash
  sudo systemctl start docker.socket
  sudo usermod -aG docker "$USER"   # then log out and back in
  ```
- **A model.** `llama-server -m <model.gguf> --port 8080` (with `--jinja`, the default, for tool calling). It serves Open Responses at `/v1/responses`.
- **The sandbox image.** Published, public, by `.github/workflows/sandbox-image.yml`: `kuri sandbox setup` pulls `ghcr.io/haruno19/yakiguri-sandbox:1`.

## Layout

One package, `kuri`: a library (the engine) and a binary (the client) that uses it.

```
src/
├─ lib.rs              the engine's root: modules, Error, Result
├─ core.rs             Item, Payload, Message, Reasoning, ToolCall, ToolResult, Compaction,
│                      ModelRef, ToolSpec, InferenceRequest, InferenceEvent, Usage, StopReason, ToolPolicy
├─ config.rs           home resolution, Config, ProviderConfig, ModelConfig, SandboxConfig, the template
├─ json5.rs            JSON5 → JSON, for config.json
├─ store.rs            SQLite: migrations, conversations, folders, turns, items, search, memories
├─ inference.rs        Provider, SSE parser, HTTP helpers, model discovery
├─ inference/open_responses.rs
├─ tools.rs            Tool, Registry, policies, ToolContext, Interaction
├─ tools/{clarify,tasklist,memory,search}.rs
├─ sandbox.rs          Docker containers, mounts, the shell tool, host mode
├─ engine.rs           Engine, events, broker
├─ engine/{turn,compactor,instructions}.rs
├─ main.rs             arguments, `kuri models|sandbox`, -p
└─ cli/{session,line_editor,terminal}.rs
tests/                 integration tests: a stub Open Responses server, Docker, live
```

## Dependencies

`tokio`, `tokio-util`, `serde`, `serde_json`, `reqwest` (system OpenSSL), `rusqlite` (bundled, for FTS5), `uuid`, `libc`. Their reasons are in `Cargo.toml`. Nothing else without a reason as good:

- **JSON5:** no official crate; `json5.rs` turns comments, unquoted keys, single quotes and trailing commas into JSON for `serde_json` (≈ 100 lines).
- **Errors:** a plain `enum Error` with `Display`, no `thiserror`.
- **Arguments:** hand-rolled, as Kuri's `CLI/Arguments.swift`.
- **Terminal:** `libc` termios, as Kuri's `CLI/Terminal.swift`; no `crossterm`.

## Design: from Swift to Rust

**Concurrency.** Kuri's actors become plain structs with a `std::sync::Mutex` around their state, never held across an `.await`. `Engine` lives in an `Arc`; methods that start work spawn tokio tasks.

**Cancellation.** Stop cancels the turn's `CancellationToken`. The turn's loop runs inside `select!` against `token.cancelled()`: cancelling drops the loop's future at its next await, and the turn ends as `cancelled` after it. Whatever needs undoing when a future is dropped (a question the broker is waiting on, a running command in a container) does it in a `Drop` guard.

**Store.** `rusqlite::Connection` behind a `Mutex`, called synchronously: queries are small and local, as in Kuri, which serializes them on an actor. The schema is Kuri's v1 and v2 migrations, verbatim. Dates stay `REAL` seconds since 1970. `recover_interrupted_turns` also fails turns left `awaiting_input`: nothing resumes them here, since only Kuri's app did (`resumePendingTurns` isn't ported).

**Events.** `EngineEvent` as in `EngineEvent.swift`, minus `mcpServersChanged` and `toolsChanged`. The broadcaster is a list of unbounded `mpsc` senders, like Kuri's unbounded `AsyncStream`s; tokio's `broadcast` would drop events for a slow subscriber.

**Providers.** `enum Provider { OpenResponses(..) }`: one variant until `anthropic-messages` comes back, and no boxed async traits. Streaming takes a callback, `stream(request, on_event: impl FnMut(InferenceEvent) -> Result<()>)`, because what the turn does with each event (store it, emit it) is synchronous. The SSE parser, error mapping ("Couldn't reach the provider at …") and the ten-minute silence allowance follow `SSE.swift`. Request bodies are encoded with sorted keys (`serde_json` sorts its maps by default).

**Model discovery.** No background task and no cache: `Engine::models()` asks providers with `discoverModels: true` when called (`kuri models`, `/model`), with a short timeout, and an offline provider contributes nothing.

**Tools.** The built-in set is closed in v1, so `enum Tool { Clarify, TaskList, Memory, ConversationSearch, Shell }` with `spec()`, `default_policy()`, `is_read_only()` and `async run()`. The registry is a snapshot taken when a turn starts: the built-ins, `shell` when the sandbox is ready, and `config.json`'s policies. Policy globs match with `libc::fnmatch`, as Kuri does; an exact name beats a glob, a longer glob a shorter one. MCP would add a variant and make the registry live again. Calls run one at a time: Kuri runs consecutive read-only calls together, but the read-only built-ins answer at once; MCP's slow ones would bring that back.

**Interaction.** The broker keeps a map of `oneshot` senders by request id. A tool asks and awaits the receiver; the client answers with `Engine::respond`. A guard removes the request and emits `inputResolved` when the wait is dropped by Stop. The turn is marked `awaiting_input` while it waits, as `TurnInteraction` does.

**Config.** Only `config.json`. Read at `Engine::open`, and again before each turn starts, which stands in for Kuri's file watcher: an invalid file emits `configFailed` and the previous config stays. Keys: `defaultModel`, `utilityModel`, `compactAt`, `providers`, `tools`, `sandbox` (`image`, `cpus`, `memoryMiB`, `idleMinutes`). `apiKey` and `headers` are literal values, or `env:VAR`. The template declares a local llama.cpp server:
```json5
defaultModel: "local/default",   // llama-server answers with the model it loaded, whatever the id
providers: { local: { format: "open-responses", baseURL: "http://localhost:8080/v1", discoverModels: true } },
```

**Instructions.** `Instructions.swift`, without reply blocks (the CLI draws none) and with "the user's computer" for "the user's Mac". The date comes from `libc::strftime` in the local time zone ("Tuesday, December 1, 2026"). The model is still called Kuri in the instructions and the compaction prompt.

**Titles.** None generated: the provisional title (the first line of the first message, 60 characters at most) is the title, and `kuri rename` changes it.

## Design: the Docker sandbox

Kuri's `Sandbox.swift` contract stays: one container per conversation, started on the first `shell` call, reused, stopped after `idleMinutes`, recreated when its folders change, no network, folders at `/work` (`SandboxMounts.swift` as is), output capped keeping head and tail (`OutputBuffer`), live output as `toolOutput` events. It runs the `docker` command rather than speaking Docker's API, which needs no dependency and also works with Podman.

- **Status.** `docker version` failing means Docker isn't usable (status `failed`, with the reason); `docker image inspect <image>` failing means `notInstalled`; otherwise `ready`. `kuri sandbox setup` runs `docker pull`. In the sandbox mode, the `shell` tool exists only while the status is `ready`.
- **Start.**
  ```
  docker run -d --name kuri-<id> --label kuri.conversation=<id> --label kuri.pid=<engine pid>
    --network none --cpus <n> --memory <m>m --user <uid>:<gid> --hostname kuri -e HOME=/tmp
    --mount type=bind,"source=<folder>",target=/work[,readonly] … -w /work <image>
    /bin/sh -c "trap 'exit 0' TERM; while :; do sleep 3600 & wait; done"
  ```
  `--mount` with a quoted source, since `-v` breaks on paths with colons. `--user` keeps files written into the user's folders theirs; `HOME=/tmp` because an arbitrary uid has no home.
- **Run.** `docker exec -w /work -e TERM=dumb -e LANG=C.UTF-8 <name> setsid -w /bin/sh -c 'echo $$ > /tmp/.kuri-<n>; exec /bin/sh -lc "$1"' sh <command>`, reading stdout and stderr concurrently into one buffer. The timeout is kept on the host (`tokio::time::timeout`).
- **Kill.** On a timeout, or when Stop drops the command's future, kill the command's process group: `docker exec <name> /bin/sh -c 'kill -KILL -$(cat /tmp/.kuri-<n>)'`. Killing the `docker exec` client alone would leave the command running in the container. (`kill -KILL -<group>`, not `kill --`: Debian's `/bin/sh` is dash, whose `kill` rejects `--`.)
- **Stop.** `docker rm -f <name>`, for idle stops, folder changes, deletes and shutdown.
- **Orphans.** No lock, so two engines may run at once. At `Engine::open`, remove only the containers whose `kuri.pid` label names a process that no longer exists.
- **Default image.** `ghcr.io/haruno19/yakiguri-sandbox:1`, whose contents the instructions describe as Kuri's do.

## Design: host mode

The shell can run on the user's computer instead of the container, for one conversation, when the user says so with `/mode host`, or `/mode host auto` to skip asking (decision 0007).

- **The mode.** `ShellMode::Sandbox`, `Host` or `HostAuto`, kept in the engine's memory per conversation (`set_shell_mode`, `shell_mode`), never stored: every conversation starts in the sandbox. `/mode` only switches between turns, so an approval always says where its command runs. A conversation not created yet keeps the mode in the session until its first message.
- **One tool.** `Tool::Shell(sandbox, mode)`: the registry is built per conversation, with the shell in host mode whether or not the sandbox is set up. `shell_spec(mode)` and the instructions describe the mode; in host mode, the instructions list the folders as they are and ask the model to leave read-only ones alone.
- **Run.** `/bin/sh -c <command>` with kuri's environment and `TERM=dumb`, from the first folder (or the scratch folder), stdin closed, in a process group of its own (`process_group(0)`). The output is gathered as in the sandbox: one buffer, head and tail kept, the timeout on the host.
- **Kill.** On a timeout, or when Stop drops the command's future, `kill(-group, SIGKILL)`: no group file, since kuri knows the group.
- **Approval.** In `Host` the shell's policy is `ask` and in `HostAuto` it's `allow`, unless `config.json` denies it; its `allow` or `ask` there doesn't apply. The approval reads “Allow running `…` on your computer?”.

## Steps

### 1. Engine, sandbox and image

Done.

1. `core.rs`, `json5.rs`, `config.rs`, with tests (`KuriCoreTests`, `KuriConfigTests`).
2. `store.rs`, with tests (`KuriStoreTests`): items, retry's removal, search, compaction boundary, memories' atomic batches and limit.
3. `inference.rs` and `open_responses.rs`, with tests (`KuriInferenceTests`, `UnreachableProviderTests`): SSE edge cases, request encoding, stream decoding, errors.
4. `tools.rs` and the four built-ins, with tests (`KuriToolsTests`): policies, lenient `clarify` arguments, `memory`, `tasklist`, search excerpts.
5. `sandbox.rs`: mounts, output buffer, Docker. Unit tests for mounts and the buffer; Docker tests (start, run, timeout kill, Stop, folder change, idle stop) when the daemon answers.
6. `engine.rs` and `engine/`: the turn loop (rounds, identical-call guard, output cap, queued messages, fallbacks, compaction), broker, continue, retry, compact, context usage. Tests against a stub Open Responses server on a local port, after `KuriAgentTests`.
7. A live test against `llama-server`, after Kuri's `LiveTests`.
8. Publish the image (push `Sandbox/`).

### 2. The CLI

Done, `docs/flows.html` included; a session against a real model was tried by hand.

Port `CLI/` as it is, same commands, keys, output and hero: `Main.swift`, `Arguments.swift`, `Commands.swift`, `Session.swift` (its single input stream becomes a `select!` over engine events, typed input and signals), `LineEditor.swift`, `Terminal.swift`. What changes:

- No lock handling and no "quit the other client".
- `kuri sandbox setup|status` speaks of Docker.
- The hero's burr is red and orange instead of pale green (`Header` in `Terminal.swift`).
- `-p` waits for no MCP servers.

Then `docs/flows.html`: Kuri's page with the engine's and the CLI's flows, each step's reference pointing into this code, and a test that they hold.

### 3. Conversation commands

Done, as a session command rather than `kuri list|rename|delete`: `/chat` (or `/chat ls`) lists the most recent conversations with their id prefix, title, last activity and folders, the open one marked; `/chat open <id>` switches the session to one, as `-r` opens it; `/chat delete <id>` asks first. Ids by prefix, as `-r` takes them. While `/chat open` or `/chat delete` is typed, up to four conversations matching what follows (an id prefix, or words of the title) show under the line: ↑ and ↓ move between them, Tab or → completes the line, Return runs it with the highlighted one.
