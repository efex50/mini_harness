use super::*;

#[derive(Debug, Clone)]
pub struct FleetListSnapshot {
    pub workers: Vec<WorkerView>,
    pub acp_active: usize,
    pub acp_max: usize,
}

pub(super) fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

pub(super) fn extract_acp_capacity(res: &Value, server_info: &Value) -> Option<(u64, u64)> {
    for src in [res, server_info] {
        if let Some(acp) = src.get("acp")
            && let (Some(active), Some(max)) = (
                acp.get("active").and_then(Value::as_u64),
                acp.get("max").and_then(Value::as_u64),
            )
        {
            return Some((active, max));
        }
        if let (Some(active), Some(max)) = (
            src.get("acp_active").and_then(Value::as_u64),
            src.get("acp_max").and_then(Value::as_u64),
        ) {
            return Some((active, max));
        }
    }
    None
}

pub async fn run_fleet_list(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    selector: Option<String>,
    json_out: bool,
) -> i32 {
    if let Some(ref sel) = selector
        && let Err(err) = Selector::parse(sel)
    {
        eprintln!("invalid selector `{sel}`: {err}");
        return EXIT_CTL_ERR;
    }

    let (rpc, _notif_rx, server_info) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("error: {err:#}");
            return EXIT_CTL_ERR;
        }
    };

    let sel_str = selector.unwrap_or_else(|| "all".to_string());
    let res = match rpc
        .request("fleet/list", json!({ "selector": sel_str }))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("fleet/list failed: {err:#}");
            return map_rpc_error_to_exit(&err);
        }
    };

    if json_out {
        match serde_json::to_string_pretty(&res) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("failed to format JSON output: {err}");
                return EXIT_CTL_ERR;
            }
        }
        return EXIT_OK;
    }

    let workers_val = if res.is_array() {
        res.clone()
    } else {
        res.get("workers").cloned().unwrap_or_else(|| json!([]))
    };
    let workers: Vec<WorkerView> = match serde_json::from_value(workers_val) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("invalid fleet/list response: {err}");
            return EXIT_CTL_ERR;
        }
    };

    if workers.is_empty() {
        println!("No workers matched.");
    } else {
        for line in format_worker_table(&workers) {
            println!("{line}");
        }
    }

    if let Some((active, max)) = extract_acp_capacity(&res, &server_info) {
        eprintln!("ACP: {active}/{max}");
    }

    EXIT_OK
}

/// Fetches connected fleet workers matching `selector` (or all if `None`) and ACP slot capacity.
pub async fn fetch_fleet_list(
    target: &FleetClientTarget,
    selector: Option<&str>,
) -> Result<FleetListSnapshot> {
    if let Some(sel) = selector {
        Selector::parse(sel)?;
    }

    let (rpc, _notif_rx, server_info) =
        connect_ctl(&target.server, target.token.clone(), target.tls.as_ref()).await?;
    let sel_str = selector.unwrap_or("all");
    let res = rpc
        .request("fleet/list", json!({ "selector": sel_str }))
        .await
        .context("fleet/list failed")?;

    let workers_val = if res.is_array() {
        res.clone()
    } else {
        res.get("workers").cloned().unwrap_or_else(|| json!([]))
    };
    let workers: Vec<WorkerView> =
        serde_json::from_value(workers_val).context("invalid fleet/list response")?;
    let (acp_active, acp_max) = extract_acp_capacity(&res, &server_info)
        .map(|(active, max)| (active as usize, max as usize))
        .unwrap_or((0, 0));

    Ok(FleetListSnapshot {
        workers,
        acp_active,
        acp_max,
    })
}
