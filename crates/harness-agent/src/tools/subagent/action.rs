/// Actions accepted by the subagent dispatcher.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubagentAction {
    Run,
    Message,
    Advise,
    List,
    ListBackends,
    Status,
    Wait,
    Cancel,
    Grant,
    Deny,
    Primer,
}

impl SubagentAction {
    pub const ALL: &'static [Self] = &[
        Self::Run,
        Self::Message,
        Self::Advise,
        Self::List,
        Self::ListBackends,
        Self::Status,
        Self::Wait,
        Self::Cancel,
        Self::Grant,
        Self::Deny,
        Self::Primer,
    ];

    pub const fn as_str(self) -> &'static str {
        self.metadata().0
    }

    pub const fn description(self) -> &'static str {
        self.metadata().1
    }

    /// Trims whitespace, accepts ASCII case variations, and treats empty input as `run`.
    pub fn parse(input: &str) -> anyhow::Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(Self::Run);
        }
        if let Some(action) = Self::ALL
            .iter()
            .copied()
            .find(|action| action.as_str().eq_ignore_ascii_case(input))
        {
            return Ok(action);
        }
        let expected = Self::ALL
            .iter()
            .map(|action| format!("'{}'", action.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "unknown subagent action `{}` (expected {expected})",
            input.to_ascii_lowercase()
        );
    }

    const fn metadata(self) -> (&'static str, &'static str) {
        match self {
            Self::Run => (
                "run",
                "Start or resume a subagent (default). Set background=true to run asynchronously.",
            ),
            Self::Message => (
                "message",
                "Send a prompt to a background job using queue, steer, or interrupt mode.",
            ),
            Self::Advise => (
                "advise",
                "Consult the parent-enabled read-only senior advisor.",
            ),
            Self::List => ("list", "List background jobs."),
            Self::ListBackends => ("list_backends", "List backends and their models."),
            Self::Status => (
                "status",
                "Inspect a background job by job_id or list all jobs.",
            ),
            Self::Wait => ("wait", "Wait for a background job by job_id."),
            Self::Cancel => ("cancel", "Cancel a background job by job_id."),
            Self::Grant => (
                "grant",
                "Approve a pending subagent scope request by request_id.",
            ),
            Self::Deny => (
                "deny",
                "Deny a pending subagent scope request by request_id.",
            ),
            Self::Primer => (
                "primer",
                "Inspect or refresh the project primer with prompt set to status, show, or refresh.",
            ),
        }
    }
}
