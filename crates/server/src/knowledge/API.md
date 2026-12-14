<!-- synced_at: 91fc918 -->

### knowledge

[Source](../../src/knowledge/mod.rs)

`pub use bootstrap::{ BootstrapDocInput, BootstrapReport, MAX_BOOTSTRAP_FILE_BYTES, MAX_BOOTSTRAP_FILES, bootstrap_project_docs, crate_doc_slug, ingest_bootstrap_docs, }`

`pub use chunk::{ChunkedPage, chunk_page, split_body, split_markdown}`

`pub use sanitize::{ escape_data_close, extract_wiki_links, format_knowledge_data_block, format_knowledge_page_block, sanitize_actor_id, sanitize_fts_query, sanitize_text, sanitize_title, truncate_utf8_bytes, validate_project_id, validate_repo_file_ref, validate_slug, validate_url_ref, }`

`pub use store::{ BacklinkEntry, DeletedPageMeta, EvictedPage, HandoffIngestInput, HandoffIngestOutcome, KnowledgeStore, PageLinkInput, PageLinksView, ResolvedLink, SearchHit, TraversalNode, UpsertOutcome, UpsertPage, UpsertPageMeta, WikiIndexEntry, WikiLink, WikiPage, }`

```rust
pub const KB_DB_FILENAME: &str;
pub const MAX_PAGE_BYTES: usize;
pub const SOFT_SPLIT_WARNING_BYTES: usize;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_PAGES_PER_PROJECT: usize = 256;
pub const MAX_LINKS_PER_PAGE: usize = 64;
pub const MAX_FTS_QUERY_BYTES: usize = 256;
pub const MAX_FTS_QUERY_TERMS: usize = 16;
```

- `MAX_PAGES_PER_PROJECT` — Maximum pages retained per project before eviction or quota refusal.
- `MAX_FTS_QUERY_BYTES` — Maximum FTS5 query input size in UTF-8 bytes before truncation.

#### PageKind

Category of a wiki page. Only `handoff` and `changelog` pages are eligible for automatic LRU eviction when a project reaches `MAX_PAGES_PER_PROJECT`.

```rust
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
```

```rust
impl PageKind {
    pub const fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Result<Self, KbError>;
    pub const fn is_evictable(self) -> bool;
}
```

```rust
impl fmt::Display for PageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### PageSource

Provenance of a write to the knowledge base.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageSource {
    Manual,
    Bootstrap,
    Handoff,
    Auto,
}
```

```rust
impl PageSource {
    pub const fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Result<Self, KbError>;
    pub const fn is_automatic(self) -> bool;
}
```

```rust
impl fmt::Display for PageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### AuthorRole

Authenticated role of the caller that created or updated a knowledge page or link.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorRole {
    Main,
    Manager,
    Worker,
    Human,
    System,
}
```

```rust
impl AuthorRole {
    pub const fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Result<Self, KbError>;
}
```

```rust
impl fmt::Display for AuthorRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### LinkKind

Target kind of a structured knowledge link.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    Page,
    RepoFile,
    Url,
}
```

```rust
impl LinkKind {
    pub const fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Result<Self, KbError>;
}
```

```rust
impl fmt::Display for LinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### LinkRelation

Semantic relationship between a knowledge page and its link target.

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkRelation {
    Related,
    Child,
    Parent,
    SeeAlso,
    Supersedes,
    Reference,
}
```

```rust
impl LinkRelation {
    pub const fn as_str(self) -> &'static str;
    pub fn parse(raw: &str) -> Result<Self, KbError>;
}
```

```rust
impl fmt::Display for LinkRelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

#### KbError

```rust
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
```

```rust
impl fmt::Display for KbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
```

```rust
impl std::error::Error for KbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)>;
}
```

```rust
impl From<std::io::Error> for KbError {
    fn from(err: std::io::Error) -> Self;
}
```

```rust
impl From<rusqlite::Error> for KbError {
    fn from(err: rusqlite::Error) -> Self;
}
```

Related server types — [`Handoff`](../main_agent/API.md#handoff), [`Runbook`](../fleet/API.md#runbook).

Workspace types → [crates/workflow-core/API.md#Decision](../../../workflow-core/API.md#state-types-design_looptypes), [crates/harness-core/API.md#Url](../../../harness-core/API.md#url).

### knowledge::bootstrap

[Source](../../src/knowledge/bootstrap.rs)

Scans the root `architecture.md`, each crate's `ARCHITECTURE.md`, `API.md` and legacy `architecture.md`, and `src/**/ARCH.md` / `src/**/API.md` up to depth 4 (local disk, or remote via fleet `files/list` + `files/read`). Every file passes the regular-file / no-symlink-escape / size / UTF-8 checks; at most `MAX_BOOTSTRAP_FILES` documents.

```rust
pub const MAX_BOOTSTRAP_FILE_BYTES: u64;
pub const MAX_BOOTSTRAP_FILES: usize = 64;
pub fn bootstrap_project_docs( store: &KnowledgeStore, project_id: &str, project_root: &Path, ) -> Result<BootstrapReport, KbError>;
pub fn ingest_bootstrap_docs( store: &KnowledgeStore, project_id: &str, docs: Vec<BootstrapDocInput>, rejected: Vec<String>, extra_scanned: usize, ) -> Result<BootstrapReport, KbError>;
pub fn crate_doc_slug(crate_name: &str) -> Result<String, KbError>;
```

#### BootstrapReport

Summary of one `bootstrap_project_docs` pass (metadata only; never carries file contents).

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BootstrapReport {
    pub scanned: usize,
    pub ingested: usize,
    pub unchanged: usize,
    pub rejected: Vec<String>,
    pub pages: Vec<UpsertPageMeta>,
    pub evicted: Vec<EvictedPage>,
}
```

#### BootstrapDocInput

Pre-fetched architecture document for `ingest_bootstrap_docs` (used for both local scans and remote worker fetches via `files/list` + `files/read`).

```rust
#[derive(Debug, Clone)]
pub struct BootstrapDocInput {
    pub base_slug: String,
    pub rel_path: String,
    pub raw_text: String,
}
```

Related server types — [`EvictedPage`](#evictedpage), [`KbError`](#kberror), [`KnowledgeStore`](#knowledgestore), [`UpsertPageMeta`](#upsertpagemeta).

### knowledge::chunk

[Source](../../src/knowledge/chunk.rs)

```rust
pub fn chunk_page(base_slug: &str, title: &str, body: &str) -> Vec<ChunkedPage>;
pub fn split_markdown( base_slug: &str, title: &str, body: &str, max_bytes: usize, ) -> Vec<ChunkedPage>;
pub fn split_body(body: &str, max_bytes: usize) -> Vec<String>;
```

#### ChunkedPage

One page chunk ready for persistence.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedPage {
    pub slug: String,
    pub parent_slug: Option<String>,
    pub title: String,
    pub body: String,
}
```

### knowledge::sanitize

[Source](../../src/knowledge/sanitize.rs)

```rust
pub fn validate_slug(slug: &str) -> Result<(), KbError>;
pub fn validate_project_id(project_id: &str) -> Result<(), KbError>;
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str;
pub fn sanitize_text(raw: &str) -> String;
pub fn sanitize_title(raw: &str) -> String;
pub fn sanitize_actor_id(raw: &str) -> String;
pub fn validate_repo_file_ref(raw: &str) -> Result<String, KbError>;
pub fn validate_url_ref(raw: &str) -> Result<String, KbError>;
pub fn extract_wiki_links( default_project_id: &str, body: &str, ) -> Vec<(String, String, Option<String>)>;
pub fn sanitize_fts_query(raw: &str) -> Option<String>;
pub fn escape_data_close(content: &str) -> String;
pub fn format_knowledge_data_block( project: &str, slug: &str, kind: &str, sha: &str, body: &str, ) -> String;
pub fn format_knowledge_page_block(page: &WikiPage, links: &PageLinksView) -> String;
```

Related server types — [`KbError`](#kberror), [`PageLinksView`](#pagelinksview), [`WikiPage`](#wikipage).

### knowledge::store module

[Source](../../src/knowledge/store.rs)

SQLite FTS5 is required. `KbError` covers input validation, page-size and quota failures as well as SQLite and I/O errors. Automatic sources can evict eligible handoff or changelog entries. Attribution comes from authenticated context.

#### KnowledgeStore

Thread-safe SQLite FTS5 store for project wiki pages.

```rust
pub struct KnowledgeStore { /* opaque */ }
```

```rust
impl std::fmt::Debug for KnowledgeStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl KnowledgeStore {
    pub fn open_in_memory() -> Result<Self, KbError>;
    pub fn open_in_data_dir(data_dir: &Path) -> Result<Self, KbError>;
    pub fn open(path: impl AsRef<Path>) -> Result<Self, KbError>;
    pub fn path(&self) -> Option<&Path>;
    pub fn upsert_page(&self, req: UpsertPage) -> Result<UpsertOutcome, KbError>;
    pub fn delete_page( &self, project_id: &str, slug: &str, ) -> Result<Option<DeletedPageMeta>, KbError>;
    pub fn get_page(&self, project_id: &str, slug: &str) -> Result<Option<WikiPage>, KbError>;
    pub fn get_page_sha256(&self, project_id: &str, slug: &str) -> Result<Option<String>, KbError>;
    pub fn project_index(&self, project_id: &str) -> Result<Vec<WikiIndexEntry>, KbError>;
    pub fn all_index(&self, limit: usize) -> Result<Vec<WikiIndexEntry>, KbError>;
    pub fn search( &self, query: &str, project_id: Option<&str>, limit: usize, ) -> Result<Vec<SearchHit>, KbError>;
    pub fn search_filtered( &self, query: &str, project_id: Option<&str>, kind: Option<PageKind>, limit: usize, ) -> Result<Vec<SearchHit>, KbError>;
    pub fn add_link( &self, source_project_id: &str, source_slug: &str, link: PageLinkInput, actor_id: &str, actor_role: AuthorRole, ) -> Result<WikiLink, KbError>;
    pub fn remove_link( &self, source_project_id: &str, source_slug: &str, link_kind: LinkKind, target_project_id: Option<&str>, target_slug: Option<&str>, target_ref: Option<&str>, ) -> Result<bool, KbError>;
    pub fn get_page_links(&self, project_id: &str, slug: &str) -> Result<PageLinksView, KbError>;
    pub fn traverse_links( &self, project_id: &str, slug: &str, max_depth: usize, ) -> Result<Vec<TraversalNode>, KbError>;
    pub fn ingest_handoff( &self, input: HandoffIngestInput, ) -> Result<HandoffIngestOutcome, KbError>;
}
```

- `delete_page` — Deletes `(project_id, slug)` and returns its metadata if a row existed.
- `get_page_sha256` — Returns the stored SHA-256 hex digest for `(project_id, slug)`, if present.
- `project_index` — Returns metadata for all pages belonging to `project_id`.
- `all_index` — Returns metadata for pages across all projects, bounded by `limit`.
- `remove_link` — Removes matching link(s) from `(source_project_id, source_slug)`. Returns `true` if deleted.

#### PageLinkInput

Structured link input supplied when creating/updating a page or calling `KnowledgeStore::add_link`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageLinkInput {
    #[serde(default)]
    pub link_kind: LinkKind,
    #[serde(default)]
    pub relation: LinkRelation,
    pub target_project_id: Option<String>,
    pub target_slug: Option<String>,
    pub target_ref: Option<String>,
    pub label: Option<String>,
}
```

#### WikiLink

Persisted outgoing link row from `wiki_links`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiLink {
    pub link_kind: LinkKind,
    pub relation: LinkRelation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub auto_extracted: bool,
    pub added_by: String,
    pub author_role: AuthorRole,
    pub created_at: u64,
}
```

#### ResolvedLink

Outgoing link resolved against `wiki_pages` (for `page` links).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedLink {
    pub link_kind: LinkKind,
    pub relation: LinkRelation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub auto_extracted: bool,
    pub added_by: String,
    pub author_role: AuthorRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_exists: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_title: Option<String>,
}
```

#### BacklinkEntry

Incoming link pointing to a target wiki page.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BacklinkEntry {
    pub source_project_id: String,
    pub source_slug: String,
    pub source_title: String,
    pub source_kind: PageKind,
    pub relation: LinkRelation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub added_by: String,
    pub author_role: AuthorRole,
}
```

#### PageLinksView

Full structural view of a page's hierarchy and outgoing/incoming links.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageLinksView {
    pub project_id: String,
    pub slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<WikiIndexEntry>,
    pub children: Vec<WikiIndexEntry>,
    pub outgoing: Vec<ResolvedLink>,
    pub backlinks: Vec<BacklinkEntry>,
}
```

#### TraversalNode

One node visited during `KnowledgeStore::traverse_links`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TraversalNode {
    pub depth: usize,
    pub project_id: String,
    pub slug: String,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<PageKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_role: Option<AuthorRole>,
    pub via_relation: LinkRelation,
}
```

#### UpsertPage

Request payload for inserting or updating a single wiki page (`<= 16 KiB`).

```rust
#[derive(Debug, Clone)]
pub struct UpsertPage {
    pub project_id: String,
    pub slug: String,
    pub parent_slug: Option<String>,
    pub kind: PageKind,
    pub title: String,
    pub body: String,
    pub source: PageSource,
    pub source_ref: Option<String>,
    pub actor_id: Option<String>,
    pub actor_role: Option<AuthorRole>,
    pub links: Option<Vec<PageLinkInput>>,
}
```

#### WikiPage

Full wiki page returned by `KnowledgeStore::get_page`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WikiPage {
    pub project_id: String,
    pub slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_slug: Option<String>,
    pub kind: PageKind,
    pub title: String,
    pub body: String,
    pub sha256: String,
    pub byte_len: usize,
    pub source: PageSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    pub added_by: String,
    pub author_role: AuthorRole,
    pub updated_by: String,
    pub updated_role: AuthorRole,
    pub created_at: u64,
    pub updated_at: u64,
}
```

#### WikiIndexEntry

Metadata-only entry returned by `KnowledgeStore::project_index`.

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WikiIndexEntry {
    pub project_id: String,
    pub slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_slug: Option<String>,
    pub kind: PageKind,
    pub title: String,
    pub sha256: String,
    pub byte_len: usize,
    pub source: PageSource,
    pub added_by: String,
    pub author_role: AuthorRole,
    pub updated_by: String,
    pub updated_role: AuthorRole,
    pub created_at: u64,
    pub updated_at: u64,
    pub link_count: usize,
}
```

#### SearchHit

Ranked FTS5 match returned by `KnowledgeStore::search`.

```rust
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    pub project_id: String,
    pub slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_slug: Option<String>,
    pub kind: PageKind,
    pub title: String,
    pub sha256: String,
    pub byte_len: usize,
    pub source: PageSource,
    pub added_by: String,
    pub author_role: AuthorRole,
    pub updated_by: String,
    pub updated_role: AuthorRole,
    pub created_at: u64,
    pub updated_at: u64,
    pub score: f64,
    pub snippet: String,
}
```

#### UpsertPageMeta

Metadata-only record describing an upserted page (safe for audit logging; never carries body).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpsertPageMeta {
    pub project_id: String,
    pub slug: String,
    pub kind: PageKind,
    pub sha256: String,
    pub byte_len: usize,
    pub source: PageSource,
    pub added_by: String,
    pub author_role: AuthorRole,
    pub updated_by: String,
    pub updated_role: AuthorRole,
    pub link_count: usize,
}
```

#### EvictedPage

Metadata-only record describing an evicted page (safe for audit logging).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvictedPage {
    pub project_id: String,
    pub slug: String,
    pub kind: PageKind,
    pub byte_len: usize,
    pub source: PageSource,
}
```

#### DeletedPageMeta

Metadata-only record describing a deleted page (safe for audit logging).

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletedPageMeta {
    pub project_id: String,
    pub slug: String,
    pub kind: PageKind,
    pub byte_len: usize,
    pub source: PageSource,
}
```

#### UpsertOutcome

Result of `KnowledgeStore::upsert_page`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub page: UpsertPageMeta,
    pub unchanged: bool,
    pub evicted: Vec<EvictedPage>,
}
```

#### HandoffIngestInput

Input for `KnowledgeStore::ingest_handoff`.

```rust
#[derive(Debug, Clone)]
pub struct HandoffIngestInput {
    pub project_id: String,
    pub handoff_id: String,
    pub title: String,
    pub body: String,
    pub timestamp_secs: u64,
    pub actor_id: Option<String>,
    pub actor_role: Option<AuthorRole>,
}
```

#### HandoffIngestOutcome

Result of `KnowledgeStore::ingest_handoff`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffIngestOutcome {
    pub pages: Vec<UpsertPageMeta>,
    pub evicted: Vec<EvictedPage>,
}
```

Related server types — [`AuthorRole`](#authorrole), [`KbError`](#kberror), [`LinkKind`](#linkkind), [`LinkRelation`](#linkrelation), [`PageKind`](#pagekind), [`PageSource`](#pagesource).

