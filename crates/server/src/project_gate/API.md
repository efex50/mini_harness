<!-- synced_at: 61aa028 -->

### project_gate

[Source](../../src/project_gate.rs)

#### GateHolder

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateHolder {
    Telegram { chat_id: i64, thread_id: Option<i64>, },
    MainHandoff { turn_id: String, },
}
```

#### GateBusy

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateBusy {
    AlreadyRunningSameChat,
    QueueFull,
    TimedOut,
}
```

#### ProjectGate

```rust
#[derive(Default)]
pub struct ProjectGate { /* opaque */ }
```

```rust
impl ProjectGate {
    pub fn new() -> Self;
    pub fn holder(&self, project_id: &str) -> Option<GateHolder>;
    pub async fn acquire( &self, project_id: &str, who: GateHolder, wait: Duration, ) -> Result<GateGuard, GateBusy>;
}
```

#### GateGuard

A place at the gate; dropping it releases the gate or leaves the queue.

```rust
pub struct GateGuard { /* opaque */ }
```

```rust
impl std::fmt::Debug for GateGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
```

```rust
impl Drop for GateGuard {
    fn drop(&mut self);
}
```

