use anyhow::bail;
use harness_core::fleet::proto::ScopedToolCallParams;
use harness_core::fleet::redact::redact_secrets;
use harness_core::tools::{RemoteSpec, remote_workspace_tool};
use harness_core::tools::{ToolResult, execute_workspace_tool};

use super::*;

impl WorkerRuntime {
    pub(super) async fn handle_scoped_tool_call(&self, req: IncomingRequest, preflight: bool) {
        let result = self.scoped_tool_call(req.params, preflight).await;
        let result = result.unwrap_or_else(|err| ToolResult::err(format!("{err:#}")));
        let _ = req
            .responder
            .ok(json!({
                "output": redact_secrets(&result.output),
                "isError": result.is_error,
            }))
            .await;
    }

    async fn scoped_tool_call(&self, raw: Value, preflight: bool) -> anyhow::Result<ToolResult> {
        if self.draining.load(Ordering::SeqCst) {
            bail!("worker is draining");
        }
        let _permit = self
            .inflight_sem
            .clone()
            .try_acquire_owned()
            .context("worker inflight capacity reached")?;

        let params: ScopedToolCallParams =
            serde_json::from_value(raw).context("invalid scoped tool params")?;
        if params.exec_id.is_empty()
            || params.exec_id.len() > 128
            || params.exec_id.trim() != params.exec_id
            || params.exec_id.chars().any(char::is_control)
        {
            bail!("invalid exec_id");
        }
        let spec = remote_workspace_tool(&params.name)
            .filter(|spec| spec.meta.name == params.name)
            .context("expected a canonical remote workspace tool name")?;
        let mut args = (spec.validate)(params.arguments)?;
        let project_root = params.project_root.as_deref();
        let reference = params.lease.as_ref();

        let mut permission = self.permission.read().await;
        self.check_scoped_permission(spec, *permission)?;
        let mut guard = self.scoped_tool_guard(project_root)?;
        let mut target = scoped_tool_target(&guard, spec.rule, &args)?;
        if preflight || *permission == PermissionMode::Ask {
            self.gate_scoped_tool(spec.rule, &target, reference, false)
                .map_err(|(_, msg)| anyhow!(msg))?;
        }
        if preflight {
            return Ok(ToolResult::ok(String::new()));
        }

        if *permission == PermissionMode::Ask {
            let root_metadata = guard.root().metadata()?;
            let target_metadata = (spec.rule == WorkerRule::Shell)
                .then(|| target.metadata())
                .transpose()?;
            drop(permission);
            let summary = redact_secrets(
                &json!({"project_root": project_root, "arguments": &args}).to_string(),
            );
            let approved = Self::request_remote_exec_approval(
                &self.rpc,
                format!("exec:{}", params.exec_id),
                format!("workspace tool: {}", spec.meta.name),
                summary,
                self.cfg.approval_timeout_secs,
            )
            .await;
            if !approved {
                bail!("worker tool approval was denied or timed out");
            }

            permission = self.permission.read().await;
            self.check_scoped_permission(spec, *permission)?;
            let current_guard = self.scoped_tool_guard(project_root)?;
            if current_guard.root() != guard.root()
                || !same_directory(&root_metadata, &current_guard.root().metadata()?)
            {
                bail!("project root changed during approval");
            }
            let current_target = scoped_tool_target(&current_guard, spec.rule, &args)?;
            if current_target != target {
                bail!("tool target changed during approval");
            }
            if let Some(before) = target_metadata.as_ref()
                && !same_directory(before, &current_target.metadata()?)
            {
                bail!("tool target changed during approval");
            }
            guard = current_guard;
            target = current_target;
        }

        // Pin the canonical path that passed the checks while keeping descriptor arguments
        // relative to the confined guard. For shell calls, narrow the sandbox root to `target`
        // itself so ancestors and sibling directories remain unreachable.
        if spec.rule == WorkerRule::Shell {
            guard = guard.confined_child(&target)?;
            guard.scope().set_confined();
            args.as_object_mut()
                .context("expected shell arguments object")?
                .insert("cwd".to_string(), json!("."));
        } else if args.get("path").is_some_and(|path| !path.is_null()) {
            let relative = target.strip_prefix(guard.root())?;
            let relative = if relative.as_os_str().is_empty() {
                "."
            } else {
                relative
                    .to_str()
                    .context("tool target is not valid UTF-8")?
            };
            args["path"] = json!(relative);
        }

        if let Some(deadline) = self
            .gate_scoped_tool(spec.rule, &target, reference, true)
            .map_err(|(_, msg)| anyhow!(msg))?
            && spec.rule == WorkerRule::Shell
        {
            policy_gate::clamp_timeout(&mut args, deadline);
        }
        drop(permission);
        Ok(
            execute_workspace_tool(WorkspaceSurface::FleetWorker, &guard, spec.meta.name, args)
                .await,
        )
    }

    fn check_scoped_permission(
        &self,
        spec: &RemoteSpec,
        permission: PermissionMode,
    ) -> anyhow::Result<()> {
        if self.draining.load(Ordering::SeqCst) {
            bail!("worker is draining");
        }
        self.check_tool_allowed(spec.meta.name)
            .map_err(|(_, msg)| anyhow!(msg))?;
        match permission {
            PermissionMode::Ask | PermissionMode::AutoAll => Ok(()),
            PermissionMode::AutoRead | PermissionMode::Plan
                if matches!(spec.rule, WorkerRule::ReadPath | WorkerRule::Traverse) =>
            {
                Ok(())
            }
            _ => bail!("permission denied: tool denied in worker permission mode {permission}"),
        }
    }

    fn scoped_tool_guard(&self, project_root: Option<&str>) -> anyhow::Result<WorkspaceGuard> {
        if let Some(relative) = project_root {
            let root = scope::resolve_subdir(&self.guard, relative)?;
            if root != self.guard.root().join(relative) {
                bail!("project root resolves to a different directory");
            }
            self.guard.check_not_secret(&root, relative)?;
            self.guard.confined_child(&root)
        } else {
            self.guard.confined_child(self.guard.root())
        }
    }
}

fn scoped_tool_target(
    guard: &WorkspaceGuard,
    rule: WorkerRule,
    args: &Value,
) -> anyhow::Result<PathBuf> {
    let path = |key| args.get(key).and_then(Value::as_str);
    let raw = match rule {
        WorkerRule::ReadPath | WorkerRule::EditPath => path("path").context("missing path")?,
        WorkerRule::Traverse => path("path")
            .filter(|raw| !raw.trim().is_empty())
            .unwrap_or("."),
        WorkerRule::Shell => {
            if args.get("sandbox").and_then(Value::as_bool) == Some(false) {
                bail!("scoped shell requires a sandbox");
            }
            if path("command").is_none_or(|command| command.trim().is_empty()) {
                bail!("missing shell command");
            }
            path("cwd").unwrap_or(".")
        }
    };
    let target = if rule == WorkerRule::EditPath {
        if std::fs::symlink_metadata(guard.root().join(raw))
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            bail!("target is a symlink");
        }
        guard.resolve_for_write_with(raw, false)?
    } else {
        guard.resolve_existing_with(raw, false)?
    };
    guard.check_not_secret(&target, raw)?;
    if target.to_str().is_none() {
        bail!("tool target is not valid UTF-8");
    }
    match rule {
        WorkerRule::ReadPath if !target.is_file() => bail!("target must be a regular file"),
        WorkerRule::Traverse if !target.is_dir() && !target.is_file() => {
            bail!("target must be a file or directory");
        }
        WorkerRule::Shell if !target.is_dir() => bail!("target must be a directory"),
        _ => Ok(target),
    }
}

#[cfg(unix)]
fn same_directory(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    before.dev() == after.dev() && before.ino() == after.ino()
}

#[cfg(not(unix))]
fn same_directory(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    matches!((before.created(), after.created()), (Ok(a), Ok(b)) if a == b)
}
