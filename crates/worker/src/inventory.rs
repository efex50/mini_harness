//! R7 inventory collector. Reads `/proc`, `/sys`, `/etc` and the package database on Linux;
//! other platforms report only the basics. Blocking: call from `spawn_blocking`.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_core::inventory_detail::{
    DetailedInventory, DiskInfo, MAX_SOFTWARE, NicInfo, SoftwareItem,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_OUTPUT_CAP: u64 = 4 * 1024 * 1024;

fn read_trim(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Runs a read-only helper without a shell, with a deadline and an output cap.
fn run(program: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(COMMAND_OUTPUT_CAP).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let out = rx.recv_timeout(COMMAND_TIMEOUT).ok();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if out.is_some() && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    out.map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Parses `name\tversion` lines.
pub fn parse_packages(out: &str, source: &str) -> Vec<SoftwareItem> {
    out.lines()
        .filter_map(|l| {
            let (name, version) = l.split_once('\t')?;
            (!name.is_empty()).then(|| SoftwareItem {
                name: name.to_string(),
                version: version.trim().to_string(),
                source: source.to_string(),
            })
        })
        .take(MAX_SOFTWARE)
        .collect()
}

/// `PRETTY` fields of `/etc/os-release`: `(NAME, VERSION_ID)`.
pub fn parse_os_release(s: &str) -> (String, String) {
    let field = |key: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().trim_matches('"').to_string())
            .unwrap_or_default()
    };
    (field("NAME"), field("VERSION_ID"))
}

/// Members of the `sudo` / `wheel` / `admin` groups plus `root`.
pub fn parse_admins(group_file: &str) -> Vec<String> {
    let mut admins = std::collections::BTreeSet::from(["root".to_string()]);
    for line in group_file.lines() {
        let mut parts = line.split(':');
        let Some(name) = parts.next() else { continue };
        if !matches!(name, "sudo" | "wheel" | "admin") {
            continue;
        }
        if let Some(members) = parts.nth(2) {
            admins.extend(
                members
                    .split(',')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToString::to_string),
            );
        }
    }
    admins.into_iter().collect()
}

/// Unique user names from `who` output.
pub fn parse_who(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(ToString::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn sorted_dir(path: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

pub fn collect() -> DetailedInventory {
    let mut inv = DetailedInventory {
        collected_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        ..Default::default()
    };
    inv.hw.cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(0);
    inv.os.name = std::env::consts::OS.to_string();

    if cfg!(target_os = "linux") {
        let cpuinfo = read_trim("/proc/cpuinfo");
        inv.hw.cpu = cpuinfo
            .lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        let (total, _) = harness_core::fleet::health::parse_meminfo(&read_trim("/proc/meminfo"));
        inv.hw.ram_bytes = total.unwrap_or(0);
        for name in sorted_dir("/sys/block") {
            if ["loop", "ram", "zram", "dm-"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                continue;
            }
            let base = format!("/sys/block/{name}");
            let sectors: u64 = read_trim(format!("{base}/size")).parse().unwrap_or(0);
            inv.hw.disks.push(DiskInfo {
                model: read_trim(format!("{base}/device/model")),
                size_bytes: sectors.saturating_mul(512),
                name,
            });
        }
        for name in sorted_dir("/sys/class/net") {
            // Virtual per-container interfaces would change the content hash constantly.
            if name == "lo" || name.starts_with("veth") {
                continue;
            }
            inv.hw.nics.push(NicInfo {
                mac: read_trim(format!("/sys/class/net/{name}/address")),
                name,
            });
        }
        // Usually readable by root only.
        inv.hw.serial = read_trim("/sys/class/dmi/id/product_serial");
        inv.hw.model = read_trim("/sys/class/dmi/id/product_name");

        let (name, version) = parse_os_release(&read_trim("/etc/os-release"));
        if !name.is_empty() {
            inv.os.name = name;
        }
        inv.os.version = version;
        inv.os.kernel = read_trim("/proc/sys/kernel/osrelease");
        inv.os.uptime_secs =
            harness_core::fleet::health::parse_uptime(&read_trim("/proc/uptime")).unwrap_or(0);

        if let Some(out) = run("dpkg-query", &["-W", "-f=${Package}\t${Version}\n"]) {
            inv.software = parse_packages(&out, "dpkg");
        }
        if inv.software.is_empty()
            && let Some(out) = run("rpm", &["-qa", "--qf", "%{NAME}\t%{VERSION}-%{RELEASE}\n"])
        {
            inv.software = parse_packages(&out, "rpm");
        }
        inv.software.sort_by(|a, b| a.name.cmp(&b.name));
        inv.users.logged_in = run("who", &[]).map(|o| parse_who(&o)).unwrap_or_default();
        inv.users.admins = parse_admins(&read_trim("/etc/group"));
    }
    inv.sanitize();
    inv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers() {
        let p = parse_packages("bash\t5.2-1\nbad line\nzlib\t1.3\n", "dpkg");
        assert_eq!(p.len(), 2);
        assert_eq!(
            (p[0].name.as_str(), p[0].version.as_str()),
            ("bash", "5.2-1")
        );
        assert_eq!(
            parse_os_release("NAME=\"Fedora Linux\"\nVERSION_ID=44\n"),
            ("Fedora Linux".to_string(), "44".to_string())
        );
        assert_eq!(
            parse_admins("wheel:x:10:efe,ops\nusers:x:100:bob\n"),
            ["efe", "ops", "root"]
        );
        assert_eq!(parse_who("a tty1 x\nb pts/0 y\na pts/1 z\n"), ["a", "b"]);
    }

    #[test]
    fn collect_produces_hashed_document() {
        let inv = collect();
        assert_eq!(inv.sha256, inv.content_hash());
        assert!(inv.collected_at_unix > 0);
    }
}
