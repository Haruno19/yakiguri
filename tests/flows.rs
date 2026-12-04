//! The code references in docs/flows.html point at real lines: every step
//! names the line that does it ('path:line: code'), and that line still
//! holds the code. When code moves, `python3 docs/sync-flow-refs.py`
//! updates the line numbers.

use std::collections::{HashMap, HashSet};
use std::path::Path;

const FIX: &str = "run `python3 docs/sync-flow-refs.py`, or fix the reference by hand";

fn page() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/flows.html")).unwrap()
}

/// The text of a quoted string starting at `start` (just after its opening
/// quote), with escapes kept, and where it ends; `None` if it doesn't close.
fn quoted(text: &str, start: usize, quote: char) -> Option<(&str, usize)> {
    let mut escaped = false;
    for (offset, character) in text[start..].char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            c if c == quote => return Some((&text[start..start + offset], start + offset + 1)),
            _ => {}
        }
    }
    None
}

fn unescape(text: &str) -> String {
    let mut result = String::new();
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        result.push(if character == '\\' { characters.next().unwrap_or('\\') } else { character });
    }
    result
}

/// Every `'path.rs:line: code'` in the page.
fn references(page: &str) -> Vec<(String, usize, String)> {
    let mut found = Vec::new();
    for (index, _) in page.match_indices('\'') {
        let rest = &page[index + 1..];
        let path_length = rest.find(|c: char| !(c.is_ascii_alphanumeric() || "_/.".contains(c))).unwrap_or(0);
        let path = &rest[..path_length];
        let Some(after) = rest[path_length..].strip_prefix(':') else { continue };
        let digits = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
        if !path.ends_with(".rs") || digits == 0 || !after[digits..].starts_with(": ") {
            continue;
        }
        let code_start = index + 1 + path_length + 1 + digits + 2;
        let Some((code, _)) = quoted(page, code_start, '\'') else { continue };
        found.push((path.to_string(), after[..digits].parse().unwrap(), unescape(code)));
    }
    found
}

#[test]
fn every_reference_holds_its_code() {
    let page = page();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut problems = Vec::new();
    let references = references(&page);
    for (path, line, code) in &references {
        let lines = files.entry(path.clone()).or_insert_with(|| {
            std::fs::read_to_string(root.join(path)).ok().map(|text| text.lines().map(String::from).collect())
        });
        let Some(lines) = lines else {
            problems.push(format!("{path}: no such file"));
            continue;
        };
        if lines.get(line - 1).is_some_and(|text| text.contains(code.as_str())) {
            continue;
        }
        let actual: Vec<String> =
            lines.iter().enumerate().filter(|(_, text)| text.contains(code.as_str())).map(|(i, _)| (i + 1).to_string()).collect();
        problems.push(if actual.is_empty() {
            format!("{path}:{line}: “{code}” is gone; fix the reference by hand")
        } else {
            format!("{path}:{line}: “{code}” is now at line {}; {FIX}", actual.join(", "))
        });
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    assert!(references.len() > 100, "only {} references found", references.len());
}

/// The flows are data in the page's script: one stray quote or a lost
/// brace and no diagram draws, while every reference above still reads.
#[test]
fn page_script_parses() {
    let page = page();
    let start = page.find("<script>").unwrap() + "<script>".len();
    let end = start + page[start..].find("</script>").unwrap();
    let file = std::env::temp_dir().join(format!("kuri-flows-{}.js", std::process::id()));
    std::fs::write(&file, &page[start..end]).unwrap();
    let checked = std::process::Command::new("node").arg("--check").arg(&file).output();
    let _ = std::fs::remove_file(&file);
    match checked {
        Err(_) => eprintln!("node isn't installed: the page's script wasn't checked"),
        Ok(output) => {
            let first_line = page[..start].lines().count();
            assert!(
                output.status.success(),
                "docs/flows.html's script (from line {first_line}) doesn't parse:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn every_step_inside_yakiguri_has_a_reference() {
    let page = page();
    let is_id = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_lowercase());

    // Participants: `id: ["Label", "module", "kind"],`
    let mut kinds: HashMap<&str, &str> = HashMap::new();
    for line in page.lines() {
        let Some((id, rest)) = line.trim().split_once(':') else { continue };
        let Some(fields) = rest.trim().strip_prefix('[').and_then(|rest| rest.strip_suffix("],")) else { continue };
        // The module may hold commas; the kind is last.
        if let Some((_, kind)) = fields.rsplit_once(", ")
            && is_id(id)
            && let Some(kind) = kind.strip_prefix('"').and_then(|kind| kind.strip_suffix('"'))
        {
            kinds.insert(id, kind);
        }
    }
    assert_eq!(kinds.get("engine"), Some(&"agent"));
    let outside: HashSet<&str> = ["actor", "external"].into();

    // Steps: `["from", "to", "label"(, "type")?(, 'reference')?]`, in
    // FLOWS: some participants look like steps.
    let flows = page.find("const FLOWS").unwrap();
    let mut steps = 0;
    let mut problems = Vec::new();
    for (index, _) in page.match_indices("[\"").filter(|(index, _)| *index > flows) {
        let Some((from, after_from)) = quoted(&page, index + 2, '"') else { continue };
        let Some(rest) = page[after_from..].strip_prefix(", \"") else { continue };
        let to_start = page.len() - rest.len();
        let Some((to, after_to)) = quoted(&page, to_start, '"') else { continue };
        let Some(rest) = page[after_to..].strip_prefix(", \"") else { continue };
        if !is_id(from) || !is_id(to) {
            continue;
        }
        let Some((_, mut position)) = quoted(&page, page.len() - rest.len(), '"') else { continue };
        if let Some(kind) = page[position..].strip_prefix(", \"")
            && kind.len() > 2
            && kind.as_bytes()[0].is_ascii_lowercase()
            && kind.as_bytes()[1] == b'"'
        {
            position += 5;
        }
        let reference = page[position..].strip_prefix(", '").and_then(|_| quoted(&page, position + 3, '\''));
        if let Some((_, end)) = reference {
            position = end;
        }
        // Participant lists start the same way, but go on.
        if !page[position..].starts_with(']') {
            continue;
        }
        steps += 1;
        if reference.is_some() {
            continue;
        }
        if outside.contains(kinds.get(from).unwrap_or(&"")) && outside.contains(kinds.get(to).unwrap_or(&"")) {
            continue;
        }
        let shown: String = page[index..].chars().take(120).collect();
        problems.push(format!("step {from} → {to} has no code reference: {shown}"));
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    assert!(steps > 100, "only {steps} steps found");
}
