# 0001. The sandbox on Docker, through the `docker` command

**Decided.** The `shell` tool runs in Docker containers, one per conversation, with Kuri's contract (Kuri's decision 0012): started on the first command, reused, stopped when idle, recreated when the folders change, no network, folders at `/work`. The engine runs the `docker` command rather than speaking Docker's API.

- Containers run as the user's own uid and gid, so files written into their folders stay theirs, with `HOME=/tmp`.
- Folders are bind-mounted with `--mount` and a quoted source, which survives colons and commas in paths.
- Each command is started under `setsid` and records its process group, so a timeout or Stop kills everything it started: killing the `docker exec` client alone leaves the command running. The kill is `kill -KILL -<group>`, since dash rejects `kill --`.
- Containers carry their engine's pid as a label. With no lock, several engines may run at once, so an engine removes only the containers whose engine is gone.

**Why.** Docker is what Linux has for this, and its command needs no dependency, works with Podman's compatible command too, and reads like the commands a person would type.

**Cost.** Starting a container takes about a second, and `setsid -w` must exist in the image (util-linux, in Debian's base system). The image is Kuri's built for amd64 (`Sandbox/`).
