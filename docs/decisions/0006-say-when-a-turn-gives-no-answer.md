# 0006. Say when a turn gives no answer

**Decided.** When a turn completes and the model hasn't answered since the turn started or its last tool call, the client says so: "The model only thought, and gave no answer: /retry asks again." With `-p` the note goes to stderr and kuri exits with 1. What's stored doesn't change.

**Why.** Local reasoning models now and then write their answer without closing their thinking (Qwen's `</think>`), and llama.cpp then files the whole reply as reasoning: the turn ends cleanly with nothing to show, and `-p` printed nothing at all. Kuri doesn't handle this either; its app at least shows the thinking.

**Cost.** None stored, nothing guessed: the reasoning isn't promoted to an answer, since sometimes it really is only thinking.
