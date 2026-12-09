//! Integrity checks for update artifacts: ELF sanity, SHA-256 and source allowlists.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use harness_core::fleet::proto::constant_time_eq;

use super::UpdateConfig;

const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;

/// Accepts only a little-endian ELF64 executable (or PIE) built for this host's architecture.
pub fn verify_elf64_host(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.len() < 20 {
        bail!("file is too small to be an ELF binary");
    }
    if &bytes[..4] != b"\x7fELF" {
        bail!("not an ELF file (bad magic)");
    }
    if bytes[4] != 2 {
        bail!("not a 64-bit ELF (EI_CLASS != ELFCLASS64)");
    }
    if bytes[5] != 1 {
        bail!("not a little-endian ELF (EI_DATA != ELFDATA2LSB)");
    }
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    if e_type != ET_EXEC && e_type != ET_DYN {
        bail!("ELF is neither an executable nor a PIE (e_type {e_type})");
    }
    let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    let host = host_machine();
    if machine != host {
        bail!("ELF architecture mismatch (e_machine {machine}, host expects {host})");
    }
    Ok(())
}

fn host_machine() -> u16 {
    if cfg!(target_arch = "aarch64") {
        EM_AARCH64
    } else {
        EM_X86_64
    }
}

/// Lowercase hex SHA-256 of a file, streamed.
pub fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex(ctx.finish().as_ref()))
}

/// Lowercase hex SHA-256 of in-memory bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `true` for exactly 64 hex digits.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Constant-time comparison of two hex SHA-256 strings (case-insensitive, both validated).
pub fn sha256_matches(expected: &str, actual: &str) -> bool {
    let (e, a) = (expected.trim(), actual.trim());
    if !is_sha256_hex(e) || !is_sha256_hex(a) {
        return false;
    }
    constant_time_eq(
        e.to_ascii_lowercase().as_bytes(),
        a.to_ascii_lowercase().as_bytes(),
    )
}

/// Where a `binary` update comes from, after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinarySourceKind {
    Https(String),
    /// Canonicalized path inside an allowed directory.
    Local(PathBuf),
}

/// Drops `?query` and `#fragment` (they may carry credentials) for display and logs.
pub fn strip_query(source: &str) -> &str {
    source.split(['?', '#']).next().unwrap_or(source)
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Validates a `binary` source: an allowlisted HTTPS URL, or a regular file under an allowed
/// local directory that is owned by this user, not world-writable and not a symlink.
pub fn validate_binary_source(
    source: &str,
    cfg: &UpdateConfig,
) -> anyhow::Result<BinarySourceKind> {
    let source = source.trim();
    if source.is_empty() || source.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid update source");
    }
    // Sources reach approval prompts and `<data>` blocks; markup and quote characters never
    // belong in a URL or path we accept.
    if source.contains(['<', '>', '"', '\'']) {
        bail!("update source contains forbidden characters (< > \" ')");
    }
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("https://") {
        validate_url(source, &cfg.allowed_url_prefixes)?;
        return Ok(BinarySourceKind::Https(source.to_string()));
    }
    if lower.starts_with("http://") {
        bail!("plain HTTP update sources are refused; use https://");
    }
    if lower.contains("://") {
        bail!("unsupported update source scheme");
    }
    let path = validate_local(Path::new(source), &cfg.allowed_local_dirs)?;
    Ok(BinarySourceKind::Local(path))
}

fn validate_url(url: &str, prefixes: &[String]) -> anyhow::Result<()> {
    // Queries and fragments can carry credentials or smuggle a different resource past the
    // prefix allowlist; downloads must be plain paths.
    if url.contains(['?', '#']) {
        bail!("update URL must not contain a query string or fragment");
    }
    let rest = &url["https://".len()..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        bail!("update URL must not contain credentials or an empty host");
    }
    let path_part = rest[authority.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let lowered = path_part.to_ascii_lowercase();
    if path_part.contains('\\')
        || path_part.split('/').any(|seg| seg == "." || seg == "..")
        || lowered.contains("%2e")
        || lowered.contains("%2f")
        || lowered.contains("%5c")
    {
        bail!("update URL contains a path traversal sequence");
    }
    let allowed = prefixes.iter().any(|prefix| {
        let prefix = prefix.trim();
        if !prefix.to_ascii_lowercase().starts_with("https://") {
            return false;
        }
        match url.get(..prefix.len()) {
            Some(head) if head.eq_ignore_ascii_case(prefix) => {
                // `https://host` must not match `https://host.evil.com`.
                prefix.ends_with('/')
                    || matches!(
                        url[prefix.len()..].chars().next(),
                        None | Some('/' | '?' | '#')
                    )
            }
            _ => false,
        }
    });
    if !allowed {
        bail!("update URL is not under any allowed_url_prefixes entry");
    }
    Ok(())
}

fn validate_local(path: &Path, allowed_dirs: &[PathBuf]) -> anyhow::Result<PathBuf> {
    if !path.is_absolute() {
        bail!("local update source must be an absolute path");
    }
    let canonical = path
        .canonicalize()
        .with_context(|| format!("cannot resolve update source {}", path.display()))?;
    let inside = allowed_dirs.iter().any(|dir| {
        dir.canonicalize()
            .map(|d| canonical.starts_with(&d))
            .unwrap_or(false)
    });
    if !inside {
        bail!("local update source is not under any allowed_local_dirs entry");
    }
    // O_NOFOLLOW guards the final component; the metadata comes from the opened descriptor.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&canonical)
        .with_context(|| format!("cannot open update source {}", canonical.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("local update source is not a regular file");
    }
    if meta.uid() != current_uid() {
        bail!("local update source is not owned by the server user");
    }
    if meta.mode() & 0o022 != 0 {
        bail!("local update source is group- or world-writable");
    }
    Ok(canonical)
}

/// Reads a small private JSON-ish file: `O_NOFOLLOW`, regular, owned by this user, mode `0600`,
/// at most `max_bytes`. Shared by the pending-update trigger and the apply job.
pub(super) fn read_private_file(path: &Path, max_bytes: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.uid() != current_uid() {
        bail!("{} is not owned by the server user", path.display());
    }
    if meta.mode() & 0o777 != 0o600 {
        bail!("{} must have mode 0600", path.display());
    }
    if meta.len() > max_bytes {
        bail!("{} is larger than {max_bytes} bytes", path.display());
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        bail!("{} is larger than {max_bytes} bytes", path.display());
    }
    Ok(out)
}

/// Ids end up in file names and unit names: letters, digits, `-` and `_` only.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
