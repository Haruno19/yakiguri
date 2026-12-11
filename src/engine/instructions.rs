//! The instructions (system prompt) for a request.

use crate::core::{format_date, now};
use crate::sandbox::{DEFAULT_IMAGE, IMAGE_CONTENTS, Mount, SHELL, ShellMode};
use crate::store::{Conversation, ConversationFolder, Memory};

const INTRO: &str = "You are Kuri, an assistant running on the user's computer. Be direct and concise.";

/// Guidance for built-in tools, included only when the tool is available.
const TOOL_GUIDANCE: [(&str, &str); 2] = [
    ("clarify", "Ask with `clarify` only when an ambiguity would change the result and you can't resolve it yourself."),
    ("tasklist", "For work with three or more steps, keep a plan with `tasklist` and update it as you go."),
];

pub fn build(
    conversation: &Conversation,
    folders: &[ConversationFolder],
    mounts: &[Mount],
    mode: ShellMode,
    image: &str,
    memories: &[Memory],
    tools: &[String],
) -> String {
    let has = |name: &str| tools.iter().any(|tool| tool == name);
    let mut sections = Vec::new();

    match &conversation.system_prompt {
        Some(custom) => sections.push(custom.clone()),
        None => {
            let guidance = TOOL_GUIDANCE.iter().filter(|(tool, _)| has(tool)).map(|(_, text)| *text);
            sections.push(std::iter::once(INTRO).chain(guidance).collect::<Vec<_>>().join(" "));
        }
    }

    sections.push(format!("Today is {}.", format_date(now(), "%A, %B %-d, %Y")));

    if has(SHELL) && mode.is_host() {
        sections.push(host_workspace(mounts, mode == ShellMode::HostAuto));
    } else if has(SHELL) {
        sections.push(workspace(mounts, image));
    } else if !folders.is_empty() {
        let list: Vec<String> = folders
            .iter()
            .map(|folder| format!("- {}{}", folder.path, if folder.read_only { " (read-only)" } else { "" }))
            .collect();
        sections.push(format!(
            "Folders attached to this conversation (you can't open them: the sandbox isn't set up yet):\n{}",
            list.join("\n")
        ));
    }

    if has("memory") || !memories.is_empty() {
        let list = if memories.is_empty() {
            "(empty)".to_string()
        } else {
            memories.iter().map(|memory| format!("{}: {}", memory.handle(), memory.content)).collect::<Vec<_>>().join("\n")
        };
        let how = if has("memory") { " Change it with the `memory` tool, referring to entries by id." } else { "" };
        sections.push(format!(
            "What you remember about the user, from earlier conversations.{how}\n<user_memory>\n{list}\n</user_memory>"
        ));
    }

    sections.join("\n\n")
}

/// Where things are inside the sandbox, for the `shell` tool.
fn workspace(mounts: &[Mount], image: &str) -> String {
    let mut intro =
        String::from("Your `shell` tool runs commands in a Linux sandbox with no network access, starting in /work.");
    if image == DEFAULT_IMAGE {
        intro += &format!(" It has {IMAGE_CONTENTS}; nothing else can be installed.");
    }
    if let [scratch] = mounts
        && scratch.is_scratch {
            return intro
                + " /work is a scratch folder for this conversation: the user hasn't attached a folder of theirs. \
                   Files you create there persist, and the user can open them.";
        }
    let list: Vec<String> = mounts
        .iter()
        .map(|mount| {
            let read_only = if mount.read_only { " (read-only)" } else { "" };
            format!("- {} is {} on the user's computer{read_only}", mount.guest_path, mount.host_path)
        })
        .collect();
    intro + " The user's folders are mounted there, and changes you make are made to their files:\n" + &list.join("\n")
}

/// Where things are on the user's computer, for the `shell` tool in host
/// mode. The mounts' host paths are the folders as they really are.
fn host_workspace(mounts: &[Mount], auto: bool) -> String {
    let start = mounts.first().map_or("", |mount| mount.host_path.as_str());
    let approval = if auto {
        "Commands run right away: the user doesn't see them first."
    } else {
        "The user approves each command before it runs."
    };
    let intro = format!(
        "Your `shell` tool runs commands on the user's computer, as the user, with their programs and network \
         access, starting in {start}. {approval} Changes are made to their real files and can't be undone, so \
         prefer commands that are safe to repeat."
    );
    if let [scratch] = mounts
        && scratch.is_scratch
    {
        return intro
            + &format!(
                " {start} is a scratch folder for this conversation: the user hasn't attached a folder of theirs. \
                 Files you create there persist, and the user can open them."
            );
    }
    let list: Vec<String> = mounts
        .iter()
        .map(|mount| {
            let read_only = if mount.read_only { " (read-only: don't change anything in it)" } else { "" };
            format!("- {}{read_only}", mount.host_path)
        })
        .collect();
    intro + " The folders the user attached to this conversation:\n" + &list.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::plan;
    use crate::store::MemorySource;
    use std::path::Path;

    #[test]
    fn sections() {
        let conversation = Conversation::new(None);
        let folders = [ConversationFolder { path: "/home/u/notes".into(), read_only: true }];
        let mounts = plan(&folders, Path::new("/scratch"));
        let memory = Memory { number: 3, id: uuid::Uuid::new_v4(), content: "Likes tea".into(), source: MemorySource::User, created_at: 0.0 };
        let tools: Vec<String> = ["clarify", "memory", "shell"].map(String::from).to_vec();

        let text = build(&conversation, &folders, &mounts, ShellMode::Sandbox, DEFAULT_IMAGE, &[memory], &tools);
        assert!(text.starts_with(&format!("{INTRO} {}", TOOL_GUIDANCE[0].1)));
        assert!(text.contains("Today is "));
        assert!(text.contains("pandoc"));
        assert!(text.contains("- /work is /home/u/notes on the user's computer (read-only)"));
        assert!(text.contains("<user_memory>\nm3: Likes tea\n</user_memory>"));

        let plain = build(&conversation, &folders, &mounts, ShellMode::Sandbox, "other", &[], &[]);
        assert!(plain.contains("you can't open them"));
        assert!(!plain.contains("user_memory"));

        let host = build(&conversation, &folders, &mounts, ShellMode::Host, DEFAULT_IMAGE, &[], &tools);
        assert!(host.contains("on the user's computer, as the user, with their programs and network access, starting in /home/u/notes."));
        assert!(host.contains("- /home/u/notes (read-only: don't change anything in it)"));
        assert!(host.contains("The user approves each command"));
        assert!(!host.contains("/work") && !host.contains("pandoc"));
        let auto = build(&conversation, &folders, &mounts, ShellMode::HostAuto, DEFAULT_IMAGE, &[], &tools);
        assert!(auto.contains("Commands run right away") && !auto.contains("approves"));
        let scratch = build(&conversation, &[], &plan(&[], Path::new("/scratch")), ShellMode::Host, DEFAULT_IMAGE, &[], &tools);
        assert!(scratch.contains("starting in /scratch. ") && scratch.contains("/scratch is a scratch folder"));
    }
}
