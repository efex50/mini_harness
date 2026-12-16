//! Descriptor type and structural validation for static server MCP operations.

use std::collections::{HashMap, HashSet};
use std::fmt;

use harness_agent::tools::AGENT_TOOL_DESCRIPTORS;
use harness_core::tools::{WORKSPACE_TOOL_DESCRIPTORS, remote_workspace_tools};
use serde_json::Value;

use super::catalog::{INTENTIONAL_AGENT_TOOL_OVERLAPS, SERVER_OPS, WORKER_PROXY_PREFIX};
use super::policy::{AutoModePolicy, ServerSurface, SurfaceExposure, SurfaceOffers};
use crate::fleet::tokens::AdminLevel;

/// Descriptor for one static server-side MCP operation.
///
/// Intentionally does not implement `Default`: `read_only`, `approval`, and `auto_safe` must be
/// chosen explicitly on every operation descriptor.
#[derive(Debug, Clone, Copy)]
pub struct ServerOpDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub surfaces: &'static [SurfaceExposure],
    pub admin_base: bool,
    pub is_main_orchestration: bool,
    pub read_only: fn(&Value) -> bool,
    pub approval: fn(ServerSurface, &Value) -> Option<AdminLevel>,
    pub auto_safe: fn(&Value) -> bool,
    pub auto_mode: AutoModePolicy,
}

impl ServerOpDescriptor {
    pub const fn is_admin_base(&self) -> bool {
        self.admin_base
    }

    pub const fn is_main(&self) -> bool {
        let mut i = 0;
        while i < self.surfaces.len() {
            if matches!(self.surfaces[i].surface, ServerSurface::Main) {
                return true;
            }
            i += 1;
        }
        false
    }

    pub fn exposure(&self, surface: ServerSurface) -> Option<&'static SurfaceExposure> {
        self.surfaces.iter().find(|exp| exp.surface == surface)
    }

    pub fn is_offered(&self, surface: ServerSurface, offers: SurfaceOffers) -> bool {
        self.exposure(surface)
            .is_some_and(|exp| offers.matches(exp.condition))
    }

    pub fn matches_normalized(&self, lower: &str) -> bool {
        self.name.trim().eq_ignore_ascii_case(lower)
            || self
                .aliases
                .iter()
                .any(|alias| alias.trim().eq_ignore_ascii_case(lower))
    }
}

/// Validation failure returned by [`validate_ops`] or [`validate_catalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpRegistryError {
    InvalidId {
        id: String,
        reason: &'static str,
    },
    DuplicateId {
        id: String,
    },
    InvalidName {
        id: String,
        raw: String,
        reason: &'static str,
    },
    DuplicateNameOrAlias {
        normalized: String,
        first_id: String,
        second_id: String,
    },
    ReservedWorkerPrefix {
        id: String,
        name: String,
    },
    WorkerProxyCollision {
        proxy_name: String,
        reason: String,
    },
    AccidentalAgentOverlap {
        id: String,
        name: String,
    },
    StaleIntentionalOverlap {
        name: String,
    },
    EmptySurfaces {
        id: String,
    },
    DuplicateSurface {
        id: String,
        surface: ServerSurface,
    },
    InvalidSchema {
        id: String,
        surface: ServerSurface,
        reason: &'static str,
    },
}

impl fmt::Display for OpRegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { id, reason } => write!(f, "invalid op id `{id}`: {reason}"),
            Self::DuplicateId { id } => write!(f, "duplicate op id `{id}`"),
            Self::InvalidName { id, raw, reason } => {
                write!(f, "invalid name or alias `{raw}` on op `{id}`: {reason}")
            }
            Self::DuplicateNameOrAlias {
                normalized,
                first_id,
                second_id,
            } => write!(
                f,
                "duplicate normalized name or alias `{normalized}` between `{first_id}` and `{second_id}`"
            ),
            Self::ReservedWorkerPrefix { id, name } => write!(
                f,
                "op `{id}` uses reserved worker proxy prefix `{WORKER_PROXY_PREFIX}` in `{name}`"
            ),
            Self::WorkerProxyCollision { proxy_name, reason } => {
                write!(f, "worker proxy `{proxy_name}` collision: {reason}")
            }
            Self::AccidentalAgentOverlap { id, name } => write!(
                f,
                "op `{id}` overlaps agent/workspace tool `{name}` without being listed in INTENTIONAL_AGENT_TOOL_OVERLAPS"
            ),
            Self::StaleIntentionalOverlap { name } => write!(
                f,
                "stale INTENTIONAL_AGENT_TOOL_OVERLAPS entry `{name}` is missing from either SERVER_OPS or agent/workspace descriptors"
            ),
            Self::EmptySurfaces { id } => write!(f, "op `{id}` exposes no surfaces"),
            Self::DuplicateSurface { id, surface } => {
                write!(f, "op `{id}` declares duplicate surface `{surface:?}`")
            }
            Self::InvalidSchema {
                id,
                surface,
                reason,
            } => write!(
                f,
                "op `{id}` schema for surface `{surface:?}` is invalid: {reason}"
            ),
        }
    }
}

impl std::error::Error for OpRegistryError {}

/// Normalizes a server op name or alias for collision and lookup checks.
pub fn normalize_op_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn agent_or_workspace_tool_names() -> HashSet<String> {
    let mut names = HashSet::new();
    for desc in AGENT_TOOL_DESCRIPTORS {
        names.insert(normalize_op_name(desc.name));
    }
    for desc in WORKSPACE_TOOL_DESCRIPTORS {
        names.insert(normalize_op_name(desc.meta.name));
        for alias in desc.meta.aliases {
            names.insert(normalize_op_name(alias));
        }
    }
    names
}

/// Validates an arbitrary slice of static server operation descriptors against naming, surface,
/// schema, agent/workspace overlap, and remote `worker_*` proxy invariants.
pub fn validate_ops(ops: &[ServerOpDescriptor]) -> Result<(), OpRegistryError> {
    let mut seen_ids = HashSet::new();
    let mut seen_names: HashMap<String, &str> = HashMap::new();
    let agent_names = agent_or_workspace_tool_names();
    let intentional: HashSet<&str> = INTENTIONAL_AGENT_TOOL_OVERLAPS.iter().copied().collect();

    for op in ops {
        if op.id.is_empty() {
            return Err(OpRegistryError::InvalidId {
                id: op.id.to_string(),
                reason: "must not be empty",
            });
        }
        if !op.id.starts_with("server.") {
            return Err(OpRegistryError::InvalidId {
                id: op.id.to_string(),
                reason: "must start with \"server.\"",
            });
        }
        if op.id.chars().any(char::is_whitespace) {
            return Err(OpRegistryError::InvalidId {
                id: op.id.to_string(),
                reason: "must not contain whitespace",
            });
        }
        if !seen_ids.insert(op.id) {
            return Err(OpRegistryError::DuplicateId {
                id: op.id.to_string(),
            });
        }

        for raw in std::iter::once(op.name).chain(op.aliases.iter().copied()) {
            let norm = normalize_op_name(raw);
            if norm.is_empty() {
                return Err(OpRegistryError::InvalidName {
                    id: op.id.to_string(),
                    raw: raw.to_string(),
                    reason: "must not be empty",
                });
            }
            if norm.chars().any(char::is_whitespace) {
                return Err(OpRegistryError::InvalidName {
                    id: op.id.to_string(),
                    raw: raw.to_string(),
                    reason: "must not contain whitespace",
                });
            }
            if norm.starts_with(WORKER_PROXY_PREFIX) {
                return Err(OpRegistryError::ReservedWorkerPrefix {
                    id: op.id.to_string(),
                    name: norm,
                });
            }
            if let Some(first_id) = seen_names.insert(norm.clone(), op.id) {
                return Err(OpRegistryError::DuplicateNameOrAlias {
                    normalized: norm,
                    first_id: first_id.to_string(),
                    second_id: op.id.to_string(),
                });
            }
            if agent_names.contains(&norm) && !intentional.contains(norm.as_str()) {
                return Err(OpRegistryError::AccidentalAgentOverlap {
                    id: op.id.to_string(),
                    name: norm,
                });
            }
        }

        if op.surfaces.is_empty() {
            return Err(OpRegistryError::EmptySurfaces {
                id: op.id.to_string(),
            });
        }
        let mut seen_surfaces = HashSet::new();
        for exp in op.surfaces {
            if !seen_surfaces.insert(exp.surface) {
                return Err(OpRegistryError::DuplicateSurface {
                    id: op.id.to_string(),
                    surface: exp.surface,
                });
            }
            let schema = (exp.schema)();
            let Some(obj) = schema.as_object() else {
                return Err(OpRegistryError::InvalidSchema {
                    id: op.id.to_string(),
                    surface: exp.surface,
                    reason: "schema must be a JSON object",
                });
            };
            if obj.get("name").and_then(Value::as_str) != Some(op.name) {
                return Err(OpRegistryError::InvalidSchema {
                    id: op.id.to_string(),
                    surface: exp.surface,
                    reason: "schema name must match op name",
                });
            }
            let has_description = obj
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|desc| !desc.trim().is_empty());
            if !has_description {
                return Err(OpRegistryError::InvalidSchema {
                    id: op.id.to_string(),
                    surface: exp.surface,
                    reason: "schema description must be a non-empty string",
                });
            }
            if !obj.get("inputSchema").is_some_and(Value::is_object) {
                return Err(OpRegistryError::InvalidSchema {
                    id: op.id.to_string(),
                    surface: exp.surface,
                    reason: "schema inputSchema must be a JSON object",
                });
            }
        }
    }

    let mut seen_proxies = HashSet::new();
    for spec in remote_workspace_tools() {
        if !spec.proxy_name.starts_with(WORKER_PROXY_PREFIX) {
            return Err(OpRegistryError::WorkerProxyCollision {
                proxy_name: spec.proxy_name.to_string(),
                reason: format!("proxy name must start with \"{WORKER_PROXY_PREFIX}\""),
            });
        }
        let norm = normalize_op_name(spec.proxy_name);
        if !seen_proxies.insert(norm.clone()) {
            return Err(OpRegistryError::WorkerProxyCollision {
                proxy_name: spec.proxy_name.to_string(),
                reason: "duplicate worker proxy name".to_string(),
            });
        }
        if let Some(op_id) = seen_names.get(&norm) {
            return Err(OpRegistryError::WorkerProxyCollision {
                proxy_name: spec.proxy_name.to_string(),
                reason: format!("collides with static server op \"{op_id}\""),
            });
        }
        if agent_names.contains(&norm) {
            return Err(OpRegistryError::WorkerProxyCollision {
                proxy_name: spec.proxy_name.to_string(),
                reason: "collides with an agent or workspace tool".to_string(),
            });
        }
    }

    Ok(())
}

/// Validates [`SERVER_OPS`] and confirms every entry in [`INTENTIONAL_AGENT_TOOL_OVERLAPS`]
/// still exists on both sides.
pub fn validate_catalog() -> Result<(), OpRegistryError> {
    validate_ops(SERVER_OPS)?;
    let agent_names = agent_or_workspace_tool_names();
    for &overlap in INTENTIONAL_AGENT_TOOL_OVERLAPS {
        let norm = normalize_op_name(overlap);
        let in_server = SERVER_OPS.iter().any(|op| op.matches_normalized(&norm));
        let in_agent = agent_names.contains(&norm);
        if !in_server || !in_agent {
            return Err(OpRegistryError::StaleIntentionalOverlap {
                name: overlap.to_string(),
            });
        }
    }
    Ok(())
}
