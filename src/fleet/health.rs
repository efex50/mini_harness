//! Lightweight worker health metrics (F9), read from `/proc` on Linux.
//!
//! Sent by workers in the `ping` reply (`"health": {...}`). Every field is optional so other
//! platforms (or restricted `/proc`) simply omit what they cannot read; servers that do not
//! know the field ignore it.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerHealth {
    /// 1 / 5 / 15 minute load averages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_available_bytes: Option<u64>,
    /// Free bytes available to unprivileged users on the workspace filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total_bytes: Option<u64>,
    /// Host uptime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    /// Worker daemon uptime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_uptime_secs: Option<u64>,
    /// Running prompt (ACP) tasks on the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_tasks: Option<u32>,
    /// Running streamed exec commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execs: Option<u32>,
}

/// Threshold evaluation used by the admin UI badge (`ok` / `warn` / `crit`).
pub fn health_level(h: &WorkerHealth) -> &'static str {
    let mut level = 0u8;
    if let (Some(total), Some(avail)) = (h.mem_total_bytes, h.mem_available_bytes)
        && total > 0
    {
        let pct_free = avail as f64 / total as f64;
        if pct_free < 0.05 {
            level = level.max(2);
        } else if pct_free < 0.15 {
            level = level.max(1);
        }
    }
    if let Some(free) = h.disk_free_bytes {
        let total = h.disk_total_bytes.unwrap_or(0);
        let pct_free = if total > 0 {
            free as f64 / total as f64
        } else {
            1.0
        };
        if free < 1 << 30 || pct_free < 0.05 {
            level = level.max(2);
        } else if free < 5 << 30 || pct_free < 0.10 {
            level = level.max(1);
        }
    }
    if let (Some(load), Some(cpus)) = (h.load, h.cpus)
        && cpus > 0
    {
        let per_cpu = load[0] / f64::from(cpus);
        if per_cpu > 2.0 {
            level = level.max(2);
        } else if per_cpu > 1.0 {
            level = level.max(1);
        }
    }
    match level {
        0 => "ok",
        1 => "warn",
        _ => "crit",
    }
}

/// Collects host metrics for `workspace` (a few small blocking reads; cheap).
pub fn collect(workspace: &Path) -> WorkerHealth {
    let mut h = WorkerHealth {
        cpus: std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok()),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/loadavg") {
            h.load = parse_loadavg(&s);
        }
        if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
            let (total, avail) = parse_meminfo(&s);
            h.mem_total_bytes = total;
            h.mem_available_bytes = avail;
        }
        if let Ok(s) = std::fs::read_to_string("/proc/uptime") {
            h.uptime_secs = parse_uptime(&s);
        }
    }
    #[cfg(unix)]
    if let Some((free, total)) = statvfs(workspace) {
        h.disk_free_bytes = Some(free);
        h.disk_total_bytes = Some(total);
    }
    #[cfg(not(unix))]
    let _ = workspace;
    h
}

pub fn parse_loadavg(s: &str) -> Option<[f64; 3]> {
    let mut it = s.split_whitespace().map(str::parse::<f64>);
    Some([it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?])
}

/// `(MemTotal, MemAvailable)` in bytes.
pub fn parse_meminfo(s: &str) -> (Option<u64>, Option<u64>) {
    let field = |name: &str| {
        s.lines().find_map(|l| {
            let rest = l.strip_prefix(name)?.strip_prefix(':')?;
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            kb.checked_mul(1024)
        })
    };
    (field("MemTotal"), field("MemAvailable"))
}

pub fn parse_uptime(s: &str) -> Option<u64> {
    let secs: f64 = s.split_whitespace().next()?.parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then_some(secs as u64)
}

/// `(available, total)` bytes of the filesystem holding `path` (POSIX `statvfs`).
#[cfg(unix)]
fn statvfs(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c` is a valid NUL-terminated path; `buf` is a writable `struct statvfs`.
    let rc = unsafe { libc::statvfs(c.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so the struct is initialized.
    let st = unsafe { buf.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    #[allow(clippy::unnecessary_cast)]
    Some((
        (st.f_bavail as u64).saturating_mul(unit),
        (st.f_blocks as u64).saturating_mul(unit),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        assert_eq!(
            parse_loadavg("0.52 0.58 0.59 1/1234 5678\n"),
            Some([0.52, 0.58, 0.59])
        );
        assert_eq!(parse_loadavg("garbage"), None);
        let mem = "MemTotal:       16314920 kB\nMemFree:  1 kB\nMemAvailable:    8000000 kB\n";
        assert_eq!(
            parse_meminfo(mem),
            (Some(16_314_920 * 1024), Some(8_000_000 * 1024))
        );
        assert_eq!(parse_meminfo("nothing"), (None, None));
        assert_eq!(parse_uptime("12345.67 999.0\n"), Some(12345));
        assert_eq!(parse_uptime("-1 0"), None);
    }

    #[test]
    fn levels_follow_thresholds() {
        let mut h = WorkerHealth::default();
        assert_eq!(health_level(&h), "ok");
        h.mem_total_bytes = Some(100);
        h.mem_available_bytes = Some(10);
        assert_eq!(health_level(&h), "warn");
        h.mem_available_bytes = Some(1);
        assert_eq!(health_level(&h), "crit");
        h.mem_available_bytes = Some(90);
        h.disk_free_bytes = Some(512 << 20);
        h.disk_total_bytes = Some(100 << 30);
        assert_eq!(health_level(&h), "crit");
        h.disk_free_bytes = Some(50 << 30);
        h.load = Some([3.0, 1.0, 1.0]);
        h.cpus = Some(2);
        assert_eq!(health_level(&h), "warn");
    }

    #[test]
    fn collect_on_this_host_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let h = collect(dir.path());
        #[cfg(target_os = "linux")]
        {
            assert!(h.disk_total_bytes.unwrap_or(0) > 0);
            assert!(h.mem_total_bytes.unwrap_or(0) > 0);
        }
        let _ = h;
    }
}
