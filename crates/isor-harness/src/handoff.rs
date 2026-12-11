//! AST-safe column-1 Studio Crew handoff parser and Direct `@bot` 1-Hop bypass parser.
//!
//! Enforces `docs/03-STUDIO-CREW-ACP-MCP-SPEC.md §2.1`:
//! - Ignores fenced code blocks (```` ``` ```` and `~~~`).
//! - Ignores inline backtick mentions (`` `@composer` ``, `` `@sound` ``, `` `@mixer` ``).
//! - Ignores indented or mid-line `@` mentions.
//! - Ignores non-trailing chatter before the final trailing column-1 handoff block.
//! - Deduplicates target roles while preserving order and rejects `@producer` self-handoff loops.

use isor_protocol::CrewRole;

/// Parsed column-1 role delegation directive emitted at the end of a Studio Crew response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffDirective {
    pub target: CrewRole,
    pub instruction: String,
}

impl HandoffDirective {
    #[must_use]
    pub fn new(target: CrewRole, instruction: impl Into<String>) -> Self {
        Self {
            target,
            instruction: instruction.into(),
        }
    }
}

/// Checks if `line` opens or closes a CommonMark fenced code block (0..=3 leading spaces + >=3 `` ` `` or `~`).
fn detect_fence_open(line: &str) -> Option<(u8, usize)> {
    let bytes = line.as_bytes();
    let mut leading_spaces = 0usize;
    while leading_spaces < bytes.len() && bytes[leading_spaces] == b' ' {
        leading_spaces += 1;
    }
    if leading_spaces > 3 || leading_spaces >= bytes.len() {
        return None;
    }
    let marker = bytes[leading_spaces];
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut count = 0usize;
    while leading_spaces + count < bytes.len() && bytes[leading_spaces + count] == marker {
        count += 1;
    }
    if count < 3 {
        return None;
    }
    if marker == b'`' && bytes[leading_spaces + count..].contains(&b'`') {
        return None;
    }
    Some((marker, count))
}

fn is_fence_close(line: &str, open_char: u8, min_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut leading_spaces = 0usize;
    while leading_spaces < bytes.len() && bytes[leading_spaces] == b' ' {
        leading_spaces += 1;
    }
    if leading_spaces > 3 || leading_spaces >= bytes.len() {
        return false;
    }
    if bytes[leading_spaces] != open_char {
        return false;
    }
    let mut count = 0usize;
    while leading_spaces + count < bytes.len() && bytes[leading_spaces + count] == open_char {
        count += 1;
    }
    if count < min_len {
        return false;
    }
    bytes[leading_spaces + count..]
        .iter()
        .all(u8::is_ascii_whitespace)
}

/// Parses a leading `@<role>` mention at exact byte index 0 of `text`, requiring a strict token
/// boundary (end of line, ASCII whitespace, or `:` followed by end-of-line/ASCII whitespace).
fn parse_exact_leading_mention(text: &str) -> Option<(CrewRole, &str)> {
    if !text.starts_with('@') {
        return None;
    }
    let candidates = [
        ("@producer", CrewRole::Producer),
        ("@composer", CrewRole::Composer),
        ("@sound", CrewRole::Sound),
        ("@mixer", CrewRole::Mixer),
    ];

    for (tag, role) in candidates {
        if let Some(after_tag) = text.strip_prefix(tag) {
            if after_tag.is_empty() {
                return Some((role, ""));
            }
            if let Some(after_colon) = after_tag.strip_prefix(':') {
                if after_colon.is_empty()
                    || after_colon.starts_with(|c: char| c.is_ascii_whitespace())
                {
                    return Some((role, after_colon.trim()));
                }
                return None;
            }
            if after_tag.starts_with(|c: char| c.is_ascii_whitespace()) {
                return Some((role, after_tag.trim()));
            }
        }
    }
    None
}

struct TaggedLine<'a> {
    raw: &'a str,
    in_fence_or_marker: bool,
}

fn tag_fenced_lines(response_text: &str) -> (Vec<TaggedLine<'_>>, bool) {
    let mut out = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for raw_line in response_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((open_char, open_len)) = active_fence {
            if is_fence_close(line, open_char, open_len) {
                active_fence = None;
            }
            out.push(TaggedLine {
                raw: line,
                in_fence_or_marker: true,
            });
        } else if let Some(fence) = detect_fence_open(line) {
            active_fence = Some(fence);
            out.push(TaggedLine {
                raw: line,
                in_fence_or_marker: true,
            });
        } else {
            out.push(TaggedLine {
                raw: line,
                in_fence_or_marker: false,
            });
        }
    }

    (out, active_fence.is_some())
}

/// Extracts AST-safe column-1 Studio Crew handoff directives from the trailing block of `response_text`.
///
/// Only consecutive trailing non-empty lines starting at column 0 (`byte 0 == b'@'`, outside any
/// fenced code block) with `@composer`, `@sound`, or `@mixer` trigger handoffs. Duplicate target
/// roles are deduplicated preserving first-seen order, and `@producer` self-handoff loops are rejected.
#[must_use]
pub fn parse_column1_handoffs(response_text: &str) -> Vec<HandoffDirective> {
    let (lines, unclosed_fence_at_eof) = tag_fenced_lines(response_text);
    if unclosed_fence_at_eof {
        return Vec::new();
    }

    // Trim trailing whitespace-only lines at EOF (providing none are fenced markers).
    let mut end = lines.len();
    while end > 0 {
        let last = &lines[end - 1];
        if !last.in_fence_or_marker && last.raw.trim().is_empty() {
            end -= 1;
        } else {
            break;
        }
    }

    let mut rev_directives: Vec<(CrewRole, String)> = Vec::new();
    let mut idx = end;
    while idx > 0 {
        let entry = &lines[idx - 1];
        if entry.in_fence_or_marker {
            break;
        }
        if entry.raw.trim().is_empty() {
            // Only consecutive trailing non-empty column-1 lines form the handoff block.
            break;
        }
        let Some((role, instruction)) = parse_exact_leading_mention(entry.raw) else {
            break;
        };
        if role != CrewRole::Producer {
            rev_directives.push((role, instruction.to_owned()));
        }
        idx -= 1;
    }

    rev_directives.reverse();

    let mut deduped: Vec<HandoffDirective> = Vec::with_capacity(rev_directives.len());
    for (target, instruction) in rev_directives {
        if !deduped.iter().any(|existing| existing.target == target) {
            deduped.push(HandoffDirective {
                target,
                instruction,
            });
        }
    }
    deduped
}

/// Strips the trailing column-1 handoff block from `response_text` to produce a clean human-readable summary.
#[must_use]
pub fn summarize_role_response(role: CrewRole, response_text: &str) -> String {
    let (lines, unclosed_fence_at_eof) = tag_fenced_lines(response_text);
    let mut end = lines.len();
    if !unclosed_fence_at_eof {
        while end > 0 && !lines[end - 1].in_fence_or_marker && lines[end - 1].raw.trim().is_empty()
        {
            end -= 1;
        }
        while end > 0 {
            let entry = &lines[end - 1];
            if entry.in_fence_or_marker || entry.raw.trim().is_empty() {
                break;
            }
            if parse_exact_leading_mention(entry.raw).is_some() {
                end -= 1;
            } else {
                break;
            }
        }
    }

    let kept: Vec<&str> = lines[..end].iter().map(|l| l.raw).collect();
    let joined = kept.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        format!("{} completed turn", role.mention_tag())
    } else {
        trimmed.to_owned()
    }
}

/// Parses a user chat prompt for Mode 3 Direct `@bot` 1-Hop specialist bypass when the user
/// begins their message with `@composer`, `@sound`, or `@mixer`.
#[must_use]
pub fn parse_user_direct_target(prompt: &str) -> Option<(CrewRole, String)> {
    let trimmed = prompt.trim_start();
    let (role, rest) = parse_exact_leading_mention(trimmed)?;
    match role {
        CrewRole::Composer | CrewRole::Sound | CrewRole::Mixer => Some((role, rest.to_owned())),
        CrewRole::Producer => None,
    }
}
