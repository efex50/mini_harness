//! Path 2 executor of `workflow_core::DesignLoop` (`docs/archive/design_loop_plan.md` §6).
//!
//! The workflow decides; this module only runs its effects: panelists through
//! [`harness_agent::oneshot`] on a [`JoinSet`], artifacts under
//! `<cwd>/.mini_harness/designs/<id>/`, and `AskHuman` as [`DesignUpdate::Ask`] answered by the
//! frontend. Targets come from `settings.json` and the operator's own flags, never from model
//! output. `--out` is written only after a human picks `adopt`.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use repl_core::reducer::strip_controls;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use workflow_core::design_loop::{
    Budget, ChairSpec, DesignLoopInput, DesignPromptConfig, LoopCfg, OnUnavailable, PanelistSpec,
    QuorumMode, RoundMode,
};
use workflow_core::{
    AgentCall, AgentOutcome, AgentTarget, AgentUsage, ArtifactKey, DesignLoop, FailKind, Outcome,
    Workflow, WorkflowCtx, WorkflowEvent, WorkflowStep, sha256_hex,
};

use crate::fleet::proto::random_hex_secure;
use crate::settings::{
    CustomBackendSpec, TargetSpec, default_settings_path, load_settings_from, parse_target_spec,
};
use crate::tools::WorkspaceGuard;
use crate::tools::design::DesignTool;
use harness_agent::oneshot::{self, CaptureSpec, FailureKind, OneshotRequest};

const CHAIR_ID: &str = "chair";
const FINAL_PATH: &str = "final/ARCHITECTURAL_PLAN.md";
const MAX_TEXT_TAIL: usize = 1024 * 1024;

pub const DESIGN_USAGE: &str = "usage: /design [--panel NAME] [--panelist [ID=]TARGET]... \
[--chair TARGET|ID] [--read-only] [--max-rounds N] [--budget-usd X] [--out PATH] <brief>";

// ---------------------------------------------------------------------------
// Options and configuration
// ---------------------------------------------------------------------------

/// `mini_harness design` options (also parsed from `/design`).
#[derive(clap::Args, Debug, Clone, Default, PartialEq)]
pub struct DesignArgs {
    /// What to design
    #[arg(value_name = "BRIEF")]
    pub brief: Vec<String>,
    /// Panel from `design.panels` in settings.json
    #[arg(long)]
    pub panel: Option<String>,
    /// Reviewer as `[id=]backend/model`; repeat to replace the panel's reviewers
    #[arg(long = "panelist", value_name = "[ID=]TARGET")]
    pub panelists: Vec<String>,
    /// Chair/editor: `backend/model`, or the id of a panelist (who then does not vote)
    #[arg(long)]
    pub chair: Option<String>,
    /// Let reviewers read the workspace (ls, read, search) in plan mode
    #[arg(long)]
    pub read_only: bool,
    #[arg(long)]
    pub max_rounds: Option<u32>,
    #[arg(long)]
    pub budget_usd: Option<f64>,
    /// Copy the approved plan here once you adopt it (inside the workspace)
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,
}

impl DesignArgs {
    /// Parses a slash command line: leading `--flags`, then the brief verbatim.
    pub fn parse_line(line: &str) -> anyhow::Result<Self> {
        let mut args = Self::default();
        let mut rest = line.trim();
        while rest.starts_with("--") {
            let (flag, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            rest = tail.trim_start();
            if flag == "--" {
                break;
            }
            if flag == "--read-only" {
                args.read_only = true;
                continue;
            }
            let (value, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if value.is_empty() {
                bail!("{flag} needs a value\n{DESIGN_USAGE}");
            }
            rest = tail.trim_start();
            let value = value.to_string();
            match flag {
                "--panel" => args.panel = Some(value),
                "--panelist" => args.panelists.push(value),
                "--chair" => args.chair = Some(value),
                "--max-rounds" => {
                    args.max_rounds = Some(value.parse().context("--max-rounds wants a number")?);
                }
                "--budget-usd" => {
                    args.budget_usd = Some(value.parse().context("--budget-usd wants a number")?);
                }
                "--out" => args.out = Some(PathBuf::from(value)),
                other => bail!("unknown option {other}\n{DESIGN_USAGE}"),
            }
        }
        if !rest.is_empty() {
            args.brief = vec![rest.to_string()];
        }
        Ok(args)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Grounding {
    #[default]
    Project,
    None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ChairConfig {
    Panelist { panelist: String },
    Text(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelistConfig {
    id: String,
    target: String,
    #[serde(default)]
    fallback: Vec<String>,
    #[serde(default)]
    reasoning: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PanelConfig {
    chair: Option<ChairConfig>,
    mode: RoundMode,
    max_rounds: Option<u32>,
    quorum: QuorumMode,
    min_voters: Option<u32>,
    on_unavailable: OnUnavailable,
    budget: Budget,
    grounding: Grounding,
    #[serde(alias = "panelists")]
    panelist: Vec<PanelistConfig>,
}

fn raw_design(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&raw)
        .ok()?
        .get("design")
        .cloned()
}

/// `HarnessSettings` does not model `design`, so saving it would drop the panels. Runs `save`
/// and puts the section back.
pub fn preserving_design<T>(
    path: &Path,
    save: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let design = raw_design(path);
    let saved = save()?;
    if let Some(design) = design {
        let raw = std::fs::read_to_string(path)?;
        let mut value: Value = serde_json::from_str(&raw)?;
        if let Some(object) = value.as_object_mut() {
            object.insert("design".to_string(), design);
            let mut text = serde_json::to_string_pretty(&value)?;
            text.push('\n');
            write_atomic(path, text.as_bytes())?;
        }
    }
    Ok(saved)
}

#[derive(Debug, Clone)]
struct Member {
    chain: Vec<TargetSpec>,
    reasoning: Option<String>,
}

/// A validated, ready to run design.
#[derive(Debug, Clone)]
pub struct DesignPlan {
    input: DesignLoopInput,
    members: BTreeMap<String, Member>,
    grounded: bool,
    guard: WorkspaceGuard,
    out: Option<PathBuf>,
}

fn chain_of(
    targets: &[String],
    custom: &BTreeMap<String, CustomBackendSpec>,
) -> anyhow::Result<Vec<TargetSpec>> {
    targets
        .iter()
        .map(|t| parse_target_spec(t, custom))
        .collect()
}

fn adhoc_panelist(raw: &str, index: usize) -> PanelistConfig {
    match raw.split_once('=') {
        Some((id, target)) => PanelistConfig {
            id: id.to_string(),
            target: target.to_string(),
            fallback: Vec::new(),
            reasoning: None,
        },
        None => PanelistConfig {
            id: format!("r{}", index + 1),
            target: raw.to_string(),
            fallback: Vec::new(),
            reasoning: None,
        },
    }
}

impl DesignPlan {
    /// `settings_path = None` uses the default `settings.json`.
    pub fn load(
        args: &DesignArgs,
        cwd: &Path,
        settings_path: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let brief = args.brief.join(" ").trim().to_string();
        if brief.is_empty() {
            bail!("the brief is empty\n{DESIGN_USAGE}");
        }
        let path = settings_path.map_or_else(default_settings_path, Path::to_path_buf);
        let settings = load_settings_from(&path);
        let panels = raw_design(&path)
            .and_then(|d| d.get("panels").cloned())
            .and_then(|p| p.as_object().cloned())
            .unwrap_or_default();
        let name = args.panel.as_deref().or_else(|| {
            (args.panelists.is_empty() && panels.contains_key("default")).then_some("default")
        });
        let (mut panel, configured) = match name {
            Some(name) => {
                let value = panels.get(name).with_context(|| {
                    let known: Vec<&str> = panels.keys().map(String::as_str).collect();
                    format!(
                        "no design panel `{name}` in {} (configured: {})",
                        path.display(),
                        known.join(", ")
                    )
                })?;
                let panel: PanelConfig = serde_json::from_value(value.clone())
                    .with_context(|| format!("invalid design panel `{name}`"))?;
                (panel, true)
            }
            None => (
                PanelConfig {
                    grounding: Grounding::None,
                    ..PanelConfig::default()
                },
                false,
            ),
        };
        if !args.panelists.is_empty() {
            panel.panelist = args
                .panelists
                .iter()
                .enumerate()
                .map(|(i, raw)| adhoc_panelist(raw, i))
                .collect();
        }
        if panel.panelist.is_empty() {
            bail!(
                "no reviewers: configure design.panels.default in {} or pass --panelist twice or more",
                path.display()
            );
        }

        let custom = &settings.custom_backends;
        let mut members = BTreeMap::new();
        let mut voters = Vec::new();
        for p in &panel.panelist {
            if p.id == CHAIR_ID {
                bail!("`{CHAIR_ID}` is reserved; rename that panelist");
            }
            let mut targets = vec![p.target.clone()];
            targets.extend(p.fallback.iter().cloned());
            let chain = chain_of(&targets, custom)?;
            voters.push(PanelistSpec {
                id: p.id.clone(),
                spec_ref: chain[0].label(),
            });
            members.insert(
                p.id.clone(),
                Member {
                    chain,
                    reasoning: p.reasoning.clone(),
                },
            );
        }

        let is_panelist = |id: &str| voters.iter().any(|v| v.id == id);
        let chosen = match (&args.chair, &panel.chair) {
            (Some(raw), _) if is_panelist(raw) => Some(ChairConfig::Panelist {
                panelist: raw.clone(),
            }),
            (Some(raw), _) => Some(ChairConfig::Text(raw.clone())),
            (None, configured) => configured.clone(),
        };
        let chair = match chosen {
            Some(ChairConfig::Panelist { panelist }) => ChairSpec::Panelist(panelist),
            other => {
                // A local run has no Main Agent or Middle Manager to act as initiator.
                let target = match other {
                    Some(ChairConfig::Text(t)) if t != "initiator" && t != "main" => t,
                    _ => {
                        let backend = settings.default_backend.as_deref().unwrap_or("agy");
                        match &settings.default_model {
                            Some(model) => format!("{backend}/{model}"),
                            None => backend.to_string(),
                        }
                    }
                };
                let chain = chain_of(std::slice::from_ref(&target), custom)?;
                let label = chain[0].label();
                members.insert(
                    CHAIR_ID.to_string(),
                    Member {
                        chain,
                        reasoning: None,
                    },
                );
                ChairSpec::Model(label)
            }
        };

        let mut budget = panel.budget.clone();
        if let Some(usd) = args.budget_usd {
            if !usd.is_finite() || usd <= 0.0 {
                bail!("--budget-usd must be a positive number");
            }
            budget.max_cost_usd = Some(usd);
        }
        let mut cfg = LoopCfg {
            mode: panel.mode,
            quorum_mode: panel.quorum,
            on_unavailable: panel.on_unavailable,
            chair,
            ..LoopCfg::default()
        };
        if let Some(rounds) = args.max_rounds.or(panel.max_rounds) {
            cfg.max_rounds = rounds;
        }
        if let Some(min) = panel.min_voters {
            cfg.min_voters = min;
        }

        let guard = WorkspaceGuard::new(cwd.to_path_buf(), false)?;
        let out = args
            .out
            .as_ref()
            .map(|out| {
                let raw = out.to_str().context("--out is not valid UTF-8")?;
                guard
                    .resolve_for_write(raw)
                    .context("--out must be a file inside the workspace")
            })
            .transpose()?;
        let plan = Self {
            input: DesignLoopInput {
                brief,
                panelists: voters,
                initiator: AgentTarget::Main,
                cfg,
                budget,
                prompt_config: Some(DesignPromptConfig {
                    review_tool: DesignTool::Review.name().into(),
                    edit_tool: DesignTool::Edit.name().into(),
                    ..DesignPromptConfig::default()
                }),
            },
            members,
            grounded: args.read_only || (configured && panel.grounding == Grounding::Project),
            guard,
            out,
        };
        // Reject bad panels before anything is spent or written.
        workflow_core::design_loop::DesignLoopState::new(&plan.context("check")?)
            .map_err(anyhow::Error::msg)?;
        Ok(plan)
    }

    fn context(&self, id: &str) -> anyhow::Result<WorkflowCtx> {
        Ok(WorkflowCtx {
            id: id.to_string(),
            now_ms: now_ms(),
            input: serde_json::to_value(&self.input).context("failed to encode design input")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Creates `dir` (0700) unless it exists, refusing symlinks and non-directories.
fn private_subdir(dir: &Path) -> anyhow::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if !std::fs::symlink_metadata(dir)?.is_dir() {
                bail!(
                    "{} is not a real directory; refusing to write",
                    dir.display()
                );
            }
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("failed to create {}", dir.display())),
    }
}

/// Writes a 0600 file through a temporary and a rename, which replaces a symlink itself.
fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().context("path has no parent")?;
    let tmp = parent.join(format!(".design-tmp-{}", random_hex_secure(8)?));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

struct Artifacts {
    dir: PathBuf,
}

impl Artifacts {
    fn create(root: &Path, id: &str) -> anyhow::Result<Self> {
        let mut dir = root.to_path_buf();
        for part in [".mini_harness", "designs", id] {
            dir.push(part);
            private_subdir(&dir)?;
        }
        Ok(Self { dir })
    }

    fn relative(key: &ArtifactKey) -> anyhow::Result<String> {
        Ok(match key {
            ArtifactKey::Brief => "brief.md".to_string(),
            ArtifactKey::Draft(n) => format!("drafts/v{n}.md"),
            ArtifactKey::Ledger => "ledger.json".to_string(),
            ArtifactKey::Review { round, panelist } => {
                let safe = !panelist.is_empty()
                    && panelist
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if !safe {
                    bail!("unsafe panelist id in artifact key");
                }
                format!("reviews/r{round}-{panelist}.json")
            }
            ArtifactKey::Final => FINAL_PATH.to_string(),
        })
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let path = self.dir.join(relative);
        if let Some((parent, _)) = relative.rsplit_once('/') {
            private_subdir(&self.dir.join(parent))?;
        }
        write_atomic(&path, bytes)
    }
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignAsk {
    pub ask_id: String,
    pub question: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignReport {
    pub outcome: Outcome,
    pub dir: PathBuf,
    /// `final/ARCHITECTURAL_PLAN.md`, when it was written.
    pub final_path: Option<PathBuf>,
    /// The `--out` copy, written only after `adopt`.
    pub out_path: Option<PathBuf>,
    pub out_error: Option<String>,
}

impl DesignReport {
    pub fn summary(&self) -> String {
        let head = match &self.outcome {
            Outcome::Adopted { summary, .. } => summary.clone(),
            Outcome::SavedOnly { .. } => "Design saved (not adopted).".to_string(),
            Outcome::Completed { summary } => summary.clone(),
            Outcome::Cancelled { reason } => format!("Design cancelled: {reason}"),
            Outcome::Failed { reason } => format!("Design failed: {reason}"),
        };
        let mut out = format!("{head}\nartifacts: {}", self.dir.display());
        if let Some(path) = &self.final_path {
            out.push_str(&format!("\nplan: {}", path.display()));
        }
        if let Some(path) = &self.out_path {
            out.push_str(&format!("\nwritten: {}", path.display()));
        }
        if let Some(err) = &self.out_error {
            out.push_str(&format!("\n--out not written: {err}"));
        }
        strip_controls(&out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignUpdate {
    Progress {
        phase: String,
        summary: String,
    },
    Draft {
        rev: u32,
        markdown: String,
    },
    /// `ledger.json`.
    Ledger(String),
    /// Sent again if a reply did not answer it.
    Ask(DesignAsk),
    Done(DesignReport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignReply {
    /// `choice` indexes [`DesignAsk::options`].
    Answer {
        ask_id: String,
        choice: Option<usize>,
        text: Option<String>,
    },
    Cancel,
}

/// A running design. Dropping `replies` cancels it.
pub struct DesignHandle {
    pub id: String,
    pub dir: PathBuf,
    pub replies: mpsc::UnboundedSender<DesignReply>,
    pub updates: mpsc::UnboundedReceiver<DesignUpdate>,
    pub task: JoinHandle<()>,
}

/// Starts `plan` on the current Tokio runtime.
pub fn start_design(plan: DesignPlan) -> anyhow::Result<DesignHandle> {
    let id = format!("d{}-{}", now_ms() / 1000, random_hex_secure(3)?);
    let artifacts = Artifacts::create(plan.guard.root(), &id)?;
    let (replies, replies_rx) = mpsc::unbounded_channel();
    let (updates_tx, updates) = mpsc::unbounded_channel();
    let context = plan.context(&id)?;
    let dir = artifacts.dir.clone();
    let task = tokio::spawn(execute(plan, context, artifacts, replies_rx, updates_tx));
    Ok(DesignHandle {
        id,
        dir,
        replies,
        updates,
        task,
    })
}

async fn execute(
    plan: DesignPlan,
    context: WorkflowCtx,
    artifacts: Artifacts,
    mut replies: mpsc::UnboundedReceiver<DesignReply>,
    updates: mpsc::UnboundedSender<DesignUpdate>,
) {
    let (mut state, first) = DesignLoop.start(&context);
    let mut steps: VecDeque<WorkflowStep> = first.into();
    let mut running: JoinSet<(String, AgentOutcome)> = JoinSet::new();
    let mut call_ids = BTreeMap::new();
    let mut ask: Option<DesignAsk> = None;
    let mut final_bytes: Option<Vec<u8>> = None;
    persist(&artifacts, &state);

    let outcome = loop {
        let mut done = None;
        while let Some(step) = steps.pop_front() {
            match step {
                WorkflowStep::RunAgents(calls) => {
                    for call in calls {
                        let call_id = call.call_id.clone();
                        let task = spawn_call(&mut running, &plan, call);
                        call_ids.insert(task, call_id);
                    }
                }
                WorkflowStep::WriteArtifact { key, bytes, sha256 } => {
                    let written = Artifacts::relative(&key).and_then(|relative| {
                        if workflow_core::sha256_bytes(&bytes) != sha256 {
                            bail!("artifact hash mismatch");
                        }
                        artifacts.write(&relative, &bytes)
                    });
                    if let Err(err) = &written {
                        tracing::warn!(target: "mh::design", "{err:#}");
                    }
                    let ok = written.is_ok();
                    match &key {
                        ArtifactKey::Draft(rev) => {
                            let _ = updates.send(DesignUpdate::Draft {
                                rev: *rev,
                                markdown: strip_controls(&String::from_utf8_lossy(&bytes)),
                            });
                        }
                        ArtifactKey::Ledger => {
                            let _ = updates.send(DesignUpdate::Ledger(strip_controls(
                                &String::from_utf8_lossy(&bytes),
                            )));
                        }
                        ArtifactKey::Final if ok => final_bytes = Some(bytes),
                        _ => {}
                    }
                    let event = WorkflowEvent::ArtifactWritten { key, ok };
                    steps.extend(DesignLoop.on_event(&mut state, event));
                    persist(&artifacts, &state);
                }
                WorkflowStep::AskHuman {
                    ask_id,
                    question,
                    options,
                    ..
                } => {
                    let next = DesignAsk {
                        ask_id,
                        question: strip_controls(&question),
                        options: options
                            .iter()
                            .map(|o| strip_controls(o).replace(['\n', '\t'], " "))
                            .collect(),
                    };
                    let _ = updates.send(DesignUpdate::Ask(next.clone()));
                    ask = Some(next);
                }
                WorkflowStep::Emit(note) => {
                    let _ = updates.send(DesignUpdate::Progress {
                        phase: note.phase,
                        summary: strip_controls(&note.summary),
                    });
                }
                WorkflowStep::Done(outcome) => done = Some(outcome),
                // Path 1 effects; a local run reports through `DesignReport`.
                WorkflowStep::PromptMain(_)
                | WorkflowStep::PromptManager(_)
                | WorkflowStep::Wait => {}
            }
        }
        if let Some(outcome) = done {
            break outcome;
        }
        if running.is_empty() && ask.is_none() {
            break Outcome::Failed {
                reason: "the workflow stopped without a result".into(),
            };
        }

        let event = tokio::select! {
            Some(joined) = running.join_next_with_id(), if !running.is_empty() => {
                let (call_id, outcome) = match joined {
                    Ok((task, result)) => {
                        call_ids.remove(&task);
                        result
                    }
                    Err(err) => {
                        let Some(call_id) = call_ids.remove(&err.id()) else { continue };
                        (call_id, AgentOutcome::Failed {
                            kind: FailKind::BackendCrash,
                            detail: err.to_string(),
                        })
                    }
                };
                WorkflowEvent::AgentResult { call_id, now_ms: now_ms(), outcome }
            }
            reply = replies.recv() => match reply {
                Some(DesignReply::Answer { ask_id, choice, text }) => {
                    WorkflowEvent::HumanReply { ask_id, choice, text, now_ms: now_ms() }
                }
                Some(DesignReply::Cancel) | None => WorkflowEvent::Cancel,
            },
        };
        let answered = match &event {
            WorkflowEvent::HumanReply { ask_id, .. } => Some(ask_id.clone()),
            _ => None,
        };
        steps.extend(DesignLoop.on_event(&mut state, event));
        persist(&artifacts, &state);
        // The core drops its pending ask once something answered it.
        if ask
            .as_ref()
            .is_some_and(|a| state["ask"]["ask_id"] != json!(a.ask_id))
        {
            ask = None;
        } else if let Some(current) = ask
            .as_ref()
            .filter(|a| answered.as_ref() == Some(&a.ask_id))
        {
            let _ = updates.send(DesignUpdate::Ask(current.clone()));
        }
    };
    running.abort_all();

    let final_path = final_bytes
        .is_some()
        .then(|| artifacts.dir.join(FINAL_PATH));
    let (mut out_path, mut out_error) = (None, None);
    if let (Outcome::Adopted { sha256, .. }, Some(out)) = (&outcome, &plan.out) {
        match write_out(&plan.guard, out, final_bytes.as_deref(), sha256) {
            Ok(()) => out_path = Some(out.clone()),
            Err(err) => out_error = Some(format!("{err:#}")),
        }
    }
    let _ = updates.send(DesignUpdate::Done(DesignReport {
        outcome,
        dir: artifacts.dir.clone(),
        final_path,
        out_path,
        out_error,
    }));
}

fn persist(artifacts: &Artifacts, state: &Value) {
    let written = serde_json::to_vec_pretty(state)
        .context("failed to encode design state")
        .and_then(|bytes| artifacts.write("state.json", &bytes));
    if let Err(err) = written {
        tracing::warn!(target: "mh::design", "{err:#}");
    }
}

fn write_out(
    guard: &WorkspaceGuard,
    out: &Path,
    bytes: Option<&[u8]>,
    approved_sha: &str,
) -> anyhow::Result<()> {
    let bytes = bytes.context("there is no final plan")?;
    if sha256_hex(bytes) != approved_sha {
        bail!("the final plan does not match the adopted hash");
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Re-checked: the tree may have changed while the design ran.
    let resolved = guard.resolve_for_write(out.to_str().context("--out is not valid UTF-8")?)?;
    write_atomic(&resolved, bytes)
}

fn tail(mut text: String) -> String {
    if text.len() > MAX_TEXT_TAIL {
        let mut start = text.len() - MAX_TEXT_TAIL;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text.drain(..start);
    }
    text
}

fn fail_kind(kind: FailureKind) -> FailKind {
    match kind {
        FailureKind::Timeout => FailKind::Timeout,
        FailureKind::Unavailable => FailKind::Unavailable,
        FailureKind::BackendCrash => FailKind::BackendCrash,
        FailureKind::Quota => FailKind::Quota,
        FailureKind::EmptyResponse => FailKind::InvalidOutput,
    }
}

fn spawn_call(
    running: &mut JoinSet<(String, AgentOutcome)>,
    plan: &DesignPlan,
    call: AgentCall,
) -> tokio::task::Id {
    let member_id = match &call.target {
        AgentTarget::Panelist { id, .. } => id.clone(),
        _ => CHAIR_ID.to_string(),
    };
    let member = plan.members.get(&member_id).cloned();
    let tool = match call.tools {
        workflow_core::ToolGrant::DesignEdit => DesignTool::Edit,
        _ => DesignTool::Review,
    };
    let grounded = plan.grounded;
    let guard = plan.guard.clone();
    running
        .spawn(async move {
            let call_id = call.call_id;
            let Some(member) = member else {
                let outcome = AgentOutcome::Failed {
                    kind: FailKind::Unavailable,
                    detail: format!("no configured target for `{member_id}`"),
                };
                return (call_id, outcome);
            };
            let mut request = OneshotRequest::new(call.prompt, member.chain);
            request.reasoning = member.reasoning;
            request.timeout =
                (call.timeout_secs > 0).then(|| Duration::from_secs(call.timeout_secs));
            request.toolset = grounded.then(|| tool.toolset());
            request.capture = Some(CaptureSpec {
                tool,
                call_id: call_id.clone(),
            });
            let outcome = match oneshot::run(&guard, &request).await {
                Ok(out) => AgentOutcome::Ok {
                    payload: out.payload.unwrap_or(Value::Null),
                    text_tail: tail(out.text),
                    usage: AgentUsage {
                        tokens_in: out
                            .usage
                            .input
                            .saturating_add(out.usage.cached_read)
                            .saturating_add(out.usage.cached_write),
                        tokens_out: out.usage.output.saturating_add(out.usage.thought),
                        cost_usd: out.cost_usd.unwrap_or(0.0),
                    },
                    effective_target: out.effective_target,
                },
                Err(err) => AgentOutcome::Failed {
                    kind: err
                        .failures
                        .last()
                        .map_or(FailKind::Unavailable, |f| fail_kind(f.kind)),
                    detail: err.to_string(),
                },
            };
            (call_id, outcome)
        })
        .id()
}

// ---------------------------------------------------------------------------
// Terminal frontend
// ---------------------------------------------------------------------------

/// Where terminal answers come from.
pub enum DesignInput<'a> {
    /// A cooked-mode terminal.
    Tty,
    /// Lines already read by the REPL.
    Lines(&'a mut mpsc::UnboundedReceiver<Option<String>>),
    /// Nobody can answer: the first question cancels the design.
    None,
}

/// A number picks an option; any other non-empty text is a free-text reply.
pub fn parse_answer(ask: &DesignAsk, line: &str) -> Option<DesignReply> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (choice, text) = match line.parse::<usize>() {
        Ok(n) if (1..=ask.options.len()).contains(&n) => (Some(n - 1), None),
        Ok(_) => return None,
        Err(_) => match ask
            .options
            .iter()
            .position(|o| o.eq_ignore_ascii_case(line))
        {
            Some(index) => (Some(index), None),
            None => (None, Some(line.to_string())),
        },
    };
    Some(DesignReply::Answer {
        ask_id: ask.ask_id.clone(),
        choice,
        text,
    })
}

/// Reads one terminal line without leaving a blocked reader behind if the caller gives up.
async fn read_tty_line() -> Option<String> {
    struct Stop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let stop = Stop(Default::default());
    let flag = std::sync::Arc::clone(&stop.0);
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        loop {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` is one valid pollfd.
            if unsafe { libc::poll(&mut fd, 1, 100) } > 0 {
                break;
            }
        }
        #[cfg(not(unix))]
        let _ = flag;
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    })
    .await
    .ok()
    .flatten()
}

fn print_ask(ask: &DesignAsk) {
    println!("\n┌─ Design decision");
    for line in ask.question.lines() {
        println!("│  {line}");
    }
    for (index, option) in ask.options.iter().enumerate() {
        println!("│  [{}] {option}", index + 1);
    }
    print!("└─ number, or free text: ");
    let _ = std::io::stdout().flush();
}

/// Prints progress and asks decisions until the design ends. Ctrl+C cancels it.
pub async fn drive_design_terminal(
    mut handle: DesignHandle,
    mut input: DesignInput<'_>,
) -> anyhow::Result<DesignReport> {
    println!("design {} → {}", handle.id, handle.dir.display());
    let mut pending: Option<DesignAsk> = None;
    loop {
        let line = async {
            match &mut input {
                DesignInput::Tty => read_tty_line().await,
                DesignInput::Lines(rx) => rx.recv().await.flatten(),
                DesignInput::None => None,
            }
        };
        tokio::select! {
            update = handle.updates.recv() => match update.context("the design task ended unexpectedly")? {
                DesignUpdate::Progress { phase, summary } => println!("ℹ [{phase}] {summary}"),
                DesignUpdate::Draft { .. } | DesignUpdate::Ledger(_) => {}
                DesignUpdate::Ask(ask) => {
                    print_ask(&ask);
                    pending = Some(ask);
                }
                DesignUpdate::Done(report) => {
                    println!("{}", report.summary());
                    return Ok(report);
                }
            },
            line = line, if pending.is_some() => {
                let Some(ask) = pending.clone() else { continue };
                match line.as_deref() {
                    Some(line) => match parse_answer(&ask, line) {
                        Some(reply) => {
                            pending = None;
                            let _ = handle.replies.send(reply);
                        }
                        None => print_ask(&ask),
                    },
                    None => {
                        pending = None;
                        println!("\nℹ no answer available; cancelling");
                        let _ = handle.replies.send(DesignReply::Cancel);
                    }
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                pending = None;
                println!("\nℹ cancelling");
                let _ = handle.replies.send(DesignReply::Cancel);
            }
        }
    }
}

/// `mini_harness design "<brief>"`.
pub async fn run_design_cli(args: DesignArgs, cwd: &Path) -> anyhow::Result<()> {
    use std::io::IsTerminal as _;
    let plan = DesignPlan::load(&args, cwd, None)?;
    let handle = start_design(plan)?;
    let input = if std::io::stdin().is_terminal() {
        DesignInput::Tty
    } else {
        DesignInput::None
    };
    let report = drive_design_terminal(handle, input).await?;
    match report.outcome {
        Outcome::Failed { reason } => bail!("design failed: {reason}"),
        _ => match report.out_error {
            Some(err) => bail!("--out not written: {err}"),
            None => Ok(()),
        },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// ACP agent acting as Chair or reviewer depending on the prompt it receives.
    const AGENT: &str = r##"
import json, re, sys
def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        result = {"protocolVersion": 1}
    elif method == "session/new":
        result = {"sessionId": "s1"}
    elif method == "session/prompt":
        text = "".join(p.get("text", "") for p in msg["params"]["prompt"])
        call = re.findall(r"call_id: (\S+)", text)[-1]
        if "non-voting Chair" in text:
            sha = re.search(r"base_sha: (\w+)", text).group(1)
            tag, payload = "design_edit", {"base_sha": sha, "draft_markdown": "# Plan\n## Goal\nDo it.\n"}
        else:
            sha = re.search(r"draft_sha: (\w+)", text).group(1)
            first = "(round 1)" in text
            tag, payload = "design_review", {"call_id": call, "draft_sha": sha,
                "verdict": "comment" if first else "approve",
                "checked": [{"section": "Plan"}, {"section": "Goal"}]}
        reply = "```" + tag + "\n" + json.dumps(payload) + "\n```"
        out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}}})
        result = {"stopReason": "end_turn"}
    else:
        continue
    out({"jsonrpc": "2.0", "id": mid, "result": result})
"##;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent.py");
        std::fs::write(&script, AGENT).unwrap();
        let settings = dir.path().join("settings.json");
        let panel = json!({
            "custom_backends": {"mock": {"cmd": "python3", "args": ["-I", script]}},
            "design": {"panels": {"default": {
                "chair": "custom:mock",
                "grounding": "none",
                "panelist": [
                    {"id": "a", "target": "custom:mock"},
                    {"id": "b", "target": "custom:mock"}
                ]
            }}}
        });
        std::fs::write(&settings, panel.to_string()).unwrap();
        (dir, settings)
    }

    async fn run_to_end(answer: &str) -> (tempfile::TempDir, DesignReport) {
        let (dir, settings) = fixture();
        let args = DesignArgs::parse_line("--out docs/PLAN.md design a thing").unwrap();
        let plan = DesignPlan::load(&args, dir.path(), Some(&settings)).unwrap();
        let mut handle = start_design(plan).unwrap();
        let out = dir.path().join("docs/PLAN.md");
        let report = loop {
            let update = tokio::time::timeout(Duration::from_secs(60), handle.updates.recv())
                .await
                .expect("design stalled")
                .expect("design task ended");
            match update {
                DesignUpdate::Ask(ask) => {
                    assert!(!out.exists(), "--out before confirmation");
                    assert_eq!(ask.options[0], "adopt", "{}", ask.question);
                    // Free text does not answer an adoption card; it is asked again.
                    if answer == "1" {
                        handle
                            .replies
                            .send(parse_answer(&ask, "sure").unwrap())
                            .unwrap();
                        assert!(matches!(
                            handle.updates.recv().await,
                            Some(DesignUpdate::Ask(_))
                        ));
                    }
                    handle
                        .replies
                        .send(parse_answer(&ask, answer).unwrap())
                        .unwrap();
                }
                DesignUpdate::Done(report) => break report,
                _ => {}
            }
        };
        (dir, report)
    }

    #[tokio::test]
    async fn adopt_writes_the_approved_plan_to_out() {
        let (dir, report) = run_to_end("1").await;
        assert!(
            matches!(report.outcome, Outcome::Adopted { .. }),
            "{report:?}"
        );
        let written = std::fs::read(dir.path().join("docs/PLAN.md")).unwrap();
        assert_eq!(std::fs::read(report.final_path.unwrap()).unwrap(), written);
        assert!(written.starts_with(b"# Plan\n## Goal\nDo it.\n"));
        assert!(
            report.dir.starts_with(
                dir.path()
                    .canonicalize()
                    .unwrap()
                    .join(".mini_harness/designs")
            )
        );
        for file in ["brief.md", "state.json", "ledger.json", "drafts/v1.md"] {
            assert!(report.dir.join(file).is_file(), "{file}");
        }
    }

    #[tokio::test]
    async fn save_only_never_writes_out() {
        let (dir, report) = run_to_end("2").await;
        assert!(
            matches!(report.outcome, Outcome::SavedOnly { .. }),
            "{report:?}"
        );
        assert!(report.out_path.is_none());
        assert!(!dir.path().join("docs/PLAN.md").exists());
    }

    #[test]
    fn options_and_config_are_validated() {
        let args = DesignArgs::parse_line(
            "--panelist x=agy/a --panelist claude/b --read-only --max-rounds 3 make --it so",
        )
        .unwrap();
        assert_eq!(args.brief, ["make --it so"]);
        assert_eq!(args.panelists.len(), 2);
        assert!(args.read_only);
        assert!(DesignArgs::parse_line("--bogus 1 brief").is_err());

        let (dir, settings) = fixture();
        let load = |line: &str| {
            DesignPlan::load(
                &DesignArgs::parse_line(line).unwrap(),
                dir.path(),
                Some(&settings),
            )
        };
        assert!(load("--panel nope x").is_err());
        assert!(load("--panelist agy/a x").is_err(), "one voter is too few");
        assert!(load("--out ../escape.md x").is_err());
        assert!(load("").is_err());
        let plan = load("--chair a --panelist a=agy/a --panelist b=agy/b --panelist c=agy/c x");
        assert_eq!(
            plan.unwrap().input.cfg.chair,
            ChairSpec::Panelist("a".into())
        );
    }

    #[test]
    fn saving_settings_keeps_the_design_section() {
        let (_dir, settings) = fixture();
        preserving_design(&settings, || {
            crate::settings::save_settings_to(&settings, &load_settings_from(&settings))
        })
        .unwrap();
        assert!(raw_design(&settings).unwrap()["panels"]["default"].is_object());
    }
}
