//! MCP tools of the Main Agent. Origins, permissions, escape policies and design targets are
//! never taken from model arguments, and no result ever carries a secret.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail};
use harness_core::fleet::redact::redact_secrets;
use serde::Deserialize;
use serde_json::{Value, json};

use super::schedule::NewSchedule;
use super::{HandoffRequest, MainAgentHub};
use crate::admin::auth::AdminPrincipal;
use crate::admin::tools::{
    ASK_HUMAN_TOOL_NAME, TELEGRAM_TOOL_NAME, admin_tool_schemas, exec_telegram_tool,
    is_telegram_read_action,
};
use crate::fleet::audit::AuditActor;
use crate::fleet::store_util::now_unix;
use crate::fleet::tokens::AdminLevel;
use crate::projects::{ProjectSpec, ProjectStatus};
use crate::provision::{Profile, ProvisionKind};

pub const MAIN_TOOL_NAMES: &[&str] = &[
    "admin_tokens",
    "fleet",
    "ask_human",
    "provision",
    "update_request",
    "project",
    "handoff",
    "main_memory",
    "schedule",
    "diagnostics",
    "telegram",
    "skill_read",
];

/// Largest tool result built from worker or ledger content.
const MAX_DIAGNOSTIC_BYTES: usize = 32 * 1024;

fn schema(name: &str, description: &str, actions: &[&str], mut props: Value) -> Value {
    props["action"] = json!({ "type": "string", "enum": actions });
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": props,
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

/// Schemas exposed by `admin-mcp` under the `main` profile.
pub fn main_tool_schemas() -> Vec<Value> {
    let string = json!({ "type": "string" });
    let strings = json!({ "type": "array", "items": { "type": "string" } });
    let integer = json!({ "type": "integer", "minimum": 1 });
    let mut out: Vec<Value> = admin_tool_schemas()
        .into_iter()
        .filter(|s| s["name"] == "fleet")
        .collect();
    out.push(schema(
        "admin_tokens",
        "List authentication tokens (read-only); `effective_status` says whether a token still works. Tokens are managed by humans in the Web UI.",
        &["list"],
        json!({}),
    ));
    out.push(json!({
        "name": ASK_HUMAN_TOOL_NAME,
        "description": "Ask a human admin a question with button options and wait for the answer.",
        "inputSchema": {
            "type": "object",
            "required": ["question", "options"],
            "properties": {
                "question": string,
                "options": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 8 },
                "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 3600 }
            },
            "additionalProperties": false
        }
    }));
    out.push(schema(
        "provision",
        "Request a new worker machine. A human approves and receives the install secret; you never see it.",
        &["request", "status", "cancel"],
        json!({
            "id": string,
            "kind": { "type": "string", "enum": ["worker", "worker_batch", "reactivate"] },
            "name": string,
            "profile": { "type": "string", "enum": ["restricted", "full"] },
            "tags": strings,
            "max_uses": integer,
            "worker_id": string,
            "ttl_secs": integer,
            "note": string
        }),
    ));
    out.push(schema(
        "update_request",
        "Ask for a mini_harness self-update. `mode=source` rebuilds the operator-configured source \
         checkout (optionally after a fast-forward `pull`); `mode=binary` installs a prebuilt binary \
         from an operator-allowlisted https URL or local directory, verified by `sha256`. A human \
         Admin must approve every request; the server then restarts and you receive an \
         `update_completed` data block. You cannot choose the repository path.",
        &["request"],
        json!({
            "mode": { "type": "string", "enum": ["source", "binary"] },
            "pull": { "type": "boolean" },
            "build_web": { "type": "boolean" },
            "source": string,
            "sha256": string,
            "worker_lite_source": string,
            "worker_lite_sha256": string
        }),
    ));
    out.push(schema(
        "project",
        "Inspect and manage projects. Permissions and escape rules are set only by a human in the Web UI. `approvals_list` shows pending approvals with their IDs; `annotate` adds your recommendation to a pending worker approval (`ap-*`); you cannot approve it.",
        &["list", "show", "create", "pause", "archive", "annotate", "approvals_list"],
        json!({
            "id": string,
            "name": string,
            "worker_id": string,
            "subdir": string,
            "approval_id": string,
            "note": string
        }),
    ));
    out.push(schema(
        "handoff",
        "Delegate work to a project's Middle Manager (workflow `direct`) or start a multi-model design review (`design_loop`, with a configured panel name).",
        &["start", "status", "cancel", "reply"],
        json!({
            "id": string,
            "project_id": string,
            "title": string,
            "spec": string,
            "acceptance": strings,
            "workflow": { "type": "string", "enum": ["direct", "design_loop"] },
            "panel": string,
            "text": string
        }),
    ));
    out.push(schema(
        "main_memory",
        "Your persistent memory: one fact per entry (4 KiB each, 64 KiB total).",
        &["list", "read", "write", "delete"],
        json!({ "name": string, "content": string }),
    ));
    out.push(schema(
        "schedule",
        "Run a prompt for yourself later, once or repeatedly. A schedule made from a Telegram turn replies to that chat.",
        &["create", "list", "cancel"],
        json!({
            "id": string,
            "label": string,
            "prompt": string,
            "delay_secs": { "type": "integer", "minimum": 10, "maximum": 2592000 },
            "interval_secs": { "type": "integer", "minimum": 60, "maximum": 2592000 }
        }),
    ));
    out.push(schema(
        "diagnostics",
        "Read-only server diagnostics: overview and worker health, a worker's log tail, one handoff's details, or the configured design panels and installed backends.",
        &["overview", "worker_logs", "handoff_detail", "config"],
        json!({ "worker_id": string, "id": string, "limit": { "type": "integer", "minimum": 1, "maximum": 200 } }),
    ));
    out.push(crate::admin::tools::telegram_tool_schema());
    out.push(harness_agent::skills::schema());
    out
}

/// Redacts and caps a diagnostic result.
fn bounded(value: &Value) -> String {
    let mut text = redact_secrets(&value.to_string());
    if text.len() > MAX_DIAGNOSTIC_BYTES {
        // The tail is the recent part of a log.
        let mut start = text.len() - MAX_DIAGNOSTIC_BYTES;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text = format!("[truncated]…{}", &text[start..]);
    }
    text
}

fn action(args: &Value) -> &str {
    args.get("action").and_then(Value::as_str).unwrap_or("list")
}

/// Level a human needs to approve this call, or `None` when no approval is required.
pub fn required_approval(name: &str, args: &Value) -> Option<AdminLevel> {
    match (name, action(args)) {
        // Replacing the running binary is always an Admin decision, whatever the arguments.
        ("update_request", _) => Some(AdminLevel::Admin),
        ("project", "create" | "archive") => Some(AdminLevel::Admin),
        ("project", "pause") | ("handoff", "start" | "reply") => Some(AdminLevel::Operator),
        // Fails closed: anything that is not a known read needs an admin.
        ("telegram", _) if !is_telegram_read_action(args) => Some(AdminLevel::Admin),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvisionArgs {
    action: String,
    id: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    #[serde(default)]
    profile: Profile,
    #[serde(default)]
    tags: Vec<String>,
    max_uses: Option<u32>,
    worker_id: Option<String>,
    ttl_secs: Option<u64>,
    #[serde(default)]
    note: String,
}

/// Arguments of `update_request`. There is deliberately no repository path: that comes from the
/// operator's `[update]` config, and `deny_unknown_fields` rejects any attempt to pass one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArgs {
    action: String,
    mode: Option<String>,
    #[serde(default)]
    pull: bool,
    build_web: Option<bool>,
    source: Option<String>,
    sha256: Option<String>,
    worker_lite_source: Option<String>,
    worker_lite_sha256: Option<String>,
}

impl UpdateArgs {
    fn into_mode(self) -> anyhow::Result<crate::update::UpdateMode> {
        use crate::update::UpdateMode;
        if self.action != "request" {
            bail!("unknown update_request action `{}`", self.action);
        }
        match self.mode.as_deref() {
            Some("source") => Ok(UpdateMode::Source {
                pull: self.pull,
                build_web: self.build_web.unwrap_or(true),
            }),
            Some("binary") => Ok(UpdateMode::Binary {
                source: need(&self.source, "source")?.to_string(),
                sha256: need(&self.sha256, "sha256")?.to_string(),
                worker_lite_source: self.worker_lite_source.filter(|s| !s.is_empty()),
                worker_lite_sha256: self.worker_lite_sha256.filter(|s| !s.is_empty()),
            }),
            _ => bail!("`mode` must be `source` or `binary`"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectArgs {
    #[serde(default)]
    action: Option<String>,
    id: Option<String>,
    name: Option<String>,
    worker_id: Option<String>,
    subdir: Option<String>,
    approval_id: Option<String>,
    note: Option<String>,
}

fn need<'a>(value: &'a Option<String>, name: &str) -> anyhow::Result<&'a str> {
    value
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("`{name}` is required"))
}

impl MainAgentHub {
    /// Executes every Main Agent tool other than `admin_tokens` and `fleet`.
    pub(crate) async fn call_tool(
        self: &Arc<Self>,
        name: &str,
        args: &Value,
        principal: Option<AdminPrincipal>,
    ) -> anyhow::Result<String> {
        let actor = AuditActor::new("main").token(
            principal
                .as_ref()
                .map(|p| p.token_id.clone())
                .unwrap_or_default(),
            "Main Agent",
        );
        match name {
            "provision" => self.provision_tool(args, principal, actor),
            "update_request" => self.update_request_tool(args, principal, actor),
            "project" => self.project_tool(args, principal, actor),
            "handoff" => self.handoff_tool(args, principal, actor),
            "main_memory" => self.memory_tool(args),
            "schedule" => self.schedule_tool(args, principal, actor),
            "diagnostics" => self.diagnostics_tool(args).await,
            "skill_read" => {
                let read = self
                    .skill_session
                    .lock()
                    .expect("skills lock poisoned")
                    .call(args)
                    .map_err(|e| anyhow!(e))?;
                Ok(serde_json::to_string(&read)?)
            }
            TELEGRAM_TOOL_NAME => {
                let result = exec_telegram_tool(&self.core, args).await;
                if result.is_ok() && !is_telegram_read_action(args) {
                    self.core.audit.ok("telegram.tool", actor, None, json!({}));
                }
                result
            }
            ASK_HUMAN_TOOL_NAME => {
                let question = args["question"]
                    .as_str()
                    .filter(|q| !q.trim().is_empty())
                    .ok_or_else(|| anyhow!("`question` is required"))?;
                let options: Vec<String> = args["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !(1..=8).contains(&options.len()) {
                    bail!("ask_human requires 1..=8 options");
                }
                let timeout = args["timeout_secs"].as_u64().unwrap_or(120).clamp(5, 3600);
                let answer = self
                    .ask_human(question, options, Duration::from_secs(timeout))
                    .await?;
                Ok(answer.to_string())
            }
            other => bail!("unknown main tool: {other}"),
        }
    }

    fn provision_tool(
        &self,
        args: &Value,
        principal: Option<AdminPrincipal>,
        actor: AuditActor,
    ) -> anyhow::Result<String> {
        let a: ProvisionArgs = serde_json::from_value(args.clone())?;
        let broker = &self.core.fleet.provision;
        let err = |(_, msg): (u16, String)| anyhow!(msg);
        let view = match a.action.as_str() {
            "request" => {
                let kind = match a.kind.as_deref().unwrap_or("worker") {
                    "worker" => ProvisionKind::Worker {
                        profile: a.profile,
                        tags: a.tags,
                    },
                    "worker_batch" => ProvisionKind::WorkerBatch {
                        profile: a.profile,
                        tags: a.tags,
                        max_uses: a
                            .max_uses
                            .ok_or_else(|| anyhow!("`max_uses` is required"))?,
                    },
                    "reactivate" => ProvisionKind::Reactivate {
                        worker_id: need(&a.worker_id, "worker_id")?.to_string(),
                    },
                    other => bail!(
                        "unknown provision kind `{other}`; ctl, client and admin tokens are created in the Tokens UI"
                    ),
                };
                broker
                    .request(
                        &self.core,
                        kind,
                        need(&a.name, "name")?,
                        a.ttl_secs,
                        &a.note,
                        self.origin(principal.as_ref()),
                    )
                    .map_err(err)?
            }
            "status" => match &a.id {
                Some(id) => broker
                    .get(id)
                    .ok_or_else(|| anyhow!("unknown provision request"))?,
                None => return Ok(serde_json::to_string(&broker.list())?),
            },
            "cancel" => broker
                .cancel(&self.core, need(&a.id, "id")?, actor)
                .map_err(err)?,
            other => bail!("unknown provision action `{other}`"),
        };
        Ok(json!({
            "id": view.id,
            "status": view.status,
            "expires_at": view.expires_at,
            "token_id": view.token_id,
            "workers": view.bound_workers,
        })
        .to_string())
    }

    /// Runs only after a human approved the call (`required_approval` is always `Admin` and
    /// `MainApprovalMode` never skips it). The source repository comes from `UpdateConfig`.
    fn update_request_tool(
        &self,
        args: &Value,
        principal: Option<AdminPrincipal>,
        actor: AuditActor,
    ) -> anyhow::Result<String> {
        let mode = serde_json::from_value::<UpdateArgs>(args.clone())?.into_mode()?;
        let (cfg, data_dir) = self
            .update_settings()
            .ok_or_else(|| anyhow!("self-update is not enabled on this server"))?;
        let initiator = crate::update::UpdateInitiator::MainAgent {
            reply_chat_id: self.telegram_reply_chat(),
        };
        let prompted_by = principal
            .as_ref()
            .map(|p| p.token_id.as_str())
            .unwrap_or("unknown");
        let approved_by = format!("human approval (prompted by {prompted_by})");
        let mut summary = mode.summary();
        // `submit_update` pins and re-reads HEAD itself; this is only for the audit trail.
        let head = matches!(mode, crate::update::UpdateMode::Source { .. })
            .then(|| crate::update::source_head_state(&cfg).ok())
            .flatten()
            .map(|(h, _)| crate::update::short_sha(&h).to_string());
        if let Some(h) = &head {
            summary.push_str(&format!(", head={h}"));
        }
        let id = crate::update::submit_update(&cfg, &data_dir, mode, initiator, &approved_by)?;
        self.core.audit.ok(
            "update.request",
            actor,
            Some(id.clone()),
            json!({ "source": "main_agent", "mode": summary }),
        );
        Ok(json!({
            "id": id,
            "status": "started",
            "expected_head": head,
            "note": "The update runs detached and restarts the server; you will receive an `update_completed` data block afterwards.",
        })
        .to_string())
    }

    /// Validates tool arguments *before* opening a human approval prompt so malformed calls
    /// (missing fields, invalid project IDs, or absolute `subdir` paths) fail fast without
    /// spamming approval buttons.
    pub(crate) fn prevalidate_tool_call(&self, name: &str, args: &Value) -> anyhow::Result<()> {
        if name == "update_request" {
            let mode = serde_json::from_value::<UpdateArgs>(args.clone())?.into_mode()?;
            let (cfg, _) = self
                .update_settings()
                .ok_or_else(|| anyhow!("self-update is not enabled on this server"))?;
            return crate::update::apply::validate_mode(&mode, &cfg);
        }
        if name != "project" {
            return Ok(());
        }
        let a: ProjectArgs = serde_json::from_value(args.clone())?;
        let act = a.action.as_deref().unwrap_or("list");
        if act == "create" {
            let id = need(&a.id, "id")?;
            let name_str = need(&a.name, "name")?;
            let worker_id = need(&a.worker_id, "worker_id")?;
            let subdir = need(&a.subdir, "subdir")?;
            let spec = ProjectSpec {
                id: id.to_string(),
                name: name_str.to_string(),
                worker_id: worker_id.to_string(),
                subdir: subdir.to_string(),
                ..ProjectSpec::default()
            };
            if let Err((_, msg)) = crate::projects::ProjectRegistry::validate_spec(&spec) {
                if std::path::Path::new(subdir).is_absolute()
                    && let Some(w) = self
                        .core
                        .list_workers()
                        .into_iter()
                        .find(|w| w.id == worker_id)
                    && let Some(ref cwd) = w.cwd
                    && !cwd.is_empty()
                {
                    let root = cwd.trim_end_matches('/');
                    if let Some(rel) = subdir.strip_prefix(root) {
                        let rel = rel.trim_start_matches('/');
                        let hint = if rel.is_empty() { "." } else { rel };
                        bail!(
                            "{msg}; worker `{worker_id}` cwd is `{cwd}` — use relative subdir `{hint}`"
                        );
                    }
                    bail!("{msg}; worker `{worker_id}` cwd is `{cwd}`");
                }
                bail!("{msg}");
            }
            if self.core.fleet.projects.get(id).is_some() {
                bail!("project `{id}` already exists");
            }
        } else if matches!(act, "pause" | "archive") {
            let id = need(&a.id, "id")?;
            if self.core.fleet.projects.get(id).is_none() {
                bail!("unknown project `{id}`");
            }
        }
        Ok(())
    }

    fn project_tool(
        &self,
        args: &Value,
        principal: Option<AdminPrincipal>,
        actor: AuditActor,
    ) -> anyhow::Result<String> {
        // Unknown fields (notably `permission` and `escape`) are rejected here.
        let a: ProjectArgs = serde_json::from_value(args.clone())?;
        let projects = &self.core.fleet.projects;
        let err = |(_, msg): (u16, String)| anyhow!(msg);
        let act = a.action.as_deref().unwrap_or("list");
        let out = match act {
            "list" => serde_json::to_value(projects.list())?,
            "show" => serde_json::to_value(
                projects
                    .get(need(&a.id, "id")?)
                    .ok_or_else(|| anyhow!("unknown project"))?,
            )?,
            "create" => {
                let by = principal
                    .map(|p| p.token_name)
                    .unwrap_or_else(|| "main".into());
                let spec = ProjectSpec {
                    id: need(&a.id, "id")?.to_string(),
                    name: need(&a.name, "name")?.to_string(),
                    worker_id: need(&a.worker_id, "worker_id")?.to_string(),
                    subdir: need(&a.subdir, "subdir")?.to_string(),
                    ..ProjectSpec::default()
                };
                serde_json::to_value(projects.create(spec, &by).map_err(err)?)?
            }
            "pause" | "archive" => {
                let status = if act == "pause" {
                    ProjectStatus::Paused
                } else {
                    ProjectStatus::Archived
                };
                serde_json::to_value(
                    projects
                        .set_status(need(&a.id, "id")?, status)
                        .map_err(err)?,
                )?
            }
            "annotate" => {
                let ok = self.core.fleet.annotate_approval(
                    need(&a.approval_id, "approval_id")?,
                    need(&a.note, "note")?,
                );
                json!({ "annotated": ok })
            }
            "approvals_list" => self.pending_approvals_view()?,
            other => bail!("unknown project action `{other}`"),
        };
        if matches!(act, "create" | "pause" | "archive") {
            self.core
                .audit
                .ok(&format!("project.{act}"), actor, a.id, json!({}));
        }
        Ok(out.to_string())
    }

    fn handoff_tool(
        self: &Arc<Self>,
        args: &Value,
        principal: Option<AdminPrincipal>,
        actor: AuditActor,
    ) -> anyhow::Result<String> {
        let id = args["id"].as_str();
        let summary = |h: &super::Handoff| {
            json!({
                "id": h.id,
                "workflow": h.workflow,
                "project_id": h.project_id,
                "title": h.title,
                "state": h.state,
                "outcome": h.outcome,
                "open_asks": h.asks,
            })
        };
        match action(args) {
            "start" => {
                let mut fields = args.clone();
                if let Some(map) = fields.as_object_mut() {
                    map.remove("action");
                    map.remove("id");
                    map.remove("text");
                }
                let request: HandoffRequest = serde_json::from_value(fields)?;
                let handoff = self
                    .start_handoff(request, self.origin(principal.as_ref()))
                    .map_err(|e| anyhow!(e))?;
                Ok(summary(&handoff).to_string())
            }
            "status" => Ok(match id {
                Some(id) => summary(&self.handoff(id).ok_or_else(|| anyhow!("unknown handoff"))?),
                None => Value::Array(self.list_handoffs().iter().map(summary).collect()),
            }
            .to_string()),
            "cancel" => {
                let id = id.ok_or_else(|| anyhow!("`id` is required"))?;
                Ok(json!({ "cancelled": self.cancel_handoff(id) }).to_string())
            }
            "reply" => {
                let id = id.ok_or_else(|| anyhow!("`id` is required"))?;
                let text = args["text"]
                    .as_str()
                    .ok_or_else(|| anyhow!("`text` is required"))?;
                let handoff = self.handoff(id).ok_or_else(|| anyhow!("unknown handoff"))?;
                // Design adoption is a human button, never a model reply.
                if handoff.workflow != "direct" {
                    bail!("only `direct` handoffs accept replies; ask the user to use the card");
                }
                let ask = handoff
                    .asks
                    .first()
                    .ok_or_else(|| anyhow!("no question is pending"))?;
                let ok = self.answer_handoff_ask(&ask.ask_id, Some(0), Some(text.into()), actor);
                Ok(json!({ "delivered": ok }).to_string())
            }
            other => bail!("unknown handoff action `{other}`"),
        }
    }

    /// Pending worker, agent-tool and enrollment approvals. Read-only.
    fn pending_approvals_view(&self) -> anyhow::Result<Value> {
        let mut agent = self.agent().status().pending_approvals;
        if let Some(web) = self.core.telegram_hub().and_then(|t| t.web_agent()) {
            agent.extend(web.status().pending_approvals);
        }
        let agent: Vec<Value> = agent
            .iter()
            .map(|a| {
                json!({
                    "req_id": a.req_id,
                    "tool": a.tool,
                    "summary": a.summary,
                    "required_level": a.required_level,
                })
            })
            .collect();
        let enrollment: Vec<String> = self
            .core
            .list_workers()
            .into_iter()
            .filter(|w| !w.approved)
            .map(|w| w.id)
            .collect();
        let mut out = json!({
            "worker": self.core.fleet.list_approvals(),
            "agent": agent,
            "enrollment": enrollment,
        });
        super::redact_value(&mut out);
        Ok(out)
    }

    fn schedule_tool(
        &self,
        args: &Value,
        principal: Option<AdminPrincipal>,
        actor: AuditActor,
    ) -> anyhow::Result<String> {
        Ok(match action(args) {
            "create" => {
                let principal = principal.ok_or_else(|| anyhow!("no principal for this turn"))?;
                // The data directory must exist with owner-only permissions.
                self.store.dir("")?;
                let schedule = self.schedules.create(
                    NewSchedule {
                        label: args["label"].as_str().unwrap_or_default().to_string(),
                        prompt: args["prompt"]
                            .as_str()
                            .ok_or_else(|| anyhow!("`prompt` is required"))?
                            .to_string(),
                        delay_secs: args["delay_secs"]
                            .as_u64()
                            .ok_or_else(|| anyhow!("`delay_secs` is required"))?,
                        interval_secs: match &args["interval_secs"] {
                            Value::Null => None,
                            v => Some(
                                v.as_u64()
                                    .ok_or_else(|| anyhow!("`interval_secs` must be an integer"))?,
                            ),
                        },
                        reply_chat_id: self.telegram_reply_chat(),
                        created_by: principal.token_id,
                        level: principal.level,
                    },
                    now_unix(),
                )?;
                self.core.audit.ok(
                    "main.schedule.create",
                    actor,
                    Some(schedule.id.clone()),
                    json!({ "interval_secs": schedule.interval_secs }),
                );
                serde_json::to_string(&schedule)?
            }
            "list" => serde_json::to_string(&self.schedules.list())?,
            "cancel" => {
                let principal = principal.ok_or_else(|| anyhow!("no principal for this turn"))?;
                let id = args["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("`id` is required"))?;
                if let Some(existing) = self.schedules.get(id)
                    && principal.level != AdminLevel::Admin
                    && existing.created_by != principal.token_id
                {
                    bail!("only the schedule creator or an admin may cancel `{id}`");
                }
                let cancelled = self.schedules.cancel(id)?;
                if cancelled {
                    self.core.audit.ok(
                        "main.schedule.cancel",
                        actor,
                        Some(id.to_string()),
                        json!({}),
                    );
                }
                json!({ "cancelled": cancelled }).to_string()
            }
            other => bail!("unknown schedule action `{other}`"),
        })
    }

    async fn diagnostics_tool(&self, args: &Value) -> anyhow::Result<String> {
        Ok(match action(args) {
            "overview" => {
                let workers: Vec<Value> = self
                    .core
                    .list_workers()
                    .into_iter()
                    .map(|w| serde_json::to_value(w).unwrap_or(Value::Null))
                    .collect();
                bounded(&json!({ "server": self.core.overview(), "workers": workers }))
            }
            "worker_logs" => {
                let id = args["worker_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("`worker_id` is required"))?;
                let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
                let logs = self
                    .core
                    .worker_logs(id, None, Some(limit))
                    .await
                    .map_err(|(_, msg)| anyhow!(msg))?;
                format!(
                    "<data source=\"worker-logs\">\n{}\n</data>",
                    bounded(&logs).replace("</data", "<\\/data")
                )
            }
            "handoff_detail" => {
                let id = args["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("`id` is required"))?;
                let handoff = self.handoff(id).ok_or_else(|| anyhow!("unknown handoff"))?;
                bounded(&json!({
                    "id": handoff.id,
                    "workflow": handoff.workflow,
                    "project_id": handoff.project_id,
                    "title": handoff.title,
                    "state": handoff.state,
                    "outcome": handoff.outcome,
                    "open_asks": handoff.asks,
                    "outstanding": handoff.outstanding.len(),
                    "created_at": handoff.created_at,
                    "updated_at": handoff.updated_at,
                }))
            }
            "config" => {
                let panels: Vec<Value> = self
                    .design
                    .panels
                    .iter()
                    .map(|(name, panel)| {
                        let panelists: Vec<&str> =
                            panel.panelists.iter().map(|p| p.id.as_str()).collect();
                        json!({ "name": name, "panelists": panelists })
                    })
                    .collect();
                let backends: Vec<Value> = self
                    .core
                    .list_workers()
                    .into_iter()
                    .filter_map(|w| {
                        let live = self.core.fleet.worker(&w.id)?;
                        Some(json!({ "worker_id": w.id, "backends": live.caps().backends }))
                    })
                    .collect();
                bounded(&json!({
                    "design_panels": panels,
                    "main_backend": self.default_target,
                    "worker_backends": backends,
                    "telegram": self.core.telegram_hub().is_some(),
                }))
            }
            other => bail!("unknown diagnostics action `{other}`"),
        })
    }

    fn memory_tool(&self, args: &Value) -> anyhow::Result<String> {
        let name = || {
            args["name"]
                .as_str()
                .ok_or_else(|| anyhow!("`name` is required"))
        };
        Ok(match action(args) {
            "list" => {
                let names: Vec<String> = self
                    .store
                    .memory_all()
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect();
                json!(names).to_string()
            }
            "read" => self
                .store
                .memory_read(name()?)?
                .ok_or_else(|| anyhow!("no such entry"))?,
            "write" => {
                let content = args["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("`content` is required"))?;
                self.store.memory_write(name()?, content)?;
                "saved".to_string()
            }
            "delete" => json!({ "deleted": self.store.memory_delete(name()?)? }).to_string(),
            other => bail!("unknown main_memory action `{other}`"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_expose_exactly_the_main_tools() {
        let mut names: Vec<String> = main_tool_schemas()
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_string))
            .collect();
        names.sort();
        let mut expected = MAIN_TOOL_NAMES.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected);
        let tokens = main_tool_schemas()
            .into_iter()
            .find(|s| s["name"] == "admin_tokens")
            .unwrap();
        assert_eq!(
            tokens["inputSchema"]["properties"]["action"]["enum"],
            json!(["list"])
        );
    }

    #[tokio::test]
    async fn update_request_never_takes_a_repo_path_and_needs_configuration() {
        use crate::admin::agent::AdminAgentConfig;
        use crate::config::BackendPreset;
        use crate::fleet::proto::FleetServerConfig;
        use crate::fleet::server::FleetState;
        use crate::main_agent::MainAgentOptions;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let cfg = AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        };
        let options = MainAgentOptions {
            root: Some(dir.path().join("main_agent")),
            ..Default::default()
        };
        let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();
        let ok_args = json!({ "action": "request", "mode": "source", "pull": true });

        // Not configured (memory-only server): refused before and after approval.
        assert!(
            hub.prevalidate_tool_call("update_request", &ok_args)
                .is_err()
        );
        assert!(
            hub.call_tool("update_request", &ok_args, None)
                .await
                .is_err()
        );

        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[workspace]").unwrap();
        hub.configure_update(
            crate::update::UpdateConfig {
                source_repo: repo.to_string_lossy().into_owned(),
                ..Default::default()
            },
            dir.path().to_path_buf(),
        );
        hub.prevalidate_tool_call("update_request", &ok_args)
            .unwrap();

        // The model cannot smuggle in a repository path or any other field.
        for extra in ["source_repo", "repo", "cwd", "install_dir", "services"] {
            let mut args = ok_args.clone();
            args[extra] = json!("/tmp/evil");
            assert!(
                hub.prevalidate_tool_call("update_request", &args).is_err(),
                "{extra}"
            );
            assert!(hub.call_tool("update_request", &args, None).await.is_err());
        }
        // Unknown modes, plain HTTP and unlisted binary sources never reach approval.
        for args in [
            json!({ "action": "request", "mode": "shell" }),
            json!({ "action": "request" }),
            json!({ "action": "status", "mode": "source" }),
            json!({ "action": "request", "mode": "binary", "source": "http://h/x", "sha256": "a".repeat(64) }),
            json!({ "action": "request", "mode": "binary", "source": "https://h/x", "sha256": "a".repeat(64) }),
            json!({ "action": "request", "mode": "binary", "source": "https://h/x", "sha256": "zz" }),
        ] {
            assert!(
                hub.prevalidate_tool_call("update_request", &args).is_err(),
                "{args}"
            );
        }
        // Nothing was queued by any refused call.
        assert!(!dir.path().join("update").join("jobs").exists());
    }

    #[tokio::test]
    async fn schedule_cancel_enforces_ownership_unless_admin() {
        use crate::admin::agent::AdminAgentConfig;
        use crate::config::BackendPreset;
        use crate::fleet::proto::FleetServerConfig;
        use crate::fleet::server::FleetState;
        use crate::main_agent::MainAgentOptions;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::new(FleetServerConfig::default(), None));
        let cfg = AdminAgentConfig {
            default_backend: BackendPreset::Custom,
            custom_cmd: Some("false".to_string()),
            fleet_addr: "127.0.0.1:1".to_string(),
            fleet_tls: None,
            ..Default::default()
        };
        let options = MainAgentOptions {
            root: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let hub = MainAgentHub::new(state.admin_core(), cfg, options).unwrap();

        let alice = AdminPrincipal {
            level: AdminLevel::Operator,
            token_id: "tk_alice".into(),
            token_name: "alice".into(),
        };
        let bob = AdminPrincipal {
            level: AdminLevel::Operator,
            token_id: "tk_bob".into(),
            token_name: "bob".into(),
        };
        let admin = AdminPrincipal {
            level: AdminLevel::Admin,
            token_id: "tk_admin".into(),
            token_name: "admin".into(),
        };

        let created_raw = hub
            .call_tool(
                "schedule",
                &json!({
                    "action": "create",
                    "label": "check",
                    "prompt": "check fleet",
                    "delay_secs": 60
                }),
                Some(alice.clone()),
            )
            .await
            .unwrap();
        let created: Value = serde_json::from_str(&created_raw).unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        // Missing principal is rejected.
        assert!(
            hub.call_tool("schedule", &json!({ "action": "cancel", "id": id }), None)
                .await
                .is_err()
        );

        // Non-creator operator cannot cancel Alice's schedule.
        let err = hub
            .call_tool(
                "schedule",
                &json!({ "action": "cancel", "id": id }),
                Some(bob.clone()),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("creator or an admin"));
        assert!(hub.schedules.get(&id).is_some());

        // Creator can cancel their own schedule.
        let ok_raw = hub
            .call_tool(
                "schedule",
                &json!({ "action": "cancel", "id": id }),
                Some(alice.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&ok_raw).unwrap()["cancelled"],
            true
        );
        assert!(hub.schedules.get(&id).is_none());

        // Admin can cancel another user's schedule.
        let bob_job_raw = hub
            .call_tool(
                "schedule",
                &json!({
                    "action": "create",
                    "label": "bob-check",
                    "prompt": "check",
                    "delay_secs": 60
                }),
                Some(bob),
            )
            .await
            .unwrap();
        let bob_id = serde_json::from_str::<Value>(&bob_job_raw).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let admin_cancel_raw = hub
            .call_tool(
                "schedule",
                &json!({ "action": "cancel", "id": bob_id }),
                Some(admin),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&admin_cancel_raw).unwrap()["cancelled"],
            true
        );
        assert!(hub.schedules.get(&bob_id).is_none());
    }
}
