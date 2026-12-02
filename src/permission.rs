use std::fmt;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    AutoRead,
    Plan,
    Ask,
    AutoAll,
}

impl PermissionMode {
    /// Parses a user/wire mode string (`auto-read`, `plan`, `ask`, `auto-all`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto-read" => Some(Self::AutoRead),
            "plan" => Some(Self::Plan),
            "ask" => Some(Self::Ask),
            "auto-all" => Some(Self::AutoAll),
            _ => None,
        }
    }

    /// Next mode in the interactive cycle: auto-read -> plan -> ask -> auto-all -> auto-read.
    pub fn cycle_next(self) -> Self {
        match self {
            Self::AutoRead => Self::Plan,
            Self::Plan => Self::Ask,
            Self::Ask => Self::AutoAll,
            Self::AutoAll => Self::AutoRead,
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::AutoRead => "auto-read",
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::AutoAll => "auto-all",
        };
        f.write_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_mode_parse_display_roundtrip_and_cycle() {
        for m in [
            PermissionMode::AutoRead,
            PermissionMode::Plan,
            PermissionMode::Ask,
            PermissionMode::AutoAll,
        ] {
            assert_eq!(PermissionMode::parse(&m.to_string()), Some(m));
        }
        assert_eq!(PermissionMode::parse(" PLAN "), Some(PermissionMode::Plan));
        assert_eq!(PermissionMode::parse("nope"), None);
        let mut m = PermissionMode::AutoRead;
        let mut seen = Vec::new();
        for _ in 0..4 {
            m = m.cycle_next();
            seen.push(m.to_string());
        }
        assert_eq!(seen, ["plan", "ask", "auto-all", "auto-read"]);
    }
}
