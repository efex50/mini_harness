//! Offline admin helpers for signed policy updates (`worker policy-keygen` / `policy-sign`).

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use harness_core::policy::{sign_policy_envelope, write_atomic_private};

use crate::cli::{PolicyKeygenArgs, PolicySignArgs};
use crate::fleet::identity::generate_ed25519_keypair;
use crate::fleet::proto::{b64_decode, b64_encode};

/// Writes `<key_id>.key` (0600, keep offline) and `<key_id>.pub` (copy to the workers).
pub fn keygen(args: PolicyKeygenArgs) -> anyhow::Result<()> {
    let id = &args.key_id;
    if id.is_empty()
        || id.starts_with('.')
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(anyhow!(
            "key id must be [A-Za-z0-9._-] and not start with `.`"
        ));
    }
    std::fs::create_dir_all(&args.out_dir)?;
    let key_path = args.out_dir.join(format!("{id}.key"));
    let pub_path = args.out_dir.join(format!("{id}.pub"));
    if key_path.exists() || pub_path.exists() {
        return Err(anyhow!("refusing to overwrite an existing key `{id}`"));
    }
    let (pkcs8, public) = generate_ed25519_keypair()?;
    write_atomic_private(&key_path, b64_encode(&pkcs8).as_bytes())?;
    let mut pub_file = std::fs::File::create_new(&pub_path)?;
    // Workers refuse group/world-writable keys, whatever the umask is.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        pub_file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    pub_file.write_all(b64_encode(&public).as_bytes())?;
    println!("private key (keep offline): {}", key_path.display());
    println!(
        "public key (copy into each worker's --policy-keys-dir): {}",
        pub_path.display()
    );
    Ok(())
}

/// Prints (or writes) the signed envelope accepted by `worker/policy_update`.
pub fn sign(args: PolicySignArgs) -> anyhow::Result<()> {
    let key = std::fs::read_to_string(&args.key)
        .with_context(|| format!("failed to read {}", args.key.display()))?;
    let pkcs8 = b64_decode(key.trim()).ok_or_else(|| anyhow!("key file is not base64"))?;
    let policy = std::fs::read_to_string(&args.policy)
        .with_context(|| format!("failed to read {}", args.policy.display()))?;
    let key_id = match args.key_id {
        Some(id) => id,
        None => args
            .key
            .file_stem()
            .and_then(|s| s.to_str())
            .context("cannot derive --key-id from the key file name")?
            .to_string(),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let envelope = sign_policy_envelope(
        &pkcs8,
        &key_id,
        &args.worker_id,
        &policy,
        now,
        args.ttl_secs,
    )?;
    println!("{}", serde_json::to_string(&envelope)?);
    Ok(())
}
