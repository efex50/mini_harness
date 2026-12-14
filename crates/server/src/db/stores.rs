//! Typed SQLite persistence helpers for server stores.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::BTreeMap;

use anyhow::bail;
use harness_agent::accounts::{Account, AccountBackend};
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};

use super::{ServerDb, i64_to_u64, u64_to_i64};
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::{AdminLevel, Role, TokenRecord, TokenScope, TokenStatus};
use crate::main_agent::schedule::MainSchedule;
use crate::main_agent::workflow::{Handoff, HandoffState, PendingAsk};
use crate::projects::{EscapePolicy, ManagerSpec, Project, ProjectPermission, ProjectStatus};
use crate::provision::Origin;
use crate::telegram::acl::{AclFile, ChatEntry, UserEntry};
use crate::telegram::targets::{ChatTarget, ChatTargetEntry, parse_key, valid_target};
use workflow_core::{Outcome, WorkflowStep};

fn project_status_to_str(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Active => "active",
        ProjectStatus::Paused => "paused",
        ProjectStatus::Archived => "archived",
    }
}

fn parse_project_status(raw: &str) -> rusqlite::Result<ProjectStatus> {
    match raw {
        "active" => Ok(ProjectStatus::Active),
        "paused" => Ok(ProjectStatus::Paused),
        "archived" => Ok(ProjectStatus::Archived),
        other => Err(invalid_text_col(
            4,
            format!("unknown project status `{other}`"),
        )),
    }
}

fn handoff_state_to_str(state: HandoffState) -> &'static str {
    match state {
        HandoffState::Running => "running",
        HandoffState::AwaitingHuman => "awaiting_human",
        HandoffState::Done => "done",
        HandoffState::Failed => "failed",
        HandoffState::Cancelled => "cancelled",
    }
}

fn parse_handoff_state(raw: &str) -> rusqlite::Result<HandoffState> {
    match raw {
        "running" => Ok(HandoffState::Running),
        "awaiting_human" => Ok(HandoffState::AwaitingHuman),
        "done" => Ok(HandoffState::Done),
        "failed" => Ok(HandoffState::Failed),
        "cancelled" => Ok(HandoffState::Cancelled),
        other => Err(invalid_text_col(
            5,
            format!("unknown handoff state `{other}`"),
        )),
    }
}

fn parse_token_status(raw: &str) -> rusqlite::Result<TokenStatus> {
    match raw {
        "active" => Ok(TokenStatus::Active),
        "frozen" => Ok(TokenStatus::Frozen),
        "revoked" => Ok(TokenStatus::Revoked),
        other => Err(invalid_text_col(
            3,
            format!("unknown token status `{other}`"),
        )),
    }
}

fn parse_account_backend(raw: &str) -> rusqlite::Result<AccountBackend> {
    match raw {
        "claude" => Ok(AccountBackend::Claude),
        "agy" => Ok(AccountBackend::Agy),
        "chatgpt" => Ok(AccountBackend::Chatgpt),
        other => Err(invalid_text_col(
            1,
            format!("unknown account backend `{other}`"),
        )),
    }
}

fn invalid_text_col(col: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, msg)),
    )
}

fn parse_json_col<T: serde::de::DeserializeOwned>(col: usize, raw: &str) -> rusqlite::Result<T> {
    serde_json::from_str(raw).map_err(|e| invalid_text_col(col, e.to_string()))
}

fn i64_to_u32(col: usize, v: i64) -> rusqlite::Result<u32> {
    u32::try_from(v).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("integer {v} out of u32 range"),
            )),
        )
    })
}

fn project_from_row(row: &Row<'_>) -> rusqlite::Result<Project> {
    let status_raw: String = row.get(4)?;
    let manager_json: String = row.get(9)?;
    let permission_json: String = row.get(10)?;
    let escape_json: String = row.get(11)?;
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        worker_id: row.get(2)?,
        subdir: row.get(3)?,
        status: parse_project_status(&status_raw)?,
        manager_session_id: row.get(5)?,
        workflow_default: row.get(6)?,
        created_by: row.get(7)?,
        created_at: i64_to_u64(row.get(8)?)?,
        manager: parse_json_col::<ManagerSpec>(9, &manager_json)?,
        permission: parse_json_col::<ProjectPermission>(10, &permission_json)?,
        escape: parse_json_col::<EscapePolicy>(11, &escape_json)?,
    })
}

pub(crate) fn upsert_project_tx(
    tx: &Transaction<'_>,
    project: &Project,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let manager_json = serde_json::to_string(&project.manager)?;
    let permission_json = serde_json::to_string(&project.permission)?;
    let escape_json = serde_json::to_string(&project.escape)?;
    let created_at = u64_to_i64(project.created_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO projects (
            id, name, worker_id, subdir, status, manager_session_id,
            workflow_default, created_by, created_at, manager_json,
            permission_json, escape_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
    } else {
        "INSERT INTO projects (
            id, name, worker_id, subdir, status, manager_session_id,
            workflow_default, created_by, created_at, manager_json,
            permission_json, escape_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            worker_id = excluded.worker_id,
            subdir = excluded.subdir,
            status = excluded.status,
            manager_session_id = excluded.manager_session_id,
            workflow_default = excluded.workflow_default,
            created_by = excluded.created_by,
            created_at = excluded.created_at,
            manager_json = excluded.manager_json,
            permission_json = excluded.permission_json,
            escape_json = excluded.escape_json"
    };
    let changed = tx.execute(
        sql,
        params![
            project.id,
            project.name,
            project.worker_id,
            project.subdir,
            project_status_to_str(project.status),
            project.manager_session_id,
            project.workflow_default,
            project.created_by,
            created_at,
            manager_json,
            permission_json,
            escape_json,
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn upsert_chat_target_tx(
    tx: &Transaction<'_>,
    raw_key: &str,
    entry: &ChatTargetEntry,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let Some((chat_id, thread_id)) = parse_key(raw_key) else {
        bail!("invalid chat target key `{raw_key}`");
    };
    if !valid_target(&entry.target) {
        bail!("invalid project id for chat target `{raw_key}`");
    }
    let (kind, project_id) = match &entry.target {
        ChatTarget::Main => ("main", None),
        ChatTarget::Project { project_id } => ("project", Some(project_id.as_str())),
    };
    let set_at = u64_to_i64(entry.set_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO chat_targets (
            target_key, chat_id, thread_id, kind, project_id, set_by, set_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
    } else {
        "INSERT INTO chat_targets (
            target_key, chat_id, thread_id, kind, project_id, set_by, set_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(target_key) DO UPDATE SET
            chat_id = excluded.chat_id,
            thread_id = excluded.thread_id,
            kind = excluded.kind,
            project_id = excluded.project_id,
            set_by = excluded.set_by,
            set_at = excluded.set_at"
    };
    let changed = tx.execute(
        sql,
        params![
            raw_key,
            chat_id,
            thread_id,
            kind,
            project_id,
            entry.set_by,
            set_at,
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn save_telegram_acl_tx(
    tx: &Transaction<'_>,
    acl: &AclFile,
    updated_at: u64,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    acl.validate().map_err(|e| anyhow::anyhow!(e))?;
    let chats_json = serde_json::to_string(&acl.chats)?;
    let users_json = serde_json::to_string(&acl.users)?;
    let updated_at = u64_to_i64(updated_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO telegram_acl_state (
            id, version, chats_json, users_json, updated_at
         ) VALUES (1, ?1, ?2, ?3, ?4)"
    } else {
        "INSERT INTO telegram_acl_state (
            id, version, chats_json, users_json, updated_at
         ) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
            version = excluded.version,
            chats_json = excluded.chats_json,
            users_json = excluded.users_json,
            updated_at = excluded.updated_at"
    };
    let changed = tx.execute(
        sql,
        params![i64::from(acl.version), chats_json, users_json, updated_at],
    )?;
    Ok(changed > 0)
}

pub(crate) fn insert_schedule_tx(
    tx: &Transaction<'_>,
    schedule: &MainSchedule,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let next_fire_unix = u64_to_i64(schedule.next_fire_unix)?;
    let interval_secs = schedule.interval_secs.map(u64_to_i64).transpose()?;
    let created_at = u64_to_i64(schedule.created_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO schedules (
            id, label, prompt, next_fire_unix, interval_secs,
            reply_chat_id, created_by, level, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    } else {
        "INSERT INTO schedules (
            id, label, prompt, next_fire_unix, interval_secs,
            reply_chat_id, created_by, level, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
    };
    let changed = tx.execute(
        sql,
        params![
            schedule.id,
            schedule.label,
            schedule.prompt,
            next_fire_unix,
            interval_secs,
            schedule.reply_chat_id,
            schedule.created_by,
            schedule.level.as_str(),
            created_at,
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn upsert_handoff_tx(
    tx: &Transaction<'_>,
    handoff: &Handoff,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let workflow_state_json = serde_json::to_string(&handoff.workflow_state)?;
    let outcome_json = handoff
        .outcome
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let asks_json = serde_json::to_string(&handoff.asks)?;
    let outstanding_json = serde_json::to_string(&handoff.outstanding)?;
    let origin_json = serde_json::to_string(&handoff.origin)?;
    let timeout_secs = handoff.timeout_secs.map(u64_to_i64).transpose()?;
    let created_at = u64_to_i64(handoff.created_at)?;
    let updated_at = u64_to_i64(handoff.updated_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO handoffs (
            id, workflow, project_id, title, panel, state,
            workflow_state_json, outcome_json, asks_json, outstanding_json,
            origin_json, reply_chat_id, created_at, updated_at, timeout_secs
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
    } else {
        "INSERT INTO handoffs (
            id, workflow, project_id, title, panel, state,
            workflow_state_json, outcome_json, asks_json, outstanding_json,
            origin_json, reply_chat_id, created_at, updated_at, timeout_secs
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(id) DO UPDATE SET
            workflow = excluded.workflow,
            project_id = excluded.project_id,
            title = excluded.title,
            panel = excluded.panel,
            state = excluded.state,
            workflow_state_json = excluded.workflow_state_json,
            outcome_json = excluded.outcome_json,
            asks_json = excluded.asks_json,
            outstanding_json = excluded.outstanding_json,
            origin_json = excluded.origin_json,
            reply_chat_id = excluded.reply_chat_id,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            timeout_secs = excluded.timeout_secs"
    };
    let changed = tx.execute(
        sql,
        params![
            handoff.id,
            handoff.workflow,
            handoff.project_id,
            handoff.title,
            handoff.panel,
            handoff_state_to_str(handoff.state),
            workflow_state_json,
            outcome_json,
            asks_json,
            outstanding_json,
            origin_json,
            handoff.reply_chat_id,
            created_at,
            updated_at,
            timeout_secs,
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn upsert_token_tx(
    tx: &Transaction<'_>,
    rec: &TokenRecord,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let created_at = u64_to_i64(rec.created_at)?;
    let last_used_at = rec.last_used_at.map(u64_to_i64).transpose()?;
    let expires_at = rec.expires_at.map(u64_to_i64).transpose()?;
    let scope_json = rec.scope.as_ref().map(serde_json::to_string).transpose()?;
    let allowed_tags_json = serde_json::to_string(&rec.allowed_tags)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO tokens (
            id, name, role, status, secret_hash, created_at,
            last_used_at, last_used_peer, expires_at, scope_json,
            admin_level, enroll, bound_worker, max_uses, uses_count,
            debug_unlimited, activation, allowed_tags_json,
            reactivate_worker_id, require_approval
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
    } else {
        "INSERT INTO tokens (
            id, name, role, status, secret_hash, created_at,
            last_used_at, last_used_peer, expires_at, scope_json,
            admin_level, enroll, bound_worker, max_uses, uses_count,
            debug_unlimited, activation, allowed_tags_json,
            reactivate_worker_id, require_approval
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            role = excluded.role,
            status = excluded.status,
            secret_hash = excluded.secret_hash,
            created_at = excluded.created_at,
            last_used_at = excluded.last_used_at,
            last_used_peer = excluded.last_used_peer,
            expires_at = excluded.expires_at,
            scope_json = excluded.scope_json,
            admin_level = excluded.admin_level,
            enroll = excluded.enroll,
            bound_worker = excluded.bound_worker,
            max_uses = excluded.max_uses,
            uses_count = excluded.uses_count,
            debug_unlimited = excluded.debug_unlimited,
            activation = excluded.activation,
            allowed_tags_json = excluded.allowed_tags_json,
            reactivate_worker_id = excluded.reactivate_worker_id,
            require_approval = excluded.require_approval"
    };
    let changed = tx.execute(
        sql,
        params![
            rec.id,
            rec.name,
            rec.role.to_string(),
            rec.status.to_string(),
            rec.secret_hash,
            created_at,
            last_used_at,
            rec.last_used_peer,
            expires_at,
            scope_json,
            rec.admin_level.map(AdminLevel::as_str),
            i64::from(rec.enroll),
            rec.bound_worker,
            rec.max_uses.map(i64::from),
            i64::from(rec.uses_count),
            i64::from(rec.debug_unlimited),
            i64::from(rec.activation),
            allowed_tags_json,
            rec.reactivate_worker_id,
            rec.require_approval.map(i64::from),
        ],
    )?;
    Ok(changed > 0)
}

pub(crate) fn upsert_account_mirror_tx(
    tx: &Transaction<'_>,
    account: &Account,
    synced_at: u64,
    or_ignore: bool,
) -> anyhow::Result<bool> {
    let tags_json = serde_json::to_string(&account.tags)?;
    let created_at = u64_to_i64(account.created_at)?;
    let synced_at = u64_to_i64(synced_at)?;
    let sql = if or_ignore {
        "INSERT OR IGNORE INTO accounts_mirror (
            name, backend, tags_json, enabled, created_at, priority, synced_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
    } else {
        "INSERT INTO accounts_mirror (
            name, backend, tags_json, enabled, created_at, priority, synced_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET
            backend = excluded.backend,
            tags_json = excluded.tags_json,
            enabled = excluded.enabled,
            created_at = excluded.created_at,
            priority = excluded.priority,
            synced_at = excluded.synced_at"
    };
    let changed = tx.execute(
        sql,
        params![
            account.name,
            account.backend.label(),
            tags_json,
            i64::from(account.enabled),
            created_at,
            i64::from(account.priority),
            synced_at,
        ],
    )?;
    Ok(changed > 0)
}

impl ServerDb {
    pub fn load_projects(&self) -> anyhow::Result<BTreeMap<String, Project>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, worker_id, subdir, status, manager_session_id,
                        workflow_default, created_by, created_at, manager_json,
                        permission_json, escape_json
                 FROM projects
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![], project_from_row)?;
            let mut out = BTreeMap::new();
            for item in rows {
                let p = item?;
                out.insert(p.id.clone(), p);
            }
            Ok(out)
        })
    }

    pub fn upsert_project(&self, project: &Project) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_project_tx(&tx, project, false)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn delete_project(&self, id: &str) -> anyhow::Result<bool> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute("DELETE FROM projects WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    pub fn load_chat_targets(&self) -> anyhow::Result<BTreeMap<String, ChatTargetEntry>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT target_key, kind, project_id, set_by, set_at
                 FROM chat_targets
                 ORDER BY target_key ASC",
            )?;
            let rows = stmt.query_map(params![], |row| {
                let key: String = row.get(0)?;
                let kind: String = row.get(1)?;
                let project_id: Option<String> = row.get(2)?;
                let set_by: i64 = row.get(3)?;
                let set_at = i64_to_u64(row.get(4)?)?;
                let target = match kind.as_str() {
                    "main" => ChatTarget::Main,
                    "project" => ChatTarget::Project {
                        project_id: project_id.ok_or_else(|| {
                            invalid_text_col(2, "missing project_id for project target".to_string())
                        })?,
                    },
                    other => {
                        return Err(invalid_text_col(
                            1,
                            format!("unknown chat target kind `{other}`"),
                        ));
                    }
                };
                Ok((
                    key,
                    ChatTargetEntry {
                        target,
                        set_by,
                        set_at,
                    },
                ))
            })?;
            let mut out = BTreeMap::new();
            for item in rows {
                let (k, entry) = item?;
                if parse_key(&k).is_none() {
                    bail!("invalid chat target key `{k}` in database");
                }
                if !valid_target(&entry.target) {
                    bail!("invalid project id for chat target `{k}` in database");
                }
                out.insert(k, entry);
            }
            Ok(out)
        })
    }

    pub fn save_chat_targets(&self, map: &BTreeMap<String, ChatTargetEntry>) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM chat_targets", params![])?;
            for (raw_key, entry) in map {
                upsert_chat_target_tx(&tx, raw_key, entry, false)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load_telegram_acl(&self) -> anyhow::Result<AclFile> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT version, chats_json, users_json FROM telegram_acl_state WHERE id = 1",
                    params![],
                    |row| {
                        let ver = i64_to_u32(0, row.get(0)?)?;
                        let chats_json: String = row.get(1)?;
                        let users_json: String = row.get(2)?;
                        let chats: BTreeMap<i64, ChatEntry> = parse_json_col(1, &chats_json)?;
                        let users: Vec<UserEntry> = parse_json_col(2, &users_json)?;
                        Ok(AclFile {
                            version: ver,
                            chats,
                            users,
                        })
                    },
                )
                .optional()?;
            match row {
                Some(acl) => {
                    acl.validate().map_err(|e| anyhow::anyhow!(e))?;
                    Ok(acl)
                }
                None => Ok(AclFile::default()),
            }
        })
    }

    pub fn save_telegram_acl(&self, acl: &AclFile) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_telegram_acl_tx(&tx, acl, now_unix(), false)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load_schedules(&self) -> anyhow::Result<Vec<MainSchedule>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, label, prompt, next_fire_unix, interval_secs,
                        reply_chat_id, created_by, level, created_at
                 FROM schedules
                 ORDER BY rowid ASC",
            )?;
            let rows = stmt.query_map(params![], |row| {
                let level_raw: String = row.get(7)?;
                let level: AdminLevel =
                    level_raw
                        .parse()
                        .map_err(|e: harness_wire::tokens::ParseEnumError| {
                            invalid_text_col(7, e.to_string())
                        })?;
                let interval_raw: Option<i64> = row.get(4)?;
                Ok(MainSchedule {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    prompt: row.get(2)?,
                    next_fire_unix: i64_to_u64(row.get(3)?)?,
                    interval_secs: interval_raw.map(i64_to_u64).transpose()?,
                    reply_chat_id: row.get(5)?,
                    created_by: row.get(6)?,
                    level,
                    created_at: i64_to_u64(row.get(8)?)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn save_schedules(&self, entries: &[MainSchedule]) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM schedules", params![])?;
            for entry in entries {
                insert_schedule_tx(&tx, entry, false)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load_handoffs(&self) -> anyhow::Result<BTreeMap<String, Handoff>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, workflow, project_id, title, panel, state,
                        workflow_state_json, outcome_json, asks_json, outstanding_json,
                        origin_json, reply_chat_id, created_at, updated_at, timeout_secs
                 FROM handoffs
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![], |row| {
                let state_raw: String = row.get(5)?;
                let wf_state_json: String = row.get(6)?;
                let outcome_json: Option<String> = row.get(7)?;
                let asks_json: String = row.get(8)?;
                let outstanding_json: String = row.get(9)?;
                let origin_json: String = row.get(10)?;
                let timeout_raw: Option<i64> = row.get(14)?;
                Ok(Handoff {
                    id: row.get(0)?,
                    workflow: row.get(1)?,
                    project_id: row.get(2)?,
                    title: row.get(3)?,
                    panel: row.get(4)?,
                    state: parse_handoff_state(&state_raw)?,
                    workflow_state: parse_json_col::<serde_json::Value>(6, &wf_state_json)?,
                    outcome: outcome_json
                        .as_deref()
                        .map(|s| parse_json_col::<Outcome>(7, s))
                        .transpose()?,
                    asks: parse_json_col::<Vec<PendingAsk>>(8, &asks_json)?,
                    outstanding: parse_json_col::<Vec<WorkflowStep>>(9, &outstanding_json)?,
                    origin: parse_json_col::<Origin>(10, &origin_json)?,
                    reply_chat_id: row.get(11)?,
                    last_report_changed_files: Vec::new(),
                    timeout_secs: timeout_raw.map(i64_to_u64).transpose()?,
                    created_at: i64_to_u64(row.get(12)?)?,
                    updated_at: i64_to_u64(row.get(13)?)?,
                })
            })?;
            let mut out = BTreeMap::new();
            for item in rows {
                let h = item?;
                out.insert(h.id.clone(), h);
            }
            Ok(out)
        })
    }

    pub fn upsert_handoff(&self, handoff: &Handoff) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_handoff_tx(&tx, handoff, false)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn delete_handoff(&self, id: &str) -> anyhow::Result<bool> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute("DELETE FROM handoffs WHERE id = ?1", [id])?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    pub fn load_tokens(&self) -> anyhow::Result<Vec<TokenRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, role, status, secret_hash, created_at,
                        last_used_at, last_used_peer, expires_at, scope_json,
                        admin_level, enroll, bound_worker, max_uses, uses_count,
                        debug_unlimited, activation, allowed_tags_json,
                        reactivate_worker_id, require_approval
                 FROM tokens
                 ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![], |row| {
                let role_raw: String = row.get(2)?;
                let status_raw: String = row.get(3)?;
                let role: Role =
                    role_raw
                        .parse()
                        .map_err(|e: harness_wire::tokens::ParseEnumError| {
                            invalid_text_col(2, e.to_string())
                        })?;
                let status = parse_token_status(&status_raw)?;
                let last_used_raw: Option<i64> = row.get(6)?;
                let expires_raw: Option<i64> = row.get(8)?;
                let scope_json: Option<String> = row.get(9)?;
                let admin_level_raw: Option<String> = row.get(10)?;
                let max_uses_raw: Option<i64> = row.get(13)?;
                let allowed_tags_json: String = row.get(17)?;
                let require_approval_raw: Option<i64> = row.get(19)?;
                Ok(TokenRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    role,
                    status,
                    secret_hash: row.get(4)?,
                    created_at: i64_to_u64(row.get(5)?)?,
                    last_used_at: last_used_raw.map(i64_to_u64).transpose()?,
                    last_used_peer: row.get(7)?,
                    expires_at: expires_raw.map(i64_to_u64).transpose()?,
                    scope: scope_json
                        .as_deref()
                        .map(|s| parse_json_col::<TokenScope>(9, s))
                        .transpose()?,
                    admin_level: admin_level_raw
                        .as_deref()
                        .map(|s| {
                            s.parse::<AdminLevel>()
                                .map_err(|e| invalid_text_col(10, e.to_string()))
                        })
                        .transpose()?,
                    enroll: row.get::<_, i64>(11)? != 0,
                    bound_worker: row.get(12)?,
                    max_uses: max_uses_raw.map(|v| i64_to_u32(13, v)).transpose()?,
                    uses_count: i64_to_u32(14, row.get(14)?)?,
                    debug_unlimited: row.get::<_, i64>(15)? != 0,
                    activation: row.get::<_, i64>(16)? != 0,
                    allowed_tags: parse_json_col::<Vec<String>>(17, &allowed_tags_json)?,
                    reactivate_worker_id: row.get(18)?,
                    require_approval: require_approval_raw.map(|v| v != 0),
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn save_tokens(&self, records: &[TokenRecord]) -> anyhow::Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM tokens", params![])?;
            for rec in records {
                upsert_token_tx(&tx, rec, false)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn load_accounts_mirror(&self) -> anyhow::Result<Vec<Account>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, backend, tags_json, enabled, created_at, priority
                 FROM accounts_mirror
                 ORDER BY priority ASC, name ASC",
            )?;
            let rows = stmt.query_map(params![], |row| {
                let backend_raw: String = row.get(1)?;
                let tags_json: String = row.get(2)?;
                let priority_raw: i64 = row.get(5)?;
                let priority = i32::try_from(priority_raw).map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        rusqlite::types::Type::Integer,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("priority {priority_raw} out of i32 range"),
                        )),
                    )
                })?;
                Ok(Account {
                    name: row.get(0)?,
                    backend: parse_account_backend(&backend_raw)?,
                    tags: parse_json_col(2, &tags_json)?,
                    enabled: row.get::<_, i64>(3)? != 0,
                    created_at: i64_to_u64(row.get(4)?)?,
                    priority,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }
}
