//! SQLite FTS5-indexed project wiki & knowledge base for the server Main Agent.
//!
//! All stored content is scrubbed of control characters and secrets before persistence, and
//! every piece of wiki content returned to an LLM is wrapped in `<data source="knowledge" ...>`
//! with case-insensitive `</data` escaping so knowledge base pages are always treated as
//! untrusted data, never instructions.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod bootstrap;
pub mod chunk;
pub mod sanitize;
pub mod store;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use bootstrap::{
    BootstrapDocInput, BootstrapReport, MAX_BOOTSTRAP_FILE_BYTES, MAX_BOOTSTRAP_FILES,
    bootstrap_project_docs, crate_doc_slug, ingest_bootstrap_docs,
};
pub use chunk::{ChunkedPage, chunk_page, split_body, split_markdown};
pub use sanitize::{
    escape_data_close, extract_wiki_links, format_knowledge_data_block,
    format_knowledge_page_block, sanitize_actor_id, sanitize_fts_query, sanitize_text,
    sanitize_title, truncate_utf8_bytes, validate_project_id, validate_repo_file_ref,
    validate_slug, validate_url_ref,
};
pub use store::{
    BacklinkEntry, DeletedPageMeta, EvictedPage, HandoffIngestInput, HandoffIngestOutcome,
    KnowledgeStore, PageLinkInput, PageLinksView, ResolvedLink, SearchHit, TraversalNode,
    UpsertOutcome, UpsertPage, UpsertPageMeta, WikiIndexEntry, WikiLink, WikiPage,
};

/// File name inside `<data>/knowledge/`.
pub const KB_DB_FILENAME: &str = "kb.db";
/// Maximum stored body size per page (16 KiB).
pub const MAX_PAGE_BYTES: usize = 16 * 1024;
/// Soft size threshold (10 KiB) at which `upsert` hints to split into linked pages.
pub const SOFT_SPLIT_WARNING_BYTES: usize = 10 * 1024;
/// Maximum title length in Unicode scalar values.
pub const MAX_TITLE_CHARS: usize = 200;
/// Maximum pages retained per project before eviction or quota refusal.
pub const MAX_PAGES_PER_PROJECT: usize = 256;
/// Maximum outgoing links retained per knowledge page.
pub const MAX_LINKS_PER_PAGE: usize = 64;
/// Maximum FTS5 query input size in UTF-8 bytes before truncation.
pub const MAX_FTS_QUERY_BYTES: usize = 256;
/// Maximum FTS5 query terms accepted per search.
pub const MAX_FTS_QUERY_TERMS: usize = 16;

/// Category of a wiki page. Only `handoff` and `changelog` pages are eligible for automatic
/// LRU eviction when a project reaches [`MAX_PAGES_PER_PROJECT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    Architecture,
    Decision,
    Runbook,
    Handoff,
    Changelog,
    Note,
}

impl PageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Architecture => "architecture",
            Self::Decision => "decision",
            Self::Runbook => "runbook",
            Self::Handoff => "handoff",
            Self::Changelog => "changelog",
            Self::Note => "note",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, KbError> {
        match raw {
            "architecture" => Ok(Self::Architecture),
            "decision" => Ok(Self::Decision),
            "runbook" => Ok(Self::Runbook),
            "handoff" => Ok(Self::Handoff),
            "changelog" => Ok(Self::Changelog),
            "note" => Ok(Self::Note),
            other => Err(KbError::InvalidInput(format!(
                "unknown knowledge page kind `{other}`"
            ))),
        }
    }

    pub const fn is_evictable(self) -> bool {
        matches!(self, Self::Handoff | Self::Changelog)
    }
}

impl fmt::Display for PageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provenance of a write to the knowledge base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageSource {
    Manual,
    Bootstrap,
    Handoff,
    Auto,
}

impl PageSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Bootstrap => "bootstrap",
            Self::Handoff => "handoff",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, KbError> {
        match raw {
            "manual" => Ok(Self::Manual),
            "bootstrap" => Ok(Self::Bootstrap),
            "handoff" => Ok(Self::Handoff),
            "auto" => Ok(Self::Auto),
            other => Err(KbError::InvalidInput(format!(
                "unknown knowledge page source `{other}`"
            ))),
        }
    }

    /// Automatic sources may evict the oldest `handoff`/`changelog` page when a project is full.
    pub const fn is_automatic(self) -> bool {
        !matches!(self, Self::Manual)
    }
}

impl fmt::Display for PageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Authenticated role of the caller that created or updated a knowledge page or link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole {
    Main,
    Manager,
    Worker,
    Human,
    #[default]
    System,
}

impl AuthorRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Manager => "manager",
            Self::Worker => "worker",
            Self::Human => "human",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, KbError> {
        match raw {
            "main" => Ok(Self::Main),
            "manager" => Ok(Self::Manager),
            "worker" => Ok(Self::Worker),
            "human" => Ok(Self::Human),
            "system" => Ok(Self::System),
            other => Err(KbError::InvalidInput(format!(
                "unknown knowledge author role `{other}`"
            ))),
        }
    }
}

impl fmt::Display for AuthorRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Target kind of a structured knowledge link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    #[default]
    Page,
    RepoFile,
    Url,
}

impl LinkKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::RepoFile => "repo_file",
            Self::Url => "url",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, KbError> {
        match raw {
            "page" => Ok(Self::Page),
            "repo_file" => Ok(Self::RepoFile),
            "url" => Ok(Self::Url),
            other => Err(KbError::InvalidInput(format!(
                "unknown knowledge link kind `{other}`"
            ))),
        }
    }
}

impl fmt::Display for LinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Semantic relationship between a knowledge page and its link target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkRelation {
    #[default]
    Related,
    Child,
    Parent,
    SeeAlso,
    Supersedes,
    Reference,
}

impl LinkRelation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Related => "related",
            Self::Child => "child",
            Self::Parent => "parent",
            Self::SeeAlso => "see_also",
            Self::Supersedes => "supersedes",
            Self::Reference => "reference",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, KbError> {
        match raw {
            "related" => Ok(Self::Related),
            "child" => Ok(Self::Child),
            "parent" => Ok(Self::Parent),
            "see_also" => Ok(Self::SeeAlso),
            "supersedes" => Ok(Self::Supersedes),
            "reference" => Ok(Self::Reference),
            other => Err(KbError::InvalidInput(format!(
                "unknown knowledge link relation `{other}`"
            ))),
        }
    }
}

impl fmt::Display for LinkRelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub enum KbError {
    InvalidSlug(String),
    InvalidInput(String),
    QuotaExceeded { project_id: String, limit: usize },
    PageTooLarge { byte_len: usize, limit: usize },
    Fts5Unsupported(String),
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Other(String),
}

impl fmt::Display for KbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSlug(msg) => write!(f, "invalid knowledge slug: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid knowledge input: {msg}"),
            Self::QuotaExceeded { project_id, limit } => {
                write!(
                    f,
                    "knowledge quota exceeded for project `{project_id}` (max {limit} pages)"
                )
            }
            Self::PageTooLarge { byte_len, limit } => {
                write!(
                    f,
                    "knowledge page body too large ({byte_len} bytes > max {limit} bytes)"
                )
            }
            Self::Fts5Unsupported(msg) => write!(f, "SQLite FTS5 is not supported: {msg}"),
            Self::Io(err) => write!(f, "knowledge I/O error: {err}"),
            Self::Sqlite(err) => write!(f, "knowledge SQLite error: {err}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for KbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for KbError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rusqlite::Error> for KbError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}
