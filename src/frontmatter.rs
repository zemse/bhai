//! A small hand-written parser for the YAML frontmatter of skill and agent files. Only
//! top-level scalars and lists are read; everything else is ignored.

/// Split `text` into its frontmatter lines and body. `None` without a closed `---` block.
pub fn split(text: &str) -> Option<(Vec<&str>, &str)> {
    let rest = text.strip_prefix("---")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let mut front = Vec::new();
    let mut offset = text.len() - rest.len();
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        if line.trim_end() == "---" {
            return Some((front, text[offset..].trim_start_matches(['\n', '\r'])));
        }
        front.push(line.trim_end_matches(['\n', '\r']));
    }
    None
}

/// A top-level key's value: plain, quoted, a `|`/`>` block, or continued on indented lines.
pub fn value(lines: &[&str], key: &str) -> Option<String> {
    let (first, more) = entry(lines, key)?;
    if first.starts_with(['|', '>']) {
        let separator = if first.starts_with('|') { "\n" } else { " " };
        let lines: Vec<&str> = more.into_iter().filter(|l| !l.is_empty()).collect();
        return Some(lines.join(separator));
    }
    if let Some(quoted) = unquote(first) {
        return Some(quoted);
    }
    let mut words = vec![first];
    words.extend(more.into_iter().filter(|l| !l.is_empty()));
    Some(words.join(" ").trim().to_string())
}

/// A top-level list: `a, b`, `[a, b]` or `- a` items on the following lines.
pub fn list(lines: &[&str], key: &str) -> Option<Vec<String>> {
    let (first, more) = entry(lines, key)?;
    let items: Vec<String> = if first.is_empty() {
        more.iter()
            .filter_map(|l| l.strip_prefix('-'))
            .map(item)
            .collect()
    } else {
        let inner = first
            .strip_prefix('[')
            .and_then(|f| f.strip_suffix(']'))
            .unwrap_or(first);
        inner.split(',').map(item).collect()
    };
    Some(items.into_iter().filter(|i| !i.is_empty()).collect())
}

/// A top-level list of mappings: the lines of each `- key: value` block, dedented to
/// the first item key so `value` and `list` read them as their own frontmatter.
pub fn items<'a>(lines: &[&'a str], key: &str) -> Option<Vec<Vec<&'a str>>> {
    let index = position(lines, key)?;
    let mut blocks: Vec<Vec<&'a str>> = Vec::new();
    let mut indent = 0;
    for line in &lines[index + 1..] {
        if line.trim().is_empty() {
            if let Some(block) = blocks.last_mut() {
                block.push("");
            }
            continue;
        }
        let trimmed = line.trim_start();
        let dash = line.len() - trimmed.len();
        if trimmed.starts_with("- ") && (blocks.is_empty() || dash < indent) {
            let rest = trimmed[1..].trim_start();
            indent = line.len() - rest.len();
            blocks.push(vec![rest]);
        } else if line.starts_with([' ', '\t']) {
            let Some(block) = blocks.last_mut() else {
                continue;
            };
            let cut = indent.min(line.len() - trimmed.len());
            block.push(&line[cut..]);
        } else {
            break;
        }
    }
    Some(blocks)
}

/// A top-level key's nested block of mappings, lists and scalars, as JSON: what a
/// `hooks:` block holds. A flow value such as `{...}` is read as JSON. `None` without
/// the key.
pub fn tree(lines: &[&str], key: &str) -> Option<serde_json::Value> {
    let (first, _) = entry(lines, key)?;
    if !first.is_empty() {
        return Some(scalar(first));
    }
    let index = position(lines, key)?;
    let mut block: Vec<(usize, &str)> = lines[index + 1..]
        .iter()
        .take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t', '-']))
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| (line.len() - line.trim_start().len(), line.trim()))
        .collect();
    let mut at = 0;
    Some(node(&mut block, &mut at))
}

fn is_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

/// The node starting at `at`: a list where it starts with `- `, a mapping otherwise.
fn node(block: &mut [(usize, &str)], at: &mut usize) -> serde_json::Value {
    let Some(&(indent, text)) = block.get(*at) else {
        return serde_json::Value::Null;
    };
    if is_item(text) {
        let mut items = Vec::new();
        while let Some(&(i, text)) = block.get(*at)
            && i == indent
            && is_item(text)
        {
            let rest = text[1..].trim_start();
            if rest.is_empty() {
                *at += 1;
                items.push(nested(block, at, indent));
            } else if rest.contains(": ") || rest.ends_with(':') {
                // `- key: value` opens a mapping whose other keys line up with this one.
                block[*at] = (indent + text.len() - rest.len(), rest);
                items.push(node(block, at));
            } else {
                *at += 1;
                items.push(scalar(rest));
            }
        }
        return serde_json::Value::Array(items);
    }
    let mut map = serde_json::Map::new();
    while let Some(&(i, text)) = block.get(*at)
        && i == indent
        && !is_item(text)
    {
        *at += 1;
        let (key, value) = match text.split_once(": ") {
            Some((key, value)) => (key, value.trim()),
            None => (text.strip_suffix(':').unwrap_or(text), ""),
        };
        let key = unquote(key.trim()).unwrap_or_else(|| key.trim().to_string());
        let value = match value {
            "" => nested(block, at, indent),
            "|" | "|-" | ">" | ">-" => {
                let mut lines = Vec::new();
                while let Some(&(i, line)) = block.get(*at)
                    && i > indent
                {
                    lines.push(line);
                    *at += 1;
                }
                let separator = if value.starts_with('|') { "\n" } else { " " };
                serde_json::Value::String(lines.join(separator))
            }
            value => scalar(value),
        };
        map.insert(key, value);
    }
    serde_json::Value::Object(map)
}

/// What sits under a key or a bare `-` at `indent`: a deeper block, or a list flush with
/// the key, as YAML allows.
fn nested(block: &mut [(usize, &str)], at: &mut usize, indent: usize) -> serde_json::Value {
    match block.get(*at) {
        Some(&(i, text)) if i > indent || (i == indent && is_item(text)) => node(block, at),
        _ => serde_json::Value::Null,
    }
}

fn scalar(text: &str) -> serde_json::Value {
    if let Some(text) = unquote(text) {
        return text.into();
    }
    if text.starts_with(['[', '{'])
        && let Ok(value) = serde_json::from_str(text)
    {
        return value;
    }
    if let Some(inner) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        return inner
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(scalar)
            .collect();
    }
    match text {
        "true" => true.into(),
        "false" => false.into(),
        "null" | "~" => serde_json::Value::Null,
        _ => text
            .parse::<i64>()
            .map_or_else(|_| text.into(), serde_json::Value::from),
    }
}

/// One list item, unquoted.
fn item(text: &str) -> String {
    let text = text.trim();
    unquote(text).unwrap_or_else(|| text.to_string())
}

/// The inline value after `key:` and the trimmed indented lines that follow it.
fn entry<'a>(lines: &[&'a str], key: &str) -> Option<(&'a str, Vec<&'a str>)> {
    let index = position(lines, key)?;
    let first = lines[index][key.len()..].trim_start()[1..].trim();
    let more = lines[index + 1..]
        .iter()
        .take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t', '-']))
        .map(|line| line.trim())
        .collect();
    Some((first, more))
}

/// The line `key:` is on.
fn position(lines: &[&str], key: &str) -> Option<usize> {
    lines.iter().position(|line| {
        line.strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with(':'))
    })
}

/// The contents of a `"..."` or `'...'` scalar on one line.
fn unquote(value: &str) -> Option<String> {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        return Some(inner.replace("\\\"", "\"").replace("\\\\", "\\"));
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return Some(value[1..value.len() - 1].replace("''", "'"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists(text: &str, key: &str) -> Option<Vec<String>> {
        let (front, _) = split(text)?;
        list(&front, key)
    }

    #[test]
    fn lists_inline_flow_and_block() {
        let text = "---\ntools: Read, Write ,Bash\nskills: [\"ios*\", '!swift']\nmcp:\n  - tavily\n  - \"x__*\"\nempty:\nother: 1\n---\nbody";
        assert_eq!(lists(text, "tools").unwrap(), ["Read", "Write", "Bash"]);
        assert_eq!(lists(text, "skills").unwrap(), ["ios*", "!swift"]);
        assert_eq!(lists(text, "mcp").unwrap(), ["tavily", "x__*"]);
        assert_eq!(lists(text, "empty").unwrap(), Vec::<String>::new());
        assert_eq!(lists(text, "missing"), None);
        assert_eq!(split(text).unwrap().1, "body");
        let flush = "---\nskills:\n- '!*'\n- pdf\nname: x\n---\n";
        assert_eq!(lists(flush, "skills").unwrap(), ["!*", "pdf"]);
    }

    #[test]
    fn items_split_a_list_of_mappings() {
        let text = "---\nname: w\nsteps:\n  - id: a\n    prompt: |\n      one\n      two\n  \
- id: b\n    needs:\n      - a\n    prompt: three\nbudget_tokens: 10\n---\nbody";
        let (front, body) = split(text).unwrap();
        let steps = items(&front, "steps").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(value(&steps[0], "id").unwrap(), "a");
        assert_eq!(value(&steps[0], "prompt").unwrap(), "one\ntwo");
        assert_eq!(list(&steps[1], "needs").unwrap(), ["a"]);
        assert_eq!(value(&steps[1], "prompt").unwrap(), "three");
        assert_eq!(value(&front, "budget_tokens").unwrap(), "10");
        assert_eq!(body, "body");
        assert!(items(&front, "missing").is_none());
    }

    #[test]
    fn tree_reads_nested_blocks_as_json() {
        let text = "---\nname: a\nhooks:\n  PreToolUse:\n    - matcher: \"Bash\"\n      hooks:\n      \
- type: command\n        command: ./check.sh\n        timeout: 5\n  # a comment\n  Stop:\n    -\n      \
hooks: [{\"type\": \"command\", \"command\": \"x\"}]\ntools: [Read, Bash]\nflow: {\"a\": 1}\n---\n";
        let (front, _) = split(text).unwrap();
        assert_eq!(
            tree(&front, "hooks").unwrap(),
            serde_json::json!({
                "PreToolUse": [{"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "./check.sh", "timeout": 5}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "x"}]}],
            })
        );
        assert_eq!(
            tree(&front, "tools").unwrap(),
            serde_json::json!(["Read", "Bash"])
        );
        assert_eq!(tree(&front, "flow").unwrap(), serde_json::json!({"a": 1}));
        assert!(tree(&front, "missing").is_none());
        let block = "---\nx:\n  run: |\n    one\n    two\n  ok: true\n---\n";
        let (front, _) = split(block).unwrap();
        assert_eq!(
            tree(&front, "x").unwrap(),
            serde_json::json!({"run": "one\ntwo", "ok": true})
        );
    }
}
