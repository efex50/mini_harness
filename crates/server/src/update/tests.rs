use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use super::apply::{check_job_sha256, run_apply_job, validate_mode};
use super::pending::{
    PendingUpdate, completion_text, consume_pending, escape_data_close, pending_path,
    resolve_outcome, write_pending,
};
use super::swap::{atomic_swap_binary, backup_path, rollback_binary};
use super::verify::{
    BinarySourceKind, is_sha256_hex, sha256_matches, strip_query, validate_binary_source,
    verify_elf64_host,
};
use super::{UpdateConfig, UpdateInitiator, UpdateMode, sha256_file};

fn host_machine() -> u16 {
    if cfg!(target_arch = "aarch64") {
        183
    } else {
        62
    }
}

/// A minimal 64-byte ELF64 LE header.
fn elf(class: u8, data: u8, e_type: u16, machine: u16) -> Vec<u8> {
    let mut h = vec![0u8; 64];
    h[..4].copy_from_slice(b"\x7fELF");
    h[4] = class;
    h[5] = data;
    h[6] = 1;
    h[16..18].copy_from_slice(&e_type.to_le_bytes());
    h[18..20].copy_from_slice(&machine.to_le_bytes());
    h
}

fn write(path: &Path, bytes: &[u8], mode: u32) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn cfg_with(urls: &[&str], dirs: &[&Path]) -> UpdateConfig {
    UpdateConfig {
        allowed_url_prefixes: urls.iter().map(|s| s.to_string()).collect(),
        allowed_local_dirs: dirs.iter().map(|p| p.to_path_buf()).collect(),
        ..UpdateConfig::default()
    }
}

const ABC_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn elf_accepts_host_executable_and_pie() {
    verify_elf64_host(&elf(2, 1, 2, host_machine())).unwrap();
    verify_elf64_host(&elf(2, 1, 3, host_machine())).unwrap();
}

#[test]
fn elf_rejects_corrupt_or_foreign_binaries() {
    let other_arch = if host_machine() == 62 { 183 } else { 62 };
    let mut bad_magic = elf(2, 1, 3, host_machine());
    bad_magic[0] = b'M';
    for (label, bytes) in [
        ("too short", vec![0x7f, b'E', b'L', b'F']),
        ("bad magic", bad_magic),
        ("32-bit", elf(1, 1, 3, host_machine())),
        ("big-endian", elf(2, 2, 3, host_machine())),
        ("relocatable", elf(2, 1, 1, host_machine())),
        ("core dump", elf(2, 1, 4, host_machine())),
        ("wrong arch", elf(2, 1, 3, other_arch)),
        ("shell script", b"#!/bin/sh\necho pwned\n#########".to_vec()),
    ] {
        assert!(
            verify_elf64_host(&bytes).is_err(),
            "{label} must be rejected"
        );
    }
}

#[test]
fn sha256_file_and_constant_time_match() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("abc");
    write(&file, b"abc", 0o600);
    let actual = sha256_file(&file).unwrap();
    assert_eq!(actual, ABC_SHA);

    assert!(sha256_matches(ABC_SHA, &actual));
    assert!(sha256_matches(&ABC_SHA.to_ascii_uppercase(), &actual));
    assert!(sha256_matches(&format!(" {ABC_SHA}\n"), &actual));
    let mut flipped = ABC_SHA.to_string();
    flipped.replace_range(63.., "e");
    assert!(!sha256_matches(&flipped, &actual));
    assert!(!sha256_matches("", &actual));
    assert!(!sha256_matches(&ABC_SHA[..63], &actual));
    assert!(!sha256_matches(&"g".repeat(64), &"g".repeat(64)));
    assert!(is_sha256_hex(ABC_SHA) && !is_sha256_hex("abc"));
}

#[test]
fn source_rejects_plain_http_and_foreign_schemes() {
    let cfg = cfg_with(&["https://dl.example.com/"], &[]);
    for url in [
        "http://dl.example.com/mini_harness",
        "HTTP://dl.example.com/mini_harness",
        "ftp://dl.example.com/mini_harness",
        "file:///tmp/mini_harness",
    ] {
        assert!(validate_binary_source(url, &cfg).is_err(), "{url}");
    }
    assert!(validate_binary_source("", &cfg).is_err());
    assert!(validate_binary_source("https://dl.example.com/a b", &cfg).is_err());
}

#[test]
fn source_enforces_the_url_allowlist() {
    let cfg = cfg_with(
        &[
            "https://dl.example.com/releases/",
            "https://cdn.example.org",
        ],
        &[],
    );
    assert_eq!(
        validate_binary_source("https://dl.example.com/releases/v1/mini_harness", &cfg).unwrap(),
        BinarySourceKind::Https("https://dl.example.com/releases/v1/mini_harness".into())
    );
    assert!(validate_binary_source("https://cdn.example.org/x", &cfg).is_ok());
    for url in [
        "https://evil.example.com/releases/mini_harness",
        "https://dl.example.com/other/mini_harness",
        // `https://cdn.example.org` must not match a longer host name.
        "https://cdn.example.org.evil.com/x",
        "https://cdn.example.orgx/x",
        // Traversal and encoded traversal out of the allowed prefix.
        "https://dl.example.com/releases/../private/mini_harness",
        "https://dl.example.com/releases/%2e%2e/private",
        "https://dl.example.com/releases/..%2fprivate",
        // Userinfo tricks.
        "https://dl.example.com@evil.com/releases/x",
        "https://dl.example.com/releases/x\\..\\y",
    ] {
        assert!(validate_binary_source(url, &cfg).is_err(), "{url}");
    }
    // No allowlist: nothing is downloadable.
    assert!(validate_binary_source("https://dl.example.com/x", &UpdateConfig::default()).is_err());
}

#[test]
fn source_local_file_checks() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let allowed = base.join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    let cfg = cfg_with(&[], &[&allowed]);

    let good = allowed.join("mini_harness");
    write(&good, b"bin", 0o755);
    assert_eq!(
        validate_binary_source(good.to_str().unwrap(), &cfg).unwrap(),
        BinarySourceKind::Local(good.clone())
    );

    // `..` out of the allowed directory into a sibling file the user owns.
    write(&base.join("sibling"), b"s", 0o755);
    let traversal = format!("{}/../sibling", allowed.display());
    assert!(validate_binary_source(&traversal, &cfg).is_err());
    let secret = outside.path().join("secret");
    write(&secret, b"s", 0o600);
    assert!(validate_binary_source(secret.to_str().unwrap(), &cfg).is_err());
    assert!(validate_binary_source("relative/mini_harness", &cfg).is_err());
    assert!(validate_binary_source(allowed.join("missing").to_str().unwrap(), &cfg).is_err());

    // A symlink inside the allowed dir that points outside resolves outside and is refused.
    let link = allowed.join("link");
    symlink(&secret, &link).unwrap();
    assert!(validate_binary_source(link.to_str().unwrap(), &cfg).is_err());

    // World-writable files and directories are not regular files we trust.
    let loose = allowed.join("loose");
    write(&loose, b"bin", 0o777);
    assert!(validate_binary_source(loose.to_str().unwrap(), &cfg).is_err());
    assert!(validate_binary_source(allowed.to_str().unwrap(), &cfg).is_err());

    // No allowed dirs configured: nothing local is accepted.
    assert!(validate_binary_source(good.to_str().unwrap(), &UpdateConfig::default()).is_err());
}

#[test]
fn data_close_escape_is_ascii_case_insensitive() {
    for evil in ["</data>", "</DATA>", "</Data>", "</dAtA "] {
        let out = escape_data_close(&format!("x{evil}y"));
        assert!(
            !out.to_ascii_lowercase().contains("</data"),
            "{evil}: {out}"
        );
        assert!(out.starts_with('x') && out.ends_with('y'));
        assert!(out.contains("<\\/data"), "{out}");
    }
    assert_eq!(
        escape_data_close("</DATA></Data></data>"),
        "<\\/data>".repeat(3)
    );
    assert_eq!(
        escape_data_close("plain </dat text é"),
        "plain </dat text é"
    );
    assert_eq!(escape_data_close("é</DATA>é"), "é<\\/data>é");
}

#[test]
fn urls_with_query_or_fragment_are_rejected() {
    let cfg = cfg_with(&["https://dl.example.com/"], &[]);
    validate_binary_source("https://dl.example.com/a/mini_harness", &cfg).unwrap();
    for url in [
        "https://dl.example.com/a?token=secret",
        "https://dl.example.com/a#frag",
        "https://dl.example.com/a?x=1#frag",
        "https://dl.example.com/?",
        "https://dl.example.com/#",
    ] {
        assert!(validate_binary_source(url, &cfg).is_err(), "{url}");
    }
}

#[test]
fn sources_with_markup_or_quote_characters_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let cfg = cfg_with(&["https://dl.example.com/"], &[&base]);
    for c in ['<', '>', '"', '\''] {
        let url = format!("https://dl.example.com/a{c}b");
        assert!(validate_binary_source(&url, &cfg).is_err(), "url {c}");
        let local = base.join(format!("f{c}x"));
        write(&local, b"bin", 0o755);
        assert!(
            validate_binary_source(local.to_str().unwrap(), &cfg).is_err(),
            "path {c}"
        );
    }
}

#[test]
fn local_source_rejects_group_writable_files() {
    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().canonicalize().unwrap();
    let cfg = cfg_with(&[], &[&allowed]);
    for mode in [0o775, 0o770, 0o664, 0o620] {
        let f = allowed.join(format!("bin-{mode:o}"));
        write(&f, b"bin", mode);
        assert!(
            validate_binary_source(f.to_str().unwrap(), &cfg).is_err(),
            "mode {mode:o}"
        );
    }
    let ok = allowed.join("ok");
    write(&ok, b"bin", 0o755);
    validate_binary_source(ok.to_str().unwrap(), &cfg).unwrap();
}

#[test]
fn job_sha256_mismatch_is_refused() {
    let bytes = b"abc";
    check_job_sha256(bytes, None).unwrap();
    check_job_sha256(bytes, Some(ABC_SHA)).unwrap();
    check_job_sha256(bytes, Some(&ABC_SHA.to_ascii_uppercase())).unwrap();
    assert!(check_job_sha256(bytes, Some(&"0".repeat(64))).is_err());
    assert!(check_job_sha256(bytes, Some("not-hex")).is_err());
    assert!(check_job_sha256(bytes, Some("")).is_err());
    assert!(check_job_sha256(b"abd", Some(ABC_SHA)).is_err());
}

#[tokio::test]
async fn apply_refuses_a_job_that_does_not_match_job_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd-test.json");
    // A well-formed, approved job; only the hash check may stop it.
    let job = serde_json::json!({
        "id": "upd-test",
        "approved": true,
        "mode": { "kind": "source", "pull": false },
        "initiator": { "kind": "cli" },
        "approved_by": "cli",
        "config": UpdateConfig::default(),
        "data_dir": dir.path(),
        "created_at": crate::fleet::store_util::now_unix(),
    });
    write(&path, job.to_string().as_bytes(), 0o600);
    let err = run_apply_job(&path, Some(&"0".repeat(64)))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("--job-sha256"), "{err:#}");
    // The refused job was neither claimed nor consumed.
    assert!(path.exists());
    assert!(!dir.path().join("upd-test.running.json").exists());
}

#[test]
fn agent_cannot_start_a_source_update_on_a_dirty_tree() {
    use std::process::Command;
    let git = |repo: &Path, args: &[&str]| {
        Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(repo)
            .output()
    };
    let repo = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let Ok(init) = git(repo.path(), &["init", "-q"]) else {
        return; // git is not installed
    };
    assert!(init.status.success());
    write(&repo.path().join("Cargo.toml"), b"[workspace]", 0o644);
    git(repo.path(), &["add", "."]).unwrap();
    assert!(
        git(repo.path(), &["commit", "-q", "-m", "init"])
            .unwrap()
            .status
            .success()
    );
    let cfg = UpdateConfig {
        source_repo: repo.path().to_string_lossy().into_owned(),
        install_dir: Some(data.path().to_path_buf()),
        ..UpdateConfig::default()
    };
    let (head, clean) = super::source_head_state(&cfg).unwrap();
    assert!(clean && head.len() >= 40);

    write(&repo.path().join("dirty.txt"), b"wip", 0o644);
    let (_, clean) = super::source_head_state(&cfg).unwrap();
    assert!(!clean);
    let mode = UpdateMode::Source {
        pull: false,
        build_web: false,
    };
    let err = super::submit_update(
        &cfg,
        data.path(),
        mode,
        UpdateInitiator::MainAgent {
            reply_chat_id: None,
        },
        "test",
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("uncommitted"), "{err:#}");
    // Rejected before any job file was written.
    assert!(!data.path().join("update").join("jobs").exists());
}

#[test]
fn empty_running_git_sha_never_matches() {
    let mut p = sample_pending("upd-empty");
    p.expected_new_sha256 = None;
    // `starts_with("")` would be true; an empty SHA must count as unknown.
    assert_eq!(resolve_outcome(&p, "0.1.0", "", None), "mismatch");
    assert_eq!(resolve_outcome(&p, "0.1.0", "  ", None), "mismatch");
    // With a changed version it behaves exactly like "unknown".
    assert_eq!(resolve_outcome(&p, "0.2.0", "", None), "completed");
    // An empty expected SHA proves nothing either.
    p.expected_new_git_sha = Some(String::new());
    assert_eq!(resolve_outcome(&p, "0.1.0", "cccccccccc", None), "mismatch");
}

#[test]
fn atomic_swap_keeps_a_backup_and_rollback_restores_it() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mini_harness");
    let new_bin = dir.path().join("mini_harness.new");
    write(&target, b"old", 0o755);
    write(&new_bin, b"new", 0o600);

    let backup = atomic_swap_binary(&new_bin, &target).unwrap();
    assert_eq!(backup, backup_path(&target));
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
    assert_eq!(std::fs::read(&backup).unwrap(), b"old");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(!new_bin.exists());
    assert!(!dir.path().join("mini_harness.bak.new").exists());

    rollback_binary(&target).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert!(!backup.exists());
    // Nothing left to roll back to.
    assert!(rollback_binary(&target).is_err());
}

#[test]
fn atomic_swap_installs_when_target_is_absent_and_rejects_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("worker-lite");
    let new_bin = dir.path().join("worker-lite.new");
    write(&new_bin, b"fresh", 0o644);
    let backup = atomic_swap_binary(&new_bin, &target).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"fresh");
    assert!(!backup.exists());

    assert!(atomic_swap_binary(&dir.path().join("nope"), &target).is_err());
    // A symlink target is never replaced through.
    let real = dir.path().join("real");
    write(&real, b"r", 0o755);
    let link = dir.path().join("link");
    symlink(&real, &link).unwrap();
    let again = dir.path().join("again.new");
    write(&again, b"x", 0o755);
    assert!(atomic_swap_binary(&again, &link).is_err());
    assert_eq!(std::fs::read(&real).unwrap(), b"r");
}

fn sample_pending(id: &str) -> PendingUpdate {
    PendingUpdate {
        id: id.into(),
        initiator: UpdateInitiator::Telegram {
            chat_id: 42,
            user_id: 42,
        },
        mode: UpdateMode::Source {
            pull: true,
            build_web: false,
        },
        source_summary: "source build".into(),
        old_version: "0.1.0".into(),
        old_git_sha: "aaaaaaaaaa".into(),
        expected_new_git_sha: Some("bbbbbbbbbbbb".into()),
        expected_new_sha256: Some(ABC_SHA.into()),
        approved_by: "tg:42".into(),
        requested_at: 100,
        expires_at: 200,
        status: "pending".into(),
        error: None,
    }
}

#[test]
fn pending_update_is_private_and_consumed_exactly_once() {
    let data = tempfile::tempdir().unwrap();
    let pending = sample_pending("upd-abc123");
    let path = write_pending(data.path(), &pending).unwrap();
    assert_eq!(path, pending_path(data.path()));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // No temp files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, vec!["pending_update.json".to_string()]);

    assert_eq!(consume_pending(data.path()), Some(pending));
    assert!(!path.exists());
    assert!(
        path.with_file_name("pending_update.consumed-upd-abc123.json")
            .exists()
    );
    assert_eq!(consume_pending(data.path()), None);
}

#[test]
fn pending_update_refuses_unsafe_files() {
    let data = tempfile::tempdir().unwrap();
    // Missing: nothing to do.
    assert_eq!(consume_pending(data.path()), None);

    // Wrong mode.
    let pending = sample_pending("upd-mode");
    let path = write_pending(data.path(), &pending).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(consume_pending(data.path()), None);
    assert!(!path.exists(), "unsafe file is quarantined");

    // Symlink.
    let real = data.path().join("elsewhere.json");
    write(&real, &serde_json::to_vec(&pending).unwrap(), 0o600);
    symlink(&real, &path).unwrap();
    assert_eq!(consume_pending(data.path()), None);
    assert!(real.exists(), "the link target is untouched");

    // Oversized.
    write(&path, &vec![b' '; 70 * 1024], 0o600);
    assert_eq!(consume_pending(data.path()), None);

    // Garbage and path-traversing ids are never acted on.
    write(&path, b"{not json", 0o600);
    assert_eq!(consume_pending(data.path()), None);
    let mut evil = sample_pending("x");
    evil.id = "../../etc/passwd".into();
    write(&path, &serde_json::to_vec(&evil).unwrap(), 0o600);
    assert_eq!(consume_pending(data.path()), None);
    assert!(write_pending(data.path(), &evil).is_err());
}

#[test]
fn outcome_prefers_the_binary_hash_then_the_git_sha() {
    let p = sample_pending("upd-1");
    assert_eq!(
        resolve_outcome(&p, "0.1.0", "unknown", Some(ABC_SHA)),
        "completed"
    );
    assert_eq!(
        resolve_outcome(&p, "0.1.0", "bbbbbbbbbbbb", Some(&"0".repeat(64))),
        "mismatch"
    );

    let mut no_hash = sample_pending("upd-2");
    no_hash.expected_new_sha256 = None;
    assert_eq!(
        resolve_outcome(&no_hash, "0.1.0", "bbbbbbbbbbbbcc", None),
        "completed"
    );
    assert_eq!(
        resolve_outcome(&no_hash, "0.1.0", "cccccccccc", None),
        "mismatch"
    );
    // Unknown running SHA and unchanged version: cannot prove anything changed.
    assert_eq!(
        resolve_outcome(&no_hash, "0.1.0", "unknown", None),
        "mismatch"
    );
    assert_eq!(
        resolve_outcome(&no_hash, "0.2.0", "unknown", None),
        "completed"
    );

    let mut rolled = sample_pending("upd-3");
    rolled.status = "rolled_back".into();
    assert_eq!(
        resolve_outcome(&rolled, "0.1.0", "aaaaaaaaaa", Some(ABC_SHA)),
        "rolled_back"
    );
}

#[test]
fn completion_text_mentions_outcome_and_redacts() {
    let p = sample_pending("upd-4");
    let ok = completion_text(&p, "completed", "0.2.0", "bbbbbbbbbbbbcc");
    assert!(ok.starts_with("✅ mini_harness güncellemesi tamamlandı"));
    assert!(ok.contains("0.1.0") && ok.contains("0.2.0") && ok.contains("bbbbbbbbbb"));
    assert!(completion_text(&p, "rolled_back", "0.1.0", "a").starts_with("↩️"));
    assert!(completion_text(&p, "mismatch", "0.1.0", "a").starts_with("⚠️"));
}

#[test]
fn config_is_backward_compatible_and_has_documented_defaults() {
    let cfg: UpdateConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg, UpdateConfig::default());
    assert_eq!(cfg.source_repo, "/home/efe/projeler/mini_harness");
    assert_eq!(
        (cfg.git_remote.as_str(), cfg.git_branch.as_str()),
        ("origin", "main")
    );
    assert!(cfg.allow_pull && cfg.require_clean_tree_for_pull);
    assert_eq!(cfg.build_timeout_secs, 1800);
    assert_eq!(cfg.max_download_bytes, 268_435_456);
    assert_eq!(
        cfg.services,
        ["mini-harness-worker.service", "mini-harness-serve.service"]
    );
    assert!(cfg.allowed_url_prefixes.is_empty() && cfg.allowed_local_dirs.is_empty());
    let partial: UpdateConfig = serde_json::from_str(r#"{"git_branch":"release"}"#).unwrap();
    assert_eq!(partial.git_branch, "release");
    assert_eq!(partial.git_remote, "origin");
    let dir = UpdateConfig {
        install_dir: Some("/opt/bin".into()),
        ..UpdateConfig::default()
    };
    assert_eq!(dir.resolved_install_dir().unwrap(), Path::new("/opt/bin"));
}

#[test]
fn mode_validation_and_summaries() {
    let repo = tempfile::tempdir().unwrap();
    write(&repo.path().join("Cargo.toml"), b"[workspace]", 0o644);
    let cfg = UpdateConfig {
        source_repo: repo.path().to_string_lossy().into_owned(),
        allowed_url_prefixes: vec!["https://dl.example.com/".into()],
        ..UpdateConfig::default()
    };
    let source = UpdateMode::Source {
        pull: true,
        build_web: false,
    };
    validate_mode(&source, &cfg).unwrap();
    let no_pull = UpdateConfig {
        allow_pull: false,
        ..cfg.clone()
    };
    assert!(validate_mode(&source, &no_pull).is_err());
    let no_repo = UpdateConfig {
        source_repo: "/nonexistent/mini_harness".into(),
        ..cfg.clone()
    };
    assert!(validate_mode(&source, &no_repo).is_err());
    let bad_ref = UpdateConfig {
        git_branch: "--upload-pack=evil".into(),
        ..cfg.clone()
    };
    assert!(validate_mode(&source, &bad_ref).is_err());

    let binary = |src: &str, sha: &str, wl: Option<(&str, &str)>| UpdateMode::Binary {
        source: src.into(),
        sha256: sha.into(),
        worker_lite_source: wl.map(|w| w.0.into()),
        worker_lite_sha256: wl.map(|w| w.1.into()),
    };
    let url = "https://dl.example.com/mini_harness";
    // Query strings are refused outright, so they can never reach a summary either.
    assert!(
        validate_mode(
            &binary(
                "https://dl.example.com/mini_harness?token=secret",
                ABC_SHA,
                None
            ),
            &cfg
        )
        .is_err()
    );
    validate_mode(&binary(url, ABC_SHA, None), &cfg).unwrap();
    validate_mode(
        &binary(
            url,
            ABC_SHA,
            Some(("https://dl.example.com/worker-lite", ABC_SHA)),
        ),
        &cfg,
    )
    .unwrap();
    assert!(validate_mode(&binary(url, "abc", None), &cfg).is_err());
    assert!(validate_mode(&binary("http://dl.example.com/x", ABC_SHA, None), &cfg).is_err());
    assert!(
        validate_mode(
            &binary(
                url,
                ABC_SHA,
                Some(("https://elsewhere.example.com/w", ABC_SHA))
            ),
            &cfg
        )
        .is_err()
    );
    // worker-lite needs both halves.
    let half = UpdateMode::Binary {
        source: url.into(),
        sha256: ABC_SHA.into(),
        worker_lite_source: Some("https://dl.example.com/w".into()),
        worker_lite_sha256: None,
    };
    assert!(validate_mode(&half, &cfg).is_err());

    // Summaries never leak the query string.
    let summary = binary(url, ABC_SHA, None).summary();
    assert!(summary.contains("https://dl.example.com/mini_harness") && !summary.contains("secret"));
    assert_eq!(strip_query("https://h/p?x=1#f"), "https://h/p");
    assert_eq!(
        UpdateInitiator::MainAgent {
            reply_chat_id: Some(7)
        }
        .reply_chat(),
        Some(7)
    );
    assert_eq!(UpdateInitiator::Cli.reply_chat(), None);
}

#[test]
fn failed_update_trigger_is_private_consumed_once_and_redacted() {
    use super::pending::{consume_failed_update, failed_update_path, write_failed_update};

    let data = tempfile::tempdir().unwrap();
    let mut failed = sample_pending("upd-fail1");
    failed.status = "failed".into();
    failed.error =
        Some("cargo build failed: token=ghp_123456789012345678901234567890123456".into());

    let path = write_failed_update(data.path(), &failed).unwrap();
    assert_eq!(path, failed_update_path(data.path()));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        resolve_outcome(&failed, "0.1.0", "aaaaaaaaaa", None),
        "failed"
    );
    let text = completion_text(&failed, "failed", "0.1.0", "aaaaaaaaaa");
    assert!(text.starts_with("❌ mini_harness güncellemesi başarısız oldu (upd-fail1)"));
    assert!(
        !text.contains("ghp_123456789012345678901234567890123456"),
        "{text}"
    );

    assert_eq!(consume_failed_update(data.path()), Some(failed));
    assert!(!path.exists());
    assert!(
        path.with_file_name("failed_update.consumed-upd-fail1.json")
            .exists()
    );
    assert_eq!(consume_failed_update(data.path()), None);
}

#[tokio::test]
async fn run_apply_job_writes_failed_update_trigger_on_pre_swap_failure() {
    use super::pending::consume_failed_update;

    let data = tempfile::tempdir().unwrap();
    let jobs = data.path().join("update").join("jobs");
    std::fs::create_dir_all(&jobs).unwrap();
    let job_file = jobs.join("upd-preswap.json");
    let cfg = UpdateConfig {
        source_repo: data
            .path()
            .join("nonexistent-repo")
            .to_string_lossy()
            .into_owned(),
        ..UpdateConfig::default()
    };
    let job = serde_json::json!({
        "id": "upd-preswap",
        "approved": true,
        "mode": { "kind": "source", "pull": false },
        "initiator": { "kind": "main_agent", "reply_chat_id": 42 },
        "approved_by": "tg:42",
        "config": cfg,
        "data_dir": data.path(),
        "created_at": crate::fleet::store_util::now_unix(),
    });
    write(&job_file, job.to_string().as_bytes(), 0o600);

    let err = run_apply_job(&job_file, None).await.unwrap_err();
    assert!(format!("{err:#}").contains("Cargo workspace"), "{err:#}");

    // No pending_update.json (server did not restart), but failed_update.json WAS written!
    assert!(!pending_path(data.path()).exists());
    let failed = consume_failed_update(data.path()).expect("failed_update trigger must exist");
    assert_eq!(failed.id, "upd-preswap");
    assert_eq!(failed.status, "failed");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Cargo workspace"),
        "{:?}",
        failed.error
    );
}

#[test]
fn restart_resume_marker_is_one_shot_and_post_restart_debounce_prevents_crash_loops() {
    use super::pending::{
        RESTART_TRIGGER_DEBOUNCE_SECS, RESTART_TRIGGER_WINDOW_SECS, RestartResume,
        RestartTriggerDecision, RestartTriggerState, consume_restart_resume,
        decide_post_restart_trigger, restart_resume_path, write_restart_resume,
    };

    // 1. One-shot resume file lifecycle.
    let data = tempfile::tempdir().unwrap();
    let resume = RestartResume {
        id: "rst-1".into(),
        reason: "phase2_continue".into(),
        reply_chat_id: Some(77),
        created_at: 1_000,
        expires_at: 2_000,
    };
    let path = write_restart_resume(data.path(), &resume).unwrap();
    assert_eq!(path, restart_resume_path(data.path()));
    assert_eq!(consume_restart_resume(data.path()), Some(resume.clone()));
    assert_eq!(consume_restart_resume(data.path()), None);

    // 2. First boot never fires automatically.
    let (dec, state) =
        decide_post_restart_trigger(None, None, true, true, "0.1.0", "aaa111", 10_000);
    assert_eq!(dec, RestartTriggerDecision::Skip("first_boot"));
    assert_eq!(state.last_git_sha, "aaa111");

    // 3. Idle restart (same binary, no active context) is skipped.
    let (dec, _) =
        decide_post_restart_trigger(Some(&state), None, true, false, "0.1.0", "aaa111", 10_500);
    assert_eq!(dec, RestartTriggerDecision::Skip("idle_restart"));

    // 4. Manual rebuild (changed git SHA) fires even without prior session context.
    let (dec, state1) =
        decide_post_restart_trigger(Some(&state), None, true, false, "0.1.0", "bbb222", 10_500);
    assert_eq!(
        dec,
        RestartTriggerDecision::Fire {
            reason: "server_restarted_new_build".into(),
            binary_changed: true,
            reply_chat_id: None,
        }
    );
    assert_eq!(state1.last_trigger_at, Some(10_500));

    // 5. Immediate crash-loop restart within debounce window is suppressed.
    let (dec, _) = decide_post_restart_trigger(
        Some(&state1),
        None,
        true,
        true,
        "0.1.0",
        "bbb222",
        10_500 + RESTART_TRIGGER_DEBOUNCE_SECS - 1,
    );
    assert_eq!(dec, RestartTriggerDecision::Skip("debounce"));

    // 6. Rolling hourly cap stops crash loops even when spaced past debounce.
    let mut s = state1;
    let t2 = 10_500 + RESTART_TRIGGER_DEBOUNCE_SECS + 10;
    let (d2, s2) = decide_post_restart_trigger(Some(&s), None, true, true, "0.1.0", "bbb222", t2);
    assert!(matches!(d2, RestartTriggerDecision::Fire { .. }));
    let t3 = t2 + RESTART_TRIGGER_DEBOUNCE_SECS + 10;
    let (d3, s3) = decide_post_restart_trigger(Some(&s2), None, true, true, "0.1.0", "bbb222", t3);
    assert!(matches!(d3, RestartTriggerDecision::Fire { .. }));
    let t4 = t3 + RESTART_TRIGGER_DEBOUNCE_SECS + 10;
    let (d4, _) = decide_post_restart_trigger(Some(&s3), None, true, true, "0.1.0", "bbb222", t4);
    assert_eq!(d4, RestartTriggerDecision::Skip("crash_loop_guard"));

    // 7. After rolling window passes, automatic trigger recovers.
    let t_later = t3 + RESTART_TRIGGER_WINDOW_SECS + 10;
    let (d_later, _) =
        decide_post_restart_trigger(Some(&s3), None, true, true, "0.1.0", "bbb222", t_later);
    assert!(matches!(d_later, RestartTriggerDecision::Fire { .. }));

    // 8. Disabled config skips automatic triggers, but explicit unexpired one-shot resume still fires.
    s = RestartTriggerState {
        last_boot_at: 100,
        last_version: "0.1.0".into(),
        last_git_sha: "aaa111".into(),
        last_trigger_at: None,
        recent_triggers: Vec::new(),
    };
    let (d_off, _) =
        decide_post_restart_trigger(Some(&s), None, false, true, "0.1.0", "bbb222", 1_500);
    assert_eq!(d_off, RestartTriggerDecision::Skip("disabled"));

    let (d_resume, _) = decide_post_restart_trigger(
        Some(&s),
        Some(&resume),
        false,
        false,
        "0.1.0",
        "aaa111",
        1_500,
    );
    assert_eq!(
        d_resume,
        RestartTriggerDecision::Fire {
            reason: "phase2_continue".into(),
            binary_changed: false,
            reply_chat_id: Some(77),
        }
    );
}

#[test]
fn legacy_source_mode_and_web_initiator_still_decode() {
    let old: UpdateMode =
        serde_json::from_str(r#"{ "kind": "source", "pull": true, "build_web": true }"#).unwrap();
    let new: UpdateMode = serde_json::from_str(r#"{ "kind": "source", "pull": true }"#).unwrap();
    assert!(matches!(old, UpdateMode::Source { pull: true, .. }));
    assert!(matches!(new, UpdateMode::Source { pull: true, .. }));
    // `build_web` is a retired no-op and never shows up in approval/audit summaries.
    assert_eq!(old.summary(), "source build (pull=true)");
    assert_eq!(old.summary(), new.summary());
    let web: UpdateInitiator =
        serde_json::from_str(r#"{ "kind": "web", "actor": "cli:admin" }"#).unwrap();
    assert_eq!(web.reply_chat(), None);
}
