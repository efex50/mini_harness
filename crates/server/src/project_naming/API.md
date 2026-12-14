<!-- synced_at: 61aa028 -->

### project_naming

[Source](../../src/project_naming.rs)

```rust
pub const RESERVED_IDS: &[&str];
pub fn project_id_from_path(path: &str) -> Result<String, ProjectError>;
pub fn display_name_from_path(path: &str) -> Result<String, ProjectError>;
```

- `RESERVED_IDS` — Words that must never become a derived project id (they collide with command arguments).

Related server types — [`ProjectError`](../projects/API.md#projecterror).

