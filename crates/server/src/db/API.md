<!-- synced_at: 9b87114 -->

### db

[Source](../../src/db.rs)

Keep database work synchronous inside the database callback. Re-entering the same database mutex from a callback can deadlock.

`pub use import::{ DomainImportResult, ImportReport, LegacyJsonPaths, import_legacy_json, sync_accounts_mirror, }`

```rust
pub const DB_FILE_NAME: &str;
```

#### ServerDb

Thread-safe SQLite store shared across server subsystems.

```rust
#[derive(Clone)]
pub struct ServerDb { /* opaque */ }
```

```rust
impl ServerDb {
    pub fn audit_index_count(&self) -> anyhow::Result<u64>;
    pub fn index_audit_record(&self, rec: &AuditRecord) -> anyhow::Result<bool>;
    pub fn index_audit_records(&self, records: &[AuditRecord]) -> anyhow::Result<usize>;
    pub fn query_audit_index(&self, q: &AuditQuery) -> anyhow::Result<Vec<AuditRecord>>;
}
```

```rust
impl ServerDb {
    pub fn load_projects(&self) -> anyhow::Result<BTreeMap<String, Project>>;
    pub fn upsert_project(&self, project: &Project) -> anyhow::Result<()>;
    pub fn delete_project(&self, id: &str) -> anyhow::Result<bool>;
    pub fn load_chat_targets(&self) -> anyhow::Result<BTreeMap<String, ChatTargetEntry>>;
    pub fn save_chat_targets(&self, map: &BTreeMap<String, ChatTargetEntry>) -> anyhow::Result<()>;
    pub fn load_telegram_acl(&self) -> anyhow::Result<AclFile>;
    pub fn save_telegram_acl(&self, acl: &AclFile) -> anyhow::Result<()>;
    pub fn load_schedules(&self) -> anyhow::Result<Vec<MainSchedule>>;
    pub fn save_schedules(&self, entries: &[MainSchedule]) -> anyhow::Result<()>;
    pub fn load_handoffs(&self) -> anyhow::Result<BTreeMap<String, Handoff>>;
    pub fn upsert_handoff(&self, handoff: &Handoff) -> anyhow::Result<()>;
    pub fn delete_handoff(&self, id: &str) -> anyhow::Result<bool>;
    pub fn load_tokens(&self) -> anyhow::Result<Vec<TokenRecord>>;
    pub fn save_tokens(&self, records: &[TokenRecord]) -> anyhow::Result<()>;
    pub fn load_accounts_mirror(&self) -> anyhow::Result<Vec<Account>>;
}
```

```rust
impl std::fmt::Debug for ServerDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl ServerDb {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self>;
    pub fn open_in_memory() -> anyhow::Result<Self>;
    pub fn path(&self) -> Option<&Path>;
    pub fn with_conn<T>( &self, f: impl FnOnce(&Connection) -> anyhow::Result<T>, ) -> anyhow::Result<T>;
    pub fn with_conn_mut<T>( &self, f: impl FnOnce(&mut Connection) -> anyhow::Result<T>, ) -> anyhow::Result<T>;
}
```

Related server types — [`AclFile`](../telegram/API.md#aclfile), [`AuditQuery`](../fleet/API.md#auditquery), [`AuditRecord`](../fleet/API.md#auditrecord), [`ChatTargetEntry`](../telegram/API.md#chattargetentry), [`Handoff`](../main_agent/API.md#handoff), [`MainSchedule`](../main_agent/API.md#mainschedule), [`Project`](../projects/API.md#project), [`TokenRecord`](../fleet/API.md#tokenrecord).

Workspace types → [crates/harness-agent/API.md#Account](../../../harness-agent/API.md#accounts-mod), [`AccountBackend`](../../../harness-agent/API.md#accounts-mod).

- The `projects` table stores `Project::confined` in its own column (schema v4, default 0). `bugs.db` is separate and versioned by [BugStore](../bugs/API.md#bugsstore).
- `load_accounts_mirror` (and `sync_accounts_mirror` writes) encode/decode `accounts_mirror.backend` via the strict family DB codec (`AccountBackend::as_db_str` / `AccountBackend::from_db_str`, rejecting unknown or non-lowercase strings with `FromSqlConversionFailure`).

### db::audit

[Source](../../src/db/audit.rs)

`audit.jsonl` remains the append-only authoritative log; this module indexes entries into SQLite `audit_index` for fast filtered queries.

```rust
impl AuditLog {
    pub fn open_with_db(path: impl Into<PathBuf>, db: Arc<ServerDb>) -> anyhow::Result<Self>;
    pub fn attach_db(&self, db: Arc<ServerDb>) -> anyhow::Result<usize>;
    pub fn sync_index_with_db(&self, db: &ServerDb) -> anyhow::Result<usize>;
    pub fn query_indexed(&self, q: &AuditQuery) -> anyhow::Result<Vec<AuditRecord>>;
    pub fn query_indexed_with_db( &self, db: &ServerDb, q: &AuditQuery, ) -> anyhow::Result<Vec<AuditRecord>>;
}
```

Related server types — [`AuditLog`](../fleet/API.md#auditlog), [`AuditQuery`](../fleet/API.md#auditquery), [`AuditRecord`](../fleet/API.md#auditrecord), [`ServerDb`](#serverdb).

### db::import

[Source](../../src/db/import.rs)

```rust
pub fn migrated_backup_path(src: &Path) -> PathBuf;
pub fn sync_accounts_mirror(db: &ServerDb, registry_path: &Path) -> anyhow::Result<usize>;
pub fn import_legacy_json(db: &ServerDb, layout: &LegacyJsonPaths) -> anyhow::Result<ImportReport>;
```

- `sync_accounts_mirror` — Refreshes the read-only `accounts_mirror` table from an explicit `registry.json` path. Never mutates or renames `registry_path`.

#### LegacyJsonPaths

Locations of legacy JSON files to inspect during one-time migration.

```rust
#[derive(Debug, Clone, Default)]
pub struct LegacyJsonPaths {
    pub projects: Option<PathBuf>,
    pub chat_targets: Option<PathBuf>,
    pub telegram_acl: Option<PathBuf>,
    pub schedules: Option<PathBuf>,
    pub handoffs_dir: Option<PathBuf>,
    pub handoffs_file: Option<PathBuf>,
    pub tokens: Option<PathBuf>,
    pub accounts_registry: Option<PathBuf>,
}
```

```rust
impl LegacyJsonPaths {
    pub fn from_data_dir(data_dir: &Path, token_store_path: Option<&Path>) -> Self;
}
```

#### DomainImportResult

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainImportResult {
    pub imported: usize,
    pub skipped_existing_marker: bool,
    pub skipped_missing_source: bool,
    pub backup_paths: Vec<PathBuf>,
}
```

#### ImportReport

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub projects: DomainImportResult,
    pub chat_targets: DomainImportResult,
    pub telegram_acl: DomainImportResult,
    pub schedules: DomainImportResult,
    pub handoffs: DomainImportResult,
    pub tokens: DomainImportResult,
    pub accounts_mirror: DomainImportResult,
}
```

```rust
impl ImportReport {
    pub fn total_imported(&self) -> usize;
}
```

Related server types — [`ServerDb`](#serverdb).

### db::migrations

[Source](../../src/db/migrations.rs)

```rust
pub const LATEST_VERSION: u32 = 4;
pub fn backup_path(db_path: &Path, version: u32) -> PathBuf;
pub fn migrate(conn: &mut Connection, db_path: Option<&Path>) -> anyhow::Result<()>;
pub fn current_version(conn: &Connection) -> anyhow::Result<u32>;
pub fn list_applied_migrations(conn: &Connection) -> anyhow::Result<Vec<(u32, String, u64)>>;
pub fn create_backup( conn: &mut Connection, db_path: &Path, current_version: u32, ) -> anyhow::Result<PathBuf>;
```

