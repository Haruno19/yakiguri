<!-- Logo: Yakiguri's hero as a PNG, to come. -->
<!-- Screenshot: to come. -->

# Yakiguri

An experimental, purposefully stripped-down take on the command-line client of [Kuri](https://github.com/Haruno19/kuri), written in Rust.

Yakiguri is **not** a port of Kuri, and shouldn't be considered an equivalent of it. Kuri's main aim is to be specific to the Mac: built on its frameworks, sandboxed with Apple's Containerization, shaped by its conventions. None of that can come along here. Yakiguri is a different, Kuri-flavoured project with different aims: a small LLM harness meant to be universally compatible, starting with local models on Linux. It borrows Kuri's design and leaves most of its features behind. For the real thing, see [Kuri](https://github.com/Haruno19/kuri).

The command is still `kuri`: one program holding the engine and the command-line client, with the model's shell running in a Docker container built from this repo's image.
