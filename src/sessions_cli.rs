#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! `mini_harness sessions`: human-facing CLI for inspecting, exporting, pinning, and pruning
//! managed `agy` sessions tracked in [`AgyLedger`].

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use harness_agent::accounts::{AccountStore, validate_name};
use harness_agent::agy_store::{
    AgyLedger, GcAction, GcReason, GcReport, LedgerEntry, LegacyEntry, RetentionConfig,
    SessionClass, execute_gc, measure_session_sizes, plan_gc, safe_trash_path,
    scan_legacy_account_brain, sweep_trash, valid_agy_session_id,
};

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum SessionsCommand {
    /// List tracked agy sessions from the lifecycle ledger
    List {
        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Filter sessions by account name
        #[arg(long, value_name = "NAME")]
        account: Option<String>,
    },
    /// Show metadata for one tracked agy session
    Show {
        /// Agy session ID
        id: String,
        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Export the redacted transcript for a tracked agy session
    Export {
        /// Agy session ID
        id: String,
    },
    /// Pin a tracked agy session so automatic GC will never evict it
    Pin {
        /// Agy session ID
        id: String,
    },
    /// Unpin a tracked agy session
    Unpin {
        /// Agy session ID
        id: String,
    },
    /// Prune expired/excess agy sessions (or untracked legacy account brains)
    Prune {
        /// Preview planned removals without deleting anything
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Confirm destructive pruning (required for actual deletion)
        #[arg(long, default_value_t = false)]
        yes: bool,
        /// Scan untracked pre-ledger directories in <accounts_root>/<account>/antigravity-cli/brain
        #[arg(long, default_value_t = false)]
        legacy: bool,
        /// Account name (required with --legacy; optional filter in normal mode)
        #[arg(long, value_name = "NAME")]
        account: Option<String>,
    },
}

pub fn run(action: SessionsCommand) -> Result<()> {
    let ledger = AgyLedger::open_default()?;
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    run_with(action, &ledger, default_accounts_root, interactive)
}

fn default_accounts_root() -> Result<PathBuf> {
    Ok(AccountStore::open_default()?.root().to_path_buf())
}

fn run_with<F>(
    action: SessionsCommand,
    ledger: &AgyLedger,
    accounts_root_fn: F,
    interactive: bool,
) -> Result<()>
where
    F: FnOnce() -> Result<PathBuf>,
{
    match action {
        SessionsCommand::List { json, account } => {
            let entries = list_entries(ledger, account.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("no agy sessions found");
            } else {
                println!(
                    "{:<36}  {:<14}  {:<18}  {:<10}  {:<6}  {:<6}  {}",
                    "SESSION ID", "ACCOUNT", "PURPOSE", "CLASS", "PINNED", "FAILED", "LAST USED"
                );
                for entry in &entries {
                    let purpose = sanitize_cell(&entry.purpose);
                    println!(
                        "{:<36}  {:<14}  {:<18}  {:<10}  {:<6}  {:<6}  {}",
                        entry.session_id,
                        entry.account,
                        purpose,
                        session_class_label(entry.class),
                        entry.pinned,
                        entry.failed,
                        format_utc_ts(entry.last_used_at)
                    );
                }
            }
            Ok(())
        }
        SessionsCommand::Show { id, json } => {
            let entry = find_entry(ledger, &id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entry)?);
            } else {
                println!("session_id: {}", entry.session_id);
                println!("account: {}", entry.account);
                println!("purpose: {}", sanitize_cell(&entry.purpose));
                println!("class: {}", session_class_label(entry.class));
                println!("pinned: {}", entry.pinned);
                println!("failed: {}", entry.failed);
                let created = entry.created_at;
                let created_utc = format_utc_ts(created);
                let last_used = entry.last_used_at;
                let last_used_utc = format_utc_ts(last_used);
                println!("created_at: {created} ({created_utc})");
                println!("last_used_at: {last_used} ({last_used_utc})");
            }
            Ok(())
        }
        SessionsCommand::Export { id } => {
            let accounts_root = accounts_root_fn()?;
            let transcript = export_with(ledger, &accounts_root, &id)?;
            print!("{transcript}");
            if !transcript.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        SessionsCommand::Pin { id } => {
            refuse_if_subagent()?;
            set_pinned_with(ledger, &id, true)?;
            println!("pinned session `{id}`");
            Ok(())
        }
        SessionsCommand::Unpin { id } => {
            refuse_if_subagent()?;
            set_pinned_with(ledger, &id, false)?;
            println!("unpinned session `{id}`");
            Ok(())
        }
        SessionsCommand::Prune {
            dry_run,
            yes,
            legacy,
            account,
        } => {
            let accounts_root = accounts_root_fn()?;
            let outcome = run_prune_with(
                ledger,
                &accounts_root,
                PruneParams {
                    dry_run,
                    yes,
                    legacy,
                    account: account.as_deref(),
                    interactive,
                    now: now_secs(),
                    depth: subagent_depth(),
                },
            )?;
            print_prune_outcome(&outcome, dry_run);
            Ok(())
        }
    }
}

fn subagent_depth() -> u32 {
    std::env::var("MINI_HARNESS_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Mutations are human-only: refuse when running inside a subagent.
fn refuse_if_subagent() -> Result<()> {
    refuse_if_subagent_depth(subagent_depth())
}

fn refuse_if_subagent_depth(depth: u32) -> Result<()> {
    if depth > 0 {
        bail!("sessions mutations are human-only; refusing inside a subagent");
    }
    Ok(())
}

fn list_entries(ledger: &AgyLedger, account: Option<&str>) -> Result<Vec<LedgerEntry>> {
    if let Some(acct) = account {
        validate_name(acct)?;
    }
    let mut entries = ledger.load();
    if let Some(acct) = account {
        entries.retain(|e| e.account == acct);
    }
    entries.sort_by(|a, b| {
        b.last_used_at
            .cmp(&a.last_used_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(entries)
}

fn find_entry(ledger: &AgyLedger, id: &str) -> Result<LedgerEntry> {
    if !valid_agy_session_id(id) {
        bail!("invalid agy session id `{id}`");
    }
    ledger
        .load()
        .into_iter()
        .find(|e| e.session_id == id)
        .with_context(|| format!("session `{id}` not found in ledger"))
}

fn export_with(ledger: &AgyLedger, accounts_root: &Path, id: &str) -> Result<String> {
    if !valid_agy_session_id(id) {
        bail!("invalid agy session id `{id}`");
    }
    ensure_not_personal_gemini(accounts_root)?;
    ledger.export_transcript(accounts_root, id)
}

fn set_pinned_with(ledger: &AgyLedger, id: &str, pinned: bool) -> Result<()> {
    if !valid_agy_session_id(id) {
        bail!("invalid agy session id `{id}`");
    }
    if !ledger.set_pinned(id, pinned)? {
        bail!("session `{id}` not found in ledger");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PruneActionMode {
    DryRun,
    InteractivePreview,
    Execute,
}

fn resolve_prune_mode(dry_run: bool, yes: bool, interactive: bool) -> Result<PruneActionMode> {
    if dry_run && yes {
        bail!("cannot combine --dry-run and --yes");
    }
    if dry_run {
        return Ok(PruneActionMode::DryRun);
    }
    if yes {
        return Ok(PruneActionMode::Execute);
    }
    if interactive {
        return Ok(PruneActionMode::InteractivePreview);
    }
    bail!("refusing to prune sessions without --yes (pass --dry-run to preview)");
}

#[derive(Debug, PartialEq, Eq)]
enum PruneOutcome {
    NormalPreview(Vec<GcAction>),
    NormalExecuted {
        report: GcReport,
        ledger_removed: usize,
    },
    LegacyPreview(Vec<LegacyEntry>),
    LegacyExecuted {
        account: String,
        planned: usize,
        removed: usize,
        bytes_freed: u64,
        errors: Vec<String>,
    },
}

struct PruneParams<'a> {
    dry_run: bool,
    yes: bool,
    legacy: bool,
    account: Option<&'a str>,
    interactive: bool,
    now: u64,
    depth: u32,
}

fn run_prune_with(
    ledger: &AgyLedger,
    accounts_root: &Path,
    params: PruneParams<'_>,
) -> Result<PruneOutcome> {
    let legacy_account = if params.legacy {
        let Some(acct) = params.account else {
            bail!("--legacy requires --account <name>");
        };
        validate_name(acct)?;
        Some(acct)
    } else {
        if let Some(acct) = params.account {
            validate_name(acct)?;
        }
        None
    };

    let mode = resolve_prune_mode(params.dry_run, params.yes, params.interactive)?;
    ensure_not_personal_gemini(accounts_root)?;
    if matches!(mode, PruneActionMode::Execute) {
        refuse_if_subagent_depth(params.depth)?;
    }

    if let Some(account_name) = legacy_account {
        let known_ids: HashSet<_> = ledger.load().into_iter().map(|e| e.session_id).collect();
        let entries = scan_legacy_account_brain(accounts_root, account_name, &known_ids);
        return match mode {
            PruneActionMode::DryRun | PruneActionMode::InteractivePreview => {
                Ok(PruneOutcome::LegacyPreview(entries))
            }
            PruneActionMode::Execute => {
                let planned = entries.len();
                let mut removed: usize = 0;
                let mut bytes_freed: u64 = 0;
                let mut errors = Vec::new();
                for entry in &entries {
                    match safe_trash_path(accounts_root, &entry.path, &entry.session_id, false) {
                        Ok(bytes) => {
                            removed += 1;
                            bytes_freed = bytes_freed.saturating_add(bytes);
                        }
                        Err(err) => {
                            errors.push(format!("{}/{}: {err:#}", entry.account, entry.session_id));
                        }
                    }
                }
                if removed > 0 {
                    match sweep_trash(accounts_root, account_name) {
                        Ok(sweep_errs) => errors.extend(sweep_errs),
                        Err(err) => errors.push(format!("{account_name}/.mh-trash: {err:#}")),
                    }
                }
                Ok(PruneOutcome::LegacyExecuted {
                    account: account_name.to_string(),
                    planned,
                    removed,
                    bytes_freed,
                    errors,
                })
            }
        };
    }

    let entries = ledger.load();
    let sizes = measure_session_sizes(accounts_root, &entries);
    let live_ids = HashSet::new();
    let cfg = RetentionConfig::default();
    let mut actions = plan_gc(&entries, params.now, &cfg, &live_ids, &sizes);
    if let Some(acct) = params.account {
        actions.retain(|a| a.account == acct);
    }

    match mode {
        PruneActionMode::DryRun | PruneActionMode::InteractivePreview => {
            Ok(PruneOutcome::NormalPreview(actions))
        }
        PruneActionMode::Execute => {
            if actions.is_empty() {
                return Ok(PruneOutcome::NormalExecuted {
                    report: GcReport::default(),
                    ledger_removed: 0,
                });
            }
            let report = execute_gc(&actions, accounts_root, false);
            let removed_set: HashSet<String> = report.removed_ids.iter().cloned().collect();
            let ledger_removed = ledger.remove_ids(&removed_set)?;
            Ok(PruneOutcome::NormalExecuted {
                report,
                ledger_removed,
            })
        }
    }
}

fn print_prune_outcome(outcome: &PruneOutcome, dry_run: bool) {
    match outcome {
        PruneOutcome::NormalPreview(actions) => {
            if actions.is_empty() {
                println!("no agy sessions eligible for pruning");
                return;
            }
            let mut total_bytes: u64 = 0;
            println!(
                "{:<36}  {:<14}  {:<18}  {:<10}  {:<19}  BYTES",
                "SESSION ID", "ACCOUNT", "PURPOSE", "CLASS", "REASON"
            );
            for action in actions {
                total_bytes = total_bytes.saturating_add(action.estimated_bytes);
                println!(
                    "{:<36}  {:<14}  {:<18}  {:<10}  {:<19}  {}",
                    action.session_id,
                    action.account,
                    sanitize_cell(&action.purpose),
                    session_class_label(action.class),
                    gc_reason_label(action.reason),
                    action.estimated_bytes
                );
            }
            println!(
                "planned removals: count={}, estimated_bytes={total_bytes}",
                actions.len()
            );
            if !dry_run {
                println!("dry-run preview: re-run with --yes to remove these sessions");
            }
        }
        PruneOutcome::NormalExecuted {
            report,
            ledger_removed,
        } => {
            println!(
                "prune complete: planned={}, removed={}, ledger_removed={}, bytes_freed={}, errors={}",
                report.planned,
                report.removed,
                ledger_removed,
                report.bytes_freed,
                report.errors.len()
            );
            for err in &report.errors {
                eprintln!("error: {err}");
            }
        }
        PruneOutcome::LegacyPreview(entries) => {
            if entries.is_empty() {
                println!("no legacy agy sessions found");
                return;
            }
            let mut total_bytes: u64 = 0;
            println!(
                "{:<36}  {:<14}  {:<10}  {:<20}  PATH",
                "SESSION ID", "ACCOUNT", "BYTES", "MODIFIED"
            );
            for entry in entries {
                total_bytes = total_bytes.saturating_add(entry.bytes);
                println!(
                    "{:<36}  {:<14}  {:<10}  {:<20}  {}",
                    entry.session_id,
                    entry.account,
                    entry.bytes,
                    format_utc_ts(entry.modified_at),
                    entry.path.display()
                );
            }
            println!(
                "planned legacy removals: count={}, total_bytes={total_bytes}",
                entries.len()
            );
            if !dry_run {
                println!("dry-run preview: re-run with --yes to trash these legacy sessions");
            }
        }
        PruneOutcome::LegacyExecuted {
            account,
            planned,
            removed,
            bytes_freed,
            errors,
        } => {
            println!(
                "legacy prune complete (account={account}): planned={planned}, removed={removed}, bytes_freed={bytes_freed}, errors={}",
                errors.len()
            );
            for err in errors {
                eprintln!("error: {err}");
            }
        }
    }
}

/// Refuses any path inside the user's personal `~/.gemini` directory or containing a `.gemini`
/// path component.
fn ensure_not_personal_gemini(path: &Path) -> Result<()> {
    if is_personal_gemini(path) {
        bail!(
            "refusing to access personal .gemini directory `{}`",
            path.display()
        );
    }
    if let Ok(canon) = fs::canonicalize(path)
        && is_personal_gemini(&canon)
    {
        bail!(
            "refusing to access personal .gemini directory `{}`",
            canon.display()
        );
    }
    Ok(())
}

fn is_personal_gemini(path: &Path) -> bool {
    if path
        .components()
        .any(|c| matches!(c, Component::Normal(name) if name == OsStr::new(".gemini")))
    {
        return true;
    }
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return false;
    };
    let personal = PathBuf::from(home).join(".gemini");
    if path.starts_with(&personal) {
        return true;
    }
    fs::canonicalize(&personal)
        .map(|canon| path.starts_with(canon))
        .unwrap_or(false)
}

fn session_class_label(class: SessionClass) -> &'static str {
    match class {
        SessionClass::Ephemeral => "ephemeral",
        SessionClass::Oneshot => "oneshot",
        SessionClass::Persistent => "persistent",
    }
}

fn gc_reason_label(reason: GcReason) -> &'static str {
    match reason {
        GcReason::TtlExpired => "ttl_expired",
        GcReason::MaxCountExceeded => "max_count_exceeded",
        GcReason::DiskQuotaExceeded => "disk_quota_exceeded",
    }
}

fn sanitize_cell(s: &str) -> String {
    s.replace(['\n', '\r', '\t'], " ")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_utc_ts(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use harness_agent::agy_store::SessionPurpose;

    #[derive(Parser, Debug)]
    struct TestCli {
        #[command(subcommand)]
        cmd: TestRoot,
    }

    #[derive(clap::Subcommand, Debug)]
    enum TestRoot {
        Sessions {
            #[command(subcommand)]
            action: SessionsCommand,
        },
    }

    fn parse_sessions(args: &[&str]) -> Result<SessionsCommand, clap::Error> {
        let mut full = vec!["mini_harness", "sessions"];
        full.extend_from_slice(args);
        TestCli::try_parse_from(full).map(|cli| match cli.cmd {
            TestRoot::Sessions { action } => action,
        })
    }

    fn mk_brain_dir(accounts_root: &Path, account: &str, sid: &str, payload: &[u8]) -> PathBuf {
        let dir = accounts_root
            .join(account)
            .join("antigravity-cli")
            .join("brain")
            .join(sid);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("data.bin"), payload).unwrap();
        dir
    }

    #[test]
    fn sessions_cli_arg_parsing() {
        TestCli::command().debug_assert();

        assert_eq!(
            parse_sessions(&["list"]).unwrap(),
            SessionsCommand::List {
                json: false,
                account: None,
            }
        );
        assert_eq!(
            parse_sessions(&["list", "--json", "--account", "efe-gemini"]).unwrap(),
            SessionsCommand::List {
                json: true,
                account: Some("efe-gemini".to_string()),
            }
        );
        assert_eq!(
            parse_sessions(&["show", "deadbeef-0001", "--json"]).unwrap(),
            SessionsCommand::Show {
                id: "deadbeef-0001".to_string(),
                json: true,
            }
        );
        assert_eq!(
            parse_sessions(&["export", "d463dafe-0e61-4914-8a27-a3c86a97055b"]).unwrap(),
            SessionsCommand::Export {
                id: "d463dafe-0e61-4914-8a27-a3c86a97055b".to_string(),
            }
        );
        assert_eq!(
            parse_sessions(&["pin", "aaaa-1111"]).unwrap(),
            SessionsCommand::Pin {
                id: "aaaa-1111".to_string(),
            }
        );
        assert_eq!(
            parse_sessions(&["unpin", "aaaa-1111"]).unwrap(),
            SessionsCommand::Unpin {
                id: "aaaa-1111".to_string(),
            }
        );
        assert_eq!(
            parse_sessions(&["prune", "--dry-run"]).unwrap(),
            SessionsCommand::Prune {
                dry_run: true,
                yes: false,
                legacy: false,
                account: None,
            }
        );
        assert_eq!(
            parse_sessions(&["prune", "--legacy", "--account", "efe-gemini", "--dry-run"]).unwrap(),
            SessionsCommand::Prune {
                dry_run: true,
                yes: false,
                legacy: true,
                account: Some("efe-gemini".to_string()),
            }
        );
        assert_eq!(
            parse_sessions(&["prune", "--yes"]).unwrap(),
            SessionsCommand::Prune {
                dry_run: false,
                yes: true,
                legacy: false,
                account: None,
            }
        );

        assert!(parse_sessions(&["export"]).is_err());
        assert!(parse_sessions(&["pin"]).is_err());
        assert!(parse_sessions(&["show"]).is_err());
    }

    #[test]
    fn list_show_pin_and_export_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        let ledger = AgyLedger::open(tmp.path().join("agy_sessions/ledger.jsonl"));

        let sid1 = "1111-aaaa";
        let sid2 = "2222-bbbb";
        ledger
            .record(&LedgerEntry::new(
                sid1,
                "efe-gemini",
                &SessionPurpose::Advise,
                1000,
            ))
            .unwrap();
        ledger
            .record(&LedgerEntry::new(
                sid2,
                "other-acct",
                &SessionPurpose::Main,
                2000,
            ))
            .unwrap();

        let all = list_entries(&ledger, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].session_id, sid2);
        assert_eq!(all[1].session_id, sid1);

        let filtered = list_entries(&ledger, Some("efe-gemini")).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, sid1);
        assert!(list_entries(&ledger, Some("../evil")).is_err());

        let shown = find_entry(&ledger, sid1).unwrap();
        assert_eq!(shown.account, "efe-gemini");
        assert!(find_entry(&ledger, "../evil").is_err());
        assert!(find_entry(&ledger, "9999-ffff").is_err());

        set_pinned_with(&ledger, sid1, true).unwrap();
        assert!(find_entry(&ledger, sid1).unwrap().pinned);
        set_pinned_with(&ledger, sid1, false).unwrap();
        assert!(!find_entry(&ledger, sid1).unwrap().pinned);
        assert!(set_pinned_with(&ledger, "9999-ffff", true).is_err());

        let logs_dir = accounts_root
            .join("efe-gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid1)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(
            logs_dir.join("transcript.jsonl"),
            "{\"text\":\"secret mht_abcd1234abcd1234abcd1234\"}\n",
        )
        .unwrap();

        let exported = export_with(&ledger, &accounts_root, sid1).unwrap();
        assert!(exported.contains("[REDACTED]"));
        assert!(!exported.contains("mht_abcd1234abcd1234abcd1234"));

        let personal_like = tmp.path().join(".gemini");
        fs::create_dir_all(&personal_like).unwrap();
        assert!(export_with(&ledger, &personal_like, sid1).is_err());
        assert!(refuse_if_subagent_depth(1).is_err());
        assert!(refuse_if_subagent_depth(0).is_ok());
    }

    #[test]
    fn prune_normal_and_legacy_modes_and_personal_gemini_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts_root = tmp.path().join("accounts");
        let ledger = AgyLedger::open(tmp.path().join("agy_sessions/ledger.jsonl"));

        let now: u64 = 10_000_000;
        let old_ts = now - 2 * 24 * 3600;
        let old_sid = "aaaa-0001";
        let pinned_sid = "aaaa-0002";
        let legacy_sid = "bbbb-0001";

        let old_dir = mk_brain_dir(&accounts_root, "efe-gemini", old_sid, b"expired");
        let pinned_dir = mk_brain_dir(&accounts_root, "efe-gemini", pinned_sid, b"keep-me");
        let legacy_dir = mk_brain_dir(&accounts_root, "efe-gemini", legacy_sid, b"legacy");

        ledger
            .record(&LedgerEntry::new(
                old_sid,
                "efe-gemini",
                &SessionPurpose::Advise,
                old_ts,
            ))
            .unwrap();
        ledger
            .record(&LedgerEntry::new(
                pinned_sid,
                "efe-gemini",
                &SessionPurpose::Advise,
                old_ts,
            ))
            .unwrap();
        set_pinned_with(&ledger, pinned_sid, true).unwrap();

        // Dry-run and interactive-without-flags both preview without deleting.
        let dry = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: true,
                yes: false,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        )
        .unwrap();
        match dry {
            PruneOutcome::NormalPreview(actions) => {
                assert_eq!(actions.len(), 1);
                assert_eq!(actions[0].session_id, old_sid);
            }
            other => panic!("expected NormalPreview, got {other:?}"),
        }
        assert!(old_dir.exists());

        let interactive_preview = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: false,
                yes: false,
                legacy: false,
                account: None,
                interactive: true,
                now,
                depth: 0,
            },
        )
        .unwrap();
        assert!(matches!(
            interactive_preview,
            PruneOutcome::NormalPreview(_)
        ));
        assert!(old_dir.exists());

        // Non-interactive without --dry-run or --yes refuses.
        let non_interactive = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: false,
                yes: false,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        );
        assert!(non_interactive.is_err());

        // Contradictory flags refuse.
        let contradictory = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: true,
                yes: true,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        );
        assert!(contradictory.is_err());

        // Mutations inside a subagent refuse.
        let in_subagent = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: false,
                yes: true,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 1,
            },
        );
        assert!(in_subagent.is_err());

        // Execute normal prune with --yes.
        let executed = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: false,
                yes: true,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        )
        .unwrap();
        match executed {
            PruneOutcome::NormalExecuted {
                report,
                ledger_removed,
            } => {
                assert_eq!(report.removed, 1);
                assert_eq!(report.bytes_freed, 7);
                assert!(report.errors.is_empty());
                assert_eq!(ledger_removed, 1);
            }
            other => panic!("expected NormalExecuted, got {other:?}"),
        }
        assert!(!old_dir.exists());
        assert!(pinned_dir.exists());
        assert!(legacy_dir.exists());
        assert_eq!(ledger.load().len(), 1);

        // Legacy requires --account.
        let missing_acct = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: true,
                yes: false,
                legacy: true,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        );
        assert!(missing_acct.is_err());

        // Legacy dry-run skips ledger-tracked pinned_sid and leaves legacy_dir intact.
        let legacy_dry = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: true,
                yes: false,
                legacy: true,
                account: Some("efe-gemini"),
                interactive: false,
                now,
                depth: 0,
            },
        )
        .unwrap();
        match legacy_dry {
            PruneOutcome::LegacyPreview(entries) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].session_id, legacy_sid);
            }
            other => panic!("expected LegacyPreview, got {other:?}"),
        }
        assert!(legacy_dir.exists());

        // Legacy execute safely trashes untracked directory without touching pinned_dir.
        let legacy_exec = run_prune_with(
            &ledger,
            &accounts_root,
            PruneParams {
                dry_run: false,
                yes: true,
                legacy: true,
                account: Some("efe-gemini"),
                interactive: false,
                now,
                depth: 0,
            },
        )
        .unwrap();
        match legacy_exec {
            PruneOutcome::LegacyExecuted {
                account,
                planned,
                removed,
                bytes_freed,
                errors,
            } => {
                assert_eq!(account, "efe-gemini");
                assert_eq!(planned, 1);
                assert_eq!(removed, 1);
                assert_eq!(bytes_freed, 6);
                assert!(errors.is_empty());
            }
            other => panic!("expected LegacyExecuted, got {other:?}"),
        }
        assert!(!legacy_dir.exists());
        assert!(pinned_dir.exists());

        // Personal ~/.gemini path is hard-refused in both dry-run and execute.
        let personal_like = tmp.path().join(".gemini");
        fs::create_dir_all(&personal_like).unwrap();
        let personal_legacy_dry = run_prune_with(
            &ledger,
            &personal_like,
            PruneParams {
                dry_run: true,
                yes: false,
                legacy: true,
                account: Some("efe-gemini"),
                interactive: false,
                now,
                depth: 0,
            },
        );
        assert!(personal_legacy_dry.is_err());

        let personal_exec = run_prune_with(
            &ledger,
            &personal_like,
            PruneParams {
                dry_run: false,
                yes: true,
                legacy: false,
                account: None,
                interactive: false,
                now,
                depth: 0,
            },
        );
        assert!(personal_exec.is_err());
    }

    #[test]
    fn utc_formatter_formats_epoch_and_known_timestamp() {
        assert_eq!(format_utc_ts(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_ts(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
