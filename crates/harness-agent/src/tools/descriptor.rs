use harness_core::tools::workspace_with_defaults;
use serde_json::Value;

use super::{
    BUG_REPORT_TOOL, CORE_WORKSPACE_TOOLS, DESIGN_EDIT_TOOL, DESIGN_REVIEW_TOOL, INBOX_TOOL,
    KNOWLEDGE_TOOL, SCOPE_REQUEST_TOOL, SKILL_READ_TOOL, TELEGRAM_REPLY_TOOL, browser, bug_report,
    container, design, inbox, knowledge, schemas, scope, tg_reply, web,
};

/// Agent-side access class. Subagent and fleet permissions depend on the action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentAccess {
    Subagent,
    Fleet,
    Extra { plan_allowed: bool },
}

/// Source of an agent tool offer. Local policy offers require the local workspace guard.
/// Scope and attached session resources can be offered locally or remotely. Design offers
/// require an explicit request in the local session environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentOffer {
    Default,
    ScopeRequest,
    RequestedDesignReview,
    RequestedDesignEdit,
    /// A local index serves calls locally and advertises availability in the remote handshake.
    SkillIndex,
    LocalContainerPolicy,
    LocalWebPolicy,
    LocalBrowserPolicy,
    TelegramSink,
    KnowledgeSink,
    /// Unlike the other attached sinks, inherited by subagents.
    BugSink,
    SessionInbox,
}

pub struct AgentToolDescriptor {
    pub name: &'static str,
    pub access: AgentAccess,
    pub offer: AgentOffer,
    /// Produces the full MCP tool schema, including its name and description.
    pub schema: fn() -> Value,
}

impl AgentToolDescriptor {
    pub const fn is_extra(&self) -> bool {
        matches!(self.access, AgentAccess::Extra { .. })
    }
}

macro_rules! agent_tools {
    (
        default { $( $default:literal => ($access:ident, $default_schema:path), )+ }
        extra { $( $extra:path => ($offer:ident, $plan_allowed:literal, $extra_schema:path), )+ }
    ) => {
        /// Default and opt-in agent tool descriptors, each in catalog order.
        pub static AGENT_TOOL_DESCRIPTORS: &[AgentToolDescriptor] = &[
            $( AgentToolDescriptor {
                name: $default,
                access: AgentAccess::$access,
                offer: AgentOffer::Default,
                schema: $default_schema,
            }, )+
            $( AgentToolDescriptor {
                name: $extra,
                access: AgentAccess::Extra { plan_allowed: $plan_allowed },
                offer: AgentOffer::$offer,
                schema: $extra_schema,
            }, )+
        ];

        const DEFAULT_AGENT_NAMES: &[&str] = &[$($default),+];

        /// Default harness catalog in canonical order.
        pub const HARNESS_TOOL_NAMES: &[&str] =
            &workspace_with_defaults::<{ CORE_WORKSPACE_TOOLS.len() + DEFAULT_AGENT_NAMES.len() }>(
                DEFAULT_AGENT_NAMES,
            );

        /// Tools served only to sessions that opt in, in canonical order.
        pub const EXTRA_TOOL_NAMES: &[&str] = &[$($extra),+];
    };
}

agent_tools! {
    default {
        "subagent" => (Subagent, schemas::subagent_schema),
        "fleet" => (Fleet, schemas::fleet_schema),
    }
    extra {
        SCOPE_REQUEST_TOOL => (ScopeRequest, false, scope::schema),
        DESIGN_REVIEW_TOOL => (RequestedDesignReview, true, design::review_schema),
        DESIGN_EDIT_TOOL => (RequestedDesignEdit, true, design::edit_schema),
        SKILL_READ_TOOL => (SkillIndex, true, crate::skills::schema),
        container::CONTAINER_RUN_TOOL => (LocalContainerPolicy, false, container::container_run_tool_schema),
        web::WEB_SEARCH_TOOL => (LocalWebPolicy, true, web::web_search_schema),
        web::WEB_FETCH_TOOL => (LocalWebPolicy, true, web::web_fetch_schema),
        browser::BROWSER_TOOL => (LocalBrowserPolicy, false, browser::schema),
        TELEGRAM_REPLY_TOOL => (TelegramSink, true, tg_reply::schema),
        KNOWLEDGE_TOOL => (KnowledgeSink, true, knowledge::schema),
        BUG_REPORT_TOOL => (BugSink, true, bug_report::schema),
        INBOX_TOOL => (SessionInbox, true, inbox::schema),
    }
}

/// Looks up the exact canonical agent tool name.
pub fn agent_tool_descriptor(name: &str) -> Option<&'static AgentToolDescriptor> {
    AGENT_TOOL_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.name == name)
}
