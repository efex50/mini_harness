<!-- synced_at: 61aa028 -->

### account_health

[Source](../../src/account_health.rs)

```rust
pub const DEFAULT_ACCOUNT_HEALTH_INTERVAL_SECS: u64 = 3600;
pub const FIRST_PROBE_DELAY_SECS: u64;
pub fn evaluate_probes( state: &mut HealthMonitorState, probes: &[AccountHealth], now_secs: u64, ) -> Vec<HealthAlert>;
pub fn format_alert_text(alert: &HealthAlert) -> String;
pub async fn run_monitor( store: AccountStore, interval: Duration, tg_hub: Option<Arc<TelegramHub>>, audit: Arc<AuditLog>, );
```

- `FIRST_PROBE_DELAY_SECS` — Delay after server startup before the first health probe runs (2 minutes).
- `format_alert_text` — Formats an alert for Telegram Admin notification (contains only account name, backend and dates).
- `run_monitor` — Runs the periodic account health monitor forever. First probe runs 2 minutes after startup, then every `interval`. Returns immediately when `interval` is zero or under `cfg!(test)`.

#### AccountHealthRecord

Last observed health state for one account (in-memory only).

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountHealthRecord {
    pub last_logged_in: Option<bool>,
    pub last_expiry_warn_day: Option<u64>,
}
```

#### HealthMonitorState

In-memory per-account state tracked across probes.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthMonitorState {
    pub accounts: BTreeMap<String, AccountHealthRecord>,
}
```

#### HealthAlert

Deduplicated health event emitted by `evaluate_probes`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthAlert {
    LoggedOut { account: String, backend: AccountBackend, },
    Recovered { account: String, backend: AccountBackend, },
    LoginExpiring { account: String, backend: AccountBackend, expires_at: u64, days_remaining: u64, },
}
```

Related server types — [`AuditLog`](../fleet/API.md#auditlog), [`TelegramHub`](../telegram/API.md#telegramhub).

Workspace types → [crates/harness-agent/API.md#AccountBackend](../../../harness-agent/API.md#accounts-mod), [crates/harness-agent/API.md#AccountHealth](../../../harness-agent/API.md#accountsusage), [crates/harness-agent/API.md#AccountStore](../../../harness-agent/API.md#accounts-mod).

