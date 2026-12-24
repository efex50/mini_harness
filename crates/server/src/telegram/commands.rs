//! Single source of truth for Telegram slash commands and the BotFather `setMyCommands` menu.

use crate::telegram::types::BotCommand;

/// Static metadata for a Telegram slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Canonical command name (without leading `/`). Menu commands must match `^[a-z0-9_]{1,32}$`.
    pub name: &'static str,
    /// Accepted alternate slash names (for example hyphenated aliases).
    pub aliases: &'static [&'static str],
    /// Description published in Telegram's command menu (1..=256 chars).
    pub description: &'static str,
    /// Whether this command is published in Telegram's `setMyCommands` menu.
    pub in_menu: bool,
}

/// Contract implemented by Telegram command types backed by [`CommandSpec`] metadata.
#[allow(dead_code)]
pub trait TelegramCommand {
    /// Returns the static command specification for this value, if it corresponds to a command.
    fn spec(&self) -> Option<&'static CommandSpec>;

    /// Builds the `setMyCommands` payload from all commands flagged with `in_menu = true`.
    fn menu_commands() -> Vec<BotCommand>;

    /// Returns all registered command specifications (menu and non-menu).
    fn all_specs() -> &'static [CommandSpec];
}

/// Declares every Telegram slash command once, generating [`CommandKind`], [`ALL_SPECS`],
/// [`ALL_KINDS`], name/alias lookup, and the `setMyCommands` menu list from a single table.
macro_rules! define_commands {
    (
        $(
            $variant:ident => {
                name: $name:literal,
                $(aliases: [$($alias:literal),* $(,)?],)?
                menu: $in_menu:literal,
                description: $description:literal $(,)?
            }
        ),* $(,)?
    ) => {
        /// Exhaustive enum of all recognized Telegram slash commands.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(usize)]
        pub enum CommandKind {
            $($variant,)*
        }

        /// All command kinds in declaration order (1:1 with [`ALL_SPECS`]).
        pub const ALL_KINDS: &[CommandKind] = &[
            $(CommandKind::$variant,)*
        ];

        /// All registered command specifications in declaration order.
        pub const ALL_SPECS: &[CommandSpec] = &[
            $(
                CommandSpec {
                    name: $name,
                    aliases: &[$($($alias),*)?],
                    description: $description,
                    in_menu: $in_menu,
                },
            )*
        ];
    };
}

define_commands! {
    Status => {
        name: "status",
        menu: true,
        description: "Fleet and agent status",
    },
    Approvals => {
        name: "approvals",
        menu: true,
        description: "Pending approvals",
    },
    Cancel => {
        name: "cancel",
        menu: true,
        description: "Cancel the running turn",
    },
    Steer => {
        name: "steer",
        menu: true,
        description: "Calisan tura aninda mesaj ilet (metinsiz: kuyruktaki mesajlari tura aktar)",
    },
    Interrupt => {
        name: "interrupt",
        menu: true,
        description: "Calisan turu durdur ve mesaji hemen isle (/steer! ile ayni)",
    },
    Queue => {
        name: "queue",
        menu: true,
        description: "Mesaj kuyrugunu listele, madde sil veya temizle",
    },
    Mode => {
        name: "mode",
        menu: true,
        description: "Main agent ve proje izin modlarini gor/degistir",
    },
    Accounts => {
        name: "accounts",
        menu: true,
        description: "Manage accounts, quota and usage",
    },
    Role => {
        name: "role",
        menu: true,
        description: "Manage role candidate lists (Admin DM)",
    },
    Settings => {
        name: "settings",
        menu: true,
        description: "View or update harness settings (Admin DM)",
    },
    Project => {
        name: "project",
        menu: true,
        description: "Projeleri listele ve net/podman/git/izin ayarlarini yonet",
    },
    Projects => {
        name: "projects",
        menu: true,
        description: "Projeleri yonet ve sohbeti manager kanalina bagla",
    },
    Yolo => {
        name: "yolo",
        aliases: ["dangerously-skip-permissions", "dangerously_skip_permissions"],
        menu: true,
        description: "Sureli auto-all + net + podman modu (1-240 dk)",
    },
    Update => {
        name: "update",
        menu: true,
        description: "Sunucuyu guncelle (source/binary) veya durum gor",
    },
    Bugs => {
        name: "bugs",
        menu: true,
        description: "Bug raporlarini gor, fix tetikle veya kapat",
    },
    ChannelToken => {
        name: "channel_token",
        aliases: ["channel-token"],
        menu: true,
        description: "Grup aktivasyonu icin tek kullanimlik token uret",
    },
    Auth => {
        name: "auth",
        menu: true,
        description: "Grupta botu tek kullanimlik token ile aktive et",
    },
    Chats => {
        name: "chats",
        menu: true,
        description: "Kayitli grup ve kanallari listele",
    },
    RevokeChat => {
        name: "revoke_chat",
        aliases: ["revoke-chat"],
        menu: true,
        description: "Kayitli grup/kanal yetkisini kaldir",
    },
    AllowUser => {
        name: "allow_user",
        aliases: ["allow-user"],
        menu: true,
        description: "Kullaniciya bot erisimi ver (@username/id)",
    },
    RevokeUser => {
        name: "revoke_user",
        aliases: ["revoke-user"],
        menu: true,
        description: "Kullanicinin bot erisimini kaldir",
    },
    Users => {
        name: "users",
        menu: true,
        description: "Yetkili kullanicilari listele",
    },
    UserToken => {
        name: "user_token",
        aliases: ["user-token"],
        menu: true,
        description: "Kullanici davet tokeni uret/listele/iptal (Admin DM)",
    },
    UserAgent => {
        name: "user_agent",
        aliases: ["user-agent"],
        menu: true,
        description: "Kisisel kullanicinin modelini listele/ayarla (Admin DM)",
    },
    Workers => {
        name: "workers",
        menu: false,
        description: "List fleet workers",
    },
    Tasks => {
        name: "tasks",
        menu: false,
        description: "List active and recent tasks",
    },
    Agents => {
        name: "agents",
        menu: true,
        description: "Calisan ajanlari, adimlarini ve takilmalari goster",
    },
    Task => {
        name: "task",
        menu: false,
        description: "Inspect a task by ID",
    },
    Token => {
        name: "token",
        aliases: ["tokens"],
        menu: false,
        description: "Inspect enrollment and API tokens",
    },
    Run => {
        name: "run",
        menu: false,
        description: "Run a task on a worker",
    },
    Exec => {
        name: "exec",
        menu: false,
        description: "Execute a command on a worker",
    },
    Ask => {
        name: "ask",
        menu: false,
        description: "Prompt the agent",
    },
    Help => {
        name: "help",
        menu: false,
        description: "Show available commands",
    },
    Start => {
        name: "start",
        menu: false,
        description: "Start bot interaction or claim user binding",
    },
    Activate => {
        name: "activate",
        menu: false,
        description: "Davet tokeni ile bot erisimini ac",
    },
}

impl CommandKind {
    /// Returns the static [`CommandSpec`] for this command kind.
    #[allow(dead_code)]
    pub const fn spec(self) -> &'static CommandSpec {
        &ALL_SPECS[self as usize]
    }

    /// Resolves a slash command name or alias (without leading `/`, ASCII case-insensitive).
    pub fn from_name(name: &str) -> Option<Self> {
        for (idx, spec) in ALL_SPECS.iter().enumerate() {
            if spec.name.eq_ignore_ascii_case(name)
                || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
            {
                return Some(ALL_KINDS[idx]);
            }
        }
        None
    }
}

impl TelegramCommand for CommandKind {
    fn spec(&self) -> Option<&'static CommandSpec> {
        Some((*self).spec())
    }

    fn menu_commands() -> Vec<BotCommand> {
        menu_commands()
    }

    fn all_specs() -> &'static [CommandSpec] {
        ALL_SPECS
    }
}

/// Resolves a slash command name or alias to its [`CommandKind`].
pub fn lookup_command(name: &str) -> Option<CommandKind> {
    CommandKind::from_name(name)
}

/// Builds the Telegram `setMyCommands` list from all commands flagged `in_menu = true`.
pub fn menu_commands() -> Vec<BotCommand> {
    ALL_SPECS
        .iter()
        .filter(|spec| spec.in_menu)
        .map(|spec| BotCommand::new(spec.name, spec.description))
        .collect()
}

/// Returns every command specification (both menu and non-menu commands).
#[allow(dead_code)]
pub fn all_specs() -> &'static [CommandSpec] {
    ALL_SPECS
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::telegram::dispatch::ParsedCommand;

    #[test]
    fn menu_commands_pass_bot_command_validation() {
        let menu = menu_commands();
        assert_eq!(menu.len(), 25);
        BotCommand::validate_list(&menu).unwrap();

        let names: Vec<&str> = menu.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "status",
                "approvals",
                "cancel",
                "steer",
                "interrupt",
                "queue",
                "mode",
                "accounts",
                "role",
                "settings",
                "project",
                "projects",
                "yolo",
                "update",
                "bugs",
                "channel_token",
                "auth",
                "chats",
                "revoke_chat",
                "allow_user",
                "revoke_user",
                "users",
                "user_token",
                "user_agent",
                "agents",
            ]
        );
    }

    #[test]
    fn every_command_and_alias_resolves_to_expected_kind() {
        for &kind in ALL_KINDS {
            let spec = kind.spec();
            assert_eq!(lookup_command(spec.name), Some(kind), "{}", spec.name);
            assert_eq!(
                lookup_command(&spec.name.to_ascii_uppercase()),
                Some(kind),
                "uppercase {}",
                spec.name
            );
            for &alias in spec.aliases {
                assert_eq!(
                    lookup_command(alias),
                    Some(kind),
                    "alias {alias} -> {}",
                    spec.name
                );
                assert_eq!(
                    lookup_command(&alias.to_ascii_uppercase()),
                    Some(kind),
                    "uppercase alias {alias} -> {}",
                    spec.name
                );
            }
        }

        assert_eq!(
            lookup_command("dangerously-skip-permissions"),
            Some(CommandKind::Yolo)
        );
        assert_eq!(
            lookup_command("dangerously_skip_permissions"),
            Some(CommandKind::Yolo)
        );
        assert_eq!(
            lookup_command("channel-token"),
            Some(CommandKind::ChannelToken)
        );
        assert_eq!(lookup_command("revoke-chat"), Some(CommandKind::RevokeChat));
        assert_eq!(lookup_command("allow-user"), Some(CommandKind::AllowUser));
        assert_eq!(lookup_command("revoke-user"), Some(CommandKind::RevokeUser));
        assert_eq!(lookup_command("tokens"), Some(CommandKind::Token));
        assert_eq!(lookup_command("user_token"), Some(CommandKind::UserToken));
        assert_eq!(lookup_command("user-token"), Some(CommandKind::UserToken));
        assert_eq!(lookup_command("user_agent"), Some(CommandKind::UserAgent));
        assert_eq!(lookup_command("user-agent"), Some(CommandKind::UserAgent));
        assert_eq!(lookup_command("activate"), Some(CommandKind::Activate));
        assert_eq!(lookup_command("run"), Some(CommandKind::Run));
        assert_eq!(lookup_command("exec"), Some(CommandKind::Exec));
        assert_eq!(lookup_command("tasks"), Some(CommandKind::Tasks));
        assert_eq!(lookup_command("help"), Some(CommandKind::Help));
        assert_eq!(lookup_command("start"), Some(CommandKind::Start));
        assert_eq!(lookup_command("bugs"), Some(CommandKind::Bugs));
        assert_eq!(lookup_command("settings"), Some(CommandKind::Settings));
        assert_eq!(lookup_command("nonexistent"), None);
    }

    #[test]
    fn no_duplicate_names_or_aliases_across_all_specs() {
        let mut seen = HashSet::new();
        for spec in all_specs() {
            assert!(
                seen.insert(spec.name.to_ascii_lowercase()),
                "duplicate command name: {}",
                spec.name
            );
            for &alias in spec.aliases {
                assert!(
                    seen.insert(alias.to_ascii_lowercase()),
                    "duplicate alias: {alias}"
                );
            }
        }
    }

    #[test]
    fn parsed_command_implements_telegram_command_trait() {
        assert_eq!(ParsedCommand::Status.spec().map(|s| s.name), Some("status"));
        assert_eq!(
            ParsedCommand::Settings {
                args: String::new()
            }
            .spec()
            .map(|s| s.name),
            Some("settings")
        );
        assert_eq!(
            ParsedCommand::Yolo {
                args: "main".to_string()
            }
            .spec()
            .map(|s| s.aliases),
            Some(
                &[
                    "dangerously-skip-permissions",
                    "dangerously_skip_permissions"
                ][..]
            )
        );
        assert_eq!(ParsedCommand::Ignore.spec(), None);
        assert_eq!(ParsedCommand::menu_commands(), menu_commands());
        assert_eq!(ParsedCommand::all_specs(), all_specs());
    }
}
