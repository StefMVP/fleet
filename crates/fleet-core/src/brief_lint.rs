//! Pure-Rust worker brief linter matching `agent-tool brief-lint`.
//!
//! Runs natively inside `fleet spawn --task-file` so brief hygiene is enforced identically
//! across Antigravity, Claude Code, Codex, and every other agent client without shell wrappers.

use std::collections::BTreeSet;
use std::fmt;

/// One failing brief-lint rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefLintIssue {
    pub rule: &'static str,
    pub message: String,
}

impl fmt::Display for BriefLintIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.rule, self.message)
    }
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_terminal_pre_forbidden(b: u8) -> bool {
    is_word_char(b) || matches!(b, b'/' | b'.' | b'-')
}

fn is_terminal_post_forbidden(b: u8) -> bool {
    is_word_char(b) || b == b'-'
}

fn is_terminal_token(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    bytes.len() == 4
        && bytes[0] == b't'
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        && bytes[1..].iter().any(u8::is_ascii_digit)
}

/// Extracts all terminal IDs (`t[0-9a-z]{3}` containing at least one digit, optional `agent:` prefix).
#[must_use]
pub fn find_terminal_ids(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut found = BTreeSet::new();
    let mut i = 0;

    while i + 4 <= len {
        // Optional `agent:` prefix.
        let (tok_start, pre_idx) = if i + 10 <= len && &bytes[i..i + 6] == b"agent:" {
            (i + 6, i)
        } else {
            (i, i)
        };

        if tok_start + 4 <= len {
            let pre_ok = pre_idx == 0 || !is_terminal_pre_forbidden(bytes[pre_idx - 1]);
            let post_ok = tok_start + 4 == len || !is_terminal_post_forbidden(bytes[tok_start + 4]);
            if pre_ok
                && post_ok
                && let Ok(candidate) = std::str::from_utf8(&bytes[tok_start..tok_start + 4])
                && is_terminal_token(candidate)
            {
                found.insert(candidate.to_owned());
                i = tok_start + 4;
                continue;
            }
        }
        i += 1;
    }

    found
}

fn strip_list_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
    {
        return rest.trim_start();
    }
    trimmed
}

fn strip_surrounding_md(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        let mut changed = false;
        for delim in ["**", "__", "`", "*"] {
            if let Some(inner) = trimmed
                .strip_prefix(delim)
                .and_then(|rest| rest.strip_suffix(delim))
            {
                s = inner;
                changed = true;
                break;
            }
        }
        if !changed {
            return trimmed;
        }
    }
}

fn match_field_header<'a>(line: &'a str, names: &[&str]) -> Option<&'a str> {
    let mut s = strip_list_prefix(line);
    let mut open_delims: Vec<&'static str> = Vec::new();
    loop {
        let mut matched = false;
        for delim in ["**", "__", "`", "*"] {
            if let Some(rest) = s.strip_prefix(delim) {
                open_delims.push(delim);
                s = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }

    let lower = s.to_ascii_lowercase();
    for name in names {
        if let Some(after_name) = lower.strip_prefix(name) {
            let offset = s.len() - after_name.len();
            let mut rest = &s[offset..];
            let mut remaining = open_delims.clone();

            // Close any delimiters immediately before `:` (e.g. `**report file**: val`).
            while let Some(&delim) = remaining.last() {
                if let Some(after_delim) = rest.strip_prefix(delim) {
                    rest = after_delim;
                    remaining.pop();
                } else {
                    break;
                }
            }

            let Some(mut after_colon) = rest.trim_start().strip_prefix(':') else {
                continue;
            };

            // Close any delimiters immediately after `:` (e.g. `**report file:** val`).
            while let Some(&delim) = remaining.last() {
                if let Some(after_delim) = after_colon.strip_prefix(delim) {
                    after_colon = after_delim;
                    remaining.pop();
                } else {
                    break;
                }
            }

            // Close any remaining delimiters wrapping the entire line (e.g. `**report file: val**`).
            if !remaining.is_empty() {
                let mut tail = after_colon.trim_end();
                while let Some(&delim) = remaining.last() {
                    if let Some(before_delim) = tail.strip_suffix(delim) {
                        tail = before_delim;
                        remaining.pop();
                    } else {
                        break;
                    }
                }
                after_colon = tail;
            }

            if !remaining.is_empty() {
                continue;
            }

            return Some(strip_surrounding_md(after_colon));
        }
    }
    None
}

fn match_markdown_heading(line: &str, names: &[&str]) -> bool {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('#') {
        return false;
    }
    let rest = strip_surrounding_md(trimmed.trim_start_matches('#').trim_start());
    let lower = rest.to_ascii_lowercase();
    names.iter().any(|name| {
        if let Some(after) = lower.strip_prefix(name) {
            after.is_empty() || !is_word_char(after.as_bytes()[0])
        } else {
            false
        }
    })
}

fn is_list_item_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && trimmed.as_bytes().get(digits) == Some(&b'.')
}

/// Extracts the value of a `name: ...` line, a `## name` section, or a list under `name:`.
fn extract_field(text: &str, names: &[&str]) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();

    // 1. Inline `name: value`
    for line in &lines {
        if let Some(val) = match_field_header(line, names)
            && !val.is_empty()
        {
            return Some(val.to_owned());
        }
    }

    // 2. Markdown heading `## name`
    for (idx, line) in lines.iter().enumerate() {
        if match_markdown_heading(line, names) {
            let mut body = Vec::new();
            for next in &lines[idx + 1..] {
                if next.trim_start().starts_with('#') {
                    break;
                }
                body.push(*next);
            }
            let joined = body.join("\n");
            if !joined.trim().is_empty() {
                return Some(joined);
            }
        }
    }

    // 3. Multi-line `name:` followed by list items (`- ...`, `* ...`, or `1. ...`)
    for (idx, line) in lines.iter().enumerate() {
        if let Some(val) = match_field_header(line, names)
            && val.is_empty()
        {
            let mut items = Vec::new();
            for next in &lines[idx + 1..] {
                if is_list_item_line(next) {
                    items.push(*next);
                } else {
                    break;
                }
            }
            if !items.is_empty() {
                return Some(items.join("\n"));
            }
        }
    }

    None
}

fn has_input_path_or_url(body: &str) -> bool {
    let prefixes = ["/home/", "~/", "/mnt/", "http://", "https://"];
    let bytes = body.as_bytes();
    for (idx, _) in body.char_indices() {
        let prev_ok = idx == 0
            || bytes[idx - 1].is_ascii_whitespace()
            || matches!(bytes[idx - 1], b'`' | b'(');
        if !prev_ok {
            continue;
        }
        let rest = &body[idx..];
        for p in prefixes {
            if let Some(after) = rest.strip_prefix(p)
                && after.chars().next().is_some_and(|c| !c.is_whitespace())
            {
                return true;
            }
        }
    }
    false
}

fn has_report_file_path(report: &str) -> bool {
    let bytes = report.as_bytes();
    let len = bytes.len();
    let extensions = [".md", ".html", ".json", ".txt"];

    for i in 0..len {
        let start_len = if bytes[i] == b'/' {
            1
        } else if i + 1 < len && bytes[i] == b'~' && bytes[i + 1] == b'/' {
            2
        } else {
            continue;
        };
        let prev_ok = i == 0
            || !(is_word_char(bytes[i - 1]) || matches!(bytes[i - 1], b'.' | b'~' | b'/' | b'-'));
        if !prev_ok {
            continue;
        }
        let mut end = i + start_len;
        while end < len
            && (is_word_char(bytes[end]) || matches!(bytes[end], b'.' | b'/' | b'@' | b'+' | b'-'))
        {
            end += 1;
        }
        if end > i + start_len
            && let Ok(path) = std::str::from_utf8(&bytes[i..end])
        {
            let lower = path.to_ascii_lowercase();
            let boundary_ok = end == len || !is_word_char(bytes[end]);
            if boundary_ok && extensions.iter().any(|ext| lower.ends_with(ext)) {
                return true;
            }
        }
    }
    false
}

fn has_owns_scope(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let phrases = [
        "ownership",
        "sole writer",
        "do not touch",
        "do-not-touch",
        "don't touch",
        "read-only on",
        "never edit",
        "never touch",
    ];
    if phrases.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Word-boundary check for `own` / `owns`
    let bytes = lower.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if i + 3 <= len && &bytes[i..i + 3] == b"own" {
            let pre_ok = i == 0 || !is_word_char(bytes[i - 1]);
            let end = if i + 4 <= len && bytes[i + 3] == b's' {
                i + 4
            } else {
                i + 3
            };
            let post_ok = end == len || !is_word_char(bytes[end]);
            if pre_ok && post_ok {
                return true;
            }
        }
    }
    false
}

fn has_timebox(text: &str) -> bool {
    for line in text.lines() {
        if let Some(raw_val) = match_field_header(line, &["timebox"]) {
            // Also unwrap a leading inline markdown token like `` `40m` (hard cap) ``.
            let val = ["**", "__", "`", "*"]
                .iter()
                .find_map(|delim| raw_val.strip_prefix(delim))
                .unwrap_or(raw_val)
                .trim_start();
            let bytes = val.as_bytes();
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                continue;
            }
            let after_digits = val[digits..].trim_start();
            if let Some(after_m) = after_digits
                .strip_prefix('m')
                .or_else(|| after_digits.strip_prefix('M'))
                && (after_m.is_empty() || !is_word_char(after_m.as_bytes()[0]))
            {
                return true;
            }
        }
    }
    false
}

/// Lint a worker brief before launch. Returns all failing rules in deterministic order.
#[must_use]
pub fn lint_brief(text: &str, lead: Option<&str>) -> Vec<BriefLintIssue> {
    let mut issues = Vec::new();

    let report_field = extract_field(text, &["report file", "report"]);
    let deliverables_field = extract_field(text, &["deliverables", "deliverable"]);
    let report_combined = format!(
        "{}\n{}",
        report_field.as_deref().unwrap_or(""),
        deliverables_field.as_deref().unwrap_or(""),
    );

    let allowed: BTreeSet<String> =
        if let Some(lead_id) = lead.map(str::trim).filter(|s| !s.is_empty()) {
            let mut set = BTreeSet::new();
            set.insert(lead_id.to_owned());
            set
        } else {
            find_terminal_ids(&report_combined)
        };

    let named: Vec<String> = find_terminal_ids(text)
        .into_iter()
        .filter(|id| !allowed.contains(id))
        .collect();
    if !named.is_empty() {
        issues.push(BriefLintIssue {
            rule: "terminal",
            message: format!(
                "names terminal {}; workers report to the lead only, put shared facts in a linked file",
                named.join(", ")
            ),
        });
    }

    let body = if let Some(ref rf) = report_field {
        text.replace(rf, "")
    } else {
        text.to_owned()
    };
    if extract_field(text, &["inputs", "input"]).is_none() && !has_input_path_or_url(&body) {
        issues.push(BriefLintIssue {
            rule: "inputs",
            message: "missing inputs: (files, data or URLs the worker starts from)".to_owned(),
        });
    }

    if !has_report_file_path(&report_combined) {
        issues.push(BriefLintIssue {
            rule: "report",
            message: "missing report file path (report file: /abs/path.md)".to_owned(),
        });
    }

    if !has_owns_scope(text) {
        issues.push(BriefLintIssue {
            rule: "owns",
            message: "missing owns / do not touch scope".to_owned(),
        });
    }

    if !has_timebox(text) {
        issues.push(BriefLintIssue {
            rule: "timebox",
            message: "missing timebox: <N>m".to_owned(),
        });
    }

    if extract_field(text, &["done", "deliverables", "deliverable", "acceptance"]).is_none() {
        issues.push(BriefLintIssue {
            rule: "done",
            message: "missing done: (what finished means)".to_owned(),
        });
    }

    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_BRIEF: &str = "\
goal: Add brief-lint guard to fleet spawn
done:
- fleet spawn rejects invalid briefs
inputs:
- /home/example/work/fleet/crates/fleet-cli/src/session.rs
owns: fleet worktree only; do not touch agent_config
timebox: 30m
report file: /home/example/.local/share/herdr-lead/fleet/reports/guard.md; send one line to t6d0
";

    #[test]
    fn valid_brief_passes_with_and_without_explicit_lead() {
        assert_eq!(lint_brief(GOOD_BRIEF, None), Vec::new());
        assert_eq!(lint_brief(GOOD_BRIEF, Some("t6d0")), Vec::new());
    }

    #[test]
    fn flags_sibling_terminal_id_even_when_lead_is_allowed() {
        let bad = format!("{GOOD_BRIEF}\ncoordinate with t6fb before landing.\n");
        let issues = lint_brief(&bad, Some("t6d0"));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].rule, "terminal");
        assert!(issues[0].message.contains("t6fb"));
        assert!(!issues[0].message.contains("t6d0"));
    }

    #[test]
    fn flags_missing_required_fields() {
        let minimal = "goal: do something vague\n";
        let rules: Vec<&str> = lint_brief(minimal, None).iter().map(|i| i.rule).collect();
        assert_eq!(rules, vec!["inputs", "report", "owns", "timebox", "done"]);
    }

    #[test]
    fn ignores_non_terminal_four_letter_t_words() {
        let brief = format!("{GOOD_BRIEF}\nCheck this tool and test text thoroughly.\n");
        assert_eq!(lint_brief(&brief, Some("t6d0")), Vec::new());
    }

    #[test]
    fn accepts_numbered_done_list_and_markdown_sections() {
        let brief = "\
## Done
1. Ship the change.
## Inputs
- ~/Work/fleet/README.md
Do not touch other repos.
timebox: 45m
report file: ~/reports/out.md (notify t6d0)
";
        assert_eq!(lint_brief(brief, None), Vec::new());
    }

    #[test]
    fn accepts_markdown_wrapped_field_headers_and_values() {
        let brief = "\
- **goal:** Fix markdown header parsing
- **inputs:** `/home/example/work/fleet/crates/fleet-core/src/brief_lint.rs`
- **owns:** `src/`
- **do not touch:** `docs/`
- **timebox:** `40m`
- **report file:** `/home/example/reports/foo.md` (notify t6d0)
- **done:** `all tests pass`
";
        assert_eq!(lint_brief(brief, Some("t6d0")), Vec::new());

        let alt = "\
**report file**: `/home/example/reports/bar.md`
__timebox:__ **25m**
*owns:* `crates/fleet-core`
`done`: `verified`
- inputs: `/home/example/work/fleet/Cargo.toml`
";
        assert_eq!(lint_brief(alt, None), Vec::new());
    }

    #[test]
    fn markdown_wrapped_headers_still_reject_missing_report_or_timebox() {
        let missing_report = "\
- **inputs:** `/home/example/work/fleet/Cargo.toml`
- **owns:** `src/`
- **do not touch:** `docs/`
- **timebox:** `40m`
- **report file:** `no-extension-or-path`
- **done:** `shipped`
";
        let rules: Vec<&str> = lint_brief(missing_report, None)
            .iter()
            .map(|i| i.rule)
            .collect();
        assert_eq!(rules, vec!["report"]);

        let missing_timebox = "\
- **inputs:** `/home/example/work/fleet/Cargo.toml`
- **owns:** `src/`
- **report file:** `/home/example/reports/foo.md`
- **timebox:** `soon`
- **done:** `shipped`
";
        let rules2: Vec<&str> = lint_brief(missing_timebox, None)
            .iter()
            .map(|i| i.rule)
            .collect();
        assert_eq!(rules2, vec!["timebox"]);
    }
}
