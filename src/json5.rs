//! JSON5 for `config.json`, as Kuri reads it with Foundation's JSON5 support:
//! comments, unquoted keys, single-quoted strings, trailing commas and a
//! leading `+` are turned into plain JSON for `serde_json`. Line breaks are
//! kept, so serde's line numbers still point into the file.

/// Rewrites a JSON5 document as JSON. Anything it doesn't recognize is
/// copied as is, for `serde_json` to report.
pub fn to_json(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                if chars[i] == '\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i += 2;
            continue;
        }

        match c {
            // A comma just before `}` or `]` was a trailing one. Comments
            // aren't copied, so only whitespace can be in between.
            '}' | ']' => {
                if let Some(comma) = out.trim_end().strip_suffix(',').map(str::len) {
                    out.remove(comma);
                }
                out.push(c);
                i += 1;
            }
            '"' | '\'' => i = string(&chars, i, &mut out),
            '+' => i += 1,
            c if c.is_alphabetic() || c == '_' || c == '$' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if matches!(word.as_str(), "true" | "false" | "null") {
                    out.push_str(&word);
                } else {
                    out.push('"');
                    out.push_str(&word);
                    out.push('"');
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Copies a string starting at `start` as a double-quoted JSON string and
/// returns the index after it.
fn string(chars: &[char], start: usize, out: &mut String) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    out.push('"');
    while i < chars.len() && chars[i] != quote {
        match chars[i] {
            '\\' => match chars.get(i + 1) {
                // A line continuation.
                Some('\n') => i += 2,
                Some('\'') => {
                    out.push('\'');
                    i += 2;
                }
                Some(&next) => {
                    out.push('\\');
                    out.push(next);
                    i += 2;
                }
                None => i += 1,
            },
            '"' => {
                out.push_str("\\\"");
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out.push('"');
    i + 1
}

#[cfg(test)]
mod tests {
    use super::to_json;
    use serde_json::{Value, json};

    fn parse(source: &str) -> Value {
        serde_json::from_str(&to_json(source)).unwrap_or_else(|error| panic!("{error}: {}", to_json(source)))
    }

    #[test]
    fn reads_json5() {
        let source = r#"
            // A comment
            {
              defaultModel: "local/default", /* block
              comment */ 'single': 'it\'s "quoted"',
              list: [1, +2, "a//b", "c/*d*/",],
              nested: { yes: true, no: false, none: null, },
            }
        "#;
        assert_eq!(
            parse(source),
            json!({
                "defaultModel": "local/default",
                "single": "it's \"quoted\"",
                "list": [1, 2, "a//b", "c/*d*/"],
                "nested": {"yes": true, "no": false, "none": null},
            })
        );
    }

    #[test]
    fn plain_json_is_unchanged() {
        let source = r#"{"a": [1, 2.5, -3], "b": "x\ny\"z"}"#;
        assert_eq!(to_json(source), source);
    }

    #[test]
    fn keeps_line_numbers() {
        let source = "{\n  // one\n  /* two\n three */\n  a: oops\n}";
        let error = serde_json::from_str::<Value>(&to_json(source).replace("\"oops\"", "oops")).unwrap_err();
        assert_eq!(error.line(), 5);
    }
}
