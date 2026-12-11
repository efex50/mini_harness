//! One-time, transactional, lossless JSON -> SQLite importer.
//!
//! Server-owned JSON files are renamed to `<file>.migrated.bak` (`0600`) only after the
//! corresponding SQLite transaction commits. The human-only `accounts/registry.json` file is
//! strictly read-only when explicitly supplied and is never mutated or renamed.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use harness_agent::accounts::Account;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;

use super::stores::{
    insert_schedule_tx, save_telegram_acl_tx, upsert_account_mirror_tx, upsert_chat_target_tx,
    upsert_handoff_tx, upsert_project_tx, upsert_token_tx,
};
use super::{
    ServerDb, read_regular_file_capped, refuse_symlink, refuse_symlink_parent, set_file_mode_0600,
    sync_parent_dir, u64_to_i64,
};
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::TokenRecord;
use crate::main_agent::schedule::MainSchedule;
use crate::main_agent::workflow::Handoff;
use crate::projects::{Project, valid_project_id};
use crate::telegram::acl::{ACL_DIR, ACL_FILE_NAME, ACL_MAX_BYTES, AclFile};
use crate::telegram::targets::ChatTargetEntry;

const MAX_IMPORT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHAT_TARGETS: usize = 4096;

/// Locations of legacy JSON files to inspect during one-time migration.
#[derive(Debug, Clone, Default)]
pub struct LegacyJsonPaths {
    pub projects: Option<PathBuf>,
    pub chat_targets: Option<PathBuf>,
    pub telegram_acl: Option<PathBuf>,
    pub schedules: Option<PathBuf>,
    pub handoffs_dir: Option<PathBuf>,
    pub handoffs_file: Option<PathBuf>,
    pub tokens: Option<PathBuf>,
    /// Optional explicit read-only path to `accounts/registry.json` (`accounts_mirror` table).
    /// This source file is NEVER mutated or renamed.
    pub accounts_registry: Option<PathBuf>,
}

impl LegacyJsonPaths {
    /// Derives legacy JSON paths under `data_dir` without touching `<data>/accounts`.
    pub fn from_data_dir(data_dir: &Path, token_store_path: Option<&Path>) -> Self {
        let acl_dir = data_dir.join(ACL_DIR);
        let main_dir = data_dir.join("main_agent");
        let telegram_acl = pick_preferred_existing(
            acl_dir.join(ACL_FILE_NAME),
            data_dir.join("telegram_acl.json"),
        );
        let chat_targets = pick_preferred_existing(
            acl_dir.join("chat_targets.json"),
            data_dir.join("chat_targets.json"),
        );
        let schedules = pick_preferred_existing(
            main_dir.join("schedules.json"),
            data_dir.join("schedules.json"),
        );
        Self {
            projects: Some(data_dir.join("projects.json")),
            chat_targets: Some(chat_targets),
            telegram_acl: Some(telegram_acl),
            schedules: Some(schedules),
            handoffs_dir: Some(main_dir.join("handoffs")),
            handoffs_file: Some(data_dir.join("handoffs.json")),
            tokens: token_store_path
                .map(Path::to_path_buf)
                .or_else(|| Some(data_dir.join("tokens.json"))),
            accounts_registry: None,
        }
    }
}

fn pick_preferred_existing(preferred: PathBuf, fallback: PathBuf) -> PathBuf {
    if preferred.symlink_metadata().is_ok() || fallback.symlink_metadata().is_err() {
        preferred
    } else {
        fallback
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainImportResult {
    pub imported: usize,
    pub skipped_existing_marker: bool,
    pub skipped_missing_source: bool,
    pub backup_paths: Vec<PathBuf>,
}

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

impl ImportReport {
    pub fn total_imported(&self) -> usize {
        self.projects.imported
            + self.chat_targets.imported
            + self.telegram_acl.imported
            + self.schedules.imported
            + self.handoffs.imported
            + self.tokens.imported
            + self.accounts_mirror.imported
    }
}

#[derive(Deserialize)]
struct ImportedTokenFile {
    version: u32,
    tokens: Vec<TokenRecord>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HandoffFilePayload {
    Map(BTreeMap<String, Handoff>),
    List(Vec<Handoff>),
}

#[derive(Deserialize)]
struct ImportedAccountsRegistry {
    version: u32,
    accounts: Vec<Account>,
}

fn has_import_marker(conn: &Connection, domain: &str) -> anyhow::Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM import_markers WHERE domain = ?1",
            [domain],
            |row| row.get(0),
        )
        .optional()
        .with_context(|| format!("failed to check import_markers for `{domain}`"))?;
    Ok(found.is_some())
}

fn record_import_marker(
    tx: &Transaction<'_>,
    domain: &str,
    source_path: &Path,
    imported_count: usize,
    imported_at: u64,
) -> anyhow::Result<()> {
    let count = u64_to_i64(imported_count as u64)?;
    let ts = u64_to_i64(imported_at)?;
    tx.execute(
        "INSERT INTO import_markers (domain, source_path, imported_count, imported_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![domain, source_path.to_string_lossy().as_ref(), count, ts],
    )
    .with_context(|| format!("failed to record import marker for `{domain}`"))?;
    Ok(())
}

pub fn migrated_backup_path(src: &Path) -> PathBuf {
    let mut os = src.as_os_str().to_owned();
    os.push(".migrated.bak");
    PathBuf::from(os)
}

fn rename_to_migrated_bak(src: &Path) -> anyhow::Result<PathBuf> {
    let bak = migrated_backup_path(src);
    refuse_symlink(src)?;
    refuse_symlink(&bak)?;
    if let Ok(meta) = std::fs::symlink_metadata(&bak)
        && !meta.file_type().is_file()
    {
        bail!(
            "migration backup path {} is not a regular file",
            bak.display()
        );
    }
    std::fs::rename(src, &bak).with_context(|| {
        format!(
            "failed to rename migrated JSON {} -> {}",
            src.display(),
            bak.display()
        )
    })?;
    set_file_mode_0600(&bak)?;
    sync_parent_dir(&bak);
    Ok(bak)
}

struct SingleFileSpec<'a> {
    domain: &'a str,
    max_bytes: u64,
    require_0600: bool,
    rename_after_commit: bool,
}

fn import_single_file<T>(
    db: &ServerDb,
    path: Option<&Path>,
    spec: SingleFileSpec<'_>,
    parse: impl FnOnce(&[u8], &Path) -> anyhow::Result<T>,
    insert_tx: impl FnOnce(&Transaction<'_>, &T, u64) -> anyhow::Result<usize>,
) -> anyhow::Result<DomainImportResult> {
    let Some(path) = path else {
        return Ok(DomainImportResult {
            skipped_missing_source: true,
            ..Default::default()
        });
    };
    if db.with_conn(|conn| has_import_marker(conn, spec.domain))? {
        return Ok(DomainImportResult {
            skipped_existing_marker: true,
            ..Default::default()
        });
    }
    let Some(bytes) = read_regular_file_capped(path, spec.max_bytes, spec.require_0600)? else {
        return Ok(DomainImportResult {
            skipped_missing_source: true,
            ..Default::default()
        });
    };
    let parsed = parse(&bytes, path)?;

    let now = now_unix();
    let inserted = db.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if has_import_marker(&tx, spec.domain)? {
            return Ok(None);
        }
        let count = insert_tx(&tx, &parsed, now)?;
        record_import_marker(&tx, spec.domain, path, count, now)?;
        tx.commit()?;
        Ok(Some(count))
    })?;

    let Some(imported) = inserted else {
        return Ok(DomainImportResult {
            skipped_existing_marker: true,
            ..Default::default()
        });
    };
    let backup_paths = if spec.rename_after_commit {
        vec![rename_to_migrated_bak(path)?]
    } else {
        Vec::new()
    };
    Ok(DomainImportResult {
        imported,
        backup_paths,
        ..Default::default()
    })
}

fn parse_optional_json<T: serde::de::DeserializeOwned + Default>(
    bytes: &[u8],
    path: &Path,
) -> anyhow::Result<T> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).with_context(|| format!("failed to parse {}", path.display()))
}

fn import_projects(db: &ServerDb, path: Option<&Path>) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "projects",
            max_bytes: MAX_IMPORT_BYTES,
            require_0600: false,
            rename_after_commit: true,
        },
        |bytes, p| {
            let map: BTreeMap<String, Project> = parse_optional_json(bytes, p)?;
            for (id, proj) in &map {
                ensure!(
                    id == &proj.id && valid_project_id(&proj.id),
                    "invalid project id `{id}` in {}",
                    p.display()
                );
            }
            Ok(map)
        },
        |tx, map, _| {
            let mut inserted = 0usize;
            for proj in map.values() {
                if upsert_project_tx(tx, proj, true)? {
                    inserted += 1;
                }
            }
            Ok(inserted)
        },
    )
}

fn import_chat_targets(db: &ServerDb, path: Option<&Path>) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "chat_targets",
            max_bytes: MAX_IMPORT_BYTES,
            require_0600: false,
            rename_after_commit: true,
        },
        |bytes, p| {
            let map: BTreeMap<String, ChatTargetEntry> = parse_optional_json(bytes, p)?;
            ensure!(
                map.len() <= MAX_CHAT_TARGETS,
                "too many chat targets in {}",
                p.display()
            );
            Ok(map)
        },
        |tx, map, _| {
            let mut inserted = 0usize;
            for (raw_key, entry) in map {
                if upsert_chat_target_tx(tx, raw_key, entry, true)? {
                    inserted += 1;
                }
            }
            Ok(inserted)
        },
    )
}

fn import_telegram_acl(db: &ServerDb, path: Option<&Path>) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "telegram_acl",
            max_bytes: ACL_MAX_BYTES,
            require_0600: true,
            rename_after_commit: true,
        },
        |bytes, p| {
            let acl: AclFile = serde_json::from_slice(bytes)
                .with_context(|| format!("invalid acl JSON in {}", p.display()))?;
            acl.validate()
                .map_err(|e| anyhow::anyhow!("invalid acl in {}: {e}", p.display()))?;
            Ok(acl)
        },
        |tx, acl, now| {
            save_telegram_acl_tx(tx, acl, now, true)?;
            Ok(acl.chats.len() + acl.users.len())
        },
    )
}

fn import_schedules(db: &ServerDb, path: Option<&Path>) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "schedules",
            max_bytes: MAX_IMPORT_BYTES,
            require_0600: false,
            rename_after_commit: true,
        },
        parse_optional_json::<Vec<MainSchedule>>,
        |tx, entries, _| {
            let mut count = 0usize;
            for entry in entries {
                if insert_schedule_tx(tx, entry, true)? {
                    count += 1;
                }
            }
            Ok(count)
        },
    )
}

fn collect_handoff_dir_entries(
    dir: &Path,
    out: &mut Vec<(PathBuf, Handoff)>,
) -> anyhow::Result<()> {
    refuse_symlink_parent(dir)?;
    refuse_symlink(dir)?;
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", dir.display())),
    };
    let mut paths = Vec::new();
    for entry in rd {
        let entry = entry.with_context(|| format!("failed to iterate {}", dir.display()))?;
        let p = entry.path();
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(".json") {
            continue;
        }
        if entry
            .file_type()
            .with_context(|| format!("failed to stat {}", p.display()))?
            .is_symlink()
        {
            bail!("refusing to follow symlink {}", p.display());
        }
        paths.push(p);
    }
    paths.sort();
    for p in paths {
        let Some(bytes) = read_regular_file_capped(&p, MAX_IMPORT_BYTES, false)? else {
            continue;
        };
        let handoff: Handoff = serde_json::from_slice(&bytes)
            .with_context(|| format!("failed to parse {}", p.display()))?;
        out.push((p, handoff));
    }
    Ok(())
}

fn import_handoffs(
    db: &ServerDb,
    dir: Option<&Path>,
    file: Option<&Path>,
) -> anyhow::Result<DomainImportResult> {
    if db.with_conn(|conn| has_import_marker(conn, "handoffs"))? {
        return Ok(DomainImportResult {
            skipped_existing_marker: true,
            ..Default::default()
        });
    }

    let mut source_files: Vec<PathBuf> = Vec::new();
    let mut collected: Vec<Handoff> = Vec::new();

    if let Some(f) = file
        && let Some(bytes) = read_regular_file_capped(f, MAX_IMPORT_BYTES, false)?
    {
        source_files.push(f.to_path_buf());
        if !bytes.iter().all(u8::is_ascii_whitespace) {
            let parsed: HandoffFilePayload = serde_json::from_slice(&bytes)
                .with_context(|| format!("failed to parse {}", f.display()))?;
            match parsed {
                HandoffFilePayload::Map(map) => collected.extend(map.into_values()),
                HandoffFilePayload::List(list) => collected.extend(list),
            }
        }
    }

    if let Some(d) = dir {
        let mut dir_entries = Vec::new();
        collect_handoff_dir_entries(d, &mut dir_entries)?;
        for (p, h) in dir_entries {
            source_files.push(p);
            collected.push(h);
        }
    }

    if source_files.is_empty() {
        return Ok(DomainImportResult {
            skipped_missing_source: true,
            ..Default::default()
        });
    }

    let marker_source = dir.or(file).unwrap_or_else(|| Path::new("handoffs"));
    let now = now_unix();
    let inserted = db.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if has_import_marker(&tx, "handoffs")? {
            return Ok(None);
        }
        let mut count = 0usize;
        for handoff in &collected {
            if upsert_handoff_tx(&tx, handoff, true)? {
                count += 1;
            }
        }
        record_import_marker(&tx, "handoffs", marker_source, count, now)?;
        tx.commit()?;
        Ok(Some(count))
    })?;

    let Some(imported) = inserted else {
        return Ok(DomainImportResult {
            skipped_existing_marker: true,
            ..Default::default()
        });
    };

    let mut backup_paths = Vec::with_capacity(source_files.len());
    for src in source_files {
        backup_paths.push(rename_to_migrated_bak(&src)?);
    }
    Ok(DomainImportResult {
        imported,
        backup_paths,
        ..Default::default()
    })
}

fn import_tokens(db: &ServerDb, path: Option<&Path>) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "tokens",
            max_bytes: MAX_IMPORT_BYTES,
            require_0600: true,
            rename_after_commit: true,
        },
        |bytes, p| {
            let parsed: ImportedTokenFile = serde_json::from_slice(bytes)
                .with_context(|| format!("failed to parse token store {}", p.display()))?;
            if parsed.version != 1 {
                bail!(
                    "unsupported token store version {} in {}",
                    parsed.version,
                    p.display()
                );
            }
            Ok(parsed)
        },
        |tx, parsed, _| {
            let mut count = 0usize;
            for rec in &parsed.tokens {
                if upsert_token_tx(tx, rec, true)? {
                    count += 1;
                }
            }
            Ok(count)
        },
    )
}

fn import_accounts_mirror(
    db: &ServerDb,
    path: Option<&Path>,
) -> anyhow::Result<DomainImportResult> {
    import_single_file(
        db,
        path,
        SingleFileSpec {
            domain: "accounts_mirror",
            max_bytes: MAX_IMPORT_BYTES,
            require_0600: false,
            // Human-only `<data>/accounts/registry.json` is NEVER mutated or renamed.
            rename_after_commit: false,
        },
        |bytes, p| {
            let reg: ImportedAccountsRegistry = serde_json::from_slice(bytes)
                .with_context(|| format!("failed to parse accounts registry {}", p.display()))?;
            if reg.version != 1 {
                bail!(
                    "unsupported accounts registry version {} in {}",
                    reg.version,
                    p.display()
                );
            }
            Ok(reg)
        },
        |tx, reg, now| {
            let mut count = 0usize;
            for account in &reg.accounts {
                if upsert_account_mirror_tx(tx, account, now, false)? {
                    count += 1;
                }
            }
            Ok(count)
        },
    )
}

/// Refreshes the read-only `accounts_mirror` table from an explicit `registry.json` path.
/// Never mutates or renames `registry_path`.
pub fn sync_accounts_mirror(db: &ServerDb, registry_path: &Path) -> anyhow::Result<usize> {
    let Some(bytes) = read_regular_file_capped(registry_path, MAX_IMPORT_BYTES, false)? else {
        return Ok(0);
    };
    let reg: ImportedAccountsRegistry = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "failed to parse accounts registry {}",
            registry_path.display()
        )
    })?;
    if reg.version != 1 {
        bail!(
            "unsupported accounts registry version {} in {}",
            reg.version,
            registry_path.display()
        );
    }
    let now = now_unix();
    db.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM accounts_mirror", params![])?;
        let mut count = 0usize;
        for account in &reg.accounts {
            if upsert_account_mirror_tx(&tx, account, now, false)? {
                count += 1;
            }
        }
        tx.commit()?;
        Ok(count)
    })
}

/// Runs one-time, idempotent, lossless JSON -> SQLite import for all server domains.
pub fn import_legacy_json(db: &ServerDb, layout: &LegacyJsonPaths) -> anyhow::Result<ImportReport> {
    Ok(ImportReport {
        projects: import_projects(db, layout.projects.as_deref())?,
        chat_targets: import_chat_targets(db, layout.chat_targets.as_deref())?,
        telegram_acl: import_telegram_acl(db, layout.telegram_acl.as_deref())?,
        schedules: import_schedules(db, layout.schedules.as_deref())?,
        handoffs: import_handoffs(
            db,
            layout.handoffs_dir.as_deref(),
            layout.handoffs_file.as_deref(),
        )?,
        tokens: import_tokens(db, layout.tokens.as_deref())?,
        accounts_mirror: import_accounts_mirror(db, layout.accounts_registry.as_deref())?,
    })
}
