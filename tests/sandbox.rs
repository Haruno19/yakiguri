//! The sandbox on a real Docker daemon. Skipped when Docker doesn't answer.
//! Uses `KURI_TEST_IMAGE` (default `python:3-slim`), pulled if missing.

use kuri::events::Emitter;
use kuri::sandbox::{Mount, Sandbox, SandboxStatus, Settings, run_on_host};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

async fn sandbox() -> Option<Arc<Sandbox>> {
    let image = std::env::var("KURI_TEST_IMAGE").unwrap_or_else(|_| "docker.io/library/python:3-slim".into());
    let settings = Settings { image, cpus: 1, memory_mib: 256, idle_minutes: 1 };
    let sandbox = Arc::new(Sandbox::new(settings, Emitter::default()));
    match sandbox.refresh_status().await {
        SandboxStatus::Failed(reason) => {
            eprintln!("Skipped: {reason}");
            return None;
        }
        SandboxStatus::NotInstalled => sandbox.install().await.unwrap(),
        _ => {}
    }
    Some(sandbox)
}

fn folder() -> PathBuf {
    let path = std::env::temp_dir().join(format!("kuri-sandbox-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn mount(path: &Path, read_only: bool) -> Vec<Mount> {
    vec![Mount { host_path: path.to_string_lossy().into(), guest_path: "/work".into(), read_only, is_scratch: false }]
}

/// The container's processes, as the host sees them.
async fn processes(conversation: Uuid) -> String {
    let name = format!("kuri-{}", &conversation.to_string()[..13]);
    let output = tokio::process::Command::new("docker").args(["top", &name]).output().await.unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn runs_commands_in_a_container_of_the_conversation() {
    let Some(sandbox) = sandbox().await else { return };
    let conversation = Uuid::new_v4();
    let work = folder();
    let streamed = Mutex::new(String::new());
    let on_output = |text: &str| streamed.lock().unwrap().push_str(text);

    let result = sandbox
        .run("echo hello > note.txt; cat note.txt; pwd; echo oops >&2; exit 3", conversation, &mount(&work, false), Duration::from_secs(30), &on_output)
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(3));
    assert!(!result.timed_out);
    for line in ["hello", "/work", "oops"] {
        assert!(result.output.contains(line), "{}", result.output);
    }
    assert_eq!(*streamed.lock().unwrap(), result.output);
    assert!(sandbox.is_running(conversation));

    // Written as the user, so the file stays theirs.
    let metadata = std::fs::metadata(work.join("note.txt")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(metadata.uid(), unsafe { libc::getuid() });

    // No network.
    let offline = sandbox
        .run("python3 -c \"import socket; socket.create_connection(('1.1.1.1', 53), 2)\"", conversation, &mount(&work, false), Duration::from_secs(30), &|_| {})
        .await
        .unwrap();
    assert_ne!(offline.exit_code, Some(0));

    // A read-only mount restarts the container, and can't be written.
    let read_only = sandbox.run("touch blocked", conversation, &mount(&work, true), Duration::from_secs(30), &|_| {}).await.unwrap();
    assert_ne!(read_only.exit_code, Some(0));
    assert!(!work.join("blocked").exists());

    sandbox.stop(conversation).await;
    assert!(!sandbox.is_running(conversation));
    assert!(processes(conversation).await.is_empty());
    let _ = std::fs::remove_dir_all(work);
}

#[tokio::test]
async fn a_timeout_kills_the_whole_command() {
    let Some(sandbox) = sandbox().await else { return };
    let conversation = Uuid::new_v4();
    let work = folder();
    let result = sandbox
        .run("sleep 300 & sleep 301; echo never", conversation, &mount(&work, false), Duration::from_secs(2), &|_| {})
        .await
        .unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let left = processes(conversation).await;
    assert!(!left.contains("sleep 30"), "{left}");
    sandbox.stop(conversation).await;
    let _ = std::fs::remove_dir_all(work);
}

#[tokio::test]
async fn stopping_kills_the_running_command() {
    let Some(sandbox) = sandbox().await else { return };
    let conversation = Uuid::new_v4();
    let work = folder();
    let running = {
        let sandbox = sandbox.clone();
        let mounts = mount(&work, false);
        tokio::spawn(async move {
            sandbox.run("sleep 302", conversation, &mounts, Duration::from_secs(60), &|_| {}).await
        })
    };
    for _ in 0..100 {
        if processes(conversation).await.contains("sleep 302") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Stop drops the command's future, as a cancelled turn does.
    running.abort();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let left = processes(conversation).await;
    assert!(!left.contains("sleep 302"), "{left}");
    assert!(sandbox.is_running(conversation));
    sandbox.stop(conversation).await;
    let _ = std::fs::remove_dir_all(work);
}

// Host mode: no Docker needed.

/// Whether a process is still alive (a zombie waiting to be reaped isn't).
fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| stat.rsplit_once(") ").is_some_and(|(_, rest)| !rest.starts_with('Z')))
}

/// Waits up to two seconds for the background child recorded in `file` to go.
async fn gone(file: &Path) -> bool {
    let pid: i32 = std::fs::read_to_string(file).unwrap().trim().parse().unwrap();
    for _ in 0..40 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn host_commands_run_as_the_user_in_the_folder() {
    let work = folder();
    let streamed = Mutex::new(String::new());
    let on_output = |text: &str| streamed.lock().unwrap().push_str(text);
    let result = run_on_host("echo hello > note.txt; cat note.txt; pwd; echo \"$HOME\"; echo oops >&2; exit 3", &work, Duration::from_secs(30), &on_output)
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(3));
    assert!(!result.timed_out);
    let home = std::env::var("HOME").unwrap();
    for line in ["hello", work.to_str().unwrap(), &home, "oops"] {
        assert!(result.output.contains(line), "{}", result.output);
    }
    assert_eq!(*streamed.lock().unwrap(), result.output);
    assert!(work.join("note.txt").exists());
    std::fs::remove_dir_all(&work).unwrap();
}

#[tokio::test]
async fn a_timeout_kills_the_whole_host_command() {
    let work = folder();
    let result = run_on_host("sleep 30 & echo $! > child; wait", &work, Duration::from_secs(1), &|_| {}).await.unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
    assert!(gone(&work.join("child")).await, "the background sleep outlived the timeout");
    std::fs::remove_dir_all(&work).unwrap();
}

#[tokio::test]
async fn stopping_kills_the_running_host_command() {
    let work = folder();
    let run = run_on_host("sleep 30 & echo $! > child; wait", &work, Duration::from_secs(60), &|_| {});
    // Stop drops the turn's future, and the command with it.
    tokio::select! {
        _ = run => panic!("the command finished"),
        _ = async {
            while !work.join("child").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        } => {}
    }
    assert!(gone(&work.join("child")).await, "the background sleep outlived Stop");
    std::fs::remove_dir_all(&work).unwrap();
}
