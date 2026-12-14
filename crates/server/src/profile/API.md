<!-- synced_at: 61aa028 -->

### profile module

[Source](../../src/profile.rs)

```rust
pub fn is_loopback_listen(listen: &str) -> bool;
pub fn check_bind( profile: Option<SecurityProfile>, listeners: &[(&str, &str)], tls: bool, admin_insecure: bool, ) -> anyhow::Result<()>;
```

- `is_loopback_listen` — Whether a `host:port` listen string can only be reached from this machine.

#### SecurityProfile

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecurityProfile {
    Dev,
    Lan,
    Internet,
}
```

```rust
impl SecurityProfile {
    pub fn as_str(self) -> &'static str;
    pub fn defaults(self) -> ProfileDefaults;
    pub fn rank(profile: Option<Self>) -> u8;
}
```

#### ProfileDefaults

Defaults implied by a profile (or by running without one).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileDefaults {
    pub require_worker_approval: bool,
    pub disable_legacy_worker_token: bool,
    pub step_up_ttl_secs: u64,
    pub tls_required: bool,
    pub loopback_only: bool,
    pub auth_max_failures: u32,
    pub auth_window: Duration,
    pub enroll_per_min: u32,
}
```

```rust
impl ProfileDefaults {
    pub const UNPROFILED: Self;
    pub fn of(profile: Option<SecurityProfile>) -> Self;
    pub fn step_up_enabled(&self) -> bool;
}
```

