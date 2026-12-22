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
            if params.pre_approved && spec.rule == WorkerRule::Shell {
                wlog!(
                    self,
                    "scoped shell pre-approved by server id={}",
                    params.exec_id
                );
            } else {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_cfg(cwd: PathBuf, permission: PermissionMode) -> WorkerConfig {
        WorkerConfig {
            server: "127.0.0.1:0".to_string(),
            token: None,
            activation_token: None,
            activation_token_file: None,
            identity_file: None,
            worker_name: None,
            rotate_key: false,
            reactivate: false,
            pair: false,
            tls: None,
            id: "test-worker".to_string(),
            tags: vec![],
            cwd,
            permission,
            managed: false,
            max_permission: permission,
            managed_config_file: None,
            allow_outside_workspace: false,
            max_project_escape: MaxProjectEscape::None,
            allow_task_subagents: false,
            allow_project_auto_all: false,
            allow_tools: None,
            allow_prompt: true,
            max_tasks: 2,
            max_inflight: 4,
            max_task_secs: 60,
            approval_timeout_secs: crate::fleet::proto::APPROVAL_DEFAULT_TIMEOUT_SECS,
            resume_stale_ttl_secs: 172_800,
            persist_history: false,
            allow_remote_control: false,
            allow_remote_shell: false,
            allow_remote_upload: false,
            max_shells: 2,
            shell_idle_secs: 900,
            shell_max_secs: 0,
            policy_file: None,
            policy_keys_dir: None,
            audit_log_file: None,
            allow_port_forward: PortAllowlist::default(),
            allow_unattended_desktop: false,
            desktop_consent_cmd: None,
            kvkk_policy_file: None,
            access_log_file: None,
            running_tasks_file: None,
            update_pubkeys: Vec::new(),
            allow_self_update: true,
        }
    }

    fn write_private_file(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    async fn spawn_scoped_rt(
        cfg: WorkerConfig,
    ) -> (
        RpcClient,
        mpsc::UnboundedReceiver<IncomingRequest>,
        tokio::task::JoinHandle<()>,
        Arc<WorkerRuntime>,
    ) {
        let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace).unwrap();
        let (worker_stream, peer_stream) = tokio::io::duplex(64 * 1024);
        let (w_read, w_write) = tokio::io::split(worker_stream);
        let (p_read, p_write) = tokio::io::split(peer_stream);
        let (worker_rpc, mut worker_req_rx, mut worker_notif_rx) =
            RpcClient::spawn_with_limit(w_read, w_write, 4 * 1024 * 1024);
        let (peer_rpc, peer_req_rx, _peer_notif_rx) =
            RpcClient::spawn_with_limit(p_read, p_write, 4 * 1024 * 1024);
        let rt = WorkerRuntime::new(cfg, guard, worker_rpc);
        let rt_out = Arc::clone(&rt);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_req = worker_req_rx.recv() => {
                        let Some(req) = maybe_req else { break; };
                        let r = Arc::clone(&rt);
                        tokio::spawn(async move { r.handle_request(req).await });
                    }
                    maybe_notif = worker_notif_rx.recv() => {
                        let Some(notif) = maybe_notif else { break; };
                        rt.handle_notification(notif).await;
                    }
                }
            }
        });
        (peer_rpc, peer_req_rx, task, rt_out)
    }

    #[tokio::test]
    async fn pre_approved_scoped_shell_skips_prompt_in_ask_and_enforces_safety_gates() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("project/sub")).unwrap();
        std::fs::create_dir_all(root.join("project/.env")).unwrap();
        std::fs::create_dir_all(root.join(".local/share")).unwrap();
        std::fs::write(root.join("sibling.txt"), "SIBLING_SECRET_SENTINEL").unwrap();
        std::fs::write(root.join("project/sub/ok.txt"), "SUB_OK_SENTINEL").unwrap();
        let id_file = root.join(".local/share/worker-identity.json");
        write_private_file(&id_file, "IDENTITY_SENTINEL");

        let mut cfg = test_worker_cfg(root.clone(), PermissionMode::Ask);
        cfg.identity_file = Some(id_file);
        cfg.allow_outside_workspace = true;
        let (peer, mut requests, task, _rt) = spawn_scoped_rt(cfg).await;

        // 1. Ask + shell + pre_approved=true skips remote approval and redacts secrets.
        let secret = "mht_scopedPreApprovedSecret123456789";
        let ok = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": format!("echo ok {secret}") },
                    "exec_id": "pre-shell-1",
                    "project_root": "project",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok["isError"], false, "{ok}");
        let out = ok["output"].as_str().unwrap();
        assert!(out.contains("ok [REDACTED]"), "{out}");
        assert!(!out.contains(secret), "{out}");
        assert!(requests.try_recv().is_err());

        // 2. sandbox=false is still rejected even when pre_approved=true and allow_outside_workspace=true.
        let no_sb = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi", "sandbox": false },
                    "exec_id": "pre-shell-nosb",
                    "project_root": "project",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(no_sb["isError"], true, "{no_sb}");
        assert!(
            no_sb["output"]
                .as_str()
                .unwrap()
                .contains("scoped shell requires a sandbox"),
            "{no_sb}"
        );
        assert!(requests.try_recv().is_err());

        // 3. Protected worker paths and secret cwds are still rejected without prompting.
        let prot = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "pwd", "cwd": ".local/share" },
                    "exec_id": "pre-shell-prot",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(prot["isError"], true, "{prot}");
        assert!(
            prot["output"]
                .as_str()
                .unwrap()
                .contains("protected worker path"),
            "{prot}"
        );

        let sec_cwd = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "pwd", "cwd": ".env" },
                    "exec_id": "pre-shell-sec",
                    "project_root": "project",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(sec_cwd["isError"], true, "{sec_cwd}");
        assert!(
            sec_cwd["output"].as_str().unwrap().contains("secret file"),
            "{sec_cwd}"
        );
        assert!(requests.try_recv().is_err());

        // 4. bwrap still confines root to the target subdir when available.
        #[cfg(target_os = "linux")]
        if harness_core::tools::shell::bwrap_caps().await.available {
            let cmd = format!(
                "printf 'PWD=%s\\n' \"$(pwd)\"; cat ./ok.txt; cat {}/sibling.txt 2>&1; echo sib=$?",
                root.display()
            );
            let bw = peer
                .request(
                    METHOD_TOOL_CALL_V1,
                    json!({
                        "name": "shell",
                        "arguments": { "command": cmd, "cwd": "sub" },
                        "exec_id": "pre-shell-bwrap",
                        "project_root": "project",
                        "pre_approved": true,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(bw["isError"], false, "{bw}");
            let bout = bw["output"].as_str().unwrap();
            assert!(
                bout.lines()
                    .any(|l| l == format!("PWD={}", root.join("project/sub").display())),
                "{bout}"
            );
            assert!(bout.contains("SUB_OK_SENTINEL"), "{bout}");
            assert!(!bout.contains("SIBLING_SECRET_SENTINEL"), "{bout}");
            assert!(bout.contains("sib=1"), "{bout}");
            assert!(requests.try_recv().is_err());
        }

        task.abort();
    }

    #[tokio::test]
    async fn pre_approved_scoped_shell_enforces_policy_lease_and_clamps_timeout() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pub")).unwrap();
        let policy_path = state.path().join("policy.toml");
        write_private_file(
            &policy_path,
            "serial = 1\nmax_lease_ttl_secs = 1\nallow_free_exec = true\nrequire_lease = [\"shell\"]\n",
        );

        let mut cfg = test_worker_cfg(root, PermissionMode::Ask);
        cfg.policy_file = Some(policy_path);
        cfg.audit_log_file = Some(state.path().join("audit.jsonl"));
        cfg.identity_file = Some(state.path().join("identity.json"));
        let (peer, mut requests, task, _rt) = spawn_scoped_rt(cfg).await;

        // Without a lease, pre_approved=true is still denied before prompting.
        let unleased = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi" },
                    "exec_id": "pre-policy-1",
                    "project_root": "pub",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(unleased["isError"], true, "{unleased}");
        assert!(
            unleased["output"]
                .as_str()
                .unwrap()
                .contains("exact lease reference is required"),
            "{unleased}"
        );
        assert!(requests.try_recv().is_err());

        let now = now_ms() / 1000;
        peer.request(
            "worker/lease_grant",
            json!({
                "lease_id": "ls-pre-1",
                "task_id": "t-pre-1",
                "principal": "user:alice",
                "worker_id": "test-worker",
                "capability": "shell",
                "issued_at": now,
                "expires_at": now + 60,
            }),
        )
        .await
        .unwrap();

        let clamped = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "sleep 5", "timeout_ms": 10000 },
                    "exec_id": "pre-policy-2",
                    "project_root": "pub",
                    "lease": {
                        "task_id": "t-pre-1",
                        "principal": "user:alice",
                        "lease_id": "ls-pre-1",
                    },
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(clamped["isError"], true, "{clamped}");
        let msg = clamped["output"].as_str().unwrap();
        assert!(msg.contains("command timed out after"), "{msg}");
        let after = msg.split("command timed out after ").nth(1).unwrap();
        let ms: u64 = after.split(" ms").next().unwrap().parse().unwrap();
        assert!(ms <= 1000, "expected clamped timeout <= 1000ms, got {ms}");
        assert!(requests.try_recv().is_err());

        let audit = std::fs::read_to_string(state.path().join("audit.jsonl")).unwrap();
        assert_eq!(audit.matches("\"lease_used\"").count(), 1, "{audit}");
        task.abort();
    }

    #[tokio::test]
    async fn unapproved_shell_and_pre_approved_edit_still_prompt_and_read_plan_drain_deny() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("project")).unwrap();
        std::fs::write(root.join("project/a.txt"), "hello").unwrap();

        let cfg = test_worker_cfg(root.clone(), PermissionMode::Ask);
        let (peer, mut requests, task, rt) = spawn_scoped_rt(cfg).await;

        // 1. Ask + shell + pre_approved=false MUST still prompt.
        let shell_call = {
            let peer = peer.clone();
            tokio::spawn(async move {
                peer.request(
                    METHOD_TOOL_CALL_V1,
                    json!({
                        "name": "shell",
                        "arguments": { "command": "echo manual" },
                        "exec_id": "ask-manual-shell",
                        "project_root": "project",
                        "pre_approved": false,
                    }),
                )
                .await
                .unwrap()
            })
        };
        let req = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req.method, "fleet/permission_request");
        assert_eq!(req.params["task_id"], "exec:ask-manual-shell");
        req.responder
            .ok(json!({ "decision": "deny" }))
            .await
            .unwrap();
        let denied_shell = shell_call.await.unwrap();
        assert_eq!(denied_shell["isError"], true, "{denied_shell}");
        assert!(
            denied_shell["output"]
                .as_str()
                .unwrap()
                .contains("approval was denied"),
            "{denied_shell}"
        );

        // 2. Ask + edit + pre_approved=true MUST still prompt.
        let edit_call = {
            let peer = peer.clone();
            tokio::spawn(async move {
                peer.request(
                    METHOD_TOOL_CALL_V1,
                    json!({
                        "name": "edit",
                        "arguments": { "path": "a.txt", "old_text": "hello", "new_text": "hacked" },
                        "exec_id": "ask-pre-edit",
                        "project_root": "project",
                        "pre_approved": true,
                    }),
                )
                .await
                .unwrap()
            })
        };
        let edit_req = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edit_req.method, "fleet/permission_request");
        assert_eq!(edit_req.params["task_id"], "exec:ask-pre-edit");
        edit_req
            .responder
            .ok(json!({ "decision": "deny" }))
            .await
            .unwrap();
        let denied_edit = edit_call.await.unwrap();
        assert_eq!(denied_edit["isError"], true, "{denied_edit}");
        assert_eq!(
            std::fs::read_to_string(root.join("project/a.txt")).unwrap(),
            "hello"
        );

        // 3. Draining denies pre_approved=true shell.
        rt.draining.store(true, Ordering::SeqCst);
        let draining_res = peer
            .request(
                METHOD_TOOL_CALL_V1,
                json!({
                    "name": "shell",
                    "arguments": { "command": "echo hi" },
                    "exec_id": "drain-shell",
                    "project_root": "project",
                    "pre_approved": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(draining_res["isError"], true, "{draining_res}");
        assert!(
            draining_res["output"]
                .as_str()
                .unwrap()
                .contains("worker is draining"),
            "{draining_res}"
        );
        assert!(requests.try_recv().is_err());
        task.abort();

        // 4. AutoRead and Plan deny pre_approved=true shell.
        for mode in [PermissionMode::AutoRead, PermissionMode::Plan] {
            let (peer, mut reqs, task, _rt) =
                spawn_scoped_rt(test_worker_cfg(root.clone(), mode)).await;
            let res = peer
                .request(
                    METHOD_TOOL_CALL_V1,
                    json!({
                        "name": "shell",
                        "arguments": { "command": "echo hi" },
                        "exec_id": "ro-shell",
                        "project_root": "project",
                        "pre_approved": true,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(res["isError"], true, "{mode}: {res}");
            assert!(
                res["output"]
                    .as_str()
                    .unwrap()
                    .contains("tool denied in worker permission mode"),
                "{mode}: {res}"
            );
            assert!(reqs.try_recv().is_err());
            task.abort();
        }
    }
}
