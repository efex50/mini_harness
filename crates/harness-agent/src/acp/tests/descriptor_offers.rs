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

#[tokio::test]
async fn remote_hello_offers_web_tools_only_with_project_and_session_access() {
    use NetPolicy::{Ask, Off, On};
    use Toolset::{Cli, ReadOnly};
    use tokio::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let research = Some(ROLE_RESEARCH);
    for (role, toolset, net, confined, disabled, expect_web) in [
        (research, ReadOnly, Ask, false, false, true),
        (None, Cli, On, false, false, true),
        (None, ReadOnly, On, false, false, false),
        (research, ReadOnly, Off, false, false, false),
        (research, ReadOnly, On, true, false, false),
        (research, ReadOnly, On, false, true, false),
    ] {
        let scope = crate::tools::ScopeSet::new();
        if confined {
            scope.set_confined();
        }
        scope.set_net_policy(net);
        scope.set_podman_policy(PodmanPolicy::On);
        let guard = WorkspaceGuard::with_scope(dir.path().to_path_buf(), false, scope).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = RemoteSubagentTarget {
            server_addr: listener.local_addr().unwrap().to_string(),
            role: role.map(str::to_owned),
            ..Default::default()
        };
        let mut config = HarnessConfig::default().with_toolset(toolset);
        config.disable_mcp = disabled;
        let (events, _event_rx) = mpsc::unbounded_channel();
        let read_hello = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).await.unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let (result, hello) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                AcpSession::connect_remote_target(&target, None, &config, guard, events, false, 0),
                read_hello
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
        let tools = hello["extra_tools"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for name in [WEB_SEARCH_TOOL, WEB_FETCH_TOOL] {
            assert_eq!(tools.contains(&json!(name)), expect_web, "{hello}");
        }
        assert!(!tools.contains(&json!("browser")), "{hello}");
    }
}

#[test]
fn remote_web_offer_excludes_design_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();
    guard.scope().set_net_policy(NetPolicy::On);
    let config = HarnessConfig::default().with_toolset(Toolset::Cli);
    let mut tools = vec![DESIGN_REVIEW_TOOL];
    offer_remote_web_tools(&config, &mut tools, &guard, Some(ROLE_RESEARCH));
    assert_eq!(tools, [DESIGN_REVIEW_TOOL]);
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
