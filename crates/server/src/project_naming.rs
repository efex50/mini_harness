//! Derives project ids and display names from a worker-relative directory.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::path::{Component, Path};

use crate::projects::{ProjectError, valid_relative_path};

/// Words that must never become a derived project id (they collide with command arguments).
pub const RESERVED_IDS: &[&str] = &[
    "main", "list", "info", "use", "add", "remove", "net", "podman", "help",
];

const MAX_ID_LEN: usize = 48;
const MAX_NAME_BYTES: usize = 128;

fn bad(msg: impl Into<String>) -> ProjectError {
    (400, msg.into())
}

/// Last component of a plain relative path (no `..`, no root, not empty).
fn basename(path: &str) -> Result<&str, ProjectError> {
    if !valid_relative_path(path) {
        return Err(bad("path must be a relative path without `..`"));
    }
    match Path::new(path).components().next_back() {
        Some(Component::Normal(name)) => name.to_str().ok_or_else(|| bad("path is not UTF-8")),
        _ => Err(bad("path has no directory name")),
    }
}

fn is_edge_separator(c: char) -> bool {
    c == '-' || c == '_'
}

/// Sanitizes the basename of `path` into a project id.
pub fn project_id_from_path(path: &str) -> Result<String, ProjectError> {
    let mut slug = String::new();
    for c in basename(path)?.chars() {
        let c = match c.to_ascii_lowercase() {
            ' ' | '.' => '-',
            c if c.is_ascii_lowercase() || c.is_ascii_digit() || is_edge_separator(c) => c,
            _ => continue,
        };
        if c != '-' || !slug.ends_with('-') {
            slug.push(c);
        }
    }
    // `slug` is pure ASCII, so truncating by bytes is safe.
    let mut id = slug.trim_matches(is_edge_separator).to_string();
    id.truncate(MAX_ID_LEN);
    let id = id.trim_end_matches(is_edge_separator);

    if !id.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err(bad(
            "cannot derive a project id from this directory name; set `id` explicitly",
        ));
    }
    if RESERVED_IDS.contains(&id) {
        return Err(bad(format!(
            "`{id}` is a reserved project id; set `id` explicitly"
        )));
    }
    Ok(id.to_string())
}

/// The unmodified basename of `path`, usable as a project display name.
pub fn display_name_from_path(path: &str) -> Result<String, ProjectError> {
    let name = basename(path)?;
    if name.trim().is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.chars().any(|c| c.is_ascii_control())
    {
        return Err(bad(
            "directory name must be 1..=128 bytes without control characters",
        ));
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::valid_project_id;

    #[test]
    fn sanitize_table() {
        let ok = [
            ("mini_harness", "mini_harness"),
            ("projeler/mini_harness", "mini_harness"),
            ("My App.v2", "my-app-v2"),
            ("a . . b", "a-b"),
            ("__init__", "init"),
            ("--x--", "x"),
            (".config", "config"),
            ("Çalışma-Alanı", "alma-alan"),
            ("work/main-app", "main-app"),
        ];
        for (input, expected) in ok {
            let id = project_id_from_path(input).unwrap();
            assert_eq!(id, expected, "{input}");
            assert!(valid_project_id(&id), "{id}");
        }
        let bad = [
            "",
            ".",
            "..",
            "/",
            "/abs/x",
            "a/../b",
            "./a",
            "a\\b",
            "a\nb",
            "___",
            "...",
            "日本語",
        ];
        for input in bad {
            assert!(project_id_from_path(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn reserved_words_are_rejected() {
        for word in RESERVED_IDS {
            assert!(project_id_from_path(word).is_err(), "{word}");
        }
        for input in ["Main", "x/_list_", "help."] {
            assert!(project_id_from_path(input).is_err(), "{input}");
        }
    }

    #[test]
    fn long_names_are_truncated_and_retrimmed() {
        assert_eq!(
            project_id_from_path(&"a".repeat(100)).unwrap(),
            "a".repeat(48)
        );
        let cut_at_separator = format!("{}-tail", "a".repeat(47));
        assert_eq!(
            project_id_from_path(&cut_at_separator).unwrap(),
            "a".repeat(47)
        );
    }

    #[test]
    fn display_name_keeps_the_raw_basename() {
        assert_eq!(display_name_from_path("x/My App.v2").unwrap(), "My App.v2");
        assert_eq!(display_name_from_path("日本語").unwrap(), "日本語");
        assert!(display_name_from_path(&"a".repeat(128)).is_ok());
        for input in ["", "..", "/", "a\tb", "   ", &"a".repeat(129)] {
            assert!(display_name_from_path(input).is_err(), "{input:?}");
        }
    }
}
