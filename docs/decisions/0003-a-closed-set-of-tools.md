# 0003. A closed set of tools

**Decided.** Without MCP, the tools are the built-ins and `shell`, so a tool is a variant of `enum Tool`, and providers are an `enum Provider` with one variant. The registry is a snapshot taken when a turn starts: the built-ins, `shell` while the sandbox is ready, and `config.json`'s policies. A round's calls run one at a time; Kuri runs consecutive read-only calls together, but the read-only built-ins answer at once.

**Why.** Plain dispatch, no boxed async traits, nothing that changes mid-turn.

**Cost.** MCP or a second wire format brings back a variant each; MCP's slow read-only tools would bring back running them together, and its servers coming and going a live registry.
