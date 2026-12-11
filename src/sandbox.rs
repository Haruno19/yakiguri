//! Linux containers for conversations, on Docker, and the `shell` tool
//! that runs commands in them.
//!
//! One container per conversation: started on the first command, reused,
//! stopped after a while without one, and recreated when the
//! conversation's folders change. The container is disposable; the mounted
//! folders are what persist. It's driven through the `docker` command,
//! which needs no dependency and works with Podman's too.
//!
//! In host mode (decision 0007), the same tool runs commands on the
//! user's computer instead, in the conversation's first folder.

use crate::config::SandboxConfig;
use crate::events::{Emitter, EngineEvent};
use crate::store::ConversationFolder;
use crate::tools::{ToolContext, ToolOutput, decode, prefix};
use crate::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const SHELL: &str = "shell";
pub const WORKDIR: &str = "/work";
/// Yakiguri's own image (`Sandbox/Dockerfile`): Python with tools and
/// libraries for documents and data. The tag is `Sandbox/VERSION`.
pub const DEFAULT_IMAGE: &str = "ghcr.io/haruno19/yakiguri-sandbox:1";
/// What `DEFAULT_IMAGE` adds to Python, for the model's instructions.
pub const IMAGE_CONTENTS: &str = "Python 3 with pypdf, pdfplumber, pandas, openpyxl, python-docx, Pillow and \
     matplotlib (Agg backend), and the tools pdftotext, pdftoppm and pdfinfo (poppler), pandoc, ImageMagick, \
     ripgrep, jq, git and sqlite3";
/// Output kept per command; more than this is cut from the middle.
const MAX_OUTPUT_BYTES: usize = 1_000_000;
/// Keeps a container alive; commands are exec'd into it.
const KEEP_ALIVE: &str = "trap 'exit 0' TERM; while :; do sleep 3600 & wait; done";

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 900;
/// Characters returned to the model: the start and, mostly, the end.
const HEAD_CHARACTERS: usize = 8_000;
const TAIL_CHARACTERS: usize = 20_000;

/// Where the `shell` tool runs a conversation's commands. Every
/// conversation starts in the sandbox; only the user switches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellMode {
    #[default]
    Sandbox,
    /// On the user's computer, asking before each command.
    Host,
    /// On the user's computer, without asking.
    HostAuto,
}

impl ShellMode {
    pub const ALL: [ShellMode; 3] = [ShellMode::Sandbox, ShellMode::Host, ShellMode::HostAuto];

    pub fn name(self) -> &'static str {
        match self {
            ShellMode::Sandbox => "sandbox",
            ShellMode::Host => "host",
            ShellMode::HostAuto => "host auto",
        }
    }

    /// A mode by its name, with any spacing between its words.
    pub fn parse(name: &str) -> Option<ShellMode> {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }

    pub fn is_host(self) -> bool {
        self != ShellMode::Sandbox
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SandboxStatus {
    /// The image isn't there yet: `install` pulls it.
    NotInstalled,
    Installing(String),
    Ready,
    /// Docker can't be used, with the reason.
    Failed(String),
}

/// The sandbox's settings, resolved from `config.json` with defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub image: String,
    pub cpus: u32,
    pub memory_mib: u64,
    /// Minutes without a command before a conversation's container stops.
    pub idle_minutes: u64,
}

impl Settings {
    pub fn new(config: &SandboxConfig) -> Settings {
        Settings {
            image: config.image.clone().unwrap_or_else(|| DEFAULT_IMAGE.into()),
            cpus: config.cpus.unwrap_or(4),
            memory_mib: config.memory_mib.unwrap_or(2048),
            idle_minutes: config.idle_minutes.unwrap_or(10),
        }
    }
}

/// Where a conversation's folder appears inside its container.
///
/// One folder (or the scratch folder, when none is attached) is `/work`;
/// several are `/work/<name>`. The shell's working directory is `/work`, so
/// the model sees one path namespace whatever is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host_path: String,
    pub guest_path: String,
    pub read_only: bool,
    /// True for the conversation's scratch folder.
    pub is_scratch: bool,
}

pub fn plan(folders: &[ConversationFolder], scratch: &Path) -> Vec<Mount> {
    let mount = |host_path: &str, guest_path: String, read_only, is_scratch| Mount {
        host_path: host_path.into(),
        guest_path,
        read_only,
        is_scratch,
    };
    match folders {
        [] => vec![mount(&scratch.to_string_lossy(), WORKDIR.into(), false, true)],
        [folder] => vec![mount(&folder.path, WORKDIR.into(), folder.read_only, false)],
        folders => {
            let mut used = Vec::new();
            folders
                .iter()
                .map(|folder| {
                    let base = safe_name(Path::new(&folder.path).file_name().map(OsStr::to_string_lossy).as_deref());
                    let mut name = base.clone();
                    let mut suffix = 2;
                    while used.contains(&name) {
                        name = format!("{base}-{suffix}");
                        suffix += 1;
                    }
                    used.push(name.clone());
                    mount(&folder.path, format!("{WORKDIR}/{name}"), folder.read_only, false)
                })
                .collect()
        }
    }
}

/// A folder name usable as a path component in the guest.
fn safe_name(name: Option<&str>) -> String {
    let cleaned: String = name.unwrap_or_default().chars().map(|c| if c == '/' || c == '\0' { '_' } else { c }).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." { "folder".into() } else { cleaned.into() }
}

/// What a command printed, and how it ended.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandResult {
    /// `None` when the command didn't finish (it timed out).
    pub exit_code: Option<i32>,
    /// stdout and stderr, interleaved as they came.
    pub output: String,
    pub timed_out: bool,
}

pub struct Sandbox {
    state: Mutex<State>,
    /// Starting a container is one at a time.
    starting: tokio::sync::Mutex<()>,
    emitter: Emitter,
    commands: AtomicU64,
}

struct State {
    settings: Settings,
    status: SandboxStatus,
    running: HashMap<Uuid, Running>,
}

struct Running {
    name: String,
    mounts: Vec<Mount>,
    last_used: Instant,
    idle_check: Option<JoinHandle<()>>,
}

impl Sandbox {
    pub fn new(settings: Settings, emitter: Emitter) -> Sandbox {
        Sandbox {
            state: Mutex::new(State { settings, status: SandboxStatus::NotInstalled, running: HashMap::new() }),
            starting: tokio::sync::Mutex::new(()),
            emitter,
            commands: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn status(&self) -> SandboxStatus {
        self.lock().status.clone()
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings.clone()
    }

    pub fn is_running(&self, conversation_id: Uuid) -> bool {
        self.lock().running.contains_key(&conversation_id)
    }

    fn set_status(&self, status: SandboxStatus) {
        self.lock().status = status.clone();
        self.emitter.emit(EngineEvent::SandboxChanged(status));
    }

    // Setup

    /// Checks Docker and the image, without touching the network.
    pub async fn refresh_status(&self) -> SandboxStatus {
        if let SandboxStatus::Installing(_) = self.status() {
            return self.status();
        }
        let status = match docker(["version", "--format", "{{.Server.Version}}"]).await {
            Err(error) => SandboxStatus::Failed(error.to_string()),
            Ok(_) => match docker(["image", "inspect", "--format", "{{.Id}}", &self.settings().image]).await {
                Ok(_) => SandboxStatus::Ready,
                Err(_) => SandboxStatus::NotInstalled,
            },
        };
        self.set_status(status.clone());
        status
    }

    /// Pulls the image. After that the sandbox works offline.
    pub async fn install(&self) -> Result<()> {
        if let SandboxStatus::Installing(_) = self.status() {
            return Ok(());
        }
        let image = self.settings().image;
        self.set_status(SandboxStatus::Installing(format!("Fetching {image}")));
        match docker(["pull", "--quiet", &image]).await {
            Ok(_) => {
                self.set_status(SandboxStatus::Ready);
                Ok(())
            }
            Err(error) => {
                self.set_status(SandboxStatus::Failed(error.to_string()));
                Err(error)
            }
        }
    }

    /// Applies new settings. Running containers stop if they would change.
    pub async fn update(&self, settings: Settings) {
        let restart = {
            let mut state = self.lock();
            if state.settings == settings {
                return;
            }
            let old = std::mem::replace(&mut state.settings, settings.clone());
            old.image != settings.image || old.cpus != settings.cpus || old.memory_mib != settings.memory_mib
        };
        if restart {
            self.stop_all().await;
            self.refresh_status().await;
        }
    }

    /// Removes containers left by engines that are gone. Another engine may
    /// be running, so only those whose engine's process no longer exists.
    pub async fn reap_orphans(&self) {
        let format = "{{.Names}}\t{{.Label \"kuri.pid\"}}";
        let Ok(listing) = docker(["ps", "-a", "--filter", "label=kuri.conversation", "--format", format]).await else {
            return;
        };
        for line in listing.lines() {
            let (name, pid) = line.split_once('\t').unwrap_or((line, ""));
            let alive = pid.parse::<i32>().is_ok_and(|pid| {
                // SAFETY: signal 0 only checks whether the process exists.
                unsafe { libc::kill(pid, 0) == 0 || *libc::__errno_location() == libc::EPERM }
            });
            if !alive {
                let _ = docker(["rm", "-f", name]).await;
            }
        }
    }

    // Commands

    /// Runs `command` with `/bin/sh -lc` in the conversation's container,
    /// starting it if needed, from `/work`. `on_output` sees the output as
    /// it comes, in whole characters.
    pub async fn run(
        self: &Arc<Self>,
        command: &str,
        conversation_id: Uuid,
        mounts: &[Mount],
        timeout: Duration,
        on_output: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<CommandResult> {
        if self.status() != SandboxStatus::Ready {
            return Err(Error::Sandbox("The sandbox isn't set up yet.".into()));
        }
        let name = self.container(conversation_id, mounts).await?;
        // The command records its process group, so a timeout or Stop can
        // kill everything it started: killing `docker exec` alone wouldn't.
        let number = self.commands.fetch_add(1, Ordering::Relaxed) + 1;
        let group_file = format!("/tmp/.kuri-{}-{number}", std::process::id());
        let script = format!("echo $$ > {group_file}; exec /bin/sh -lc \"$1\"");
        let mut child = Command::new("docker")
            .args(["exec", "-w", WORKDIR, "-e", "TERM=dumb", "-e", "LANG=C.UTF-8", &name])
            .args(["setsid", "-w", "/bin/sh", "-c", &script, "sh", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(docker_error)?;
        let mut guard = KillOnDrop { container: name.clone(), group_file: group_file.clone(), armed: true };
        let result = gather(&mut child, timeout, on_output).await;
        if result.timed_out {
            kill(&name, &group_file).await;
        }
        guard.armed = false;
        self.touch(conversation_id);
        Ok(result)
    }

    /// The conversation's container, started (or restarted, if its folders
    /// changed) as needed.
    async fn container(self: &Arc<Self>, conversation_id: Uuid, mounts: &[Mount]) -> Result<String> {
        let _starting = self.starting.lock().await;
        if let Some(running) = self.lock().running.get(&conversation_id)
            && running.mounts == mounts {
                return Ok(running.name.clone());
            }
        self.stop(conversation_id).await;

        let name = format!("kuri-{}", &conversation_id.to_string()[..13]);
        let _ = docker(["rm", "-f", &name]).await; // left over from a crash
        for mount in mounts {
            std::fs::create_dir_all(&mount.host_path)?;
        }
        let settings = self.settings();
        // SAFETY: getuid and getgid can't fail.
        let user = unsafe { format!("{}:{}", libc::getuid(), libc::getgid()) };
        let mut args: Vec<String> = [
            "run", "-d", "--name", &name,
            "--label", &format!("kuri.conversation={conversation_id}"),
            "--label", &format!("kuri.pid={}", std::process::id()),
            "--network", "none",
            "--cpus", &settings.cpus.to_string(),
            "--memory", &format!("{}m", settings.memory_mib),
            // Files written into the user's folders stay theirs.
            "--user", &user,
            "--hostname", "kuri",
            "-e", "HOME=/tmp",
            "-w", WORKDIR,
        ]
        .map(String::from)
        .to_vec();
        for mount in mounts {
            // `--mount` rather than `-v`, which breaks on paths with colons;
            // the source is quoted for paths with commas.
            let source = mount.host_path.replace('"', "\"\"");
            let read_only = if mount.read_only { ",readonly" } else { "" };
            args.push("--mount".into());
            args.push(format!("type=bind,\"source={source}\",target={}{read_only}", mount.guest_path));
        }
        args.extend([settings.image, "/bin/sh".into(), "-c".into(), KEEP_ALIVE.into()]);
        docker(&args).await?;

        self.lock().running.insert(
            conversation_id,
            Running { name: name.clone(), mounts: mounts.to_vec(), last_used: Instant::now(), idle_check: None },
        );
        self.emitter.emit(EngineEvent::SandboxContainer { conversation_id, running: true });
        self.touch(conversation_id);
        Ok(name)
    }

    fn touch(self: &Arc<Self>, conversation_id: Uuid) {
        let idle = Duration::from_secs(self.settings().idle_minutes * 60);
        let sandbox: Weak<Sandbox> = Arc::downgrade(self);
        let mut state = self.lock();
        let Some(running) = state.running.get_mut(&conversation_id) else { return };
        running.last_used = Instant::now();
        if let Some(check) = running.idle_check.take() {
            check.abort();
        }
        running.idle_check = Some(tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            if let Some(sandbox) = sandbox.upgrade() {
                sandbox.stop_if_idle(conversation_id, idle).await;
            }
        }));
    }

    async fn stop_if_idle(&self, conversation_id: Uuid, idle: Duration) {
        let running = {
            let mut state = self.lock();
            match state.running.get(&conversation_id) {
                Some(running) if running.last_used.elapsed() >= idle => state.running.remove(&conversation_id),
                _ => None,
            }
        };
        // This runs in the idle check itself, so it isn't aborted.
        if let Some(running) = running {
            self.remove(conversation_id, running).await;
        }
    }

    /// Stops and deletes a conversation's container. Its folders stay.
    pub async fn stop(&self, conversation_id: Uuid) {
        let running = self.lock().running.remove(&conversation_id);
        if let Some(mut running) = running {
            if let Some(check) = running.idle_check.take() {
                check.abort();
            }
            self.remove(conversation_id, running).await;
        }
    }

    async fn remove(&self, conversation_id: Uuid, running: Running) {
        self.emitter.emit(EngineEvent::SandboxContainer { conversation_id, running: false });
        let _ = docker(["rm", "-f", &running.name]).await;
    }

    pub async fn stop_all(&self) {
        let ids: Vec<Uuid> = self.lock().running.keys().copied().collect();
        for id in ids {
            self.stop(id).await;
        }
    }
}

/// Runs `command` with `/bin/sh -c` on the user's computer, as the user and
/// with kuri's own environment (their `PATH`, `HOME` and the rest), from
/// `directory`. The command gets a process group of its own, so a timeout
/// or Stop kills everything it started.
pub async fn run_on_host(
    command: &str,
    directory: &Path,
    timeout: Duration,
    on_output: &(dyn Fn(&str) + Send + Sync),
) -> Result<CommandResult> {
    // The scratch folder is made on first use.
    std::fs::create_dir_all(directory)?;
    let mut child = Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(directory)
        .env("TERM", "dumb")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::Sandbox(format!("Couldn't run /bin/sh: {error}")))?;
    let group = child.id().and_then(|pid| i32::try_from(pid).ok());
    let mut guard = KillGroupOnDrop { group, armed: true };
    let result = gather(&mut child, timeout, on_output).await;
    if result.timed_out {
        kill_group(group);
    }
    guard.armed = false;
    Ok(result)
}

/// Waits for a command, up to `timeout`, collecting its output as it
/// comes. A command that times out is left running: the caller kills it.
async fn gather(
    child: &mut tokio::process::Child,
    timeout: Duration,
    on_output: &(dyn Fn(&str) + Send + Sync),
) -> CommandResult {
    let buffer = Mutex::new(OutputBuffer::new(MAX_OUTPUT_BYTES));
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let finished = async {
        tokio::join!(pump(stdout, &buffer, on_output), pump(stderr, &buffer, on_output));
        child.wait().await
    };
    let (exit_code, timed_out) = match tokio::time::timeout(timeout, finished).await {
        Ok(status) => (status.ok().and_then(|status| status.code()), false),
        Err(_) => (None, true),
    };
    let output = buffer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).text();
    CommandResult { exit_code, output, timed_out }
}

/// Kills a host command's whole process group.
fn kill_group(group: Option<i32>) {
    if let Some(group) = group.filter(|group| *group > 1) {
        // SAFETY: kill has no memory effects; a group that's gone is ESRCH.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// Kills a host command when Stop drops its future before it finished.
struct KillGroupOnDrop {
    group: Option<i32>,
    armed: bool,
}

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if self.armed {
            kill_group(self.group);
        }
    }
}

/// Runs `docker` and returns its standard output, or its error message.
async fn docker<I, S>(args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("docker").args(args).stdin(Stdio::null()).output().await.map_err(docker_error)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    let message = error.lines().find(|line| !line.trim().is_empty()).unwrap_or("docker failed").trim();
    Err(Error::Sandbox(message.trim_start_matches("Error response from daemon: ").to_string()))
}

fn docker_error(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        Error::Sandbox("Docker isn't installed: there's no `docker` command.".into())
    } else {
        Error::Sandbox(format!("Couldn't run docker: {error}"))
    }
}

/// Kills a command's whole process group inside its container.
async fn kill(container: &str, group_file: &str) {
    let script = format!("kill -KILL -$(cat {group_file}) 2>/dev/null; rm -f {group_file}");
    let _ = docker(["exec", container, "/bin/sh", "-c", &script]).await;
}

/// Kills the command when Stop drops its future before it finished.
struct KillOnDrop {
    container: String,
    group_file: String,
    armed: bool,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (container, group_file) = (self.container.clone(), self.group_file.clone());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { kill(&container, &group_file).await });
        }
    }
}

/// Copies a pipe into the buffer, and to `on_output` in whole characters.
async fn pump(
    pipe: Option<impl AsyncRead + Unpin>,
    buffer: &Mutex<OutputBuffer>,
    on_output: &(dyn Fn(&str) + Send + Sync),
) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = [0u8; 8192];
    // Bytes of a character split across reads, held for the next one.
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let count = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        buffer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).write(&chunk[..count]);
        pending.extend_from_slice(&chunk[..count]);
        let complete = complete_prefix(&pending);
        if complete > 0 {
            on_output(&String::from_utf8_lossy(&pending[..complete]));
            pending.drain(..complete);
        }
    }
    if !pending.is_empty() {
        on_output(&String::from_utf8_lossy(&pending));
    }
}

/// How many leading bytes end on a character boundary: an incomplete UTF-8
/// sequence at the end (at most three bytes) waits.
fn complete_prefix(bytes: &[u8]) -> usize {
    let tail = &bytes[bytes.len().saturating_sub(3)..];
    for (offset, &byte) in tail.iter().enumerate().rev() {
        if byte & 0b1100_0000 == 0b1000_0000 {
            continue; // a continuation byte
        }
        let from_end = tail.len() - offset;
        let length = if byte >= 0xF0 { 4 } else if byte >= 0xE0 { 3 } else if byte >= 0xC0 { 2 } else { 1 };
        return if length > from_end { bytes.len() - from_end } else { bytes.len() };
    }
    bytes.len()
}

/// Collects a command's output. Keeps the start and the end when it's too
/// long: errors tend to be at the end.
struct OutputBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: usize,
    limit: usize,
}

impl OutputBuffer {
    fn new(limit: usize) -> OutputBuffer {
        OutputBuffer { head: Vec::new(), tail: VecDeque::new(), dropped: 0, limit }
    }

    fn write(&mut self, data: &[u8]) {
        let room = (self.limit / 2).saturating_sub(self.head.len());
        let (head, rest) = data.split_at(room.min(data.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.limit / 2);
        self.tail.drain(..excess);
        self.dropped += excess;
    }

    fn text(&self) -> String {
        let head = String::from_utf8_lossy(&self.head);
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        let tail = String::from_utf8_lossy(&tail);
        if self.dropped > 0 { format!("{head}\n[… {} bytes …]\n{tail}", self.dropped) } else { format!("{head}{tail}") }
    }
}

// The shell tool

#[derive(Deserialize)]
struct ShellArguments {
    command: String,
    timeout_seconds: Option<i64>,
}

pub fn shell_spec(mode: ShellMode) -> (&'static str, Value) {
    let description = match mode {
        ShellMode::Sandbox => {
            "Run a shell command in this conversation's Linux sandbox and get its output and exit code. \
             The working directory is /work, where the conversation's folders are (see your instructions). \
             Files written under /work persist; everything else is disposable, since the container may be \
             restarted. There is no network access. Commands run with /bin/sh -lc; call bash explicitly for \
             bash features. Use it to list, read, search and edit files, and to run programs. Keep commands \
             non-interactive, and pass timeout_seconds for long ones."
        }
        ShellMode::Host => {
            "Run a shell command on the user's computer and get its output and exit code. It runs as the \
             user, with their programs and network access, starting in the conversation's first folder \
             (see your instructions), and the user approves each command before it runs. Changes are made \
             to their real files. Commands run with /bin/sh -c; call bash explicitly for bash features. \
             Use it to list, read, search and edit files, and to build and run programs. Keep commands \
             non-interactive, and pass timeout_seconds for long ones."
        }
        ShellMode::HostAuto => {
            "Run a shell command on the user's computer and get its output and exit code. It runs as the \
             user, with their programs and network access, starting in the conversation's first folder \
             (see your instructions), and right away: the user doesn't see it first. Changes are made to \
             their real files. Commands run with /bin/sh -c; call bash explicitly for bash features. Use \
             it to list, read, search and edit files, and to build and run programs. Keep commands \
             non-interactive, and pass timeout_seconds for long ones."
        }
    };
    (
        description,
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command line to run."},
                "timeout_seconds": {
                    "type": "integer", "minimum": 1, "maximum": 900,
                    "description": "Stop the command after this many seconds. Default 120.",
                },
            },
            "required": ["command"],
        }),
    )
}

pub async fn run_shell(
    sandbox: &Arc<Sandbox>,
    mode: ShellMode,
    arguments: &str,
    context: &ToolContext<'_>,
) -> Result<ToolOutput> {
    let arguments = decode::<ShellArguments>(SHELL, arguments)?;
    if arguments.command.trim().is_empty() {
        return Ok(ToolOutput::error("`command` is empty."));
    }
    let timeout = arguments.timeout_seconds.map_or(DEFAULT_TIMEOUT, |t| t.clamp(1, MAX_TIMEOUT as i64) as u64);
    let limit = Duration::from_secs(timeout);
    let result = match mode {
        ShellMode::Sandbox => {
            let mounts = plan(context.folders, &context.scratch);
            sandbox.run(&arguments.command, context.conversation_id, &mounts, limit, context.progress).await?
        }
        ShellMode::Host | ShellMode::HostAuto => {
            let directory = host_directory(context.folders, &context.scratch);
            run_on_host(&arguments.command, &directory, limit, context.progress).await?
        }
    };
    Ok(shell_output(&result, timeout))
}

/// Where host commands start: the first attached folder, or the
/// conversation's scratch folder when none is.
pub fn host_directory(folders: &[ConversationFolder], scratch: &Path) -> PathBuf {
    folders.first().map_or_else(|| scratch.to_path_buf(), |folder| PathBuf::from(&folder.path))
}

fn shell_output(result: &CommandResult, timeout: u64) -> ToolOutput {
    let status = if result.timed_out {
        format!("Timed out after {timeout} s; the command was stopped.")
    } else {
        format!("Exit code {}.", result.exit_code.map_or("unknown".into(), |code| code.to_string()))
    };
    let text = if result.output.is_empty() { "(no output)".into() } else { trimmed(&result.output) };
    ToolOutput { text: format!("{status}\n{text}"), is_error: result.timed_out }
}

/// Long output keeps its start and end; errors tend to be at the end.
fn trimmed(output: &str) -> String {
    let count = output.chars().count();
    if count <= HEAD_CHARACTERS + TAIL_CHARACTERS {
        return output.into();
    }
    let head = prefix(output, HEAD_CHARACTERS);
    let tail: String = output.chars().skip(count - TAIL_CHARACTERS).collect();
    format!("{head}\n[… {} characters …]\n{tail}", count - HEAD_CHARACTERS - TAIL_CHARACTERS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &str, read_only: bool) -> ConversationFolder {
        ConversationFolder { path: path.into(), read_only }
    }

    #[test]
    fn mount_plans() {
        let scratch = Path::new("/home/u/.config/kuri/scratch/x");
        assert_eq!(plan(&[], scratch)[0].guest_path, "/work");
        assert!(plan(&[], scratch)[0].is_scratch);
        let one = plan(&[folder("/a/project", true)], scratch);
        assert_eq!((one[0].guest_path.as_str(), one[0].read_only), ("/work", true));
        let several = plan(&[folder("/a/project", false), folder("/b/project", false), folder("/", false)], scratch);
        let guests: Vec<&str> = several.iter().map(|mount| mount.guest_path.as_str()).collect();
        assert_eq!(guests, vec!["/work/project", "/work/project-2", "/work/folder"]);
    }

    #[test]
    fn output_keeps_head_and_tail() {
        let mut buffer = OutputBuffer::new(10);
        buffer.write(b"abc");
        buffer.write(b"defghijklmnop");
        assert_eq!(buffer.text(), "abcde\n[… 6 bytes …]\nlmnop");
        let mut small = OutputBuffer::new(10);
        small.write(b"hi");
        assert_eq!(small.text(), "hi");
    }

    #[test]
    fn character_boundaries() {
        let e = "é".as_bytes(); // two bytes
        assert_eq!(complete_prefix(&[b'a', e[0]]), 1);
        assert_eq!(complete_prefix(&[b'a', e[0], e[1]]), 3);
        let euro = "€".as_bytes(); // three bytes
        assert_eq!(complete_prefix(&[euro[0], euro[1]]), 0);
        assert_eq!(complete_prefix(b"plain"), 5);
    }

    #[test]
    fn shell_results() {
        let done = CommandResult { exit_code: Some(0), output: String::new(), timed_out: false };
        assert_eq!(shell_output(&done, 120).text, "Exit code 0.\n(no output)");
        let stopped = CommandResult { exit_code: None, output: "x".into(), timed_out: true };
        let output = shell_output(&stopped, 5);
        assert!(output.is_error);
        assert_eq!(output.text, "Timed out after 5 s; the command was stopped.\nx");
        let long = "a".repeat(30_000);
        assert!(trimmed(&long).contains("[… 2000 characters …]"));
    }
}
