use super::*;
use crate::skills::{SKILL_FILE, discover_dir};
use crate::tools::{DESIGN_REVIEW_TOOL, Toolset};

fn extra_env(names: &str) -> [(String, String); 1] {
    [(MCP_EXTRA_TOOLS_ENV.to_string(), names.to_string())]
}

#[test]
fn environment_cannot_supply_a_session_resource_or_override_project_policy() {
    let names = extra_env(
        "skill_read,container_run,web_search,web_fetch,browser,telegram_reply,knowledge,bug_report,inbox",
    );
    let config = HarnessConfig::default().with_toolset(Toolset::Cli);
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    let mut tools = session_extra_tools(&config, &names, false);
    offer_container_run(&config, &mut tools, &guard);
    offer_web_tools(&config, &names, &mut tools, &guard);
    offer_tg_reply(&config, &mut tools, false);
    offer_knowledge(&config, &mut tools, false);
    offer_bug_report(&config, &mut tools, false);
    offer_inbox(&config, &mut tools, false);
    assert!(offer_skill_read(&config, &mut tools, None).is_none());
    assert!(tools.is_empty());
}

#[test]
fn project_and_session_offers_keep_their_order_and_plan_rules() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    guard.scope().set_net_policy(NetPolicy::Ask);
    guard.scope().set_podman_policy(PodmanPolicy::Ask);
    let mut config = HarnessConfig::default().with_toolset(Toolset::Cli);
    let offered = |config: &HarnessConfig| {
        let mut tools = session_extra_tools(config, &[], true);
        offer_container_run(config, &mut tools, &guard);
        offer_web_tools(config, &[], &mut tools, &guard);
        offer_tg_reply(config, &mut tools, true);
        offer_knowledge(config, &mut tools, true);
        offer_bug_report(config, &mut tools, true);
        offer_inbox(config, &mut tools, true);
        tools
    };
    assert_eq!(
        offered(&config),
        [
            "scope_request",
            "container_run",
            "web_search",
            "web_fetch",
            "browser",
            "telegram_reply",
            "knowledge",
            "bug_report",
            "inbox",
        ],
    );

    config.permission = PermissionMode::Plan;
    assert_eq!(
        offered(&config),
        [
            "web_search",
            "web_fetch",
            "telegram_reply",
            "knowledge",
            "bug_report",
            "inbox"
        ],
    );
    config.disable_mcp = true;
    assert!(offered(&config).is_empty());
}

#[test]
fn design_extras_suppress_scope_and_session_resources() {
    let config = HarnessConfig::default().with_toolset(Toolset::Cli);
    let names = extra_env("design_edit,scope_request,design_review");
    let mut tools = session_extra_tools(&config, &names, true);
    offer_tg_reply(&config, &mut tools, true);
    offer_knowledge(&config, &mut tools, true);
    offer_bug_report(&config, &mut tools, true);
    offer_inbox(&config, &mut tools, true);
    assert_eq!(tools, ["design_review", "design_edit"]);
}

#[test]
fn local_skill_offer_filters_design_indexes_and_remote_advertisement_needs_an_index() {
    let dir = tempfile::tempdir().unwrap();
    let skill = dir.path().join("example");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(
        skill.join(SKILL_FILE),
        "---\nname: example\ndescription: example skill\n---\nBody\n",
    )
    .unwrap();
    let repo_index = Arc::new(SkillIndex::new(discover_dir(dir.path(), SkillTier::Repo)));
    assert_eq!(repo_index.entries().len(), 1);

    let config = HarnessConfig::default().with_toolset(Toolset::Cli);
    let mut tools = Vec::new();
    assert!(offer_skill_read(&config, &mut tools, Some(Arc::clone(&repo_index))).is_some());
    assert_eq!(tools, ["skill_read"]);

    let mut review_tools = vec![DESIGN_REVIEW_TOOL, SKILL_READ_TOOL];
    assert!(offer_skill_read(&config, &mut review_tools, Some(Arc::clone(&repo_index))).is_none());
    assert_eq!(review_tools, ["design_review"]);

    let mut edit_tools = vec![DESIGN_EDIT_TOOL];
    assert!(offer_skill_read(&config, &mut edit_tools, Some(Arc::clone(&repo_index))).is_none());
    assert_eq!(edit_tools, ["design_edit"]);

    let mut entries = repo_index.entries().to_vec();
    entries.extend(discover_dir(dir.path(), SkillTier::User));
    let mixed_index = Arc::new(SkillIndex::new(entries));
    let served = offer_skill_read(&config, &mut edit_tools, Some(mixed_index)).unwrap();
    assert_eq!(edit_tools, ["design_edit", "skill_read"]);
    assert_eq!(served.entries().len(), 1);
    assert_eq!(served.entries()[0].tier, SkillTier::User);

    let remote_config = config.with_allowed_tools(Some(Vec::new()));
    let mut handshake_tools = Vec::new();
    offer_remote_skill_read(&remote_config, &mut handshake_tools, None);
    assert!(handshake_tools.is_empty());
    offer_remote_skill_read(
        &remote_config,
        &mut handshake_tools,
        Some(repo_index.as_ref()),
    );
    assert_eq!(handshake_tools, ["skill_read"]);
}
