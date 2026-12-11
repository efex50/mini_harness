//! Pure target parsing and display-name sanitization for `/allow_user` and `/revoke_user`.
//!
//! Security contract:
//! - Zero production `unwrap()` / `expect()`.
//! - Display names are stripped of ASCII/C1 control characters and Unicode bidi overrides/isolates,
//!   trimmed, and capped at 64 characters.
//! - Bots (`user.is_bot`), the bot's own `bot_id`, forum-topic implicit replies, anonymous
//!   `sender_chat` replies, and conflicting targets are rejected or ignored cleanly.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::borrow::Cow;
use std::fmt;

use crate::telegram::acl::{UserRole, UserTarget, valid_username};
use crate::telegram::types::{Message, User};

const MAX_DISPLAY_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AclTargetSource {
    TextMention,
    Id,
    Username,
    Reply,
}

impl AclTargetSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TextMention => "text_mention",
            Self::Id => "id",
            Self::Username => "username",
            Self::Reply => "reply",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedAclTarget {
    pub target: UserTarget,
    pub role: Option<UserRole>,
    pub display_name: Option<String>,
    pub username: Option<String>,
    pub source: AclTargetSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AclTargetError {
    MissingTarget,
    MultipleTargets,
    BotTarget,
    InvalidTarget(String),
    InvalidRole(String),
    InvalidArgs(String),
}

impl fmt::Display for AclTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTarget => {
                write!(
                    f,
                    "No target user specified. Reply to a user's message, mention them, or pass @username / numeric user_id."
                )
            }
            Self::MultipleTargets => {
                write!(f, "Multiple distinct target users were specified.")
            }
            Self::BotTarget => write!(f, "Bot accounts cannot be targeted."),
            Self::InvalidTarget(msg) | Self::InvalidRole(msg) | Self::InvalidArgs(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for AclTargetError {}

/// Converts a Telegram UTF-16 code-unit `(offset, length)` range into a UTF-8 byte range.
///
/// Returns `None` if `offset < 0`, `length <= 0`, the range overflows or exceeds `text`, or either
/// endpoint falls inside a UTF-16 surrogate pair.
pub(crate) fn utf16_range_to_byte_range(
    text: &str,
    offset: i64,
    length: i64,
) -> Option<(usize, usize)> {
    if offset < 0 || length <= 0 {
        return None;
    }
    let end_utf16 = offset.checked_add(length)?;
    let mut utf16_pos: i64 = 0;
    let mut start_byte: Option<usize> = None;
    let mut end_byte: Option<usize> = None;

    for (byte_idx, ch) in text.char_indices() {
        if utf16_pos == offset {
            start_byte = Some(byte_idx);
        }
        if utf16_pos == end_utf16 {
            end_byte = Some(byte_idx);
            break;
        }
        if utf16_pos > offset && start_byte.is_none() {
            return None;
        }
        if utf16_pos > end_utf16 {
            return None;
        }
        utf16_pos = utf16_pos.checked_add(ch.len_utf16() as i64)?;
    }
    if end_byte.is_none() && utf16_pos == end_utf16 {
        end_byte = Some(text.len());
    }
    match (start_byte, end_byte) {
        (Some(s), Some(e)) if s <= e => Some((s, e)),
        _ => None,
    }
}

fn is_forbidden_name_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Sanitizes a Telegram user's display name (`first_name` + optional `last_name`):
/// strips control characters and Unicode bidi override/isolate characters, trims, and caps at 64 chars.
pub(crate) fn sanitize_display_name(first: &str, last: Option<&str>) -> Option<String> {
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|&c| !is_forbidden_name_char(c))
            .collect::<String>()
            .trim()
            .to_string()
    };
    let f = clean(first);
    let l = last.map(clean).filter(|s| !s.is_empty());
    let combined = match (f.is_empty(), l) {
        (true, None) => return None,
        (true, Some(l)) => l,
        (false, None) => f,
        (false, Some(l)) => format!("{f} {l}"),
    };
    let capped: String = combined.chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    let trimmed = capped.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn clean_username(raw: Option<&str>) -> Option<String> {
    raw.filter(|u| valid_username(u))
        .map(|u| u.to_ascii_lowercase())
}

fn check_user_not_bot(user: &User, bot_id: Option<i64>) -> Result<(), AclTargetError> {
    if user.is_bot || bot_id == Some(user.id) {
        return Err(AclTargetError::BotTarget);
    }
    if user.id <= 0 {
        return Err(AclTargetError::InvalidTarget(
            "User ids are positive.".to_string(),
        ));
    }
    Ok(())
}

fn parse_numeric_or_username(tok: &str) -> Result<UserTarget, AclTargetError> {
    if let Some(name) = tok.strip_prefix('@') {
        return valid_username(name)
            .then(|| UserTarget::Username(name.to_ascii_lowercase()))
            .ok_or_else(|| AclTargetError::InvalidTarget("Invalid username.".to_string()));
    }
    if (1..=19).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_digit()) {
        return tok
            .parse::<i64>()
            .ok()
            .filter(|&id| id > 0)
            .map(UserTarget::Id)
            .ok_or_else(|| {
                AclTargetError::InvalidTarget(
                    "Expected @username or a positive numeric user id.".to_string(),
                )
            });
    }
    Err(AclTargetError::InvalidTarget(
        "Expected @username or a positive numeric user id.".to_string(),
    ))
}

fn command_end_positions(msg: &Message) -> (i64, usize) {
    let Some(text) = msg.text.as_deref() else {
        return (0, 0);
    };
    if let Some(ent) = msg
        .entities
        .iter()
        .find(|e| e.kind == "bot_command" && e.offset >= 0 && e.length > 0)
        && let Some((start, end)) = utf16_range_to_byte_range(text, ent.offset, ent.length)
        && text[..start].trim().is_empty()
    {
        return (ent.offset.saturating_add(ent.length), end);
    }
    let trimmed_start = text.len() - text.trim_start().len();
    if !text[trimmed_start..].starts_with('/') {
        return (0, 0);
    }
    let cmd_end_byte = text[trimmed_start..]
        .find(char::is_whitespace)
        .map_or(text.len(), |rel| trimmed_start + rel);
    let cmd_end_utf16 = text[..cmd_end_byte]
        .chars()
        .map(|c| c.len_utf16() as i64)
        .sum();
    (cmd_end_utf16, cmd_end_byte)
}

/// Parses an ACL target + optional role from a Telegram command message.
///
/// Priority:
/// (a) `text_mention` entity in `msg.entities` (`offset >= command_end_utf16`), removing its span
///     before parsing the optional role.
/// (b) First remaining token (numeric `i64 > 0` matching `^\d{1,19}$` or `@username`) + optional role.
/// (c) If no target from (a) or (b), `msg.reply_to_message` (ignoring forum-topic creation /
///     thread-root replies and anonymous `sender_chat` replies).
pub(crate) fn parse_acl_target(
    msg: &Message,
    args: &str,
    bot_id: Option<i64>,
) -> Result<ParsedAclTarget, AclTargetError> {
    let (cmd_end_utf16, cmd_end_byte) = command_end_positions(msg);

    // Priority (a): `text_mention` entities after the command.
    let mut mention_user: Option<&User> = None;
    let mut mention_spans: Vec<(usize, usize)> = Vec::new();
    for ent in &msg.entities {
        if ent.kind != "text_mention" || ent.offset < cmd_end_utf16 {
            continue;
        }
        let Some(user) = ent.user.as_ref() else {
            continue;
        };
        check_user_not_bot(user, bot_id)?;
        if let Some(prev) = mention_user
            && prev.id != user.id
        {
            return Err(AclTargetError::MultipleTargets);
        }
        let Some(text) = msg.text.as_deref() else {
            return Err(AclTargetError::InvalidArgs(
                "text_mention requires message text.".to_string(),
            ));
        };
        let Some((s, e)) = utf16_range_to_byte_range(text, ent.offset, ent.length) else {
            return Err(AclTargetError::InvalidArgs(
                "Invalid text_mention entity range.".to_string(),
            ));
        };
        if s < cmd_end_byte {
            return Err(AclTargetError::InvalidArgs(
                "text_mention overlaps command prefix.".to_string(),
            ));
        }
        mention_user = Some(user);
        mention_spans.push((s - cmd_end_byte, e - cmd_end_byte));
    }

    let remaining_text: Cow<'_, str> = if mention_user.is_some() {
        let base = msg
            .text
            .as_deref()
            .and_then(|t| t.get(cmd_end_byte..))
            .unwrap_or("");
        mention_spans.sort_by_key(|&(s, _)| s);
        for pair in mention_spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(AclTargetError::InvalidArgs(
                    "Overlapping text_mention entities.".to_string(),
                ));
            }
        }
        let mut cleaned = base.to_string();
        for (s, e) in mention_spans.into_iter().rev() {
            if e <= cleaned.len() {
                cleaned.replace_range(s..e, " ");
            }
        }
        Cow::Owned(cleaned)
    } else {
        Cow::Borrowed(args)
    };

    let tokens: Vec<&str> = remaining_text.split_whitespace().collect();

    if let Some(user) = mention_user {
        let role = match tokens.as_slice() {
            [] => None,
            [tok] => {
                if let Some(role) = UserRole::parse(tok) {
                    Some(role)
                } else if parse_numeric_or_username(tok).is_ok() {
                    return Err(AclTargetError::MultipleTargets);
                } else {
                    return Err(AclTargetError::InvalidRole(format!("Unknown role: {tok}")));
                }
            }
            _ => {
                if tokens.iter().any(|t| parse_numeric_or_username(t).is_ok()) {
                    return Err(AclTargetError::MultipleTargets);
                }
                return Err(AclTargetError::InvalidArgs(
                    "Invalid arguments.".to_string(),
                ));
            }
        };
        return Ok(ParsedAclTarget {
            target: UserTarget::Id(user.id),
            role,
            display_name: sanitize_display_name(&user.first_name, user.last_name.as_deref()),
            username: clean_username(user.username.as_deref()),
            source: AclTargetSource::TextMention,
        });
    }

    // Priority (b): First remaining token (numeric ID or `@username`) + optional role.
    let (explicit_target, role) = match tokens.as_slice() {
        [] => (None, None),
        [tok] => {
            if let Some(role) = UserRole::parse(tok) {
                (None, Some(role))
            } else {
                (Some(parse_numeric_or_username(tok)?), None)
            }
        }
        [t1, t2] => {
            if UserRole::parse(t1).is_some() && parse_numeric_or_username(t2).is_ok() {
                return Err(AclTargetError::InvalidArgs(
                    "Target must precede the optional role.".to_string(),
                ));
            }
            let first = parse_numeric_or_username(t1)?;
            if parse_numeric_or_username(t2).is_ok() {
                return Err(AclTargetError::MultipleTargets);
            }
            let role = UserRole::parse(t2)
                .ok_or_else(|| AclTargetError::InvalidRole(format!("Unknown role: {t2}")))?;
            (Some(first), Some(role))
        }
        _ => {
            let target_count = tokens
                .iter()
                .filter(|t| parse_numeric_or_username(t).is_ok())
                .count();
            if target_count >= 2 {
                return Err(AclTargetError::MultipleTargets);
            }
            return Err(AclTargetError::InvalidArgs(
                "Invalid arguments.".to_string(),
            ));
        }
    };

    if let Some(target) = explicit_target {
        let (source, username) = match &target {
            UserTarget::Id(_) => (AclTargetSource::Id, None),
            UserTarget::Username(name) => (AclTargetSource::Username, Some(name.clone())),
        };
        return Ok(ParsedAclTarget {
            target,
            role,
            display_name: None,
            username,
            source,
        });
    }

    // Priority (c): `reply_to_message` fallback.
    let Some(reply) = msg.reply_to_message.as_deref() else {
        return Err(AclTargetError::MissingTarget);
    };
    if reply.forum_topic_created.is_some()
        || msg
            .message_thread_id
            .is_some_and(|tid| reply.message_id == tid)
        || reply.sender_chat.is_some()
    {
        return Err(AclTargetError::MissingTarget);
    }
    let Some(user) = reply.from.as_ref() else {
        return Err(AclTargetError::MissingTarget);
    };
    check_user_not_bot(user, bot_id)?;

    Ok(ParsedAclTarget {
        target: UserTarget::Id(user.id),
        role,
        display_name: sanitize_display_name(&user.first_name, user.last_name.as_deref()),
        username: clean_username(user.username.as_deref()),
        source: AclTargetSource::Reply,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn msg_from(value: serde_json::Value) -> Message {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn utf16_range_handles_emojis_and_rejects_mid_surrogate() {
        let text = "/allow_user 🚀 Alice operator";
        // "/allow_user " = 12 UTF-16 units; "🚀 Alice" = 2 + 1 + 5 = 8 UTF-16 units.
        let (s, e) = utf16_range_to_byte_range(text, 12, 8).unwrap();
        assert_eq!(&text[s..e], "🚀 Alice");

        // Offset 13 lands inside the 2-code-unit emoji '🚀'.
        assert_eq!(utf16_range_to_byte_range(text, 13, 2), None);
        // Length 1 cuts '🚀' in half.
        assert_eq!(utf16_range_to_byte_range(text, 12, 1), None);
        // Out of bounds / negative / zero length.
        assert_eq!(utf16_range_to_byte_range(text, -1, 2), None);
        assert_eq!(utf16_range_to_byte_range(text, 0, 0), None);
        assert_eq!(utf16_range_to_byte_range(text, 999, 1), None);
    }

    #[test]
    fn sanitize_display_name_strips_bidi_and_control_chars_and_caps_64() {
        let dirty = " \u{202E}Al\x00ic\u{2066}e\n\r\t\u{200F} ";
        let last = Some("\u{202A}Bob\u{2069}\x1b");
        assert_eq!(
            sanitize_display_name(dirty, last).as_deref(),
            Some("Alice Bob")
        );

        assert_eq!(sanitize_display_name("\u{202E}\n\t ", None), None);

        let long = "a".repeat(80);
        let capped = sanitize_display_name(&long, None).unwrap();
        assert_eq!(capped.chars().count(), 64);
    }

    #[test]
    fn text_mention_with_emoji_utf16_offsets_and_role() {
        let text = "/allow_user 🎉 Alice operator";
        // "/allow_user " = 12, "🎉 Alice" = 2 + 1 + 5 = 8 UTF-16 units.
        let msg = msg_from(json!({
            "message_id": 10,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": text,
            "entities": [
                { "type": "bot_command", "offset": 0, "length": 11 },
                {
                    "type": "text_mention",
                    "offset": 12,
                    "length": 8,
                    "user": {
                        "id": 777,
                        "is_bot": false,
                        "first_name": "🎉 Alice",
                        "last_name": "Doe"
                    }
                }
            ]
        }));
        let parsed = parse_acl_target(&msg, "🎉 Alice operator", Some(999)).unwrap();
        assert_eq!(parsed.target, UserTarget::Id(777));
        assert_eq!(parsed.role, Some(UserRole::Operator));
        assert_eq!(parsed.display_name.as_deref(), Some("🎉 Alice Doe"));
        assert_eq!(parsed.username, None);
        assert_eq!(parsed.source, AclTargetSource::TextMention);
    }

    #[test]
    fn numeric_id_and_username_with_role() {
        let msg = msg_from(json!({
            "message_id": 10,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user 123456 viewer"
        }));
        let parsed = parse_acl_target(&msg, "123456 viewer", Some(999)).unwrap();
        assert_eq!(parsed.target, UserTarget::Id(123456));
        assert_eq!(parsed.role, Some(UserRole::Viewer));
        assert_eq!(parsed.source, AclTargetSource::Id);

        // "+123" and "0" must be rejected by ^\d{1,19}$ / > 0.
        assert!(parse_acl_target(&msg, "+123", Some(999)).is_err());
        assert!(parse_acl_target(&msg, "0", Some(999)).is_err());

        let parsed_user = parse_acl_target(&msg, "@Alice_99 operator", Some(999)).unwrap();
        assert_eq!(
            parsed_user.target,
            UserTarget::Username("alice_99".to_string())
        );
        assert_eq!(parsed_user.role, Some(UserRole::Operator));
        assert_eq!(parsed_user.source, AclTargetSource::Username);
    }

    #[test]
    fn reply_target_extracts_user_and_optional_role() {
        let msg = msg_from(json!({
            "message_id": 20,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user viewer",
            "reply_to_message": {
                "message_id": 19,
                "chat": { "id": -100500, "type": "supergroup" },
                "from": {
                    "id": 555,
                    "is_bot": false,
                    "first_name": "NoUser",
                    "last_name": "Person"
                }
            }
        }));
        let parsed = parse_acl_target(&msg, "viewer", Some(999)).unwrap();
        assert_eq!(parsed.target, UserTarget::Id(555));
        assert_eq!(parsed.role, Some(UserRole::Viewer));
        assert_eq!(parsed.display_name.as_deref(), Some("NoUser Person"));
        assert_eq!(parsed.username, None);
        assert_eq!(parsed.source, AclTargetSource::Reply);
    }

    #[test]
    fn forum_topic_implicit_reply_and_sender_chat_are_ignored() {
        // 1. forum_topic_created set
        let forum_created = msg_from(json!({
            "message_id": 21,
            "message_thread_id": 15,
            "is_topic_message": true,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user",
            "reply_to_message": {
                "message_id": 15,
                "chat": { "id": -100500, "type": "supergroup" },
                "from": { "id": 555, "is_bot": false, "first_name": "Creator" },
                "forum_topic_created": { "name": "Ops" }
            }
        }));
        assert_eq!(
            parse_acl_target(&forum_created, "", Some(999)),
            Err(AclTargetError::MissingTarget)
        );

        // 2. reply.message_id == msg.message_thread_id (even without forum_topic_created)
        let thread_root = msg_from(json!({
            "message_id": 22,
            "message_thread_id": 15,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user",
            "reply_to_message": {
                "message_id": 15,
                "chat": { "id": -100500, "type": "supergroup" },
                "from": { "id": 555, "is_bot": false, "first_name": "Creator" }
            }
        }));
        assert_eq!(
            parse_acl_target(&thread_root, "", Some(999)),
            Err(AclTargetError::MissingTarget)
        );

        // 3. anonymous sender_chat
        let anon = msg_from(json!({
            "message_id": 23,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user",
            "reply_to_message": {
                "message_id": 18,
                "chat": { "id": -100500, "type": "supergroup" },
                "from": { "id": 1087968824, "is_bot": false, "first_name": "Group" },
                "sender_chat": { "id": -100500, "type": "supergroup", "title": "Ops" }
            }
        }));
        assert_eq!(
            parse_acl_target(&anon, "", Some(999)),
            Err(AclTargetError::MissingTarget)
        );
    }

    #[test]
    fn multiple_targets_and_bot_targets_are_rejected() {
        // Two text_mentions for distinct users
        let two_mentions = msg_from(json!({
            "message_id": 30,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user Alice Bob",
            "entities": [
                {
                    "type": "text_mention",
                    "offset": 12,
                    "length": 5,
                    "user": { "id": 10, "is_bot": false, "first_name": "Alice" }
                },
                {
                    "type": "text_mention",
                    "offset": 18,
                    "length": 3,
                    "user": { "id": 20, "is_bot": false, "first_name": "Bob" }
                }
            ]
        }));
        assert_eq!(
            parse_acl_target(&two_mentions, "Alice Bob", Some(999)),
            Err(AclTargetError::MultipleTargets)
        );

        // text_mention + numeric ID or @username
        let mention_plus_id = msg_from(json!({
            "message_id": 31,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user Alice 20",
            "entities": [
                {
                    "type": "text_mention",
                    "offset": 12,
                    "length": 5,
                    "user": { "id": 10, "is_bot": false, "first_name": "Alice" }
                }
            ]
        }));
        assert_eq!(
            parse_acl_target(&mention_plus_id, "Alice 20", Some(999)),
            Err(AclTargetError::MultipleTargets)
        );

        // Two token targets
        let plain = msg_from(json!({
            "message_id": 32,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user 10 @bob"
        }));
        assert_eq!(
            parse_acl_target(&plain, "10 @bob", Some(999)),
            Err(AclTargetError::MultipleTargets)
        );

        // Bot via is_bot=true in reply
        let reply_bot = msg_from(json!({
            "message_id": 33,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user",
            "reply_to_message": {
                "message_id": 32,
                "chat": { "id": -100500, "type": "supergroup" },
                "from": { "id": 888, "is_bot": true, "first_name": "HelperBot" }
            }
        }));
        assert_eq!(
            parse_acl_target(&reply_bot, "", Some(999)),
            Err(AclTargetError::BotTarget)
        );

        // Bot via bot_id match in text_mention (even if is_bot was omitted/false)
        let mention_self_bot = msg_from(json!({
            "message_id": 34,
            "chat": { "id": -100500, "type": "supergroup" },
            "text": "/allow_user Me",
            "entities": [
                {
                    "type": "text_mention",
                    "offset": 12,
                    "length": 2,
                    "user": { "id": 999, "is_bot": false, "first_name": "Me" }
                }
            ]
        }));
        assert_eq!(
            parse_acl_target(&mention_self_bot, "Me", Some(999)),
            Err(AclTargetError::BotTarget)
        );
    }
}
