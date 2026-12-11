use super::*;

const LAST_USED_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
static TEMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(1);

impl TokenStoreInner {
    pub(super) fn maybe_flush_last_used(&mut self) {
        if self.path.is_none() && self.db.is_none() {
            return;
        }
        let should_flush = self
            .last_flush
            .is_none_or(|t| t.elapsed() >= LAST_USED_FLUSH_INTERVAL);
        if should_flush && let Err(err) = self.save_to_disk() {
            eprintln!("[tokens] failed to persist last-used times: {err:#}");
            // Throttle the retry (and this warning) like a successful flush.
            self.last_flush = Some(Instant::now());
        }
    }

    pub(super) fn save_to_disk(&mut self) -> anyhow::Result<()> {
        if self.db.is_none() && self.path.is_none() {
            return Ok(());
        }
        let mut tokens: Vec<TokenRecord> = self.records.values().cloned().collect();
        tokens.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        if let Some(ref db) = self.db {
            db.save_tokens(&tokens)?;
            self.last_flush = Some(Instant::now());
            return Ok(());
        }
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let payload = PersistedStore { version: 1, tokens };
        let mut json =
            serde_json::to_vec_pretty(&payload).context("failed to serialize token store")?;
        json.push(b'\n');

        write_atomic_secure(path, &json)?;
        self.last_flush = Some(Instant::now());
        Ok(())
    }
}

pub(super) fn verify_secure_file_permissions(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .with_context(|| format!("failed to stat token store {path:?}"))?;
        let mode = meta.permissions().mode();
        if (mode & 0o077) != 0 {
            bail!(
                "refusing to load token store {path:?} with insecure permissions {:04o} (must be 0600 or stricter)",
                mode & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn write_atomic_secure(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("failed to create token store directory {p:?}"))?;
            p
        }
        _ => Path::new("."),
    };

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tokens.json");
    let seq = TEMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = (|| -> anyhow::Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp token store {tmp_path:?}"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to rename {tmp_path:?} to {path:?}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

fn non_empty_os_str(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|s| !s.to_string_lossy().trim().is_empty())
}

pub(super) fn resolve_token_store_path(
    override_dir: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(dir) = non_empty_os_str(override_dir) {
        return PathBuf::from(dir).join("tokens.json");
    }
    if let Some(xdg) = non_empty_os_str(xdg_config_home) {
        return PathBuf::from(xdg).join("mini_harness").join("tokens.json");
    }
    if let Some(home_dir) = non_empty_os_str(home) {
        return PathBuf::from(home_dir)
            .join(".config")
            .join("mini_harness")
            .join("tokens.json");
    }
    PathBuf::from(".mini_harness").join("tokens.json")
}
