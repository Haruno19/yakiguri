# 0004. Configuration is read, never written

**Decided.** `config.json` is the only configuration. Yakiguri writes it once, as the first-run template, and otherwise only reads it: at `Engine::open` and again before each turn, which stands in for Kuri's file watcher. An invalid file is reported and the previous configuration stays. API keys are values in the file, or `env:VAR`; there's no Keychain. Kuri's app keys (appearance, meadow, menu bar…) are ignored, so a Kuri config still loads.

**Why.** Editing a file is the whole configuration story for a terminal tool, and reading it before each turn costs a few microseconds against a model request.

**Cost.** A change made mid-turn applies from the next turn.
