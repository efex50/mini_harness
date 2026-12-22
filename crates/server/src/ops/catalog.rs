//! Static catalog of server-side MCP operations in canonical order.

use super::policy::{
    AutoModePolicy, OfferCondition, ServerSurface, SurfaceExposure, admin_connections_approval,
    admin_tokens_approval, always_admin_approval, always_auto_safe, fleet_approval,
    handoff_auto_safe, is_fleet_read_only, is_inbox_read_only, is_list_action,
    is_telegram_read_only, is_tg_contacts_read_only, never_auto_safe, never_read_only, no_approval,
    project_approval, project_auto_safe, schedule_auto_safe, telegram_approval, telegram_auto_safe,
    tg_contacts_approval, tg_send_approval, tg_send_auto_safe,
};
use super::registry::ServerOpDescriptor;
use crate::admin::tools::{
    admin_ask_human_schema, admin_connections_schema, admin_tokens_schema, fleet_schema,
    main_telegram_tool_schema, telegram_tool_schema, tg_contacts_tool_schema, tg_send_tool_schema,
};
use crate::main_agent::tools::{
    bug_report_schema, diagnostics_schema, handoff_schema, knowledge_schema,
    main_admin_tokens_schema, main_ask_human_schema, main_memory_schema, project_schema,
    provision_schema, schedule_schema, update_request_schema,
};

/// Prefix reserved exclusively for descriptor-derived remote workspace proxies.
pub const WORKER_PROXY_PREFIX: &str = "worker_";

/// Normalized tool names intentionally shared between server ops and agent/workspace descriptors.
pub const INTENTIONAL_AGENT_TOOL_OVERLAPS: &[&str] =
    &["fleet", "inbox", "skill_read", "knowledge", "bug_report"];

macro_rules! opt_expr {
    ($default:expr $(,)?) => {
        $default
    };
    ($default:expr, $val:expr) => {
        $val
    };
}

macro_rules! server_ops {
    (
        $(
            {
                id: $id:expr,
                name: $name:expr,
                $(aliases: $aliases:expr,)?
                surfaces: $surfaces:expr,
                $(admin_base: $admin_base:expr,)?
                $(is_main_orchestration: $is_main_orchestration:expr,)?
                read_only: $read_only:expr,
                approval: $approval:expr,
                auto_safe: $auto_safe:expr,
                $(auto_mode: $auto_mode:expr,)?
            }
        ),+ $(,)?
    ) => {
        /// Static server-side MCP operations in canonical catalog order.
        pub const SERVER_OPS: &[ServerOpDescriptor] = &[
            $(
                ServerOpDescriptor {
                    id: $id,
                    name: $name,
                    aliases: opt_expr!(&[] $(, $aliases)?),
                    surfaces: $surfaces,
                    admin_base: opt_expr!(false $(, $admin_base)?),
                    is_main_orchestration: opt_expr!(false $(, $is_main_orchestration)?),
                    read_only: $read_only,
                    approval: $approval,
                    auto_safe: $auto_safe,
                    auto_mode: opt_expr!(AutoModePolicy::Covered $(, $auto_mode)?),
                }
            ),+
        ];
    };
}

server_ops! {
    {
        id: "server.admin_tokens",
        name: "admin_tokens",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Always,
                schema: main_admin_tokens_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::Always,
                schema: admin_tokens_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::Always,
                schema: admin_tokens_schema,
            },
        ],
        admin_base: true,
        is_main_orchestration: false,
        read_only: is_list_action,
        approval: admin_tokens_approval,
        auto_safe: never_auto_safe,
        auto_mode: AutoModePolicy::ExcludedFromAutoAll,
    },
    {
        id: "server.admin_connections",
        name: "admin_connections",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::Always,
                schema: admin_connections_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::Always,
                schema: admin_connections_schema,
            },
        ],
        admin_base: true,
        is_main_orchestration: false,
        read_only: is_list_action,
        approval: admin_connections_approval,
        auto_safe: never_auto_safe,
    },
    {
        id: "server.fleet",
        name: "fleet",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Always,
                schema: fleet_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::Always,
                schema: fleet_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::Always,
                schema: fleet_schema,
            },
        ],
        admin_base: true,
        is_main_orchestration: false,
        read_only: is_fleet_read_only,
        approval: fleet_approval,
        auto_safe: never_auto_safe,
    },
    {
        id: "server.ask_human",
        name: "ask_human",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Always,
                schema: main_ask_human_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::AskHuman,
                schema: admin_ask_human_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::AskHuman,
                schema: admin_ask_human_schema,
            },
        ],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: never_auto_safe,
    },
    {
        id: "server.inbox",
        name: "inbox",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Inbox,
                schema: harness_agent::tools::inbox::schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::Inbox,
                schema: harness_agent::tools::inbox::schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::Inbox,
                schema: harness_agent::tools::inbox::schema,
            },
        ],
        is_main_orchestration: false,
        read_only: is_inbox_read_only,
        approval: no_approval,
        auto_safe: never_auto_safe,
    },
    {
        id: "server.provision",
        name: "provision",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: provision_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: never_auto_safe,
        auto_mode: AutoModePolicy::ExcludedFromAutoAll,
    },
    {
        id: "server.update_request",
        name: "update_request",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: update_request_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: always_admin_approval,
        auto_safe: never_auto_safe,
        auto_mode: AutoModePolicy::ExcludedFromAutoAll,
    },
    {
        id: "server.project",
        name: "project",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: project_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: project_approval,
        auto_safe: project_auto_safe,
    },
    {
        id: "server.handoff",
        name: "handoff",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: handoff_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: handoff_auto_safe,
    },
    {
        id: "server.main_memory",
        name: "main_memory",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: main_memory_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: always_auto_safe,
    },
    {
        id: "server.knowledge",
        name: "knowledge",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: knowledge_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: always_auto_safe,
    },
    {
        id: "server.bug_report",
        name: "bug_report",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: bug_report_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: always_auto_safe,
    },
    {
        id: "server.schedule",
        name: "schedule",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: schedule_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: schedule_auto_safe,
    },
    {
        id: "server.diagnostics",
        name: "diagnostics",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: diagnostics_schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: always_auto_safe,
    },
    {
        id: "server.tg_send",
        name: "tg_send",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Always,
                schema: tg_send_tool_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::Always,
                schema: tg_send_tool_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::Always,
                schema: tg_send_tool_schema,
            },
        ],
        admin_base: false,
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: tg_send_approval,
        auto_safe: tg_send_auto_safe,
        auto_mode: AutoModePolicy::ExcludedFromAutoAll,
    },
    {
        id: "server.tg_contacts",
        name: "tg_contacts",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: tg_contacts_tool_schema,
        }],
        is_main_orchestration: true,
        read_only: is_tg_contacts_read_only,
        approval: tg_contacts_approval,
        auto_safe: is_tg_contacts_read_only,
        auto_mode: AutoModePolicy::ExcludedFromAutoAll,
    },
    {
        id: "server.telegram",
        name: "telegram",
        surfaces: &[
            SurfaceExposure {
                surface: ServerSurface::Main,
                condition: OfferCondition::Always,
                schema: main_telegram_tool_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::AdminMcp,
                condition: OfferCondition::TelegramBridge,
                schema: telegram_tool_schema,
            },
            SurfaceExposure {
                surface: ServerSurface::TelegramAdmin,
                condition: OfferCondition::TelegramBridge,
                schema: telegram_tool_schema,
            },
        ],
        is_main_orchestration: true,
        read_only: is_telegram_read_only,
        approval: telegram_approval,
        auto_safe: telegram_auto_safe,
    },
    {
        id: "server.skill_read",
        name: "skill_read",
        surfaces: &[SurfaceExposure {
            surface: ServerSurface::Main,
            condition: OfferCondition::Always,
            schema: harness_agent::skills::schema,
        }],
        is_main_orchestration: true,
        read_only: never_read_only,
        approval: no_approval,
        auto_safe: always_auto_safe,
    },
}

const fn count_admin_base(ops: &[ServerOpDescriptor]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < ops.len() {
        if ops[i].is_admin_base() {
            count += 1;
        }
        i += 1;
    }
    count
}

const fn collect_admin_base<const N: usize>(ops: &[ServerOpDescriptor]) -> [&'static str; N] {
    let mut out = [""; N];
    let mut i = 0;
    let mut j = 0;
    while i < ops.len() {
        if ops[i].is_admin_base() {
            out[j] = ops[i].name;
            j += 1;
        }
        i += 1;
    }
    out
}

const fn count_main_static(ops: &[ServerOpDescriptor]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < ops.len() {
        if ops[i].is_main() {
            count += 1;
        }
        i += 1;
    }
    count
}

const fn collect_main_static<const N: usize>(ops: &[ServerOpDescriptor]) -> [&'static str; N] {
    let mut out = [""; N];
    let mut i = 0;
    let mut j = 0;
    while i < ops.len() {
        if ops[i].is_main() {
            out[j] = ops[i].name;
            j += 1;
        }
        i += 1;
    }
    out
}

const ADMIN_BASE_ARR: [&str; count_admin_base(SERVER_OPS)] = collect_admin_base(SERVER_OPS);
const MAIN_STATIC_ARR: [&str; count_main_static(SERVER_OPS)] = collect_main_static(SERVER_OPS);

/// Canonical base Admin MCP tool names, derived from [`SERVER_OPS`].
pub const ADMIN_TOOL_NAMES: &[&str] = &ADMIN_BASE_ARR;

/// Canonical static Main Agent tool names, derived from [`SERVER_OPS`].
pub const MAIN_TOOL_NAMES: &[&str] = &MAIN_STATIC_ARR;
