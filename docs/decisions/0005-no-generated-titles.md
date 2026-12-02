# 0005. No generated titles, no lock

**Decided.** A conversation is named after the first line of its first message, and `kuri rename` changes it: no model writes titles. No lock guards the home folder: several engines may use it at once.

**Why.** Titles cost a request per conversation for a terminal, where the list is read rarely. The lock existed so Kuri's app and CLI wouldn't trip over each other; here there's one client.

**Cost.** Two engines on the same conversation at once would interleave their turns, and an engine starting marks the others' running turns as interrupted. Don't do that.
