use super::*;

pub(super) fn format_disk_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if bytes >= TIB {
        format!("{:.1}T", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{}G", ((bytes as f64) / (GIB as f64)).round() as u64)
    } else if bytes >= MIB {
        format!("{}M", ((bytes as f64) / (MIB as f64)).round() as u64)
    } else if bytes >= KIB {
        format!("{}K", ((bytes as f64) / (KIB as f64)).round() as u64)
    } else {
        format!("{bytes}B")
    }
}

pub(super) fn format_health_col(h: &WorkerHealth) -> String {
    let load = h
        .load
        .map(|l| format!("{:.2}", l[0]))
        .unwrap_or_else(|| "-".to_string());
    let mem = match (h.mem_total_bytes, h.mem_available_bytes) {
        (Some(total), Some(avail)) if total > 0 => {
            let used = total.saturating_sub(avail);
            let pct = ((used as f64 / total as f64) * 100.0).round() as u64;
            format!("{pct}%")
        }
        _ => "-".to_string(),
    };
    let disk = h
        .disk_free_bytes
        .map(format_disk_bytes)
        .unwrap_or_else(|| "-".to_string());
    format!("{load} | {mem} | {disk}")
}

/// Strips ANSI escape sequences (CSI/OSC) and other C0 control characters from
/// worker-reported strings before printing them to a terminal (G12): a hostile worker
/// must not be able to inject terminal escapes through its hostname/tags/metadata.
pub(super) fn sanitize_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // Skip a CSI sequence: ESC [ ... final-byte (@-~), or any single
                // following byte for two-char escapes.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for f in chars.by_ref() {
                        if ('@'..='~').contains(&f) {
                            break;
                        }
                    }
                } else if chars.peek() == Some(&']') || chars.peek() == Some(&'P') {
                    // OSC / DCS: skip the payload through its terminator (BEL or ST).
                    chars.next();
                    let mut prev = '\0';
                    for f in chars.by_ref() {
                        if f == '\x07' {
                            break;
                        }
                        // ST = ESC \ (a two-byte terminator).
                        if prev == '\x1b' && f == '\\' {
                            break;
                        }
                        prev = f;
                    }
                } else if chars.peek().is_some() {
                    chars.next();
                }
            }
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

pub(super) fn format_worker_table(workers: &[WorkerView]) -> Vec<String> {
    let show_health = workers.iter().any(|w| w.health.is_some());
    let mut headers = vec![
        "ID", "OS/ARCH", "TAGS", "PERM", "CWD", "UP", "RTT", "STATUS", "TASKS",
    ];
    if show_health {
        headers.push("LOAD/MEM/DISK");
    }

    let rows: Vec<Vec<String>> = workers
        .iter()
        .map(|w| {
            let tags = if w.tags.is_empty() {
                "-".to_string()
            } else {
                sanitize_terminal(&w.tags.join(","))
            };
            let rtt = w
                .rtt_ms
                .map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".to_string());
            let tasks = format!("{}/{}", w.active_tasks, w.inflight);
            let mut row = vec![
                sanitize_terminal(&w.id),
                sanitize_terminal(&format!("{}/{}", w.os, w.arch)),
                tags,
                sanitize_terminal(&w.permission),
                sanitize_terminal(&w.cwd),
                format_uptime(w.connected_secs),
                rtt,
                sanitize_terminal(&w.status),
                tasks,
            ];
            if show_health {
                row.push(
                    w.health
                        .as_ref()
                        .map(format_health_col)
                        .unwrap_or_else(|| "-".to_string()),
                );
            }
            row
        })
        .collect();

    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(format_table_row(&headers, &widths));
    for row in &rows {
        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push(format_table_row(&refs, &widths));
    }
    lines
}

pub(super) fn format_table_row(cols: &[&str], widths: &[usize]) -> String {
    let mut line = String::new();
    for (i, (col, width)) in cols.iter().zip(widths.iter()).enumerate() {
        if i > 0 {
            line.push_str("  ");
        }
        if i == cols.len() - 1 {
            line.push_str(col);
        } else {
            line.push_str(&format!("{col:<width$}"));
        }
    }
    line
}
