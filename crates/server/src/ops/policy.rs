//! Surface model and behavior-preserving policy classifiers for static server MCP operations.

use serde_json::Value;

use crate::admin::agent::AdminToolPolicy;
use crate::admin::tools::{
    AdminMcpOptions, admitted_tool_is_read_only, is_telegram_read_action, normalized_action,
};
use crate::fleet::tokens::AdminLevel;
use crate::main_agent::tools::{PROJECT_ACTION_PUT_ATTACHMENT, main_raw_action};

/// Server-side MCP surface on which a [`super::registry::ServerOpDescriptor`] may be exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerSurface {
    Main,
    AdminMcp,
    TelegramAdmin,
}

/// Condition required before an operation exposure is advertised or accepted on a surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OfferCondition {
    Always,
    AskHuman,
    TelegramBridge,
    Inbox,
}

/// Exposure of one server operation on a specific [`ServerSurface`].
#[derive(Debug, Clone, Copy)]
pub struct SurfaceExposure {
    pub surface: ServerSurface,
    pub condition: OfferCondition,
    pub schema: fn() -> Value,
}

/// Feature flags describing which conditional operations are offered on a surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceOffers {
    pub with_ask_human: bool,
    pub with_telegram: bool,
    pub with_inbox: bool,
}

impl SurfaceOffers {
    pub const fn main() -> Self {
        Self {
            with_ask_human: true,
            with_telegram: true,
            with_inbox: true,
        }
    }

    pub const fn admin(opts: AdminMcpOptions, with_telegram: bool) -> Self {
        Self {
            with_ask_human: opts.with_ask_human,
            with_telegram,
            with_inbox: true,
        }
    }

    pub const fn telegram_admin(with_telegram: bool) -> Self {
        Self {
            with_ask_human: true,
            with_telegram,
            with_inbox: true,
        }
    }

    pub const fn matches(self, condition: OfferCondition) -> bool {
        match condition {
            OfferCondition::Always => true,
            OfferCondition::AskHuman => self.with_ask_human,
            OfferCondition::TelegramBridge => self.with_telegram,
            OfferCondition::Inbox => self.with_inbox,
        }
    }
}

/// Maps an [`AdminToolPolicy`] and Telegram bridge availability to its surface and offer flags.
pub fn surface_for_policy(
    policy: &AdminToolPolicy,
    has_telegram_hub: bool,
) -> (ServerSurface, SurfaceOffers) {
    if policy.main_tools {
        (ServerSurface::Main, SurfaceOffers::main())
    } else if policy.source_tag == "telegram" {
        (
            ServerSurface::TelegramAdmin,
            SurfaceOffers {
                with_ask_human: policy.enable_ask_human,
                with_telegram: has_telegram_hub,
                with_inbox: true,
            },
        )
    } else {
        (
            ServerSurface::AdminMcp,
            SurfaceOffers {
                with_ask_human: policy.enable_ask_human,
                with_telegram: has_telegram_hub,
                with_inbox: true,
            },
        )
    }
}

/// Whether a Main Agent operation is covered by `MainApprovalMode::AutoAll`.
///
/// An excluded operation is still allowed under `AutoAll` for the calls its `auto_safe` admits.
///
/// [`Self::Covered`] is intentionally the default so new Main Agent operations are covered by
/// both `AutoAll` and `FullAuto` unless explicitly marked [`Self::ExcludedFromAutoAll`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoModePolicy {
    #[default]
    Covered,
    ExcludedFromAutoAll,
}

// --- Read-only classifiers (`fn(&Value) -> bool`) ---

pub(crate) fn is_list_action(args: &Value) -> bool {
    normalized_action(args).as_deref() == Some("list")
}

pub(crate) fn is_inbox_read_only(args: &Value) -> bool {
    matches!(normalized_action(args).as_deref(), Some("peek" | "read"))
}

pub(crate) fn is_telegram_read_only(args: &Value) -> bool {
    is_telegram_read_action(args)
}

pub(crate) fn is_fleet_read_only(args: &Value) -> bool {
    match normalized_action(args).as_deref() {
        Some("list") => true,
        Some("tool") => args
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(admitted_tool_is_read_only),
        _ => false,
    }
}

/// Exact match: anything but a missing action, `list` or `unregistered` needs a human.
pub(crate) fn is_tg_contacts_read_only(args: &Value) -> bool {
    match args.get("action") {
        None | Some(Value::Null) => true,
        Some(action) => matches!(action.as_str(), Some("list" | "unregistered")),
    }
}

pub(crate) fn never_read_only(_args: &Value) -> bool {
    false
}

// --- Approval classifiers (`fn(ServerSurface, &Value) -> Option<AdminLevel>`) ---

pub(crate) fn no_approval(_surface: ServerSurface, _args: &Value) -> Option<AdminLevel> {
    None
}

pub(crate) fn always_admin_approval(_surface: ServerSurface, _args: &Value) -> Option<AdminLevel> {
    Some(AdminLevel::Admin)
}

pub(crate) fn admin_tokens_approval(_surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    if is_list_action(args) {
        None
    } else {
        Some(AdminLevel::Admin)
    }
}

pub(crate) fn admin_connections_approval(
    _surface: ServerSurface,
    args: &Value,
) -> Option<AdminLevel> {
    if is_list_action(args) {
        None
    } else {
        Some(AdminLevel::Operator)
    }
}

pub(crate) fn fleet_approval(_surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    if is_fleet_read_only(args) {
        None
    } else {
        Some(AdminLevel::Operator)
    }
}

pub(crate) fn project_approval(_surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    match main_raw_action(args) {
        "archive" => Some(AdminLevel::Admin),
        // Like worker_edit, attachment uploads require Operator approval outside AutoAll.
        PROJECT_ACTION_PUT_ATTACHMENT => Some(AdminLevel::Operator),
        _ => None,
    }
}

pub(crate) fn telegram_approval(surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    match surface {
        ServerSurface::Main => {
            if !is_telegram_read_action(args)
                && !matches!(main_raw_action(args), "notify" | "send_document")
            {
                Some(AdminLevel::Admin)
            } else {
                None
            }
        }
        ServerSurface::AdminMcp | ServerSurface::TelegramAdmin => {
            if is_telegram_read_action(args) {
                None
            } else {
                Some(AdminLevel::Admin)
            }
        }
    }
}

pub(crate) fn tg_send_approval(surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    match surface {
        ServerSurface::Main if tg_send_auto_safe(args) => None,
        ServerSurface::Main | ServerSurface::AdminMcp | ServerSurface::TelegramAdmin => {
            Some(AdminLevel::Admin)
        }
    }
}

pub(crate) fn tg_contacts_approval(_surface: ServerSurface, args: &Value) -> Option<AdminLevel> {
    (!is_tg_contacts_read_only(args)).then_some(AdminLevel::Admin)
}

// --- AutoSafe classifiers (`fn(&Value) -> bool`) ---

pub(crate) fn always_auto_safe(_args: &Value) -> bool {
    true
}

/// Only recipients a human registered in the `tg-send` address book.
pub(crate) fn tg_send_auto_safe(args: &Value) -> bool {
    crate::admin::tg_send::recipients_are_registered(args)
}

pub(crate) fn never_auto_safe(_args: &Value) -> bool {
    false
}

pub(crate) fn handoff_auto_safe(args: &Value) -> bool {
    matches!(
        main_raw_action(args),
        "list" | "start" | "reply" | "steer" | "cancel" | "status" | "transcript"
    )
}

pub(crate) fn schedule_auto_safe(args: &Value) -> bool {
    matches!(main_raw_action(args), "create" | "cancel" | "list")
}

pub(crate) fn project_auto_safe(args: &Value) -> bool {
    matches!(
        main_raw_action(args),
        "create" | "pause" | "annotate" | "list" | "show" | "approvals_list"
    )
}

pub(crate) fn telegram_auto_safe(args: &Value) -> bool {
    matches!(
        main_raw_action(args),
        "status" | "get_commands" | "list" | "notify" | "send_document"
    )
}
