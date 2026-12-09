use super::*;

impl AdminAgent {
    pub(super) async fn apply_model(
        &self,
        rpc: &RpcClient,
        session_id: &str,
        backend: BackendPreset,
        requested: &str,
    ) -> Result<()> {
        let (config_id, resolved_id, unchanged) = {
            let st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            let resolved = resolve_live_id(requested, &st.models.available);
            if !st.models.available.is_empty()
                && !st.models.available.iter().any(|m| m.id == resolved)
            {
                bail!("unknown model `{requested}`");
            }
            let unchanged = st.models.current_model.as_deref() == Some(resolved.as_str());
            (st.models.config_id.clone(), resolved, unchanged)
        };
        if unchanged {
            return Ok(());
        }

        let res = match config_id {
            Some(cid) => {
                let first = rpc
                    .request(
                        "session/set_config_option",
                        set_config_option_params(session_id, &cid, &resolved_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        rpc.request(
                            "session/set_model",
                            set_model_params(session_id, &resolved_id),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            None => {
                let first = rpc
                    .request(
                        "session/set_model",
                        set_model_params(session_id, &resolved_id),
                    )
                    .await;
                match first {
                    Ok(v) => v,
                    Err(err) if is_method_not_found_error(&err) => {
                        rpc.request(
                            "session/set_config_option",
                            set_config_option_params(session_id, "model", &resolved_id),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        let updated = parse_session_models(&res);
        let merged_available = merge_available_for_backend(&updated.available, backend);
        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            st.models.apply_update(updated, merged_available);
            st.models.current_model = Some(resolved_id);
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));
        Ok(())
    }

    pub(super) async fn apply_reasoning(
        &self,
        rpc: &RpcClient,
        session_id: &str,
        requested: &str,
    ) -> Result<()> {
        let (config_id, resolved_id, unchanged) = {
            let st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            if requested.trim().eq_ignore_ascii_case("default")
                && !st
                    .models
                    .available_reasoning
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case("default"))
            {
                return Ok(());
            }
            let Some(cid) = st.models.reasoning_config_id.clone() else {
                bail!("this backend/model does not expose a reasoning/effort config option");
            };
            let resolved = resolve_reasoning_id(requested, &st.models.available_reasoning);
            if !st.models.available_reasoning.is_empty()
                && !st
                    .models
                    .available_reasoning
                    .iter()
                    .any(|m| m.id == resolved)
            {
                bail!("unknown reasoning level `{requested}`");
            }
            let unchanged = st.models.current_reasoning.as_deref() == Some(resolved.as_str());
            (cid, resolved, unchanged)
        };
        if unchanged {
            return Ok(());
        }

        let res = rpc
            .request(
                "session/set_config_option",
                set_config_option_params(session_id, &config_id, &resolved_id),
            )
            .await?;

        let updated = parse_session_models(&res);
        {
            let mut st = self
                .status_state
                .lock()
                .expect("status_state lock poisoned");
            let merged_available = merge_available_for_backend(&updated.available, st.backend);
            st.models.apply_update(updated, merged_available);
            st.models.current_reasoning = Some(resolved_id);
        }
        self.emit(json!({
            "kind": "config_updated",
            "status": self.status(),
        }));
        Ok(())
    }
}

pub(super) fn merge_available_for_backend(
    available: &[ModelInfo],
    backend: BackendPreset,
) -> Option<Vec<ModelInfo>> {
    if available.is_empty() {
        return None;
    }
    Some(if backend == BackendPreset::Custom {
        available.to_vec()
    } else {
        crate::backends::merge_models(available.to_vec(), backend)
    })
}

fn is_method_not_found_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("RPC error -32601:") || msg.contains("RPC error -32002:")
}

fn normalize_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn resolve_live_id(requested: &str, available: &[ModelInfo]) -> String {
    let trimmed = requested.trim();
    if available.is_empty() {
        return trimmed.to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    let req_norm = normalize_key(trimmed);
    if !req_norm.is_empty()
        && let Some(m) = available
            .iter()
            .find(|m| normalize_key(&m.name) == req_norm || normalize_key(&m.id) == req_norm)
    {
        return m.id.clone();
    }
    trimmed.to_string()
}

fn resolve_reasoning_id(requested: &str, available: &[ModelInfo]) -> String {
    let trimmed = requested.trim();
    let req_norm = normalize_key(trimmed);
    let alias_target = match req_norm.as_str() {
        "extra" | "extrahigh" => Some("xhigh"),
        "med" => Some("medium"),
        "min" => Some("low"),
        _ => None,
    };
    if available.is_empty() {
        return alias_target.unwrap_or(trimmed).to_string();
    }
    if let Some(m) = available
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return m.id.clone();
    }
    if !req_norm.is_empty() {
        if let Some(m) = available
            .iter()
            .find(|m| normalize_key(&m.name) == req_norm || normalize_key(&m.id) == req_norm)
        {
            return m.id.clone();
        }
        if let Some(alias) = alias_target
            && let Some(m) = available.iter().find(|m| m.id.eq_ignore_ascii_case(alias))
        {
            return m.id.clone();
        }
    }
    trimmed.to_string()
}
