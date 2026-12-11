# 0007. Host mode is one the user switches to

**Decided.** The `shell` tool runs a conversation's commands in its container unless the user switches it to the host with `/mode host`; `/mode sandbox` switches back, and the dropdown offers both. Only the user switches, and only between turns: the model can't ask for it, and nothing in `config.json` sets it. The mode is kept in the engine's memory, per conversation, so every conversation starts in the sandbox: a new one, one reopened, and any after a restart.

- A host command runs `/bin/sh -c` as the user, with kuri's own environment (their `PATH`, `HOME`, toolchains and network), in the conversation's first folder, or its scratch folder when none is attached. It gets a process group of its own, which a timeout or Stop kills.
- A host command always asks before it runs. A `tools` policy in `config.json` can deny the shell, but its `allow` doesn't apply on the host: it was written for the container.
- The model sees one `shell` tool either way; its description and the instructions say which mode it's in, and in host mode list the folders as they really are.

**Why.** The container is the safe default for commands the model writes itself, but sometimes the work needs the computer: the toolchain a repository builds with, the network, a package install. Keeping the switch in the user's hands, for one conversation and one run of kuri, means host access is never something left on by a file or a conversation reopened days later, and asking before every command keeps the user the judge of each one.

**Cost.** Nothing contains a host command: it can change anything the user's account can reach, and read-only folders aren't protected there. The instructions ask the model to leave them alone, and every command waits for a yes, which makes long host sessions slower to drive. A command that works in the container may not on the host, and the other way round.
