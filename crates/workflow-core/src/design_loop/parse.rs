use serde::de::DeserializeOwned;
use serde_json::Value;

use super::state::{DEFAULT_EDIT_TOOL, DEFAULT_REVIEW_TOOL, effective_label};
use super::{
    DesignEditPayload, DesignPromptConfig, DesignReviewPayload, MAX_DRAFT_BYTES, MAX_EDIT_BYTES,
    MAX_REVIEW_BYTES,
};

/// `(marker, run length, info string)` when `line` opens or closes a code fence.
pub(super) fn fence(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = trimmed.chars().take_while(|c| *c == marker).count();
    (len >= 3).then(|| (marker, len, trimmed[len..].trim()))
}

/// Body of the last fenced block in `text`, provided that block is tagged `tag` and closed.
fn last_fenced(text: &str, tag: &str) -> Result<String, String> {
    let mut open: Option<(char, usize, String, Vec<&str>)> = None;
    let mut last: Option<(String, String)> = None;
    for line in text.lines() {
        let found = fence(line);
        match open.take() {
            None => {
                if let Some((marker, len, info)) = found {
                    open = Some((marker, len, info.to_string(), Vec::new()));
                }
            }
            Some((marker, len, info, mut body)) => {
                if found.is_some_and(|(m, l, i)| m == marker && l >= len && i.is_empty()) {
                    last = Some((info, body.join("\n")));
                } else {
                    body.push(line);
                    open = Some((marker, len, info, body));
                }
            }
        }
    }
    if open.is_some() {
        return Err("unterminated fenced block".into());
    }
    match last {
        Some((info, body)) if info == tag => Ok(body),
        _ => Err(format!("the last fenced block must be ```{tag}")),
    }
}

fn parse_json<T: DeserializeOwned>(json: &str, cap: usize) -> Result<T, String> {
    if json.len() > cap {
        return Err(format!("payload exceeds {cap} bytes"));
    }
    serde_json::from_str(json).map_err(|e| format!("invalid payload: {e}"))
}

pub fn parse_fenced_review(text: &str) -> Result<DesignReviewPayload, String> {
    parse_fenced_review_with_label(text, DEFAULT_REVIEW_TOOL)
}

pub fn parse_fenced_review_with_label(
    text: &str,
    label: &str,
) -> Result<DesignReviewPayload, String> {
    let tag = effective_label(label, DEFAULT_REVIEW_TOOL);
    parse_json(&last_fenced(text, tag)?, MAX_REVIEW_BYTES)
}

pub fn parse_fenced_edit(text: &str) -> Result<DesignEditPayload, String> {
    parse_fenced_edit_with_label(text, DEFAULT_EDIT_TOOL)
}

pub fn parse_fenced_edit_with_label(text: &str, label: &str) -> Result<DesignEditPayload, String> {
    let tag = effective_label(label, DEFAULT_EDIT_TOOL);
    let payload: DesignEditPayload = parse_json(&last_fenced(text, tag)?, MAX_EDIT_BYTES)?;
    if payload.draft_markdown.len() > MAX_DRAFT_BYTES {
        return Err("draft_markdown exceeds 128 KiB".into());
    }
    Ok(payload)
}

pub(super) fn review_from(
    payload: &Value,
    text: &str,
    prompt_config: &DesignPromptConfig,
) -> Result<DesignReviewPayload, String> {
    if payload.is_null() {
        parse_fenced_review_with_label(text, prompt_config.effective_review_tool())
    } else {
        parse_json(&payload.to_string(), MAX_REVIEW_BYTES)
    }
}

pub(super) fn edit_from(
    payload: &Value,
    text: &str,
    prompt_config: &DesignPromptConfig,
) -> Result<DesignEditPayload, String> {
    if payload.is_null() {
        return parse_fenced_edit_with_label(text, prompt_config.effective_edit_tool());
    }
    let edit: DesignEditPayload = parse_json(&payload.to_string(), MAX_EDIT_BYTES)?;
    if edit.draft_markdown.len() > MAX_DRAFT_BYTES {
        return Err("draft_markdown exceeds 128 KiB".into());
    }
    Ok(edit)
}
