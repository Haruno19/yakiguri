# 0002. Stop drops the turn's future

**Decided.** A busy conversation holds a `CancellationToken`. Stop cancels it; the turn's loop runs in `select!` against the token, so its future is dropped at its next await, and the turn is then recorded as cancelled. What must be undone when a future is dropped does it in a `Drop` guard: a question the broker is waiting on is withdrawn, a running command's process group is killed, a summary in progress says it's done.

Reserving a conversation and queueing a message happen under one lock, so a message sent while busy always queues and never starts a second turn.

**Why.** It's the Rust counterpart of Swift's cooperative cancellation without checks sprinkled through the loop: nothing after the cancellation point runs, whatever the turn was awaiting.

**Cost.** Code that holds state across an await must expect to be dropped there, and use a guard for its cleanup.
