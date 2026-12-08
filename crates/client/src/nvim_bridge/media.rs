use super::*;

// ---------------------------------------------------------------------------
// Cast playback and PTY shells
// ---------------------------------------------------------------------------

/// Optional client-chosen id of a cast or shell.
pub(super) fn media_id(params: &Value) -> Result<Option<&str>, RpcError> {
    let id = opt_str(params, "id")?;
    if let Some(id) = id
        && (id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    {
        return Err(invalid_params(
            "`id` must be 1-64 characters of letters, digits, `.`, `_` or `-`",
        ));
    }
    Ok(id)
}

pub(super) fn cast_hud_json(id: &str, entry: &CastPlayerEntry) -> Value {
    let hud = entry.player.hud_state();
    let passed = entry
        .player
        .markers()
        .iter()
        .filter(|m| m.time <= hud.elapsed + 1e-9)
        .count();
    json!({
        "id": id,
        "tab": entry.tab,
        "playing": hud.playing,
        "paused": !hud.playing,
        "position": hud.elapsed,
        "elapsed": hud.elapsed,
        "duration": hud.duration,
        "speed": hud.speed,
        "idle_limit": hud.idle_limit,
        "markers_count": hud.markers_count,
        // 1-based index of the last marker at or before the position; 0 before the first.
        "marker_index": passed,
        "width": hud.width,
        "height": hud.height,
        "clipped": hud.clipped,
    })
}

/// The marker list only changes on open, so periodic HUD updates omit it.
pub(super) fn with_markers(mut hud: Value, player: &CastPlayer) -> Value {
    hud["markers"] = player
        .markers()
        .iter()
        .take(MAX_CAST_MARKERS)
        .map(|m| json!({"time": m.time, "label": m.label}))
        .collect();
    hud
}

pub(super) fn cast_frame_json(id: &str, tab: Option<&str>, frame: &CastFrame) -> Value {
    json!({
        "id": id,
        "tab": tab,
        "b64": frame.base64(),
        "position": frame.elapsed,
        "duration": frame.duration,
    })
}

/// Forwards PTY events to the actor. It holds the relay only while polling, so removing
/// the map entry is enough to tear the shell down.
pub(super) async fn pump_shell(
    relay: Weak<PtyRelay>,
    id: String,
    serial: u64,
    tx: mpsc::Sender<ShellMessage>,
) {
    let message = |event| ShellMessage {
        id: id.clone(),
        serial,
        event,
    };
    loop {
        let Some(strong) = relay.upgrade() else {
            return;
        };
        let mut data = Vec::new();
        let mut exit = None;
        while data.len() < SHELL_CHUNK_BYTES {
            match strong.try_next_output() {
                Some(PtyEvent::Output(bytes)) => data.extend_from_slice(&bytes),
                Some(PtyEvent::Exit(code)) => {
                    exit = Some(code);
                    break;
                }
                None => break,
            }
        }
        drop(strong);
        let idle = data.is_empty() && exit.is_none();
        if !data.is_empty() && tx.send(message(PtyEvent::Output(data))).await.is_err() {
            return;
        }
        if let Some(code) = exit {
            let _ = tx.send(message(PtyEvent::Exit(code))).await;
            return;
        }
        if idle {
            tokio::time::sleep(SHELL_POLL_INTERVAL).await;
        }
    }
}

impl UiActor {
    pub(super) fn next_media_serial(&mut self) -> u64 {
        self.state.next_media += 1;
        self.state.next_media
    }

    /// Workspace of a tab, falling back to the one the bridge was started with.
    pub(super) fn workspace_guard(&self, tab: &str) -> Option<&WorkspaceGuard> {
        self.state
            .tabs
            .get(tab)
            .and_then(|t| t.spec.as_ref())
            .or(self.cfg.session.as_ref())
            .map(|s| &s.guard)
    }

    /// Accepts a recording inside the workspace or inside the recording directories.
    /// Relative names are looked up in the workspace first.
    pub(super) fn resolve_cast(&self, tab: &str, raw: &str) -> Result<PathBuf, RpcError> {
        let stores: Vec<PathBuf> = self
            .cfg
            .data_dir
            .iter()
            .flat_map(|d| [d.join("recordings"), d.join("cache/casts")])
            .filter_map(|d| d.canonicalize().ok())
            .collect();
        let expanded = match (raw.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned(),
            _ => raw.to_string(),
        };
        let workspace = self.workspace_guard(tab).map(|g| g.root().to_path_buf());
        let mut denied = None;
        let mut failure = None;
        for root in workspace.iter().chain(&stores) {
            match PathConfiner::new(root).and_then(|c| c.resolve(&expanded)) {
                Ok(ConfinedPath::InsideWorkspace(path)) => return Ok(path),
                Ok(ConfinedPath::OutsideWorkspace(path)) => {
                    if stores.iter().any(|s| path.starts_with(s)) {
                        return Ok(path);
                    }
                    denied = Some(path);
                }
                Err(err) => failure = Some(err.to_string()),
            }
        }
        if let Some(path) = denied {
            return Err((
                ERR_DENIED,
                format!(
                    "{} is outside the workspace; copy it into ~/.mini_harness/recordings/",
                    path.display()
                ),
            ));
        }
        Err(invalid_params(failure.unwrap_or_else(|| {
            "no recording directory; put the file in ~/.mini_harness/recordings/".into()
        })))
    }

    /// The addressed player, or without `id` the newest one (preferring the tab's own).
    pub(super) fn target_cast(&self, params: &Value) -> Result<Option<String>, RpcError> {
        if let Some(id) = media_id(params)? {
            return Ok(self.state.casts.contains_key(id).then(|| id.to_string()));
        }
        let tab = opt_str(params, "tab")?;
        Ok(self
            .state
            .casts
            .iter()
            .max_by_key(|(_, c)| (tab.is_some() && c.tab.as_deref() == tab, c.serial))
            .map(|(id, _)| id.clone()))
    }

    pub(super) fn cast_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "cast/open" => self.cast_open(params),
            "cast/ctl" => self.cast_ctl(params),
            "cast/close" => {
                let closed = self
                    .target_cast(params)?
                    .and_then(|id| self.state.casts.remove(&id))
                    .is_some();
                Ok(json!({"ok": true, "closed": closed}))
            }
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    pub(super) fn cast_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        let requested = media_id(params)?;
        let tab = opt_str(params, "tab")?.map(str::to_string);
        // Without `path`, the id names a recording.
        let raw = match (opt_str(params, "path")?, requested) {
            (Some(path), _) => path.to_string(),
            (None, Some(id)) if id.ends_with(".cast") => id.to_string(),
            (None, Some(id)) => format!("{id}.cast"),
            (None, None) => return Err(invalid_params("give `path` or the `id` of a recording")),
        };
        if requested.is_some_and(|id| self.state.casts.contains_key(id)) {
            return Err(invalid_params(
                "that cast id is already open; cast/close it first",
            ));
        }
        if self.state.casts.len() >= MAX_CASTS {
            return Err((
                ERR_DENIED,
                "too many open recordings; close one first".into(),
            ));
        }
        let path = self.resolve_cast(tab.as_deref().unwrap_or(&self.state.active_tab), &raw)?;
        let title = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("cast")
            .to_string();
        let mut player = CastPlayer::load(&path).map_err(|e| invalid_params(format!("{e:#}")))?;
        let serial = self.next_media_serial();
        let id = requested.map_or_else(|| format!("c{serial}"), str::to_string);
        player.play();
        let first = player.tick(0.0);
        let now = Instant::now();
        let entry = CastPlayerEntry {
            player,
            tab,
            serial,
            last_tick: now,
            last_hud: now,
        };
        let hud = with_markers(cast_hud_json(&id, &entry), &entry.player);
        // Before `cast/hud`/`cast/frame`, so the client has a player to route them to.
        self.notify_ui(
            "cast/opened",
            json!({
                "id": &id,
                "width": hud["width"].clone(),
                "height": hud["height"].clone(),
                "duration": hud["duration"].clone(),
                "title": title,
            }),
        );
        self.notify_ui("cast/hud", hud.clone());
        if let Some(frame) = first.filter(|f| !f.data.is_empty()) {
            self.notify_ui(
                "cast/frame",
                cast_frame_json(&id, entry.tab.as_deref(), &frame),
            );
        }
        self.state.casts.insert(id, entry);
        Ok(hud)
    }

    /// Accepts `op` and also the `action` names cast.lua emits (`pause`, `seek`, `speed`,
    /// `marker`).
    pub(super) fn cast_ctl(&mut self, params: &Value) -> Result<Value, RpcError> {
        let op = match opt_str(params, "op")? {
            Some(op) => op,
            None => req_str(params, "action")?,
        };
        let value = params.get("value").filter(|v| !v.is_null());
        let number = |v: Option<&Value>| {
            v.and_then(Value::as_f64)
                .ok_or_else(|| invalid_params(format!("`{op}` needs a numeric `value`")))
        };
        let id = self.target_cast(params)?;
        let Some((id, entry)) = id.and_then(|id| self.state.casts.get_mut(&id).map(|e| (id, e)))
        else {
            return Err(invalid_params("no such cast; open it with cast/open"));
        };
        let player = &mut entry.player;
        let frame = match op {
            "toggle_pause" => {
                player.toggle_pause();
                None
            }
            "play" => {
                player.play();
                None
            }
            "pause" => {
                if value.and_then(Value::as_bool) == Some(false) {
                    player.play();
                } else {
                    player.pause();
                }
                None
            }
            "seek" => Some(player.seek(number(value)?)),
            "seek_relative" => Some(player.seek_relative(number(value)?)),
            // The cast saturates to 0..=100.
            "seek_percent" => Some(player.seek_percent(number(value)?.clamp(0.0, 100.0) as u8)),
            "speed" => {
                player.set_speed(number(value)?);
                None
            }
            "next_marker" => player.next_marker(),
            "prev_marker" => player.prev_marker(),
            "marker" => Some(player.seek(number(value.and_then(|v| v.get("position")))?)),
            _ => {
                return Err(invalid_params(
                    "unknown op; use toggle_pause, play, pause, seek, seek_relative, seek_percent, speed, next_marker or prev_marker",
                ));
            }
        };
        let now = Instant::now();
        entry.last_tick = now;
        entry.last_hud = now;
        let hud = cast_hud_json(&id, entry);
        let frame = frame.map(|f| cast_frame_json(&id, entry.tab.as_deref(), &f));
        if let Some(frame) = frame {
            self.notify_ui("cast/frame", frame);
        }
        self.notify_ui("cast/hud", hud.clone());
        Ok(hud)
    }

    pub(super) fn tick_casts(&mut self, now: Instant) {
        let mut out = Vec::new();
        for (id, entry) in &mut self.state.casts {
            if !entry.player.is_playing() {
                continue;
            }
            let dt = now.saturating_duration_since(entry.last_tick);
            entry.last_tick = now;
            if let Some(frame) = entry.player.tick(dt.as_secs_f64())
                && !frame.data.is_empty()
            {
                out.push((
                    "cast/frame",
                    cast_frame_json(id, entry.tab.as_deref(), &frame),
                ));
            }
            // The final HUD reports that playback stopped.
            if !entry.player.is_playing()
                || now.saturating_duration_since(entry.last_hud) >= CAST_HUD_INTERVAL
            {
                entry.last_hud = now;
                out.push(("cast/hud", cast_hud_json(id, entry)));
            }
        }
        for (method, params) in out {
            self.notify_ui(method, params);
        }
    }

    pub(super) fn shell_method(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if method == "shell/open" {
            return self.shell_open(params);
        }
        let id = media_id(params)?.ok_or_else(|| invalid_params("missing `id`"))?;
        if method == "shell/close" {
            let closed = self.state.shells.remove(id).is_some();
            return Ok(json!({"ok": true, "closed": closed}));
        }
        let shell = self
            .state
            .shells
            .get(id)
            .ok_or_else(|| invalid_params("no such shell; open one with /shell"))?;
        match method {
            "shell/input" => {
                let mut bytes = opt_str(params, "data")?
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec();
                if let Some(encoded) = opt_str(params, "b64")? {
                    bytes.extend(
                        b64_decode(encoded)
                            .ok_or_else(|| invalid_params("`b64` is not valid base64"))?,
                    );
                }
                if bytes.len() > MAX_SHELL_INPUT_BYTES {
                    return Err(invalid_params("input exceeds 64 KiB; paste it in parts"));
                }
                shell.input.try_send(bytes).map_err(|_| {
                    (
                        ERR_DENIED,
                        "the shell is not reading input; wait, or close it and open a new one"
                            .to_string(),
                    )
                })?;
            }
            "shell/resize" => {
                let size = |key: &str| {
                    u64_param(params, &[key])
                        .map(|v| u16::try_from(v).unwrap_or(u16::MAX))
                        .ok_or_else(|| invalid_params(format!("missing `{key}`")))
                };
                shell
                    .relay
                    .resize(size("cols")?, size("rows")?)
                    .map_err(|e| (ERR_DENIED, format!("{e:#}")))?;
            }
            other => return Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
        Ok(json!({"ok": true}))
    }

    /// `record_cast` is `true` or a bare file name; recordings never leave their directory.
    pub(super) fn shell_recording(
        &self,
        params: &Value,
        serial: u64,
    ) -> Result<Option<PathBuf>, RpcError> {
        let name = match params.get("record_cast") {
            None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
            Some(Value::Bool(true)) => {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                format!("shell-{secs}-{}-{serial}.cast", std::process::id())
            }
            Some(Value::String(name))
                if name.ends_with(".cast")
                    && Path::new(name)
                        .file_name()
                        .is_some_and(|f| f == name.as_str()) =>
            {
                name.clone()
            }
            Some(_) => {
                return Err(invalid_params(
                    "`record_cast` must be true or a file name ending in .cast",
                ));
            }
        };
        let dir = self
            .cfg
            .data_dir
            .as_ref()
            .ok_or_else(|| (ERR_DENIED, "HOME is not set; cannot record".to_string()))?
            .join("recordings");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|e| (ERR_DENIED, format!("cannot create {}: {e}", dir.display())))?;
        let path = dir.join(name);
        if path.symlink_metadata().is_ok() {
            return Err((
                ERR_DENIED,
                "that recording exists; choose a new file name".into(),
            ));
        }
        Ok(Some(path))
    }

    pub(super) fn shell_open(&mut self, params: &Value) -> Result<Value, RpcError> {
        let requested = media_id(params)?;
        let tab = opt_str(params, "tab")?
            .unwrap_or(&self.state.active_tab)
            .to_string();
        let Some(state) = self.state.tabs.get(&tab) else {
            return Err(invalid_params(format!(
                "unknown tab `{tab}`; open one with tab/open"
            )));
        };
        if state.server().is_some() {
            return Err((
                ERR_DENIED,
                "this tab is on a remote server and shells run locally; use a local tab".into(),
            ));
        }
        if requested.is_some_and(|id| self.state.shells.contains_key(id)) {
            return Err(invalid_params(
                "that shell id is in use; shell/close it first",
            ));
        }
        if self.state.shells.len() >= MAX_SHELLS {
            return Err((ERR_DENIED, "too many shells; exit one first".into()));
        }
        let cwd = opt_str(params, "cwd")?;
        let cwd = match (self.workspace_guard(&tab), cwd) {
            (Some(guard), Some(dir)) => guard
                .resolve_existing(dir)
                .map_err(|e| invalid_params(format!("bad cwd: {e:#}")))?,
            (Some(guard), None) => guard.root().to_path_buf(),
            (None, Some(dir)) => PathBuf::from(dir),
            (None, None) => std::env::current_dir()
                .map_err(|e| invalid_params(format!("no working directory; give `cwd`: {e}")))?,
        };
        let size = |key: &str, default| {
            u64_param(params, &[key]).map_or(default, |v| u16::try_from(v).unwrap_or(u16::MAX))
        };
        let cmd = opt_str(params, "cmd")?.filter(|c| !c.trim().is_empty());
        let serial = self.next_media_serial();
        let record = self.shell_recording(params, serial)?;
        let failed = |e: String| (ERR_DENIED, format!("cannot open a shell: {e}"));
        let relay = PtyRelay::spawn(
            cmd,
            &cwd,
            size("cols", 80),
            size("rows", 24),
            record.as_deref(),
        )
        .map(Arc::new)
        .map_err(|e| failed(format!("{e:#}")))?;
        let (input, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(SHELL_INPUT_QUEUE);
        let writer = Arc::downgrade(&relay);
        std::thread::Builder::new()
            .name("mh-pty-writer".into())
            .spawn(move || {
                while let Ok(data) = input_rx.recv() {
                    let Some(relay) = writer.upgrade() else {
                        break;
                    };
                    if let Err(err) = relay.write_input(&data) {
                        tracing::warn!(target: "mh::bridge::shell", "shell input failed: {err:#}");
                        break;
                    }
                }
            })
            .map_err(|e| failed(e.to_string()))?;
        let id = requested.map_or_else(|| format!("sh{serial}"), str::to_string);
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(pump_shell(
            Arc::downgrade(&relay),
            id.clone(),
            serial,
            self.shell_tx.clone(),
        )));
        let entry = ShellEntry {
            relay,
            input,
            tab: tab.clone(),
            serial,
        };
        self.state.shells.insert(id.clone(), entry);
        Ok(json!({
            "id": id,
            "tab": tab,
            "record_cast": record.map(|p| p.display().to_string()),
        }))
    }

    /// `/shell [cmd]` and `!cmd`: the UI did not ask by RPC, so tell it to show a terminal.
    pub(super) fn slash_shell(&mut self, tab: &str, cmd: Option<&str>) {
        match self.shell_open(&json!({"tab": tab, "cmd": cmd})) {
            // Queued ahead of any output, which arrives through the actor loop.
            Ok(opened) => self.notify_ui("shell/opened", opened),
            Err((_, msg)) => self.tab_notice(tab, NoticeLevel::Error, msg),
        }
    }

    /// `/replay [path]`: open the recording through the same path as `cast/open`, which
    /// announces it with `cast/opened`.
    pub(super) fn slash_replay(&mut self, tab: &str, target: Option<&str>) {
        let Some(target) = target else {
            self.tab_notice(tab, NoticeLevel::Warn, "usage: /replay <recording>");
            return;
        };
        if let Err((_, msg)) = self.cast_open(&json!({"path": target, "tab": tab})) {
            self.tab_notice(tab, NoticeLevel::Error, msg);
        }
    }

    pub(super) fn handle_shell(&mut self, msg: ShellMessage) {
        let ShellMessage { id, serial, event } = msg;
        let Some(shell) = self.state.shells.get(&id).filter(|s| s.serial == serial) else {
            return;
        };
        let tab = shell.tab.clone();
        match event {
            PtyEvent::Output(bytes) => self.notify_ui(
                "shell/output",
                json!({"id": id, "tab": tab, "b64": encode_base64(&bytes)}),
            ),
            PtyEvent::Exit(code) => {
                self.state.shells.remove(&id);
                self.notify_ui("shell/exit", json!({"id": id, "tab": tab, "code": code}));
            }
        }
    }
}
